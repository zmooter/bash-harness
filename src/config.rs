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

    pub fn supports(&self, kind: &str) -> bool {
        self.modalities.iter().any(|m| m == kind)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    pub model: String,
    pub effort: String,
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
}

fn default_efforts() -> Vec<String> {
    vec!["low".into(), "medium".into(), "high".into()]
}

fn size(name: &str, default: usize) -> Result<usize> {
    let n = env::var(name)
        .map_or(Ok(default), |v| v.parse())
        .with_context(|| name.to_owned())?;
    ensure!(n > 0, "{name} must be positive");
    Ok(n)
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
        let models: Vec<Model> = serde_json::from_str(
            &env::var("AGENT_MODELS").context("set AGENT_MODELS to a JSON list of models")?,
        )
        .context("invalid AGENT_MODELS")?;
        let mut ids = HashSet::new();
        for m in &models {
            ensure!(
                !m.id.is_empty() && ids.insert(&m.id) && m.context_window > 0,
                "invalid or duplicate model"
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
        let first = models.first().context("AGENT_MODELS cannot be empty")?;
        let model = first.id.clone();
        let effort = first.default_effort().to_owned();
        let base =
            env::var("OPENAI_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".into());
        let base = base.trim_end_matches('/');
        let path = if reqwest::Url::parse(base)?.path() == "/" {
            "/v1/responses"
        } else {
            "/responses"
        };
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
            default: Config { model, effort },
            media_bytes: size("AGENT_MEDIA_BYTES", 20 * 1024 * 1024)?,
            endpoint: format!("{base}{path}"),
            api_key: env::var("OPENAI_API_KEY").ok().filter(|s| !s.is_empty()),
            http: reqwest::Client::builder().build()?,
        })
    }

    pub fn model(&self, config: &Config) -> Result<&Model> {
        self.models
            .iter()
            .find(|m| m.id == config.model)
            .context("session model not in AGENT_MODELS")
    }

    pub fn set(&self, config: &mut Config, id: &str, value: &str) -> Result<()> {
        match id {
            "model" => {
                let model = self
                    .models
                    .iter()
                    .find(|m| m.id == value)
                    .context("unknown model")?;
                config.model = value.into();
                if !model.efforts.contains(&config.effort) {
                    config.effort = model.default_effort().to_owned();
                }
            }
            "effort" if self.model(config)?.efforts.iter().any(|e| e == value) => {
                config.effort = value.into();
            }
            _ => anyhow::bail!("unknown option or unsupported value: {id}={value}"),
        }
        Ok(())
    }

    pub fn options(&self, config: &Config) -> Value {
        let option = |v: &str| json!({"value":v,"name":v});
        let efforts = self.model(config).map_or(&[][..], |m| m.efforts.as_slice());
        json!([
            {"configId":"model","name":"Model","category":"model","type":"select","currentValue":config.model,
             "options":self.models.iter().map(|m| option(&m.id)).collect::<Vec<_>>()},
            {"configId":"effort","name":"Reasoning effort","category":"thought_level","type":"select","currentValue":config.effort,
             "options":efforts.iter().map(|e| option(e)).collect::<Vec<_>>()}
        ])
    }
}
