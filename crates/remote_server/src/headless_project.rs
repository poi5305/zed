use anyhow::{Context as _, Result, anyhow};
use client::ProjectId;
use collections::HashMap;
use collections::HashSet;
use gpui::TasksIncluded;
use language::File;
use lsp::LanguageServerId;

use extension::ExtensionHostProxy;
use extension_host::headless_host::HeadlessExtensionStore;
use fs::Fs;
use futures::{
    FutureExt as _, channel::oneshot, future::Shared, select_biased, stream::StreamExt as _,
};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Global, PromptLevel, Task, TaskExt};
use http_client::HttpClient;
use language::{Buffer, BufferEvent, LanguageRegistry, proto::serialize_operation};
use node_runtime::NodeRuntime;
use project::{
    AgentRegistryStore, LspStore, LspStoreEvent, ManifestTree, PrettierStore, ProjectEnvironment,
    ProjectPath, ToolchainStore, WorktreeId,
    agent_server_store::AgentServerStore,
    buffer_store::{BufferStore, BufferStoreEvent},
    context_server_store::ContextServerStore,
    debugger::{breakpoint_store::BreakpointStore, dap_store::DapStore},
    git_store::GitStore,
    image_store::ImageId,
    lsp_store::log_store::{
        self, GlobalLogStore, LanguageServerKind, LanguageServerLogKey, LogKind,
    },
    project_settings::SettingsObserver,
    search::SearchQuery,
    task_store::TaskStore,
    trusted_worktrees::{PathTrust, RemoteHostLocation, TrustedWorktrees},
    worktree_store::{WorktreeIdCounter, WorktreeStore},
};
use remote::PortForwardStore;
use rpc::{
    AnyProtoClient, TypedEnvelope,
    proto::{self, REMOTE_SERVER_PEER_ID, REMOTE_SERVER_PROJECT_ID},
};
use smol::process::Child;

