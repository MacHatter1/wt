use std::io::{self, BufRead, Write};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use wt_core::{ErrorCode, WtResult};

use crate::{admin, error, workspace};

fn tools() -> Value {
    let string = json!({ "type": "string" });
    let boolean = json!({ "type": "boolean" });
    let count = json!({ "type": "integer", "minimum": 0 });
    let tool = |name, description, properties| {
        json!({
            "name": name, "description": description,
            "inputSchema": { "type": "object", "properties": properties, "additionalProperties": false }
        })
    };
    json!([
        tool(
            "open",
            "Create or recover a worktree",
            json!({
                "base": string, "slug": string, "request_id": string, "detached": boolean,
            })
        ),
        tool(
            "run",
            "Run an argument vector or start a configured service",
            json!({
                "workspace": string, "service": string, "wait_timeout": count,
                "cmd": { "type": "array", "items": string },
            })
        ),
        tool(
            "inspect",
            "Read workspace state or a page of its logs",
            json!({
                "workspace": string, "log": string, "cursor": count,
            })
        ),
        tool(
            "finish",
            "Land or discard a workspace",
            json!({
                "workspace": string, "land": boolean, "branch": string, "discard": boolean,
                "force": boolean, "delete_volumes": boolean,
            })
        ),
    ])
}

fn decode<T: DeserializeOwned>(value: Value) -> WtResult<T> {
    serde_json::from_value(value).map_err(|err| error(ErrorCode::InvalidArgs, err.to_string()))
}

fn call(params: &Value) -> WtResult<Value> {
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    match params["name"].as_str() {
        Some("open") => workspace::open_json(workspace::open(&decode(args)?)?),
        Some("run") => workspace::run(&decode(args)?),
        Some("inspect") => workspace::inspect(&decode(args)?),
        Some("finish") => admin::finish(&decode(args)?),
        _ => Err(error(ErrorCode::InvalidArgs, "Unknown tool")),
    }
}

fn respond(request: Value) -> Option<Value> {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let fail = |code, message| json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } });
    if request["jsonrpc"] != "2.0" || !request["method"].is_string() {
        return Some(fail(-32600, "Invalid Request"));
    }
    request.get("id")?;
    let result = match request["method"].as_str()? {
        "initialize" => json!({
            "protocolVersion": request["params"]["protocolVersion"].as_str()
                .filter(|version| matches!(*version, "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25"))
                .unwrap_or("2025-11-25"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "wt", "version": env!("CARGO_PKG_VERSION") },
        }),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let result = call(&request["params"]);
            let (payload, failed) = match result {
                Ok(value) => {
                    let failed = value["ok"] == false;
                    (value, failed)
                }
                Err(err) => (json!({ "error": err.to_structured() }), true),
            };
            json!({ "content": [{ "type": "text", "text": payload.to_string() }], "isError": failed })
        }
        _ => return Some(fail(-32601, "Method not found")),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

pub fn serve() -> WtResult<()> {
    let mut stdout = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        let response = match serde_json::from_str(&line) {
            Ok(request) => respond(request),
            Err(_) => Some(
                json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Parse error" } }),
            ),
        };
        if let Some(response) = response {
            writeln!(stdout, "{response}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}
