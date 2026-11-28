use crate::{broken, failure, type_line, App, Caller, Reply};
use axum::{extract::State, http::StatusCode, Extension, Json};
use dock_queue::{Action, Kind, Mode, NewDelivery, Sender, TargetState};
use dock_term::needs_user;
use serde::Deserialize;
use serde_json::json;
use std::time::{Duration, Instant, SystemTime};

const OWNER: &str = "owner";
const TICK: Duration = Duration::from_millis(250);
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
const AFTER_INTERRUPT: Duration = Duration::from_millis(400);

fn clock() -> f64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0.0, |time| time.as_secs_f64())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Outgoing {
    to_session_id: Option<String>,
    text: String,
    mode: Option<String>,
    send_at: Option<serde_json::Value>,
}

fn sender(app: &App, caller: &Caller) -> Result<Sender, crate::Failure> {
    let Some(id) = &caller.0 else { return Ok(Sender { session_id: OWNER.into(), name: "the owner".into(), workspace: String::new() }) };
    let record = app.record(id)?;
    let stored = app.stored.lock().unwrap();
    let workspace = stored.workspaces.iter().find(|workspace| workspace.id == record.workspace_id).map(|workspace| workspace.name.clone()).unwrap_or_default();
    Ok(Sender { session_id: record.id, name: record.name, workspace })
}

fn send(app: &App, caller: &Caller, input: Outgoing, kind: Kind) -> Reply {
    let to = app.target(caller, input.to_session_id)?;
    let mode = match (input.mode.as_deref(), &kind) {
        _ if to == OWNER => Mode::Inbox,
        (Some("now"), _) | (None, Kind::Message) => Mode::Now,
        (Some("when-idle"), _) | (None, Kind::Prompt) => Mode::WhenIdle,
        (Some("inbox"), _) => Mode::Inbox,
        (Some(other), _) => return Err(failure(StatusCode::BAD_REQUEST, format!("unknown mode: {other}"))),
    };
    if to != OWNER {
        app.record(&to)?;
    }
    let send_at = match input.send_at {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(time)) => Some(chrono::DateTime::parse_from_rfc3339(&time).map_err(|_| failure(StatusCode::BAD_REQUEST, "sendAt is seconds since 1970 or a time like 2026-11-28T21:30:00+01:00"))?.timestamp() as f64),
        Some(other) => Some(other.as_f64().ok_or_else(|| failure(StatusCode::BAD_REQUEST, "sendAt is a number or a time"))?),
    };
    let id = app.queue.lock().unwrap().push(clock(), sender(app, caller)?, NewDelivery { kind, mode, send_at, to, text: input.text }).map_err(|why| failure(StatusCode::TOO_MANY_REQUESTS, why))?;
    app.save_queue().map_err(broken)?;
    Ok(Json(json!({ "id": id, "state": "waiting" })))
}

pub async fn prompt(State(app): State<App>, Extension(caller): Extension<Caller>, Json(input): Json<Outgoing>) -> Reply {
    send(&app, &caller, input, Kind::Prompt)
}

pub async fn message(State(app): State<App>, Extension(caller): Extension<Caller>, Json(input): Json<Outgoing>) -> Reply {
    send(&app, &caller, input, Kind::Message)
}

pub async fn notify(State(app): State<App>, Extension(caller): Extension<Caller>, Json(mut input): Json<Outgoing>) -> Reply {
    input.to_session_id = Some(OWNER.into());
    send(&app, &caller, input, Kind::Message)
}

pub async fn inbox(State(app): State<App>, Extension(caller): Extension<Caller>) -> Reply {
    let me = caller.0.as_deref().unwrap_or(OWNER);
    let mut queue = app.queue.lock().unwrap();
    let waiting: Vec<_> = queue.inbox(me).into_iter().filter(|delivery| !delivery.read).cloned().collect();
    let unread = json!(waiting);
    let ids: Vec<u64> = waiting.iter().map(|delivery| delivery.id).collect();
    for id in ids {
        queue.mark_read(id);
    }
    drop(queue);
    app.save_queue().map_err(broken)?;
    Ok(Json(unread))
}

pub async fn sent(State(app): State<App>, Extension(caller): Extension<Caller>) -> Reply {
    Ok(Json(json!(app.queue.lock().unwrap().sent(caller.0.as_deref().unwrap_or(OWNER)))))
}

pub async fn run(app: App) {
    let mut pruned = Instant::now();
    loop {
        tokio::time::sleep(TICK).await;
        if pruned.elapsed() > PRUNE_EVERY {
            pruned = Instant::now();
            if app.queue.lock().unwrap().prune(clock()) > 0 {
                let _ = app.save_queue();
            }
        }
        let terminals: Vec<_> = app.terminals.lock().unwrap().iter().map(|(id, terminal)| (id.clone(), terminal.clone())).collect();
        for (id, terminal) in terminals {
            let idle = terminal.seconds_since_output();
            let target = TargetState {
                turn_working: app.turn_working(&id, idle),
                session_id: id,
                live: terminal.exit_code().is_none(),
                seconds_since_output: idle,
                needs_user: needs_user(&terminal.screen_text()),
            };
            let actions = app.queue.lock().unwrap().due(clock(), &target);
            for action in actions {
                let (delivery, text, interrupt) = match action {
                    Action::Type { id, text, .. } => (id, text, false),
                    Action::InterruptThenType { id, text, .. } => (id, text, true),
                };
                let mut typed = Ok(());
                if interrupt {
                    typed = terminal.write(b"\x1b");
                    tokio::time::sleep(AFTER_INTERRUPT).await;
                }
                if typed.is_ok() {
                    typed = type_line(&terminal, &text).await;
                }
                if let Err(error) = typed {
                    app.queue.lock().unwrap().fail(delivery, &error.to_string());
                }
                let _ = app.save_queue();
            }
        }
    }
}
