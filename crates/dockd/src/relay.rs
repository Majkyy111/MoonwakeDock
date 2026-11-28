use crate::{failure, tls, App, Caller, Failure, Machine};
use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, State,
    },
    http::{header::CONTENT_TYPE, HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Extension,
};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, Message as Far},
    WebSocketStream,
};

const RELAY_WAIT: Duration = Duration::from_secs(60);

pub fn machine(app: &App, wanted: &str) -> Result<Machine, Failure> {
    app.stored.lock().unwrap().machines.iter().find(|machine| machine.id == wanted || machine.name.eq_ignore_ascii_case(wanted)).cloned().ok_or_else(|| failure(StatusCode::NOT_FOUND, "no such machine"))
}

fn owner_machine(app: &App, caller: &Caller, wanted: &str) -> Result<Machine, Failure> {
    if caller.0.is_some() {
        return Err(failure(StatusCode::FORBIDDEN, "only the owner reaches other machines"));
    }
    machine(app, wanted)
}

fn unreachable(machine: &Machine, error: impl std::fmt::Display) -> Failure {
    failure(StatusCode::BAD_GATEWAY, format!("{}: {error}", machine.name))
}

pub async fn forward(State(app): State<App>, Extension(caller): Extension<Caller>, Path((wanted, path)): Path<(String, String)>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Result<Response, Failure> {
    let machine = owner_machine(&app, &caller, &wanted)?;
    let path = format!("/{path}{}", uri.query().map(|query| format!("?{query}")).unwrap_or_default());
    let kind = headers.get(CONTENT_TYPE).and_then(|kind| kind.to_str().ok()).unwrap_or("application/json");
    let asked = tls::Asked { url: &machine.url, token: &machine.token, fingerprint: machine.fingerprint.as_deref(), method: method.as_str(), path: &path, content: Some((kind, &body)) };
    let answer = tls::request(asked, RELAY_WAIT).await.map_err(|error| unreachable(&machine, error))?;
    let status = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::BAD_GATEWAY);
    Ok((status, [(CONTENT_TYPE, answer.content_type.unwrap_or_else(|| "application/octet-stream".into()))], answer.body).into_response())
}

pub async fn terminal(State(app): State<App>, Extension(caller): Extension<Caller>, Path(wanted): Path<String>, uri: Uri, upgrade: WebSocketUpgrade) -> Result<Response, Failure> {
    let machine = owner_machine(&app, &caller, &wanted)?;
    let query: Vec<&str> = uri.query().unwrap_or_default().split('&').filter(|pair| !pair.is_empty() && !pair.starts_with("token=")).collect();
    let host = tls::address(&machine.url).map_err(|error| unreachable(&machine, error))?.1;
    let mut request = format!("ws://{host}/v1/terminal/ws?{}", query.join("&")).into_client_request().map_err(|error| failure(StatusCode::BAD_REQUEST, error))?;
    request.headers_mut().insert("authorization", format!("Bearer {}", machine.token).parse().map_err(|_| failure(StatusCode::BAD_REQUEST, "that machine's token cannot be sent"))?);
    let (stream, _) = tls::connect(&machine.url, tls::Pin::Exactly(machine.fingerprint.as_deref())).await.map_err(|error| unreachable(&machine, error))?;
    let (far, _) = tokio_tungstenite::client_async(request, stream).await.map_err(|error| unreachable(&machine, error))?;
    Ok(upgrade.on_upgrade(move |socket| pump(socket, far)))
}

