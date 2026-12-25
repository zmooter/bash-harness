use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    env,
    fs::{self, DirBuilder},
    num::NonZeroUsize,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
};

#[derive(Deserialize)]
pub struct Model {
    pub id: String,
    pub context_window: usize,
    pub max_output_tokens: Option<NonZeroUsize>,
    #[serde(default)]
    pub modalities: Vec<String>,
    #[serde(default = "default_efforts")]
    pub efforts: Vec<String>,
    default_effort: Option<String>,
}

impl Model {
    fn default_effort(&self) -> &str {
        self.default_effort.as_deref().unwrap_or(&self.efforts[0])
    }

    pub fn selection(&self, effort: &str) -> Config {
        Config {
            model: self.id.clone(),
            effort: effort.to_owned(),
            context_window: self.context_window,
            modalities: self.modalities.clone(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Config {
    pub model: String,
    pub effort: String,
    pub context_window: usize,
    pub modalities: Vec<String>,
}

pub struct RetryPolicy {
    pub max_retries: usize,
    pub initial_delay_ms: usize,
    pub max_delay_ms: usize,
}

impl RetryPolicy {
    fn load() -> Result<Self> {
        let max_retries = number("AGENT_MAX_RETRIES", 2)?;
        let initial_delay_ms = size("AGENT_RETRY_INITIAL_DELAY_MS", 500)?;
        let max_delay_ms = size("AGENT_RETRY_MAX_DELAY_MS", 60_000)?;
        ensure!(
            initial_delay_ms <= max_delay_ms,
            "AGENT_RETRY_INITIAL_DELAY_MS must not exceed AGENT_RETRY_MAX_DELAY_MS"
        );
        Ok(Self {
            max_retries,
            initial_delay_ms,
            max_delay_ms,
        })
    }
}

pub struct Settings {
    pub root: PathBuf,
    pub global_instructions: Option<PathBuf>,
    pub project_instructions: bool,
    pub models: Vec<Model>,
    pub default: Config,
    pub media_bytes: usize,
    pub endpoint: String,
    pub api_key: Option<String>,
    pub http: reqwest::Client,
    pub retry: RetryPolicy,
}

fn default_efforts() -> Vec<String> {
    vec!["low".into(), "medium".into(), "high".into()]
}

fn number(name: &str, default: usize) -> Result<usize> {
    match env::var(name) {
        Err(env::VarError::NotPresent) => Ok(default),
        value => value
            .with_context(|| name.to_owned())?
            .parse()
            .with_context(|| format!("{name} must be a nonnegative integer")),
    }
}

fn size(name: &str, default: usize) -> Result<usize> {
    let n = number(name, default)?;
    ensure!(n > 0, "{name} must be positive");
    Ok(n)
}

fn load_models() -> Result<Vec<Model>> {
    let models: Vec<Model> = serde_json::from_str(
        &env::var("AGENT_MODELS").context("set AGENT_MODELS to a JSON list of models")?,
    )
    .context("invalid AGENT_MODELS")?;
    let mut ids = HashSet::new();
    for m in &models {
        ensure!(
            !m.id.trim().is_empty() && ids.insert(&m.id),
            "empty or duplicate model ID: {:?}",
            m.id
        );
        ensure!(
            m.context_window > 0,
            "context_window must be positive for {}",
            m.id
        );
        let mut efforts = HashSet::new();
        ensure!(
            !m.efforts.is_empty()
                && m.efforts
                    .iter()
                    .all(|e| !e.trim().is_empty() && efforts.insert(e)),
            "invalid or duplicate reasoning effort for {}",
            m.id
        );
        if let Some(default) = &m.default_effort {
            ensure!(
                m.efforts.contains(default),
                "default_effort {default:?} must be in efforts for {}",
                m.id
            );
        }
        ensure!(
            m.modalities
                .iter()
                .all(|s| matches!(s.as_str(), "image" | "audio" | "video")),
            "unknown media modality"
        );
    }
    Ok(models)
}

fn endpoint() -> Result<String> {
    let base = env::var("OPENAI_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".into());
    let mut url = reqwest::Url::parse(&base).context("invalid OPENAI_BASE_URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "OPENAI_BASE_URL must be HTTP(S)"
    );
    let path = url.path().trim_end_matches('/');
    let root = if path.is_empty() { "/v1" } else { path };
    url.set_path(&format!("{root}/responses"));
    Ok(url.into())
}

impl Settings {
    pub fn load() -> Result<Self> {
        let root = match env::var_os("AGENT_STATE_DIR") {
            Some(path) => PathBuf::from(path),
            None => PathBuf::from(env::var_os("HOME").context("set AGENT_STATE_DIR or HOME")?)
                .join(".local/state/bash-harness"),
        };
        for dir in ["sessions", "media", "spills", "scratch"] {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root.join(dir))?;
        }
        let models = load_models()?;
        let first = models.first().context("AGENT_MODELS cannot be empty")?;
        let default = first.selection(first.default_effort());
        let global_instructions = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .map(|home| home.join(".config"))
            })
            .map(|dir| dir.join("bash-harness/AGENTS.md"));
        let project_instructions = match env::var_os("AGENT_PROJECT_INSTRUCTIONS") {
            None => true,
            Some(v) if v == "1" => true,
            Some(v) if v == "0" => false,
            _ => anyhow::bail!("AGENT_PROJECT_INSTRUCTIONS must be 0 or 1"),
        };
        Ok(Self {
            global_instructions,
            project_instructions,
            root: fs::canonicalize(root)?,
            models,
            default,
            media_bytes: size("AGENT_MEDIA_BYTES", 20 * 1024 * 1024)?,
            endpoint: endpoint()?,
            api_key: env::var("OPENAI_API_KEY").ok().filter(|s| !s.is_empty()),
            http: reqwest::Client::builder().build()?,
            retry: RetryPolicy::load()?,
        })
    }

    fn lookup(&self, id: &str) -> Result<&Model> {
        self.models
            .iter()
            .find(|m| m.id == id)
            .with_context(|| format!("model {id:?} not in AGENT_MODELS"))
    }

    // A saved selection can outlive its model or effort. Don't start a
    // queued turn until both are usable again.
    pub fn model(&self, config: &Config) -> Result<&Model> {
        let model = self.lookup(&config.model)?;
        ensure!(
            model.efforts.contains(&config.effort),
            "effort {:?} not supported by {}",
            config.effort,
            model.id
        );
        Ok(model)
    }

    // A client may reassert a saved choice, even if it's locked or unavailable.
    pub fn select(&self, current: &Config, id: &str, value: &str) -> Result<Option<Config>> {
        match id {
            "model" if current.model == value => Ok(None),
            "effort" if current.effort == value => Ok(None),
            "model" => {
                let model = self.lookup(value)?;
                let effort = if model.efforts.contains(&current.effort) {
                    &current.effort
                } else {
                    model.default_effort()
                };
                Ok(Some(model.selection(effort)))
            }
            "effort" => {
                let config = self.lookup(&current.model)?.selection(value);
                self.model(&config)?;
                Ok(Some(config))
            }
            _ => anyhow::bail!("unknown option: {id}"),
        }
    }

    // Clients also use these choices to discover models for *other* sessions.
    // Enforce the lock on writes, never by shrinking the catalog on reads.
    pub fn options(&self, config: &Config) -> Value {
        fn choices<'a>(ids: impl Iterator<Item = &'a str>, current: &str) -> Vec<Value> {
            let mut options: Vec<_> = ids.map(|id| json!({"value":id,"name":id})).collect();
            // ACP requires currentValue to appear even if the catalog changed.
            if !options.iter().any(|o| o["value"] == current) {
                options.push(
                    json!({"value":current,"name":current,"description":"Saved session value"}),
                );
            }
            options
        }
        let models = self.models.iter().map(|m| m.id.as_str());
        let efforts = self
            .lookup(&config.model)
            .into_iter()
            .flat_map(|m| &m.efforts)
            .map(String::as_str);
        let description = "Choose before the first prompt. To change it later, start a new session or fork/rewind before that prompt.";
        json!([
            {"configId":"model", "name":"Model", "category":"model", "description":description,
             "type":"select", "currentValue":config.model, "options":choices(models, &config.model)},
            {"configId":"effort", "name":"Reasoning effort", "category":"thought_level", "description":description,
             "type":"select", "currentValue":config.effort, "options":choices(efforts, &config.effort)}
        ])
    }
}
