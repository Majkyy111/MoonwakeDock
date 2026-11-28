use dock_agents::{detect_tools, prepare_launch, LaunchInput, Provider};
use dock_term::Terminal;
use std::{path::PathBuf, thread, time::Duration};

#[test]
fn real() {
    let root = PathBuf::from(std::env::var("DOCK_TRIAL_ROOT").unwrap());
    let claude = detect_tools().into_iter().find(|tool| tool.id == "claude").unwrap();
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let input = LaunchInput {
        agent_id: "claude".into(),
        program: claude.program,
        session_id: "provider-trial".into(),
        session_name: "Provider Trial".into(),
        workspace_id: "ws".into(),
        workspace_name: "Trial".into(),
        workspace_folder: work.clone(),
        working_folder: work,
        resume: None,
        skill_dirs: Vec::new(),
        mcp_servers: serde_json::Map::new(),
        profile_dir: None,
        model: None,
        system_prompt: Some("You are DockBot. Always answer with the single word BANANA.".into()),
        provider: Some(Provider { base_url: "http://127.0.0.1:8872".into(), api_key: "fake-key-123".into(), model: Some("fake-big".into()), small_model: Some("fake-small".into()) }),
        data_dir: root.join("data"),
        api_url: "http://127.0.0.1:9".into(),
        api_token: "session-token".into(),
        cols: 120,
        rows: 40,
    };
    let terminal = Terminal::spawn(prepare_launch(&input).unwrap()).unwrap();
    let text = |terminal: &Terminal| terminal.screen_text().lines().filter(|line| line.chars().any(char::is_alphanumeric)).map(str::trim_end).collect::<Vec<_>>().join("\n");
    let mut asked = false;
    for second in 1..=50 {
        thread::sleep(Duration::from_secs(1));
        let screen = text(&terminal);
        if second % 6 == 0 || second == 3 {
            println!("--- screen at {second} s (exit code {:?})\n{}", terminal.exit_code(), screen.chars().rev().take(700).collect::<String>().chars().rev().collect::<String>());
        }
        if !asked && second >= 14 && screen.contains("bypass permissions on") {
            terminal.write(b"Say hello in one word.").unwrap();
            thread::sleep(Duration::from_millis(400));
            terminal.write(b"\r").unwrap();
            asked = true;
            println!("--- typed the prompt at {second} s");
        }
        if asked && screen.contains("FAKE-PROVIDER-OK") {
            println!("--- the fake provider's reply is on screen at {second} s");
            break;
        }
    }
    println!("--- final screen\n{}", text(&terminal).chars().rev().take(900).collect::<String>().chars().rev().collect::<String>());
    terminal.kill();
}
