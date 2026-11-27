use axum::{
    extract::{Query, Request, State},
    http::{header::AUTHORIZATION, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use dock_term::{keys_to_bytes, SpawnSpec, Terminal};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env,
    sync::{Arc, Mutex},
};

const BUSY_SECONDS: f64 = 4.0;
const ENDPOINTS: [&str; 6] = [
    "GET /v1",
    "GET /v1/agents",
    "POST /v1/sessions {agentId: \"shell\", name?, task?}",
    "POST /v1/sessions/delete {sessionId}",
    "GET /v1/terminal?id=ID",
    "POST /v1/terminal/input {toSessionId, text?, keys?, submit?}",
];

struct Session {
    name: String,
    agent_id: String,
    terminal: Terminal,
}

#[derive(Clone)]
struct App {
    token: Arc<str>,
    sessions: Arc<Mutex<BTreeMap<String, Arc<Session>>>>,
}

type Failure = (StatusCode, Json<Value>);

fn failure(status: StatusCode, message: impl ToString) -> Failure {
    (status, Json(json!({ "error": message.to_string() })))
}

impl App {
    fn new(token: &str) -> Self {
        Self { token: token.into(), sessions: Arc::default() }
    }

    fn session(&self, id: &str) -> Result<Arc<Session>, Failure> {
        self.sessions.lock().unwrap().get(id).cloned().ok_or_else(|| failure(StatusCode::NOT_FOUND, "no such session"))
    }
}

fn describe(id: &str, session: &Session) -> Value {
    let exit_code = session.terminal.exit_code();
    let idle = session.terminal.seconds_since_output();
    json!({
        "sessionId": id,
        "name": session.name,
        "agentId": session.agent_id,
        "live": exit_code.is_none(),
        "status": if exit_code.is_none() && idle < BUSY_SECONDS { "working" } else { "waiting" },
        "secondsSinceOutput": idle,
        "exitCode": exit_code,
    })
}

async fn authorize(State(app): State<App>, request: Request, next: Next) -> Response {
    let sent = request.headers().get(AUTHORIZATION).and_then(|value| value.to_str().ok()).and_then(|value| value.strip_prefix("Bearer "));
    if sent == Some(&*app.token) {
        next.run(request).await
    } else {
        failure(StatusCode::UNAUTHORIZED, "missing or wrong bearer token").into_response()
    }
}

async fn index() -> Json<Value> {
    Json(json!({ "app": "MoonwakeDock", "endpoints": ENDPOINTS }))
}

async fn agents(State(app): State<App>) -> Json<Value> {
    let sessions = app.sessions.lock().unwrap();
    Json(sessions.iter().map(|(id, session)| describe(id, session)).collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewSession {
    agent_id: String,
    name: Option<String>,
    task: Option<String>,
}

async fn create_session(State(app): State<App>, Json(input): Json<NewSession>) -> Result<Json<Value>, Failure> {
    if input.agent_id != "shell" {
        return Err(failure(StatusCode::BAD_REQUEST, "only agentId \"shell\" can be started yet"));
    }
    let program = if cfg!(windows) { "powershell.exe" } else { "sh" };
    let cwd = env::current_dir().map_err(|error| failure(StatusCode::INTERNAL_SERVER_ERROR, error))?;
    let spec = SpawnSpec { program: program.into(), args: Vec::new(), env: Vec::new(), cwd, cols: 120, rows: 40 };
    let terminal = Terminal::spawn(spec).map_err(|error| failure(StatusCode::INTERNAL_SERVER_ERROR, error))?;
    if let Some(task) = &input.task {
        terminal.write(format!("{task}\r").as_bytes()).map_err(|error| failure(StatusCode::INTERNAL_SERVER_ERROR, error))?;
    }
    let id = uuid::Uuid::new_v4().to_string();
    let session = Arc::new(Session { name: input.name.unwrap_or_else(|| "shell".into()), agent_id: input.agent_id, terminal });
    let described = describe(&id, &session);
    app.sessions.lock().unwrap().insert(id, session);
    Ok(Json(described))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionRef {
    session_id: String,
}

async fn delete_session(State(app): State<App>, Json(input): Json<SessionRef>) -> Result<Json<Value>, Failure> {
    let session = app.sessions.lock().unwrap().remove(&input.session_id).ok_or_else(|| failure(StatusCode::NOT_FOUND, "no such session"))?;
    session.terminal.kill();
    Ok(Json(json!({ "deleted": input.session_id })))
}

#[derive(Deserialize)]
struct TerminalQuery {
    id: String,
}

async fn terminal(State(app): State<App>, Query(query): Query<TerminalQuery>) -> Result<Json<Value>, Failure> {
    let session = app.session(&query.id)?;
    let mut reply = describe(&query.id, &session);
    reply["screen"] = json!(session.terminal.screen_text());
    Ok(Json(reply))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerminalInput {
    to_session_id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    keys: Vec<String>,
    submit: Option<bool>,
}

async fn terminal_input(State(app): State<App>, Json(input): Json<TerminalInput>) -> Result<Json<Value>, Failure> {
    let session = app.session(&input.to_session_id)?;
    let mut bytes = input.text.into_bytes();
    if !bytes.is_empty() && input.submit.unwrap_or(true) {
        bytes.push(b'\r');
    }
    bytes.extend(keys_to_bytes(&input.keys).map_err(|error| failure(StatusCode::BAD_REQUEST, error))?);
    session.terminal.write(&bytes).map_err(|error| failure(StatusCode::CONFLICT, error))?;
    Ok(Json(json!({ "typed": true })))
}

fn router(app: App) -> Router {
    Router::new()
        .route("/v1", get(index))
        .route("/v1/agents", get(agents))
        .route("/v1/sessions", post(create_session))
        .route("/v1/sessions/delete", post(delete_session))
        .route("/v1/terminal", get(terminal))
        .route("/v1/terminal/input", post(terminal_input))
        .layer(middleware::from_fn_with_state(app.clone(), authorize))
        .with_state(app)
}

#[tokio::main]
async fn main() {
    let token = env::var("DOCKD_TOKEN").expect("set DOCKD_TOKEN to the API token");
    let address = env::var("DOCKD_ADDR").unwrap_or_else(|_| "127.0.0.1:8870".into());
    let listener = tokio::net::TcpListener::bind(&address).await.expect("the dockd address is taken");
    println!("dockd listening on http://{address}");
    axum::serve(listener, router(App::new(&token))).await.expect("server");
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use std::time::{Duration, Instant};
    use tower::ServiceExt;

    async fn call(app: &App, method: &str, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(if body.is_null() { Body::empty() } else { Body::from(body.to_string()) })
            .unwrap();
        let response = router(app.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn a_shell_session_runs_typed_commands_over_the_api() {
        let app = App::new("secret");
        assert_eq!(call(&app, "GET", "/v1/agents", "wrong", Value::Null).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&app, "POST", "/v1/sessions", "secret", json!({ "agentId": "claude" })).await.0, StatusCode::BAD_REQUEST);

        let (status, created) = call(&app, "POST", "/v1/sessions", "secret", json!({ "agentId": "shell", "name": "test shell" })).await;
        assert_eq!(status, StatusCode::OK);
        let id = created["sessionId"].as_str().unwrap().to_owned();
        let (_, listed) = call(&app, "GET", "/v1/agents", "secret", Value::Null).await;
        assert_eq!(listed[0]["name"], "test shell");
        assert_eq!(listed[0]["live"], true);

        let (status, _) = call(&app, "POST", "/v1/terminal/input", "secret", json!({ "toSessionId": id, "text": "echo dock-api-works", "submit": false })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(call(&app, "POST", "/v1/terminal/input", "secret", json!({ "toSessionId": id, "keys": ["enter"] })).await.0, StatusCode::OK);
        assert_eq!(call(&app, "POST", "/v1/terminal/input", "secret", json!({ "toSessionId": id, "keys": ["nope"] })).await.0, StatusCode::BAD_REQUEST);
        let started = Instant::now();
        let mut screen = String::new();
        while started.elapsed() < Duration::from_secs(20) && screen.matches("dock-api-works").count() < 2 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            screen = call(&app, "GET", &format!("/v1/terminal?id={id}"), "secret", Value::Null).await.1["screen"].as_str().unwrap_or("").to_owned();
        }
        assert!(screen.matches("dock-api-works").count() >= 2, "screen: {screen:?}");

        assert_eq!(call(&app, "POST", "/v1/sessions/delete", "secret", json!({ "sessionId": id })).await.0, StatusCode::OK);
        assert_eq!(call(&app, "GET", &format!("/v1/terminal?id={id}"), "secret", Value::Null).await.0, StatusCode::NOT_FOUND);
    }
}