use settings::{Settings as _, SettingsLocation, initial_server_settings_content};
use std::{
    mem,
    ffi::OsStr,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use sysinfo::{ProcessRefreshKind, RefreshKind, System, UpdateKind};
use terminal::terminal_settings::TerminalSettings;
use util::{ResultExt, paths::PathStyle, rel_path::RelPath};
use worktree::Worktree;

pub struct HeadlessProject {
    pub fs: Arc<dyn Fs>,
    pub session: AnyProtoClient,
    pub worktree_store: Entity<WorktreeStore>,
    pub buffer_store: Entity<BufferStore>,
    pub lsp_store: Entity<LspStore>,
    pub task_store: Entity<TaskStore>,
    pub dap_store: Entity<DapStore>,
    pub breakpoint_store: Entity<BreakpointStore>,
    pub agent_server_store: Entity<AgentServerStore>,
    pub context_server_store: Entity<ContextServerStore>,
    pub settings_observer: Entity<SettingsObserver>,
    pub next_entry_id: Arc<AtomicUsize>,
    pub languages: Arc<LanguageRegistry>,
    pub extensions: Entity<HeadlessExtensionStore>,
    pub git_store: Entity<GitStore>,
    pub environment: Entity<ProjectEnvironment>,
    pub profiling_collector: gpui::ProfilingCollector,
    // Used mostly to keep alive the toolchain store for RPC handlers.
    // Local variant is used within LSP store, but that's a separate entity.
    pub _toolchain_store: Entity<ToolchainStore>,
    pub kernels: HashMap<String, Child>,
    search_buffer_batches: async_channel::Sender<SearchBufferBatch>,
    _search_buffer_sender: Task<()>,
    pub port_forwards: Entity<PortForwardStore>,
}

pub struct HeadlessAppState {
    pub session: AnyProtoClient,
    pub fs: Arc<dyn Fs>,
    pub http_client: Arc<dyn HttpClient>,
    pub node_runtime: NodeRuntime,
    pub languages: Arc<LanguageRegistry>,
    pub extension_host_proxy: Arc<ExtensionHostProxy>,
    pub startup_time: Instant,
}

const MAX_SEARCH_CANDIDATES_PER_BATCH: usize = 64;
const MAX_UNACKNOWLEDGED_SEARCH_BYTES: usize = 1024 * 1024;

struct SearchBufferBatch {
    buffers: Vec<Entity<Buffer>>,
    handle: u64,
    peer_id: proto::PeerId,
    project_id: u64,
    completion: oneshot::Sender<Result<()>>,
}

impl HeadlessProject {
    pub fn init(cx: &mut App) {
        settings::init(cx);
        log_store::init(true, cx);
    }

    pub fn new(
        HeadlessAppState {
            session,
            fs,
            http_client,
            node_runtime,
            languages,
            extension_host_proxy: proxy,
            startup_time,
        }: HeadlessAppState,
        init_worktree_trust: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        debug_adapter_extension::init(proxy.clone(), cx);
        languages::init(languages.clone(), fs.clone(), node_runtime.clone(), cx);

        let worktree_store = cx.new(|cx| {
            let mut store = WorktreeStore::local(true, fs.clone(), WorktreeIdCounter::get(cx));
            store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            store
        });

        if init_worktree_trust {
            project::trusted_worktrees::track_worktree_trust(
                worktree_store.clone(),
                None::<RemoteHostLocation>,
                Some((session.clone(), ProjectId(REMOTE_SERVER_PROJECT_ID))),
                None,
                cx,
            );
        }

        let environment =
            cx.new(|cx| ProjectEnvironment::new(None, worktree_store.downgrade(), None, true, cx));
        let manifest_tree = ManifestTree::new(worktree_store.clone(), cx);
        let toolchain_store = cx.new(|cx| {
            ToolchainStore::local(
                languages.clone(),
                worktree_store.clone(),
                environment.clone(),
                manifest_tree.clone(),
                cx,
            )
        });

        let buffer_store = cx.new(|cx| {
            let mut buffer_store = BufferStore::local(worktree_store.clone(), cx);
            buffer_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            buffer_store
        });

        let breakpoint_store = cx.new(|_| {
            let mut breakpoint_store =
                BreakpointStore::local(worktree_store.clone(), buffer_store.clone());
            breakpoint_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone());

            breakpoint_store
        });

        let dap_store = cx.new(|cx| {
            let mut dap_store = DapStore::new_local(
                http_client.clone(),
                node_runtime.clone(),
                fs.clone(),
                environment.clone(),
                toolchain_store.read(cx).as_language_toolchain_store(),
                worktree_store.clone(),
                breakpoint_store.clone(),
                true,
                cx,
            );
            dap_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            dap_store
        });

        let git_store = cx.new(|cx| {
            let mut store = GitStore::local(
                &worktree_store,
                buffer_store.clone(),
                environment.clone(),
                fs.clone(),
                cx,
            );
            store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            store
        });

        let prettier_store = cx.new(|cx| {
            PrettierStore::new(
                node_runtime.clone(),
                fs.clone(),
                languages.clone(),
                worktree_store.clone(),
                cx,
            )
        });

        let task_store = cx.new(|cx| {
            let mut task_store = TaskStore::local(
                buffer_store.downgrade(),
                worktree_store.clone(),
                toolchain_store.read(cx).as_language_toolchain_store(),
                environment.clone(),
                git_store.clone(),
                cx,
            );
            task_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            task_store
        });
        let settings_observer = cx.new(|cx| {
            let mut observer = SettingsObserver::new_local(
                fs.clone(),
                worktree_store.clone(),
                task_store.clone(),
                true,
                cx,
            );
            observer.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            observer
        });

        let lsp_store = cx.new(|cx| {
            let mut lsp_store = LspStore::new_local(
                buffer_store.clone(),
                worktree_store.clone(),
                prettier_store.clone(),
                toolchain_store
                    .read(cx)
                    .as_local_store()
                    .expect("Toolchain store to be local")
                    .clone(),
                environment.clone(),
                manifest_tree,
                languages.clone(),
                http_client.clone(),
                fs.clone(),
                cx,
            );
            lsp_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            lsp_store
        });

        AgentRegistryStore::init_global(cx, fs.clone(), http_client.clone());

        let agent_server_store = cx.new(|cx| {
            let mut agent_server_store = AgentServerStore::local(
                node_runtime.clone(),
                fs.clone(),
                environment.clone(),
                http_client.clone(),
                cx,
            );
            agent_server_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            agent_server_store
        });

        let context_server_store = cx.new(|cx| {
            let mut context_server_store =
                ContextServerStore::local(worktree_store.clone(), None, true, cx);
            context_server_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone());
            context_server_store
        });

        cx.subscribe(&lsp_store, Self::on_lsp_store_event).detach();
        language_extension::init(
            language_extension::LspAccess::ViaLspStore(lsp_store.downgrade()),
            proxy.clone(),
            languages.clone(),
        );

        cx.subscribe(&buffer_store, |_this, _buffer_store, event, cx| {
            if let BufferStoreEvent::BufferAdded(buffer) = event {
                cx.subscribe(buffer, Self::on_buffer_event).detach();
            }
        })
        .detach();

        let extensions = HeadlessExtensionStore::new(
            fs.clone(),
            http_client.clone(),
            paths::remote_extensions_dir().to_path_buf(),
            proxy,
            node_runtime,
            cx,
        );

        // local_machine -> ssh handlers
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &worktree_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &buffer_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &cx.entity());
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &lsp_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &task_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &toolchain_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &dap_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &breakpoint_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &settings_observer);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &git_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &agent_server_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &context_server_store);

        let port_forwards =
            cx.new(|_| PortForwardStore::new(REMOTE_SERVER_PROJECT_ID, session.clone()));
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &port_forwards);
        PortForwardStore::init_remote(&session);

        session.add_request_handler(cx.weak_entity(), Self::handle_list_remote_directory);
        session.add_request_handler(cx.weak_entity(), Self::handle_get_path_metadata);
        session.add_request_handler(cx.weak_entity(), Self::handle_shutdown_remote_server);
        session.add_request_handler(cx.weak_entity(), Self::handle_ping);
        session.add_request_handler(cx.weak_entity(), Self::handle_get_processes);
        session.add_request_handler(cx.weak_entity(), Self::handle_get_listening_ports);
        session.add_request_handler(cx.weak_entity(), Self::handle_list_tmux_sessions);
        session.add_request_handler(cx.weak_entity(), Self::handle_list_claude_sessions);
        session.add_request_handler(cx.weak_entity(), Self::handle_list_claude_subagents);
        session.add_request_handler(
            cx.weak_entity(),
            Self::handle_list_claude_subagents_for_sessions,
        );
        session.add_request_handler(cx.weak_entity(), Self::handle_list_claude_agents);
        session.add_request_handler(cx.weak_entity(), Self::handle_list_claude_slash_commands);
        session.add_request_handler(cx.weak_entity(), Self::handle_list_claude_session_files);
        session.add_request_handler(cx.weak_entity(), Self::handle_write_claude_session_file);
        session.add_request_handler(cx.weak_entity(), Self::handle_resume_claude_session);
        session.add_request_handler(cx.weak_entity(), Self::handle_run_claude_agent_command);
        session.add_request_handler(cx.weak_entity(), Self::handle_tail_claude_transcript);
        session.add_request_handler(cx.weak_entity(), Self::handle_tail_claude_events);
        session.add_request_handler(cx.weak_entity(), Self::handle_read_claude_status);
        session.add_request_handler(cx.weak_entity(), Self::handle_install_claude_hooks);
        session.add_request_handler(cx.weak_entity(), Self::handle_uninstall_claude_hooks);
        session.add_request_handler(cx.weak_entity(), Self::handle_read_claude_keep_alive);
        session.add_request_handler(cx.weak_entity(), Self::handle_write_claude_keep_alive);
        session.add_request_handler(cx.weak_entity(), Self::handle_compact_claude_session);
        session.add_request_handler(cx.weak_entity(), Self::handle_claude_hooks_installed);
        session.add_request_handler(cx.weak_entity(), Self::handle_read_claude_file);
        session.add_request_handler(cx.weak_entity(), Self::handle_claude_channel_status);
        session.add_request_handler(cx.weak_entity(), Self::handle_claude_channel_send);
        session.add_request_handler(
            cx.weak_entity(),
            Self::handle_claude_channel_answer_permission,
        );
        session.add_request_handler(cx.weak_entity(), Self::handle_claude_channel_interrupt);
        session.add_request_handler(cx.weak_entity(), Self::handle_tail_claude_channel_inbox);
        session.add_request_handler(cx.weak_entity(), Self::handle_get_remote_profiling_data);

        session.add_entity_request_handler(Self::handle_add_worktree);
        session.add_request_handler(cx.weak_entity(), Self::handle_remove_worktree);

        session.add_entity_request_handler(Self::handle_open_buffer_by_path);
        session.add_entity_request_handler(Self::handle_open_new_buffer);
        session.add_entity_request_handler(Self::handle_find_search_candidates);
        session.add_entity_request_handler(Self::handle_open_server_settings);
        session.add_entity_request_handler(Self::handle_get_directory_environment);
        session.add_entity_request_handler(Self::handle_get_terminal_shell);
        session.add_entity_message_handler(Self::handle_toggle_lsp_logs);
        session.add_entity_request_handler(Self::handle_open_image_by_path);
        session.add_entity_request_handler(Self::handle_trust_worktrees);
        session.add_entity_request_handler(Self::handle_restrict_worktrees);
        session.add_entity_request_handler(Self::handle_download_file_by_path);

        session.add_entity_message_handler(Self::handle_find_search_candidates_cancel);
        session.add_entity_request_handler(BufferStore::handle_update_buffer);
        session.add_entity_message_handler(BufferStore::handle_close_buffer);

        session.add_request_handler(
            extensions.downgrade(),
            HeadlessExtensionStore::handle_sync_extensions,
        );
        session.add_request_handler(
            extensions.downgrade(),
            HeadlessExtensionStore::handle_install_extension,
        );

        session.add_request_handler(cx.weak_entity(), Self::handle_spawn_kernel);
        session.add_request_handler(cx.weak_entity(), Self::handle_kill_kernel);

        BufferStore::init(&session);
        WorktreeStore::init(&session);
        SettingsObserver::init(&session);
        LspStore::init(&session);
        TaskStore::init(Some(&session));
        ToolchainStore::init(&session);
        DapStore::init(&session, cx);
        // todo(debugger): Re init breakpoint store when we set it up for collab
        BreakpointStore::init(&session);
        GitStore::init(&session);
        AgentServerStore::init_headless(&session);
        ContextServerStore::init_headless(&session);

        let (search_buffer_batches, batches) = async_channel::bounded::<SearchBufferBatch>(1);
        let search_buffer_sender = cx.spawn({
            let buffer_store = buffer_store.clone();
            let client = session.clone();
            async move |_, cx| {
                while let Ok(batch) = batches.recv().await {
                    let result = async {
                        let mut buffer_ids = Vec::new();
                        let mut unacknowledged_bytes = 0;
                        for buffer in &batch.buffers {
                            if batch.completion.is_canceled() {
                                break;
                            }
                            let (buffer_id, transferred_bytes, transfer) =
                                buffer_store.update(cx, |store, cx| {
                                    let buffer_id = buffer.read(cx).remote_id();
                                    let transferred_bytes = if store.is_shared(buffer_id, cx) {
                                        0
                                    } else {
                                        buffer.read(cx).len()
                                    };
                                    let transfer = store.create_buffer_for_peer(
                                        buffer,
                                        REMOTE_SERVER_PEER_ID,
                                        cx,
                                    );
                                    (buffer_id, transferred_bytes, transfer)
                                });
                            transfer.await?;
                            buffer_ids.push(buffer_id.to_proto());
                            unacknowledged_bytes += transferred_bytes;
                            if unacknowledged_bytes >= MAX_UNACKNOWLEDGED_SEARCH_BYTES {
                                Self::send_search_candidates(
                                    &client,
                                    &batch,
                                    mem::take(&mut buffer_ids),
                                )
                                .await?;
                                unacknowledged_bytes = 0;
                            }
                        }
                        if !buffer_ids.is_empty() {
                            Self::send_search_candidates(&client, &batch, buffer_ids).await?;
                        }
                        anyhow::Ok(())
                    }
                    .await;

                    batch.completion.send(result).ok();
                }
            }
        });

        HeadlessProject {
            next_entry_id: Default::default(),
            session,
            settings_observer,
            fs,
            worktree_store,
            buffer_store,
            lsp_store,
            task_store,
            dap_store,
            breakpoint_store,
            agent_server_store,
            context_server_store,
            languages,
            extensions,
            git_store,
            environment,
            profiling_collector: gpui::ProfilingCollector::new(startup_time),
            _toolchain_store: toolchain_store,
            kernels: Default::default(),
            search_buffer_batches,
            _search_buffer_sender: search_buffer_sender,
            port_forwards,
        }
    }

    fn on_buffer_event(
        &mut self,
        buffer: Entity<Buffer>,
        event: &BufferEvent,
        cx: &mut Context<Self>,
    ) {
        if let BufferEvent::Operation {
            operation,
            is_local: true,
        } = event
        {
            cx.background_spawn(self.session.request(proto::UpdateBuffer {
                project_id: REMOTE_SERVER_PROJECT_ID,
                buffer_id: buffer.read(cx).remote_id().to_proto(),
                operations: vec![serialize_operation(operation)],
            }))
            .detach()
        }
    }

    fn on_lsp_store_event(
        &mut self,
        lsp_store: Entity<LspStore>,
        event: &LspStoreEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            LspStoreEvent::LanguageServerAdded(id, name, worktree_id) => {
                let log_store = cx
                    .try_global::<GlobalLogStore>()
                    .map(|lsp_logs| lsp_logs.0.clone());
                if let Some(log_store) = log_store {
                    log_store.update(cx, |log_store, cx| {
                        log_store.add_language_server(
                            LanguageServerKind::LocalSsh {
                                lsp_store: self.lsp_store.downgrade(),
                            },
                            *id,
                            Some(name.clone()),
                            *worktree_id,
                            lsp_store.read(cx).language_server_for_id(*id),
                            cx,
                        );
                    });
                }
            }
            LspStoreEvent::SupplementaryLanguageServerAdded(id, name) => {
                let log_store = cx
                    .try_global::<GlobalLogStore>()
                    .map(|lsp_logs| lsp_logs.0.clone());
                if let Some(log_store) = log_store {
                    log_store.update(cx, |log_store, cx| {
                        log_store.add_language_server(
                            LanguageServerKind::LocalSsh {
                                lsp_store: self.lsp_store.downgrade(),
                            },
                            *id,
                            Some(name.clone()),
                            None,
                            lsp_store.read(cx).language_server_for_id(*id),
                            cx,
                        );
                    });
                }
            }
            LspStoreEvent::LanguageServerRemoved(id)
            | LspStoreEvent::SupplementaryLanguageServerRemoved(id) => {
                let log_store = cx
                    .try_global::<GlobalLogStore>()
                    .map(|lsp_logs| lsp_logs.0.clone());
                if let Some(log_store) = log_store {
                    let server_key = LanguageServerLogKey::new(
                        LanguageServerKind::LocalSsh {
                            lsp_store: self.lsp_store.downgrade(),
                        },
                        *id,
                    );
                    log_store.update(cx, |log_store, cx| {
                        log_store.remove_language_server(&server_key, cx);
                    });
                }
                self.session
                    .send(proto::UpdateLanguageServer {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        server_name: None,
                        language_server_id: id.to_proto(),
                        variant: Some(proto::update_language_server::Variant::Removed(
                            proto::ServerRemoved {},
                        )),
                    })
                    .log_err();
            }
            LspStoreEvent::LanguageServerUpdate {
                message: proto::update_language_server::Variant::MetadataUpdated(_),
                ..
            } => {}
            LspStoreEvent::LanguageServerUpdate {
                language_server_id,
                name,
                message,
            } => {
                self.session
                    .send(proto::UpdateLanguageServer {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        server_name: name.as_ref().map(|name| name.to_string()),
                        language_server_id: language_server_id.to_proto(),
                        variant: Some(message.clone()),
                    })
                    .log_err();
            }
            LspStoreEvent::Notification(message) => {
                self.session
                    .send(proto::Toast {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        notification_id: "lsp".to_string(),
                        message: message.clone(),
                    })
                    .log_err();
            }
            LspStoreEvent::LanguageServerShowDocument(show_document_request) => {
                let request = self
                    .session
                    .request(proto::LanguageServerShowDocumentRequest {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        uri: show_document_request.uri.as_str().to_owned(),
                        external: show_document_request.external,
                        take_focus: show_document_request.take_focus,
                        selection_start: show_document_request.selection.map(|selection| {
                            proto::PointUtf16 {
                                row: selection.start.line,
                                column: selection.start.character,
                            }
                        }),
                        selection_end: show_document_request.selection.map(|selection| {
                            proto::PointUtf16 {
                                row: selection.end.line,
                                column: selection.end.character,
                            }
                        }),
                    });
                let show_document_request = show_document_request.clone();
                cx.background_spawn(async move {
                    show_document_request.respond(request.await.is_ok());
                })
                .detach();
            }
            LspStoreEvent::LanguageServerPrompt(prompt) => {
                let request = self.session.request(proto::LanguageServerPromptRequest {
                    project_id: REMOTE_SERVER_PROJECT_ID,
                    actions: prompt
                        .actions
                        .iter()
                        .map(|action| action.title.to_string())
                        .collect(),
                    level: Some(prompt_to_proto(prompt)),
                    lsp_name: prompt.lsp_name.clone(),
                    message: prompt.message.clone(),
                });
                let prompt = prompt.clone();
                cx.background_spawn(async move {
                    let response = request.await?;
                    if let Some(action_response) = response.action_response {
                        prompt.respond(action_response as usize).await;
                    }
                    anyhow::Ok(())
                })
                .detach();
            }
            _ => {}
        }
    }

    pub async fn handle_add_worktree(
        this: Entity<Self>,
        message: TypedEnvelope<proto::AddWorktree>,
        mut cx: AsyncApp,
    ) -> Result<proto::AddWorktreeResponse> {
        use client::ErrorCodeExt;
        let fs = this.read_with(&cx, |this, _| this.fs.clone());
        let path = PathBuf::from(shellexpand::tilde(&message.payload.path).to_string());

        let canonicalized = match fs.canonicalize(&path).await {
            Ok(path) => path,
            Err(e) => {
                let mut parent = path
                    .parent()
                    .ok_or(e)
                    .with_context(|| format!("{path:?} does not exist"))?;
                if parent == Path::new("") {
                    parent = util::paths::home_dir();
                }
                let parent = fs.canonicalize(parent).await.map_err(|_| {
                    anyhow!(
                        proto::ErrorCode::DevServerProjectPathDoesNotExist
                            .with_tag("path", path.to_string_lossy().as_ref())
                    )
                })?;
                if let Some(file_name) = path.file_name() {
                    parent.join(file_name)
                } else {
                    parent
                }
            }
        };
        let next_worktree_id = this
            .update(&mut cx, |this, cx| {
                this.worktree_store
                    .update(cx, |worktree_store, _| worktree_store.next_worktree_id())
            })
            .await?;
        let worktree = this
            .read_with(&cx.clone(), |this, _| {
                Worktree::local(
                    Arc::from(canonicalized.as_path()),
                    message.payload.visible,
                    this.fs.clone(),
                    this.next_entry_id.clone(),
                    true,
                    next_worktree_id,
                    &mut cx,
                )
            })
            .await?;

        let response = this.read_with(&cx, |_, cx| {
            let worktree = worktree.read(cx);
            proto::AddWorktreeResponse {
                worktree_id: worktree.id().to_proto(),
                canonicalized_path: canonicalized.to_string_lossy().into_owned(),
                root_repo_common_dir: worktree
                    .root_repo_common_dir()
                    .map(|p| p.to_string_lossy().into_owned()),
                root_repo_is_linked_worktree: worktree.root_repo_is_linked_worktree(),
            }
        });

        // We spawn this asynchronously, so that we can send the response back
        // *before* `worktree_store.add()` can send out UpdateProject requests
        // to the client about the new worktree.
        //
        // That lets the client manage the reference/handles of the newly-added
        // worktree, before getting interrupted by an UpdateProject request.
        //
        // This fixes the problem of the client sending the AddWorktree request,
        // headless project sending out a project update, client receiving it
        // and immediately dropping the reference of the new client, causing it
        // to be dropped on the headless project, and the client only then
        // receiving a response to AddWorktree.
        cx.spawn(async move |cx| {
            this.update(cx, |this, cx| {
                this.worktree_store.update(cx, |worktree_store, cx| {
                    worktree_store.add(&worktree, cx);
                });
            });
        })
        .detach();

        Ok(response)
    }

    pub async fn handle_remove_worktree(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::RemoveWorktree>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let worktree_id = WorktreeId::from_proto(envelope.payload.worktree_id);
        this.update(&mut cx, |this, cx| {
            this.worktree_store.update(cx, |worktree_store, cx| {
                worktree_store.remove_worktree(worktree_id, cx);
            });
        });
        Ok(proto::Ack {})
    }

    pub async fn handle_open_buffer_by_path(
        this: Entity<Self>,
        message: TypedEnvelope<proto::OpenBufferByPath>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenBufferResponse> {
        let worktree_id = WorktreeId::from_proto(message.payload.worktree_id);
        let path = RelPath::from_unix_str(&message.payload.path)?.into();
        let (buffer_store, buffer) = this.update(&mut cx, |this, cx| {
            let buffer_store = this.buffer_store.clone();
            let buffer = this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.open_buffer(ProjectPath { worktree_id, path }, cx)
            });
            (buffer_store, buffer)
        });

        let buffer = buffer.await?;
        let buffer_id = buffer.read_with(&cx, |b, _| b.remote_id());
        buffer_store.update(&mut cx, |buffer_store, cx| {
            buffer_store
                .create_buffer_for_peer(&buffer, REMOTE_SERVER_PEER_ID, cx)
                .detach_and_log_err(cx);
        });

        Ok(proto::OpenBufferResponse {
            buffer_id: buffer_id.to_proto(),
        })
    }

    pub async fn handle_open_image_by_path(
        this: Entity<Self>,
        message: TypedEnvelope<proto::OpenImageByPath>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenImageResponse> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let worktree_id = WorktreeId::from_proto(message.payload.worktree_id);
        let path = RelPath::from_unix_str(&message.payload.path)?;
        let project_id = message.payload.project_id;
        use proto::create_image_for_peer::Variant;

        let (worktree_store, session) = this.read_with(&cx, |this, _| {
            (this.worktree_store.clone(), this.session.clone())
        });

        let worktree = worktree_store
            .read_with(&cx, |store, cx| store.worktree_for_id(worktree_id, cx))
            .context("worktree not found")?;

        let load_task = worktree.update(&mut cx, |worktree, cx| {
            worktree.load_binary_file(path.as_ref(), cx)
        });

        let loaded_file = load_task.await?;
        let content = loaded_file.content;
        let file = loaded_file.file;

        let proto_file = worktree.read_with(&cx, |_worktree, cx| file.to_proto(cx));
        let image_id =
            ImageId::from(NonZeroU64::new(NEXT_ID.fetch_add(1, Ordering::Relaxed)).unwrap());

        let format = image::guess_format(&content)
            .map(|f| format!("{:?}", f).to_lowercase())
            .unwrap_or_else(|_| "unknown".to_string());

        let state = proto::ImageState {
            id: image_id.to_proto(),
            file: Some(proto_file),
            content_size: content.len() as u64,
            format,
        };

        session.send(proto::CreateImageForPeer {
            project_id,
            peer_id: Some(REMOTE_SERVER_PEER_ID),
            variant: Some(Variant::State(state)),
        })?;

        const CHUNK_SIZE: usize = 1024 * 1024; // 1MB chunks
        for chunk in content.chunks(CHUNK_SIZE) {
            session.send(proto::CreateImageForPeer {
                project_id,
                peer_id: Some(REMOTE_SERVER_PEER_ID),
                variant: Some(Variant::Chunk(proto::ImageChunk {
                    image_id: image_id.to_proto(),
                    data: chunk.to_vec(),
                })),
            })?;
        }

        Ok(proto::OpenImageResponse {
            image_id: image_id.to_proto(),
        })
    }

    pub async fn handle_trust_worktrees(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::TrustWorktrees>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let trusted_worktrees = cx
            .update(|cx| TrustedWorktrees::try_get_global(cx))
            .context("missing trusted worktrees")?;
        let worktree_store = this.read_with(&cx, |project, _| project.worktree_store.clone());
        trusted_worktrees.update(&mut cx, |trusted_worktrees, cx| {
            trusted_worktrees.trust(
                &worktree_store,
                envelope
                    .payload
                    .trusted_paths
                    .into_iter()
                    .filter_map(PathTrust::from_proto)
                    .collect(),
                cx,
            );
        });
        Ok(proto::Ack {})
    }

    pub async fn handle_restrict_worktrees(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::RestrictWorktrees>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let trusted_worktrees = cx
            .update(|cx| TrustedWorktrees::try_get_global(cx))
            .context("missing trusted worktrees")?;
        let worktree_store = this.read_with(&cx, |project, _| project.worktree_store.downgrade());
        trusted_worktrees.update(&mut cx, |trusted_worktrees, cx| {
            let restricted_paths = envelope
                .payload
                .worktree_ids
                .into_iter()
                .map(WorktreeId::from_proto)
                .map(PathTrust::Worktree)
                .collect::<HashSet<_>>();
            trusted_worktrees.restrict(worktree_store, restricted_paths, cx);
        });
        Ok(proto::Ack {})
    }

    pub async fn handle_download_file_by_path(
        this: Entity<Self>,
        message: TypedEnvelope<proto::DownloadFileByPath>,
        mut cx: AsyncApp,
    ) -> Result<proto::DownloadFileResponse> {
        log::debug!(
            "handle_download_file_by_path: received request: {:?}",
            message.payload
        );

        let worktree_id = WorktreeId::from_proto(message.payload.worktree_id);
        let path = RelPath::from_unix_str(&message.payload.path)?;
        let project_id = message.payload.project_id;
        let file_id = message.payload.file_id;
        log::debug!(
            "handle_download_file_by_path: worktree_id={:?}, path={:?}, file_id={}",
            worktree_id,
            path,
            file_id
        );
        use proto::create_file_for_peer::Variant;

        let (worktree_store, session): (Entity<WorktreeStore>, AnyProtoClient) = this
            .read_with(&cx, |this, _| {
                (this.worktree_store.clone(), this.session.clone())
            });

        let worktree = worktree_store
            .read_with(&cx, |store, cx| store.worktree_for_id(worktree_id, cx))
            .context("worktree not found")?;

        let download_task = worktree.update(&mut cx, |worktree: &mut Worktree, cx| {
            worktree.load_binary_file(path.as_ref(), cx)
        });

        let downloaded_file = download_task.await?;
        let content = downloaded_file.content;
        let file = downloaded_file.file;
        log::debug!(
            "handle_download_file_by_path: file loaded, content_size={}",
            content.len()
        );

        let proto_file = worktree.read_with(&cx, |_worktree: &Worktree, cx| file.to_proto(cx));
        log::debug!(
            "handle_download_file_by_path: using client-provided file_id={}",
            file_id
        );

        let state = proto::FileState {
            id: file_id,
            file: Some(proto_file),
            content_size: content.len() as u64,
        };

        log::debug!("handle_download_file_by_path: sending State message");
        session.send(proto::CreateFileForPeer {
            project_id,
            peer_id: Some(REMOTE_SERVER_PEER_ID),
            variant: Some(Variant::State(state)),
        })?;

        const CHUNK_SIZE: usize = 1024 * 1024; // 1MB chunks
        let num_chunks = content.len().div_ceil(CHUNK_SIZE);
        log::debug!(
            "handle_download_file_by_path: sending {} chunks",
            num_chunks
        );
        for (i, chunk) in content.chunks(CHUNK_SIZE).enumerate() {
            log::trace!(
                "handle_download_file_by_path: sending chunk {}/{}, size={}",
                i + 1,
                num_chunks,
                chunk.len()
            );
            session.send(proto::CreateFileForPeer {
                project_id,
                peer_id: Some(REMOTE_SERVER_PEER_ID),
                variant: Some(Variant::Chunk(proto::FileChunk {
                    file_id,
                    data: chunk.to_vec(),
                })),
            })?;
        }

        log::debug!(
            "handle_download_file_by_path: returning file_id={}",
            file_id
        );
        Ok(proto::DownloadFileResponse { file_id })
    }

    pub async fn handle_open_new_buffer(
        this: Entity<Self>,
        _message: TypedEnvelope<proto::OpenNewBuffer>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenBufferResponse> {
        let (buffer_store, buffer) = this.update(&mut cx, |this, cx| {
            let buffer_store = this.buffer_store.clone();
            let buffer = this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.create_buffer(None, true, cx)
            });
            (buffer_store, buffer)
        });

        let buffer = buffer.await?;
        let buffer_id = buffer.read_with(&cx, |b, _| b.remote_id());
        buffer_store.update(&mut cx, |buffer_store, cx| {
            buffer_store
                .create_buffer_for_peer(&buffer, REMOTE_SERVER_PEER_ID, cx)
                .detach_and_log_err(cx);
        });

        Ok(proto::OpenBufferResponse {
            buffer_id: buffer_id.to_proto(),
        })
    }

    async fn handle_toggle_lsp_logs(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ToggleLspLogs>,
        cx: AsyncApp,
    ) -> Result<()> {
        let peer_id = envelope.original_sender_id.unwrap_or(envelope.sender_id);
        let server_id = LanguageServerId::from_proto(envelope.payload.server_id);
        let lsp_store = this.read_with(&cx, |this, _| this.lsp_store.downgrade());
        cx.update(|cx| {
            let log_store = cx
                .try_global::<GlobalLogStore>()
                .map(|global_log_store| global_log_store.0.clone())
                .context("lsp logs store is missing")?;
            let toggled_log_kind =
                match proto::toggle_lsp_logs::LogType::try_from(envelope.payload.log_type)
                    .ok()
                    .context("invalid log type")?
                {
                    proto::toggle_lsp_logs::LogType::Log => LogKind::Logs,
                    proto::toggle_lsp_logs::LogType::Trace => LogKind::Trace,
                    proto::toggle_lsp_logs::LogType::Rpc => LogKind::Rpc,
                };
            let server_key =
                LanguageServerLogKey::new(LanguageServerKind::LocalSsh { lsp_store }, server_id);
            log_store.update(cx, |log_store, cx| {
                log_store.set_downstream_log_stream(
                    &server_key,
                    peer_id,
                    toggled_log_kind,
                    envelope.payload.enabled,
                    cx,
                );
            });
            anyhow::Ok(())
        })?;

        Ok(())
    }

    async fn handle_open_server_settings(
        this: Entity<Self>,
        _: TypedEnvelope<proto::OpenServerSettings>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenBufferResponse> {
        let settings_path = paths::settings_file();
        let (worktree, path) = this
            .update(&mut cx, |this, cx| {
                this.worktree_store.update(cx, |worktree_store, cx| {
                    worktree_store.find_or_create_worktree(settings_path, false, cx)
                })
            })
            .await?;

        let (buffer, buffer_store) = this.update(&mut cx, |this, cx| {
            let buffer = this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.open_buffer(
                    ProjectPath {
                        worktree_id: worktree.read(cx).id(),
                        path,
                    },
                    cx,
                )
            });

            (buffer, this.buffer_store.clone())
        });

        let buffer = buffer.await?;

        let buffer_id = cx.update(|cx| {
            if buffer.read(cx).is_empty() {
                buffer.update(cx, |buffer, cx| {
                    buffer.edit([(0..0, initial_server_settings_content())], None, cx)
                });
            }

            let buffer_id = buffer.read(cx).remote_id();

            buffer_store.update(cx, |buffer_store, cx| {
                buffer_store
                    .create_buffer_for_peer(&buffer, REMOTE_SERVER_PEER_ID, cx)
                    .detach_and_log_err(cx);
            });

            buffer_id
        });

        Ok(proto::OpenBufferResponse {
            buffer_id: buffer_id.to_proto(),
        })
    }

    async fn handle_spawn_kernel(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::SpawnKernel>,
        cx: AsyncApp,
    ) -> Result<proto::SpawnKernelResponse> {
        let fs = this.update(&mut cx.clone(), |this, _| this.fs.clone());

        let mut ports = Vec::new();
        for _ in 0..5 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            ports.push(port);
        }

        let connection_info = serde_json::json!({
            "shell_port": ports[0],
            "iopub_port": ports[1],
            "stdin_port": ports[2],
            "control_port": ports[3],
            "hb_port": ports[4],
            "ip": "127.0.0.1",
            "key": uuid::Uuid::new_v4().to_string(),
            "transport": "tcp",
            "signature_scheme": "hmac-sha256",
            "kernel_name": envelope.payload.kernel_name,
        });

        let connection_file_content = serde_json::to_string_pretty(&connection_info)?;
        let kernel_id = uuid::Uuid::new_v4().to_string();

        let connection_file_path = std::env::temp_dir().join(format!("kernel-{}.json", kernel_id));
        fs.save(
            &connection_file_path,
            &connection_file_content.as_str().into(),
            language::LineEnding::Unix,
        )
        .await?;

        let working_directory = if envelope.payload.working_directory.is_empty() {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        } else {
            Some(envelope.payload.working_directory)
        };

        // Spawn kernel (Assuming python for now, or we'd need to parse kernelspec logic here or pass the command)

        // Spawn kernel
        let spawn_kernel = |binary: &str, args: &[String]| {
            let mut command = smol::process::Command::new(binary);

            if !args.is_empty() {
                for arg in args {
                    if arg == "{connection_file}" {
                        command.arg(&connection_file_path);
                    } else {
                        command.arg(arg);
                    }
                }
            } else {
                command
                    .arg("-m")
                    .arg("ipykernel_launcher")
                    .arg("-f")
                    .arg(&connection_file_path);
            }

            // This ensures subprocesses spawned from the kernel use the correct Python environment
            let python_bin_dir = std::path::Path::new(binary).parent();
            if let Some(bin_dir) = python_bin_dir {
                if let Some(path_var) = std::env::var_os("PATH") {
                    let mut paths = std::env::split_paths(&path_var).collect::<Vec<_>>();
                    paths.insert(0, bin_dir.to_path_buf());
                    if let Ok(new_path) = std::env::join_paths(paths) {
                        command.env("PATH", new_path);
                    }
                }

                if let Some(venv_root) = bin_dir.parent() {
                    command.env("VIRTUAL_ENV", venv_root.to_string_lossy().to_string());
                }
            }

            if let Some(wd) = &working_directory {
                command.current_dir(wd);
            }
            command.spawn()
        };

        // We need to manage the child process lifecycle
        let child = if !envelope.payload.command.is_empty() {
            spawn_kernel(&envelope.payload.command, &envelope.payload.args).context(format!(
                "failed to spawn kernel process (command: {})",
                envelope.payload.command
            ))?
        } else if let Some(venv_python) = working_directory
            .as_ref()
            .and_then(|wd| find_venv_python(wd))
        {
            let path_str = venv_python.to_string_lossy().to_string();
            spawn_kernel(&path_str, &[]).context(format!(
                "failed to spawn kernel process (venv: {})",
                path_str
            ))?
        } else {
            spawn_kernel("python3", &[])
                .or_else(|_| spawn_kernel("python", &[]))
                .context("failed to spawn kernel process (tried python3 and python)")?
        };

        this.update(&mut cx.clone(), |this, _cx| {
            this.kernels.insert(kernel_id.clone(), child);
        });

        Ok(proto::SpawnKernelResponse {
            kernel_id,
            connection_file: connection_file_content,
        })
    }

    async fn handle_kill_kernel(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::KillKernel>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let kernel_id = envelope.payload.kernel_id;
        let child = this.update(&mut cx, |this, _| this.kernels.remove(&kernel_id));
        if let Some(mut child) = child {
            child.kill().log_err();
        }
        Ok(proto::Ack {})
    }

    async fn handle_find_search_candidates(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::FindSearchCandidates>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let peer_id = envelope.original_sender_id.unwrap_or(envelope.sender_id);
        let message = envelope.payload;
        let query = SearchQuery::from_proto(
            message.query.context("missing query field")?,
            PathStyle::local(),
        )?;

        let project_id = message.project_id;
        let buffer_store = this.read_with(&cx, |this, _| this.buffer_store.clone());
        let handle = message.handle;
        let client = this.read_with(&cx, |project, _| project.session.clone());
        let search_buffer_batches =
            this.read_with(&cx, |project, _| project.search_buffer_batches.clone());
        let task = cx.spawn(async move |cx| {
            let results = this.update(cx, |this, cx| {
                project::Search::local(
                    this.fs.clone(),
                    this.buffer_store.clone(),
                    this.worktree_store.clone(),
                    message.limit as _,
                    cx,
                )
                .into_handle(query, cx)
                .matching_buffers(cx)
            });
            let mut batches = std::pin::pin!(
                results
                    .rx
                    .map(|(buffer, _)| buffer)
                    .ready_chunks(MAX_SEARCH_CANDIDATES_PER_BATCH)
            );
            while let Some(buffers) = batches.next().await {
                let (completion, completed) = oneshot::channel();
                search_buffer_batches
                    .send(SearchBufferBatch {
                        buffers,
                        handle,
                        peer_id,
                        project_id,
                        completion,
                    })
                    .await?;
                completed.await??;
            }

            client
                .request(proto::FindSearchCandidatesChunk {
                    handle,
                    peer_id: Some(peer_id),
                    project_id,
                    variant: Some(proto::find_search_candidates_chunk::Variant::Done(
                        proto::FindSearchCandidatesDone {},
                    )),
                })
                .await?;
            anyhow::Ok(())
        });
        buffer_store.update(&mut cx, |store, _| {
            store.register_ongoing_project_search((peer_id, handle), task);
        });

        Ok(proto::Ack {})
    }

    async fn send_search_candidates(
        client: &AnyProtoClient,
        batch: &SearchBufferBatch,
        buffer_ids: Vec<u64>,
    ) -> Result<()> {
        client
            .request(proto::FindSearchCandidatesChunk {
                handle: batch.handle,
                peer_id: Some(batch.peer_id),
                project_id: batch.project_id,
                variant: Some(proto::find_search_candidates_chunk::Variant::Matches(
                    proto::FindSearchCandidatesMatches { buffer_ids },
                )),
            })
            .await?;
        Ok(())
    }

    // Goes from client to host.
    async fn handle_find_search_candidates_cancel(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::FindSearchCandidatesCancelled>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        let buffer_store = this.read_with(&mut cx, |this, _| this.buffer_store.clone());
        BufferStore::handle_find_search_candidates_cancel(buffer_store, envelope, cx).await
    }

    async fn handle_list_remote_directory(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ListRemoteDirectory>,
        cx: AsyncApp,
    ) -> Result<proto::ListRemoteDirectoryResponse> {
        let fs = cx.read_entity(&this, |this, _| this.fs.clone());
        let expanded = PathBuf::from(shellexpand::tilde(&envelope.payload.path).to_string());
        let check_info = envelope
            .payload
            .config
            .as_ref()
            .is_some_and(|config| config.is_dir);

        let mut entries = Vec::new();
        let mut entry_info = Vec::new();
        let mut response = fs.read_dir(&expanded).await?;
        while let Some(path) = response.next().await {
            let path = path?;
            if let Some(file_name) = path.file_name() {
                entries.push(file_name.to_string_lossy().into_owned());
                if check_info {
                    let is_dir = fs.is_dir(&path).await;
                    entry_info.push(proto::EntryInfo { is_dir });
                }
            }
        }
        Ok(proto::ListRemoteDirectoryResponse {
            entries,
            entry_info,
        })
    }

    async fn handle_get_path_metadata(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetPathMetadata>,
        cx: AsyncApp,
    ) -> Result<proto::GetPathMetadataResponse> {
        let fs = cx.read_entity(&this, |this, _| this.fs.clone());
        let expanded = PathBuf::from(shellexpand::tilde(&envelope.payload.path).to_string());

        let metadata = fs.metadata(&expanded).await?;
        let is_dir = metadata.map(|metadata| metadata.is_dir).unwrap_or(false);
        let path = if envelope.payload.canonicalize && metadata.is_some() {
            fs.canonicalize(&expanded)
                .await?
                .to_str()
                .context("canonical file path is not valid UTF-8")?
                .to_owned()
        } else {
            expanded.to_string_lossy().into_owned()
        };

        Ok(proto::GetPathMetadataResponse {
            exists: metadata.is_some(),
            is_dir,
            path,
        })
    }

    async fn handle_shutdown_remote_server(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::ShutdownRemoteServer>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        cx.spawn(async move |cx| {
            cx.update(|cx| {
                // TODO: This is a hack, because in a headless project, shutdown isn't executed
                // when calling quit, but it should be.
                cx.shutdown();
                cx.quit();
            })
        })
        .detach();

        Ok(proto::Ack {})
    }

    pub async fn handle_ping(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::Ping>,
        _cx: AsyncApp,
    ) -> Result<proto::Ack> {
        log::debug!("Received ping from client");
        Ok(proto::Ack {})
    }

    async fn handle_get_processes(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::GetProcesses>,
        _cx: AsyncApp,
    ) -> Result<proto::GetProcessesResponse> {
        let mut processes = Vec::new();
        let refresh_kind = RefreshKind::nothing().with_processes(
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cmd(UpdateKind::Always),
        );

        for process in System::new_with_specifics(refresh_kind)
            .processes()
            .values()
        {
            let name = process.name().to_string_lossy().into_owned();
            let command = process
                .cmd()
                .iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect::<Vec<_>>();

            processes.push(proto::ProcessInfo {
                pid: process.pid().as_u32(),
                name,
                command,
            });
        }

        processes.sort_by_key(|p| p.name.clone());

        Ok(proto::GetProcessesResponse { processes })
    }

    async fn handle_get_listening_ports(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetListeningPorts>,
        cx: AsyncApp,
    ) -> Result<proto::GetListeningPortsResponse> {
        let connection_id = envelope.payload.connection_id;
        let worktree_roots: Vec<PathBuf> = cx.read_entity(&this, |this, cx| {
            this.worktree_store
                .read(cx)
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                .collect()
        });
        let registry_directory =
            remote::claude_sessions::claude_config_directory(paths::home_dir()).join("sessions");

        // Scanning reads files on Linux but shells out on the other platforms,
        // so it is kept off the thread that serves the rest of the session.
        let (ports, ephemeral_ports) = cx
            .background_spawn(async move {
                let sockets = remote::listening_ports::scan_listening_sockets().await?;
                let mut system = listening_port_system();
                let processes = listening_port_process_table(&system);
                // A registry that cannot be read leaves Claude ancestry unknown.
                // Ports can still match by their own working directory, and the
                // scan itself still succeeds.
                let registrations =
                    remote::claude_sessions::read_registrations(&registry_directory)
                        .log_err()
                        .unwrap_or_default();
                let mut marker_of = |process_id: u32| connection_marker_of(&mut system, process_id);
                let marker = connection_id.as_deref().map(|connection_id| {
                    remote::listening_ports::ConnectionMarker {
                        connection_id,
                        marker_of: &mut marker_of,
                    }
                });
                let ports = remote::listening_ports::attribute_listening_sockets(
                    sockets,
                    &processes,
                    &registrations,
                    &worktree_roots,
                    marker,
                );
                anyhow::Ok((ports, remote::listening_ports::ephemeral_port_range()))
            })
            .await?;

        Ok(proto::GetListeningPortsResponse {
            ports: ports
                .into_iter()
                .map(|(port, owner)| proto::ListeningPort {
                    not_worth_offering: Some(!remote::listening_ports::is_worth_offering(
                        port.port,
                        owner.process_name.as_deref(),
                        &ephemeral_ports,
                    )),
                    host: port.host,
                    port: u32::from(port.port),
                    pid: owner.process_id,
                    process_name: owner.process_name,
                    in_project: Some(owner.in_project),
                    claude_session_id: owner.claude_session_id,
                    claude_session_name: owner.claude_session_name,
                })
                .collect(),
        })
    }

    async fn handle_list_tmux_sessions(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::ListTmuxSessions>,
        cx: AsyncApp,
    ) -> Result<proto::ListTmuxSessionsResponse> {
        shell_environment_ready(&cx).await;
        // Listing shells out twice, so it is kept off the thread that serves
        // the rest of the session.
        let listing = cx
            .background_spawn(async move { remote::tmux_sessions::list_tmux_sessions().await })
            .await?;

        Ok(proto::ListTmuxSessionsResponse {
            tmux_available: listing.tmux_available,
            sessions: listing
                .sessions
                .into_iter()
                .map(|session| proto::TmuxSession {
                    name: session.name,
                    attached: session.attached,
                    window_count: session.window_count,
                    windows: session
                        .windows
                        .into_iter()
                        .map(|window| proto::TmuxWindow {
                            index: window.index,
                            name: window.name,
                            active: window.active,
                            id: window.id,
                            current_path: window.current_path,
                        })
                        .collect(),
                })
                .collect(),
        })
    }

    fn cache_ttl_code(cache_ttl: remote::claude_sessions::CacheTtl) -> u32 {
        match cache_ttl {
            remote::claude_sessions::CacheTtl::Unknown => 0,
            remote::claude_sessions::CacheTtl::FiveMinutes => 1,
            remote::claude_sessions::CacheTtl::OneHour => 2,
        }
    }

    async fn handle_list_claude_sessions(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ListClaudeSessions>,
        cx: AsyncApp,
    ) -> Result<proto::ListClaudeSessionsResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let project_root = envelope.payload.project_root.map(PathBuf::from);

        let session_summaries = cx
            .background_spawn({
                let home_directory = home_directory.clone();
                async move {
                    remote::claude_sessions::list_sessions(&home_directory, project_root.as_deref())
                        .await
                }
            })
            .await?;

        Ok(proto::ListClaudeSessionsResponse {
            sessions: session_summaries
                .into_iter()
                .map(|summary| {
                    let spend = summary.spend;
                    proto::ClaudeSession {
                        process_id: summary.session.process_id,
                        session_id: summary.session.session_id,
                        working_directory: summary
                            .session
                            .working_directory
                            .to_string_lossy()
                            .into_owned(),
                        version: summary.session.version,
                        name: summary.session.name,
                        status: summary.session.status,
                        updated_at: summary.session.updated_at,
                        tmux_target: summary.session.tmux_target,
                        transcript_path: summary
                            .transcript_path
                            .map(|transcript_path| transcript_path.to_string_lossy().into_owned()),
                        context_tokens: spend.map(|spend| spend.context_tokens).unwrap_or(0),
                        total_cost_usd: spend.and_then(|spend| spend.total_cost_usd),
                        bridge_session_id: summary.session.bridge_session_id,
                        started_at: summary.session.started_at,
                        last_answer_at_ms: spend.and_then(|spend| spend.last_answer_at_ms),
                        cache_ttl: spend
                            .map(|spend| Self::cache_ttl_code(spend.cache_ttl))
                            .unwrap_or(0),
                    }
                })
                .collect(),
            home_directory: home_directory.to_string_lossy().into_owned(),
            liveness_unavailable_reason: remote::claude_sessions::liveness_unavailable_reason()
                .map(str::to_string),
        })
    }

    async fn handle_list_claude_subagents(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ListClaudeSubagents>,
        cx: AsyncApp,
    ) -> Result<proto::ListClaudeSubagentsResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let session_id = envelope.payload.session_id;

        let subagents = cx
            .background_spawn({
                let home_directory = home_directory.clone();
                async move {
                    remote::claude_sessions::list_subagents(&home_directory, &session_id).await
                }
            })
            .await?;

        Ok(proto::ListClaudeSubagentsResponse {
            subagents: subagents.into_iter().map(claude_subagent_proto).collect(),
        })
    }

    async fn handle_list_claude_subagents_for_sessions(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ListClaudeSubagentsForSessions>,
        cx: AsyncApp,
    ) -> Result<proto::ListClaudeSubagentsForSessionsResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let session_ids = envelope.payload.session_ids;
        let known_fingerprint = envelope.payload.known_fingerprint;

        let by_session = cx
            .background_spawn({
                let home_directory = home_directory.clone();
                async move {
                    remote::claude_sessions::list_subagents_for_sessions(
                        &home_directory,
                        &session_ids,
                    )
                    .await
                }
            })
            .await?;

        Ok(subagent_listing_response(
            by_session
                .into_iter()
                .map(|(session_id, subagents)| proto::ClaudeSubagentsOfSession {
                    session_id,
                    subagents: subagents.into_iter().map(claude_subagent_proto).collect(),
                })
                .collect(),
            known_fingerprint,
        ))
    }

    async fn handle_list_claude_agents(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::ListClaudeAgents>,
        cx: AsyncApp,
    ) -> Result<proto::ListClaudeAgentsResponse> {
        let executor = cx.background_executor().clone();
        cx.background_spawn(async move {
            let agents = remote::claude_sessions::list_claude_agents(&executor).await?;
            Ok(proto::ListClaudeAgentsResponse {
                agents: agents
                    .into_iter()
                    .map(|agent| proto::ClaudeAgent {
                        id: agent.id,
                        kind: agent.kind,
                        state: agent.state,
                        status: agent.status,
                        waiting_for: agent.waiting_for,
                        pid: agent.process_id,
                        session_id: agent.session_id,
                        name: agent.name,
                        cwd: agent
                            .working_directory
                            .map(|path| path.to_string_lossy().into_owned()),
                        started_at: agent.started_at,
                    })
                    .collect(),
            })
        })
        .await
    }

    async fn handle_resume_claude_session(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ResumeClaudeSession>,
        cx: AsyncApp,
    ) -> Result<proto::ResumeClaudeSessionResponse> {
        let session_id = envelope.payload.session_id;
        let cwd = PathBuf::from(envelope.payload.cwd);
        let executor = cx.background_executor().clone();

        cx.background_spawn(async move {
            let output =
                remote::claude_sessions::resume_session_in_background(&session_id, &cwd, &executor)
                    .await?;
            Ok(proto::ResumeClaudeSessionResponse { output })
        })
        .await
    }

    async fn handle_run_claude_agent_command(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::RunClaudeAgentCommand>,
        cx: AsyncApp,
    ) -> Result<proto::RunClaudeAgentCommandResponse> {
        let args = envelope.payload.args;
        let cwd = PathBuf::from(envelope.payload.cwd);
        let executor = cx.background_executor().clone();

        cx.background_spawn(async move {
            let output =
                remote::claude_sessions::run_claude_agent_command(&args, &cwd, &executor).await?;
            Ok(proto::RunClaudeAgentCommandResponse { output })
        })
        .await
    }

    async fn handle_tail_claude_events(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::TailClaudeEvents>,
        cx: AsyncApp,
    ) -> Result<proto::TailClaudeEventsResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let session_id = envelope.payload.session_id;
        let tail_state = remote::claude_sessions::TailState {
            path: None,
            offset: envelope.payload.offset,
            pending: envelope.payload.pending,
        };

        cx.background_spawn(async move {
            let progress = remote::claude_sessions::read_events_tail(
                &home_directory,
                &session_id,
                tail_state,
            )?;
            Ok(proto::TailClaudeEventsResponse {
                path: progress
                    .path
                    .map(|path| path.to_string_lossy().into_owned()),
                start_offset: progress.start_offset,
                offset: progress.offset,
                pending: progress.pending,
                lines: progress.lines,
                restarted: progress.restarted,
            })
        })
        .await
    }

    async fn handle_read_claude_status(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ReadClaudeStatus>,
        cx: AsyncApp,
    ) -> Result<proto::ReadClaudeStatusResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let session_id = envelope.payload.session_id;

        cx.background_spawn(async move {
            Ok(proto::ReadClaudeStatusResponse {
                status_json: remote::claude_sessions::read_session_status(
                    &home_directory,
                    &session_id,
                )?,
            })
        })
        .await
    }

    async fn handle_install_claude_hooks(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::InstallClaudeHooks>,
        cx: AsyncApp,
    ) -> Result<proto::InstallClaudeHooksResponse> {
        let home_directory = paths::home_dir().to_path_buf();

        cx.background_spawn(async move {
            let outcome = remote::claude_sessions::install_zed_hooks(&home_directory)?;
            Ok(hook_install_response(outcome))
        })
        .await
    }

    async fn handle_uninstall_claude_hooks(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::UninstallClaudeHooks>,
        cx: AsyncApp,
    ) -> Result<proto::UninstallClaudeHooksResponse> {
        let home_directory = paths::home_dir().to_path_buf();

        cx.background_spawn(async move {
            remote::claude_sessions::uninstall_zed_hooks(&home_directory)?;
            Ok(proto::UninstallClaudeHooksResponse {})
        })
        .await
    }

    async fn handle_read_claude_keep_alive(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ReadClaudeKeepAlive>,
        cx: AsyncApp,
    ) -> Result<proto::ReadClaudeKeepAliveResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let session_ids = envelope.payload.session_ids;

        cx.background_spawn(async move {
            let records =
                remote::claude_sessions::read_keep_alive_records(&home_directory, &session_ids)?;
            Ok(proto::ReadClaudeKeepAliveResponse {
                records: records
                    .into_iter()
                    .map(keep_alive_record_to_proto)
                    .collect(),
            })
        })
        .await
    }

    async fn handle_write_claude_keep_alive(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::WriteClaudeKeepAlive>,
        cx: AsyncApp,
    ) -> Result<proto::WriteClaudeKeepAliveResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let request = envelope.payload;

        cx.background_spawn(async move {
            let write = remote::claude_sessions::write_keep_alive_record(
                &home_directory,
                &request.session_id,
                request.expected_revision,
                &request.state_json,
            )?;
            Ok(match write {
                remote::claude_sessions::KeepAliveWrite::Applied(record) => {
                    proto::WriteClaudeKeepAliveResponse {
                        applied: true,
                        record: Some(keep_alive_record_to_proto(record)),
                    }
                }
                remote::claude_sessions::KeepAliveWrite::Conflict(record) => {
                    proto::WriteClaudeKeepAliveResponse {
                        applied: false,
                        record: record.map(keep_alive_record_to_proto),
                    }
                }
            })
        })
        .await
    }

    async fn handle_compact_claude_session(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::CompactClaudeSession>,
        cx: AsyncApp,
    ) -> Result<proto::CompactClaudeSessionResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let session_id = envelope.payload.session_id;
        let executor = cx.background_executor().clone();

        cx.background_spawn(async move {
            remote::claude_sessions::compact_session(&home_directory, &session_id, &executor)
                .await?;
            Ok(proto::CompactClaudeSessionResponse {})
        })
        .await
    }

    async fn handle_claude_hooks_installed(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::ClaudeHooksInstalled>,
        cx: AsyncApp,
    ) -> Result<proto::ClaudeHooksInstalledResponse> {
        let home_directory = paths::home_dir().to_path_buf();

        cx.background_spawn(async move {
            Ok(proto::ClaudeHooksInstalledResponse {
                installed: remote::claude_sessions::zed_hooks_installed(&home_directory),
            })
        })
        .await
    }

    async fn handle_list_claude_session_files(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ListClaudeSessionFiles>,
        cx: AsyncApp,
    ) -> Result<proto::ListClaudeSessionFilesResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let session_id = envelope.payload.session_id;
        let directory = PathBuf::from(envelope.payload.directory);
        let query = envelope.payload.query;

        cx.background_spawn(async move {
            let directory = remote::claude_sessions::session_files_directory(
                &home_directory,
                &session_id,
                &directory,
            )?;
            Ok(proto::ListClaudeSessionFilesResponse {
                paths: remote::claude_sessions::list_files_under(&directory, &query),
            })
        })
        .await
    }

    async fn handle_write_claude_session_file(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::WriteClaudeSessionFile>,
        cx: AsyncApp,
    ) -> Result<proto::WriteClaudeSessionFileResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let name = envelope.payload.name;
        let contents = envelope.payload.contents;

        cx.background_spawn(async move {
            Ok(proto::WriteClaudeSessionFileResponse {
                path: remote::claude_sessions::write_pasted_file(
                    &home_directory,
                    &name,
                    &contents,
                )?,
            })
        })
        .await
    }

    async fn handle_list_claude_slash_commands(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ListClaudeSlashCommands>,
        cx: AsyncApp,
    ) -> Result<proto::ListClaudeSlashCommandsResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let project_root = envelope.payload.project_root.map(PathBuf::from);
        let session_id = envelope.payload.session_id;

        cx.background_spawn(async move {
            let project_root = remote::claude_sessions::slash_command_project_root(
                &home_directory,
                session_id.as_deref(),
                project_root.as_deref(),
            )?;
            let commands = remote::claude_sessions::list_slash_commands(
                &home_directory,
                project_root.as_deref(),
            );
            Ok(proto::ListClaudeSlashCommandsResponse {
                commands: commands
                    .into_iter()
                    .map(|command| proto::ClaudeSlashCommand {
                        name: command.name,
                        description: command.description,
                        argument_hint: command.argument_hint,
                        scope: match command.scope {
                            remote::claude_sessions::SlashCommandScope::Builtin => 0,
                            remote::claude_sessions::SlashCommandScope::Project => 1,
                            remote::claude_sessions::SlashCommandScope::User => 2,
                        },
                    })
                    .collect(),
            })
        })
        .await
    }

    async fn handle_tail_claude_transcript(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::TailClaudeTranscript>,
        cx: AsyncApp,
    ) -> Result<proto::TailClaudeTranscriptResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let request = envelope.payload;
        let window = request
            .window
            .filter(|window| *window > 0)
            .unwrap_or(u64::MAX);

        // A subagent tail goes through its own function, which names the file from the
        // three ids on every read. Handing the resolved path to `read_transcript_tail`
        // instead would answer with the session's main conversation under the agent's
        // name whenever the agent's file went away between resolving and reading it.
        let progress = match request.agent_id {
            Some(agent_id) => {
                let tail_state = remote::claude_sessions::TailState {
                    path: None,
                    offset: request.offset,
                    pending: request.pending,
                };
                let session_id = request.session_id;
                let workflow_run_id = request.workflow_run_id;
                cx.background_spawn(async move {
                    remote::claude_sessions::read_subagent_transcript_tail_within(
                        &home_directory,
                        &session_id,
                        &agent_id,
                        workflow_run_id.as_deref(),
                        tail_state,
                        window,
                    )
                })
                .await?
            }
            None => {
                let path = tail_target(&request, &home_directory)?;
                let tail_state = remote::claude_sessions::TailState {
                    path,
                    offset: request.offset,
                    pending: request.pending,
                };
                cx.background_spawn(async move {
                    remote::claude_sessions::read_transcript_tail_within(
                        &home_directory,
                        &request.session_id,
                        tail_state,
                        window,
                    )
                })
                .await?
            }
        };

        Ok(proto::TailClaudeTranscriptResponse {
            path: progress
                .path
                .map(|path| path.to_string_lossy().into_owned()),
            start_offset: progress.start_offset,
            offset: progress.offset,
            pending: progress.pending,
            lines: progress.lines,
            restarted: progress.restarted,
            skipped_bytes: progress.skipped_bytes,
        })
    }

    async fn handle_read_claude_file(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ReadClaudeFile>,
        cx: AsyncApp,
    ) -> Result<proto::ReadClaudeFileResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let request = envelope.payload;
        let file_path = PathBuf::from(request.path);

        match request.session_id.as_deref() {
            Some(session_id) => {
                validate_claude_attachment_path(&file_path, &home_directory, session_id)?
            }
            None => validate_claude_file_path(&file_path, &home_directory)?,
        }

        // An upper bound of 4 MiB prevents unbounded memory allocation if a client requests
        // an excessively large file. Because protobuf defaults unset numeric fields to 0,
        // max_bytes == 0 is interpreted as requesting the default maximum limit.
        const MAXIMUM_READ_BYTES: u64 = 4 * 1024 * 1024;
        let byte_limit = if request.max_bytes == 0 {
            MAXIMUM_READ_BYTES
        } else {
            request.max_bytes.min(MAXIMUM_READ_BYTES)
        };

        let (contents, truncated) = cx
            .background_spawn(async move {
                use std::io::Read as _;
                let mut file = std::fs::File::open(&file_path)?;
                let mut read_buffer = Vec::new();
                file.by_ref()
                    .take(byte_limit + 1)
                    .read_to_end(&mut read_buffer)?;
                let is_truncated = read_buffer.len() as u64 > byte_limit;
                if is_truncated {
                    read_buffer.truncate(byte_limit as usize);
                }
                Ok::<_, anyhow::Error>((read_buffer, is_truncated))
            })
            .await?;

        Ok(proto::ReadClaudeFileResponse {
            contents,
            truncated,
        })
    }

    async fn handle_claude_channel_status(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ClaudeChannelStatus>,
        cx: AsyncApp,
    ) -> Result<proto::ClaudeChannelStatusResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let claude_pid = envelope.payload.claude_pid;
        if claude_pid == 0 {
            anyhow::bail!("claude_pid must not be 0");
        }

        cx.background_spawn(async move {
            let status = remote::claude_sessions::channel_status(
                &home_directory,
                claude_pid,
                remote::claude_sessions::now_millis(),
            );
            Ok(proto::ClaudeChannelStatusResponse {
                live: status.live,
                heartbeat_at_ms: status.heartbeat_at_ms,
                server_pid: status.server_pid,
                features: status.features,
            })
        })
        .await
    }

    async fn handle_claude_channel_send(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ClaudeChannelSend>,
        cx: AsyncApp,
    ) -> Result<proto::ClaudeChannelSendResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let request = envelope.payload;
        if request.claude_pid == 0 {
            anyhow::bail!("claude_pid must not be 0");
        }
        if request.content.len() > remote::claude_sessions::CHANNEL_MESSAGE_MAX_BYTES {
            anyhow::bail!("message content exceeds 4 MiB");
        }

        cx.background_spawn(async move {
            let outbox_file = remote::claude_sessions::channel_send_message(
                &home_directory,
                request.claude_pid,
                &request.content,
            )?;
            Ok(proto::ClaudeChannelSendResponse { outbox_file })
        })
        .await
    }

    async fn handle_claude_channel_interrupt(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ClaudeChannelInterrupt>,
        cx: AsyncApp,
    ) -> Result<proto::ClaudeChannelInterruptResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let request = envelope.payload;
        if request.claude_pid == 0 {
            anyhow::bail!("claude_pid must not be 0");
        }
        if request.reason.chars().count()
            > remote::claude_sessions::CHANNEL_INTERRUPT_REASON_MAX_CHARS
        {
            anyhow::bail!(
                "interrupt reason exceeds {} characters",
                remote::claude_sessions::CHANNEL_INTERRUPT_REASON_MAX_CHARS
            );
        }

        cx.background_spawn(async move {
            let outbox_file = remote::claude_sessions::channel_interrupt(
                &home_directory,
                request.claude_pid,
                &request.reason,
            )?;
            Ok(proto::ClaudeChannelInterruptResponse { outbox_file })
        })
        .await
    }

    async fn handle_claude_channel_answer_permission(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::ClaudeChannelAnswerPermission>,
        cx: AsyncApp,
    ) -> Result<proto::ClaudeChannelAnswerPermissionResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let request = envelope.payload;
        if request.claude_pid == 0 {
            anyhow::bail!("claude_pid must not be 0");
        }

        cx.background_spawn(async move {
            let outbox_file = remote::claude_sessions::channel_answer_permission(
                &home_directory,
                request.claude_pid,
                &request.request_id,
                request.allow,
            )?;
            Ok(proto::ClaudeChannelAnswerPermissionResponse { outbox_file })
        })
        .await
    }

    async fn handle_tail_claude_channel_inbox(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::TailClaudeChannelInbox>,
        cx: AsyncApp,
    ) -> Result<proto::TailClaudeChannelInboxResponse> {
        let home_directory = paths::home_dir().to_path_buf();
        let request = envelope.payload;
        if request.claude_pid == 0 {
            anyhow::bail!("claude_pid must not be 0");
        }
        let tail_state = remote::claude_sessions::TailState {
            path: None,
            offset: request.offset,
            pending: request.pending,
        };

        cx.background_spawn(async move {
            let progress = remote::claude_sessions::read_channel_inbox_tail(
                &home_directory,
                request.claude_pid,
                tail_state,
            )?;
            Ok(proto::TailClaudeChannelInboxResponse {
                path: progress
                    .path
                    .map(|path| path.to_string_lossy().into_owned()),
                start_offset: progress.start_offset,
                offset: progress.offset,
                pending: progress.pending,
                lines: progress.lines,
                restarted: progress.restarted,
            })
        })
        .await
    }

    async fn handle_get_remote_profiling_data(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetRemoteProfilingData>,
        cx: AsyncApp,
    ) -> Result<proto::GetRemoteProfilingDataResponse> {
        let foreground_only = envelope.payload.foreground_only;

        let (deltas, now_nanos) = cx.update(|cx| {
            let timings = if foreground_only {
                vec![gpui::profiler::get_current_thread_timings(
                    TasksIncluded::OnlyCompleted,
                )]
            } else {
                gpui::profiler::get_all_timings(TasksIncluded::OnlyCompleted)
            };
            this.update(cx, |this, _cx| {
                let deltas = this.profiling_collector.collect_unseen(timings);
                let now_nanos = Instant::now()
                    .duration_since(this.profiling_collector.startup_time())
                    .as_nanos() as u64;
                (deltas, now_nanos)
            })
        });

        let threads = deltas
            .into_iter()
            .map(|delta| proto::RemoteProfilingThread {
                thread_name: delta.thread_name,
                thread_id: delta.thread_id,
                timings: delta
                    .new_timings
                    .into_iter()
                    .map(|t| proto::RemoteProfilingTiming {
                        location: Some(proto::RemoteProfilingLocation {
                            file: t.location.file.to_string(),
                            line: t.location.line,
                            column: t.location.column,
                        }),
                        start_nanos: t.start as u64,
                        duration_nanos: t.duration as u64,
                    })
                    .collect(),
            })
            .collect();

        Ok(proto::GetRemoteProfilingDataResponse { threads, now_nanos })
    }

    async fn handle_get_directory_environment(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetDirectoryEnvironment>,
        mut cx: AsyncApp,
    ) -> Result<proto::DirectoryEnvironment> {
        // The second unbounded wait on this connection, and the one a terminal is held
        // by: what is captured here is a login shell run in a directory, and which shell
        // that is, and what `direnv` it finds, are looked up on this process's `PATH`.
        shell_environment_ready(&cx).await;
        let shell = task::shell_from_proto(envelope.payload.shell.context("missing shell")?)?;
        let directory = PathBuf::from(envelope.payload.directory);
        let environment = this
            .update(&mut cx, |this, cx| {
                this.environment.update(cx, |environment, cx| {
                    environment.local_directory_environment(&shell, directory.into(), cx)
                })
            })
            .await
            .context("failed to get directory environment")?
            .into_iter()
            .collect();
        Ok(proto::DirectoryEnvironment { environment })
    }

    async fn handle_get_terminal_shell(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetTerminalShell>,
        cx: AsyncApp,
    ) -> Result<proto::GetTerminalShellResponse> {
        let worktree_id = envelope.payload.worktree_id.map(WorktreeId::from_proto);
        let shell = cx.update(|cx| {
            let settings_location = worktree_id.map(|worktree_id| SettingsLocation {
                worktree_id,
                path: RelPath::empty(),
            });
            TerminalSettings::get(settings_location, cx).shell.clone()
        });
        log::debug!("handle_get_terminal_shell: resolved remote terminal shell setting: {shell:?}");

        Ok(proto::GetTerminalShellResponse {
            shell: Some(task::shell_to_proto(shell)),
        })
    }
}

