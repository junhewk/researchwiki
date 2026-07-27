use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use tracing::warn;

use crate::{
    error::{AppError, run_blocking_db},
    models::prompt::{
        ModelConfigCategory, ModelConfigEntry, ModelConfigUpdate, ModelConfigsUpdateRequest,
        PromptCreate, PromptFileConfig, PromptResponse, PromptVersionResponse, SchemaFieldResponse,
        SchemaResponse,
    },
};

#[derive(Clone)]
pub struct PromptService {
    prompts_dir: Arc<PathBuf>,
    database_path: Arc<PathBuf>,
}

impl PromptService {
    pub fn new(prompts_dir: PathBuf, database_path: PathBuf) -> Self {
        Self {
            prompts_dir: Arc::new(prompts_dir),
            database_path: Arc::new(database_path),
        }
    }

    pub async fn prompt_count(&self) -> Result<usize, AppError> {
        Ok(self.read_prompt_files().await?.len())
    }

    /// Propagates bundled prompt templates into the user's prompts dir.
    /// First-launch seeding only runs when the dir is empty, so without this
    /// an existing install never receives prompt updates shipped with the app.
    ///
    /// Ownership is tracked in a sidecar manifest recording the content the
    /// app last wrote per file: an on-disk file matching its manifest entry is
    /// app-owned and safe to overwrite; anything else was edited by the user
    /// and is left alone. Installs that predate the manifest fall back to
    /// comparing against the auto-seeded v1 row in `prompt_versions`.
    /// Returns the names of files written.
    pub async fn sync_bundled_prompts(
        &self,
        bundled: Vec<(String, String)>,
    ) -> Result<Vec<String>, AppError> {
        const MANIFEST_FILE: &str = ".bundled_manifest.json";

        tokio::fs::create_dir_all(&*self.prompts_dir).await?;
        let manifest_path = self.prompts_dir.join(MANIFEST_FILE);
        let mut manifest: BTreeMap<String, String> =
            match tokio::fs::read_to_string(&manifest_path).await {
                Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
                Err(error) => return Err(error.into()),
            };

        let mut written = Vec::new();
        let mut manifest_dirty = false;

        for (file_name, bundled_content) in bundled {
            let path = self.prompts_dir.join(&file_name);
            let on_disk = match tokio::fs::read_to_string(&path).await {
                Ok(content) => Some(content),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };

            let Some(on_disk) = on_disk else {
                // New bundled prompt: write it; seed_prompt_versions (which
                // runs after this) records version 1.
                tokio::fs::write(&path, &bundled_content).await?;
                manifest.insert(file_name.clone(), bundled_content);
                manifest_dirty = true;
                written.push(file_name);
                continue;
            };

            if on_disk == bundled_content {
                if manifest.get(&file_name) != Some(&bundled_content) {
                    manifest.insert(file_name.clone(), bundled_content);
                    manifest_dirty = true;
                }
                continue;
            }

            let app_owned = match manifest.get(&file_name) {
                Some(recorded) => *recorded == on_disk,
                None => self.is_unedited_seed(&file_name, &on_disk).await?,
            };
            if !app_owned {
                warn!("prompt {file_name} is locally modified; bundled update skipped");
                continue;
            }

            tokio::fs::write(&path, &bundled_content).await?;
            self.record_bundled_update(&file_name, &bundled_content)
                .await?;
            manifest.insert(file_name.clone(), bundled_content);
            manifest_dirty = true;
            written.push(file_name);
        }

        if manifest_dirty {
            let raw = serde_json::to_string_pretty(&manifest)
                .map_err(|error| AppError::Internal(error.to_string()))?;
            tokio::fs::write(&manifest_path, raw).await?;
        }
        Ok(written)
    }

