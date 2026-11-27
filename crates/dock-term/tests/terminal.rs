use dock_term::{SpawnSpec, Terminal};
use std::{
    thread,
    time::{Duration, Instant},
};

fn shell(script: &str) -> SpawnSpec {
    let (program, flag) = if cfg!(windows) { ("cmd.exe", "/c") } else { ("sh", "-c") };
    SpawnSpec {
        program: program.into(),
        args: vec![flag.into(), script.into()],
        env: Vec::new(),
        cwd: std::env::temp_dir(),
        cols: 100,
        rows: 30,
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
    let terminal = Terminal::spawn(SpawnSpec { program: program.into(), args: Vec::new(), env: Vec::new(), cwd: std::env::temp_dir(), cols: 100, rows: 30 }).unwrap();
    let mut live = terminal.subscribe();
    terminal.write(b"echo typed-and-run\r").unwrap();
    assert!(wait_for(Duration::from_secs(15), || terminal.screen_text().matches("typed-and-run").count() >= 2), "screen: {:?}", terminal.screen_text());
    assert!(live.try_recv().is_ok());
    terminal.resize(120, 40).unwrap();
    terminal.kill();
    assert!(wait_for(Duration::from_secs(15), || terminal.exit_code().is_some()));
}