async fn pump(local: WebSocket, far: WebSocketStream<Box<dyn tls::Wire>>) {
    let (mut to_local, mut from_local) = local.split();
    let (mut to_far, mut from_far) = far.split();
    let up = async {
        while let Some(Ok(message)) = from_local.next().await {
            let passed = match message {
                Message::Text(text) => to_far.send(Far::Text(text.to_string().into())).await,
                Message::Binary(bytes) => to_far.send(Far::Binary(bytes)).await,
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) => continue,
            };
            if passed.is_err() {
                break;
            }
        }
        let _ = to_far.close().await;
    };
    let down = async {
        while let Some(Ok(message)) = from_far.next().await {
            let passed = match message {
                Far::Text(text) => to_local.send(Message::Text(text.to_string().into())).await,
                Far::Binary(bytes) => to_local.send(Message::Binary(bytes)).await,
                Far::Close(_) => break,
                _ => continue,
            };
            if passed.is_err() {
                break;
            }
        }
        let _ = to_local.close().await;
    };
    tokio::select! {
        () = up => {}
        () = down => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::time::Instant;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn the_owner_reaches_another_pc_and_its_terminals_through_this_one() {
        let (near_dir, far_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let far = App::open("far-owner", "http://127.0.0.1:1", far_dir.path(), false).unwrap();
        let listener = tls::Listener::new(TcpListener::bind("127.0.0.1:0").await.unwrap(), tls::identity(far_dir.path()).unwrap()).unwrap();
        let far_url = format!("https://127.0.0.1:{}", axum::serve::Listener::local_addr(&listener).unwrap().port());
        let far_app = far.clone();
        tokio::spawn(async move { axum::serve(listener, crate::router(far_app).into_make_service_with_connect_info::<tls::Peer>()).await });
        let fingerprint = tls::probe(&far_url, Duration::from_secs(10)).await.unwrap();

        let near = App::open("near-owner", "http://127.0.0.1:1", near_dir.path(), false).unwrap();
        near.stored.lock().unwrap().machines.push(Machine { id: "m1".into(), name: "Far".into(), url: far_url, token: "far-owner".into(), fingerprint });
        let near_app = near.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let near_address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, crate::router(near_app)).await });
        let near_url = format!("http://{near_address}");
        let ask = |token: &'static str, method: &'static str, path: String, body: Value| {
            let url = near_url.clone();
            async move {
                let body = if body.is_null() { String::new() } else { body.to_string() };
                let answer = tls::request(tls::Asked { url: &url, token, fingerprint: None, method, path: &path, content: Some(("application/json", body.as_bytes())) }, Duration::from_secs(10)).await.unwrap();
                (answer.status, serde_json::from_slice::<Value>(&answer.body).unwrap_or(Value::Null))
            }
        };

        assert_eq!(ask("near-owner", "GET", "/v1/remote/m1/v1/me".into(), Value::Null).await, (200, json!({ "app": crate::APP_NAME, "owner": true })));
        assert_eq!(ask("near-owner", "GET", "/v1/remote/nowhere/v1/me".into(), Value::Null).await.0, 404);
        assert_eq!(ask("wrong", "GET", "/v1/remote/m1/v1/me".into(), Value::Null).await.0, 401);
        let (_, here) = ask("near-owner", "POST", "/v1/workspaces".into(), json!({ "name": "Here", "folder": near_dir.path() })).await;
        let (status, local) = ask("near-owner", "POST", "/v1/sessions".into(), json!({ "agentId": "shell", "workspaceId": here["id"], "name": "Near shell" })).await;
        assert_eq!(status, 200, "{local}");
        let session_token: &'static str = Box::leak(near.stored.lock().unwrap().sessions.iter().find(|session| session.name == "Near shell").unwrap().token.clone().into_boxed_str());
        assert_eq!(ask(session_token, "GET", "/v1/remote/m1/v1/me".into(), Value::Null).await, (403, json!({ "error": "only the owner reaches other machines" })));
        let (status, workspace) = ask("near-owner", "POST", "/v1/remote/Far/v1/workspaces".into(), json!({ "name": "Over there", "folder": far_dir.path() })).await;
        assert_eq!(status, 200, "{workspace}");
        assert!(far.stored.lock().unwrap().workspaces.iter().any(|known| known.name == "Over there"));
        let (status, session) = ask("near-owner", "POST", "/v1/remote/m1/v1/sessions".into(), json!({ "agentId": "shell", "workspaceId": workspace["id"], "name": "Far shell" })).await;
        assert_eq!(status, 200, "{session}");
        let id = session["sessionId"].as_str().unwrap().to_owned();
        let (status, screen) = ask("near-owner", "GET", format!("/v1/remote/m1/v1/terminal?id={id}&lines=5"), Value::Null).await;
        assert_eq!((status, screen["name"].as_str()), (200, Some("Far shell")));

        use tokio_tungstenite::tungstenite::Message as Wire;
        let socket_url = format!("ws://{near_address}/v1/remote/m1/v1/terminal/ws?id={id}&token=");
        assert!(tokio_tungstenite::connect_async(format!("{socket_url}wrong")).await.is_err());
        let refused = tokio_tungstenite::connect_async(format!("{socket_url}{session_token}")).await.err().unwrap();
        assert!(matches!(&refused, tokio_tungstenite::tungstenite::Error::Http(response) if response.status() == 403), "{refused}");
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("{socket_url}near-owner")).await.unwrap();
        socket.send(Wire::Text("{\"cols\":100,\"rows\":30}".into())).await.unwrap();
        socket.send(Wire::Binary("echo relay-is-live\r".into())).await.unwrap();
        let (mut seen, started) = (String::new(), Instant::now());
        while started.elapsed() < Duration::from_secs(20) && seen.matches("relay-is-live").count() < 2 {
            if let Ok(Some(Ok(message))) = tokio::time::timeout(Duration::from_secs(5), socket.next()).await {
                seen.push_str(&String::from_utf8_lossy(&message.into_data()));
            }
        }
        assert!(seen.matches("relay-is-live").count() >= 2, "stream: {seen:?}");
        assert_eq!(ask("near-owner", "POST", "/v1/remote/m1/v1/sessions/delete".into(), json!({ "sessionId": id })).await.0, 200);
        assert_eq!(ask("near-owner", "POST", "/v1/sessions/delete".into(), json!({ "sessionId": local["sessionId"] })).await.0, 200);
    }
}