    /// Manifest bootstrap for installs that predate it: the on-disk file is
    /// app-owned iff it exactly matches the auto-seeded v1 row and the user
    /// never saved a later version through the UI. When no version history
    /// exists at all (installs where seeding never ran), the on-disk content
    /// is recorded as v1 first — preserved and recoverable through the prompt
    /// UI — and then treated as app-owned. UI-edited prompts (version > 1 or
    /// content mismatch) are never touched.
    async fn is_unedited_seed(&self, file_name: &str, on_disk: &str) -> Result<bool, AppError> {
        let Some(name) = file_name.strip_suffix(".yaml") else {
            return Ok(false);
        };
        let parsed: PromptFileConfig = serde_yaml::from_str(on_disk).unwrap_or_default();
        let database_path = self.database_path.clone();
        let name = name.to_string();
        let on_disk = on_disk.to_string();

        run_blocking_db(move || {
            let conn = crate::db::open_connection(&*database_path)?;
            let latest: Option<(i64, String, Option<String>)> = conn
                .query_row(
                    "SELECT version, content, description FROM prompt_versions
                     WHERE prompt_name = ?1 ORDER BY version DESC LIMIT 1",
                    [name.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            match latest {
                Some((1, content, Some(description))) => Ok(description
                    == "Initial Rust backend import"
                    && content == on_disk),
                Some(_) => Ok(false),
                None => {
                    // Version history was never seeded here; archive the
                    // current content as v1 so the pre-update state stays
                    // recoverable, then let the bundled update proceed.
                    insert_prompt_version(
                        &conn,
                        &name,
                        1,
                        &on_disk,
                        parsed.model.as_deref(),
                        parsed.temperature,
                        Some("Initial Rust backend import"),
                        Some("system"),
                    )?;
                    Ok(true)
                }
            }
        })
        .await
    }

    async fn record_bundled_update(&self, file_name: &str, content: &str) -> Result<(), AppError> {
        let Some(name) = file_name.strip_suffix(".yaml") else {
            return Ok(());
        };
        let parsed: PromptFileConfig = serde_yaml::from_str(content).unwrap_or_default();
        let database_path = self.database_path.clone();
        let name = name.to_string();
        let content = content.to_string();

        run_blocking_db(move || {
            let conn = crate::db::open_connection(&*database_path)?;
            let next_version: i64 = conn.query_row(
                "SELECT COALESCE(MAX(version), 0) + 1 FROM prompt_versions WHERE prompt_name = ?1",
                [name.as_str()],
                |row| row.get(0),
            )?;
            insert_prompt_version(
                &conn,
                &name,
                next_version,
                &content,
                parsed.model.as_deref(),
                parsed.temperature,
                Some("Bundled prompt update (app upgrade)"),
                Some("system"),
            )?;
            Ok(())
        })
        .await
    }

    pub async fn seed_prompt_versions(&self) -> Result<(), AppError> {
        let files = self.read_prompt_files().await?;
        let database_path = self.database_path.clone();

        run_blocking_db(move || {
            let conn = crate::db::open_connection(&*database_path)?;

            for file in files {
                let version_exists: Option<i64> = conn
                    .query_row(
                        "SELECT version FROM prompt_versions WHERE prompt_name = ?1 LIMIT 1",
                        [file.name.as_str()],
                        |row| row.get(0),
                    )
                    .optional()?;

                if version_exists.is_none() {
                    insert_prompt_version(
                        &conn,
                        &file.name,
                        1,
                        &file.content,
                        file.config.model.as_deref(),
                        file.config.temperature,
                        Some("Initial Rust backend import"),
                        Some("system"),
                    )?;
                }
            }

            Ok(())
        })
        .await
    }

    pub async fn list_prompts(&self) -> Result<Vec<PromptResponse>, AppError> {
        let files = self.read_prompt_files().await?;
        let database_path = self.database_path.clone();

        run_blocking_db(move || {
            let conn = crate::db::open_connection(&*database_path)?;
            let mut prompts = Vec::with_capacity(files.len());

            for file in files {
                let stats = prompt_stats(&conn, &file.name)?;
                prompts.push(PromptResponse {
                    name: file.name,
                    content: file.content,
                    model: file.config.model,
                    temperature: file.config.temperature,
                    current_version: stats.current_version,
                    execution_count: stats.execution_count,
                    last_executed: stats.last_executed,
                });
            }

            prompts.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(prompts)
        })
        .await
    }

    pub async fn get_prompt(&self, name: &str) -> Result<PromptResponse, AppError> {
        let file = self.read_prompt_file(name).await?;
        let database_path = self.database_path.clone();
        let name = name.to_string();

        run_blocking_db(move || {
            let conn = crate::db::open_connection(&*database_path)?;
            let stats = prompt_stats(&conn, &name)?;

            Ok(PromptResponse {
                name,
                content: file.content,
                model: file.config.model,
                temperature: file.config.temperature,
                current_version: stats.current_version,
                execution_count: stats.execution_count,
                last_executed: stats.last_executed,
            })
        })
        .await
    }

    pub async fn get_prompt_config(&self, name: &str) -> Result<PromptFileConfig, AppError> {
        Ok(self.read_prompt_file(name).await?.config)
    }

    pub async fn update_prompt(
        &self,
        name: &str,
        request: PromptCreate,
    ) -> Result<PromptResponse, AppError> {
        let path = self.prompt_path(name);
        if !path.exists() {
            return Err(AppError::NotFound(format!("Prompt '{name}' not found")));
        }

        let parsed: PromptFileConfig = serde_yaml::from_str(&request.content)?;
        tokio::fs::write(&path, &request.content).await?;

        let database_path = self.database_path.clone();
        let name = name.to_string();
        let name_for_write = name.clone();
        let content = request.content.clone();
        let description = request.description.clone();
        let model = parsed.model.clone();
        let temperature = parsed.temperature;

        run_blocking_db(move || {
            let conn = crate::db::open_connection(&*database_path)?;
            let next_version: i64 = conn.query_row(
                "SELECT COALESCE(MAX(version), 0) + 1 FROM prompt_versions WHERE prompt_name = ?1",
                [name_for_write.as_str()],
                |row| row.get(0),
            )?;

            insert_prompt_version(
                &conn,
                &name_for_write,
                next_version,
                &content,
                model.as_deref(),
                temperature,
                description.as_deref(),
                Some("system"),
            )?;

            Ok(())
        })
        .await?;

        self.get_prompt(&name).await
    }

    pub async fn list_versions(&self, name: &str) -> Result<Vec<PromptVersionResponse>, AppError> {
        let database_path = self.database_path.clone();
        let name = name.to_string();

        run_blocking_db(move || {
            let conn = crate::db::open_connection(&*database_path)?;
            let mut stmt = conn.prepare(
                "SELECT id, prompt_name, version, content, model, temperature, description,
                        changed_by, created_at
                 FROM prompt_versions
                 WHERE prompt_name = ?1
                 ORDER BY version DESC",
            )?;

            let rows = stmt.query_map([name.as_str()], |row| {
                let created_at_raw: String = row.get(8)?;
                Ok(PromptVersionResponse {
                    id: row.get(0)?,
                    prompt_name: row.get(1)?,
                    version: row.get(2)?,
                    content: row.get(3)?,
                    model: row.get(4)?,
                    temperature: row.get(5)?,
                    description: row.get(6)?,
                    changed_by: row.get(7)?,
                    created_at: parse_sqlite_datetime(&created_at_raw),
                })
            })?;

            rows.collect::<Result<Vec<_>, _>>()
        })
        .await
    }

    pub async fn model_configs(&self) -> Result<Vec<ModelConfigCategory>, AppError> {
        let files = self.read_prompt_files().await?;

        let categories = MODEL_CONFIG_REGISTRY
            .iter()
            .map(|category| {
                let configs = category
                    .configs
                    .iter()
                    .map(|item| {
                        let file = files.iter().find(|file| file.name == item.prompt_name);
                        ModelConfigEntry {
                            prompt_name: item.prompt_name.to_string(),
                            label: item.label.to_string(),
                            model: file
                                .and_then(|file| file.config.model.clone())
                                .unwrap_or_else(|| "qwen3.6-27b-q8".to_string()),
                            temperature: file
                                .and_then(|file| file.config.temperature)
                                .unwrap_or(0.5),
                        }
                    })
                    .collect();

                ModelConfigCategory {
                    category: category.category.to_string(),
                    label: category.label.to_string(),
                    configs,
                }
            })
            .collect();

        Ok(categories)
    }

    pub async fn update_model_configs(
        &self,
        request: ModelConfigsUpdateRequest,
    ) -> Result<(), AppError> {
        for update in request.updates {
            self.update_single_model_config(update).await?;
        }

        Ok(())
    }

    async fn update_single_model_config(&self, update: ModelConfigUpdate) -> Result<(), AppError> {
        let path = self.prompt_path(&update.prompt_name);
        if !path.exists() {
            return Err(AppError::NotFound(format!(
                "Prompt file '{}.yaml' not found",
                update.prompt_name
            )));
        }

        let raw = tokio::fs::read_to_string(&path).await?;
        let mut value: serde_yaml::Value = serde_yaml::from_str(&raw)?;
        let model = update.model.clone();
        let temperature = update.temperature;
        let mapping = value.as_mapping_mut().ok_or_else(|| {
            AppError::BadRequest(format!(
                "Prompt '{}' is not a YAML mapping",
                update.prompt_name
            ))
        })?;

        mapping.insert(
            serde_yaml::Value::String("model".to_string()),
            serde_yaml::Value::String(model.clone()),
        );
        mapping.insert(
            serde_yaml::Value::String("temperature".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(temperature)),
        );

        let rendered =
            serde_yaml::to_string(&value).map_err(|error| AppError::Internal(error.to_string()))?;
        tokio::fs::write(&path, &rendered).await?;

        let database_path = self.database_path.clone();
        let prompt_name = update.prompt_name.clone();

        run_blocking_db(move || {
            let conn = crate::db::open_connection(&*database_path)?;
            let next_version: i64 = conn.query_row(
                "SELECT COALESCE(MAX(version), 0) + 1 FROM prompt_versions WHERE prompt_name = ?1",
                [prompt_name.as_str()],
                |row| row.get(0),
            )?;

            insert_prompt_version(
                &conn,
                &prompt_name,
                next_version,
                &rendered,
                Some(model.as_str()),
                Some(temperature),
                Some("Model config update"),
                Some("system"),
            )?;

            Ok(())
        })
        .await?;

        Ok(())
    }

    pub async fn get_prompt_version(&self, name: &str) -> Result<i64, AppError> {
        let database_path = self.database_path.clone();
        let name = name.to_string();

        run_blocking_db(move || {
            let conn = crate::db::open_connection(&*database_path)?;
            conn.query_row(
                "SELECT COALESCE(MAX(version), 1) FROM prompt_versions WHERE prompt_name = ?1",
                [name.as_str()],
                |row| row.get(0),
            )
        })
        .await
    }

    pub async fn render_prompt(
        &self,
        name: &str,
        variables: &BTreeMap<String, String>,
    ) -> Result<String, AppError> {
        let file = self.read_prompt_file(name).await?;
        let template = file.config.user.ok_or_else(|| {
            AppError::BadRequest(format!("Prompt '{name}' does not define a user template"))
        })?;

        render_template(&template, variables)
    }

    pub fn list_structured_output_models(&self) -> Vec<String> {
        let mut items: Vec<_> = structured_output_schemas()
            .iter()
            .map(|schema| schema.name.to_string())
            .collect();
        items.sort();
        items
    }

    pub fn get_structured_output_schema(&self, model_name: &str) -> Option<SchemaResponse> {
        structured_output_schemas()
            .iter()
            .find(|schema| schema.name == model_name)
            .cloned()
    }

    async fn read_prompt_files(&self) -> Result<Vec<PromptFile>, AppError> {
        let mut entries = tokio::fs::read_dir(&*self.prompts_dir).await?;
        let mut prompts = Vec::new();

        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("yaml") {
                continue;
            }

            let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
                warn!(
                    "skipping prompt file with invalid UTF-8 path: {}",
                    path.display()
                );
                continue;
            };

            let content = tokio::fs::read_to_string(&path).await?;
            let config: PromptFileConfig = serde_yaml::from_str(&content).unwrap_or_else(|error| {
                warn!("failed to parse prompt file {}: {}", path.display(), error);
                PromptFileConfig::default()
            });

            prompts.push(PromptFile {
                name: stem.to_string(),
                content,
                config,
            });
        }

        Ok(prompts)
    }