fn prompt_to_proto(
    prompt: &project::LanguageServerPromptRequest,
) -> proto::language_server_prompt_request::Level {
    match prompt.level {
        PromptLevel::Info => proto::language_server_prompt_request::Level::Info(
            proto::language_server_prompt_request::Info {},
        ),
        PromptLevel::Warning => proto::language_server_prompt_request::Level::Warning(
            proto::language_server_prompt_request::Warning {},
        ),
        PromptLevel::Critical => proto::language_server_prompt_request::Level::Critical(
            proto::language_server_prompt_request::Critical {},
        ),
    }
}

/// Every process this server can see, with what port attribution needs. The
/// whole table is read because the parent chain of a port's owner is not known
/// until it is walked.
fn listening_port_system() -> System {
    let refresh_kind = RefreshKind::nothing().with_processes(
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_cwd(UpdateKind::Always),
    );
    System::new_with_specifics(refresh_kind)
}

fn listening_port_process_table(
    system: &System,
) -> HashMap<u32, remote::listening_ports::ProcessDetails> {
    system
        .processes()
        .values()
        .map(|process| {
            (
                process.pid().as_u32(),
                remote::listening_ports::ProcessDetails {
                    parent_process_id: process.parent().map(|parent| parent.as_u32()),
                    name: process.name().to_string_lossy().into_owned(),
                    working_directory: process.cwd().map(Path::to_path_buf),
                },
            )
        })
        .collect()
}

