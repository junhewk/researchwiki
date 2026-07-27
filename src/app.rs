use std::{collections::HashSet, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use tokio::{
    runtime::{Handle, Runtime},
    sync::{mpsc, watch},
};
use tracing::{info, warn};

use crate::{
    config::AppConfig,
    db,
    models::{
        job::JobRunResponse,
        settings::UiLanguage,
        workspace::{WorkspaceSummary, WorkspaceUpdate},
    },
    runtime::{DesktopRuntime, UiEvent},
    services::{pipeline::source_label, settings::SettingsService, workspace::WorkspaceService},
    state::AppState,
    tray::{TrayCommand, TrayController},
    ui::{
        first_run::{FirstRunForm, FirstRunOutcome, ResearchSetupForm, ResearchSetupOutcome},
        i18n,
        panels::{PanelCtx, Panels, Tab},
        style,
        toast::{ToastKind, Toasts},
    },
};

/// Persisted UI state — only fields that should survive an app restart.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct PersistentUi {
    schema_version: u32,
    active_tab: Tab,
    /// Active workspace id; 0 = unset (reconciled against the DB on activate).
    active_workspace_id: i64,
    /// Remembered answer to the close prompt: `Some(true)` = minimize to tray,
    /// `Some(false)` = quit, `None` = ask each time.
    #[serde(default)]
    close_to_tray: Option<bool>,
}

const PERSIST_SCHEMA: u32 = 2;
const PERSIST_KEY: &str = "researchwiki_ui";
const ACTIVE_JOB_POLL_INTERVAL: Duration = Duration::from_secs(2);
const ACTIVE_JOB_QUERY_LIMIT: u32 = 25;

/// Default prompt templates embedded at build time so a distributed binary /
/// `.app` is self-contained. Seeded into the user's prompts dir on first run
/// when no loose `prompts/` folder ships beside the executable.
static BUNDLED_PROMPTS: include_dir::Dir<'_> =
    include_dir::include_dir!("$CARGO_MANIFEST_DIR/prompts");

/// A pending "this research set is due for a gather" prompt.
struct CadenceDue {
    workspace_id: i64,
    name: String,
    days: Option<i64>,
    lookback: i32,
}

/// Whole days elapsed since `timestamp` (SQLite `datetime('now')`, UTC). `None`
/// when there is no timestamp or it can't be parsed — treated as "due".
fn days_since(timestamp: Option<&str>) -> Option<i64> {
    let parsed =
        chrono::NaiveDateTime::parse_from_str(timestamp?.trim(), "%Y-%m-%d %H:%M:%S").ok()?;
    Some((chrono::Utc::now().naive_utc() - parsed).num_days().max(0))
}

fn is_active_job_status(status: &str) -> bool {
    matches!(status, "queued" | "running")
}

