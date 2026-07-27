use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AiProvider {
    Openai,
}

impl AiProvider {
    pub const ALL: [Self; 1] = [Self::Openai];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
        }
    }

    pub fn env_key(self) -> &'static str {
        match self {
            Self::Openai => "OPENAI_API_KEY",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ApiKeyStatus {
    pub provider: AiProvider,
    pub is_configured: bool,
    pub masked_key: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SchedulerSettings {
    pub arxiv_schedule_hour: u8,
    pub arxiv_schedule_minute: u8,
    pub pmc_schedule_hour: u8,
    pub pmc_schedule_minute: u8,
    pub pubmed_schedule_hour: u8,
    pub pubmed_schedule_minute: u8,
    pub enabled: bool,
}

impl Default for SchedulerSettings {
    fn default() -> Self {
        Self {
            arxiv_schedule_hour: 19,
            arxiv_schedule_minute: 0,
            pmc_schedule_hour: 18,
            pmc_schedule_minute: 0,
            pubmed_schedule_hour: 18,
            pubmed_schedule_minute: 30,
            enabled: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum UiLanguage {
    #[default]
    English,
    Korean,
}

impl UiLanguage {
    pub const ALL: [Self; 2] = [Self::English, Self::Korean];

    pub fn label(self) -> &'static str {
        match self {
            Self::English => "English",
            Self::Korean => "한국어",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StoredSettings {
    #[serde(default)]
    pub api_keys: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub scheduler: SchedulerSettings,
    #[serde(default = "default_true")]
    pub library_enabled: bool,
    #[serde(default = "default_true")]
    pub kg_enabled: bool,
    /// Whether graph-based retrieval participates in hybrid search. Explicit
    /// `graph` mode searches ignore this and always run.
    #[serde(default = "default_true")]
    pub graph_retrieval_enabled: bool,
    /// Traversal depth for graph retrieval. `None` uses the default (2).
    #[serde(default)]
    pub graph_retrieval_max_hops: Option<u8>,
    #[serde(default)]
    pub llm: Option<crate::config::LlmConfig>,
    #[serde(default)]
    pub embedding: Option<crate::config::EmbeddingConfig>,
    #[serde(default)]
    pub embedding_dimensions: Option<u32>,
    #[serde(default)]
    pub ui_language: UiLanguage,
    /// Contact email for polite-pool/Unpaywall API requests. Unset until the
    /// user provides one in setup or Settings.
    #[serde(default)]
    pub contact_email: Option<String>,
    /// Semantic Scholar API key. Unset disables that gather source.
    #[serde(default)]
    pub semantic_scholar_api_key: Option<String>,
    /// Whether the guided research-setup step has been completed. `None` means
    /// unknown (legacy installs predating the wizard); startup treats an already
    /// configured legacy install as complete.
    #[serde(default)]
    pub setup_complete: Option<bool>,
}

fn default_true() -> bool {
    true
}

// Manual impl so a missing settings.json behaves like an empty one: the
// derived Default would zero the `default_true` feature flags.
impl Default for StoredSettings {
    fn default() -> Self {
        Self {
            api_keys: std::collections::BTreeMap::new(),
            scheduler: SchedulerSettings::default(),
            library_enabled: true,
            kg_enabled: true,
            graph_retrieval_enabled: true,
            graph_retrieval_max_hops: None,
            llm: None,
            embedding: None,
            embedding_dimensions: None,
            ui_language: UiLanguage::default(),
            contact_email: None,
            semantic_scholar_api_key: None,
            setup_complete: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SettingsResponse {
    pub api_keys: Vec<ApiKeyStatus>,
    pub scheduler: SchedulerSettings,
    pub ui_language: UiLanguage,
}

#[derive(Debug, Deserialize)]
pub struct SettingsUpdate {
    #[serde(default)]
    pub scheduler: Option<SchedulerSettings>,
    #[serde(default)]
    pub ui_language: Option<UiLanguage>,
}

#[derive(Debug, Serialize)]
pub struct SchedulerStatusResponse {
    pub status: String,
    pub jobs: Vec<SchedulerJob>,
}

#[derive(Debug, Serialize)]
pub struct SchedulerJob {
    pub id: String,
    pub name: String,
    pub next_run: Option<String>,
}