/// Reads one process's `ZED_REMOTE_CONNECTION_ID`. Environments are read
/// only for the processes attribution asks about, the parent chains of socket
/// owners, rather than for the whole table on every scan. Another user's
/// process, or one that has exited, reads as unmarked.
///
/// On Linux the file is read directly: sysinfo's single-pid refresh still
/// lists every process in /proc before filtering, which a scan would repeat
/// for every ancestor it looks up.
#[cfg(target_os = "linux")]
fn connection_marker_of(_system: &mut System, process_id: u32) -> Option<String> {
    let environ = std::fs::read(format!("/proc/{process_id}/environ")).ok()?;
    remote::listening_ports::connection_marker_in_environ(&environ)
}

#[cfg(not(target_os = "linux"))]
fn connection_marker_of(system: &mut System, process_id: u32) -> Option<String> {
    let pid = sysinfo::Pid::from_u32(process_id);
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[pid]),
        false,
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_environ(UpdateKind::Always),
    );
    let prefix = format!("{}=", remote::listening_ports::REMOTE_CONNECTION_ID_ENV_VAR);
    system.process(pid)?.environ().iter().find_map(|entry| {
        entry
            .to_str()?
            .strip_prefix(prefix.as_str())
            .map(str::to_string)
    })
}

fn find_venv_python(working_directory: &str) -> Option<std::path::PathBuf> {
    let wd = std::path::Path::new(working_directory);
    for dir_name in &[".venv", "venv", ".env", "env"] {
        let venv_dir = wd.join(dir_name);
        let has_pyvenv_cfg = venv_dir.join("pyvenv.cfg").is_file();
        let has_activate = venv_dir.join("bin").join("activate").is_file();
        if has_pyvenv_cfg || has_activate {
            let python = venv_dir.join("bin").join("python");
            if python.is_file() {
                return Some(python);
            }
            let python3 = venv_dir.join("bin").join("python3");
            if python3.is_file() {
                return Some(python3);
            }
        }
    }
    None
}

