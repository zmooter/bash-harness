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
    time::Duration,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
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

pub struct Settings {
    pub root: PathBuf,
    pub global_instructions: Option<PathBuf>,
    pub project_instructions: bool,
    pub models: Vec<Model>,
    pub default: Config,
    pub endpoint: String,
    pub api_key: Option<String>,
    pub http: reqwest::Client,
    pub max_retries: usize,
}

fn default_efforts() -> Vec<String> {
    vec!["low".into(), "medium".into(), "high".into()]
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SettingsFile {
    models: Vec<Model>,
    base_url: String,
    state_dir: Option<PathBuf>,
    project_instructions: bool,
    request_timeout_sec: u32,
    read_timeout_sec: u32,
    max_retries: usize,
}

impl Default for SettingsFile {
    fn default() -> Self {
        Self {
            models: vec![],
            base_url: "https://api.openai.com/v1".into(),
            state_dir: None,
            project_instructions: true,
            request_timeout_sec: 600,
            read_timeout_sec: 90,
            max_retries: 10,
        }
    }
}

fn validate_models(models: &[Model]) -> Result<Config> {
    let first = models.first().context("models must be a nonempty array")?;
    let mut ids = HashSet::new();
    for (i, m) in models.iter().enumerate() {
        ensure!(
            !m.id.trim().is_empty() && ids.insert(&m.id),
            "models[{i}].id is empty or duplicated: {:?}",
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
            "invalid or duplicate entries in efforts for {}",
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
            "invalid modalities for {}",
            m.id
        );
    }
    Ok(first.selection(first.default_effort()))
}

fn endpoint(base: &str) -> Result<String> {
    let mut url = reqwest::Url::parse(base).context("invalid base_url")?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "base_url must be HTTP(S)"
    );
    let path = url.path().trim_end_matches('/');
    let root = if path.is_empty() { "/v1" } else { path };
    url.set_path(&format!("{root}/responses"));
    Ok(url.into())
}

impl SettingsFile {
    fn build(self, global_instructions: Option<PathBuf>) -> Result<Settings> {
        let default = validate_models(&self.models)?;
        let endpoint = endpoint(&self.base_url)?;
        ensure!(
            self.request_timeout_sec > 0,
            "request_timeout_sec must be positive"
        );
        let mut http = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.request_timeout_sec.into()));
        if self.read_timeout_sec != 0 {
            http = http.read_timeout(Duration::from_secs(self.read_timeout_sec.into()));
        }
        let root = match self.state_dir {
            Some(path) => path,
            None => PathBuf::from(env::var_os("HOME").context("set state_dir or HOME")?)
                .join(".local/state/bash-harness"),
        };
        ensure!(root.is_absolute(), "state_dir must be an absolute path");
        for dir in ["sessions", "media", "spills", "scratch"] {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root.join(dir))
                .with_context(|| format!("creating {dir} in state_dir {}", root.display()))?;
        }
        Ok(Settings {
            global_instructions,
            project_instructions: self.project_instructions,
            root: fs::canonicalize(root)?,
            models: self.models,
            default,
            endpoint,
            api_key: env::var("OPENAI_API_KEY").ok().filter(|s| !s.is_empty()),
            http: http.build()?,
            max_retries: self.max_retries,
        })
    }
}

impl Settings {
    pub fn load() -> Result<Self> {
        let config_dir = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .map(|home| home.join(".config"))
            })
            .map(|dir| dir.join("bash-harness"));
        let path = match env::var_os("AGENT_CONFIG") {
            Some(path) => PathBuf::from(path),
            None => config_dir
                .as_ref()
                .context("set AGENT_CONFIG, XDG_CONFIG_HOME or HOME")?
                .join("config.json"),
        };
        ensure!(path.is_absolute(), "AGENT_CONFIG must be an absolute path");
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut de = serde_json::Deserializer::from_slice(&bytes);
        let context = || format!("loading {}", path.display());
        let file: SettingsFile = serde_path_to_error::deserialize(&mut de).with_context(context)?;
        de.end().with_context(context)?;
        file.build(config_dir.map(|dir| dir.join("AGENTS.md")))
            .with_context(context)
    }

    fn lookup(&self, id: &str) -> Result<&Model> {
        self.models
            .iter()
            .find(|m| m.id == id)
            .with_context(|| format!("model {id:?} not in the configured model catalog"))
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
