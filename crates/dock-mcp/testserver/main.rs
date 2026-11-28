use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

fn main() {
    let mut out = io::stdout();
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = message.get("id") else { continue };
        let arguments = &message["params"]["arguments"];
        let result = match message["method"].as_str().unwrap_or("") {
            "initialize" => json!({ "protocolVersion": "2025-06-18", "capabilities": { "tools": {} }, "serverInfo": { "name": "test", "version": "1" } }),
            "tools/list" => json!({ "tools": [{ "name": "pid", "inputSchema": { "type": "object" } }, { "name": "echo", "inputSchema": { "type": "object" } }] }),
            "tools/call" => {
                std::thread::sleep(std::time::Duration::from_millis(arguments["ms"].as_u64().unwrap_or(0)));
                let text = if message["params"]["name"] == "pid" { std::process::id().to_string() } else { arguments["text"].as_str().unwrap_or("").to_owned() };
                json!({ "content": [{ "type": "text", "text": text }] })
            }
            _ => Value::Null,
        };
        let reply = if result.is_null() {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } })
        } else {
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        };
        let _ = writeln!(out, "{reply}");
        let _ = out.flush();
    }
}