/// Every client polls this listing about once a second per open session, and it is
/// usually the same as last time; a client that already holds it gets `unchanged`
/// instead of the whole listing again.
fn subagent_listing_response(
    mut by_session: Vec<proto::ClaudeSubagentsOfSession>,
    known_fingerprint: Option<u64>,
) -> proto::ListClaudeSubagentsForSessionsResponse {
    use proto::Message as _;
    use std::hash::Hasher as _;

    by_session.sort_by(|left, right| left.session_id.cmp(&right.session_id));
    let mut hasher = std::hash::DefaultHasher::new();
    for of_session in &by_session {
        hasher.write(&of_session.encode_length_delimited_to_vec());
    }
    let fingerprint = hasher.finish();

    let unchanged = known_fingerprint == Some(fingerprint);
    proto::ListClaudeSubagentsForSessionsResponse {
        by_session: if unchanged { Vec::new() } else { by_session },
        fingerprint: Some(fingerprint),
        unchanged,
    }
}

fn claude_subagent_proto(
    summary: remote::claude_sessions::SubagentSummary,
) -> proto::ClaudeSubagent {
    proto::ClaudeSubagent {
        agent_id: summary.agent_id,
        workflow_run_id: summary.workflow_run_id,
        agent_type: summary.meta.agent_type,
        description: summary.meta.description,
        tool_use_id: summary.meta.tool_use_id,
        spawn_depth: summary.meta.spawn_depth,
        model: summary.meta.model,
        workflow_phase: summary.meta.workflow_phase,
        transcript_path: Some(summary.transcript_path.to_string_lossy().into_owned()),
        size: summary.size,
        workflow_agent_finished: summary.workflow_agent_finished,
        task_agent_finished: summary.task_agent_finished,
        request_shape: summary.meta.request_shape.clone(),
    }
}

