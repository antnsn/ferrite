//! A Model Context Protocol server on stdio, so AI agents (Claude Code,
//! Claude Desktop, and other MCP clients) can drive a running Ferrite.
//!
//! It is a thin bridge: every tool call is forwarded to the app's control
//! port. Register it with an MCP client as the command `ferrite-cli mcp`.

use std::io::{BufRead, Write};
use std::path::Path;

use serde_json::{Value, json};

use crate::server::request;

const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

struct Tool {
    name: &'static str,
    /// Control-port method the tool maps to.
    method: &'static str,
    description: &'static str,
    schema: fn() -> Value,
    read_only: bool,
    destructive: bool,
}

fn no_params() -> Value {
    json!({ "type": "object", "properties": {} })
}

fn target_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "hashes": { "type": "array", "items": { "type": "string" }, "description": "Info-hashes (or unique prefixes of at least 6 hex characters)." },
            "all": { "type": "boolean", "description": "Apply to every torrent." }
        }
    })
}

const TOOLS: [Tool; 23] = [
    Tool {
        name: "ferrite_status",
        method: "status",
        description: "Overall state of the Ferrite BitTorrent client: total transfer rates (bytes/s), open connections, DHT nodes, listening port and the path of its config file.",
        schema: no_params,
        read_only: true,
        destructive: false,
    },
    Tool {
        name: "list_torrents",
        method: "torrents.list",
        description: "List torrents with hash, name, state, progress (0-1), sizes, rates (bytes/s), peers and ETA. Optionally filter by state, category or tag.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "state": { "type": "string", "enum": ["fetching_metadata", "checking", "downloading", "seeding", "queued", "paused", "moving", "error"] },
                    "category": { "type": "string" },
                    "tag": { "type": "string" }
                }
            })
        },
        read_only: true,
        destructive: false,
    },
    Tool {
        name: "get_torrent",
        method: "torrents.get",
        description: "Details of one torrent, including how each of its trackers answered last (state, error, peers). Look here when a torrent finds no peers.",
        schema: || json!({ "type": "object", "properties": { "hash": { "type": "string" } }, "required": ["hash"] }),
        read_only: true,
        destructive: false,
    },
    Tool {
        name: "add_torrent",
        method: "torrents.add",
        description: "Add a torrent from a magnet link, a 40-character info-hash, or the path of a .torrent file on this computer. Downloads start immediately unless 'paused' is true.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "source": { "type": "string", "description": "Magnet URI, info-hash, or local .torrent path." },
                    "save_path": { "type": "string", "description": "Folder to download into; defaults to the configured save path." },
                    "paused": { "type": "boolean" },
                    "category": { "type": "string", "description": "Optional category to file the torrent under; created if new." },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "Optional tags." },
                    "skip_check": { "type": "boolean", "description": "For a .torrent path: trust that the data in save_path is complete instead of hashing it." }
                },
                "required": ["source"]
            })
        },
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "list_files",
        method: "torrents.files",
        description: "The files inside a torrent: index, path, size and whether each is selected for download.",
        schema: || json!({ "type": "object", "properties": { "hash": { "type": "string" } }, "required": ["hash"] }),
        read_only: true,
        destructive: false,
    },
    Tool {
        name: "list_peers",
        method: "torrents.peers",
        description: "The peers a torrent is connected to, fastest first: address, client, how much of the torrent each has, and the transfer rates.",
        schema: || json!({ "type": "object", "properties": { "hash": { "type": "string" } }, "required": ["hash"] }),
        read_only: true,
        destructive: false,
    },
    Tool {
        name: "select_files",
        method: "torrents.select_files",
        description: "Choose which files of a torrent to download. Give either 'download' (indices to fetch; all others are skipped) or 'skip' (indices to leave out). Indices come from list_files. Data already downloaded is kept.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "hash": { "type": "string" },
                    "download": { "type": "array", "items": { "type": "integer" } },
                    "skip": { "type": "array", "items": { "type": "integer" } }
                },
                "required": ["hash"]
            })
        },
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "move_in_queue",
        method: "torrents.queue",
        description: "Move a torrent within the queue. list_torrents returns torrents in queue order; with queueing on, the first ones get the active slots and the rest are 'queued'.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "hash": { "type": "string" },
                    "to": { "type": "string", "enum": ["top", "up", "down", "bottom"] }
                },
                "required": ["hash", "to"]
            })
        },
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "set_tags",
        method: "torrents.set_tags",
        description: "Add tags to torrents and/or take tags off them. Tags are free-form labels; a torrent can have several. list_torrents shows them and can filter by one.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "hashes": { "type": "array", "items": { "type": "string" } },
                    "add": { "type": "array", "items": { "type": "string" } },
                    "remove": { "type": "array", "items": { "type": "string" } },
                    "clear": { "type": "boolean", "description": "Take every tag off first." }
                },
                "required": ["hashes"]
            })
        },
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "set_limits",
        method: "torrents.set_limits",
        description: "Give torrents limits of their own: speed limits in KiB/s (0 = unlimited), and when to stop seeding. A seeding limit is a number, \"none\" to seed without that limit, or \"default\" to follow the torrent's category and the settings.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "hashes": { "type": "array", "items": { "type": "string" } },
                    "download_limit": { "type": "integer", "minimum": 0 },
                    "upload_limit": { "type": "integer", "minimum": 0 },
                    "ratio_limit": { "type": ["number", "string"], "description": "Uploaded divided by size, e.g. 2.0." },
                    "seed_minutes": { "type": ["number", "string"], "description": "Total seeding time in minutes." }
                },
                "required": ["hashes"]
            })
        },
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "recheck_torrents",
        method: "torrents.recheck",
        description: "Hash the data of torrents again and keep only what verifies; anything damaged or missing is downloaded again.",
        schema: || json!({ "type": "object", "properties": { "hashes": { "type": "array", "items": { "type": "string" } } }, "required": ["hashes"] }),
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "move_torrents",
        method: "torrents.set_location",
        description: "Move the files of torrents to another folder on the computer Ferrite runs on, and keep seeding from there. Existing files are never overwritten: if something is in the way the move is undone and the torrent shows the error.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "hashes": { "type": "array", "items": { "type": "string" } },
                    "path": { "type": "string", "description": "The new save path." }
                },
                "required": ["hashes", "path"]
            })
        },
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "cross_seed",
        method: "torrents.cross_seed",
        description: "Seed the data of a complete torrent for another torrent of the same release (for example from another tracker), without downloading anything. Give the hash of the torrent that is already complete and the path of the other .torrent file. The new torrent is checked against the data first and only starts if all of it verifies; otherwise it is removed again.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "hash": { "type": "string", "description": "The complete torrent whose data is reused." },
                    "source": { "type": "string", "description": "Path of the other .torrent file on this computer." }
                },
                "required": ["hash", "source"]
            })
        },
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "find_cross_seeds",
        method: "torrents.find_cross_seeds",
        description: "Search the indexers the user has configured (cross_seed.indexers) for other torrents of the same release as a complete torrent, and cross-seed the ones whose files match. Returns what was found, added and skipped. May take up to a minute.",
        schema: || json!({ "type": "object", "properties": { "hash": { "type": "string" } }, "required": ["hash"] }),
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "list_feeds",
        method: "rss.list",
        description: "The RSS feeds with their current items (id, title, link, and the torrent an item became or why adding it failed), and the download rules.",
        schema: || json!({ "type": "object", "properties": {} }),
        read_only: true,
        destructive: false,
    },
    Tool {
        name: "add_feed",
        method: "rss.add_feed",
        description: "Add an RSS or Atom feed by its http(s) address and read it. Nothing in it is downloaded at this point: rules apply to items that arrive later. Returns the feeds and rules; a feed that could not be read has an error.",
        schema: || json!({ "type": "object", "properties": { "url": { "type": "string" }, "name": { "type": "string", "description": "Shown instead of the feed's own title." } }, "required": ["url"] }),
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "set_feed_rule",
        method: "rss.set_rule",
        description: "Create a download rule for RSS items, or change the given fields of the rule with that name. A new item is added when its title has every word of must_contain ('a b | c' means a and b, or c; * and ? are wildcards; empty matches everything) and matches nothing in must_not_contain. Check must_contain carefully: a loose rule downloads a lot.",
        schema: || json!({ "type": "object", "properties": {
            "name": { "type": "string" }, "enabled": { "type": "boolean" },
            "must_contain": { "type": "string" }, "must_not_contain": { "type": "string" },
            "feeds": { "type": "array", "items": { "type": "string" }, "description": "Feed addresses the rule looks at; empty for every feed." },
            "category": { "type": "string" }, "save_path": { "type": "string" },
            "tags": { "type": "array", "items": { "type": "string" } }, "paused": { "type": "boolean", "description": "Add matches paused." }
        }, "required": ["name"] }),
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "list_categories",
        method: "categories.list",
        description: "The categories, each with its save path and seeding limits (null follows the settings, -1 means no limit).",
        schema: || json!({ "type": "object", "properties": {} }),
        read_only: true,
        destructive: false,
    },
    Tool {
        name: "pause_torrents",
        method: "torrents.pause",
        description: "Pause the given torrents, or all of them.",
        schema: target_schema,
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "resume_torrents",
        method: "torrents.resume",
        description: "Resume the given torrents, or all of them.",
        schema: target_schema,
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "remove_torrent",
        method: "torrents.remove",
        description: "Remove a torrent from Ferrite. Downloaded data is kept unless 'delete_files' is true, which only works if the user has enabled 'Agents may delete files' in Ferrite's settings.",
        schema: || {
            json!({
                "type": "object",
                "properties": { "hash": { "type": "string" }, "delete_files": { "type": "boolean" } },
                "required": ["hash"]
            })
        },
        read_only: false,
        destructive: true,
    },
    Tool {
        name: "list_settings",
        method: "settings.list",
        description: "Every Ferrite setting with its key, current value, type, allowed range or options, and whether a change needs a restart.",
        schema: no_params,
        read_only: true,
        destructive: false,
    },
    Tool {
        name: "set_setting",
        method: "settings.set",
        description: "Change one setting by key (see list_settings), e.g. key 'speed.download_limit' value '2048' (KiB/s, 0 = unlimited). Takes effect immediately unless the setting needs a restart; the config file is updated.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "key": { "type": "string" },
                    "value": { "type": ["string", "number", "boolean"] }
                },
                "required": ["key", "value"]
            })
        },
        read_only: false,
        destructive: false,
    },
];