fn truncate_for_status(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let truncated = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn source_display_name(source: &str) -> String {
    match source_label(source) {
        Some(label) => label.to_string(),
        None => source.to_string(),
    }
}

pub struct DesktopApp {
    // Held only to keep the tokio runtime alive — dropping it tears down
    // every spawned task.
    _rt: Arc<Runtime>,
    handle: Handle,
    config: AppConfig,
    state: Option<AppState>,
    shutdown_tx: watch::Sender<bool>,
    ui_tx: mpsc::UnboundedSender<UiEvent>,
    ui_rx: mpsc::UnboundedReceiver<UiEvent>,
    tray: Option<TrayController>,
    tray_error_reported: bool,
    hidden_to_tray: bool,
    restoring_from_tray: bool,
    native_window_handle: Option<isize>,
    first_run: FirstRunForm,
    research_setup: ResearchSetupForm,
    /// Whether the guided research-setup step is done. While false (and the app
    /// is activated), the research-setup modal blocks the main UI.
    setup_complete: bool,
    /// Close-confirmation modal state.
    close_modal_open: bool,
    /// Set once the user confirms Quit, so the next close request isn't intercepted.
    allow_quit: bool,
    /// "Don't ask again" checkbox state in the close modal.
    remember_close: bool,
    /// Throttle for the per-research-set gather-cadence check.
    last_cadence_check: Option<std::time::Instant>,
    /// The (workspace id, last_gathered_at) pair we've already evaluated, so we
    /// don't re-prompt for the same due state.
    cadence_seen: Option<(i64, Option<String>)>,
    /// A pending "gather is due" prompt (ask mode).
    cadence_due: Option<CadenceDue>,
    panels: Panels,
    persistent: PersistentUi,
    status: Option<String>,
    active_jobs: Vec<JobRunResponse>,
    active_jobs_workspace: Option<i64>,
    active_jobs_refreshed_at: Option<std::time::Instant>,
    active_jobs_loading: bool,
    active_jobs_error: Option<String>,
    article_refresh_revision: u64,
    article_result_run_ids: HashSet<String>,
    interrupted_jobs: Vec<JobRunResponse>,
    deferred_interrupted_run_ids: HashSet<String>,
    toasts: Toasts,
    workspaces: Vec<WorkspaceSummary>,
    workspaces_refreshed_at: Option<std::time::Instant>,
    language: UiLanguage,
}

impl DesktopApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        runtime: DesktopRuntime,
        config: AppConfig,
        language: UiLanguage,
        setup_complete: bool,
        hidden_launch: bool,
    ) -> Self {
        install_system_font_fallbacks(&cc.egui_ctx);
        style::apply_app_style(&cc.egui_ctx);

        let persistent = cc
            .storage
            .and_then(|storage| eframe::get_value::<PersistentUi>(storage, PERSIST_KEY))
            .filter(|p| p.schema_version == PERSIST_SCHEMA)
            .unwrap_or_else(|| PersistentUi {
                schema_version: PERSIST_SCHEMA,
                active_tab: Tab::default(),
                active_workspace_id: 0,
                close_to_tray: None,
            });

        let mut app = Self {
            _rt: runtime.rt,
            handle: runtime.handle,
            config,
            state: None,
            shutdown_tx: runtime.shutdown_tx,
            ui_tx: runtime.ui_tx,
            ui_rx: runtime.ui_rx,
            tray: None,
            tray_error_reported: false,
            hidden_to_tray: hidden_launch,
            restoring_from_tray: false,
            native_window_handle: native_window_handle(cc),
            first_run: FirstRunForm::default(),
            research_setup: ResearchSetupForm::default(),
            setup_complete,
            close_modal_open: false,
            allow_quit: false,
            remember_close: false,
            last_cadence_check: None,
            cadence_seen: None,
            cadence_due: None,
            panels: Panels::default(),
            persistent,
            status: None,
            active_jobs: Vec::new(),
            active_jobs_workspace: None,
            active_jobs_refreshed_at: None,
            active_jobs_loading: false,
            active_jobs_error: None,
            article_refresh_revision: 0,
            article_result_run_ids: HashSet::new(),
            interrupted_jobs: Vec::new(),
            deferred_interrupted_run_ids: HashSet::new(),
            toasts: Toasts::default(),
            workspaces: Vec::new(),
            workspaces_refreshed_at: None,
            language,
        };

        // Only skip setup when both endpoints are present *and* well-formed; a
        // malformed saved config routes to the wizard (pre-filled) instead of
        // activating and failing mid-job.
        if app.config.is_ready() {
            app.activate();
        } else {
            app.first_run.prefill_from(&app.config);
        }

        app
    }

    fn workspaces_dir(&self) -> std::path::PathBuf {
        self.config
            .storage
            .database_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| std::path::PathBuf::from("."))
    }

    fn workspace_registry(&self) -> WorkspaceService {
        let dir = self.workspaces_dir();
        WorkspaceService::new(dir.join("meta.db"), dir)
    }

    fn activate(&mut self) {
        // Reconcile the active workspace from the registry: keep the persisted
        // id if it still exists, else the registry's active/default workspace.
        let registry = self.workspace_registry();
        let persisted = self.persistent.active_workspace_id;
        let (workspaces, active_id) = self.handle.block_on(async move {
            let list = registry.list().await.unwrap_or_default();
            let valid = persisted > 0 && list.iter().any(|w| w.id == persisted);
            let active = if valid {
                persisted
            } else {
                registry.active_or_default_id().await.unwrap_or(1)
            };
            (list, active)
        });
        self.workspaces = workspaces;
        self.workspaces_refreshed_at = Some(std::time::Instant::now());
        self.build_state_for_workspace(active_id);
    }

    /// Builds (or rebuilds) the service graph pointed at `workspace_id`'s data
    /// file and restarts the scheduler bound to it. Used at startup and on every
    /// top-bar workspace switch.
    fn build_state_for_workspace(&mut self, workspace_id: i64) {
        let registry = self.workspace_registry();
        let ws_dir = self.workspaces_dir();
        let default_db = self.config.storage.database_path.clone();
        let db_path = self.handle.block_on(async move {
            let _ = registry.set_active(workspace_id).await;
            match registry.get(workspace_id).await {
                Ok(ws) => ws_dir.join(ws.db_filename),
                Err(_) => default_db,
            }
        });

        let dims = self.config.embedding_dimensions;
        if let Err(err) = self
            .handle
            .block_on(db::initialize_workspace_db(db_path.clone(), dims))
        {
            warn!("workspace db init failed: {err:#}");
        }

        let state = AppState::new(self.config.clone(), db_path, workspace_id);

        let prompt_service = state.prompt_service.clone();
        let job_service = state.job_service.clone();
        let interrupted_jobs = self.handle.block_on(async move {
            match prompt_service
                .sync_bundled_prompts(bundled_prompt_files())
                .await
            {
                Ok(updated) if !updated.is_empty() => {
                    info!("updated bundled prompts: {}", updated.join(", "));
                }
                Ok(_) => {}
                Err(err) => warn!("sync_bundled_prompts failed: {err:#}"),
            }
            if let Err(err) = prompt_service.seed_prompt_versions().await {
                warn!("seed_prompt_versions failed: {err:#}");
            }
            match job_service.recover_interrupted_runs().await {
                Ok(n) if n > 0 => info!("marked {n} running job runs as interrupted"),
                Ok(_) => {}
                Err(err) => warn!("recover_interrupted_runs failed: {err:#}"),
            }
            job_service
                .list_interrupted_jobs(workspace_id)
                .await
                .unwrap_or_default()
        });

        // Re-evaluate this research set's gather cadence on the next frame.
        self.last_cadence_check = None;
        self.cadence_seen = None;
        self.cadence_due = None;

        self.persistent.active_workspace_id = workspace_id;
        self.state = Some(state);
        self.active_jobs.clear();
        self.active_jobs_workspace = Some(workspace_id);
        self.active_jobs_refreshed_at = None;
        self.active_jobs_loading = false;
        self.active_jobs_error = None;
        self.article_refresh_revision = self.article_refresh_revision.wrapping_add(1);
        self.article_result_run_ids.clear();
        self.interrupted_jobs = interrupted_jobs;
        self.deferred_interrupted_run_ids.clear();
        self.status = Some(i18n::t(self.language, "Ready.").to_string());
    }

    /// Renders the first-launch research-setup modal, pre-filling it once from
    /// the active workspace's seeded defaults.
    fn show_research_setup(&mut self, ctx: &egui::Context) {
        if !self.research_setup.is_prefilled() {
            let prefill = self.state.as_ref().map(|state| {
                let svc = state.workspace_service.clone();
                let id = self.persistent.active_workspace_id;
                self.handle.block_on(async move { svc.get(id).await })
            });
            match prefill {
                Some(Ok(ws)) => {
                    self.research_setup
                        .prefill(&ws.name, &ws.primary_question, &ws.seed_concepts);
                }
                _ => self.research_setup.prefill("", "", &[]),
            }
        }

        match self.research_setup.show(ctx, self.language) {
            ResearchSetupOutcome::Submitted {
                name,
                primary_question,
                topics,
            } => self.complete_research_setup(Some((name, primary_question, topics))),
            ResearchSetupOutcome::Skipped => self.complete_research_setup(None),
            ResearchSetupOutcome::Pending => {}
        }
    }

    /// Saves the research-setup values (when provided) into the active workspace
    /// and records that setup is done so the modal won't fire again.
    fn complete_research_setup(&mut self, values: Option<(String, String, Vec<String>)>) {
        let id = self.persistent.active_workspace_id;
        if let (Some((name, primary_question, topics)), Some(state)) = (values, self.state.as_ref())
        {
            let svc = state.workspace_service.clone();
            let update = WorkspaceUpdate {
                name: Some(name),
                primary_question: Some(primary_question),
                gap_note: None,
                refined_question: None,
                topic_descriptor: None,
                seed_concepts: Some(topics),
                override_queries: None,
                lookback_days: None,
                cadence_days: None,
                cadence_auto: None,
            };
            if let Err(err) = self
                .handle
                .block_on(async move { svc.update(id, update).await })
            {
                warn!("failed to save research setup: {err:#}");
            }
        }

        let path = self.config.storage.settings_file.clone();
        if let Err(err) = self
            .handle
            .block_on(async move { SettingsService::new(path).set_setup_complete(true).await })
        {
            warn!("failed to persist setup_complete: {err:#}");
        }
        self.setup_complete = true;
        // Refresh the top-bar workspace list so the chosen name shows up.
        self.workspaces_refreshed_at = None;
    }

    fn drain_events(&mut self) {
        while let Ok(evt) = self.ui_rx.try_recv() {
            match evt {
                UiEvent::Status(msg) => self.status = Some(msg),
                UiEvent::Toast { kind, message } => self.toasts.push(kind, message),
                UiEvent::SwitchTab(tab) => self.persistent.active_tab = tab,
                UiEvent::LanguageChanged(language) => {
                    self.language = language;
                    self.toasts
                        .push(ToastKind::Success, i18n::t(language, "Language updated."));
                }
                UiEvent::LlmConfigChanged(llm) => {
                    self.config.llm = llm;
                    self.rebuild_active_state_after_settings_change(
                        "LLM endpoint updated for new requests.",
                    );
                }
                UiEvent::EmbeddingConfigChanged {
                    embedding,
                    embedding_dimensions,
                } => {
                    self.config.embedding = embedding;
                    if let Some(dim) = embedding_dimensions {
                        self.config.embedding_dimensions = dim;
                    }
                    self.rebuild_active_state_after_settings_change(
                        "Embedding settings updated for new requests.",
                    );
                }
                UiEvent::ContactEmailChanged(email) => {
                    self.config.contact_email = email.unwrap_or_default();
                    self.rebuild_active_state_after_settings_change(
                        "Contact email updated for new gathers.",
                    );
                }
                UiEvent::SemanticScholarApiKeyChanged(key) => {
                    self.config.semantic_scholar_api_key = key.unwrap_or_default();
                    self.rebuild_active_state_after_settings_change(
                        "Semantic Scholar key updated for new gathers.",
                    );
                }
                UiEvent::ActiveJobsUpdated { workspace_id, jobs } => {
                    if workspace_id == self.persistent.active_workspace_id {
                        if self.record_completed_article_jobs(&jobs) {
                            self.article_refresh_revision =
                                self.article_refresh_revision.wrapping_add(1);
                        }
                        self.active_jobs = jobs
                            .into_iter()
                            .filter(|job| is_active_job_status(&job.status))
                            .collect();
                        self.active_jobs_workspace = Some(workspace_id);
                        self.active_jobs_refreshed_at = Some(std::time::Instant::now());
                        self.active_jobs_loading = false;
                        self.active_jobs_error = None;
                    }
                }
                UiEvent::ActiveJobsLoadFailed {
                    workspace_id,
                    message,
                } => {
                    if workspace_id == self.persistent.active_workspace_id {
                        self.active_jobs_loading = false;
                        self.active_jobs_refreshed_at = Some(std::time::Instant::now());
                        self.active_jobs_error = Some(message);
                    }
                }
                UiEvent::JobProgress {
                    run_id,
                    step,
                    message,
                } => {
                    self.status = Some(format!("[{run_id}] {step}: {message}"));
                }
                UiEvent::JobFinished {
                    run_id,
                    success,
                    message,
                } => {
                    let outcome = if success { "ok" } else { "failed" };
                    let line = match message {
                        Some(m) => format!("[{run_id}] {outcome}: {m}"),
                        None => format!("[{run_id}] {outcome}"),
                    };
                    let kind = if success {
                        ToastKind::Success
                    } else {
                        ToastKind::Error
                    };
                    self.toasts.push(kind, line.clone());
                    self.status = Some(line);
                }
            }
        }
    }

    fn rebuild_active_state_after_settings_change(&mut self, status: &str) {
        let workspace_id = self.persistent.active_workspace_id;
        if self.state.is_some() && workspace_id > 0 {
            self.build_state_for_workspace(workspace_id);
        }
        self.status = Some(status.to_string());
    }

    fn maybe_refresh_active_jobs(&mut self, ctx: &egui::Context) {
        let Some(state) = &self.state else {
            self.active_jobs.clear();
            self.active_jobs_workspace = None;
            self.active_jobs_refreshed_at = None;
            self.active_jobs_loading = false;
            self.active_jobs_error = None;
            return;
        };

        let workspace_id = self.persistent.active_workspace_id;
        if workspace_id <= 0 {
            return;
        }

        if self.active_jobs_workspace != Some(workspace_id) {
            self.active_jobs.clear();
            self.active_jobs_workspace = Some(workspace_id);
            self.active_jobs_refreshed_at = None;
            self.active_jobs_loading = false;
            self.active_jobs_error = None;
        }

        ctx.request_repaint_after(ACTIVE_JOB_POLL_INTERVAL);
        let stale = self
            .active_jobs_refreshed_at
            .is_none_or(|last| last.elapsed() >= ACTIVE_JOB_POLL_INTERVAL);
        if self.active_jobs_loading || !stale {
            return;
        }

        self.active_jobs_loading = true;
        let jobs = state.job_service.clone();
        let tx = self.ui_tx.clone();
        self.handle.spawn(async move {
            let result = jobs.list_jobs(ACTIVE_JOB_QUERY_LIMIT, workspace_id).await;
            let _ = match result {
                Ok(jobs) => tx.send(UiEvent::ActiveJobsUpdated { workspace_id, jobs }),
                Err(err) => tx.send(UiEvent::ActiveJobsLoadFailed {
                    workspace_id,
                    message: err.to_string(),
                }),
            };
        });
    }

    fn record_completed_article_jobs(&mut self, jobs: &[JobRunResponse]) -> bool {
        let mut changed = false;
        for job in jobs {
            if job.status == "completed"
                && job.candidates_saved > 0
                && self.article_result_run_ids.insert(job.run_id.clone())
            {
                changed = true;
            }
        }
        changed
    }

    fn active_gather_status_text(&self) -> Option<String> {
        match self.active_jobs.as_slice() {
            [] => None,
            [job] => {
                let source = source_display_name(&job.source);
                let step = job.current_step.as_deref().unwrap_or(job.status.as_str());
                let mut text = format!(
                    "Gather: {source} {step} | found {} screened {} relevant {} saved {} errors {}",
                    job.candidates_found,
                    job.candidates_screened,
                    job.candidates_relevant,
                    job.candidates_saved,
                    job.errors
                );
                if let Some(item) = job.current_item.as_deref().filter(|item| !item.is_empty()) {
                    text.push_str(" | ");
                    text.push_str(&truncate_for_status(item, 110));
                }
                Some(text)
            }
            jobs => {
                let summaries = jobs
                    .iter()
                    .take(3)
                    .map(|job| {
                        let source = source_display_name(&job.source);
                        let step = job.current_step.as_deref().unwrap_or(job.status.as_str());
                        format!("{source}: {step}")
                    })
                    .collect::<Vec<_>>()
                    .join(" | ");
                let suffix = if jobs.len() > 3 {
                    format!(" | +{} more", jobs.len() - 3)
                } else {
                    String::new()
                };
                Some(format!(
                    "{} active gather jobs | {summaries}{suffix}",
                    jobs.len()
                ))
            }
        }
    }

    /// Reload the workspace list for the top-bar switcher, throttled so we
    /// don't hit SQLite every frame. Picks up workspaces created in the
    /// Input Set tab within a couple of seconds.
    fn maybe_refresh_workspaces(&mut self) {
        let stale = self
            .workspaces_refreshed_at
            .map(|t| t.elapsed() > Duration::from_secs(2))
            .unwrap_or(true);
        if !stale {
            return;
        }
        if let Some(state) = &self.state {
            let ws = state.workspace_service.clone();
            if let Ok(list) = self.handle.block_on(async move { ws.list().await }) {
                self.workspaces = list;
            }
        }
        self.workspaces_refreshed_at = Some(std::time::Instant::now());
    }

    fn ensure_tray(&mut self, ctx: &egui::Context) {
        if self.tray.is_some() || self.tray_error_reported {
            return;
        }

        match TrayController::new(ctx, self.native_window_handle) {
            Ok(tray) => self.tray = Some(tray),
            Err(err) => {
                self.tray_error_reported = true;
                warn!("failed to initialize system tray: {err:#}");
                self.status = Some(format!("System tray unavailable: {err}"));
                if self.hidden_to_tray {
                    self.hidden_to_tray = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
            }
        }
    }

    fn handle_tray(&mut self, ctx: &egui::Context) {
        let Some(tray) = self.tray.as_mut() else {
            return;
        };

        for command in tray.drain_commands() {
            match command {
                TrayCommand::Show => self.restore_from_tray(ctx),
                TrayCommand::Quit => {
                    self.hidden_to_tray = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    fn restore_from_tray(&mut self, ctx: &egui::Context) {
        self.hidden_to_tray = false;
        self.restoring_from_tray = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        self.toasts.push(
            ToastKind::Info,
            i18n::t(self.language, "Restored from system tray."),
        );
    }

    fn hide_to_tray_if_minimized(&mut self, ctx: &egui::Context) {
        if self.hidden_to_tray {
            return;
        }

        let minimized = ctx.input(|input| input.viewport().minimized.unwrap_or(false));
        if self.restoring_from_tray {
            if minimized {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                return;
            }
            self.restoring_from_tray = false;
        }

        if minimized {
            self.hidden_to_tray = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.toasts.push(
                ToastKind::Info,
                i18n::t(
                    self.language,
                    "Minimized to system tray. Scheduler remains active.",
                ),
            );
        }
    }

    /// When the window close button is pressed, either honor a remembered
    /// choice or pop the confirmation modal. Only intercepts when a tray exists
    /// to minimize into (otherwise the app just closes).
    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if self.allow_quit {
            return; // Quit already confirmed; let the close proceed.
        }
        let close_requested = ctx.input(|input| input.viewport().close_requested());
        // Only intercept where there's a real tray to minimize into. The
        // non-Windows/macOS TrayController is a do-nothing stub, so hiding the
        // window there would strand it with no way back.
        let real_tray = cfg!(any(target_os = "windows", target_os = "macos"));
        if !close_requested || self.tray.is_none() || !real_tray {
            return;
        }
        match self.persistent.close_to_tray {
            Some(true) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.minimize_to_tray(ctx);
            }
            Some(false) => {} // Remembered "quit": allow the close to proceed.
            None => {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.remember_close = false;
                self.close_modal_open = true;
            }
        }
    }

    fn minimize_to_tray(&mut self, ctx: &egui::Context) {
        self.hidden_to_tray = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        self.toasts.push(
            ToastKind::Info,
            i18n::t(
                self.language,
                "Minimized to system tray. Scheduler remains active.",
            ),
        );
    }

    fn show_close_modal(&mut self, ctx: &egui::Context) {
        let lang = self.language;
        let mut minimize = false;
        let mut quit = false;
        let mut cancel = false;

        let modal = egui::Modal::new(egui::Id::new("close_confirm_modal")).show(ctx, |ui| {
            ui.set_width(360.0);
            style::section_heading(ui, i18n::t(lang, "Close ResearchWiki?"));
            style::body_label(
                ui,
                i18n::t(
                    lang,
                    "Keep it running in the background (system tray), or quit completely?",
                ),
            );
            ui.add_space(8.0);
            ui.checkbox(&mut self.remember_close, i18n::t(lang, "Don't ask again"));
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if style::primary_button(ui, i18n::t(lang, "Minimize to tray")).clicked() {
                    minimize = true;
                }
                if style::danger_button(ui, i18n::t(lang, "Quit")).clicked() {
                    quit = true;
                }
                if style::ghost_button(ui, i18n::t(lang, "Cancel")).clicked() {
                    cancel = true;
                }
            });
        });
        // Esc / backdrop click = Cancel.
        cancel |= modal.should_close();

        if minimize {
            if self.remember_close {
                self.persistent.close_to_tray = Some(true);
            }
            self.close_modal_open = false;
            self.minimize_to_tray(ctx);
        } else if quit {
            if self.remember_close {
                self.persistent.close_to_tray = Some(false);
            }
            self.close_modal_open = false;
            self.allow_quit = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if cancel {
            self.close_modal_open = false;
        }
    }

    /// Evaluates the active research set's gather cadence (on activation and
    /// every 30 min while running). When due, auto-gathers or queues a prompt.
    fn check_cadence(&mut self) {
        const INTERVAL: Duration = Duration::from_secs(1800);
        if self.cadence_due.is_some() {
            return; // a prompt is already showing
        }
        if self
            .last_cadence_check
            .is_some_and(|t| t.elapsed() < INTERVAL)
        {
            return;
        }
        self.last_cadence_check = Some(std::time::Instant::now());

        let id = self.persistent.active_workspace_id;
        if id <= 0 {
            return;
        }
        let Some(state) = self.state.as_ref() else {
            return;
        };
        let svc = state.workspace_service.clone();
        let Ok(ws) = self.handle.block_on(async move { svc.get(id).await }) else {
            return;
        };

        // Don't re-evaluate the same due state (avoids re-prompting every tick).
        let key = (ws.id, ws.last_gathered_at.clone());
        if self.cadence_seen.as_ref() == Some(&key) {
            return;
        }
        self.cadence_seen = Some(key);

        let Some(cadence_days) = ws.cadence_days else {
            return; // cadence off
        };
        let overdue = days_since(ws.last_gathered_at.as_deref());
        let due = overdue.is_none_or(|days| days >= i64::from(cadence_days));
        if !due {
            return;
        }

        // Auto-lookback: cover the gap since the last gather (or the configured
        // window if we've never gathered).
        let lookback = overdue
            .map(|days| (days as i32 + 1).clamp(1, 3650))
            .unwrap_or_else(|| ws.lookback_days.max(1));

        if ws.cadence_auto {
            self.start_workspace_gather(
                id,
                lookback,
                format!(
                    "Auto-gather for '{}' (every {cadence_days} day(s))",
                    ws.name
                ),
            );
        } else {
            self.cadence_due = Some(CadenceDue {
                workspace_id: id,
                name: ws.name,
                days: overdue,
                lookback,
            });
        }
    }

    fn start_workspace_gather(&mut self, id: i64, lookback: i32, status: String) {
        let Some(state) = self.state.as_ref() else {
            return;
        };
        let jobs = state.job_service.clone();
        self.handle.spawn(async move {
            if let Err(err) = jobs.enqueue_source("all", lookback, id).await {
                warn!("cadence gather failed to start: {err:#}");
            }
        });
        self.status = Some(status);
    }

    /// Ctrl+1..9 / Ctrl+0 jump to the tab at that position in [`Tab::ALL`].
    /// Skipped while a text field has focus so typing digits stays typing.
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        use egui::{Key, Modifiers};
        const KEYS: [Key; 10] = [
            Key::Num1,
            Key::Num2,
            Key::Num3,
            Key::Num4,
            Key::Num5,
            Key::Num6,
            Key::Num7,
            Key::Num8,
            Key::Num9,
            Key::Num0,
        ];
        ctx.input_mut(|input| {
            for (key, tab) in KEYS.iter().zip(Tab::ALL) {
                if input.consume_key(Modifiers::COMMAND, *key) {
                    self.persistent.active_tab = tab;
                }
            }
        });
    }

    fn show_cadence_modal(&mut self, ctx: &egui::Context) {
        let Some(due) = self.cadence_due.as_ref() else {
            return;
        };
        let lang = self.language;
        let id = due.workspace_id;
        let lookback = due.lookback;
        let detail = format!(
            "{} · {} day(s) since last gather",
            due.name,
            due.days
                .map(|d| d.to_string())
                .unwrap_or_else(|| "—".into())
        );
        let mut gather = false;
        let mut dismiss = false;

        let modal = egui::Modal::new(egui::Id::new("cadence_due_modal")).show(ctx, |ui| {
            ui.set_width(380.0);
            style::section_heading(ui, i18n::t(lang, "Gather due"));
            style::body_label(
                ui,
                i18n::t(lang, "This research set is due for a scheduled gather."),
            );
            style::muted_label(ui, detail);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if style::primary_button(ui, i18n::t(lang, "Gather now")).clicked() {
                    gather = true;
                }
                if style::secondary_button(ui, i18n::t(lang, "Not now")).clicked() {
                    dismiss = true;
                }
            });
        });
        // Esc / backdrop click = Not now.
        dismiss |= modal.should_close();

        if gather {
            self.cadence_due = None;
            self.start_workspace_gather(id, lookback, i18n::t(lang, "Gathering…").to_string());
        } else if dismiss {
            self.cadence_due = None;
        }
    }

    fn show_interrupted_gather_modal(&mut self, ctx: &egui::Context) {
        let Some(job) = self
            .interrupted_jobs
            .iter()
            .find(|job| !self.deferred_interrupted_run_ids.contains(&job.run_id))
            .cloned()
        else {
            return;
        };

        let lang = self.language;
        let source = source_display_name(&job.source);
        let step = job.current_step.as_deref().unwrap_or("interrupted");
        let detail = format!(
            "{source} · {step} · saved {} · errors {} · run {}",
            job.candidates_saved, job.errors, job.run_id
        );
        let mut resume = false;
        let mut later = false;
        let mut mark_failed = false;

        let modal = egui::Modal::new(egui::Id::new("interrupted_gather_modal")).show(ctx, |ui| {
            ui.set_width(440.0);
            style::section_heading(ui, i18n::t(lang, "Resume interrupted gather?"));
            style::body_label(
                ui,
                i18n::t(
                    lang,
                    "ResearchWiki found a gather that was interrupted before it finished.",
                ),
            );
            style::muted_label(ui, detail);
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                if style::primary_button(ui, i18n::t(lang, "Resume")).clicked() {
                    resume = true;
                }
                if style::secondary_button(ui, i18n::t(lang, "Later")).clicked() {
                    later = true;
                }
                if style::danger_button(ui, i18n::t(lang, "Mark failed")).clicked() {
                    mark_failed = true;
                }
            });
        });
        later |= modal.should_close();

        if resume {
            self.deferred_interrupted_run_ids.insert(job.run_id.clone());
            self.resume_interrupted_job(job);
        } else if mark_failed {
            self.deferred_interrupted_run_ids.insert(job.run_id.clone());
            self.mark_interrupted_job_failed(job);
        } else if later {
            self.deferred_interrupted_run_ids.insert(job.run_id);
        }
    }

    fn resume_interrupted_job(&mut self, job: JobRunResponse) {
        let Some(state) = self.state.as_ref() else {
            return;
        };
        let jobs = state.job_service.clone();
        let tx = self.ui_tx.clone();
        let workspace_id = self.persistent.active_workspace_id;
        let run_id = job.run_id.clone();
        self.status = Some(format!("Resuming gather {run_id}…"));
        self.handle.spawn(async move {
            match jobs.resume_job(&run_id, workspace_id).await {
                Ok(run) => {
                    let _ = tx.send(UiEvent::Status(format!(
                        "Resumed {} gather ({})",
                        source_display_name(&run.source),
                        run.run_id
                    )));
                    let _ = tx.send(UiEvent::Toast {
                        kind: ToastKind::Success,
                        message: format!("Resumed gather {}", run.run_id),
                    });
                }
                Err(err) => {
                    let _ = tx.send(UiEvent::Toast {
                        kind: ToastKind::Error,
                        message: format!("Resume failed: {err}"),
                    });
                }
            }
        });
    }

    fn mark_interrupted_job_failed(&mut self, job: JobRunResponse) {
        let Some(state) = self.state.as_ref() else {
            return;
        };
        let jobs = state.job_service.clone();
        let tx = self.ui_tx.clone();
        let run_id = job.run_id.clone();
        self.status = Some(format!("Marking gather {run_id} failed…"));
        self.handle.spawn(async move {
            match jobs.mark_interrupted_failed(&run_id).await {
                Ok(run) => {
                    let _ = tx.send(UiEvent::Status(format!(
                        "Marked gather {} failed",
                        run.run_id
                    )));
                    let _ = tx.send(UiEvent::Toast {
                        kind: ToastKind::Info,
                        message: format!("Marked gather {} failed", run.run_id),
                    });
                }
                Err(err) => {
                    let _ = tx.send(UiEvent::Toast {
                        kind: ToastKind::Error,
                        message: format!("Mark failed failed: {err}"),
                    });
                }
            }
        });
    }
}