fn hook_install_response(
    outcome: remote::claude_sessions::HookInstallOutcome,
) -> proto::InstallClaudeHooksResponse {
    match outcome {
        remote::claude_sessions::HookInstallOutcome::AlreadyCurrent => {
            proto::InstallClaudeHooksResponse {
                outcome: proto::ClaudeHookInstallOutcome::AlreadyCurrent as i32,
                backup_path: None,
            }
        }
        remote::claude_sessions::HookInstallOutcome::ScriptsRefreshed => {
            proto::InstallClaudeHooksResponse {
                outcome: proto::ClaudeHookInstallOutcome::ScriptsRefreshed as i32,
                backup_path: None,
            }
        }
        remote::claude_sessions::HookInstallOutcome::Installed { backup_path } => {
            proto::InstallClaudeHooksResponse {
                outcome: proto::ClaudeHookInstallOutcome::Installed as i32,
                backup_path: backup_path.map(|path| path.to_string_lossy().into_owned()),
            }
        }
    }
}

// The path a tail is allowed to follow, which is only ever the transcript of the session
// the request names.
//
// A client sends back the path it is already following so that a replaced file can be
// noticed, but a path out of a request is not evidence of anything: the tail reads
// whatever path it is handed, so without this it would answer with the contents of any
// file the remote server can read, session key files included. A path that does not
// belong to this session is dropped rather than refused, because the session's real
// transcript is then located the same way the first request located it.
fn transcript_path_to_follow(
    path: Option<&str>,
    session_id: &str,
    home_directory: &Path,
) -> Option<PathBuf> {
    let path = PathBuf::from(path?);
    let projects_directory =
        remote::claude_sessions::claude_config_directory(home_directory).join("projects");
    let expected_file_name = format!("{session_id}.jsonl");

    let names_this_sessions_transcript = path
        .file_name()
        .is_some_and(|file_name| file_name == OsStr::new(&expected_file_name));
    if !path.is_absolute()
        || !path.starts_with(&projects_directory)
        || path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        || !names_this_sessions_transcript
    {
        return None;
    }

    Some(path)
}