    async fn read_prompt_file(&self, name: &str) -> Result<PromptFile, AppError> {
        let path = self.prompt_path(name);
        if !path.exists() {
            return Err(AppError::NotFound(format!("Prompt '{name}' not found")));
        }

        let content = tokio::fs::read_to_string(&path).await?;
        let config: PromptFileConfig = serde_yaml::from_str(&content).unwrap_or_default();

        Ok(PromptFile {
            name: name.to_string(),
            content,
            config,
        })
    }

    fn prompt_path(&self, name: &str) -> PathBuf {
        self.prompts_dir.join(format!("{name}.yaml"))
    }
}

#[derive(Clone)]
struct PromptFile {
    name: String,
    content: String,
    config: PromptFileConfig,
}

#[derive(Default)]
struct PromptStats {
    current_version: i64,
    execution_count: i64,
    last_executed: Option<DateTime<Utc>>,
}

fn prompt_stats(conn: &Connection, name: &str) -> Result<PromptStats, rusqlite::Error> {
    let current_version = conn.query_row(
        "SELECT COALESCE(MAX(version), 1) FROM prompt_versions WHERE prompt_name = ?1",
        [name],
        |row| row.get(0),
    )?;

    let execution_count = conn.query_row(
        "SELECT COUNT(*) FROM prompt_traces WHERE prompt_name = ?1",
        [name],
        |row| row.get(0),
    )?;

    let last_executed = conn
        .query_row(
            "SELECT created_at FROM prompt_traces WHERE prompt_name = ?1 ORDER BY created_at DESC LIMIT 1",
            [name],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|value| parse_sqlite_datetime(&value));

    Ok(PromptStats {
        current_version,
        execution_count,
        last_executed,
    })
}

