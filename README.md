# MoonwakeDock

MoonwakeDock is a Windows program for running several coding agents side by side.
Each agent is a real terminal (Claude Code, Antigravity, Codex or a plain shell) in its own tab, started in a folder you choose.
One small engine runs the terminals; the window is only a view of it, so closing the window to the tray stops nothing.

## What it does

- **Sessions.** Start a session in a workspace (a folder) with a name, a model and a system prompt. The system prompt you give replaces Claude Code's default one; leave it empty for the normal behaviour. Ended sessions keep their output and can be resumed.
- **Terminals.** Tabs, scrollback with the mouse wheel, copy and paste that behave like a normal Windows program. Alt+/ lists every shortcut.
- **Tiles.** Show up to nine sessions at once. They arrange themselves by how many are open (side by side, one large with two stacked, 2x2, 3x2, 3x3) and re-flow when one is added or ends. Drag the gaps to resize, drag a tile by its bar to swap it with another or move it to an edge, or pick Columns, Rows, Grid or Focus (one large, the rest in a strip). Any tile can fill the area for a while. The layout is remembered.
- **Window.** A slim window of its own with three round buttons instead of the grey Windows title bar; it still snaps, resizes from every edge and maximises without covering the taskbar.
- **Queue and inbox.** Send a prompt now or when the agent is idle. Agents can message each other and you; messages to you land in the inbox.
- **MCP hub.** Every session sees the tools of every MCP server you add. A server process starts the first time one of its tools is called and stops when idle.
- **Browser per workspace.** Agents can drive a browser that belongs to the workspace; you can show or hide it and see when a dialog is waiting.
- **Providers.** Run Claude Code against another service that speaks the same API, such as DeepSeek, with its own address, key and model list.
- **Other machines.** Add another PC that runs MoonwakeDock and work with its sessions from the same window. The connection is encrypted, and your PC only talks to the exact certificate it saw when you added that machine.
- **Usage.** 5-hour and weekly limits per login, and context use per session, as the agents report them.
- **Token counter.** Tokens used today and in all time, across all Claude conversations on the PC. The first count after start takes a while; after that only new output is added.
- **Discord card.** Optional: show MoonwakeDock as your activity. Nothing from the terminals is sent.

Starting a session:

![New session dialog](docs/launch-dialog.png)

Providers in Settings:

![Providers](docs/settings-providers.png)

## Footprint

Measured on 28 November 2026 with the 0.1.0 release build on the development PC (Windows 11). Memory is the working set, CPU is the average over 30 seconds; the shells and agents you start are not counted. Your numbers will differ.

| What | Result |
|---|---|
| Size of the exe | 11.2 MB |
| Idle, window open | about 56 MB for the program, plus about 380 MB for the six WebView2 processes that draw the window; about 1% of one CPU core |
| Window showing one terminal that prints 10 lines a second | about 4% of one core and 420 MB for WebView2; the program itself stays under 0.1% |
| Closed to the tray, the same terminal still printing | about 49 MB; WebView2 is released; under 0.1% of one core |
| Each workspace browser | about 320 MB for its first tab, about 55 MB for each further tab |
| Engine with 20 terminals all streaming output (1,000-line scrollback each), measured on an earlier build | 6% of one CPU core, 83 MB |

## Install

1. Install [Claude Code](https://claude.com/claude-code), [Antigravity CLI](https://antigravity.google) (`agy`), or Codex and sign in once. The native installer and the npm package both work; when both are on PATH, MoonwakeDock uses the native one.
2. Put `MoonwakeDock.exe` and `WebView2Loader.dll` in the same folder and run `MoonwakeDock.exe --install`. It copies itself and the DLL to `%LOCALAPPDATA%\Programs\MoonwakeDock`, adds a Start menu entry and an entry under Apps in Windows Settings. No administrator rights are needed.

The exe and `WebView2Loader.dll` always travel together: without the DLL beside it, Windows refuses to start the exe at all (error 0xC0000135), before MoonwakeDock can show any message, and that includes `--install`. When you copy the program anywhere, take both files.
3. Start MoonwakeDock from the Start menu, add a workspace and start a session.

`MoonwakeDock.exe --uninstall` removes it again. The program also runs without installing: just start the exe.

Settings, sessions and stored output live in `%LOCALAPPDATA%\MoonwakeDock`.

## Security notes

- **Agents run as you.** A session is a program started under your Windows account, in bypass-permissions mode by default. It can read, change and delete whatever you can. Start agents only in folders, and with prompts, you trust.
- **Network access is off by default.** The engine listens on this PC only. If you turn on "Let other PCs on my network connect", other PCs must use an encrypted connection (https); plain connections are accepted only from this PC. Each PC makes its own certificate the first time it starts. When you add a machine, compare the fingerprint shown with the one in that PC's Settings; after that your PC refuses any other certificate. Anyone who has a PC's token can still control its sessions, so keep it to networks you trust.
- **The token is the key.** `token.txt` in the data folder gives full control of the engine. Do not share it. The tokens of other machines you add are stored encrypted for your Windows account and never reach the window; it talks to other PCs only through this PC's engine.
- **Provider keys** are encrypted for your Windows account and are never shown again after you save them. Agents you run can still use them, because they run as you.
- **MCP servers** are programs you add; they run with your rights too.

## Build from source

Needs Windows 10 or 11, the Rust toolchain and the WebView2 runtime (part of Windows 11).

```
cargo build --release -p dockd
```

The program is `target\release\MoonwakeDock.exe`; the build puts `WebView2Loader.dll` next to it, and the two belong together. `cargo test -p <crate>` runs one crate's tests.

## Licences

MoonwakeDock's own licence: to be decided before the repository is made public.

The terminal view is [xterm.js](https://github.com/xtermjs/xterm.js) with its fit and WebGL add-ons, MIT licence. The licence text is in `crates/dockd/src/vendor/LICENSE-xterm.txt`.
