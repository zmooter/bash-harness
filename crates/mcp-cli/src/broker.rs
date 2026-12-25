use crate::{
    Request, SOCKET, Transport,
    client::{Connection, Server},
};
use anyhow::{Context, Result};
use rmcp::model::CallToolRequestParams;
use serde_json::{json, to_vec};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs::Permissions,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::oneshot,
    task::{JoinHandle, JoinSet},
};

#[derive(Clone)]
pub struct Environment {
    path: OsString,
    socket: PathBuf,
}

impl Environment {
    pub fn apply(&self, command: &mut tokio::process::Command) {
        command.env("PATH", &self.path).env(SOCKET, &self.socket);
    }
}

pub struct Broker {
    _dir: TempDir,
    environment: Environment,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Broker {
    pub fn start(
        servers: BTreeMap<String, Transport>,
        cwd: &Path,
        executable: &Path,
    ) -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("mcp-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let socket = dir.path().join("broker.sock");
        let listener = UnixListener::bind(&socket)?;
        symlink(executable, dir.path().join("mcp"))?;
        let inherited = env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        let path = env::join_paths(
            std::iter::once(dir.path().to_path_buf()).chain(env::split_paths(&inherited)),
        )?;
        let router = Arc::new(Router {
            cwd: cwd.to_owned(),
            servers: servers
                .into_iter()
                .map(|(k, v)| (k, Server::new(v)))
                .collect(),
        });
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(router.run(listener, stopped));
        Ok(Self {
            _dir: dir,
            environment: Environment { path, socket },
            stop,
            task,
        })
    }

    pub fn environment(&self) -> Environment {
        self.environment.clone()
    }

    pub async fn shutdown(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

struct Router {
    cwd: PathBuf,
    servers: BTreeMap<String, Server>,
}

impl Router {
    async fn run(self: Arc<Self>, listener: UnixListener, mut stopped: oneshot::Receiver<()>) {
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut stopped => break,
                Some(_) = tasks.join_next() => (),
                result = listener.accept() => {
                    let Ok((socket, _)) = result else { break };
                    let router = self.clone();
                    tasks.spawn(async move { let _ = router.handle(socket).await; });
                }
            }
        }
        drop(listener);
        tasks.shutdown().await;
        // Only request tasks share the router, and they have all finished.
        for server in Arc::into_inner(self).unwrap().servers.into_values() {
            tasks.spawn(server.shutdown());
        }
        tasks.join_all().await;
    }

    async fn connection(&self, name: &str) -> Result<Arc<Connection>> {
        self.servers
            .get(name)
            .context("unknown MCP server; run mcp list")?
            .connection(&self.cwd)
            .await
    }

    async fn route(&self, request: Request) -> Result<(u8, Vec<u8>)> {
        let body = match request {
            Request::List => to_vec(&self.servers.keys().collect::<Vec<_>>())?,
            Request::Tools { server, describe } => {
                let tools = self
                    .connection(&server)
                    .await?
                    .service
                    .list_all_tools()
                    .await?;
                if let Some(name) = describe {
                    let tool = tools
                        .iter()
                        .find(|t| t.name == name)
                        .context("unknown MCP tool")?;
                    to_vec(tool)?
                } else {
                    let summaries = tools
                        .into_iter()
                        .map(|t| json!({"name":t.name,"description":t.description}))
                        .collect::<Vec<_>>();
                    to_vec(&summaries)?
                }
            }
            Request::Call {
                server,
                tool,
                arguments,
                full,
            } => {
                let params = CallToolRequestParams::new(tool).with_arguments(arguments);
                let result = self
                    .connection(&server)
                    .await?
                    .service
                    .call_tool(params)
                    .await?;
                let body = if full {
                    to_vec(&result)?
                } else if let Some(data) = result.structured_content.filter(|v| !v.is_null()) {
                    to_vec(&data)?
                } else {
                    to_vec(&result.content)?
                };
                return Ok((u8::from(result.is_error == Some(true)), body));
            }
        };
        Ok((0, body))
    }

    async fn handle(&self, socket: UnixStream) -> Result<()> {
        let mut stream = BufReader::new(socket);
        let mut request = String::new();
        stream.read_line(&mut request).await?;
        // A killed or timed-out shell closes the CLI socket. Drop its outstanding SDK request.
        let result = tokio::select! {
            biased;
            _ = stream.read_u8() => return Ok(()),
            result = self.route(serde_json::from_str(&request)?) => result,
        };
        let (status, body) = match result {
            Ok(response) => response,
            Err(e) => (2, format!("mcp: {e:#}").into_bytes()),
        };
        let socket = stream.get_mut();
        socket.write_u8(status).await?;
        socket.write_all(&body).await?;
        socket.write_all(b"\n").await?;
        Ok(())
    }
}