fn parse_sqlite_datetime(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S")
                .map(|dt| DateTime::from_naive_utc_and_offset(dt, Utc))
        })
        .unwrap_or_else(|_| Utc::now())
}

fn render_template(
    template: &str,
    variables: &BTreeMap<String, String>,
) -> Result<String, AppError> {
    let mut rendered = String::with_capacity(template.len());
    let mut chars = template.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    rendered.push('{');
                    continue;
                }

                let mut key = String::new();
                let mut closed = false;
                for next in chars.by_ref() {
                    if next == '}' {
                        closed = true;
                        break;
                    }
                    key.push(next);
                }

                if !closed {
                    return Err(AppError::BadRequest(
                        "Prompt template contains an unclosed variable placeholder".to_string(),
                    ));
                }

                let value = variables.get(&key).ok_or_else(|| {
                    AppError::BadRequest(format!("Missing variable '{key}' for prompt template"))
                })?;
                rendered.push_str(value);
            }
            '}' => {
                if chars.peek() == Some(&'}') {
                    chars.next();
                    rendered.push('}');
                } else {
                    return Err(AppError::BadRequest(
                        "Prompt template contains an unmatched '}'".to_string(),
                    ));
                }
            }
            _ => rendered.push(ch),
        }
    }

    Ok(rendered)
}