// When an agent_id is provided, completely ignore any client-provided path.
// A path out of a request is not evidence of anything: the main session transcript
// tail accepts a client-provided path solely to detect if the file was replaced,
// whereas each subagent transcript path is resolved directly by the server via
// directory lookup at the cost of a single read_dir, so there is no reason to
// trust or follow a client-supplied path.
fn tail_target(
    request: &proto::TailClaudeTranscript,
    home_directory: &Path,
) -> Result<Option<PathBuf>> {
    if let Some(agent_id) = request.agent_id.as_deref() {
        let path = remote::claude_sessions::subagent_transcript_path(
            home_directory,
            &request.session_id,
            agent_id,
            request.workflow_run_id.as_deref(),
        )
        .ok_or_else(|| {
            anyhow!(
                "transcript for subagent {:?} in session {:?} not found",
                agent_id,
                request.session_id
            )
        })?;
        Ok(Some(path))
    } else {
        Ok(transcript_path_to_follow(
            request.path.as_deref(),
            &request.session_id,
            home_directory,
        ))
    }
}

fn keep_alive_record_to_proto(
    record: remote::claude_sessions::KeepAliveRecord,
) -> proto::ClaudeKeepAliveRecord {
    proto::ClaudeKeepAliveRecord {
        session_id: record.session_id,
        revision: record.revision,
        state_json: record.state_json,
    }
}

// The files this protocol may read back, which are the tool outputs Claude Code persists
// beside a transcript, under `~/.claude/projects`.
//
// The boundary is the projects directory rather than the whole of `~/.claude` because
// `~/.claude/sessions` holds the `<pid>.<sha256>.key` credential for each session's
// messaging socket, and a path out of a request is not evidence of anything: a boundary
// at `~/.claude` would answer a request for a key file with its contents. Requiring an
// absolute path with no parent traversal component ("..") is what makes the prefix check
// mean what it says.
fn validate_claude_file_path(path: &Path, home_directory: &Path) -> Result<()> {
    if !path.is_absolute() {
        anyhow::bail!("path must be absolute: {}", path.display());
    }
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        anyhow::bail!("path must not contain '..' components: {}", path.display());
    }
    let allowed_directory =
        remote::claude_sessions::claude_config_directory(home_directory).join("projects");
    if !path.starts_with(&allowed_directory) {
        anyhow::bail!(
            "path {} is outside the allowed directory {}",
            path.display(),
            allowed_directory.display()
        );
    }
    Ok(())
}

