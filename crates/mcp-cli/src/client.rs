use anyhow::{Context, Result, ensure};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::{
    RoleClient, ServiceExt,
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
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

pub(crate) struct Connection {
    pub service: RunningService<RoleClient, ()>,
    child: Option<Child>,
}

impl Connection {
    async fn close(self: Arc<Self>) {
        let Some(mut conn) = Arc::into_inner(self) else {
            return;
        };
        let _ = timeout(Duration::from_secs(2), async {
            let _ = conn.service.close().await;
            // Closing stdin signals EOF. Allow a short graceful exit before forcing one.
            if let Some(mut child) = conn.child
                && timeout(Duration::from_millis(500), child.wait())
                    .await
                    .is_err()
            {
                let _ = child.kill().await;
            }
        })
        .await;
    }
}

pub(crate) struct Server {
    transport: Transport,
    connection: Mutex<Option<Arc<Connection>>>,
}

impl Server {
    pub fn new(transport: Transport) -> Self {
        Self {
            transport,
            connection: Mutex::new(None),
        }
    }

    // Serialize initialization, not requests. rmcp multiplexes calls on the same peer.
    pub async fn connection(&self, cwd: &Path) -> Result<Arc<Connection>> {
        let mut slot = self.connection.lock().await;
        if let Some(conn) = &*slot
            && !conn.service.is_transport_closed()
        {
            return Ok(conn.clone());
        }
        if let Some(stale) = slot.take() {
            stale.close().await;
        }
        let conn = timeout(Duration::from_secs(30), self.transport.connect(cwd))
            .await
            .context("MCP initialization timed out")??;
        Ok(slot.insert(Arc::new(conn)).clone())
    }

    pub async fn shutdown(self) {
        if let Some(conn) = self.connection.into_inner() {
            conn.close().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reconnects_after_eof_without_replaying_the_failed_request() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let script = r#"
            while IFS= read -r line; do
                [[ $line =~ \"id\":([0-9]+) ]] || continue
                id=${BASH_REMATCH[1]}
                case $line in
                    *'"initialize"'*) result='{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"demo","version":"1"}}' ;;
                    *'"tools/list"'*)
                        if [[ ! -f failed ]]; then : > failed; exit 1; fi
                        result='{"tools":[]}' ;;
                    *) exit 2 ;;
                esac
                printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
            done
            : > closed
        "#;
        let server = Server::new(Transport::Stdio {
            command: "/bin/bash".into(),
            args: vec!["-c".into(), script.into()],
            env: vec![],
        });
        assert!(
            server
                .connection(dir.path())
                .await?
                .service
                .list_all_tools()
                .await
                .is_err()
        );
        assert!(
            server
                .connection(dir.path())
                .await?
                .service
                .list_all_tools()
                .await?
                .is_empty()
        );
        server.shutdown().await;
        assert!(dir.path().join("closed").exists());
        Ok(())
    }
}
