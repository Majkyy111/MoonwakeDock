use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, Request, State,
    },
    http::{header::AUTHORIZATION, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use dock_agents::{detect_tools, prepare_launch, read_usage, record_turn, usage_hook, LaunchInput, Tool, TURN_HOOK_ARG, USAGE_HOOK_ARG};
use dock_term::{keys_to_bytes, needs_user, read_history_tail, Terminal};

mod delivery;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

const APP_NAME: &str = "MoonwakeDock";
const BUSY_SECONDS: f64 = 4.0;
const DEFAULT_WAIT_SECONDS: u64 = 120;
const SYSTEM_PROMPT_LIMIT: usize = 24_000;
const HISTORY_CAP_BYTES: u64 = 4 << 20;
const ATTACH_HISTORY_BYTES: usize = 256 << 10;
const FIRST_NAMES: [&str; 16] = ["Avery", "Caleb", "Elias", "Ivy", "Leo", "Maya", "Nora", "Owen", "Ruby", "Theo", "Vera", "Zoe", "Felix", "Lily", "Finn", "Aria"];
const LAST_NAMES: [&str; 16] = ["Hayes", "Taylor", "Morris", "Harris", "Miller", "Hill", "Clark", "Walker", "Lane", "Baker", "James", "Young", "Gray", "Foster", "Kelly", "Bennett"];
const ENDPOINTS: [&str; 17] = [
    "POST /v1/prompt {toSessionId?, text, mode?: now|when-idle|inbox, sendAt?: unix seconds}",
    "GET /v1/prompts (what you sent, with states)",
    "POST /v1/messages {toSessionId, text, mode?}",
    "GET /v1/messages (your inbox; marks it read)",
    "GET /v1",
    "GET /v1/me",
    "GET /v1/agents",
    "GET /v1/launch-options",
    "GET /v1/workspaces",
    "POST /v1/workspaces {name, folder}",
    "POST /v1/sessions {agentId, workspaceId?, name?, task?, model?, systemPrompt?, systemPromptFile?}",
    "POST /v1/sessions/delete {sessionId}",
    "GET /v1/terminals?lines=8",
    "GET /v1/terminal?id=ID&lines=N (no id: your own)",
    "GET /v1/terminal/wait?id=ID&timeout=120",
    "POST /v1/terminal/input {toSessionId?, text?, keys?, submit?}",
    "GET /v1/terminal/ws?id=ID&token=TOKEN (WebSocket: screen snapshot, then live bytes; send bytes to type, {\"cols\",\"rows\"} to resize)",
];

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Workspace {
    id: String,
    name: String,
    folder: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionRecord {
    id: String,
    name: String,
    agent_id: String,
    workspace_id: String,
    working_folder: PathBuf,
    token: String,
    created_at: u64,
    ended_at: Option<u64>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    workspaces: Vec<Workspace>,
    sessions: Vec<SessionRecord>,
}

#[derive(Clone)]
struct Caller(Option<String>);

#[derive(Clone)]
struct App {
    admin_token: Arc<str>,
    api_url: Arc<str>,
    data_dir: Arc<Path>,
    tools: Arc<Vec<Tool>>,
    stored: Arc<Mutex<Stored>>,
    terminals: Arc<Mutex<BTreeMap<String, Arc<Terminal>>>>,
    queue: Arc<Mutex<dock_queue::Queue>>,
}

type Failure = (StatusCode, Json<Value>);
type Reply = Result<Json<Value>, Failure>;

fn failure(status: StatusCode, message: impl ToString) -> Failure {
    (status, Json(json!({ "error": message.to_string() })))
}

fn broken(error: impl ToString) -> Failure {
    failure(StatusCode::INTERNAL_SERVER_ERROR, error)
}

fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn human_name(id: &str) -> String {
    let bytes = id.as_bytes();
    format!("{} {}", FIRST_NAMES[bytes[0] as usize % FIRST_NAMES.len()], LAST_NAMES[bytes[1] as usize % LAST_NAMES.len()])
}

impl App {
    fn open(admin_token: &str, api_url: &str, data_dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(data_dir.join("terminals"))?;
        let mut stored: Stored = fs::read(data_dir.join("state.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        for session in stored.sessions.iter_mut().filter(|session| session.ended_at.is_none()) {
            session.ended_at = Some(now());
        }
        let app = Self {
            admin_token: admin_token.into(),
            api_url: api_url.into(),
            data_dir: data_dir.into(),
            tools: Arc::new(detect_tools()),
            stored: Arc::new(Mutex::new(stored)),
            terminals: Arc::default(),
            queue: Arc::new(Mutex::new(fs::read(data_dir.join("queue.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default())),
        };
        app.save(&app.stored.lock().unwrap())?;
        Ok(app)
    }

    fn history_file(&self, id: &str) -> PathBuf {
        self.data_dir.join("terminals").join(format!("{id}.log"))
    }

    fn save_queue(&self) -> io::Result<()> {
        let pending = self.data_dir.join("queue.tmp");
        fs::write(&pending, serde_json::to_vec(&*self.queue.lock().unwrap())?)?;
        fs::rename(pending, self.data_dir.join("queue.json"))
    }

    fn save(&self, stored: &Stored) -> io::Result<()> {
        let pending = self.data_dir.join("state.tmp");
        fs::write(&pending, serde_json::to_vec_pretty(stored)?)?;
        fs::rename(pending, self.data_dir.join("state.json"))
    }

    fn record(&self, id: &str) -> Result<SessionRecord, Failure> {
        let stored = self.stored.lock().unwrap();
        stored.sessions.iter().find(|session| session.id == id).cloned().ok_or_else(|| failure(StatusCode::NOT_FOUND, "no such session"))
    }

    fn terminal(&self, id: &str) -> Result<Arc<Terminal>, Failure> {
        self.terminals.lock().unwrap().get(id).cloned().ok_or_else(|| failure(StatusCode::CONFLICT, "that session is not running"))
    }

    fn target(&self, caller: &Caller, asked: Option<String>) -> Result<String, Failure> {
        asked.or_else(|| caller.0.clone()).ok_or_else(|| failure(StatusCode::BAD_REQUEST, "name a session id"))
    }

    fn describe(&self, session: &SessionRecord, stored: &Stored) -> Value {
        let workspace = stored.workspaces.iter().find(|workspace| workspace.id == session.workspace_id);
        let terminal = self.terminals.lock().unwrap().get(&session.id).cloned();
        let running = terminal.as_ref().filter(|terminal| terminal.exit_code().is_none());
        let idle = running.map(|terminal| terminal.seconds_since_output());
        json!({
            "app": APP_NAME,
            "sessionId": session.id,
            "name": session.name,
            "agentId": session.agent_id,
            "model": session.model,
            "workspaceId": session.workspace_id,
            "workspaceName": workspace.map(|workspace| &workspace.name),
            "workspaceFolder": workspace.map(|workspace| &workspace.folder),
            "workingFolder": session.working_folder,
            "live": running.is_some(),
            "status": if idle.is_some_and(|idle| idle < BUSY_SECONDS) { "working" } else { "waiting" },
            "secondsSinceOutput": idle,
            "needsUser": running.is_some_and(|terminal| needs_user(&terminal.screen_text())),
            "conversationTitle": running.and_then(|terminal| terminal.title()),
            "createdAt": session.created_at,
            "endedAt": session.ended_at,
            "usage": read_usage(&self.data_dir.join("usage").join(format!("{}.json", session.id))),
        })
    }

    fn mark_ended(&self) {
        let ended: Vec<String> = self.terminals.lock().unwrap().iter().filter(|(_, terminal)| terminal.exit_code().is_some()).map(|(id, _)| id.clone()).collect();
        if ended.is_empty() {
            return;
        }
        let mut stored = self.stored.lock().unwrap();
        for session in stored.sessions.iter_mut().filter(|session| ended.contains(&session.id) && session.ended_at.is_none()) {
            session.ended_at = Some(now());
        }
        let _ = self.save(&stored);
        self.terminals.lock().unwrap().retain(|id, _| !ended.contains(id));
    }
}

async fn authorize(State(app): State<App>, mut request: Request, next: Next) -> Response {
    let header = request.headers().get(AUTHORIZATION).and_then(|value| value.to_str().ok()).and_then(|value| value.strip_prefix("Bearer "));
    let query = request.uri().query().and_then(|query| query.split('&').find_map(|pair| pair.strip_prefix("token=")));
    let sent = header.or(query).unwrap_or("").to_owned();
    let sent = sent.as_str();
    let caller = if sent == &*app.admin_token {
        Some(Caller(None))
    } else {
        let stored = app.stored.lock().unwrap();
        stored.sessions.iter().find(|session| !sent.is_empty() && session.token == sent && session.ended_at.is_none()).map(|session| Caller(Some(session.id.clone())))
    };
    match caller {
        Some(caller) => {
            request.extensions_mut().insert(caller);
            next.run(request).await
        }
        None => failure(StatusCode::UNAUTHORIZED, "missing or wrong bearer token").into_response(),
    }
}

async fn index() -> Json<Value> {
    Json(json!({ "app": APP_NAME, "endpoints": ENDPOINTS }))
}

async fn me(State(app): State<App>, Extension(caller): Extension<Caller>) -> Reply {
    match caller.0 {
        Some(id) => Ok(Json(app.describe(&app.record(&id)?, &app.stored.lock().unwrap()))),
        None => Ok(Json(json!({ "app": APP_NAME, "owner": true }))),
    }
}

async fn agents(State(app): State<App>) -> Json<Value> {
    let stored = app.stored.lock().unwrap();
    Json(stored.sessions.iter().map(|session| app.describe(session, &stored)).collect())
}

async fn launch_options(State(app): State<App>) -> Json<Value> {
    Json(app.tools.iter().map(|tool| json!({ "agentId": tool.id, "name": tool.name, "program": tool.program, "version": tool.version })).collect())
}

async fn workspaces(State(app): State<App>) -> Json<Value> {
    Json(json!(app.stored.lock().unwrap().workspaces))
}

#[derive(Deserialize)]
struct NewWorkspace {
    name: String,
    folder: PathBuf,
}

async fn create_workspace(State(app): State<App>, Json(input): Json<NewWorkspace>) -> Reply {
    if !input.folder.is_dir() {
        return Err(failure(StatusCode::BAD_REQUEST, "that folder does not exist"));
    }
    let workspace = Workspace { id: new_id(), name: input.name, folder: input.folder };
    let mut stored = app.stored.lock().unwrap();
    stored.workspaces.push(workspace.clone());
    app.save(&stored).map_err(broken)?;
    Ok(Json(json!(workspace)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewSession {
    agent_id: String,
    workspace_id: Option<String>,
    name: Option<String>,
    task: Option<String>,
    model: Option<String>,
    system_prompt: Option<String>,
    system_prompt_file: Option<PathBuf>,
}

fn extra_prompt(text: Option<String>, file: Option<PathBuf>) -> Result<Option<String>, Failure> {
    let from_file = file.map(|file| fs::read_to_string(&file).map_err(|error| failure(StatusCode::BAD_REQUEST, format!("{}: {error}", file.display())))).transpose()?;
    let prompt = [text, from_file].into_iter().flatten().map(|part| part.trim().to_owned()).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n");
    if prompt.len() > SYSTEM_PROMPT_LIMIT {
        return Err(failure(StatusCode::BAD_REQUEST, format!("the system prompt is {} bytes; the command line takes {SYSTEM_PROMPT_LIMIT}", prompt.len())));
    }
    Ok(Some(prompt).filter(|prompt| !prompt.is_empty()))
}

async fn create_session(State(app): State<App>, Json(input): Json<NewSession>) -> Reply {
    let model = input.model.map(|model| model.trim().to_owned()).filter(|model| !model.is_empty());
    let system_prompt = extra_prompt(input.system_prompt, input.system_prompt_file)?;
    let tool = app.tools.iter().find(|tool| tool.id == input.agent_id).ok_or_else(|| failure(StatusCode::BAD_REQUEST, format!("{} is not installed on this machine", input.agent_id)))?;
    let workspace = {
        let stored = app.stored.lock().unwrap();
        let found = match &input.workspace_id {
            Some(id) => stored.workspaces.iter().find(|workspace| workspace.id == *id),
            None => stored.workspaces.first(),
        };
        found.cloned().ok_or_else(|| failure(StatusCode::BAD_REQUEST, "create a workspace first (POST /v1/workspaces)"))?
    };
    let id = new_id();
    let record = SessionRecord {
        name: input.name.unwrap_or_else(|| human_name(&id)),
        agent_id: input.agent_id,
        workspace_id: workspace.id.clone(),
        working_folder: workspace.folder.clone(),
        token: new_id(),
        created_at: now(),
        ended_at: None,
        model: model.clone(),
        id,
    };
    let spec = prepare_launch(&LaunchInput {
        agent_id: record.agent_id.clone(),
        program: tool.program.clone(),
        session_id: record.id.clone(),
        session_name: record.name.clone(),
        workspace_id: workspace.id,
        workspace_name: workspace.name,
        workspace_folder: workspace.folder,
        resume: None,
        profile_dir: None,
        model,
        system_prompt,
        skill_dirs: Vec::new(),
        mcp_servers: serde_json::Map::new(),
        working_folder: record.working_folder.clone(),
        data_dir: app.data_dir.to_path_buf(),
        api_url: app.api_url.to_string(),
        api_token: record.token.clone(),
        cols: 120,
        rows: 40,
    })
    .map_err(|error| failure(StatusCode::BAD_REQUEST, error))?;
    let terminal = Terminal::spawn_recording(spec, &app.history_file(&record.id), HISTORY_CAP_BYTES).map_err(broken)?;
    if let Some(task) = &input.task {
        terminal.write(format!("{task}\r").as_bytes()).map_err(broken)?;
    }
    app.terminals.lock().unwrap().insert(record.id.clone(), Arc::new(terminal));
    let mut stored = app.stored.lock().unwrap();
    stored.sessions.push(record.clone());
    app.save(&stored).map_err(broken)?;
    Ok(Json(app.describe(&record, &stored)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionRef {
    session_id: String,
}

async fn delete_session(State(app): State<App>, Json(input): Json<SessionRef>) -> Reply {
    if let Some(terminal) = app.terminals.lock().unwrap().remove(&input.session_id) {
        terminal.kill();
    }
    let mut stored = app.stored.lock().unwrap();
    let before = stored.sessions.len();
    stored.sessions.retain(|session| session.id != input.session_id);
    if stored.sessions.len() == before {
        return Err(failure(StatusCode::NOT_FOUND, "no such session"));
    }
    app.save(&stored).map_err(broken)?;
    Ok(Json(json!({ "deleted": input.session_id })))
}

#[derive(Deserialize)]
struct TerminalQuery {
    id: Option<String>,
    lines: Option<usize>,
    timeout: Option<u64>,
}

fn screen(app: &App, id: &str, lines: Option<usize>) -> Reply {
    let record = app.record(id)?;
    let mut reply = app.describe(&record, &app.stored.lock().unwrap());
    let terminal = app.terminals.lock().unwrap().get(id).cloned();
    reply["connection"] = json!(if terminal.is_some() { "running" } else { "stopped" });
    reply["screen"] = json!(terminal.map(|terminal| lines.map_or_else(|| terminal.screen_text(), |lines| terminal.scrollback_text(lines))));
    Ok(Json(reply))
}

async fn terminal(State(app): State<App>, Extension(caller): Extension<Caller>, Query(query): Query<TerminalQuery>) -> Reply {
    screen(&app, &app.target(&caller, query.id)?, query.lines)
}

async fn terminal_wait(State(app): State<App>, Extension(caller): Extension<Caller>, Query(query): Query<TerminalQuery>) -> Reply {
    let id = app.target(&caller, query.id)?;
    let terminal = app.terminal(&id)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(query.timeout.unwrap_or(DEFAULT_WAIT_SECONDS));
    while tokio::time::Instant::now() < deadline && terminal.exit_code().is_none() && terminal.seconds_since_output() < BUSY_SECONDS {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    screen(&app, &id, query.lines)
}

async fn terminals(State(app): State<App>, Query(query): Query<TerminalQuery>) -> Json<Value> {
    let ids: Vec<String> = app.stored.lock().unwrap().sessions.iter().map(|session| session.id.clone()).collect();
    Json(ids.iter().filter_map(|id| screen(&app, id, Some(query.lines.unwrap_or(8))).ok().map(|reply| reply.0)).collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerminalInput {
    to_session_id: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    keys: Vec<String>,
    submit: Option<bool>,
}

async fn terminal_input(State(app): State<App>, Extension(caller): Extension<Caller>, Json(input): Json<TerminalInput>) -> Reply {
    let terminal = app.terminal(&app.target(&caller, input.to_session_id)?)?;
    let mut bytes = input.text.into_bytes();
    if !bytes.is_empty() && input.submit.unwrap_or(true) {
        bytes.push(b'\r');
    }
    bytes.extend(keys_to_bytes(&input.keys).map_err(|error| failure(StatusCode::BAD_REQUEST, error))?);
    terminal.write(&bytes).map_err(|error| failure(StatusCode::CONFLICT, error))?;
    Ok(Json(json!({ "typed": true })))
}

#[derive(Deserialize)]
struct Resize {
    cols: u16,
    rows: u16,
}

async fn terminal_ws(State(app): State<App>, Extension(caller): Extension<Caller>, Query(query): Query<TerminalQuery>, upgrade: WebSocketUpgrade) -> Result<Response, Failure> {
    let id = app.target(&caller, query.id)?;
    let terminal = app.terminal(&id)?;
    let history = read_history_tail(&app.history_file(&id), ATTACH_HISTORY_BYTES).unwrap_or_default();
    Ok(upgrade.on_upgrade(move |socket| attach(socket, terminal, history)))
}

async fn attach(mut socket: WebSocket, terminal: Arc<Terminal>, history: Vec<u8>) {
    let mut live = terminal.subscribe();
    for bytes in [history, terminal.snapshot_formatted()] {
        if socket.send(Message::Binary(bytes.into())).await.is_err() {
            return;
        }
    }
    loop {
        tokio::select! {
            output = live.recv() => match output {
                Ok(bytes) => if socket.send(Message::Binary(bytes)).await.is_err() { return },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => if socket.send(Message::Binary(terminal.snapshot_formatted().into())).await.is_err() { return },
                Err(_) => return,
            },
            input = socket.recv() => match input {
                Some(Ok(Message::Binary(bytes))) => if terminal.write(&bytes).is_err() { return },
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<Resize>(&text) {
                    Ok(size) => { let _ = terminal.resize(size.cols, size.rows); }
                    Err(_) => if terminal.write(text.as_bytes()).is_err() { return },
                },
                Some(Ok(_)) => {}
                _ => return,
            },
        }
    }
}

fn router(app: App) -> Router {
    Router::new()
        .route("/v1", get(index))
        .route("/v1/me", get(me))
        .route("/v1/agents", get(agents))
        .route("/v1/launch-options", get(launch_options))
        .route("/v1/workspaces", get(workspaces).post(create_workspace))
        .route("/v1/sessions", post(create_session))
        .route("/v1/sessions/delete", post(delete_session))
        .route("/v1/terminals", get(terminals))
        .route("/v1/terminal", get(terminal))
        .route("/v1/terminal/wait", get(terminal_wait))
        .route("/v1/terminal/input", post(terminal_input))
        .route("/v1/terminal/ws", get(terminal_ws))
        .route("/v1/prompt", post(delivery::prompt))
        .route("/v1/prompts", get(delivery::sent))
        .route("/v1/messages", get(delivery::inbox).post(delivery::message))
        .layer(middleware::from_fn_with_state(app.clone(), authorize))
        .route("/", get(|| async { axum::response::Html(include_str!("index.html")) }))
        .with_state(app)
}

fn data_home() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA"))
    } else {
        env::var_os("XDG_DATA_HOME").map_or_else(|| PathBuf::from(env::var_os("HOME").expect("HOME")).join(".local/share"), PathBuf::from)
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some(USAGE_HOOK_ARG) => {
            let _ = usage_hook(io::stdin(), io::stdout(), |key| env::var(key).ok());
            return;
        }
        Some(TURN_HOOK_ARG) => {
            if let (Some(kind), Some(file)) = (args.get(2), env::var_os("HARBOR_TURN_FILE")) {
                let _ = record_turn(kind, Path::new(&file));
            }
            return;
        }
        _ => {}
    }
    serve();
}

#[tokio::main]
async fn serve() {
    let token = env::var("DOCKD_TOKEN").expect("set DOCKD_TOKEN to the owner's API token");
    let address = env::var("DOCKD_ADDR").unwrap_or_else(|_| "127.0.0.1:8870".into());
    let data_dir = env::var_os("DOCKD_DATA").map_or_else(|| data_home().join(APP_NAME), PathBuf::from);
    let app = App::open(&token, &format!("http://{address}"), &data_dir).expect("the data folder");
    let listener = tokio::net::TcpListener::bind(&address).await.expect("the dockd address is taken");
    println!("dockd listening on http://{address}, data in {}", data_dir.display());
    tokio::spawn({
        let app = app.clone();
        async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                app.mark_ended();
            }
        }
    });
    tokio::spawn(delivery::run(app.clone()));
    axum::serve(listener, router(app)).await.expect("server");
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use std::time::Instant;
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

    async fn screen_with(app: &App, path: &str, token: &str, wanted: &str, times: usize) -> String {
        let started = Instant::now();
        let mut screen = String::new();
        while started.elapsed() < Duration::from_secs(30) && screen.matches(wanted).count() < times {
            tokio::time::sleep(Duration::from_millis(100)).await;
            screen = call(app, "GET", path, token, Value::Null).await.1["screen"].as_str().unwrap_or("").to_owned();
        }
        screen
    }

    #[tokio::test]
    async fn a_session_is_launched_identified_driven_and_remembered() {
        let data = tempfile::tempdir().unwrap();
        let app = App::open("owner", "http://127.0.0.1:1", data.path()).unwrap();
        assert_eq!(call(&app, "GET", "/v1/agents", "wrong", Value::Null).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&app, "GET", "/v1/me", "owner", Value::Null).await.1["owner"], true);
        assert_eq!(call(&app, "GET", "/", "", Value::Null).await.0, StatusCode::OK);
        assert_eq!(call(&app, "POST", "/v1/sessions", "owner", json!({ "agentId": "shell" })).await.0, StatusCode::BAD_REQUEST);

        let (status, workspace) = call(&app, "POST", "/v1/workspaces", "owner", json!({ "name": "Test space", "folder": data.path() })).await;
        assert_eq!(status, StatusCode::OK);
        let prompt_file = data.path().join("role.md");
        fs::write(&prompt_file, "From the file.\n").unwrap();
        assert_eq!(extra_prompt(Some(" Typed. ".into()), Some(prompt_file.clone())).unwrap().as_deref(), Some("Typed.\n\nFrom the file."));
        assert_eq!(extra_prompt(Some("  ".into()), None).unwrap(), None);
        assert!(extra_prompt(Some("x".repeat(SYSTEM_PROMPT_LIMIT + 1)), None).is_err());
        assert!(extra_prompt(None, Some(data.path().join("missing.md"))).is_err());
        assert_eq!(call(&app, "POST", "/v1/sessions", "owner", json!({ "agentId": "shell", "systemPromptFile": prompt_file })).await.0, StatusCode::BAD_REQUEST);
        let (status, created) = call(&app, "POST", "/v1/sessions", "owner", json!({ "agentId": "shell", "workspaceId": workspace["id"], "name": "Dock Tester", "model": " " })).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        assert_eq!(created["model"], Value::Null);
        let id = created["sessionId"].as_str().unwrap().to_owned();
        assert_eq!(created["workspaceName"], "Test space");
        assert_eq!(created["live"], true);

        let token = app.record(&id).unwrap().token;
        let (_, mine) = call(&app, "GET", "/v1/me", &token, Value::Null).await;
        assert_eq!(mine["sessionId"], id.as_str());
        assert_eq!(mine["name"], "Dock Tester");

        let echo = if cfg!(windows) { "echo \"name=$env:HARBOR_SESSION_NAME\"" } else { "echo \"name=$HARBOR_SESSION_NAME\"" };
        assert_eq!(call(&app, "POST", "/v1/terminal/input", &token, json!({ "text": echo, "submit": false })).await.0, StatusCode::OK);
        assert_eq!(call(&app, "POST", "/v1/terminal/input", "owner", json!({ "toSessionId": id, "keys": ["enter"] })).await.0, StatusCode::OK);
        assert_eq!(call(&app, "POST", "/v1/terminal/input", "owner", json!({ "toSessionId": id, "keys": ["nope"] })).await.0, StatusCode::BAD_REQUEST);
        let screen = screen_with(&app, "/v1/terminal?lines=50", &token, "name=Dock Tester", 1).await;
        assert!(screen.contains("name=Dock Tester"), "screen: {screen:?}");

        let (_, waited) = call(&app, "GET", &format!("/v1/terminal/wait?id={id}&timeout=20"), "owner", Value::Null).await;
        assert_eq!(waited["status"], "waiting");
        let (_, all) = call(&app, "GET", "/v1/terminals?lines=3", "owner", Value::Null).await;
        assert_eq!(all[0]["connection"], "running");

        tokio::spawn(delivery::run(app.clone()));
        let (status, queued) = call(&app, "POST", "/v1/prompt", "owner", json!({ "toSessionId": id, "text": "echo queued-prompt-ok" })).await;
        assert_eq!((status, queued["state"].as_str()), (StatusCode::OK, Some("waiting")));
        let screen = screen_with(&app, "/v1/terminal?lines=80", &token, "Prompt from agent the owner", 1).await;
        assert!(screen.contains("Prompt from agent the owner") && screen.contains("queued-prompt-ok"), "screen: {screen:?}");
        let (_, sent) = call(&app, "GET", "/v1/prompts", "owner", Value::Null).await;
        assert_eq!(sent[0]["state"], "Delivered", "{sent}");
        assert_eq!(call(&app, "POST", "/v1/messages", "owner", json!({ "toSessionId": id, "text": "note for later", "mode": "inbox" })).await.0, StatusCode::OK);
        let (_, inbox) = call(&app, "GET", "/v1/messages", &token, Value::Null).await;
        assert_eq!(inbox[0]["text"], "note for later");
        assert_eq!(call(&app, "GET", "/v1/messages", &token, Value::Null).await.1, json!([]));
        assert_eq!(call(&app, "POST", "/v1/prompt", "owner", json!({ "toSessionId": id, "text": "x", "mode": "sideways" })).await.0, StatusCode::BAD_REQUEST);

        let reopened = App::open("owner", "http://127.0.0.1:1", data.path()).unwrap();
        let (_, remembered) = call(&reopened, "GET", "/v1/agents", "owner", Value::Null).await;
        assert_eq!(remembered[0]["name"], "Dock Tester");
        assert_eq!(remembered[0]["live"], false);
        assert!(remembered[0]["endedAt"].is_u64());
        assert_eq!(call(&reopened, "GET", "/v1/me", &token, Value::Null).await.0, StatusCode::UNAUTHORIZED);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn({
            let app = app.clone();
            async move { axum::serve(listener, router(app)).await.unwrap() }
        });
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as Wire;
        assert!(tokio_tungstenite::connect_async(format!("ws://{address}/v1/terminal/ws?id={id}&token=wrong")).await.is_err());
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/v1/terminal/ws?id={id}&token={token}")).await.unwrap();
        let snapshot = socket.next().await.unwrap().unwrap().into_data();
        assert!(String::from_utf8_lossy(&snapshot).contains("name=Dock Tester"));
        socket.send(Wire::Text("{\"cols\":100,\"rows\":30}".into())).await.unwrap();
        socket.send(Wire::Binary("echo ws-is-live\r".into())).await.unwrap();
        let mut seen = String::new();
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(20) && seen.matches("ws-is-live").count() < 2 {
            if let Ok(Some(Ok(message))) = tokio::time::timeout(Duration::from_secs(5), socket.next()).await {
                seen.push_str(&String::from_utf8_lossy(&message.into_data()));
            }
        }
        assert!(seen.matches("ws-is-live").count() >= 2, "stream: {seen:?}");

        assert_eq!(call(&app, "POST", "/v1/sessions/delete", "owner", json!({ "sessionId": id })).await.0, StatusCode::OK);
        assert_eq!(call(&app, "GET", &format!("/v1/terminal?id={id}"), "owner", Value::Null).await.0, StatusCode::NOT_FOUND);
    }
}
