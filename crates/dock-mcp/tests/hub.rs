use dock_mcp::{Hub, ServerStatus};
use serde_json::{json, Map, Value};
use std::{path::Path, time::Duration};

const IDLE: Duration = Duration::from_millis(400);

fn servers(extra_arg: Option<&str>) -> Map<String, Value> {
    let mut servers = Map::new();
    servers.insert("test".into(), json!({ "type": "stdio", "command": env!("CARGO_BIN_EXE_mcp-test-server"), "args": extra_arg.into_iter().collect::<Vec<_>>() }));
    servers.insert("remote".into(), json!({ "type": "http", "url": "https://example.invalid/mcp" }));
    servers.insert("own".into(), json!({ "command": env!("CARGO_BIN_EXE_mcp-test-server"), "perSession": true }));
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
    let reply = hub.handle_for("test", "", request).await.unwrap();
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
    assert_eq!(test_status(&first), ServerStatus { name: "test".into(), kind: "stdio", running: false, processes: 0, streams: 0, last_used_ms: None, tools: None, starts: 0 });
    let listed = first.handle_for("test", "", json!({ "jsonrpc": "2.0", "id": "a", "method": "tools/list" })).await.unwrap();
    assert_eq!(listed["id"], "a");
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 3);
    let status = test_status(&first);
    assert!(status.running && status.starts == 1 && status.last_used_ms.is_some());
    let discover = json!({ "jsonrpc": "2.0", "id": 9, "method": "server/discover", "params": { "_meta": {} } });
    assert_eq!(first.handle_for("test", "", discover.clone()).await.unwrap()["error"]["code"], -32601);
    drop(first);

    let second = hub(cache.path());
    let hello = second.handle_for("test", "", json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": {} } })).await.unwrap();
    assert_eq!(hello["result"]["serverInfo"]["name"], "test");
    assert!(second.handle_for("test", "", json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await.is_none());
    let listed = second.handle_for("test", "", json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).await.unwrap();
    assert_eq!(listed["result"]["tools"][1]["name"], "echo");
    assert_eq!(second.handle_for("test", "", discover).await.unwrap()["error"]["code"], -32601);
    assert_eq!(second.handle_for("test", "", json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" })).await.unwrap()["result"], json!({}));
    assert_eq!(test_status(&second), ServerStatus { name: "test".into(), kind: "stdio", running: false, processes: 0, streams: 0, last_used_ms: None, tools: Some(3), starts: 0 });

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
    assert!(status.running && status.starts == 2 && status.tools == Some(3));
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
    let unknown = hub.handle_for("nope", "", json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await.unwrap();
    assert_eq!(unknown["error"]["code"], -32000);
    let remote = hub.handle_for("remote", "", json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).await.unwrap();
    assert!(remote["error"]["message"].as_str().unwrap().contains("directly"));
    assert_eq!(hub.status()[1].kind, "http");
    let refused = hub.handle_for("test", "", json!({ "jsonrpc": "2.0", "id": 3, "method": "prompts/get", "params": { "name": "x" } })).await.unwrap();
    assert_eq!(refused["error"]["code"], -32601);

    let mut broken = Map::new();
    broken.insert("test".into(), json!({ "command": "moonwake-dock-no-such-program" }));
    hub.set_servers(broken);
    let failed = hub.handle_for("test", "", json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "pid" } })).await.unwrap();
    assert!(failed["error"]["message"].as_str().unwrap().contains("could not be started"));
}

async fn call_for(hub: &Hub, server: &str, session: &str, params: Value) -> Value {
    hub.handle_for(server, session, json!({ "jsonrpc": "2.0", "id": "c1", "method": "tools/call", "params": params })).await.unwrap()
}

fn text(reply: &Value) -> String {
    reply["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{reply}")).to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn per_session_servers_run_one_process_per_session() {
    let cache = tempfile::tempdir().unwrap();
    let hub = hub(cache.path());
    let pid = |session: &'static str| async { text(&call_for(&hub, "own", session, json!({ "name": "pid" })).await) };
    let (a, b) = (pid("a").await, pid("b").await);
    assert_ne!(a, b);
    assert_eq!((pid("a").await, pid("b").await), (a.clone(), b.clone()));
    let own = || hub.status().into_iter().find(|status| status.name == "own").unwrap();
    assert_eq!((own().processes, own().starts, own().tools), (2, 2, Some(3)));
    let shared = (text(&call_for(&hub, "test", "a", json!({ "name": "pid" })).await), text(&call_for(&hub, "test", "b", json!({ "name": "pid" })).await));
    assert_eq!(shared.0, shared.1);

    hub.end_session("a");
    assert_eq!(own().processes, 1);
    assert_eq!(pid("b").await, b);
    assert_ne!(pid("a").await, a);
    assert_eq!(own().starts, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn progress_changes_and_cancel_pass_through() {
    let cache = tempfile::tempdir().unwrap();
    let hub = hub(cache.path());
    assert!(hub.subscribe("nope", "a").is_none());
    let (mut a, mut b) = (hub.subscribe("test", "a").unwrap(), hub.subscribe("test", "b").unwrap());
    let done = call_for(&hub, "test", "a", json!({ "name": "echo", "arguments": { "text": "x" }, "_meta": { "progressToken": "tok" } })).await;
    assert_eq!(text(&done), "x");
    assert_eq!(a.recv().await.unwrap()["params"], json!({ "progressToken": "tok", "progress": 1 }));
    assert!(b.try_recv().is_err());
    assert_eq!(test_status(&hub).streams, 2);

    assert_eq!(test_status(&hub).tools, Some(3));
    call_for(&hub, "test", "b", json!({ "name": "change" })).await;
    assert_eq!(a.recv().await.unwrap()["method"], "notifications/tools/list_changed");
    assert_eq!(b.recv().await.unwrap()["method"], "notifications/tools/list_changed");
    assert_eq!(test_status(&hub).tools, None);

    let (waited, ()) = tokio::join!(call_for(&hub, "test", "a", json!({ "name": "wait" })), async {
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(hub.handle_for("test", "b", json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": "c1" } })).await.is_none());
        assert!(tokio::time::timeout(Duration::from_millis(150), a.recv()).await.is_err());
        assert!(hub.handle_for("test", "a", json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": "c1", "reason": "user" } })).await.is_none());
    });
    assert_eq!((&waited["id"], &waited["error"]["code"]), (&json!("c1"), &json!(-32000)));
    let told = a.recv().await.unwrap();
    let seen = told["params"]["data"].as_str().unwrap().strip_prefix("cancelled:").unwrap().parse::<u64>();
    assert!(seen.is_ok(), "{told}");
    stopped(&hub).await;
}
