# MoonwakeDock (working name)

Minimal, low-resource agent control center for Windows and Linux. Built from scratch; behaviour is compatible with Agent Harbor (studied with its author's permission) so existing briefings, skills and coordinator routines keep working.

## Decisions (Majky, 2026-11-26)
- From scratch, Rust. One headless daemon per machine (`dockd`), web UI with xterm.js served by it.
- Same `/v1` API paths and field names, `HARBOR_*` env vars, briefing README + NOTES, per-account profile dirs.
- MCP servers: agents see every tool, a server starts on its first real call, stops after 1-2 min idle, shared where possible.
- Built-in browser stays: system Chrome over CDP, per-workspace profile, act-and-observe in one call, live resizable view, credential access only with explicit per-site approval.
- Left out: wallpapers, themes, blur, avatars.
- Discord rich presence is IN the plan (Majky 2026-11-27): the "Playing Agent_Harbor" style card, as a small optional part of the daemon, after the web UI.

## Requirements from Majky (2026-11-27)
- Terminals in the web UI: the mouse wheel scrolls the terminal's own scrollback and never sends PageUp/keys to the program; Ctrl+A selects the whole prompt line and Backspace/Delete then removes it; Ctrl+C copies when text is selected (and only sends the interrupt when nothing is selected); copy must always work.
- Claude sessions start in bypass-permissions mode by default (stock mode), as `prepare_launch` already does.
- He wants one exe he can run in place of Harbor; a window wrapper or an installer can come once it is worth installing.
- It is mainly a PROGRAM like Harbor (own window), not a website (Majky 2026-11-28). Look: the liquid glass material of his other apps (Moonwake Dashboard, MoonwakeManager), refined; terminals themselves stay near-opaque and readable. Default backdrop is dark and neutral (OLED black); backdrop and accent are customisable.
- 2026-11-28 Majky: finish everything to a polished state, big pieces included (browser, multi-machine view, installer). No Linux testing or work (not used any more). He does not use Codex: no Codex work. Go easy on Rust builds: `cargo check` while iterating, one test run per finished item, never `--workspace` or `--release` from workers, never build while another cargo runs, batch manual trials. Discord card: application MoonwakeDock (id in dockd), icon + token counts like Harbor. No "Import from Agent Harbor" feature in the app (only Majky has Harbor): his data is filled once by hand, then the import code is deleted. Other machines: the page talks to each remote daemon directly (GET/POST /v1/machines holds name, url, token); no proxy.
- Launch with a chosen model and an extra system prompt, typed or loaded from a file (Majky 2026-11-28): DONE, see Progress.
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
| `crates/dock-queue` | prompt/message delivery rules as pure logic: modes now / when-idle / inbox, busy rule, needsUser block, expiry, inbox | Elias Morris |
| `crates/dockd` | state store, sessions, `/v1` HTTP + SSE, auth, wiring of the other crates | Avery Hayes |

Edit only your own crate. Shared files (`Cargo.toml`, this file) go through Avery. Avery commits and pushes to the private repo `github.com/Majkyy111/MoonwakeDock` (Majky, 2026-11-27: private until finished, then public); nobody else commits or pushes.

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
- State 2026-11-28: `cargo test --workspace` on Windows: 32 passed (dock-agents 14, dock-queue 9, dock-term 8, dockd 1 long end-to-end test; its queued-prompt check is timing-sensitive and failed once in about ten runs).
- `crates/dock-term` (Avery first slice, Elias the rest): whole contract, `SpawnSpec.env_remove`, history ring file + `spawn_recording`. LEFT: Linux run.
- `crates/dock-agents` (Caleb; model + system prompt by Avery): `detect_tools`; `prepare_launch` for shell, claude (bypass permissions, `--resume`, `--model`, extra text appended to the one `--append-system-prompt`) and codex (bypass, `codex resume`, `--model`; an extra system prompt is refused for anything but claude); briefing README + NOTES; HARBOR_* env; `profile_dir` per account; inherited Claude/Harbor markers removed; usage hook with the user's own status line; Claude UserPromptSubmit/Stop turn hooks; skills plugin dir; mcp-config. LEFT: codex MCP/skills/usage/turns, cleanup of old skills-plugin dirs, mcp-config file permissions, Linux run.
- `crates/dock-queue` (Elias): delivery rules, `turn_working` input, `prune`. Elias did not review his last diff (turn_working + prune) and nobody else has yet.
- `crates/dockd` (Avery): owner token + one token per session; workspaces; sessions launched through `dock-agents` with optional `model`, `systemPrompt`, `systemPromptFile` (24,000-byte limit, because it travels on the command line); state in `state.json`, queue in `queue.json`; `usage-hook` and `turn-hook` modes; usage in session info; history replayed to a client that attaches; `/v1`, `/v1/me`, `/v1/agents`, `/v1/launch-options`, `/v1/workspaces`, `/v1/sessions` (+ delete), `/v1/terminals`, `/v1/terminal` (+ wait, input, ws), `/v1/prompt`, `/v1/prompts`, `/v1/messages`; web page at `/` with a launch dialog (model, extra system prompt, load from a file; last choice remembered per tool). Run: `DOCKD_TOKEN=... dockd` (`DOCKD_ADDR` default 127.0.0.1:8870, `DOCKD_DATA`), open `http://127.0.0.1:8870/?token=...`.
- Verified with real sessions on the main PC: Claude starts in bypass mode, title and idle state are read, the usage file is written; started from the page's dialog with model `haiku` it ran claude-haiku-5-5, a prompt sent through `/v1/prompt` was typed in and marked Delivered, and the reply followed the extra system prompt.
- LEFT in dockd: resume sessions after a restart, turn signal into the busy rule (`read_turn` -> `TargetState.turn_working`), `Queue::prune` on a timer, accounts (`profile_dir`), skills + MCP config passed to sessions, `/v1/usage`, `sendAt` as ISO time, `/v1/attention`, `/v1/notify`, `/v1/app` + `/v1/state`, SSE, the page bundled without a CDN.
- NOT started: MCP hub, browser, multi-machine view, Discord presence. Clippy is not installed on this toolchain.
- Not tested yet: a Codex session; the copy/select keys by hand in a browser.