fn tool_list() -> Value {
    let tools: Vec<Value> = TOOLS
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": (t.schema)(),
                "annotations": { "readOnlyHint": t.read_only, "destructiveHint": t.destructive, "openWorldHint": false },
            })
        })
        .collect();
    json!({ "tools": tools })
}

/// Answer one JSON-RPC message. `None` for notifications.
fn handle(msg: &Value, call: &dyn Fn(&str, &Value) -> Result<Value, String>) -> Option<Value> {
    let id = msg.get("id").filter(|id| !id.is_null())?.clone();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "ferrite", "title": "Ferrite", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "Controls the Ferrite BitTorrent client running on this computer. Rates are bytes per second; speed-limit settings are KiB/s. Torrents are addressed by info-hash.",
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tool_list()),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match TOOLS.iter().find(|t| t.name == name) {
                None => Err((-32602, format!("unknown tool '{name}'"))),
                Some(tool) => Ok(match call(tool.method, &args) {
                    Ok(v) => json!({
                        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default() }],
                        "isError": false,
                    }),
                    // Tool failures are results the model can read and react to.
                    Err(e) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
                }),
            }
        }
        _ => Err((-32601, format!("method not found: {method}"))),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
    })
}

/// Serve MCP on stdin/stdout until the client closes the pipe.
pub fn run_stdio(state_dir: &Path) -> std::io::Result<()> {
    run_stdio_with(&|method, params| request(state_dir, method, params))
}