impl eframe::App for DesktopApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ensure_tray(ctx);
        self.handle_tray(ctx);
        self.handle_close_request(ctx);
        self.hide_to_tray_if_minimized(ctx);
        self.drain_events();

        if self.close_modal_open {
            self.show_close_modal(ctx);
        }

        if self.state.is_none() {
            if let FirstRunOutcome::Submitted {
                llm,
                embedding,
                embedding_dimensions,
                contact_email,
            } = self.first_run.show(ctx, self.language)
            {
                // Best-effort persist so the modal only fires once. A failed
                // write still lets the user continue in this session. We mark
                // setup_complete=false so a quit before the research step
                // resumes there next launch.
                let path = self.config.storage.settings_file.clone();
                let llm_to_save = llm.clone();
                let embedding_to_save = embedding.clone();
                let contact_to_save = contact_email.clone();
                let save_result = self.handle.block_on(async move {
                    let svc = SettingsService::new(path);
                    svc.set_llm_config(llm_to_save).await?;
                    svc.set_embedding_config(embedding_to_save).await?;
                    if let Some(dim) = embedding_dimensions {
                        svc.set_embedding_dimensions(dim).await?;
                    }
                    if let Some(email) = contact_to_save {
                        svc.set_contact_email(Some(email)).await?;
                    }
                    svc.set_setup_complete(false).await
                });
                if let Err(err) = save_result {
                    warn!("failed to persist first-run config: {err:#}");
                }
                self.config.llm = llm;
                self.config.embedding = embedding;
                if let Some(dim) = embedding_dimensions {
                    self.config.embedding_dimensions = dim;
                }
                if let Some(email) = contact_email {
                    self.config.contact_email = email;
                }
                self.activate();
            }
            return;
        }

        // Guided research-setup step (first launch only): blocks the main UI
        // until completed or skipped.
        if !self.setup_complete {
            self.show_research_setup(ctx);
            return;
        }

        self.show_interrupted_gather_modal(ctx);
        self.check_cadence();
        if self.cadence_due.is_some() {
            self.show_cadence_modal(ctx);
        }

        self.handle_shortcuts(ctx);
        self.maybe_refresh_workspaces();
        self.maybe_refresh_active_jobs(ctx);

        let mut pending_switch: Option<i64> = None;
        let workspace_items: Vec<(i64, String)> = self
            .workspaces
            .iter()
            .map(|w| (w.id, w.name.clone()))
            .collect();
        let active_ws = self.persistent.active_workspace_id;

        egui::TopBottomPanel::top("tabs")
            .frame(
                egui::Frame::new()
                    .fill(style::color::SURFACE)
                    .inner_margin(egui::Margin::symmetric(12, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(style::icon::FOLDERS).color(style::color::MUTED));
                    let mut selected = active_ws;
                    let current = workspace_items
                        .iter()
                        .find(|(id, _)| *id == selected)
                        .map(|(_, name)| name.clone())
                        .unwrap_or_else(|| "—".to_string());
                    let selector_width = ui.available_width().clamp(180.0, 520.0);
                    egui::ComboBox::from_id_salt("workspace_switcher")
                        .width(selector_width)
                        .selected_text(current)
                        .show_ui(ui, |ui| {
                            for (id, name) in &workspace_items {
                                ui.selectable_value(&mut selected, *id, name);
                            }
                        });
                    if selected != active_ws {
                        pending_switch = Some(selected);
                    }
                });

                ui.add_space(6.0);
                egui::ScrollArea::horizontal()
                    .id_salt("top-tab-scroll")
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for (group_idx, group) in
                                [Tab::MAIN, Tab::CONFIG].into_iter().enumerate()
                            {
                                if group_idx > 0 {
                                    ui.separator();
                                }
                                for tab in group {
                                    let selected_tab = self.persistent.active_tab == tab;
                                    let shortcut = Tab::ALL
                                        .iter()
                                        .position(|t| *t == tab)
                                        .map(|i| if i == 9 { 0 } else { i + 1 });
                                    let response = style::nav_tab(
                                        ui,
                                        selected_tab,
                                        tab.icon(),
                                        tab.label_for(self.language),
                                    );
                                    let response = match shortcut {
                                        Some(n) => response.on_hover_text(format!("Ctrl+{n}")),
                                        None => response,
                                    };
                                    if response.clicked() {
                                        self.persistent.active_tab = tab;
                                    }
                                }
                            }
                        });
                    });
            });

        if let Some(new_id) = pending_switch {
            self.build_state_for_workspace(new_id);
        }

        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::new()
                    .fill(style::color::SURFACE_ALT)
                    .inner_margin(egui::Margin::symmetric(12, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if let Some(text) = self.active_gather_status_text() {
                        ui.label(
                            egui::RichText::new(text)
                                .strong()
                                .color(style::color::ACCENT),
                        );
                        ui.separator();
                        if ui
                            .small_button(i18n::t(self.language, "Open Gather"))
                            .clicked()
                        {
                            self.persistent.active_tab = Tab::Gather;
                        }
                    } else if let Some(err) = &self.active_jobs_error {
                        ui.colored_label(
                            egui::Color32::from_rgb(180, 55, 55),
                            format!("Gather status unavailable: {err}"),
                        );
                    } else {
                        style::muted_label(ui, self.status.as_deref().unwrap_or(""));
                    }
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(state) = &self.state {
                let panel_ctx = PanelCtx {
                    state,
                    handle: &self.handle,
                    ui_tx: &self.ui_tx,
                    active_workspace_id: self.persistent.active_workspace_id,
                    article_refresh_revision: self.article_refresh_revision,
                    language: self.language,
                };
                self.panels.show(self.persistent.active_tab, ui, &panel_ctx);
            }
        });

        self.toasts.show(ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, PERSIST_KEY, &self.persistent);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        info!("desktop app exiting; signalling background tasks to stop");
        let _ = self.shutdown_tx.send(true);
    }
}

