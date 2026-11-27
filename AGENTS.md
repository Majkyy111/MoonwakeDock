# MoonwakeDock (working name)

Minimal, low-resource agent control center for Windows and Linux. Built from scratch; behaviour is compatible with Agent Harbor (studied with its author's permission) so existing briefings, skills and coordinator routines keep working.

## Decisions (Majky, 2026-11-26)
- From scratch, Rust. One headless daemon per machine (`dockd`), web UI with xterm.js served by it.
- Same `/v1` API paths and field names, `HARBOR_*` env vars, briefing README + NOTES, per-account profile dirs.
- MCP servers: agents see every tool, a server starts on its first real call, stops after 1-2 min idle, shared where possible.
- Built-in browser stays: system Chrome over CDP, per-workspace profile, act-and-observe in one call, live resizable view, credential access only with explicit per-site approval.
- Left out: wallpapers, themes, blur, avatars, Discord presence.
- No code comments. Lean code. Never read or write Agent Harbor's own data dir from tests except the read-only paths named in a task.

## Measured facts to design against
- Harbor today, 3 agents: window 293 MB and 72-93% of a core, engine 135 MB, MCP servers about 1 GB at agent start.
- 20 streaming terminals: Rust (portable-pty + vt100 + axum) 6% of a core, 83 MB at 1k-line scrollback. Keep grid scrollback at 1k lines; history goes to a capped raw-byte ring file.
- portable-pty on Windows sets PSEUDOCONSOLE_INHERIT_CURSOR: nothing is emitted until the host answers `ESC[6n` with `ESC[1;1R`.
- Harbor's busy rule: PTY output within the last 4 s; a when-idle prompt is typed about 0.5 s after busy clears; needsUser blocks delivery; deliveries expire after 10 min. Known weakness: a CLI silent for more than 4 s mid-turn looks idle. Add Claude's Stop / UserPromptSubmit hooks as a second signal.
- Harbor's MCP hub starts every stdio server at session start and idle-stops at about 10 min; browser, sequential-thinking, playwright and chrome-devtools run per session.

## Crates and owners
| Crate | Owns | Owner |
|---|---|---|
| `crates/dock-term` | PTY spawn (ConPTY + Unix), vt100 screen, scrollback, raw output broadcast, key names to bytes, needsUser regex, busy clock | Elias Morris |
| `crates/dock-agents` | tool detection, launch lines + env for claude / codex / shell, briefing README + NOTES, usage hook + reader, skills plugin dir, per-session mcp-config | Caleb Taylor |
| `crates/dockd` | state store, sessions, prompt/message queue, `/v1` HTTP + SSE, auth, wiring | Avery Hayes |

Edit only your own crate. Shared files (`Cargo.toml`, this file) go through Avery. Avery commits; nobody pushes.

## Contract between crates
`dock-term` (no dependency on the others):
```rust
pub struct SpawnSpec { pub program: PathBuf, pub args: Vec<String>, pub env: Vec<(String, String)>, pub cwd: PathBuf, pub cols: u16, pub rows: u16 }
impl Terminal {
    pub fn spawn(spec: SpawnSpec) -> io::Result<Terminal>;
    pub fn write(&self, bytes: &[u8]) -> io::Result<()>;
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()>;
    pub fn screen_text(&self) -> String;
    pub fn scrollback_text(&self, lines: usize) -> String;
    pub fn snapshot_formatted(&self) -> Vec<u8>;
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<bytes::Bytes>;
    pub fn seconds_since_output(&self) -> f64;
    pub fn title(&self) -> Option<String>;
    pub fn exit_code(&self) -> Option<i32>;
    pub fn kill(&self);
}
pub fn keys_to_bytes(keys: &[String]) -> Result<Vec<u8>, String>;
pub fn needs_user(screen: &str) -> bool;
```
`dock-agents` (depends on `dock-term` only for `SpawnSpec`):
```rust
pub fn detect_tools() -> Vec<Tool>;
pub fn prepare_launch(input: &LaunchInput) -> io::Result<SpawnSpec>;
pub fn read_usage(usage_file: &Path) -> Option<Usage>;
```
`prepare_launch` writes the briefing folder, usage hook, skills plugin dir and mcp-config under `input.data_dir` and returns the full command line and environment. Owners may refine signatures inside this shape; tell Avery when one changes.

## Plan
1. Engine core: claude, codex and shell terminals + API on Windows and Linux. **Started 2026-11-27** (see Progress).
2. Web UI: terminals, prompts and messages, usage.
3. On-demand MCP hub.
4. Browser.
5. Multi-machine view. The MiniPC is Windows again since 2026-11-27 (tiny11), so both machines are Windows for now; Linux support stays a goal, not a deadline.

## Open
- WSL has no Linux distribution installed on the main PC; Linux tests wait for one (Majky to approve `wsl --install`).

## Progress
- 2026-11-27 (Avery Hayes; Majky: "can we start building", one small step before he slept): workspace created, `crates/dock-term` first slice done and tested on Windows (`cargo test`, 2 passed): `Terminal::spawn`, `write`, `resize`, `screen_text`, `subscribe`, `seconds_since_output`, `exit_code`, `kill`, with the ConPTY cursor-query answer. The crate table above names Elias as owner of `dock-term`; this slice was written by Avery to get started.
- LEFT in `dock-term`: `scrollback_text`, `snapshot_formatted`, `title`, `keys_to_bytes`, `needs_user`, the raw-byte ring file for history, Linux run of the tests.
- NOT started: `dock-agents`, `dockd`, web UI, MCP hub, browser. Caleb and Elias have not been briefed to build; do that only on Majky's word.
