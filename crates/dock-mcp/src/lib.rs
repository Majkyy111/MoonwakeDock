use serde::Serialize;
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{oneshot, Mutex as AsyncMutex, Notify},
};

const PROTOCOL: &str = "2025-06-18";
const LISTS: [&str; 4] = ["tools/list", "prompts/list", "resources/list", "resources/templates/list"];
const START_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(windows)]
const NO_WINDOW: u32 = 0x0800_0000;

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ServerStatus {
    pub name: String,
    pub kind: &'static str,
    pub running: bool,
    pub last_used_ms: Option<u64>,
    pub tools: Option<usize>,
    pub starts: u32,
}

struct Proc {
    stdin: AsyncMutex<ChildStdin>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    next_id: AtomicU64,
    alive: AtomicBool,
    used: Mutex<Instant>,
    stop: Notify,
}

struct Waiting<'a>(&'a Proc, u64);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.pending.lock().unwrap().remove(&self.1);
        *self.0.used.lock().unwrap() = Instant::now();
    }
}

impl Proc {
    async fn send(&self, message: &Value) -> Result<(), String> {
        self.stdin.lock().await.write_all(format!("{message}\n").as_bytes()).await.map_err(|error| error.to_string())
    }

    async fn request(&self, method: &str, params: Option<&Value>) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, answer);
        let _waiting = Waiting(self, id);
        let mut message = json!({ "jsonrpc": "2.0", "id": id, "method": method });
        if let Some(params) = params {
            message["params"] = params.clone();
        }
        self.send(&message).await?;
        answered.await.map_err(|_| "the MCP server stopped before it answered".into())
    }
}

struct Server {
    definition: Value,
    cache_file: PathBuf,
    cache: Mutex<Map<String, Value>>,
    slot: Mutex<Option<Arc<Proc>>>,
    starting: AsyncMutex<()>,
    last_used: Mutex<Option<SystemTime>>,
    starts: AtomicU32,
}

impl Server {
    fn new(cache_dir: &Path, name: &str, definition: Value) -> Self {
        let safe: String = name.chars().map(|letter| if letter.is_ascii_alphanumeric() || "-_".contains(letter) { letter } else { '_' }).collect();
        let cache_file = cache_dir.join(format!("{safe}.json"));
        let stored: Value = fs::read(&cache_file).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        let cache = if stored["definition"] == definition { stored["answers"].as_object().cloned().unwrap_or_default() } else { Map::new() };
        Self { definition, cache_file, cache: Mutex::new(cache), slot: Mutex::default(), starting: AsyncMutex::default(), last_used: Mutex::default(), starts: AtomicU32::new(0) }
    }

    fn cached(&self, method: &str) -> Option<Value> {
        self.cache.lock().unwrap().get(method).cloned()
    }

    fn remember(&self, method: &str, result: Option<Value>) {
        let mut cache = self.cache.lock().unwrap();
        match result {
            Some(result) => cache.insert(method.to_owned(), result),
            None => cache.remove(method),
        };
        let pending = self.cache_file.with_extension("tmp");
        let stored = json!({ "definition": self.definition, "answers": *cache });
        let _ = fs::create_dir_all(self.cache_file.parent().unwrap()).and_then(|()| fs::write(&pending, stored.to_string())).and_then(|()| fs::rename(&pending, &self.cache_file));
    }

    fn live(&self) -> Option<Arc<Proc>> {
        let slot = self.slot.lock().unwrap();
        let proc = slot.as_ref().filter(|proc| proc.alive.load(Ordering::Relaxed))?;
        *proc.used.lock().unwrap() = Instant::now();
        Some(proc.clone())
    }

    fn stop(&self) {
        if let Some(proc) = self.slot.lock().unwrap().take() {
            proc.stop.notify_one();
        }
    }

