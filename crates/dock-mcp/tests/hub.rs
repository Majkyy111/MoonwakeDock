use dock_mcp::{Hub, ServerStatus};
use serde_json::{json, Map, Value};
use std::{path::Path, time::Duration};

const IDLE: Duration = Duration::from_millis(400);

fn servers(extra_arg: Option<&str>) -> Map<String, Value> {
    let mut servers = Map::new();
    servers.insert("test".into(), json!({ "type": "stdio", "command": env!("CARGO_BIN_EXE_mcp-test-server"), "args": extra_arg.into_iter().collect::<Vec<_>>() }));
    servers.insert("remote".into(), json!({ "type": "http", "url": "https://example.invalid/mcp" }));
    servers
}

fn hub(cache: &Path) -> Hub {
    let hub = Hub::new(cache, IDLE);
    hub.set_servers(servers(None));
    hub
}

fn test_status(hub: &Hub) -> ServerStatus {
    hub.status().into_iter().find(|status| status.name == "test").unwrap()
}

async fn call(hub: &Hub, id: u64, tool: &str, arguments: Value) -> String {
    let request = json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": tool, "arguments": arguments } });
    let reply = hub.handle("test", request).await.unwrap();
    assert_eq!(reply["id"], id);
    reply["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{reply}")).to_owned()
}

async fn stopped(hub: &Hub) {
    for _ in 0..100 {
        if !test_status(hub).running {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the server was not stopped after the idle time");
}

#[tokio::test(flavor = "multi_thread")]
async fn lists_come_from_the_cache_without_a_process() {
    let cache = tempfile::tempdir().unwrap();
    let first = hub(cache.path());
    assert_eq!(test_status(&first), ServerStatus { name: "test".into(), kind: "stdio", running: false, last_used_ms: None, tools: None, starts: 0 });
    let listed = first.handle("test", json!({ "jsonrpc": "2.0", "id": "a", "method": "tools/list" })).await.unwrap();
    assert_eq!(listed["id"], "a");
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 2);
    let status = test_status(&first);
    assert!(status.running && status.starts == 1 && status.last_used_ms.is_some());
    drop(first);

    let second = hub(cache.path());
    let hello = second.handle("test", json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": {} } })).await.unwrap();
    assert_eq!(hello["result"]["serverInfo"]["name"], "test");
    assert!(second.handle("test", json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await.is_none());
    let listed = second.handle("test", json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).await.unwrap();
    assert_eq!(listed["result"]["tools"][1]["name"], "echo");
    assert_eq!(second.handle("test", json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" })).await.unwrap()["result"], json!({}));
    assert_eq!(test_status(&second), ServerStatus { name: "test".into(), kind: "stdio", running: false, last_used_ms: None, tools: Some(2), starts: 0 });

    second.set_servers(servers(Some("changed")));
    assert_eq!(test_status(&second).tools, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_starts_the_server_and_idle_stops_it() {
    let cache = tempfile::tempdir().unwrap();
    let hub = hub(cache.path());
    let first_pid = call(&hub, 1, "pid", json!({})).await;
    assert!(test_status(&hub).running);
    assert_eq!(call(&hub, 2, "pid", json!({})).await, first_pid);
    assert_eq!(call(&hub, 3, "pid", json!({ "ms": 900 })).await, first_pid);
    assert!(test_status(&hub).running);
    stopped(&hub).await;
    let second_pid = call(&hub, 4, "pid", json!({})).await;
    assert_ne!(second_pid, first_pid);
    let status = test_status(&hub);
    assert!(status.running && status.starts == 2 && status.tools == Some(2));
    hub.set_servers(Map::new());
    assert!(hub.status().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_callers_share_one_process() {
    let cache = tempfile::tempdir().unwrap();
    let hub = hub(cache.path());
    let (one, two, pid_one, pid_two) = tokio::join!(
        call(&hub, 7, "echo", json!({ "text": "one", "ms": 150 })),
        call(&hub, 7, "echo", json!({ "text": "two" })),
        call(&hub, 8, "pid", json!({})),
        call(&hub, 9, "pid", json!({})),
    );
    assert_eq!((one.as_str(), two.as_str()), ("one", "two"));
    assert_eq!(pid_one, pid_two);
    assert_eq!(test_status(&hub).starts, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn errors_are_json_rpc_errors() {
    let cache = tempfile::tempdir().unwrap();
    let hub = hub(cache.path());
    let unknown = hub.handle("nope", json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await.unwrap();
    assert_eq!(unknown["error"]["code"], -32000);
    let remote = hub.handle("remote", json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).await.unwrap();
    assert!(remote["error"]["message"].as_str().unwrap().contains("directly"));
    assert_eq!(hub.status()[0].kind, "http");
    let refused = hub.handle("test", json!({ "jsonrpc": "2.0", "id": 3, "method": "prompts/get", "params": { "name": "x" } })).await.unwrap();
    assert_eq!(refused["error"]["code"], -32601);

    let mut broken = Map::new();
    broken.insert("test".into(), json!({ "command": "moonwake-dock-no-such-program" }));
    hub.set_servers(broken);
    let failed = hub.handle("test", json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "pid" } })).await.unwrap();
    assert!(failed["error"]["message"].as_str().unwrap().contains("could not be started"));
}
