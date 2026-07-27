use crate::{
    config::{
        EmbeddingConfig, EmbeddingProvider, LlmConfig, LlmProvider, custom_model_label,
        infer_embedding_provider, infer_llm_provider, normalize_api_key,
    },
    error::AppError,
    models::settings::UiLanguage,
    runtime::UiEvent,
    startup::{self, LoginStartupStatus},
    ui::{style, toast::ToastKind},
};

use super::{MsgChannel, PanelCtx};

enum Msg {
    Loaded {
        embedding_dimensions: Option<u32>,
        ui_language: UiLanguage,
        graph_retrieval_enabled: bool,
        login_startup: Result<LoginStartupStatus, String>,
    },
    LoadError(String),
    Saved(&'static str),
    StartupSaved(LoginStartupStatus),
    SaveError(String),
}

#[derive(Default)]
pub struct Panel {
    channel: Option<MsgChannel<Msg>>,
    initialized: bool,
    /// Tracks the workspace whose `AppState` the form was populated from, so a
    /// switch re-populates — unless the user has unsaved edits.
    loaded_workspace: Option<i64>,
    loading: bool,

    ui_language: UiLanguage,
    graph_retrieval_enabled: bool,

    login_startup_supported: bool,
    login_startup_enabled: bool,
    login_startup_loading: bool,

    llm_base_url: String,
    llm_provider: LlmProvider,
    llm_model: String,
    llm_api_key: String,
    llm_key_revealed: bool,
    llm_dirty: bool,

    embed_base_url: String,
    embed_provider: EmbeddingProvider,
    embed_model: String,
    embed_api_key: String,
    embed_key_revealed: bool,
    embed_dirty: bool,

    contact_email: String,
    contact_email_dirty: bool,

    semantic_scholar_api_key: String,
    s2_key_revealed: bool,
    s2_dirty: bool,

    embedding_dim_persisted: Option<u32>,
    embedding_dim_input: String,
    embedding_confirm_open: bool,

    /// Which section's save is in flight (the `Msg::Saved` label); all save
    /// buttons disable until it completes.
    saving: Option<&'static str>,
    /// Persistent error from the last failed load/save. Successes toast.
    error: Option<String>,
}

impl Panel {
    pub fn show(&mut self, ui: &mut egui::Ui, ctx: &PanelCtx<'_>) {
        if self.channel.is_none() {
            self.channel = Some(MsgChannel::default());
        }
        self.drain(ctx);
        if !self.initialized {
            self.initialized = true;
            self.loaded_workspace = Some(ctx.active_workspace_id);
            self.populate_from_state(ctx);
            self.spawn_load(ctx);
        } else if self.loaded_workspace != Some(ctx.active_workspace_id) {
            self.loaded_workspace = Some(ctx.active_workspace_id);
            let dirty =
                self.llm_dirty || self.embed_dirty || self.contact_email_dirty || self.s2_dirty;
            if !dirty {
                self.populate_from_state(ctx);
                self.spawn_load(ctx);
            }
        }

        style::panel_header_icon(ui, style::icon::GEAR, ctx.t("Settings"), None);

        if self.loading && self.embedding_dim_persisted.is_none() {
            ui.label(ctx.t("Loading settings..."));
            return;
        }

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.section_interface(ui, ctx);
                ui.add_space(8.0);
                ui.separator();
                self.section_login_startup(ui, ctx);
                ui.add_space(8.0);
                ui.separator();
                self.section_llm(ui, ctx);
                ui.add_space(8.0);
                ui.separator();
                self.section_embedding_endpoint(ui, ctx);
                ui.add_space(8.0);
                ui.separator();
                self.section_contact_email(ui, ctx);
                ui.add_space(8.0);
                ui.separator();
                self.section_semantic_scholar(ui, ctx);
                ui.add_space(8.0);
                ui.separator();
                self.section_paths(ui, ctx);

                ui.add_space(12.0);
                if let Some(err) = self.error.clone()
                    && style::error_notice(ui, &err, None) == style::NoticeAction::Dismiss
                {
                    self.error = None;
                }
            });