    async fn running(self: &Arc<Self>, idle: Duration) -> Result<Arc<Proc>, String> {
        let _starting = self.starting.lock().await;
        if let Some(proc) = self.live() {
            return Ok(proc);
        }
        let program = self.definition["command"].as_str().unwrap_or("");
        let mut command = Command::new(which::which(program).unwrap_or_else(|_| program.into()));
        let texts = |value: &Value| value.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
        let env = self.definition["env"].as_object().into_iter().flatten().filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())));
        let errors = fs::File::create(self.cache_file.with_extension("stderr.log")).map_or_else(|_| Stdio::null(), Stdio::from);
        command.args(texts(&self.definition["args"])).envs(env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(errors).kill_on_drop(true);
        if let Some(dir) = self.definition["cwd"].as_str() {
            command.current_dir(dir);
        }
        #[cfg(windows)]
        command.creation_flags(NO_WINDOW);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().map_err(|error| format!("{program} could not be started: {error}"))?;
        let proc = Arc::new(Proc {
            stdin: AsyncMutex::new(child.stdin.take().unwrap()),
            pending: Mutex::default(),
            next_id: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            used: Mutex::new(Instant::now()),
            stop: Notify::new(),
        });
        self.starts.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(read(self.clone(), proc.clone(), child.stdout.take().unwrap()));
        tokio::spawn(watch(self.clone(), proc.clone(), child, idle));
        let ready = self.greet(&proc, program).await;
        if ready.is_err() {
            proc.stop.notify_one();
        }
        ready.map(|()| {
            *self.slot.lock().unwrap() = Some(proc.clone());
            proc
        })
    }

    async fn greet(&self, proc: &Proc, program: &str) -> Result<(), String> {
        let hello = json!({ "protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": { "name": "MoonwakeDock", "version": env!("CARGO_PKG_VERSION") } });
        let reply = tokio::time::timeout(START_TIMEOUT, proc.request("initialize", Some(&hello))).await.map_err(|_| format!("{program} did not answer initialize"))??;
        let result = reply.get("result").cloned().ok_or_else(|| format!("{program} refused initialize: {}", reply["error"]["message"]))?;
        proc.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await?;
        let lists_tools = result["capabilities"].get("tools").is_some();
        self.remember("initialize", Some(result));
        if lists_tools {
            if let Some(tools) = proc.request("tools/list", None).await?.get("result").filter(|result| result.get("nextCursor").is_none()) {
                self.remember("tools/list", Some(tools.clone()));
            }
        }
        Ok(())
    }

    async fn answer(self: &Arc<Self>, method: &str, params: Option<&Value>, idle: Duration) -> Result<Value, String> {
        if method == "ping" {
            return Ok(json!({ "result": {} }));
        }
        if self.definition.get("command").is_none() {
            return Err("this server is reached directly at its url, not through the hub".into());
        }
        let cacheable = method == "initialize" || LISTS.contains(&method) && params.is_none_or(|params| params.get("cursor").is_none());
        let from_cache = || self.cached(method).filter(|_| cacheable).map(|result| json!({ "result": result }));
        if let Some(reply) = from_cache() {
            return Ok(reply);
        }
        let proc = self.running(idle).await?;
        *self.last_used.lock().unwrap() = Some(SystemTime::now());
        if let Some(reply) = from_cache() {
            return Ok(reply);
        }
        let reply = proc.request(method, params).await?;
        if cacheable {
            if let Some(result) = reply.get("result").filter(|result| result.get("nextCursor").is_none()) {
                self.remember(method, Some(result.clone()));
            }
        }
        Ok(reply)
    }
}

async fn read(server: Arc<Server>, proc: Arc<Proc>, stdout: ChildStdout) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(method) = message["method"].as_str() else {
            if let Some(answer) = message["id"].as_u64().and_then(|id| proc.pending.lock().unwrap().remove(&id)) {
                let _ = answer.send(message);
            }
            continue;
        };
        if let Some(list) = method.strip_prefix("notifications/").and_then(|rest| rest.strip_suffix("_changed")) {
            server.remember(list, None);
        } else if !message["id"].is_null() {
            let reply = if method == "ping" { json!({ "result": {} }) } else { json!({ "error": { "code": -32601, "message": "not supported by the hub" } }) };
            let _ = proc.send(&envelope(message["id"].clone(), Ok(reply))).await;
        }
    }
    proc.alive.store(false, Ordering::Relaxed);
    proc.pending.lock().unwrap().clear();
    proc.stop.notify_one();
}