/// The same, with the caller choosing how a method reaches Ferrite.
pub fn run_stdio_with(call: &dyn Fn(&str, &Value) -> Result<Value, String>) -> std::io::Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&msg, call),
            Err(e) => Some(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": e.to_string() } })),
        };
        if let Some(reply) = reply {
            writeln!(stdout, "{reply}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol() {
        let call = |method: &str, params: &Value| match method {
            "status" => Ok(json!({ "torrents": 2 })),
            "torrents.remove" => Err(format!("refused {}", params["hash"])),
            _ => Err("unexpected".into()),
        };
        let init = handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } }), &call).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(handle(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }), &call).is_none());

        let list = handle(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }), &call).unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), TOOLS.len());
        assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"));

        let ok = handle(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "ferrite_status" } }), &call).unwrap();
        assert_eq!(ok["result"]["isError"], false);
        assert!(ok["result"]["content"][0]["text"].as_str().unwrap().contains("\"torrents\": 2"));

        let failed = handle(&json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "remove_torrent", "arguments": { "hash": "abc" } } }), &call).unwrap();
        assert_eq!(failed["result"]["isError"], true);
        assert_eq!(failed["result"]["content"][0]["text"], "refused \"abc\"");

        let unknown = handle(&json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "nope" } }), &call).unwrap();
        assert_eq!(unknown["error"]["code"], -32602);
        assert_eq!(handle(&json!({ "jsonrpc": "2.0", "id": 6, "method": "resources/list" }), &call).unwrap()["error"]["code"], -32601);
    }
}
