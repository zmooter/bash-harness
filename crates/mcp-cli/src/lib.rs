mod broker;
mod client;

pub use broker::{Broker, Environment};
pub use client::Transport;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    env,
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    process::ExitCode,
};

const SOCKET: &str = "AGENT_MCP_SOCKET";
const HELP: &str = "Usage:
  mcp list                              List available servers (no connection)
  mcp tools SERVER                      List tool names and descriptions
  mcp describe SERVER TOOL              Show the tool and its input schema
  mcp call SERVER TOOL [JSON|-]         Call with an object (default {}, - reads stdin)

Output is JSON. Tool errors return a nonzero exit status. Requires a session broker.";

#[derive(Deserialize, Serialize)]
enum Request {
    List,
    Tools(String),
    Describe(String, String),
    Call(String, String, Map<String, Value>),
}

/// Run the short-lived command, without starting an agent or an MCP server.
pub fn cli(args: &[String]) -> Result<ExitCode> {
    let request = match args {
        [] => {
            println!("{HELP}");
            return Ok(ExitCode::SUCCESS);
        }
        [cmd] if cmd == "--help" || cmd == "-h" => {
            println!("{HELP}");
            return Ok(ExitCode::SUCCESS);
        }
        [cmd] if cmd == "list" => Request::List,
        [cmd, server] if cmd == "tools" => Request::Tools(server.clone()),
        [cmd, server, tool] if cmd == "describe" => Request::Describe(server.clone(), tool.clone()),
        [cmd, server, tool, rest @ ..] if cmd == "call" && rest.len() <= 1 => {
            let params = match rest.first().map(String::as_str) {
                None => Map::new(),
                Some("-") => serde_json::from_reader(io::stdin().lock())?,
                Some(value) => serde_json::from_str(value).context("expected a JSON object")?,
            };
            Request::Call(server.clone(), tool.clone(), params)
        }
        _ => bail!("{HELP}"),
    };
    let path = env::var_os(SOCKET).context("no active MCP broker in this shell")?;
    let mut socket = UnixStream::connect(path).context("connecting to MCP broker")?;
    socket.write_all(&serde_json::to_vec(&request)?)?;
    socket.write_all(b"\n")?;
    let mut status = [0];
    socket
        .read_exact(&mut status)
        .context("MCP broker disconnected")?;
    if status[0] == 2 {
        io::copy(&mut socket, &mut io::stderr().lock())?;
    } else {
        io::copy(&mut socket, &mut io::stdout().lock())?;
    }
    Ok(ExitCode::from(status[0]))
}