        if self.embedding_confirm_open {
            self.show_embedding_confirm(ui.ctx(), ctx);
        }
    }

    fn drain(&mut self, ctx: &PanelCtx<'_>) {
        let Some(channel) = self.channel.as_mut() else {
            return;
        };
        while let Ok(msg) = channel.rx.try_recv() {
            match msg {
                Msg::Loaded {
                    embedding_dimensions,
                    ui_language,
                    graph_retrieval_enabled,
                    login_startup,
                } => {
                    self.ui_language = ui_language;
                    self.graph_retrieval_enabled = graph_retrieval_enabled;
                    match login_startup {
                        Ok(status) => {
                            self.login_startup_supported = status.supported;
                            self.login_startup_enabled = status.enabled;
                        }
                        Err(err) => {
                            self.login_startup_supported = false;
                            self.login_startup_enabled = false;
                            self.error =
                                Some(format!("Failed to read login startup setting: {err}"));
                        }
                    }
                    self.login_startup_loading = false;
                    self.embedding_dim_persisted = embedding_dimensions;
                    if let Some(dim) = embedding_dimensions {
                        self.embedding_dim_input = dim.to_string();
                    }
                    self.loading = false;
                }
                Msg::LoadError(err) => {
                    self.loading = false;
                    self.login_startup_loading = false;
                    self.error = Some(format!("Failed to load settings: {err}"));
                }
                Msg::Saved(what) => {
                    self.saving = None;
                    let _ = ctx.ui_tx.send(UiEvent::Toast {
                        kind: ToastKind::Success,
                        message: format!("{what} saved."),
                    });
                    match what {
                        "LLM endpoint" => self.llm_dirty = false,
                        "Embedding endpoint" => self.embed_dirty = false,
                        "Contact email" => self.contact_email_dirty = false,
                        "Semantic Scholar key" => self.s2_dirty = false,
                        _ => {}
                    }
                }
                Msg::StartupSaved(status) => {
                    self.saving = None;
                    self.login_startup_supported = status.supported;
                    self.login_startup_enabled = status.enabled;
                    let _ = ctx.ui_tx.send(UiEvent::Toast {
                        kind: ToastKind::Success,
                        message: "Startup setting saved.".to_string(),
                    });
                }
                Msg::SaveError(err) => {
                    self.saving = None;
                    self.error = Some(format!("Save failed: {err}"));
                }
            }
        }
    }

    fn populate_from_state(&mut self, ctx: &PanelCtx<'_>) {
        let cfg = &ctx.state.config;
        self.ui_language = ctx.language;
        self.llm_provider = cfg.llm.effective_provider();
        self.graph_retrieval_enabled = true;
        self.llm_base_url = cfg.llm.base_url.clone();
        self.llm_model = cfg.llm.model.clone();
        self.llm_api_key = cfg.llm.api_key.clone();
        self.embed_provider = cfg.embedding.effective_provider();
        self.embed_base_url = cfg.embedding.base_url.clone();
        self.embed_model = cfg.embedding.model.clone();
        self.embed_api_key = cfg.embedding.api_key.clone();
        self.contact_email = cfg.contact_email.clone();
        self.semantic_scholar_api_key = cfg.semantic_scholar_api_key.clone();
        self.embedding_dim_input = cfg.embedding_dimensions.to_string();
    }

    fn spawn_load(&mut self, ctx: &PanelCtx<'_>) {
        self.loading = true;
        self.login_startup_loading = true;
        let Some(channel) = self.channel.as_ref() else {
            return;
        };
        let tx = channel.tx.clone();
        let svc = ctx.state.settings_service.clone();
        ctx.handle.spawn(async move {
            match svc.get_settings().await {
                Ok(resp) => {
                    let dim = svc.get_embedding_dimensions().await.ok().flatten();
                    let graph_retrieval_enabled = svc
                        .get_graph_retrieval()
                        .await
                        .map(|(enabled, _)| enabled)
                        .unwrap_or(true);
                    let login_startup = blocking_login_startup_status().await;
                    let _ = tx.send(Msg::Loaded {
                        embedding_dimensions: dim,
                        ui_language: resp.ui_language,
                        graph_retrieval_enabled,
                        login_startup,
                    });
                }
                Err(err) => {
                    let _ = tx.send(Msg::LoadError(err.to_string()));
                }
            }
        });
    }

    fn section_interface(&mut self, ui: &mut egui::Ui, ctx: &PanelCtx<'_>) {
        style::section_heading(ui, ctx.t("Interface"));
        ui.horizontal(|ui| {
            ui.label(ctx.t("Language"));
            let mut next = self.ui_language;
            egui::ComboBox::from_id_salt("settings-language-combo")
                .selected_text(next.label())
                .show_ui(ui, |ui| {
                    for language in UiLanguage::ALL {
                        ui.selectable_value(&mut next, language, language.label());
                    }
                });
            if next != self.ui_language {
                self.ui_language = next;
                self.save_language(ctx, next);
            }
        });
        ui.add_space(4.0);
        let mut graph_enabled = self.graph_retrieval_enabled;
        let response = ui.add_enabled(
            !self.loading && self.saving.is_none(),
            egui::Checkbox::new(
                &mut graph_enabled,
                ctx.t("Use knowledge graph in hybrid search"),
            ),
        );
        if response.changed() && graph_enabled != self.graph_retrieval_enabled {
            self.graph_retrieval_enabled = graph_enabled;
            self.save_graph_retrieval(ctx, graph_enabled);
        }
    }

    fn section_login_startup(&mut self, ui: &mut egui::Ui, ctx: &PanelCtx<'_>) {
        style::section_heading(ui, ctx.t("Startup"));
        let mut enabled = self.login_startup_enabled;
        let can_edit =
            self.login_startup_supported && !self.login_startup_loading && self.saving.is_none();
        let response = ui.add_enabled(
            can_edit,
            egui::Checkbox::new(&mut enabled, ctx.t("Start ResearchWiki at login")),
        );
        if response.changed() {
            self.login_startup_enabled = enabled;
            self.save_login_startup(ctx, enabled);
        }

        if self.login_startup_supported {
            style::muted_label(
                ui,
                ctx.t("Launch hidden in the system tray so scheduled gathers can run."),
            );
        } else {
            style::muted_label(ui, ctx.t("Available in macOS and Windows desktop builds."));
        }

        if self.login_startup_loading {
            style::loading_indicator(ui, ctx.t("Loading settings..."));
        } else if self.saving == Some("Startup setting") {
            style::loading_indicator(ui, ctx.t("Saving…"));
        }
    }

    fn section_llm(&mut self, ui: &mut egui::Ui, ctx: &PanelCtx<'_>) {
        style::section_heading(ui, ctx.t("LLM endpoint"));
        style::muted_label(
            ui,
            ctx.t("Changes are saved to settings.json. New LLM requests use them immediately."),
        );
        ui.add_space(4.0);

        egui::Grid::new("settings-llm-grid")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label(ctx.t("Provider"));
                let old_provider = self.llm_provider;
                egui::ComboBox::from_id_salt("settings-llm-provider")
                    .selected_text(self.llm_provider.label())
                    .show_ui(ui, |ui| {
                        for provider in LlmProvider::ALL {
                            ui.selectable_value(&mut self.llm_provider, provider, provider.label());
                        }
                    });
                if self.llm_provider != old_provider {
                    apply_llm_provider_defaults(
                        old_provider,
                        self.llm_provider,
                        &mut self.llm_base_url,
                        &mut self.llm_model,
                    );
                    self.llm_dirty = true;
                }
                ui.end_row();

                ui.label(ctx.t("Base URL"));
                if ui.text_edit_singleline(&mut self.llm_base_url).changed() {
                    if let Some(provider) = infer_llm_provider(&self.llm_base_url) {
                        self.llm_provider = provider;
                    }
                    self.llm_dirty = true;
                }
                ui.end_row();

                ui.label(ctx.t("Model"));
                if model_combo(
                    ui,
                    "settings-llm-model",
                    self.llm_provider.model_presets(),
                    &mut self.llm_model,
                    ctx.t(custom_model_label()),
                ) {
                    self.llm_dirty = true;
                }
                ui.end_row();

                ui.label(ctx.t("API key"));
                let resp = style::secret_edit(
                    ui,
                    &mut self.llm_api_key,
                    &mut self.llm_key_revealed,
                    ctx.t("(no key set)"),
                );
                if resp.changed() {
                    self.llm_dirty = true;
                }
                ui.end_row();
            });

        ui.horizontal(|ui| {
            let save_enabled = self.llm_dirty
                && self.saving.is_none()
                && !self.llm_base_url.trim().is_empty()
                && !self.llm_model.trim().is_empty();
            if ui
                .add_enabled(save_enabled, egui::Button::new(ctx.t("Save LLM endpoint")))
                .clicked()
            {
                self.save_llm(ctx);
            }
            if self.saving == Some("LLM endpoint") {
                style::loading_indicator(ui, ctx.t("Saving…"));
            } else if self.llm_dirty {
                ui.label(egui::RichText::new(ctx.t("unsaved changes")).italics());
            }
        });
    }

    fn section_contact_email(&mut self, ui: &mut egui::Ui, ctx: &PanelCtx<'_>) {
        style::section_heading(ui, ctx.t("Contact email"));
        style::muted_label(
            ui,
            ctx.t(
                "Sent to scholarly APIs (OpenAlex, Crossref, Unpaywall). Required for Unpaywall; leave blank to skip it. New gathers use saved changes immediately.",
            ),
        );
        ui.add_space(4.0);

        egui::Grid::new("settings-contact-grid")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label(ctx.t("Email"));
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.contact_email)
                            .hint_text("you@example.com"),
                    )
                    .changed()
                {
                    self.contact_email_dirty = true;
                }
                ui.end_row();
            });

        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    self.contact_email_dirty && self.saving.is_none(),
                    egui::Button::new(ctx.t("Save contact email")),
                )
                .clicked()
            {
                self.save_contact_email(ctx);
            }
            if self.saving == Some("Contact email") {
                style::loading_indicator(ui, ctx.t("Saving…"));
            } else if self.contact_email_dirty {
                ui.label(egui::RichText::new(ctx.t("unsaved changes")).italics());
            }
        });
    }

    fn section_semantic_scholar(&mut self, ui: &mut egui::Ui, ctx: &PanelCtx<'_>) {
        style::section_heading(ui, ctx.t("Semantic Scholar API key"));
        style::muted_label(
            ui,
            ctx.t(
                "Optional. The Semantic Scholar gather source only runs when a key is set (its keyless tier is rate-limited). Get one free at semanticscholar.org. New gathers use saved changes immediately.",
            ),
        );
        ui.add_space(4.0);

        egui::Grid::new("settings-s2-grid")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label(ctx.t("API key"));
                if style::secret_edit(
                    ui,
                    &mut self.semantic_scholar_api_key,
                    &mut self.s2_key_revealed,
                    ctx.t("(leave blank to skip Semantic Scholar)"),
                )
                .changed()
                {
                    self.s2_dirty = true;
                }
                ui.end_row();
            });

        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    self.s2_dirty && self.saving.is_none(),
                    egui::Button::new(ctx.t("Save key")),
                )
                .clicked()
            {
                self.save_semantic_scholar(ctx);
            }
            if self.saving == Some("Semantic Scholar key") {
                style::loading_indicator(ui, ctx.t("Saving…"));
            } else if self.s2_dirty {
                ui.label(egui::RichText::new(ctx.t("unsaved changes")).italics());
            }
        });
    }

    fn section_embedding_endpoint(&mut self, ui: &mut egui::Ui, ctx: &PanelCtx<'_>) {
        style::section_heading(ui, ctx.t("Embedding endpoint"));
        style::muted_label(
            ui,
            ctx.t(
                "Used to embed article chunks for semantic + hybrid search. New embedding requests use saved changes immediately.",
            ),
        );
        ui.add_space(4.0);

        egui::Grid::new("settings-embed-endpoint-grid")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label(ctx.t("Provider"));
                let old_provider = self.embed_provider;
                egui::ComboBox::from_id_salt("settings-embed-provider")
                    .selected_text(self.embed_provider.label())
                    .show_ui(ui, |ui| {
                        for provider in EmbeddingProvider::ALL {
                            ui.selectable_value(
                                &mut self.embed_provider,
                                provider,
                                provider.label(),
                            );
                        }
                    });
                if self.embed_provider != old_provider {
                    apply_embedding_provider_defaults(
                        old_provider,
                        self.embed_provider,
                        &mut self.embed_base_url,
                        &mut self.embed_model,
                    );
                    self.apply_known_embedding_dimension();
                    self.embed_dirty = true;
                }
                ui.end_row();

                ui.label(ctx.t("Base URL"));
                if ui.text_edit_singleline(&mut self.embed_base_url).changed() {
                    if let Some(provider) = infer_embedding_provider(&self.embed_base_url) {
                        self.embed_provider = provider;
                        self.apply_known_embedding_dimension();
                    }
                    self.embed_dirty = true;
                }
                ui.end_row();

                ui.label(ctx.t("Model"));
                if model_combo(
                    ui,
                    "settings-embed-model",
                    self.embed_provider.model_presets(),
                    &mut self.embed_model,
                    ctx.t(custom_model_label()),
                ) {
                    self.apply_known_embedding_dimension();
                    self.embed_dirty = true;
                }
                ui.end_row();

                ui.label(ctx.t("Embedding size"));
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut self.embedding_dim_input)
                                .desired_width(80.0),
                        )
                        .changed()
                    {
                        self.embed_dirty = true;
                    }
                    ui.label(format!(
                        "{} {}",
                        ctx.t("Current dimension:"),
                        ctx.state.config.embedding_dimensions
                    ));
                });
                ui.end_row();

                ui.label(ctx.t("API key"));
                let resp = style::secret_edit(
                    ui,
                    &mut self.embed_api_key,
                    &mut self.embed_key_revealed,
                    ctx.t("(leave blank for local servers)"),
                );
                if resp.changed() {
                    self.embed_dirty = true;
                }
                ui.end_row();
            });

        if let Some(dim) = self.embedding_dim_persisted
            && dim != ctx.state.config.embedding_dimensions
        {
            ui.colored_label(
                egui::Color32::from_rgb(180, 120, 0),
                format!("Saved size: {dim} (applying now)"),
            );
        }
        if !self.embedding_dim_input.trim().is_empty()
            && !embedding_dimension_input_is_valid(&self.embedding_dim_input)
        {
            ui.colored_label(
                egui::Color32::from_rgb(180, 120, 0),
                ctx.t("Embedding size must be 1–8192."),
            );
        }

        ui.horizontal(|ui| {
            let save_enabled = self.embed_dirty
                && self.saving.is_none()
                && !self.embed_base_url.trim().is_empty()
                && !self.embed_model.trim().is_empty()
                && embedding_dimension_input_is_valid(&self.embedding_dim_input);
            if ui
                .add_enabled(
                    save_enabled,
                    egui::Button::new(ctx.t("Save embedding settings")),
                )
                .clicked()
            {
                self.save_embedding_endpoint(ctx);
            }
            if self.saving == Some("Embedding endpoint") {
                style::loading_indicator(ui, ctx.t("Saving…"));
            } else if self.embed_dirty {
                ui.label(egui::RichText::new(ctx.t("unsaved changes")).italics());
            }
        });
    }

    fn section_paths(&mut self, ui: &mut egui::Ui, ctx: &PanelCtx<'_>) {
        style::section_heading(ui, ctx.t("Paths"));
        let storage = &ctx.state.config.storage;
        egui::Grid::new("settings-paths-grid")
            .num_columns(2)
            .spacing([8.0, 4.0])
            .show(ui, |ui| {
                path_row(ui, ctx, "Database", &storage.database_path);
                path_row(ui, ctx, "Prompts", &storage.prompts_dir);
                path_row(ui, ctx, "Wiki export", &storage.wiki_export_dir);
                path_row(ui, ctx, "Settings file", &storage.settings_file);
            });
    }

    fn show_embedding_confirm(&mut self, egui_ctx: &egui::Context, ctx: &PanelCtx<'_>) {
        if egui_ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.embedding_confirm_open = false;
            return;
        }
        let mut close = false;
        let mut confirm = false;
        let new_dim = self.embedding_dim_input.trim().parse::<u32>().unwrap_or(0);

        egui::Window::new(ctx.t("Confirm dimension change"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(egui_ctx, |ui| {
                ui.label(ctx.t(
                    "Changing the embedding dimension rebuilds the existing vector \
                     table immediately. All article and entity embeddings \
                     will need to be regenerated from scratch.",
                ));
                ui.add_space(6.0);
                ui.label(format!(
                    "Current: {} -> New: {new_dim}",
                    ctx.state.config.embedding_dimensions,
                ));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button(ctx.t("Cancel")).clicked() {
                        close = true;
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new(ctx.t("Drop embeddings and save"))
                                    .color(egui::Color32::WHITE),
                            )
                            .fill(egui::Color32::from_rgb(160, 30, 30)),
                        )
                        .clicked()
                    {
                        confirm = true;
                    }
                });
            });

        if confirm {
            self.save_embedding_endpoint_with_dim(ctx, Some(new_dim));
            self.embedding_dim_persisted = Some(new_dim);
            close = true;
        }
        if close {
            self.embedding_confirm_open = false;
        }
    }

    fn save_llm(&mut self, ctx: &PanelCtx<'_>) {
        let Some(channel) = self.channel.as_ref() else {
            return;
        };
        self.saving = Some("LLM endpoint");
        let tx = channel.tx.clone();
        let ui_tx = ctx.ui_tx.clone();
        let mut new_llm: LlmConfig = ctx.state.config.llm.clone();
        new_llm.provider = Some(self.llm_provider);
        new_llm.base_url = self.llm_base_url.trim().trim_end_matches('/').to_string();
        new_llm.model = self.llm_model.trim().to_string();
        new_llm.api_key = normalize_api_key(&self.llm_api_key);
        let svc = ctx.state.settings_service.clone();
        ctx.handle.spawn(async move {
            let result = svc.set_llm_config(new_llm.clone()).await;
            let _ = match result {
                Ok(()) => {
                    let _ = ui_tx.send(UiEvent::LlmConfigChanged(new_llm));
                    tx.send(Msg::Saved("LLM endpoint"))
                }
                Err(err) => tx.send(Msg::SaveError(err.to_string())),
            };
        });
    }

    fn save_contact_email(&mut self, ctx: &PanelCtx<'_>) {
        let Some(channel) = self.channel.as_ref() else {
            return;
        };
        self.saving = Some("Contact email");
        let tx = channel.tx.clone();
        let ui_tx = ctx.ui_tx.clone();
        let email = {
            let trimmed = self.contact_email.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        let svc = ctx.state.settings_service.clone();
        ctx.handle.spawn(async move {
            let result = svc.set_contact_email(email.clone()).await;
            let _ = match result {
                Ok(()) => {
                    let _ = ui_tx.send(UiEvent::ContactEmailChanged(email));
                    tx.send(Msg::Saved("Contact email"))
                }
                Err(err) => tx.send(Msg::SaveError(err.to_string())),
            };
        });
    }

    fn save_semantic_scholar(&mut self, ctx: &PanelCtx<'_>) {
        let Some(channel) = self.channel.as_ref() else {
            return;
        };
        self.saving = Some("Semantic Scholar key");
        let tx = channel.tx.clone();
        let ui_tx = ctx.ui_tx.clone();
        let key = {
            let trimmed = self.semantic_scholar_api_key.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        let svc = ctx.state.settings_service.clone();
        ctx.handle.spawn(async move {
            let result = svc.set_semantic_scholar_api_key(key.clone()).await;
            let _ = match result {
                Ok(()) => {
                    let _ = ui_tx.send(UiEvent::SemanticScholarApiKeyChanged(key));
                    tx.send(Msg::Saved("Semantic Scholar key"))
                }
                Err(err) => tx.send(Msg::SaveError(err.to_string())),
            };
        });
    }

    fn save_language(&mut self, ctx: &PanelCtx<'_>, language: UiLanguage) {
        let Some(channel) = self.channel.as_ref() else {
            return;
        };
        let tx = channel.tx.clone();
        let ui_tx = ctx.ui_tx.clone();
        let svc = ctx.state.settings_service.clone();
        ctx.handle.spawn(async move {
            let result = svc.set_ui_language(language).await;
            let _ = match result {
                Ok(()) => {
                    let _ = ui_tx.send(UiEvent::LanguageChanged(language));
                    tx.send(Msg::Saved("Language"))
                }
                Err(err) => tx.send(Msg::SaveError(err.to_string())),
            };
        });
    }

    fn save_graph_retrieval(&mut self, ctx: &PanelCtx<'_>, enabled: bool) {
        let Some(channel) = self.channel.as_ref() else {
            return;
        };
        self.saving = Some("Graph retrieval");
        let tx = channel.tx.clone();
        let svc = ctx.state.settings_service.clone();
        ctx.handle.spawn(async move {
            let result = svc.set_graph_retrieval_enabled(enabled).await;
            let _ = match result {
                Ok(()) => tx.send(Msg::Saved("Graph retrieval")),
                Err(err) => tx.send(Msg::SaveError(err.to_string())),
            };
        });
    }

    fn save_login_startup(&mut self, ctx: &PanelCtx<'_>, enabled: bool) {
        let Some(channel) = self.channel.as_ref() else {
            return;
        };
        self.saving = Some("Startup setting");
        let tx = channel.tx.clone();
        ctx.handle.spawn(async move {
            let result = blocking_set_login_startup_enabled(enabled).await;
            let _ = match result {
                Ok(status) => tx.send(Msg::StartupSaved(status)),
                Err(err) => tx.send(Msg::SaveError(err)),
            };
        });
    }

    fn apply_known_embedding_dimension(&mut self) {
        let Some(dim) = self
            .embed_provider
            .known_dimensions(self.embed_model.trim())
        else {
            return;
        };
        let next = dim.to_string();
        if self.embedding_dim_input.trim() != next {
            self.embedding_dim_input = next;
            self.embed_dirty = true;
        }
    }

    fn save_embedding_endpoint(&mut self, ctx: &PanelCtx<'_>) {
        let Some(dim) = parse_embedding_dimension_input(&self.embedding_dim_input) else {
            self.error = Some("Embedding size must be a number from 1 to 8192.".to_string());
            return;
        };

        if dim != ctx.state.config.embedding_dimensions {
            self.embedding_confirm_open = true;
            return;
        }

        let dim_to_persist = self
            .embedding_dim_persisted
            .filter(|persisted| *persisted != dim)
            .map(|_| dim);
        self.save_embedding_endpoint_with_dim(ctx, dim_to_persist);
    }

    fn save_embedding_endpoint_with_dim(&mut self, ctx: &PanelCtx<'_>, new_dim: Option<u32>) {
        let Some(channel) = self.channel.as_ref() else {
            return;
        };
        self.saving = Some("Embedding endpoint");
        let tx = channel.tx.clone();
        let ui_tx = ctx.ui_tx.clone();
        let new_embed = EmbeddingConfig {
            provider: Some(self.embed_provider),
            base_url: self.embed_base_url.trim().trim_end_matches('/').to_string(),
            model: self.embed_model.trim().to_string(),
            api_key: normalize_api_key(&self.embed_api_key),
        };
        if let Some(new_dim) = new_dim {
            self.embedding_dim_persisted = Some(new_dim);
        }
        let svc = ctx.state.settings_service.clone();
        ctx.handle.spawn(async move {
            let result = async {
                svc.set_embedding_config(new_embed.clone()).await?;
                if let Some(new_dim) = new_dim {
                    svc.set_embedding_dimensions(new_dim).await?;
                }
                Ok::<(), AppError>(())
            }
            .await;
            let _ = match result {
                Ok(()) => {
                    let _ = ui_tx.send(UiEvent::EmbeddingConfigChanged {
                        embedding: new_embed,
                        embedding_dimensions: new_dim,
                    });
                    tx.send(Msg::Saved("Embedding endpoint"))
                }
                Err(err) => tx.send(Msg::SaveError(err.to_string())),
            };
        });
    }
}

async fn blocking_login_startup_status() -> Result<LoginStartupStatus, String> {
    tokio::task::spawn_blocking(startup::login_startup_status)
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

async fn blocking_set_login_startup_enabled(enabled: bool) -> Result<LoginStartupStatus, String> {
    tokio::task::spawn_blocking(move || startup::set_login_startup_enabled(enabled))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

fn model_combo(
    ui: &mut egui::Ui,
    id: &'static str,
    presets: &[&'static str],
    model: &mut String,
    custom_label: &'static str,
) -> bool {
    let current_is_preset = presets.iter().any(|preset| *preset == model.trim());
    let mut selected = if current_is_preset {
        model.trim().to_string()
    } else {
        custom_label.to_string()
    };
    let selected_text = if current_is_preset {
        model.trim().to_string()
    } else if model.trim().is_empty() {
        custom_label.to_string()
    } else {
        model.trim().to_string()
    };
    let mut changed = false;

    egui::ComboBox::from_id_salt(id)
        .selected_text(selected_text)
        .show_ui(ui, |ui| {
            for preset in presets {
                ui.selectable_value(&mut selected, (*preset).to_string(), *preset);
            }
            ui.selectable_value(&mut selected, custom_label.to_string(), custom_label);
        });

    if selected != custom_label && selected != model.trim() {
        *model = selected.clone();
        changed = true;
    }

    if selected == custom_label
        && ui
            .add(egui::TextEdit::singleline(model).hint_text(custom_label))
            .changed()
    {
        changed = true;
    }

    changed
}

fn parse_embedding_dimension_input(value: &str) -> Option<u32> {
    value
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|dim| (1..=8192).contains(dim))
}

fn embedding_dimension_input_is_valid(value: &str) -> bool {
    parse_embedding_dimension_input(value).is_some()
}

fn apply_llm_provider_defaults(
    old: LlmProvider,
    new: LlmProvider,
    base_url: &mut String,
    model: &mut String,
) {
    if should_replace_base_url(old, base_url) {
        *base_url = new.default_base_url().to_string();
    }
    if should_replace_model(old.model_presets(), model) {
        *model = new.default_model().to_string();
    }
}

fn apply_embedding_provider_defaults(
    old: EmbeddingProvider,
    new: EmbeddingProvider,
    base_url: &mut String,
    model: &mut String,
) {
    if should_replace_base_url_for_embedding(old, base_url) {
        *base_url = new.default_base_url().to_string();
    }
    if should_replace_model(old.model_presets(), model) {
        *model = new.default_model().to_string();
    }
}

fn should_replace_base_url(old: LlmProvider, base_url: &str) -> bool {
    base_url.trim().is_empty() || infer_llm_provider(base_url) == Some(old)
}

fn should_replace_base_url_for_embedding(old: EmbeddingProvider, base_url: &str) -> bool {
    base_url.trim().is_empty() || infer_embedding_provider(base_url) == Some(old)
}

fn should_replace_model(old_presets: &[&'static str], model: &str) -> bool {
    let trimmed = model.trim();
    trimmed.is_empty() || old_presets.iter().any(|preset| *preset == trimmed)
}

fn path_row(ui: &mut egui::Ui, ctx: &PanelCtx<'_>, label: &'static str, path: &std::path::Path) {
    ui.label(ctx.t(label));
    let display = path.display().to_string();
    ui.horizontal(|ui| {
        ui.add(egui::Label::new(egui::RichText::new(&display).monospace()).truncate());
        if ui.small_button(ctx.t("Copy")).clicked() {
            ui.ctx().copy_text(display.clone());
        }
        if path.exists() && ui.small_button(ctx.t("Open folder")).clicked() {
            let target = if path.is_dir() {
                path.to_path_buf()
            } else {
                path.parent()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_else(|| path.to_path_buf())
            };
            let _ = open_in_file_manager(&target);
        }
    });
    ui.end_row();
}

fn open_in_file_manager(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
}
