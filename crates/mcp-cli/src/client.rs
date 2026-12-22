use crate::Request;
use anyhow::{Context, Result, ensure};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::{
    RoleClient, ServiceExt,
    model::CallToolRequestParams,
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    sync::Mutex,
    time::timeout,
};

pub enum Transport {
    Stdio {
        command: PathBuf,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Http {
        url: reqwest::Url,
        headers: HashMap<HeaderName, HeaderValue>,
    },
}

impl Transport {
    pub fn http(url: &str, headers: impl Iterator<Item = (String, String)>) -> Result<Self> {
        let url = reqwest::Url::parse(url)?;
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "expected an HTTP(S) MCP URL"
        );
        let mut custom = HashMap::new();
        for (name, value) in headers {
            let name: HeaderName = name.parse()?;
            if matches!(
                name.as_str(),
                "accept"
                    | "content-type"
                    | "host"
                    | "content-length"
                    | "last-event-id"
                    | "mcp-session-id"
                    | "mcp-protocol-version"
            ) {
                continue;
            }
            let mut value: HeaderValue = value.parse()?;
            value.set_sensitive(true);
            custom.insert(name, value);
        }
        Ok(Self::Http {
            url,
            headers: custom,
        })
    }

    async fn connect(&self, cwd: &Path) -> Result<Connection> {
        match self {
            Self::Stdio { command, args, env } => {
                let mut child = Command::new(command)
                    .args(args)
                    .current_dir(cwd)
                    .env_remove("OPENAI_API_KEY")
                    .env_remove(crate::SOCKET)
                    .envs(env.iter().map(|(k, v)| (k, v)))
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()?;
                let pipes = (child.stdout.take().unwrap(), child.stdin.take().unwrap());
                let service = ().serve(pipes).await?;
                Ok(Connection {
                    service,
                    child: Some(child),
                })
            }
            Self::Http { url, headers } => {
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()?;
                let config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
                    .custom_headers(headers.clone());
                let service =
                    ().serve(StreamableHttpClientTransport::with_client(client, config))
                        .await?;
                Ok(Connection {
                    service,
                    child: None,
                })
            }
        }
    }
}

struct Connection {
    service: RunningService<RoleClient, ()>,
    child: Option<Child>,
}

pub(crate) struct Server {
    transport: Transport,
    connection: Mutex<Option<Connection>>,
}

impl Server {
    pub fn new(transport: Transport) -> Self {
        Self {
            transport,
            connection: Mutex::new(None),
        }
    }

    pub async fn request(&self, cwd: &Path, request: Request) -> Result<Value> {
        let mut slot = self.connection.lock().await;
        if slot.as_ref().is_none_or(|c| c.service.is_closed()) {
            *slot = None;
            *slot = Some(
                timeout(Duration::from_secs(30), self.transport.connect(cwd))
                    .await
                    .context("MCP initialization timed out")??,
            );
        }
        let service = &slot.as_ref().unwrap().service;
        match request {
            Request::Tools(_) => Ok(Value::Array(
                service
                    .list_all_tools()
                    .await?
                    .into_iter()
                    .map(|t| json!({"name":t.name,"description":t.description}))
                    .collect(),
            )),
            Request::Describe(_, tool) => {
                let found = service
                    .list_all_tools()
                    .await?
                    .into_iter()
                    .find(|t| t.name == tool)
                    .context("unknown MCP tool")?;
                Ok(serde_json::to_value(found)?)
            }
            Request::Call(_, tool, arguments) => {
                let params = CallToolRequestParams::new(tool).with_arguments(arguments);
                Ok(serde_json::to_value(service.call_tool(params).await?)?)
            }
            Request::List => unreachable!(),
        }
    }

    pub async fn shutdown(&self) {
        if let Some(mut conn) = self.connection.lock().await.take() {
            let _ = conn.service.close().await;
            if let Some(mut child) = conn.child {
                let _ = child.kill().await;
            }
        }
    }
}
