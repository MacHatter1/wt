use std::{
    io::{self, BufRead, Write},
    sync::Mutex,
    thread,
};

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
            "wt_open",
            "Create or recover a worktree",
            json!({
                "base": string, "slug": string, "request_id": string, "detached": boolean,
                "sparse": { "type": "array", "items": string }
            })
        ),
        tool(
            "wt_adopt",
            "Provision an existing worktree",
            json!({ "path": string, "wait": boolean, "timeout": count, "force": boolean })
        ),
        tool(
            "wt_list",
            "List worktrees and their workspace state",
            json!({})
        ),
        tool(
            "wt_run",
            "Run an argument vector or start a configured service",
            json!({
                "workspace": string, "service": string, "wait_timeout": count,
                "cmd": { "type": "array", "items": string },
            })
        ),
        tool(
            "wt_inspect",
            "Read workspace state or a page of its logs",
            json!({
                "workspace": string, "log": string, "cursor": count,
            })
        ),
        tool(
            "wt_finish",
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

type Tool = fn(Value) -> WtResult<Value>;

fn tool_handler(name: &str) -> Option<Tool> {
    match name.strip_prefix("wt_").unwrap_or(name) {
        "open" => Some(|args| workspace::open_json(workspace::open(&decode(args)?)?)),
        "adopt" => Some(|args| decode::<crate::Adopt>(args)?.execute()),
        "list" => Some(|args| {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct ListArgs {}
            decode::<ListArgs>(args)?;
            admin::list()
        }),
        "run" => Some(|args| workspace::run(&decode(args)?)),
        "inspect" => Some(|args| workspace::inspect(&decode(args)?)),
        "finish" => Some(|args| admin::finish(&decode(args)?)),
        _ => None,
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
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let params = &request["params"];
            let name = params["name"].as_str().unwrap_or_default();
            let Some(call) = tool_handler(name) else {
                return Some(fail(-32602, "Unknown tool"));
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let (payload, failed) = match call(args) {
                Ok(value) => {
                    let provisioning = matches!(name, "open" | "wt_open" | "adopt" | "wt_adopt");
                    let failed = value["ok"] == false
                        || (provisioning
                            && matches!(
                                value["status"].as_str(),
                                Some("degraded-deps" | "failed" | "blocked-trust" | "blocked-port"),
                            ));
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

fn write_response(stdout: &Mutex<io::Stdout>, response: Option<Value>) -> WtResult<()> {
    if let Some(response) = response {
        let mut writer = stdout
            .lock()
            .map_err(|_| error(ErrorCode::Internal, "MCP output lock poisoned"))?;
        writeln!(writer, "{response}")?;
        writer.flush()?;
    }
    Ok(())
}

fn join_worker(worker: thread::ScopedJoinHandle<'_, WtResult<()>>) -> WtResult<()> {
    worker
        .join()
        .map_err(|_| error(ErrorCode::Internal, "MCP tool thread panicked"))?
}

pub fn serve() -> WtResult<()> {
    let stdout = Mutex::new(io::stdout());
    thread::scope(|scope| {
        let mut workers = Vec::<thread::ScopedJoinHandle<'_, WtResult<()>>>::new();
        for line in io::stdin().lock().lines() {
            let line = line?;
            let mut index = 0;
            while index < workers.len() {
                if workers[index].is_finished() {
                    join_worker(workers.swap_remove(index))?;
                } else {
                    index += 1;
                }
            }
            match serde_json::from_str::<Value>(&line) {
                Ok(request) if request["method"] == "tools/call" && request.get("id").is_some() => {
                    let stdout = &stdout;
                    workers.push(
                        thread::Builder::new().spawn_scoped(scope, move || {
                            write_response(stdout, respond(request))
                        })?,
                    );
                }
                Ok(request) => write_response(&stdout, respond(request))?,
                Err(_) => write_response(
                    &stdout,
                    Some(
                        json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Parse error" } }),
                    ),
                )?,
            }
        }
        for worker in workers {
            join_worker(worker)?;
        }
        Ok(())
    })
}