#[cfg(target_os = "windows")]
fn native_window_handle(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};

    let handle = cc.window_handle().ok()?.as_raw();
    match handle {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(target_os = "windows"))]
fn native_window_handle(_cc: &eframe::CreationContext<'_>) -> Option<isize> {
    None
}

fn install_system_font_fallbacks(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    // Phosphor icon glyphs, available as fallbacks in both families so the
    // icon constants render anywhere text does.
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    add_font_if_available(&mut fonts, "malgun_gothic", r"C:\Windows\Fonts\malgun.ttf");
    add_font_if_available(
        &mut fonts,
        "apple_sd_gothic",
        "/System/Library/Fonts/AppleSDGothicNeo.ttc",
    );
    add_font_if_available(
        &mut fonts,
        "noto_sans_cjk_kr",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    );
    add_font_if_available(
        &mut fonts,
        "noto_sans_cjk_kr_otf",
        "/usr/share/fonts/opentype/noto/NotoSansCJKkr-Regular.otf",
    );
    add_font_if_available(
        &mut fonts,
        "nanum_gothic",
        "/usr/share/fonts/truetype/nanum/NanumGothic.ttf",
    );
    ctx.set_fonts(fonts);
}

fn add_font_if_available(fonts: &mut egui::FontDefinitions, name: &str, path: &str) {
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };

    fonts
        .font_data
        .insert(name.to_string(), egui::FontData::from_owned(bytes).into());
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .push(name.to_string());
    }
}