async fn watch(server: Arc<Server>, proc: Arc<Proc>, mut child: Child, idle: Duration) {
    loop {
        let left = idle.saturating_sub(proc.used.lock().unwrap().elapsed());
        tokio::select! {
            () = proc.stop.notified() => break,
            _ = child.wait() => break,
            () = tokio::time::sleep(left.max(Duration::from_millis(20))) => {
                let mut slot = server.slot.lock().unwrap();
                if proc.used.lock().unwrap().elapsed() >= idle && proc.pending.lock().unwrap().is_empty() {
                    slot.take_if(|current| Arc::ptr_eq(current, &proc));
                    break;
                }
            }
        }
    }
    proc.alive.store(false, Ordering::Relaxed);
    if let Some(pid) = child.id() {
        #[cfg(windows)]
        let mut killer = Command::new("taskkill");
        #[cfg(windows)]
        killer.args(["/PID", &pid.to_string(), "/T", "/F"]).creation_flags(NO_WINDOW);
        #[cfg(unix)]
        let mut killer = Command::new("kill");
        #[cfg(unix)]
        killer.args(["-9", &format!("-{pid}")]);
        let _ = killer.stdout(Stdio::null()).stderr(Stdio::null()).status().await;
    }
    let _ = child.kill().await;
}

fn envelope(id: Value, answer: Result<Value, String>) -> Value {
    let mut response = json!({ "jsonrpc": "2.0", "id": id });
    match answer {
        Ok(reply) => {
            let key = if reply.get("error").is_some() { "error" } else { "result" };
            response[key] = reply[key].clone();
        }
        Err(message) => response["error"] = json!({ "code": -32000, "message": message }),
    }
    response
}

pub struct Hub {
    cache_dir: PathBuf,
    idle: Duration,
    servers: Mutex<HashMap<String, Arc<Server>>>,
}

impl Hub {
    pub fn new(cache_dir: impl Into<PathBuf>, idle: Duration) -> Self {
        Self { cache_dir: cache_dir.into(), idle, servers: Mutex::default() }
    }

    pub fn set_servers(&self, servers: Map<String, Value>) {
        let mut current = self.servers.lock().unwrap();
        current.retain(|name, server| {
            let kept = servers.get(name) == Some(&server.definition);
            if !kept {
                server.stop();
            }
            kept
        });
        for (name, definition) in servers {
            if !current.contains_key(&name) {
                let server = Server::new(&self.cache_dir, &name, definition);
                current.insert(name, Arc::new(server));
            }
        }
    }

    pub async fn handle(&self, server: &str, request: Value) -> Option<Value> {
        let id = request.get("id").filter(|id| !id.is_null())?.clone();
        let found = self.servers.lock().unwrap().get(server).cloned();
        let answer = match found {
            Some(found) => found.answer(request["method"].as_str().unwrap_or(""), request.get("params"), self.idle).await,
            None => Err(format!("unknown MCP server {server}")),
        };
        Some(envelope(id, answer))
    }

    pub fn status(&self) -> Vec<ServerStatus> {
        let mut status: Vec<ServerStatus> = self
            .servers
            .lock()
            .unwrap()
            .iter()
            .map(|(name, server)| ServerStatus {
                name: name.clone(),
                kind: if server.definition.get("command").is_some() { "stdio" } else { "http" },
                running: server.slot.lock().unwrap().as_ref().is_some_and(|proc| proc.alive.load(Ordering::Relaxed)),
                last_used_ms: server.last_used.lock().unwrap().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map(|at| at.as_millis() as u64),
                tools: server.cached("tools/list").and_then(|list| list["tools"].as_array().map(Vec::len)),
                starts: server.starts.load(Ordering::Relaxed),
            })
            .collect();
        status.sort_by(|a, b| a.name.cmp(&b.name));
        status
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.servers.lock().unwrap().values().for_each(|server| server.stop());
    }
}