#[allow(clippy::too_many_arguments)]
fn insert_prompt_version(
    conn: &Connection,
    prompt_name: &str,
    version: i64,
    content: &str,
    model: Option<&str>,
    temperature: Option<f64>,
    description: Option<&str>,
    changed_by: Option<&str>,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT INTO prompt_versions (
            prompt_name, version, content, model, temperature, description, changed_by
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            prompt_name,
            version,
            content,
            model,
            temperature,
            description,
            changed_by,
        ],
    )?;

    Ok(())
}

struct CategoryRegistry {
    category: &'static str,
    label: &'static str,
    configs: &'static [ConfigRegistry],
}

struct ConfigRegistry {
    prompt_name: &'static str,
    label: &'static str,
}

const MODEL_CONFIG_REGISTRY: &[CategoryRegistry] = &[
    CategoryRegistry {
        category: "article_pipeline",
        label: "Article Pipeline",
        configs: &[
            ConfigRegistry {
                prompt_name: "relevancy_filter",
                label: "Relevancy Filter (Quick Check)",
            },
            ConfigRegistry {
                prompt_name: "full_evaluation",
                label: "Full Evaluation (Detailed)",
            },
        ],
    },
    CategoryRegistry {
        category: "knowledge_graph",
        label: "Knowledge Graph",
        configs: &[
            ConfigRegistry {
                prompt_name: "entity_extraction",
                label: "Entity Extraction",
            },
            ConfigRegistry {
                prompt_name: "entity_verification",
                label: "Entity Verification",
            },
            ConfigRegistry {
                prompt_name: "entity_synthesis",
                label: "Entity Synthesis",
            },
            ConfigRegistry {
                prompt_name: "relationship_evidence",
                label: "Relationship Evidence",
            },
            ConfigRegistry {
                prompt_name: "stance_classification",
                label: "Stance Classification",
            },
            ConfigRegistry {
                prompt_name: "kg_gap_analysis",
                label: "Gap Analysis",
            },
        ],
    },
    CategoryRegistry {
        category: "library_search",
        label: "Library Search",
        configs: &[
            ConfigRegistry {
                prompt_name: "hyde_expansion",
                label: "HyDE Query Expansion",
            },
            ConfigRegistry {
                prompt_name: "multi_query_expansion",
                label: "Multi-Query Expansion",
            },
        ],
    },
];

