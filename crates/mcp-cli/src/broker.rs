use crate::{Request, SOCKET, Transport, client::Server};
use anyhow::{Context, Result};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs::Permissions,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::oneshot,
    task::{JoinHandle, JoinSet},
    time::timeout,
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
        let (stop, mut stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut requests = JoinSet::new();
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    Some(_) = requests.join_next() => (),
                    result = listener.accept() => {
                        let Ok((socket, _)) = result else { break };
                        let router = router.clone();
                        requests.spawn(async move { let _ = router.handle(socket).await; });
                    }
                }
            }
            requests.shutdown().await;
            let mut closing = JoinSet::new();
            for server in Arc::into_inner(router).unwrap().servers.into_values() {
                closing.spawn(async move { server.shutdown().await });
            }
            let _ = timeout(Duration::from_secs(2), closing.join_all()).await;
        });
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
    async fn route(&self, request: Request) -> Result<Value> {
        let name = match &request {
            Request::List => {
                return Ok(serde_json::to_value(
                    self.servers.keys().collect::<Vec<_>>(),
                )?);
            }
            Request::Tools(name) | Request::Describe(name, _) | Request::Call(name, ..) => name,
        };
        let server = self
            .servers
            .get(name)
            .context("unknown or disabled MCP server; run mcp list")?;
        server.request(&self.cwd, request).await
    }

    async fn handle(&self, socket: UnixStream) -> Result<()> {
        let mut stream = BufReader::new(socket);
        let mut request = String::new();
        stream.read_line(&mut request).await?;
        // A killed or timed-out shell closes the CLI socket. Drop its outstanding SDK request.
        let result = tokio::select! {
            _ = stream.read_u8() => return Ok(()),
            result = self.route(serde_json::from_str(&request)?) => result,
        };
        let (status, body) = match result {
            Ok(value) => (
                u8::from(value["isError"] == true),
                serde_json::to_vec(&value)?,
            ),
            Err(e) => (2, format!("mcp: {e:#}").into_bytes()),
        };
        let socket = stream.get_mut();
        socket.write_u8(status).await?;
        socket.write_all(&body).await?;
        socket.write_all(b"\n").await?;
        Ok(())
    }
}
