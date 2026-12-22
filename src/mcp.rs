use acp::v2::McpServer;
use anyhow::{Result, bail, ensure};
use mcp_cli::Transport;
use serde_json::Value;
use std::{collections::BTreeMap, env};

pub fn servers(value: &Value) -> Result<BTreeMap<String, Transport>> {
    let mut servers = BTreeMap::new();
    if value.is_null() {
        return Ok(servers);
    }
    let definitions: Vec<McpServer> = serde_json::from_value(value.clone())?;
    for definition in definitions {
        let (name, transport) = match definition {
            McpServer::Stdio(s) => {
                ensure!(s.command.0.is_absolute(), "MCP command must be absolute");
                (
                    s.name,
                    Transport::Stdio {
                        command: s.command.0,
                        args: s.args,
                        env: s.env.into_iter().map(|e| (e.name, e.value)).collect(),
                    },
                )
            }
            McpServer::Http(s) => (
                s.name,
                Transport::http(&s.url, s.headers.into_iter().map(|h| (h.name, h.value)))?,
            ),
            _ => bail!("unsupported MCP transport; expected stdio or http"),
        };
        ensure!(!name.trim().is_empty(), "empty MCP server name");
        ensure!(
            servers.insert(name, transport).is_none(),
            "duplicate MCP server name"
        );
    }
    if let Some(allowed) = env::var_os("AGENT_MCP_ALLOW") {
        let allowed = allowed
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid AGENT_MCP_ALLOW"))?;
        servers.retain(|name, _| allowed.split(',').any(|entry| entry.trim() == name));
    }
    Ok(servers)
}