fn structured_output_schemas() -> Vec<SchemaResponse> {
    vec![
        SchemaResponse {
            name: "ArticleEvaluation".to_string(),
            description: "Structured output schema for full article evaluation.\n\nUsed with LangChain's with_structured_output() for reliable parsing.".to_string(),
            fields: vec![
                schema_string("title", "Article title", false, Some(serde_json::Value::String(String::new()))),
                schema_string("pub_date", "Publication date in yyyy-MM-dd format", false, Some(serde_json::Value::String(String::new()))),
                schema_string("journal", "Journal name", false, Some(serde_json::Value::String(String::new()))),
                schema_literal("ai_tech", "AI technology type", false, Some("Other"), &["ML", "DL", "LLM", "Clinical Decision Support", "Diagnostic AI", "Other"]),
                schema_literal("clinical_domain", "Clinical domain", false, Some("General"), &["Radiology", "Pathology", "Primary Care", "ICU", "Multi-domain", "General"]),
                schema_literal("ethics_framework", "Ethics framework used in the paper", false, Some("명시 없음"), &["원칙주의", "덕윤리", "돌봄윤리", "결과주의", "권리 기반 접근", "다수 이론", "명시 없음"]),
                schema_literal("primary_issue", "Primary ethics issue addressed", false, Some("기타"), &["공정성", "프라이버시", "투명성", "설명책임", "자율성", "선행", "정의", "기타"]),
                schema_literal("key_stakeholders", "Key stakeholders discussed", false, Some("Other"), &["Patients", "Clinicians", "Developers", "Regulators", "Institutions", "Other"]),
                schema_literal("practical_impl", "Practical implementation domain", false, Some("기타"), &["정책", "임상 실무", "AI 개발", "규제", "기타"]),
                schema_string("secondary_issues", "2-3 other relevant ethics issues", false, Some(serde_json::Value::String(String::new()))),
                schema_string("key_argument", "Main thesis in one sentence", false, Some(serde_json::Value::String(String::new()))),
                schema_string("main_findings", "2-3 key findings/claims, line-separated", false, Some(serde_json::Value::String(String::new()))),
                schema_string("normative_claims", "Should/ought statements from the paper", false, Some(serde_json::Value::String(String::new()))),
                schema_string("limitations", "Author-stated limitations", false, Some(serde_json::Value::String(String::new()))),
                schema_string("theoretical_strengths", "Strong theoretical contributions", false, Some(serde_json::Value::String(String::new()))),
                schema_string("theoretical_weaknesses", "Theoretical gaps or problems", false, Some(serde_json::Value::String(String::new()))),
                schema_string("empirical_strengths", "Strong empirical aspects (if applicable)", false, Some(serde_json::Value::String(String::new()))),
                schema_string("empirical_weaknesses", "Empirical limitations (if applicable)", false, Some(serde_json::Value::String(String::new()))),
                schema_string("byline_summary", "3-4 sentence elevator pitch summary", false, Some(serde_json::Value::String(String::new()))),
                schema_string("why_it_matters", "Why researchers in the current collection focus should read this (3-4 sentences)", false, Some(serde_json::Value::String(String::new()))),
            ],
        },
        SchemaResponse {
            name: "ChunkExtraction".to_string(),
            description: "Complete extraction result from a text chunk.".to_string(),
            fields: vec![
                SchemaFieldResponse {
                    name: "entities".to_string(),
                    r#type: "string".to_string(),
                    description: "List of entities extracted from the text (target: 10-30 per chunk)".to_string(),
                    required: false,
                    default: Some(serde_json::json!([])),
                    options: None,
                    min: None,
                    max: None,
                },
                SchemaFieldResponse {
                    name: "relationships".to_string(),
                    r#type: "string".to_string(),
                    description: "List of relationships between extracted entities".to_string(),
                    required: false,
                    default: Some(serde_json::json!([])),
                    options: None,
                    min: None,
                    max: None,
                },
            ],
        },
        SchemaResponse {
            name: "EntityVerification".to_string(),
            description: "Result of LLM verification for entity resolution.".to_string(),
            fields: vec![
                SchemaFieldResponse {
                    name: "same_entity".to_string(),
                    r#type: "string".to_string(),
                    description: "Whether the two entity mentions refer to the same real-world entity".to_string(),
                    required: true,
                    default: None,
                    options: None,
                    min: None,
                    max: None,
                },
                schema_number("confidence", "float", "Confidence score for the decision", true, None, Some(0.0), Some(1.0)),
                schema_string("reasoning", "Brief explanation for the decision", true, None),
            ],
        },
        SchemaResponse {
            name: "StanceClassification".to_string(),
            description: "Stance of a knowledge-graph relationship: the polarity of the source -> target claim.".to_string(),
            fields: vec![
                SchemaFieldResponse {
                    name: "stance".to_string(),
                    r#type: "string".to_string(),
                    description: "supports | contradicts | neutral".to_string(),
                    required: true,
                    default: None,
                    options: Some(vec![
                        "supports".to_string(),
                        "contradicts".to_string(),
                        "neutral".to_string(),
                    ]),
                    min: None,
                    max: None,
                },
                schema_number("confidence", "float", "Confidence score for the decision", true, None, Some(0.0), Some(1.0)),
                schema_string("reasoning", "Brief explanation for the decision", true, None),
            ],
        },
        SchemaResponse {
            name: "RelevancyFilter".to_string(),
            description: "Structured output for relevancy screening.\n\nUsed to quickly filter articles for healthcare AI ethics relevance.".to_string(),
            fields: vec![
                schema_literal("decision", "yes if article is relevant to healthcare AI ethics, no otherwise", true, None, &["yes", "no"]),
                schema_number("confidence", "float", "Confidence score between 0 and 1", false, Some(0.5), Some(0.0), Some(1.0)),
                schema_string("reasoning", "Brief explanation for the decision", false, Some(serde_json::Value::String(String::new()))),
            ],
        },
    ]
}

