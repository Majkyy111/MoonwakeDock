use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

fn main() {
    let mut out = io::stdout();
    let mut say = |message: Value| {
        let _ = writeln!(out, "{message}");
        let _ = out.flush();
    };
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let params = &message["params"];
        eprintln!("{} {} {}", message["method"], params["name"], json!({ "requestId": params["requestId"], "progressToken": params["_meta"]["progressToken"] }));
        let Some(id) = message.get("id") else {
            if message["method"] == "notifications/cancelled" {
                say(json!({ "jsonrpc": "2.0", "method": "notifications/message", "params": { "level": "info", "data": format!("cancelled:{}", params["requestId"]) } }));
            }
            continue;
        };
        let arguments = &params["arguments"];
        let tool = params["name"].as_str().unwrap_or("");
        let result = match message["method"].as_str().unwrap_or("") {
            "initialize" => json!({ "protocolVersion": "2025-06-18", "capabilities": { "tools": {} }, "serverInfo": { "name": "test", "version": "1" } }),
            "tools/list" => json!({ "tools": [{ "name": "pid", "inputSchema": { "type": "object" } }, { "name": "echo", "inputSchema": { "type": "object" } }, { "name": "wait", "description": "Waits until it is cancelled.", "inputSchema": { "type": "object" } }] }),
            "tools/call" if tool == "wait" => continue,
            "tools/call" => {
                std::thread::sleep(std::time::Duration::from_millis(arguments["ms"].as_u64().unwrap_or(0)));
                if let Some(token) = params["_meta"].get("progressToken") {
                    say(json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": { "progressToken": token, "progress": 1 } }));
                }
                if tool == "change" {
                    say(json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" }));
                }
                let text = if tool == "pid" { std::process::id().to_string() } else { arguments["text"].as_str().unwrap_or("").to_owned() };
                json!({ "content": [{ "type": "text", "text": text }] })
            }
            _ => Value::Null,
        };
        say(if result.is_null() {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } })
        } else {
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        });
    }
}
