mod broker;
mod client;

pub use broker::{Broker, Environment};
pub use client::Transport;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, value::RawValue};
use std::{
    env,
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    process::ExitCode,
};

const SOCKET: &str = "AGENT_MCP_SOCKET";
const HELP: &str = "Usage:
  mcp list                                List available servers (no connection)
  mcp tools SERVER                        List tool names and descriptions
  mcp describe SERVER TOOL                Show the tool and its input schema
  mcp call [--full] SERVER TOOL [JSON|-]  Call with an object (default {}, - reads stdin)

Output is JSON. Calls return structuredContent when non-null, otherwise the content array.
Use --full for the complete MCP result. Tool errors use the same output rules and exit 1.
Requires a session broker.";

#[derive(Deserialize, Serialize)]
enum Request {
    List,
    Tools(String),
    Describe(String, String),
    Call(String, String, Map<String, Value>),
}

// Borrow the selected JSON verbatim, including large text or media blocks.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallOutput<'a> {
    #[serde(borrow)]
    structured_content: Option<&'a RawValue>,
    content: &'a RawValue,
}

/// Run the short-lived command, without starting an agent or an MCP server.
pub fn cli(args: &[String]) -> Result<ExitCode> {
    if args.is_empty() || matches!(args, [cmd] if cmd == "--help" || cmd == "-h") {
        println!("{HELP}");
        return Ok(ExitCode::SUCCESS);
    }
    let mut full = false;
    let request = match args {
        [cmd] if cmd == "list" => Request::List,
        [cmd, server] if cmd == "tools" => Request::Tools(server.clone()),
        [cmd, server, tool] if cmd == "describe" => Request::Describe(server.clone(), tool.clone()),
        [cmd, args @ ..] if cmd == "call" => {
            full = args.first().is_some_and(|arg| arg == "--full");
            let args = if full { &args[1..] } else { args };
            let [server, tool, rest @ ..] = args else {
                bail!("{HELP}");
            };
            let params = match rest {
                [] => Ok(Map::new()),
                [arg] if arg == "-" => serde_json::from_reader(io::stdin().lock()),
                [arg] => serde_json::from_str(arg),
                _ => bail!("{HELP}"),
            }
            .context("expected a JSON object")?;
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
    } else if matches!(request, Request::Call(..)) && !full {
        let mut bytes = Vec::new();
        socket.read_to_end(&mut bytes)?;
        let result: CallOutput = serde_json::from_slice(&bytes)?;
        let output = result.structured_content.unwrap_or(result.content);
        writeln!(io::stdout().lock(), "{output}")?;
    } else {
        io::copy(&mut socket, &mut io::stdout().lock())?;
    }
    Ok(ExitCode::from(status[0]))
}