// The files a request naming a session may read back: the ones that session recorded as
// attachments live wherever it wrote them, so they are judged against that session's own
// working directory rather than against `~/.claude/projects`.
//
// The working directory is read from the session's registration here, never taken from
// the request: a boundary the requester names is not a boundary.
fn validate_claude_attachment_path(
    path: &Path,
    home_directory: &Path,
    session_id: &str,
) -> Result<()> {
    let working_directory =
        remote::claude_sessions::session_working_directory(home_directory, session_id)
            .with_context(|| format!("no session is registered as {session_id}"))?;

    anyhow::ensure!(
        remote::claude_sessions::attachment_is_readable(path, &working_directory),
        "path {} is outside the working directory of session {session_id}",
        path.display(),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn test_validate_claude_file_path() {
        let home_directory = PathBuf::from("/Users/testuser");

        // Positive case: absolute path within <home>/.claude/
        let valid_path = home_directory.join(".claude/projects/x/tool-results/a.txt");
        assert!(validate_claude_file_path(&valid_path, &home_directory).is_ok());

        // Negative case: relative path
        let relative_path = Path::new("projects/x/tool-results/a.txt");
        assert!(validate_claude_file_path(relative_path, &home_directory).is_err());

        // Negative case: relative path with leading .claude
        let relative_claude_path = Path::new(".claude/projects/x/tool-results/a.txt");
        assert!(validate_claude_file_path(relative_claude_path, &home_directory).is_err());

        // Negative case: path containing ".." component
        let parent_directory_path = home_directory.join(".claude/../.ssh/id_rsa");
        assert!(validate_claude_file_path(&parent_directory_path, &home_directory).is_err());

        let internal_traversal_path = home_directory.join(".claude/projects/x/../../id_rsa");
        assert!(validate_claude_file_path(&internal_traversal_path, &home_directory).is_err());

        // Negative case: path within user home but outside .claude
        let ssh_key_path = home_directory.join(".ssh/id_rsa");
        assert!(validate_claude_file_path(&ssh_key_path, &home_directory).is_err());

        // Negative case: system file outside user home
        let password_file_path = Path::new("/etc/passwd");
        assert!(validate_claude_file_path(password_file_path, &home_directory).is_err());
    }

    #[test]
    fn test_a_tail_only_follows_the_transcript_of_the_session_it_names() {
        let home_directory = PathBuf::from("/Users/testuser");
        let session = "095bcff6-b9a8-4584-a3c6-861f16c9a807";
        let transcript = home_directory
            .join(".claude/projects/-Users-testuser-work")
            .join(format!("{session}.jsonl"));

        assert_eq!(
            transcript_path_to_follow(transcript.to_str(), session, &home_directory),
            Some(transcript.clone()),
            "the session's own transcript is what a tail is for"
        );
        assert_eq!(
            transcript_path_to_follow(None, session, &home_directory),
            None,
            "a request with no path leaves the transcript to be located from the session id"
        );

        for rejected in [
            home_directory.join(".claude/sessions/17694.a66fc5e9.key"),
            home_directory.join(".ssh/id_rsa"),
            PathBuf::from("/etc/passwd"),
            home_directory.join(".claude/projects/x/../../.ssh/id_rsa"),
            home_directory.join(".claude/projects/x/another-session.jsonl"),
            // Right name, no traversal, wrong directory: only the prefix check rejects
            // these two, and the first of them is a session key file's neighbour.
            home_directory
                .join(".claude/sessions")
                .join(format!("{session}.jsonl")),
            PathBuf::from("/tmp").join(format!("{session}.jsonl")),
            // Only the parent-directory check stands between this and a key file: it is
            // under the projects directory lexically and it does carry the expected name.
            home_directory
                .join(".claude/projects/x/../../.claude/sessions")
                .join(format!("{session}.jsonl")),
            PathBuf::from(".claude/projects/x").join(format!("{session}.jsonl")),
        ] {
            assert_eq!(
                transcript_path_to_follow(rejected.to_str(), session, &home_directory),
                None,
                "a tail must not be talked into reading {}",
                rejected.display()
            );
        }
    }

    #[test]
    fn test_channel_handlers_reject_pid_zero_and_oversize_content() {
        let home = std::env::temp_dir().join(format!(
            "zed-channel-handler-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&home).expect("creating a temporary home");

        match remote::claude_sessions::channel_send_message(&home, 0, "hello") {
            Ok(name) => panic!("pid 0 must be refused, wrote {name}"),
            Err(error) => assert!(error.to_string().contains("claude_pid"), "got {error:#}"),
        }

        let too_large = "x".repeat(remote::claude_sessions::CHANNEL_MESSAGE_MAX_BYTES + 1);
        match remote::claude_sessions::channel_send_message(&home, 9, &too_large) {
            Ok(name) => panic!("oversize content must be refused, wrote {name}"),
            Err(error) => assert!(error.to_string().contains("4 MiB"), "got {error:#}"),
        }

        match remote::claude_sessions::channel_interrupt(&home, 0, "stop") {
            Ok(name) => panic!("pid 0 must be refused, wrote {name}"),
            Err(error) => assert!(error.to_string().contains("claude_pid"), "got {error:#}"),
        }
        let too_long = "x".repeat(remote::claude_sessions::CHANNEL_INTERRUPT_REASON_MAX_CHARS + 1);
        match remote::claude_sessions::channel_interrupt(&home, 9, &too_long) {
            Ok(name) => panic!("a 201-char reason must be refused, wrote {name}"),
            Err(error) => assert!(error.to_string().contains("200"), "got {error:#}"),
        }

        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn a_read_is_confined_to_the_directory_the_client_may_offer() {
        let home_directory = PathBuf::from("/Users/testuser");

        // Every path the panel can ask for: `persisted_output_is_loadable` only offers
        // one under `<home>/.claude/projects`, so nothing a client legitimately sends is
        // refused by a boundary drawn at the same directory.
        for offered in [
            home_directory.join(".claude/projects/-Users-testuser-work/tool-results/a.txt"),
            home_directory.join(".claude/projects/-Users-testuser-work/memory/notes.md"),
            home_directory.join(".claude/projects/-Users-testuser-work/095bcff6-b9a8-4584.jsonl"),
            home_directory.join(".claude/projects"),
        ] {
            assert!(
                validate_claude_file_path(&offered, &home_directory).is_ok(),
                "a file the panel offers to read must stay readable: {}",
                offered.display()
            );
        }

        // The session key file holds the credential for a session's messaging socket,
        // and nothing in this protocol has any reason to read it.
        for refused in [
            home_directory.join(".claude/sessions/17694.a66fc5e9.key"),
            home_directory.join(".claude/sessions/17694.a66fc5e9.json"),
            home_directory.join(".claude/.credentials.json"),
            home_directory.join(".claude/todos/4e2e3600.json"),
        ] {
            let outcome = validate_claude_file_path(&refused, &home_directory);
            assert!(
                outcome.is_err(),
                "reading {} must be refused, but validation answered {:?}",
                refused.display(),
                outcome
            );
        }
    }

    #[test]
    fn test_subagent_listing_is_sent_again_only_when_it_changes() {
        let of_session = |session_id: &str, agent_ids: &[&str]| proto::ClaudeSubagentsOfSession {
            session_id: session_id.to_string(),
            subagents: agent_ids
                .iter()
                .map(|agent_id| proto::ClaudeSubagent {
                    agent_id: agent_id.to_string(),
                    ..Default::default()
                })
                .collect(),
        };

        let first = subagent_listing_response(
            vec![of_session("b", &["agent-2"]), of_session("a", &["agent-1"])],
            None,
        );
        assert!(!first.unchanged);
        assert_eq!(first.by_session.len(), 2);
        let fingerprint = first
            .fingerprint
            .expect("a listing always carries its fingerprint");

        let same_in_another_order = subagent_listing_response(
            vec![of_session("a", &["agent-1"]), of_session("b", &["agent-2"])],
            Some(fingerprint),
        );
        assert!(same_in_another_order.unchanged);
        assert!(same_in_another_order.by_session.is_empty());
        assert_eq!(same_in_another_order.fingerprint, Some(fingerprint));

        let with_a_new_agent = subagent_listing_response(
            vec![
                of_session("a", &["agent-1", "agent-3"]),
                of_session("b", &["agent-2"]),
            ],
            Some(fingerprint),
        );
        assert!(!with_a_new_agent.unchanged);
        assert_eq!(with_a_new_agent.by_session.len(), 2);
        assert_ne!(with_a_new_agent.fingerprint, Some(fingerprint));

        let with_a_new_session = subagent_listing_response(
            vec![
                of_session("a", &["agent-1"]),
                of_session("b", &["agent-2"]),
                of_session("c", &[]),
            ],
            Some(fingerprint),
        );
        assert!(!with_a_new_session.unchanged);
        assert_eq!(with_a_new_session.by_session.len(), 3);
    }

    #[test]
    fn test_tail_target_when_agent_id_is_none_uses_client_path() {
        let home_directory = PathBuf::from("/Users/testuser");
        let session_id = "095bcff6-b9a8-4584-a3c6-861f16c9a807";
        let valid_main_transcript = home_directory
            .join(".claude/projects/-Users-testuser-work")
            .join(format!("{session_id}.jsonl"));

        let request_with_path = proto::TailClaudeTranscript {
            project_id: 1,
            session_id: session_id.to_string(),
            path: Some(valid_main_transcript.to_str().unwrap().to_string()),
            offset: 0,
            pending: Vec::new(),
            agent_id: None,
            workflow_run_id: None,
            window: None,
        };
        assert_eq!(
            tail_target(&request_with_path, &home_directory).unwrap(),
            Some(valid_main_transcript)
        );

        let request_without_path = proto::TailClaudeTranscript {
            project_id: 1,
            session_id: session_id.to_string(),
            path: None,
            offset: 0,
            pending: Vec::new(),
            agent_id: None,
            workflow_run_id: None,
            window: None,
        };
        assert_eq!(
            tail_target(&request_without_path, &home_directory).unwrap(),
            None
        );

        let request_with_invalid_path = proto::TailClaudeTranscript {
            project_id: 1,
            session_id: session_id.to_string(),
            path: Some("/etc/passwd".to_string()),
            offset: 0,
            pending: Vec::new(),
            agent_id: None,
            workflow_run_id: None,
            window: None,
        };
        assert_eq!(
            tail_target(&request_with_invalid_path, &home_directory).unwrap(),
            None
        );
    }

    #[test]
    fn test_tail_target_when_agent_id_is_some_ignores_client_path() {
        let temporary_directory = tempfile::tempdir().unwrap();
        let home_directory = temporary_directory.path();
        let session_id = "095bcff6-b9a8-4584-a3c6-861f16c9a807";
        let agent_id = "a1b2c3d4";

        let valid_main_transcript = home_directory
            .join(".claude/projects/-Users-testuser-work")
            .join(format!("{session_id}.jsonl"));

        // Flat subagent layout: .claude/projects/<project>/<session_id>/subagents/agent-<agent_id>.jsonl
        let subagent_directory = home_directory
            .join(".claude/projects/-Users-testuser-work")
            .join(session_id)
            .join("subagents");
        std::fs::create_dir_all(&subagent_directory).unwrap();
        let subagent_transcript = subagent_directory.join(format!("agent-{agent_id}.jsonl"));
        std::fs::write(&subagent_transcript, b"{}").unwrap();

        // When agent_id is present, client-provided path must be ignored even if it is a valid main transcript path
        let request = proto::TailClaudeTranscript {
            project_id: 1,
            session_id: session_id.to_string(),
            path: Some(valid_main_transcript.to_str().unwrap().to_string()),
            offset: 0,
            pending: Vec::new(),
            agent_id: Some(agent_id.to_string()),
            workflow_run_id: None,
            window: None,
        };

        let result = tail_target(&request, home_directory).unwrap();
        assert_eq!(
            result,
            Some(subagent_transcript),
            "when agent_id is present, client path must be ignored in favor of the subagent transcript"
        );

        // Workflow run layout: .claude/projects/<project>/<session_id>/subagents/workflows/<run_id>/agent-<agent_id>.jsonl
        let workflow_run_id = "wf-run-123";
        let workflow_directory = subagent_directory.join("workflows").join(workflow_run_id);
        std::fs::create_dir_all(&workflow_directory).unwrap();
        let workflow_transcript = workflow_directory.join("agent-wf-agent.jsonl");
        std::fs::write(&workflow_transcript, b"{}").unwrap();

        let workflow_request = proto::TailClaudeTranscript {
            project_id: 1,
            session_id: session_id.to_string(),
            path: Some(valid_main_transcript.to_str().unwrap().to_string()),
            offset: 0,
            pending: Vec::new(),
            agent_id: Some("wf-agent".to_string()),
            workflow_run_id: Some(workflow_run_id.to_string()),
            window: None,
        };

        let workflow_result = tail_target(&workflow_request, home_directory).unwrap();
        assert_eq!(
            workflow_result,
            Some(workflow_transcript),
            "when agent_id and workflow_run_id are present, client path must be ignored in favor of the workflow subagent transcript"
        );
    }

    #[test]
    fn test_tail_target_when_agent_id_cannot_be_resolved_returns_error() {
        let temporary_directory = tempfile::tempdir().unwrap();
        let home_directory = temporary_directory.path();
        let session_id = "095bcff6-b9a8-4584-a3c6-861f16c9a807";

        let valid_main_transcript = home_directory
            .join(".claude/projects/-Users-testuser-work")
            .join(format!("{session_id}.jsonl"));

        let request_nonexistent_agent = proto::TailClaudeTranscript {
            project_id: 1,
            session_id: session_id.to_string(),
            path: Some(valid_main_transcript.to_str().unwrap().to_string()),
            offset: 0,
            pending: Vec::new(),
            agent_id: Some("nonexistent".to_string()),
            workflow_run_id: None,
            window: None,
        };

        let result = tail_target(&request_nonexistent_agent, home_directory);
        assert!(
            result.is_err(),
            "resolving a nonexistent agent must return an error even if client passed a valid path"
        );

        let request_invalid_agent_id = proto::TailClaudeTranscript {
            project_id: 1,
            session_id: session_id.to_string(),
            path: Some(valid_main_transcript.to_str().unwrap().to_string()),
            offset: 0,
            pending: Vec::new(),
            agent_id: Some("../escape".to_string()),
            workflow_run_id: None,
            window: None,
        };

        let result = tail_target(&request_invalid_agent_id, home_directory);
        assert!(
            result.is_err(),
            "an invalid agent_id that fails path validation must return an error"
        );
    }

    #[test]
    fn list_claude_subagents_for_sessions_groups_by_session_id() {
        let by_session = vec![
            (
                "session-a".to_string(),
                vec![remote::claude_sessions::SubagentSummary {
                    agent_id: "agent-1".to_string(),
                    workflow_run_id: None,
                    meta: remote::claude_sessions::SubagentMeta {
                        agent_type: "general-purpose".to_string(),
                        description: None,
                        tool_use_id: None,
                        spawn_depth: 1,
                        model: None,
                        workflow_phase: None,
                        request_shape: None,
                    },
                    transcript_path: PathBuf::from("/tmp/a.jsonl"),
                    size: 1,
                    workflow_agent_finished: None,
                    task_agent_finished: None,
                }],
            ),
            ("session-b".to_string(), Vec::new()),
        ];

        let grouped: Vec<proto::ClaudeSubagentsOfSession> = by_session
            .into_iter()
            .map(|(session_id, subagents)| proto::ClaudeSubagentsOfSession {
                session_id,
                subagents: subagents.into_iter().map(claude_subagent_proto).collect(),
            })
            .collect();

        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped[0].session_id, "session-a");
        assert_eq!(grouped[0].subagents.len(), 1);
        assert_eq!(grouped[0].subagents[0].agent_id, "agent-1");
        assert_eq!(grouped[1].session_id, "session-b");
        assert!(grouped[1].subagents.is_empty());
    }

    #[test]
    fn resume_claude_session_rejects_a_session_id_with_a_separator() {
        assert!(
            remote::claude_sessions::single_path_component("abc/def").is_none(),
            "a session id with a separator must be rejected before resume runs"
        );
        assert_eq!(
            remote::claude_sessions::single_path_component("abc"),
            Some("abc")
        );
    }
}

/// The signal that the login shell's environment has been imported into this process.
///
/// The server accepts connections before that import finishes, and until it does `PATH`
/// is whatever launched the process. On a macOS host that is `sshd`'s own path, which
/// holds no Homebrew directory, so `tmux` is not found and a listing answers "this host
/// has no tmux" rather than naming the sessions that are running. Nothing retries it: the
/// panel lists once, so that answer is the one the user is left with.
struct ShellEnvironmentReady(Shared<oneshot::Receiver<()>>);

impl Global for ShellEnvironmentReady {}

pub fn set_shell_environment_ready(ready: Shared<oneshot::Receiver<()>>, cx: &mut App) {
    cx.set_global(ShellEnvironmentReady(ready));
}

/// How long a handler waits for that import before running its command anyway.
///
/// The import runs an interactive login shell, and `shell_env::capture` puts no limit of
/// its own on how long that takes: an rc file that waits on input, a network call or a
/// slow plugin never returns, and the wait would then be permanent. Answering with the
/// `PATH` the process was launched with is the same answer this server gave before it
/// waited at all, which is wrong but not silent — a send that never returns would leave
/// the message box looking dead.
const SHELL_ENVIRONMENT_TIMEOUT: Duration = Duration::from_secs(10);

/// Waits for that import, so that a command this server runs is looked up on the `PATH`
/// the user's login shell defines. Returns immediately once it has happened — the signal
/// is shared, so only the requests arriving during startup wait at all — and also when no
/// signal was registered, which is what a test that never registers one wants.
async fn shell_environment_ready(cx: &AsyncApp) {
    let ready = cx.update(|cx| {
        cx.try_global::<ShellEnvironmentReady>()
            .map(|global| global.0.clone())
    });
    let Some(ready) = ready else {
        return;
    };

    let timer = cx.background_executor().timer(SHELL_ENVIRONMENT_TIMEOUT);
    select_biased! {
        _ = ready.fuse() => {}
        _ = timer.fuse() => {
            log::warn!(
                "the login shell's environment has not been captured after {SHELL_ENVIRONMENT_TIMEOUT:?}; \
                 running the command with the environment this server was launched with"
            );
        }
    }
}