fn schema_string(
    name: &str,
    description: &str,
    required: bool,
    default: Option<serde_json::Value>,
) -> SchemaFieldResponse {
    SchemaFieldResponse {
        name: name.to_string(),
        r#type: "string".to_string(),
        description: description.to_string(),
        required,
        default,
        options: None,
        min: None,
        max: None,
    }
}

fn schema_literal(
    name: &str,
    description: &str,
    required: bool,
    default: Option<&str>,
    options: &[&str],
) -> SchemaFieldResponse {
    SchemaFieldResponse {
        name: name.to_string(),
        r#type: "literal".to_string(),
        description: description.to_string(),
        required,
        default: default.map(|value| serde_json::Value::String(value.to_string())),
        options: Some(options.iter().map(|value| (*value).to_string()).collect()),
        min: None,
        max: None,
    }
}

fn schema_number(
    name: &str,
    value_type: &str,
    description: &str,
    required: bool,
    default: Option<f64>,
    min: Option<f64>,
    max: Option<f64>,
) -> SchemaFieldResponse {
    SchemaFieldResponse {
        name: name.to_string(),
        r#type: value_type.to_string(),
        description: description.to_string(),
        required,
        default: default.map(serde_json::Value::from),
        options: None,
        min,
        max,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_service(dir: &tempfile::TempDir) -> PromptService {
        let db_path = dir.path().join("test.db");
        let conn = rusqlite::Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            "CREATE TABLE prompt_versions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                prompt_name TEXT NOT NULL,
                version INTEGER NOT NULL,
                content TEXT NOT NULL,
                model TEXT,
                temperature REAL,
                description TEXT,
                changed_by TEXT,
                created_at TEXT DEFAULT (datetime('now')),
                UNIQUE(prompt_name, version)
            );",
        )
        .expect("schema");
        PromptService::new(dir.path().join("prompts"), db_path)
    }

    fn read(dir: &tempfile::TempDir, name: &str) -> String {
        std::fs::read_to_string(dir.path().join("prompts").join(name)).expect("read prompt")
    }

    fn versions(dir: &tempfile::TempDir, name: &str) -> Vec<(i64, Option<String>)> {
        let conn = rusqlite::Connection::open(dir.path().join("test.db")).expect("open db");
        let mut stmt = conn
            .prepare(
                "SELECT version, description FROM prompt_versions
                 WHERE prompt_name = ?1 ORDER BY version ASC",
            )
            .expect("prepare");
        stmt.query_map([name], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("rows")
    }

    #[tokio::test]
    async fn sync_creates_missing_bundled_prompts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = test_service(&dir);

        let written = service
            .sync_bundled_prompts(vec![("alpha.yaml".into(), "model: m1\n".into())])
            .await
            .expect("sync");
        assert_eq!(written, vec!["alpha.yaml"]);
        assert_eq!(read(&dir, "alpha.yaml"), "model: m1\n");
        // Version 1 is recorded by seed_prompt_versions, not by sync.
        assert!(versions(&dir, "alpha").is_empty());
    }

    #[tokio::test]
    async fn sync_overwrites_app_owned_prompts_and_records_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = test_service(&dir);

        service
            .sync_bundled_prompts(vec![("alpha.yaml".into(), "model: v1\n".into())])
            .await
            .expect("first sync");
        let written = service
            .sync_bundled_prompts(vec![("alpha.yaml".into(), "model: v2\n".into())])
            .await
            .expect("second sync");
        assert_eq!(written, vec!["alpha.yaml"]);
        assert_eq!(read(&dir, "alpha.yaml"), "model: v2\n");
        let versions = versions(&dir, "alpha");
        assert_eq!(versions.len(), 1);
        assert_eq!(
            versions[0].1.as_deref(),
            Some("Bundled prompt update (app upgrade)")
        );
    }

    #[tokio::test]
    async fn sync_skips_user_modified_prompts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = test_service(&dir);

        service
            .sync_bundled_prompts(vec![("alpha.yaml".into(), "model: v1\n".into())])
            .await
            .expect("first sync");
        std::fs::write(
            dir.path().join("prompts").join("alpha.yaml"),
            "model: my-edit\n",
        )
        .expect("user edit");

        let written = service
            .sync_bundled_prompts(vec![("alpha.yaml".into(), "model: v2\n".into())])
            .await
            .expect("second sync");
        assert!(written.is_empty());
        assert_eq!(read(&dir, "alpha.yaml"), "model: my-edit\n");
        assert!(versions(&dir, "alpha").is_empty());
    }

    #[tokio::test]
    async fn sync_bootstraps_from_unedited_seed_row() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = test_service(&dir);

        // Simulate a pre-manifest install: file on disk + auto-seeded v1 row,
        // no manifest.
        std::fs::create_dir_all(dir.path().join("prompts")).expect("mkdir");
        std::fs::write(dir.path().join("prompts").join("alpha.yaml"), "model: v1\n")
            .expect("seed file");
        {
            let conn = rusqlite::Connection::open(dir.path().join("test.db")).expect("open db");
            insert_prompt_version(
                &conn,
                "alpha",
                1,
                "model: v1\n",
                None,
                None,
                Some("Initial Rust backend import"),
                Some("system"),
            )
            .expect("seed row");
        }

        let written = service
            .sync_bundled_prompts(vec![("alpha.yaml".into(), "model: v2\n".into())])
            .await
            .expect("sync");
        assert_eq!(written, vec!["alpha.yaml"]);
        assert_eq!(read(&dir, "alpha.yaml"), "model: v2\n");
        let versions = versions(&dir, "alpha");
        assert_eq!(versions.len(), 2);
    }

    #[tokio::test]
    async fn sync_bootstrap_archives_unversioned_prompts_then_updates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = test_service(&dir);

        // Install where neither the manifest nor version seeding ever ran:
        // file on disk, zero prompt_versions rows.
        std::fs::create_dir_all(dir.path().join("prompts")).expect("mkdir");
        std::fs::write(dir.path().join("prompts").join("alpha.yaml"), "model: stale\n")
            .expect("seed file");

        let written = service
            .sync_bundled_prompts(vec![("alpha.yaml".into(), "model: v2\n".into())])
            .await
            .expect("sync");
        assert_eq!(written, vec!["alpha.yaml"]);
        assert_eq!(read(&dir, "alpha.yaml"), "model: v2\n");
        // The pre-update content is archived as v1; the update is v2.
        let versions = versions(&dir, "alpha");
        assert_eq!(versions.len(), 2);
        assert_eq!(
            versions[0].1.as_deref(),
            Some("Initial Rust backend import")
        );
        assert_eq!(
            versions[1].1.as_deref(),
            Some("Bundled prompt update (app upgrade)")
        );
    }

    #[tokio::test]
    async fn sync_bootstrap_refuses_ui_edited_prompts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = test_service(&dir);

        std::fs::create_dir_all(dir.path().join("prompts")).expect("mkdir");
        std::fs::write(dir.path().join("prompts").join("alpha.yaml"), "model: edited\n")
            .expect("seed file");
        {
            let conn = rusqlite::Connection::open(dir.path().join("test.db")).expect("open db");
            insert_prompt_version(
                &conn,
                "alpha",
                1,
                "model: v1\n",
                None,
                None,
                Some("Initial Rust backend import"),
                Some("system"),
            )
            .expect("seed row");
            insert_prompt_version(
                &conn,
                "alpha",
                2,
                "model: edited\n",
                None,
                None,
                Some("tweaked temperature"),
                Some("system"),
            )
            .expect("edit row");
        }

        let written = service
            .sync_bundled_prompts(vec![("alpha.yaml".into(), "model: v2\n".into())])
            .await
            .expect("sync");
        assert!(written.is_empty());
        assert_eq!(read(&dir, "alpha.yaml"), "model: edited\n");
    }
}
