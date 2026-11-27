use dock_term::{keys_to_bytes, needs_user, read_history_tail, History, SpawnSpec, Terminal};
use std::{
    thread,
    time::{Duration, Instant},
};

fn shell(script: &str) -> SpawnSpec {
    let (program, flag) = if cfg!(windows) { ("cmd.exe", "/c") } else { ("sh", "-c") };
    SpawnSpec {
        program: program.into(),
        args: vec![flag.into(), script.into()],
        cwd: std::env::temp_dir(),
        cols: 100,
        rows: 30,
        ..Default::default()
    }
}

fn wait_for(limit: Duration, done: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if done() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn output_reaches_the_screen_and_the_exit_code_is_reported() {
    let terminal = Terminal::spawn(shell("echo dock-says-hello")).unwrap();
    assert!(wait_for(Duration::from_secs(15), || terminal.screen_text().contains("dock-says-hello")), "screen: {:?}", terminal.screen_text());
    assert!(wait_for(Duration::from_secs(15), || terminal.exit_code() == Some(0)));
    assert!(terminal.seconds_since_output() < 30.0);
}

#[test]
fn typed_input_is_run_by_the_shell() {
    let program = if cfg!(windows) { "cmd.exe" } else { "sh" };
    let terminal = Terminal::spawn(SpawnSpec { program: program.into(), cwd: std::env::temp_dir(), cols: 100, rows: 30, ..Default::default() }).unwrap();
    let mut live = terminal.subscribe();
    terminal.write(b"echo typed-and-run\r").unwrap();
    assert!(wait_for(Duration::from_secs(15), || terminal.screen_text().matches("typed-and-run").count() >= 2), "screen: {:?}", terminal.screen_text());
    assert!(live.try_recv().is_ok());
    terminal.resize(120, 40).unwrap();
    terminal.kill();
    assert!(wait_for(Duration::from_secs(15), || terminal.exit_code().is_some()));
}

#[test]
fn scrollback_keeps_lines_that_left_the_screen() {
    let script = if cfg!(windows) { "for /l %i in (1,1,60) do @echo line-%i" } else { "for i in $(seq 1 60); do echo line-$i; done" };
    let terminal = Terminal::spawn(shell(script)).unwrap();
    assert!(wait_for(Duration::from_secs(15), || terminal.exit_code().is_some() && terminal.screen_text().contains("line-60")));
    let all = terminal.scrollback_text(200);
    assert!(all.lines().any(|line| line.trim() == "line-1"), "scrollback: {all:?}");
    assert!(!terminal.screen_text().lines().any(|line| line.trim() == "line-1"));
    let tail = terminal.scrollback_text(5);
    assert!(tail.lines().count() <= 5 && tail.contains("line-60"), "tail: {tail:?}");
}

#[test]
fn title_and_formatted_snapshot_redraw_the_screen() {
    let script = if cfg!(windows) { "title dock-title& echo snapshot-text" } else { "printf '\\033]0;dock-title\\007'; echo snapshot-text" };
    let terminal = Terminal::spawn(shell(script)).unwrap();
    assert!(wait_for(Duration::from_secs(15), || terminal.screen_text().contains("snapshot-text") && terminal.title().is_some()), "title: {:?}", terminal.title());
    assert_eq!(terminal.title().as_deref(), Some("dock-title"));
    let snapshot = terminal.snapshot_formatted();
    assert!(snapshot.starts_with(b"]2;dock-title"));
    let mut late_client = vt100::Parser::new(30.try_into().unwrap(), 100.try_into().unwrap(), 0);
    late_client.process(&snapshot);
    assert_eq!(late_client.screen().contents(), terminal.screen_text());
}

#[test]
fn key_names_become_terminal_bytes() {
    let keys = |names: &[&str]| keys_to_bytes(&names.iter().map(|name| name.to_string()).collect::<Vec<_>>());
    assert_eq!(keys(&["enter", "esc", "tab", "shift+tab"]).unwrap(), b"\r\x1b\t\x1b[Z");
    assert_eq!(keys(&["up", "down", "right", "left", "backspace"]).unwrap(), b"\x1b[A\x1b[B\x1b[C\x1b[D\x7f");
    assert_eq!(keys(&["ctrl+c", "Ctrl+D", "ctrl+z", "y", "Y", "1"]).unwrap(), b"\x03\x04\x1ayY1");
    assert!(keys(&["ctrl+1"]).is_err());
    assert!(keys(&["enter", "hyperspace"]).unwrap_err().contains("hyperspace"));
}

#[test]
fn prompts_waiting_on_the_user_are_detected() {
    for waiting in [
        "Do you want to proceed?\n❯ 1. Yes\n  2. No",
        "Would you like to run the following command?",
        "Overwrite file? [y/N]",
        "Enter to select · ↑/↓ to navigate · Esc to cancel",
        "Allow once   Allow always   Deny",
    ] {
        assert!(needs_user(waiting), "{waiting:?}");
    }
    for busy in ["✻ Thinking… (esc to interrupt)", "> ", "Compiling dock-term v0.1.0"] {
        assert!(!needs_user(busy), "{busy:?}");
    }
}

#[test]
fn history_ring_keeps_the_newest_bytes_under_the_cap() {
    let dir = std::env::temp_dir().join(format!("dock-term-history-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ring.log");
    let mut history = History::open(&path, 20).unwrap();
    for chunk in [b"0123456789".as_slice(), b"abcdefghij", b"KLMNOPQRST", b"uvw"] {
        history.append(chunk).unwrap();
    }
    assert_eq!(read_history_tail(&path, 100).unwrap(), b"KLMNOPQRSTuvw");
    assert_eq!(read_history_tail(&path, 5).unwrap(), b"STuvw");
    drop(history);
    History::open(&path, 20).unwrap().append(b"xyz").unwrap();
    assert_eq!(read_history_tail(&path, 100).unwrap(), b"KLMNOPQRSTuvwxyz");
    assert!(read_history_tail(&dir.join("missing.log"), 10).unwrap().is_empty());

    let recorded = dir.join("terminal.log");
    let terminal = Terminal::spawn_recording(shell("echo recorded-to-disk"), &recorded, 1 << 20).unwrap();
    assert!(wait_for(Duration::from_secs(15), || terminal.exit_code().is_some() && String::from_utf8_lossy(&read_history_tail(&recorded, 4096).unwrap()).contains("recorded-to-disk")));
    drop(terminal);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn removed_variables_are_not_inherited() {
    std::env::set_var("DOCK_REMOVE_ME", "inherited-value");
    let script = if cfg!(windows) { "echo [%DOCK_REMOVE_ME%] [%DOCK_KEEP_ME%]" } else { "echo \"[$DOCK_REMOVE_ME] [$DOCK_KEEP_ME]\"" };
    let spec = SpawnSpec { env: vec![("DOCK_KEEP_ME".into(), "added-value".into())], env_remove: vec!["DOCK_REMOVE_ME".into()], ..shell(script) };
    let terminal = Terminal::spawn(spec).unwrap();
    assert!(wait_for(Duration::from_secs(15), || terminal.exit_code().is_some() && terminal.screen_text().contains("added-value")), "screen: {:?}", terminal.screen_text());
    assert!(!terminal.screen_text().contains("inherited-value"), "screen: {:?}", terminal.screen_text());
}