/// Create per-user directories and copy bundled prompts into the user copy on first launch.
pub fn first_launch_seed(config: &AppConfig) -> Result<()> {
    let storage = &config.storage;
    if let Some(parent) = storage.database_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("failed to create {parent:?}"))?;
    }
    std::fs::create_dir_all(&storage.prompts_dir)
        .with_context(|| format!("failed to create {:?}", storage.prompts_dir))?;
    std::fs::create_dir_all(&storage.wiki_export_dir)
        .with_context(|| format!("failed to create {:?}", storage.wiki_export_dir))?;

    if dir_is_empty(&storage.prompts_dir)? {
        // Prefer a loose prompts/ dir beside the executable (lets developers edit
        // templates without rebuilding); otherwise extract the embedded copy.
        if let Some(bundled) = bundled_prompts_dir() {
            copy_dir_recursive(&bundled, &storage.prompts_dir).with_context(|| {
                format!(
                    "failed to seed prompts from {:?} to {:?}",
                    bundled, storage.prompts_dir
                )
            })?;
            info!(
                "seeded prompts from {} to {}",
                bundled.display(),
                storage.prompts_dir.display()
            );
        } else {
            BUNDLED_PROMPTS
                .extract(&storage.prompts_dir)
                .with_context(|| {
                    format!(
                        "failed to seed embedded prompts to {:?}",
                        storage.prompts_dir
                    )
                })?;
            info!(
                "seeded {} embedded prompt templates to {}",
                BUNDLED_PROMPTS.files().count(),
                storage.prompts_dir.display()
            );
        }
    }

    Ok(())
}

