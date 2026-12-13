#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, Query, Request, State,
    },
    http::{
        header::{AUTHORIZATION, CONTENT_TYPE},
        HeaderMap, StatusCode,
    },
    middleware::{self, Next},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Extension, Json, Router,
};
use dock_agents::{detect_tools, prepare_launch, read_turn, read_usage, presence::Presence, secret::{protect, unprotect}, Provider, tokens::{short, TokenCount, Totals}, turn_hook, usage_hook, LaunchInput, Tool, Usage, TURN_HOOK_ARG, USAGE_HOOK_ARG};
use dock_term::{keys_to_bytes, needs_user, read_history_tail, Terminal};

mod delivery;
#[cfg(windows)]
mod install;
#[cfg(windows)]
mod lan;
#[cfg(windows)]
mod shell;
mod relay;
mod tls;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

const APP_NAME: &str = "MoonwakeDock";
const BUSY_SECONDS: f64 = 4.0;
const STALE_TURN_SECONDS: f64 = 30.0;
const OWNER_ONLY: [&str; 14] = ["/v1/machines/probe", "/v1/workspaces", "/v1/workspaces/rename", "/v1/workspaces/delete", "/v1/accounts", "/v1/accounts/rename", "/v1/accounts/delete", "/v1/skills", "/v1/mcp", "/v1/providers", "/v1/providers/delete", "/v1/machines", "/v1/settings", "/v1/pick-folder"];
const HISTORY_BYTES: usize = 4 << 20;
const LISTING_WAIT: Duration = Duration::from_secs(2);
const BROWSER_CHECK_TICKS: u64 = 30;
const TOKEN_TICKS: u64 = 15;
const PORT: u16 = 8870;
const BROWSER_IDLE: Duration = Duration::from_secs(900);
const MCP_IDLE: Duration = Duration::from_secs(90);
const DISCORD_APP: &str = "1576253755849048225";
const BEFORE_ENTER: Duration = Duration::from_millis(350);
const DEFAULT_WAIT_SECONDS: u64 = 120;
const SYSTEM_PROMPT_LIMIT: usize = 200_000;
const HISTORY_CAP_BYTES: u64 = 4 << 20;
const ATTACH_HISTORY_BYTES: usize = 256 << 10;
const PASTE_LIMIT: usize = 32 << 20;
const PASTE_KEEP: Duration = Duration::from_secs(86_400);
const FIRST_NAMES: [&str; 16] = ["Avery", "Caleb", "Elias", "Ivy", "Leo", "Maya", "Nora", "Owen", "Ruby", "Theo", "Vera", "Zoe", "Felix", "Lily", "Finn", "Aria"];
const LAST_NAMES: [&str; 16] = ["Hayes", "Taylor", "Morris", "Harris", "Miller", "Hill", "Clark", "Walker", "Lane", "Baker", "James", "Young", "Gray", "Foster", "Kelly", "Bennett"];
const ENDPOINTS: [&str; 28] = [
    "GET /v1/accounts, POST /v1/accounts {name, agentId: claude|codex, profileDir}",
    "GET /v1/skills, POST /v1/skills [skill folders]",
    "GET /v1/mcp (hub status; the owner also sees definitions), POST /v1/mcp {name: server definition}",
    "POST /mcp/NAME (one MCP JSON-RPC message; stdio servers start on the first real call and stop when idle)",
    "GET /v1/usage",
    "GET /v1/attention",
    "GET /v1/state",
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
    "POST /v1/sessions {agentId, workspaceId?, accountId?, name?, task?, model?, systemPrompt?, systemPromptFile?}",
    "POST /v1/sessions/delete {sessionId}",
    "GET /v1/terminals?lines=8",
    "GET /v1/terminal?id=ID&lines=N (no id: your own)",
    "GET /v1/terminal/wait?id=ID&timeout=120",
    "POST /v1/terminal/input {toSessionId?, text?, keys?, submit?}",
    "POST /v1/terminal/image?id=ID (body: image bytes; saved to a temp file on this machine, returns {path})",
    "GET /v1/browser (your workspace's browser: tabs, dialogs, downloads, ask), POST /v1/browser {action: navigate|snapshot|click|dblclick|hover|type|key|scroll|drag|mouse|select|check|upload|emulate|clear|evaluate|wait|tab|show|hide|dialog|ask|close, tabId?, newTab?, ...}; aim with ref (from a snapshot), selector, text or x and y",
    "POST /v1/browser {action: ask, reason, url?}: asks the owner to log in or solve something in the browser; end your turn and a message arrives when they click Done or Cancel",
    "GET /v1/browser/snapshot?maxChars=20000&max=400 (page text + elements with refs), GET /v1/browser/screenshot (PNG)",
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
struct StoredProvider {
    id: String,
    name: String,
    base_url: String,
    models: Vec<String>,
    key: Vec<u8>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    compact_window: Option<u64>,
}

impl StoredProvider {
    fn shown(&self) -> Value {
        json!({ "id": self.id, "name": self.name, "baseUrl": self.base_url, "models": self.models, "hasKey": !self.key.is_empty(), "effort": self.effort, "compactWindow": self.compact_window })
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Machine {
    #[serde(default = "new_id")]
    id: String,
    name: String,
    url: String,
    #[serde(default, skip_serializing)]
    token: String,
    #[serde(default)]
    fingerprint: Option<String>,
}

mod sealed_machines {
    use super::{protect, unprotect, Machine};
    use serde::{de::Error as _, ser::Error as _, Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Sealed {
        id: String,
        name: String,
        url: String,
        key: Vec<u8>,
        #[serde(default)]
        fingerprint: Option<String>,
    }

    pub fn serialize<S: Serializer>(machines: &[Machine], serializer: S) -> Result<S::Ok, S::Error> {
        let sealed: Result<Vec<Sealed>, _> = machines.iter().map(|machine| Ok(Sealed { id: machine.id.clone(), name: machine.name.clone(), url: machine.url.clone(), fingerprint: machine.fingerprint.clone(), key: protect(machine.token.as_bytes()).map_err(S::Error::custom)? })).collect();
        sealed?.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Machine>, D::Error> {
        Vec::<Sealed>::deserialize(deserializer)?.into_iter().map(|sealed| Ok(Machine { id: sealed.id, name: sealed.name, url: sealed.url, fingerprint: sealed.fingerprint, token: String::from_utf8(unprotect(&sealed.key).map_err(D::Error::custom)?).map_err(D::Error::custom)? })).collect()
    }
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
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    ended_reason: Option<String>,
    #[serde(default)]
    transcript: Option<PathBuf>,
    #[serde(default)]
    conversation_id: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    id: String,
    name: String,
    agent_id: String,
    profile_dir: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    workspaces: Vec<Workspace>,
    sessions: Vec<SessionRecord>,
    #[serde(default)]
    accounts: Vec<Account>,
    #[serde(default)]
    skill_dirs: Vec<PathBuf>,
    #[serde(default)]
    mcp_servers: serde_json::Map<String, Value>,
    #[serde(default)]
    discord_presence: bool,
    #[serde(default, with = "sealed_machines")]
    machines: Vec<Machine>,
    #[serde(default)]
    allow_lan: bool,
    #[serde(default)]
    providers: Vec<StoredProvider>,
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
    resuming: Arc<Mutex<BTreeSet<String>>>,
    queue: Arc<Mutex<dock_queue::Queue>>,
    hub: Arc<dock_mcp::Hub>,
    presence: Arc<Mutex<Option<Presence>>>,
    tokens: Arc<(Mutex<TokenCount>, Mutex<Totals>)>,
    browser: Arc<dock_browser::Browser>,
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
    fn open(admin_token: &str, api_url: &str, data_dir: &Path, resume: bool) -> io::Result<Self> {
        fs::create_dir_all(data_dir.join("terminals"))?;
        let stored: Stored = fs::read(data_dir.join("state.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        let app = Self {
            admin_token: admin_token.into(),
            api_url: api_url.into(),
            data_dir: data_dir.into(),
            tools: Arc::new(detect_tools()),
            stored: Arc::new(Mutex::new(stored)),
            terminals: Arc::default(),
            resuming: Arc::default(),
            hub: Arc::new(dock_mcp::Hub::new(data_dir.join("mcp-cache"), MCP_IDLE)),
            presence: Arc::default(),
            tokens: {
                let mut count = TokenCount::open(data_dir.join("tokens.json"));
                let totals = count.scan(&[]);
                Arc::new((Mutex::new(count), Mutex::new(totals)))
            },
            browser: Arc::new(dock_browser::Browser::new(Box::new(shell::BrowserHost))),
            queue: Arc::new(Mutex::new(fs::read(data_dir.join("queue.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default())),
        };
        app.hub.set_servers(app.stored.lock().unwrap().mcp_servers.clone());
        let open: Vec<SessionRecord> = app.stored.lock().unwrap().sessions.iter().filter(|session| session.ended_at.is_none()).cloned().collect();
        if !resume {
            for record in &open {
                app.give_up(&record.id, "not restarted: resume was switched off".into());
            }
            return Ok(app);
        }
        app.resuming.lock().unwrap().extend(open.iter().map(|record| record.id.clone()));
        for record in open {
            let app = app.clone();
            std::thread::spawn(move || {
                let launched = app.launch(&record, true);
                app.resuming.lock().unwrap().remove(&record.id);
                if let Err(problem) = launched {
                    app.give_up(&record.id, format!("could not restart: {}", problem.1["error"].as_str().unwrap_or_default()));
                }
            });
        }
        Ok(app)
    }

    fn give_up(&self, id: &str, why: String) {
        let mut stored = self.stored.lock().unwrap();
        if let Some(session) = stored.sessions.iter_mut().find(|session| session.id == id) {
            session.ended_at = Some(now());
            session.ended_reason = Some(why);
        }
        let _ = self.save(&stored);
    }

    fn launch(&self, record: &SessionRecord, resume: bool) -> Result<(), Failure> {
        let tool = self.tools.iter().find(|tool| tool.id == record.agent_id).ok_or_else(|| failure(StatusCode::BAD_REQUEST, format!("{} is not installed on this machine", record.agent_id)))?;
        let input = {
            let stored = self.stored.lock().unwrap();
            let workspace = stored.workspaces.iter().find(|workspace| workspace.id == record.workspace_id).ok_or_else(|| failure(StatusCode::BAD_REQUEST, "that workspace is gone"))?;
            let account = record.account_id.as_ref().map(|id| stored.accounts.iter().find(|account| account.id == *id && account.agent_id == record.agent_id).ok_or_else(|| failure(StatusCode::BAD_REQUEST, "no such account for this tool"))).transpose()?;
            let provider = record
                .provider_id
                .as_ref()
                .map(|id| {
                    let provider = stored.providers.iter().find(|provider| provider.id == *id).ok_or_else(|| failure(StatusCode::BAD_REQUEST, "that provider is gone"))?;
                    let key = unprotect(&provider.key).map_err(|_| failure(StatusCode::CONFLICT, "that provider's key cannot be read on this PC: enter it again"))?;
                    Ok(Provider { base_url: provider.base_url.clone(), api_key: String::from_utf8_lossy(&key).into_owned(), model: record.model.clone().or_else(|| provider.models.first().cloned()), small_model: provider.models.last().cloned(), effort: provider.effort.clone(), compact_window: provider.compact_window })
                })
                .transpose()?;
            let agent = record.agent_id != "shell";
            LaunchInput {
                provider,
                agent_id: record.agent_id.clone(),
                program: tool.program.clone(),
                session_id: record.id.clone(),
                session_name: record.name.clone(),
                workspace_id: workspace.id.clone(),
                workspace_name: workspace.name.clone(),
                workspace_folder: workspace.folder.clone(),
                working_folder: record.working_folder.clone(),
                resume: if resume {
                    record.conversation_id.clone().or_else(|| record.transcript.as_ref().filter(|file| file.is_file()).and_then(|file| Some(file.file_stem()?.to_str()?.to_owned())))
                } else {
                    None
                },
                profile_dir: account.map(|account| account.profile_dir.clone()),
                model: record.model.clone(),
                system_prompt: record.system_prompt.clone(),
                skill_dirs: if agent { stored.skill_dirs.clone() } else { Vec::new() },
                mcp_servers: if agent { self.session_servers(&stored.mcp_servers, &record.token) } else { serde_json::Map::new() },
                data_dir: self.data_dir.to_path_buf(),
                api_url: self.api_url.to_string(),
                api_token: record.token.clone(),
                cols: 120,
                rows: 40,
            }
        };
        let _ = fs::remove_file(self.turn_file(&record.id));
        let spec = prepare_launch(&input).map_err(|error| failure(StatusCode::BAD_REQUEST, error))?;
        let terminal = Terminal::spawn_recording(spec, &self.history_file(&record.id), HISTORY_CAP_BYTES).map_err(broken)?;
        self.terminals.lock().unwrap().insert(record.id.clone(), Arc::new(terminal));
        Ok(())
    }

    fn session_servers(&self, servers: &serde_json::Map<String, Value>, token: &str) -> serde_json::Map<String, Value> {
        let through_hub = |name: &String| json!({ "type": "http", "url": format!("{}/mcp/{name}", self.api_url), "headers": { "Authorization": format!("Bearer {token}") } });
        servers.iter().map(|(name, server)| (name.clone(), if server.get("command").is_some() { through_hub(name) } else { server.clone() })).collect()
    }

    fn turn_file(&self, id: &str) -> PathBuf {
        self.data_dir.join("turns").join(format!("{id}.json"))
    }

    fn turn_working(&self, id: &str, idle: f64) -> Option<bool> {
        read_turn(&self.turn_file(id)).map(|turn| turn.working).filter(|working| !working || idle < STALE_TURN_SECONDS)
    }

    fn usage(&self, id: &str) -> Option<Usage> {
        read_usage(&self.data_dir.join("usage").join(format!("{id}.json")))
    }

    fn history_file(&self, id: &str) -> PathBuf {
        self.data_dir.join("terminals").join(format!("{id}.log"))
    }

    fn forget_history(&self, id: &str) {
        let file = self.history_file(id);
        let _ = fs::remove_file(file.with_extension("log.1"));
        let _ = fs::remove_file(file);
    }

    fn count_tokens(&self) {
        let mut roots: Vec<PathBuf> = self.stored.lock().unwrap().accounts.iter().map(|account| account.profile_dir.clone()).collect();
        roots.extend(env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join(".claude")));
        roots.extend(fs::read_dir(self.data_dir.join("providers")).into_iter().flatten().flatten().map(|entry| entry.path()));
        roots.sort();
        roots.dedup();
        let mut transcripts = Vec::new();
        for root in roots {
            transcripts_under(&root.join("projects"), &mut transcripts, None);
        }
        if let Some(home) = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME")) {
            transcripts_under(&PathBuf::from(home).join(".gemini").join("antigravity-cli").join("brain"), &mut transcripts, Some("transcript.jsonl"));
        }
        let Ok(mut count) = self.tokens.0.try_lock() else { return };
        let totals = count.scan(&transcripts);
        *self.tokens.1.lock().unwrap() = totals;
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
        let working = idle.is_some_and(|idle| self.turn_working(&session.id, idle).unwrap_or(idle < BUSY_SECONDS));
        let usage = self.usage(&session.id);
        json!({
            "app": APP_NAME,
            "sessionId": session.id,
            "name": session.name,
            "agentId": session.agent_id,
            "model": usage.as_ref().and_then(|usage| usage.model.clone()).or_else(|| session.model.clone()),
            "accountId": session.account_id,
            "providerId": session.provider_id,
            "providerName": stored.providers.iter().find(|provider| Some(&provider.id) == session.provider_id.as_ref()).map(|provider| &provider.name),
            "accountName": stored.accounts.iter().find(|account| Some(&account.id) == session.account_id.as_ref()).map(|account| &account.name),
            "workspaceId": session.workspace_id,
            "workspaceName": workspace.map(|workspace| &workspace.name),
            "workspaceFolder": workspace.map(|workspace| &workspace.folder),
            "workingFolder": session.working_folder,
            "live": running.is_some(),
            "status": if running.is_none() && self.resuming.lock().unwrap().contains(&session.id) { "resuming" } else if working { "working" } else { "waiting" },
            "secondsSinceOutput": idle,
            "needsUser": running.is_some_and(|terminal| needs_user(&terminal.screen_text())),
            "conversationTitle": running.and_then(|terminal| terminal.title()),
            "createdAt": session.created_at,
            "endedAt": session.ended_at,
            "endedReason": session.ended_reason,
            "usage": usage,
        })
    }

    fn upkeep(&self) {
        let exits: Vec<(String, Option<i32>)> = self.terminals.lock().unwrap().iter().map(|(id, terminal)| (id.clone(), terminal.exit_code())).collect();
        let terminals: Vec<(String, bool)> = exits.iter().map(|(id, code)| (id.clone(), code.is_some())).collect();
        let mut stored = self.stored.lock().unwrap();
        let mut changed = false;
        for session in stored.sessions.iter_mut() {
            let Some((_, ended)) = terminals.iter().find(|(id, _)| *id == session.id) else { continue };
            if *ended && session.ended_at.is_none() {
                session.ended_at = Some(now());
                session.ended_reason = exits.iter().find(|(id, _)| *id == session.id).and_then(|(_, code)| *code).map(|code| format!("exited with code {code}"));
                changed = true;
            }
            if let Some(usage) = self.usage(&session.id) {
                let transcript = usage.transcript.map(PathBuf::from);
                if transcript.is_some() && transcript != session.transcript {
                    session.transcript = transcript;
                    changed = true;
                }
                if usage.conversation_id.is_some() && usage.conversation_id != session.conversation_id {
                    session.conversation_id = usage.conversation_id;
                    changed = true;
                }
            }
        }
        if changed {
            let _ = self.save(&stored);
        }
        let card = stored.discord_presence.then(|| {
            let live: Vec<Value> = stored.sessions.iter().map(|session| self.describe(session, &stored)).filter(|session| session["live"] == true).collect();
            let count = |status: &str| live.iter().filter(|session| session["status"] == status).count();
            let working = count("working");
            (format!("{working} agent{} working", if working == 1 { "" } else { "s" }), count("waiting"))
        });
        drop(stored);
        let mut presence = self.presence.lock().unwrap();
        match card {
            Some((details, waiting)) => {
                let Totals { today, total } = *self.tokens.1.lock().unwrap();
                presence.get_or_insert_with(|| Presence::start(DISCORD_APP, Some(("dock", APP_NAME)))).set(&details, &format!("{waiting} waiting · {} tokens · {} total", short(today), short(total)));
            }
            None => *presence = None,
        }
        drop(presence);
        for (id, _) in terminals.iter().filter(|(_, ended)| *ended) {
            self.hub.end_session(id);
        }
        self.terminals.lock().unwrap().retain(|id, _| !terminals.contains(&(id.clone(), true)));
    }
}

async fn authorize(State(app): State<App>, mut request: Request, next: Next) -> Response {
    let remote = request.extensions().get::<axum::extract::ConnectInfo<tls::Peer>>().map(|remote| remote.0 .0.ip().to_canonical());
    if remote.is_some_and(|remote| !lan::private(remote)) {
        return failure(StatusCode::FORBIDDEN, "MoonwakeDock only answers this PC and its own network").into_response();
    }
    let header = request.headers().get(AUTHORIZATION).and_then(|value| value.to_str().ok()).and_then(|value| value.strip_prefix("Bearer "));
    let query = request.uri().query().filter(|_| request.uri().path().ends_with("/v1/terminal/ws")).and_then(|query| query.split('&').find_map(|pair| pair.strip_prefix("token=")));
    let sent = header.or(query).unwrap_or("").to_owned();
    let sent = sent.as_str();
    let caller = if sent == &*app.admin_token {
        Some(Caller(None))
    } else if remote.is_none_or(|remote| remote.is_loopback()) {
        let stored = app.stored.lock().unwrap();
        stored.sessions.iter().find(|session| !sent.is_empty() && session.token == sent && session.ended_at.is_none()).map(|session| Caller(Some(session.id.clone())))
    } else {
        None
    };
    let owner_only = request.method() == axum::http::Method::POST && OWNER_ONLY.contains(&request.uri().path());
    match caller {
        Some(Caller(Some(_))) if owner_only => failure(StatusCode::FORBIDDEN, "only the owner changes that").into_response(),
        Some(caller) => {
            request.extensions_mut().insert(caller);
            next.run(request).await
        }
        None => failure(StatusCode::UNAUTHORIZED, "missing or wrong bearer token").into_response(),
    }
}

async fn index() -> Json<Value> {
    Json(json!({ "app": APP_NAME, "version": install::VERSION, "endpoints": ENDPOINTS }))
}

async fn me(State(app): State<App>, Extension(caller): Extension<Caller>) -> Reply {
    match caller.0 {
        Some(id) => Ok(Json(app.describe(&app.record(&id)?, &app.stored.lock().unwrap()))),
        None => Ok(Json(json!({ "app": APP_NAME, "owner": true }))),
    }
}

#[derive(Deserialize)]
struct AgentsQuery {
    machines: Option<String>,
}

async fn agents(State(app): State<App>, Query(query): Query<AgentsQuery>) -> Json<Value> {
    let (mut all, machines): (Vec<Value>, Vec<Machine>) = {
        let stored = app.stored.lock().unwrap();
        (stored.sessions.iter().map(|session| app.describe(session, &stored)).collect(), stored.machines.clone())
    };
    let asked = machines.iter().filter(|_| query.machines.is_some()).map(|machine| delivery::remote(machine, "GET", "/v1/agents", None, LISTING_WAIT));
    for (machine, answer) in machines.iter().zip(futures_util::future::join_all(asked).await) {
        if let Ok((200, Value::Array(theirs))) = answer {
            all.extend(theirs.into_iter().map(|mut session| {
                session["machine"] = json!(machine.name);
                session
            }));
        }
    }
    Json(json!(all))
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
struct Change {
    id: String,
    name: Option<String>,
}

fn named(name: Option<String>) -> Result<String, Failure> {
    name.map(|name| name.trim().to_owned()).filter(|name| !name.is_empty() && name.len() <= 80).ok_or_else(|| failure(StatusCode::BAD_REQUEST, "a name is 1 to 80 characters"))
}

async fn rename_workspace(State(app): State<App>, Json(input): Json<Change>) -> Reply {
    let name = named(input.name)?;
    let mut stored = app.stored.lock().unwrap();
    stored.workspaces.iter_mut().find(|workspace| workspace.id == input.id).ok_or_else(|| failure(StatusCode::NOT_FOUND, "no such workspace"))?.name = name;
    app.save(&stored).map_err(broken)?;
    Ok(Json(json!(stored.workspaces)))
}

async fn delete_workspace(State(app): State<App>, Json(input): Json<Change>) -> Reply {
    let mut stored = app.stored.lock().unwrap();
    if stored.sessions.iter().any(|session| session.workspace_id == input.id && session.ended_at.is_none()) {
        return Err(failure(StatusCode::CONFLICT, "end its running sessions first"));
    }
    let before = stored.workspaces.len();
    stored.workspaces.retain(|workspace| workspace.id != input.id);
    if stored.workspaces.len() == before {
        return Err(failure(StatusCode::NOT_FOUND, "no such workspace"));
    }
    let gone: Vec<String> = stored.sessions.iter().filter(|session| session.workspace_id == input.id).map(|session| session.id.clone()).collect();
    stored.sessions.retain(|session| session.workspace_id != input.id);
    app.save(&stored).map_err(broken)?;
    let _ = app.browser.command(&input.id, &json!({ "action": "close" }));
    for id in gone {
        app.forget_history(&id);
    }
    Ok(Json(json!(stored.workspaces)))
}

async fn rename_account(State(app): State<App>, Json(input): Json<Change>) -> Reply {
    let name = named(input.name)?;
    let mut stored = app.stored.lock().unwrap();
    stored.accounts.iter_mut().find(|account| account.id == input.id).ok_or_else(|| failure(StatusCode::NOT_FOUND, "no such account"))?.name = name;
    app.save(&stored).map_err(broken)?;
    Ok(Json(json!(stored.accounts)))
}

async fn history(State(app): State<App>, Extension(caller): Extension<Caller>, Query(query): Query<TerminalQuery>) -> Result<Response, Failure> {
    let id = app.target(&caller, query.id)?;
    app.record(&id)?;
    let bytes = read_history_tail(&app.history_file(&id), HISTORY_BYTES).map_err(broken)?;
    Ok(([(CONTENT_TYPE, "application/octet-stream")], bytes).into_response())
}

async fn paste_image(State(app): State<App>, Extension(caller): Extension<Caller>, Query(query): Query<TerminalQuery>, headers: HeaderMap, body: Bytes) -> Reply {
    app.record(&app.target(&caller, query.id)?)?;
    let folder = app.data_dir.join("pastes");
    fs::create_dir_all(&folder).map_err(broken)?;
    for old in fs::read_dir(&folder).map_err(broken)?.flatten() {
        if old.metadata().and_then(|meta| meta.modified()).is_ok_and(|time| time.elapsed().unwrap_or_default() > PASTE_KEEP) {
            let _ = fs::remove_file(old.path());
        }
    }
    let extension = match headers.get(CONTENT_TYPE).and_then(|kind| kind.to_str().ok()) {
        Some("image/jpeg") => "jpg",
        Some("image/gif") => "gif",
        Some("image/webp") => "webp",
        _ => "png",
    };
    let file = folder.join(format!("{}.{extension}", new_id()));
    fs::write(&file, &body).map_err(broken)?;
    Ok(Json(json!({ "path": file })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrowserQuery {
    workspace_id: Option<String>,
    max_chars: Option<u64>,
    max: Option<u64>,
}

fn browser_workspace(app: &App, caller: &Caller, asked: Option<&str>) -> Result<String, Failure> {
    let own = caller.0.as_ref().map(|id| app.record(id).map(|record| record.workspace_id)).transpose()?;
    let stored = app.stored.lock().unwrap();
    match (own, asked) {
        (Some(own), Some(asked)) if own != asked => Err(failure(StatusCode::FORBIDDEN, "that is another workspace's browser")),
        (Some(own), _) => Ok(own),
        (None, asked) => stored.workspaces.iter().find(|workspace| asked.is_none_or(|asked| workspace.id == asked)).map(|workspace| workspace.id.clone()).ok_or_else(|| failure(StatusCode::NOT_FOUND, "no such workspace")),
    }
}

async fn browse(app: &App, workspace: String, command: Value) -> Reply {
    let browser = app.browser.clone();
    let done = tokio::task::spawn_blocking(move || browser.command(&workspace, &command)).await.map_err(broken)?;
    done.map(Json).map_err(|error| failure(if error.contains("needs the app window") { StatusCode::CONFLICT } else { StatusCode::BAD_REQUEST }, error))
}

async fn browser_state(State(app): State<App>, Extension(caller): Extension<Caller>, Query(query): Query<BrowserQuery>) -> Reply {
    browse(&app, browser_workspace(&app, &caller, query.workspace_id.as_deref())?, json!({ "action": "state" })).await
}

async fn browser_command(State(app): State<App>, Extension(caller): Extension<Caller>, Query(query): Query<BrowserQuery>, Json(mut command): Json<Value>) -> Reply {
    let workspace = browser_workspace(&app, &caller, command["workspaceId"].as_str().or(query.workspace_id.as_deref()))?;
    let asking = command["action"] == "ask";
    if let (true, Some(id)) = (asking, &caller.0) {
        command["from"] = json!(id);
        command["fromName"] = json!(app.record(id)?.name);
        command["at"] = json!(now());
    }
    let answer = browse(&app, workspace, command).await?;
    let closed = &answer["closed"];
    if let (true, None, Some(from)) = (asking, &caller.0, closed["from"].as_str()) {
        let reason = closed["reason"].as_str().unwrap_or_default();
        let text = if answer["op"] == "done" { format!("[Browser] The owner finished your request in the workspace browser: {reason}. Carry on.") } else { format!("[Browser] The owner declined your browser request: {reason}.") };
        delivery::tell(&app, from.to_owned(), text)?;
    }
    Ok(answer)
}

async fn browser_snapshot(State(app): State<App>, Extension(caller): Extension<Caller>, Query(query): Query<BrowserQuery>) -> Reply {
    let workspace = browser_workspace(&app, &caller, query.workspace_id.as_deref())?;
    browse(&app, workspace, json!({ "action": "snapshot", "maxChars": query.max_chars, "max": query.max })).await
}

async fn browser_screenshot(State(app): State<App>, Extension(caller): Extension<Caller>, Query(query): Query<BrowserQuery>) -> Result<Response, Failure> {
    let workspace = browser_workspace(&app, &caller, query.workspace_id.as_deref())?;
    let browser = app.browser.clone();
    let image = tokio::task::spawn_blocking(move || browser.screenshot(&workspace)).await.map_err(broken)?.map_err(|error| failure(StatusCode::BAD_REQUEST, error))?;
    Ok(([(CONTENT_TYPE, "image/png")], image).into_response())
}

async fn pick_folder(State(app): State<App>, Extension(caller): Extension<Caller>) -> Reply {
    if caller.0.is_some() {
        return Err(failure(StatusCode::FORBIDDEN, "only the owner picks folders"));
    }
    let shell = app.tools.iter().find(|tool| tool.id == "shell").ok_or_else(|| failure(StatusCode::CONFLICT, "no shell on this machine"))?.program.clone();
    let script = "Add-Type -AssemblyName System.Windows.Forms; $owner = New-Object System.Windows.Forms.Form -Property @{ TopMost = $true; ShowInTaskbar = $false; Opacity = 0 }; $owner.Show(); $dialog = New-Object System.Windows.Forms.FolderBrowserDialog; if ($dialog.ShowDialog($owner) -eq 'OK') { [Console]::Out.Write($dialog.SelectedPath) }; $owner.Close()";
    let output = tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new(shell);
        command.args(["-NoProfile", "-STA", "-Command", script]).stdin(std::process::Stdio::null());
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
        command.output()
    })
    .await
    .map_err(broken)?
    .map_err(broken)?;
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(Json(json!({ "path": (!path.is_empty()).then_some(path) })))
}

async fn accounts(State(app): State<App>) -> Json<Value> {
    Json(json!(app.stored.lock().unwrap().accounts))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewAccount {
    name: String,
    agent_id: String,
    profile_dir: PathBuf,
}

async fn create_account(State(app): State<App>, Json(input): Json<NewAccount>) -> Reply {
    if !["claude", "codex"].contains(&input.agent_id.as_str()) {
        return Err(failure(StatusCode::BAD_REQUEST, "accounts exist for claude and codex"));
    }
    fs::create_dir_all(&input.profile_dir).map_err(|error| failure(StatusCode::BAD_REQUEST, error))?;
    let account = Account { id: new_id(), name: input.name, agent_id: input.agent_id, profile_dir: input.profile_dir };
    let mut stored = app.stored.lock().unwrap();
    stored.accounts.push(account.clone());
    app.save(&stored).map_err(broken)?;
    Ok(Json(json!(account)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderInput {
    id: Option<String>,
    name: String,
    base_url: String,
    #[serde(default)]
    models: Vec<String>,
    api_key: Option<String>,
    effort: Option<String>,
    compact_window: Option<u64>,
}

fn owner(caller: &Caller) -> Result<(), Failure> {
    if caller.0.is_some() {
        return Err(failure(StatusCode::FORBIDDEN, "only the owner manages providers"));
    }
    Ok(())
}

async fn providers(State(app): State<App>) -> Json<Value> {
    Json(app.stored.lock().unwrap().providers.iter().map(StoredProvider::shown).collect())
}

async fn set_provider(State(app): State<App>, Extension(caller): Extension<Caller>, Json(input): Json<ProviderInput>) -> Reply {
    owner(&caller)?;
    let models: Vec<String> = input.models.iter().map(|model| model.trim().to_owned()).filter(|model| !model.is_empty()).collect();
    if input.name.trim().is_empty() || !input.base_url.starts_with("http") || models.is_empty() {
        return Err(failure(StatusCode::BAD_REQUEST, "a provider needs a name, an http address and at least one model"));
    }
    let key = input.api_key.filter(|key| !key.trim().is_empty()).map(|key| protect(key.trim().as_bytes()).map_err(broken)).transpose()?;
    let mut stored = app.stored.lock().unwrap();
    let id = input.id.unwrap_or_else(new_id);
    let key = key.or_else(|| stored.providers.iter().find(|provider| provider.id == id).map(|provider| provider.key.clone())).ok_or_else(|| failure(StatusCode::BAD_REQUEST, "enter the provider's API key"))?;
    stored.providers.retain(|provider| provider.id != id);
    stored.providers.push(StoredProvider { id, name: input.name.trim().into(), base_url: input.base_url.trim().trim_end_matches('/').into(), models, key, effort: input.effort.filter(|effort| !effort.trim().is_empty()), compact_window: input.compact_window });
    app.save(&stored).map_err(broken)?;
    Ok(Json(stored.providers.iter().map(StoredProvider::shown).collect()))
}

async fn delete_provider(State(app): State<App>, Extension(caller): Extension<Caller>, Json(input): Json<Change>) -> Reply {
    owner(&caller)?;
    let mut stored = app.stored.lock().unwrap();
    stored.providers.retain(|provider| provider.id != input.id);
    app.save(&stored).map_err(broken)?;
    Ok(Json(stored.providers.iter().map(StoredProvider::shown).collect()))
}

async fn machines(State(app): State<App>, Extension(caller): Extension<Caller>) -> Reply {
    if caller.0.is_some() {
        return Err(failure(StatusCode::FORBIDDEN, "only the owner sees other machines"));
    }
    Ok(Json(json!(app.stored.lock().unwrap().machines)))
}

async fn set_machines(State(app): State<App>, Extension(caller): Extension<Caller>, Json(list): Json<Vec<Machine>>) -> Reply {
    if caller.0.is_some() {
        return Err(failure(StatusCode::FORBIDDEN, "only the owner sets other machines"));
    }
    let mut stored = app.stored.lock().unwrap();
    let list: Vec<Machine> = list.into_iter().map(|machine| Machine { token: if machine.token.is_empty() { stored.machines.iter().find(|known| known.id == machine.id).map(|known| known.token.clone()).unwrap_or_default() } else { machine.token.clone() }, ..machine }).collect();
    if let Some(bad) = list.iter().find(|machine| machine.name.trim().is_empty() || machine.token.is_empty() || tls::address(&machine.url).is_err()) {
        return Err(failure(StatusCode::BAD_REQUEST, format!("machine {:?} needs a name, its token and an address like https://192.168.1.4:8870", bad.name)));
    }
    stored.machines = list;
    app.save(&stored).map_err(broken)?;
    Ok(Json(json!(stored.machines)))
}

#[derive(Deserialize)]
struct Probe {
    url: String,
}

async fn probe_machine(Json(input): Json<Probe>) -> Reply {
    let seen = tls::probe(input.url.trim(), LISTING_WAIT).await.map_err(|error| failure(StatusCode::BAD_GATEWAY, format!("that PC cannot be reached: {error}")))?;
    Ok(Json(json!({ "fingerprint": seen })))
}

async fn cross_origin(request: Request, next: Next) -> Response {
    let mut response = if request.method() == axum::http::Method::OPTIONS { StatusCode::NO_CONTENT.into_response() } else { next.run(request).await };
    let headers = response.headers_mut();
    headers.insert("access-control-allow-origin", "*".parse().unwrap());
    headers.insert("access-control-allow-headers", "authorization, content-type".parse().unwrap());
    headers.insert("access-control-allow-methods", "GET, POST".parse().unwrap());
    response
}

async fn settings(State(app): State<App>, Extension(caller): Extension<Caller>, Json(input): Json<Value>) -> Reply {
    let mut stored = app.stored.lock().unwrap();
    if let Some(on) = input["discordPresence"].as_bool().filter(|_| caller.0.is_none()) {
        stored.discord_presence = on;
        app.save(&stored).map_err(broken)?;
    }
    if let Some(on) = input["startWithWindows"].as_bool().filter(|_| caller.0.is_none()) {
        install::set_autostart(on).map_err(broken)?;
    }
    if let Some(on) = input["allowLan"].as_bool().filter(|on| caller.0.is_none() && *on != stored.allow_lan) {
        lan::set_firewall_rule(&env::current_exe().map_err(broken)?, PORT, on).map_err(|error| failure(StatusCode::CONFLICT, format!("the firewall rule was not changed: {error}")))?;
        stored.allow_lan = on;
        app.save(&stored).map_err(broken)?;
    }
    Ok(Json(json!({ "discordPresence": stored.discord_presence, "startWithWindows": install::autostart(), "allowLan": stored.allow_lan, "version": install::VERSION, "fingerprint": tls::own_fingerprint() })))
}

async fn skills(State(app): State<App>) -> Json<Value> {
    Json(json!(app.stored.lock().unwrap().skill_dirs))
}

async fn set_skills(State(app): State<App>, Json(dirs): Json<Vec<PathBuf>>) -> Reply {
    if let Some(bad) = dirs.iter().find(|dir| !dir.join("SKILL.md").is_file()) {
        return Err(failure(StatusCode::BAD_REQUEST, format!("{} has no SKILL.md", bad.display())));
    }
    let mut stored = app.stored.lock().unwrap();
    stored.skill_dirs = dirs;
    app.save(&stored).map_err(broken)?;
    Ok(Json(json!(stored.skill_dirs)))
}

async fn mcp(State(app): State<App>, Extension(caller): Extension<Caller>) -> Json<Value> {
    let definitions = caller.0.is_none().then(|| app.stored.lock().unwrap().mcp_servers.clone());
    Json(json!({ "servers": app.hub.status(), "definitions": definitions }))
}

async fn set_mcp(State(app): State<App>, Json(servers): Json<serde_json::Map<String, Value>>) -> Reply {
    let mut stored = app.stored.lock().unwrap();
    stored.mcp_servers = servers;
    app.save(&stored).map_err(broken)?;
    app.hub.set_servers(stored.mcp_servers.clone());
    Ok(Json(json!({ "servers": app.hub.status() })))
}

async fn mcp_call(State(app): State<App>, Extension(caller): Extension<Caller>, axum::extract::Path(name): axum::extract::Path<String>, Json(request): Json<Value>) -> Response {
    if request.is_array() {
        return failure(StatusCode::BAD_REQUEST, "send one JSON-RPC message per request").into_response();
    }
    match app.hub.handle_for(&name, caller.0.as_deref().unwrap_or(""), request).await {
        Some(reply) => Json(reply).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn mcp_stream(State(app): State<App>, Extension(caller): Extension<Caller>, axum::extract::Path(name): axum::extract::Path<String>) -> Response {
    let Some(notifications) = app.hub.subscribe(&name, caller.0.as_deref().unwrap_or("")) else {
        return failure(StatusCode::NOT_FOUND, "no such MCP server").into_response();
    };
    let events = futures_util::stream::unfold(notifications, |mut notifications| async {
        let event = Event::default().event("message").data(notifications.recv().await?.to_string());
        Some((Ok::<_, std::convert::Infallible>(event), notifications))
    });
    Sse::new(events).keep_alive(KeepAlive::default()).into_response()
}

async fn usage(State(app): State<App>) -> Json<Value> {
    let Totals { today, total } = *app.tokens.1.lock().unwrap();
    let stored = app.stored.lock().unwrap();
    let sessions: Vec<Value> = stored
        .sessions
        .iter()
        .filter(|session| session.ended_at.is_none())
        .filter_map(|session| Some(json!({ "sessionId": session.id, "name": session.name, "accountId": session.account_id, "usage": app.usage(&session.id)? })))
        .collect();
    Json(json!({ "sessions": sessions, "tokens": { "today": today, "total": total } }))
}

async fn attention(State(app): State<App>) -> Json<Value> {
    let stored = app.stored.lock().unwrap();
    Json(stored.sessions.iter().map(|session| app.describe(session, &stored)).filter(|session| session["live"] == true && (session["needsUser"] == true || session["status"] == "waiting")).collect())
}

async fn state(State(app): State<App>) -> Json<Value> {
    let stored = app.stored.lock().unwrap();
    Json(json!({
        "workspaces": stored.workspaces,
        "accounts": stored.accounts,
        "skillDirs": stored.skill_dirs,
        "mcpServers": stored.mcp_servers.keys().collect::<Vec<_>>(),
        "sessions": stored.sessions.iter().map(|session| app.describe(session, &stored)).collect::<Vec<_>>(),
    }))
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
    account_id: Option<String>,
    provider_id: Option<String>,
}

fn extra_prompt(text: Option<String>, file: Option<PathBuf>) -> Result<Option<String>, Failure> {
    let from_file = file.map(|file| fs::read_to_string(&file).map_err(|error| failure(StatusCode::BAD_REQUEST, format!("{}: {error}", file.display())))).transpose()?;
    let prompt = [text, from_file].into_iter().flatten().map(|part| part.trim().to_owned()).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n");
    if prompt.len() > SYSTEM_PROMPT_LIMIT {
        return Err(failure(StatusCode::BAD_REQUEST, format!("the system prompt is {} bytes; the limit is {SYSTEM_PROMPT_LIMIT}", prompt.len())));
    }
    Ok(Some(prompt).filter(|prompt| !prompt.is_empty()))
}

async fn create_session(State(app): State<App>, Json(input): Json<NewSession>) -> Reply {
    let model = input.model.map(|model| model.trim().to_owned()).filter(|model| !model.is_empty());
    let system_prompt = extra_prompt(input.system_prompt, input.system_prompt_file)?;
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
        agent_id: input.agent_id.clone(),
        workspace_id: workspace.id,
        working_folder: workspace.folder,
        token: new_id(),
        created_at: now(),
        ended_at: None,
        ended_reason: None,
        model,
        system_prompt,
        account_id: input.account_id.filter(|_| input.provider_id.is_none()),
        provider_id: input.provider_id.filter(|_| input.agent_id == "claude"),
        transcript: None,
        conversation_id: None,
        id,
    };
    app.launch(&record, false)?;
    if let Some(task) = &input.task {
        type_line(&*app.terminal(&record.id)?, task).await.map_err(broken)?;
    }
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
    app.hub.end_session(&input.session_id);
    let mut stored = app.stored.lock().unwrap();
    let before = stored.sessions.len();
    stored.sessions.retain(|session| session.id != input.session_id);
    if stored.sessions.len() == before {
        return Err(failure(StatusCode::NOT_FOUND, "no such session"));
    }
    app.save(&stored).map_err(broken)?;
    app.forget_history(&input.session_id);
    Ok(Json(json!({ "deleted": input.session_id })))
}

async fn resume_session(State(app): State<App>, Json(input): Json<SessionRef>) -> Reply {
    let record = app.record(&input.session_id)?;
    if app.resuming.lock().unwrap().contains(&record.id) || app.terminals.lock().unwrap().get(&record.id).is_some_and(|terminal| terminal.exit_code().is_none()) {
        return Err(failure(StatusCode::CONFLICT, "that session is still running"));
    }
    app.launch(&record, true)?;
    let mut stored = app.stored.lock().unwrap();
    if let Some(session) = stored.sessions.iter_mut().find(|session| session.id == record.id) {
        session.ended_at = None;
        session.ended_reason = None;
    }
    app.save(&stored).map_err(broken)?;
    Ok(Json(app.describe(&record, &stored)))
}

async fn delete_account(State(app): State<App>, Json(input): Json<Change>) -> Reply {
    let mut stored = app.stored.lock().unwrap();
    let before = stored.accounts.len();
    stored.accounts.retain(|account| account.id != input.id);
    if stored.accounts.len() == before {
        return Err(failure(StatusCode::NOT_FOUND, "no such account"));
    }
    app.save(&stored).map_err(broken)?;
    Ok(Json(json!(stored.accounts)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rename {
    session_id: String,
    name: String,
}

async fn rename_session(State(app): State<App>, Json(input): Json<Rename>) -> Reply {
    let name = input.name.trim();
    if name.is_empty() || name.len() > 80 {
        return Err(failure(StatusCode::BAD_REQUEST, "a name is 1 to 80 characters"));
    }
    let mut stored = app.stored.lock().unwrap();
    let session = stored.sessions.iter_mut().find(|session| session.id == input.session_id).ok_or_else(|| failure(StatusCode::NOT_FOUND, "no such session"))?;
    session.name = name.into();
    app.save(&stored).map_err(broken)?;
    Ok(Json(json!({ "sessionId": input.session_id, "name": name })))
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
    let keys = keys_to_bytes(&input.keys).map_err(|error| failure(StatusCode::BAD_REQUEST, error))?;
    let typed = match input.text.as_str() {
        "" => Ok(()),
        text if input.submit.unwrap_or(true) => type_line(&terminal, text).await,
        text => terminal.write(text.as_bytes()),
    };
    typed.and_then(|()| terminal.write(&keys)).map_err(|error| failure(StatusCode::CONFLICT, error))?;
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

static SIZE_OWNERS: Mutex<BTreeMap<usize, u64>> = Mutex::new(BTreeMap::new());
static NEXT_VIEWER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn own_size(terminal: &Arc<Terminal>, viewer: u64) -> bool {
    let mut owners = SIZE_OWNERS.lock().unwrap();
    let key = Arc::as_ptr(terminal) as usize;
    *owners.entry(key).or_insert(viewer) == viewer
}

async fn attach(mut socket: WebSocket, terminal: Arc<Terminal>, history: Vec<u8>) {
    let viewer = NEXT_VIEWER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    watch(&mut socket, &terminal, history, viewer).await;
    SIZE_OWNERS.lock().unwrap().retain(|key, owner| *key != Arc::as_ptr(&terminal) as usize || *owner != viewer);
}

async fn watch(socket: &mut WebSocket, terminal: &Arc<Terminal>, history: Vec<u8>, viewer: u64) {
    let mut wanted: Option<Resize> = None;
    let typed = |terminal: &Arc<Terminal>, wanted: &Option<Resize>| {
        let mut owners = SIZE_OWNERS.lock().unwrap();
        if owners.insert(Arc::as_ptr(terminal) as usize, viewer) != Some(viewer) {
            if let Some(size) = wanted {
                let _ = terminal.resize(size.cols, size.rows);
            }
        }
    };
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
                Some(Ok(Message::Binary(bytes))) => {
                    typed(terminal, &wanted);
                    if terminal.write(&bytes).is_err() { return }
                }
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<Resize>(&text) {
                    Ok(size) => {
                        if own_size(terminal, viewer) {
                            let _ = terminal.resize(size.cols, size.rows);
                        }
                        wanted = Some(size);
                    }
                    Err(_) => {
                        typed(terminal, &wanted);
                        if terminal.write(text.as_bytes()).is_err() { return }
                    }
                },
                Some(Ok(_)) => {}
                _ => return,
            },
        }
    }
}

async fn type_line(terminal: &Terminal, text: &str) -> io::Result<()> {
    terminal.write(text.as_bytes())?;
    tokio::time::sleep(BEFORE_ENTER).await;
    terminal.write(b"\r")
}

fn transcripts_under(folder: &Path, found: &mut Vec<PathBuf>, only_name: Option<&str>) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => transcripts_under(&path, found, only_name),
            Ok(_) if only_name.map_or_else(|| path.extension().is_some_and(|extension| extension == "jsonl"), |name| path.file_name().is_some_and(|file| file == name)) => found.push(path),
            _ => {}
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
        .route("/v1/sessions/rename", post(rename_session))
        .route("/v1/sessions/resume", post(resume_session))
        .route("/v1/accounts/delete", post(delete_account))
        .route("/v1/accounts/rename", post(rename_account))
        .route("/v1/workspaces/delete", post(delete_workspace))
        .route("/v1/workspaces/rename", post(rename_workspace))
        .route("/v1/terminal/history", get(history))
        .route("/v1/pick-folder", post(pick_folder))
        .route("/v1/browser", get(browser_state).post(browser_command))
        .route("/v1/browser/snapshot", get(browser_snapshot))
        .route("/v1/browser/screenshot", get(browser_screenshot))
        .route("/v1/notify", post(delivery::notify))
        .route("/v1/sessions/delete", post(delete_session))
        .route("/v1/terminals", get(terminals))
        .route("/v1/terminal", get(terminal))
        .route("/v1/terminal/wait", get(terminal_wait))
        .route("/v1/terminal/input", post(terminal_input))
        .route("/v1/terminal/image", post(paste_image).layer(DefaultBodyLimit::max(PASTE_LIMIT)))
        .route("/v1/terminal/ws", get(terminal_ws))
        .route("/v1/accounts", get(accounts).post(create_account))
        .route("/v1/skills", get(skills).post(set_skills))
        .route("/v1/settings", post(settings))
        .route("/v1/machines", get(machines).post(set_machines))
        .route("/v1/machines/probe", post(probe_machine))
        .route("/v1/remote/{machine}/v1/terminal/ws", get(relay::terminal))
        .route("/v1/remote/{machine}/{*path}", axum::routing::any(relay::forward).layer(DefaultBodyLimit::max(PASTE_LIMIT)))
        .route("/v1/providers", get(providers).post(set_provider))
        .route("/v1/providers/delete", post(delete_provider))
        .route("/v1/mcp", get(mcp).post(set_mcp))
        .route("/mcp/{name}", post(mcp_call).get(mcp_stream))
        .route("/v1/usage", get(usage))
        .route("/v1/attention", get(attention))
        .route("/v1/state", get(state))
        .route("/v1/prompt", post(delivery::prompt))
        .route("/v1/prompts", get(delivery::sent))
        .route("/v1/messages", get(delivery::inbox).post(delivery::message))
        .layer(middleware::from_fn_with_state(app.clone(), authorize))
        .route("/", get(|| async { axum::response::Html(include_str!("index.html")) }))
        .route("/assets/xterm.js", get(|| async { ([(CONTENT_TYPE, "text/javascript")], include_str!("vendor/xterm.min.js")) }))
        .route("/assets/addon-fit.js", get(|| async { ([(CONTENT_TYPE, "text/javascript")], include_str!("vendor/addon-fit.min.js")) }))
        .route("/assets/addon-webgl.js", get(|| async { ([(CONTENT_TYPE, "text/javascript")], include_str!("vendor/addon-webgl.min.js")) }))
        .route("/assets/xterm.css", get(|| async { ([(CONTENT_TYPE, "text/css")], include_str!("vendor/xterm.min.css")) }))
        .layer(middleware::from_fn(cross_origin))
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
            let _ = usage_hook(io::stdin(), |key| env::var(key).ok());
            return;
        }
        Some(TURN_HOOK_ARG) => {
            if let Some(kind) = args.get(2) {
                if turn_hook(kind, io::stdin(), |key| env::var(key).ok()).unwrap_or(false) {
                    println!("{{}}");
                }
            }
            return;
        }
        #[cfg(windows)]
        Some(argument @ ("--install" | "--uninstall")) => {
            let purge = args.iter().any(|flag| flag == "--purge").then(|| data_home().join(APP_NAME));
            std::process::exit(i32::from(install::run(argument, purge.as_deref()).is_err()));
        }
        _ => {}
    }
    #[cfg(windows)]
    unsafe {
        SetConsoleCtrlHandler(std::ptr::null(), 0);
    }
    let data_dir = env::var_os("DOCKD_DATA").map_or_else(|| data_home().join(APP_NAME), PathBuf::from);
    fs::create_dir_all(&data_dir).expect("the data folder");
    let allow_lan = fs::read(data_dir.join("state.json")).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()).is_some_and(|state| state["allowLan"] == true);
    let address = env::var("DOCKD_ADDR").unwrap_or_else(|_| lan::listen_address(PORT, allow_lan).to_string());
    let token = owner_token(&data_dir).expect("the owner token");
    let headless = cfg!(not(windows)) || args.iter().any(|arg| arg == "--headless");
    match std::net::TcpListener::bind(&address) {
        Ok(listener) => {
            let server = {
                let (token, address, data_dir) = (token.clone(), address.clone(), data_dir.clone());
                move || serve(listener, &token, &address, &data_dir)
            };
            if headless {
                return server();
            }
            std::thread::spawn(server);
        }
        Err(error) if headless => panic!("the dockd address is taken: {error}"),
        Err(_) => {}
    }
    #[cfg(windows)]
    shell::window(&format!("http://{}/?token={token}", address.replace("0.0.0.0", "127.0.0.1")), &data_dir);
}

#[cfg(windows)]
extern "system" {
    fn SetConsoleCtrlHandler(handler: *const std::ffi::c_void, add: i32) -> i32;
}

fn owner_token(data_dir: &Path) -> io::Result<String> {
    if let Ok(token) = env::var("DOCKD_TOKEN") {
        return Ok(token);
    }
    let file = data_dir.join("token.txt");
    if let Ok(token) = fs::read_to_string(&file) {
        return Ok(token.trim().to_owned());
    }
    let token = new_id();
    fs::write(file, &token)?;
    Ok(token)
}

#[tokio::main]
async fn serve(listener: std::net::TcpListener, token: &str, address: &str, data_dir: &Path) {
    let app = App::open(token, &format!("http://{}", address.replace("0.0.0.0", "127.0.0.1")), data_dir, env::var_os("DOCKD_NO_RESUME").is_none() || env::var_os("DOCKD_DATA").is_none()).expect("the data folder");
    listener.set_nonblocking(true).expect("the listener");
    let listener = tokio::net::TcpListener::from_std(listener).expect("the listener");
    let listener = tls::Listener::new(listener, tls::identity(data_dir).expect("the certificate")).expect("the listener");
    println!("dockd listening on http://{address}, data in {}", data_dir.display());
    tokio::spawn({
        let app = app.clone();
        async move {
            for tick in 1u64.. {
                tokio::time::sleep(Duration::from_secs(2)).await;
                app.upkeep();
                if tick % TOKEN_TICKS == 1 {
                    let app = app.clone();
                    tokio::task::spawn_blocking(move || app.count_tokens());
                }
                if tick % BROWSER_CHECK_TICKS == 0 {
                    let browser = app.browser.clone();
                    tokio::task::spawn_blocking(move || browser.close_idle(BROWSER_IDLE));
                }
            }
        }
    });
    tokio::spawn(delivery::run(app.clone()));
    axum::serve(listener, router(app).into_make_service_with_connect_info::<tls::Peer>()).await.expect("server");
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
            screen = call(app, "GET", path, token, Value::Null).await.1["screen"].as_str().unwrap_or("").replace('\n', "");
        }
        screen
    }

    #[tokio::test]
    async fn open_sessions_come_back_after_a_restart_and_settings_are_kept() {
        let data = tempfile::tempdir().unwrap();
        let app = App::open("owner", "http://127.0.0.1:1", data.path(), true).unwrap();
        let (_, workspace) = call(&app, "POST", "/v1/workspaces", "owner", json!({ "name": "Space", "folder": data.path() })).await;
        let (status, account) = call(&app, "POST", "/v1/accounts", "owner", json!({ "name": "Main", "agentId": "claude", "profileDir": data.path().join("profile") })).await;
        assert_eq!(status, StatusCode::OK, "{account}");
        assert_eq!(call(&app, "POST", "/v1/accounts", "owner", json!({ "name": "x", "agentId": "shell", "profileDir": data.path() })).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&app, "POST", "/v1/sessions", "owner", json!({ "agentId": "shell", "accountId": account["id"] })).await.0, StatusCode::BAD_REQUEST);
        let skill = data.path().join("my-skill");
        fs::create_dir_all(&skill).unwrap();
        assert_eq!(call(&app, "POST", "/v1/skills", "owner", json!([skill])).await.0, StatusCode::BAD_REQUEST);
        fs::write(skill.join("SKILL.md"), "---\nname: my-skill\n---\n").unwrap();
        assert_eq!(call(&app, "POST", "/v1/skills", "owner", json!([skill])).await.0, StatusCode::OK);
        assert_eq!(call(&app, "POST", "/v1/mcp", "owner", json!({ "demo": { "type": "http", "url": "http://127.0.0.1:9/mcp", "headers": { "Authorization": "hidden" } } })).await.0, StatusCode::OK);

        let (status, created) = call(&app, "POST", "/v1/sessions", "owner", json!({ "agentId": "shell", "workspaceId": workspace["id"], "name": "Stayer" })).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let id = created["sessionId"].as_str().unwrap().to_owned();
        let token = app.record(&id).unwrap().token;
        let (_, seen) = call(&app, "GET", "/v1/mcp", &token, Value::Null).await;
        assert_eq!(call(&app, "POST", "/v1/mcp", &token, json!({})).await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, "GET", &format!("/v1/state?token={token}"), "", Value::Null).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!((seen["servers"][0]["name"].as_str(), seen["servers"][0]["running"].as_bool(), seen["definitions"].is_null()), (Some("demo"), Some(false), true));
        assert_eq!(call(&app, "GET", "/v1/mcp", "owner", Value::Null).await.1["definitions"]["demo"]["headers"]["Authorization"], "hidden");
        let (status, reply) = call(&app, "POST", "/mcp/nope", &token, json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/list" })).await;
        assert_eq!((status, reply["id"].as_i64(), reply["error"].is_object()), (StatusCode::OK, Some(7), true));
        assert_eq!(call(&app, "POST", "/mcp/demo", &token, json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await.0, StatusCode::ACCEPTED);
        assert_eq!(call(&app, "GET", "/mcp/nope", &token, Value::Null).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&app, "POST", "/mcp/demo", "wrong", json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" })).await.0, StatusCode::UNAUTHORIZED);
        let through = app.session_servers(&serde_json::from_value(json!({ "local": { "command": "x" }, "remote": { "type": "http", "url": "u" } })).unwrap(), "tok");
        assert_eq!(through["local"], json!({ "type": "http", "url": "http://127.0.0.1:1/mcp/local", "headers": { "Authorization": "Bearer tok" } }));
        assert_eq!(through["remote"]["url"], "u");
        let (_, waiting) = call(&app, "GET", &format!("/v1/terminal/wait?id={id}&timeout=20"), "owner", Value::Null).await;
        assert_eq!(waiting["status"], "waiting");
        assert_eq!(call(&app, "GET", "/v1/attention", "owner", Value::Null).await.1[0]["name"], "Stayer");
        assert_eq!(call(&app, "GET", "/v1/usage", "owner", Value::Null).await.1["sessions"], json!([]));
        let (_, whole) = call(&app, "GET", "/v1/state", "owner", Value::Null).await;
        assert_eq!((whole["accounts"][0]["name"].as_str(), whole["mcpServers"][0].as_str(), whole["sessions"][0]["name"].as_str()), (Some("Main"), Some("demo"), Some("Stayer")));
        assert!(!whole.to_string().contains(&token));

        fs::create_dir_all(data.path().join("turns")).unwrap();
        fs::write(app.turn_file(&id), "{\"working\":true,\"at\":1}").unwrap();
        assert_eq!(app.turn_working(&id, 1.0), Some(true));
        assert_eq!(app.turn_working(&id, STALE_TURN_SECONDS + 1.0), None);
        fs::write(app.turn_file(&id), "{\"working\":false,\"at\":2}").unwrap();
        assert_eq!(app.turn_working(&id, 999.0), Some(false));

        app.terminal(&id).unwrap().kill();
        let restarted = App::open("owner", "http://127.0.0.1:1", data.path(), true).unwrap();
        let started = Instant::now();
        let mut back = call(&restarted, "GET", "/v1/me", &token, Value::Null).await.1;
        assert!(back["status"] == "resuming" || back["live"] == true, "{back}");
        while back["live"] != true && started.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(50)).await;
            back = call(&restarted, "GET", "/v1/me", &token, Value::Null).await.1;
        }
        assert_eq!((back["name"].as_str(), back["live"].as_bool(), back["endedAt"].is_null()), (Some("Stayer"), Some(true), true));
        assert!(!restarted.turn_file(&id).exists());
        assert_eq!(call(&restarted, "GET", "/v1/skills", "owner", Value::Null).await.1, json!([skill]));
        restarted.terminal(&id).unwrap().kill();
    }

    #[tokio::test]
    async fn a_session_is_launched_identified_driven_and_remembered() {
        let data = tempfile::tempdir().unwrap();
        let app = App::open("owner", "http://127.0.0.1:1", data.path(), false).unwrap();
        assert_eq!(call(&app, "GET", "/v1/agents", "wrong", Value::Null).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&app, "GET", "/v1/me", "owner", Value::Null).await.1["owner"], true);
        assert_eq!(call(&app, "GET", "/", "", Value::Null).await.0, StatusCode::OK);
        assert_eq!(call(&app, "POST", "/v1/sessions", "owner", json!({ "agentId": "shell" })).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&app, "POST", "/v1/sessions/rename", "owner", json!({ "sessionId": "nope", "name": "X" })).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&app, "POST", "/v1/sessions/resume", "owner", json!({ "sessionId": "nope" })).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&app, "POST", "/v1/accounts/delete", "owner", json!({ "id": "nope" })).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&app, "OPTIONS", "/v1/state", "", Value::Null).await.0, StatusCode::NO_CONTENT);
        assert_eq!(call(&app, "POST", "/v1/providers", "owner", json!({ "name": "Deep", "baseUrl": "https://example.invalid/anthropic", "models": ["big"] })).await.0, StatusCode::BAD_REQUEST);
        let (status, listed) = call(&app, "POST", "/v1/providers", "owner", json!({ "name": "Deep", "baseUrl": "https://example.invalid/anthropic/", "models": ["big", " small "], "apiKey": "sk-secret" })).await;
        assert_eq!((status, listed[0]["hasKey"].as_bool(), listed[0]["baseUrl"].as_str()), (StatusCode::OK, Some(true), Some("https://example.invalid/anthropic")), "{listed}");
        assert!(!listed.to_string().contains("sk-secret") && !fs::read_to_string(data.path().join("state.json")).unwrap().contains("sk-secret"));
        let (_, kept) = call(&app, "POST", "/v1/providers", "owner", json!({ "id": listed[0]["id"], "name": "Deeper", "baseUrl": "https://example.invalid/anthropic", "models": ["big"] })).await;
        assert_eq!((kept[0]["name"].as_str(), kept[0]["hasKey"].as_bool(), kept.as_array().unwrap().len()), (Some("Deeper"), Some(true), 1));
        assert_eq!(call(&app, "POST", "/v1/providers/delete", "owner", json!({ "id": listed[0]["id"] })).await.1, json!([]));
        let (status, saved) = call(&app, "POST", "/v1/machines", "owner", json!([{ "name": "MiniPC", "url": "https://192.168.1.4:8870", "token": "secret", "fingerprint": "AB12" }])).await;
        assert_eq!((status, saved[0]["name"].as_str(), saved[0].get("token")), (StatusCode::OK, Some("MiniPC"), None), "{saved}");
        assert!(!fs::read_to_string(data.path().join("state.json")).unwrap().contains("secret"));
        let reopened = App::open("owner", "http://127.0.0.1:1", data.path(), false).unwrap();
        let kept = call(&reopened, "GET", "/v1/machines", "owner", Value::Null).await.1;
        assert_eq!((kept[0].get("token"), kept[0]["fingerprint"].as_str(), reopened.stored.lock().unwrap().machines[0].token.as_str()), (None, Some("AB12"), "secret"));
        assert_eq!(call(&reopened, "POST", "/v1/machines", "owner", json!([{ "id": kept[0]["id"], "name": "MiniPC 2", "url": "https://192.168.1.4:8870", "fingerprint": "AB12" }])).await.0, StatusCode::OK);
        assert_eq!(reopened.stored.lock().unwrap().machines[0].token, "secret");
        assert_eq!(call(&reopened, "POST", "/v1/machines", "owner", json!([{ "name": "New", "url": "https://192.168.1.5:8870" }])).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&app, "POST", "/v1/machines", "owner", json!([{ "name": "MiniPC", "url": "http://192.168.1.4:8870", "token": "secret" }])).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&app, "POST", "/v1/machines", "owner", json!([{ "name": "", "url": "x", "token": "" }])).await.0, StatusCode::BAD_REQUEST);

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
        assert_eq!(call(&app, "POST", "/v1/sessions/rename", "owner", json!({ "sessionId": id, "name": " Dock Tester " })).await.1["name"], "Dock Tester");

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
        let screen = screen_with(&app, "/v1/terminal?lines=80", &token, "queued-prompt-ok", 2).await;
        assert_eq!(screen.matches("queued-prompt-ok").count(), 2, "screen: {screen:?}");
        assert!(!screen.contains("Prompt from"), "screen: {screen:?}");
        let (status, _) = call(&app, "POST", "/v1/messages", &token, json!({ "toSessionId": "owner", "text": "for the owner" })).await;
        assert_eq!(status, StatusCode::OK);
        let (_, inbox) = call(&app, "GET", "/v1/messages", "owner", Value::Null).await;
        assert_eq!(inbox[0]["text"], "for the owner", "{inbox}");
        let (_, sent) = call(&app, "GET", "/v1/prompts", "owner", Value::Null).await;
        assert_eq!(sent[0]["state"], "Delivered", "{sent}");
        assert_eq!(call(&app, "POST", "/v1/messages", "owner", json!({ "toSessionId": id, "text": "note for later", "mode": "inbox" })).await.0, StatusCode::OK);
        let (_, inbox) = call(&app, "GET", "/v1/messages", &token, Value::Null).await;
        assert_eq!(inbox[0]["text"], "note for later");
        assert_eq!(call(&app, "GET", "/v1/messages", &token, Value::Null).await.1, json!([]));
        assert_eq!(call(&app, "POST", "/v1/prompt", "owner", json!({ "toSessionId": id, "text": "x", "mode": "sideways" })).await.0, StatusCode::BAD_REQUEST);

        let reopened = App::open("owner", "http://127.0.0.1:1", data.path(), false).unwrap();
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