fn dir_is_empty(path: &Path) -> Result<bool> {
    let mut entries = std::fs::read_dir(path)?;
    Ok(entries.next().is_none())
}

/// The prompt templates this build ships, as (file name, content) pairs.
/// Prefers a loose `prompts/` dir near the executable (dev parity with the
/// repo checkout), falling back to the embedded copies.
pub fn bundled_prompt_files() -> Vec<(String, String)> {
    if let Some(dir) = bundled_prompts_dir()
        && let Ok(entries) = std::fs::read_dir(&dir)
    {
        let mut files: Vec<(String, String)> = entries
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                if path.extension().and_then(|value| value.to_str()) != Some("yaml") {
                    return None;
                }
                let name = path.file_name()?.to_str()?.to_string();
                let content = std::fs::read_to_string(&path).ok()?;
                Some((name, content))
            })
            .collect();
        if !files.is_empty() {
            files.sort();
            return files;
        }
    }

    let mut files: Vec<(String, String)> = BUNDLED_PROMPTS
        .files()
        .filter_map(|file| {
            let path = file.path();
            if path.extension().and_then(|value| value.to_str()) != Some("yaml") {
                return None;
            }
            let name = path.file_name()?.to_str()?.to_string();
            Some((name, file.contents_utf8()?.to_string()))
        })
        .collect();
    files.sort();
    files
}

fn bundled_prompts_dir() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    let candidates = [
        exe_dir.join("prompts"),
        exe_dir.parent()?.join("prompts"),
        std::env::current_dir().ok()?.join("prompts"),
    ];
    candidates.into_iter().find(|p| p.is_dir())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

pub async fn bootstrap_db(config: &AppConfig) -> Result<()> {
    // Registry of workspaces (meta DB) + the default workspace's data file
    // (the existing primary database). Other workspace files are created lazily
    // when first activated.
    let root = config
        .storage
        .database_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let default_db_filename = config
        .storage
        .database_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("haie.db")
        .to_string();
    db::initialize_meta(root.join("meta.db"), default_db_filename).await?;
    db::initialize(config).await
}
