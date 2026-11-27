use dock_queue::{Action, Kind, Mode, NewDelivery, Queue, Sender, State, TargetState};

fn avery() -> Sender {
    Sender { session_id: "s-avery".into(), name: "Avery Hayes".into(), workspace: "Personal Projects".into() }
}

fn send(queue: &mut Queue, now: f64, kind: Kind, mode: Mode, text: &str) -> u64 {
    queue.push(now, avery(), NewDelivery { kind, mode, send_at: None, to: "s-elias".into(), text: text.into() }).unwrap()
}

fn elias(seconds_since_output: f64) -> TargetState {
    TargetState { session_id: "s-elias".into(), live: true, seconds_since_output, needs_user: false, turn_working: None }
}

fn typed_ids(actions: &[Action]) -> Vec<u64> {
    actions.iter().map(|action| match action {
        Action::Type { id, .. } | Action::InterruptThenType { id, .. } => *id,
    }).collect()
}

#[test]
fn when_idle_prompt_waits_for_busy_to_clear_plus_grace_and_carries_the_sender_line() {
    let mut queue = Queue::default();
    let id = send(&mut queue, 0.0, Kind::Prompt, Mode::WhenIdle, "build it");
    assert!(queue.due(1.0, &elias(1.0)).is_empty());
    assert!(queue.due(2.0, &elias(4.2)).is_empty());
    let actions = queue.due(3.0, &elias(4.6));
    assert_eq!(actions, vec![Action::Type {
        id,
        to: "s-elias".into(),
        text: "[Prompt from agent Avery Hayes (session s-avery, workspace Personal Projects). Reply through the Agent Harbor API if a response is needed.]\nbuild it".into(),
    }]);
    assert_eq!(queue.sent("s-avery")[0].state, State::Delivered);
    assert!(queue.due(4.0, &elias(9.0)).is_empty());
}

#[test]
fn messages_interrupt_a_busy_target_and_prompts_now_type_without_interrupting() {
    let mut queue = Queue::default();
    let message = send(&mut queue, 0.0, Kind::Message, Mode::Now, "stop");
    let prompt = send(&mut queue, 0.0, Kind::Prompt, Mode::Now, "go");
    assert!(matches!(&queue.due(0.0, &elias(0.5))[..], [Action::InterruptThenType { id, .. }] if *id == message));
    assert!(matches!(&queue.due(0.1, &elias(0.1))[..], [Action::Type { id, .. }] if *id == prompt));
}

#[test]
fn one_delivery_per_turn_needs_user_and_dead_targets_block() {
    let mut queue = Queue::default();
    let first = send(&mut queue, 0.0, Kind::Prompt, Mode::WhenIdle, "one");
    let second = send(&mut queue, 0.0, Kind::Prompt, Mode::WhenIdle, "two");
    assert!(queue.due(1.0, &TargetState { needs_user: true, ..elias(30.0) }).is_empty());
    assert!(queue.due(1.0, &TargetState { live: false, ..elias(30.0) }).is_empty());
    assert_eq!(typed_ids(&queue.due(1.0, &elias(30.0))), vec![first]);
    assert!(queue.due(3.0, &elias(30.0)).is_empty());
    assert_eq!(typed_ids(&queue.due(6.0, &elias(30.0))), vec![second]);
}

#[test]
fn send_at_schedules_and_the_ten_minute_expiry_sends_messages_to_the_inbox() {
    let mut queue = Queue::default();
    let later = queue.push(0.0, avery(), NewDelivery { kind: Kind::Prompt, mode: Mode::WhenIdle, send_at: Some(100.0), to: "s-elias".into(), text: "later".into() }).unwrap();
    assert!(queue.due(50.0, &elias(30.0)).is_empty());
    assert_eq!(typed_ids(&queue.due(100.0, &elias(30.0))), vec![later]);
    let prompt = send(&mut queue, 200.0, Kind::Prompt, Mode::WhenIdle, "late prompt");
    let message = send(&mut queue, 200.0, Kind::Message, Mode::WhenIdle, "late note");
    assert!(queue.due(801.0, &elias(1.0)).is_empty());
    let sent = queue.sent("s-avery");
    assert!(sent.iter().filter(|d| d.id == prompt || d.id == message).all(|d| d.state == State::Expired));
    assert_eq!(queue.inbox("s-elias").iter().map(|d| d.id).collect::<Vec<_>>(), vec![message]);
}

#[test]
fn inbox_mode_fail_and_mark_read() {
    let mut queue = Queue::default();
    let note = send(&mut queue, 0.0, Kind::Message, Mode::Inbox, "fyi");
    let typed = send(&mut queue, 0.0, Kind::Message, Mode::Now, "now");
    assert_eq!(typed_ids(&queue.due(0.0, &elias(30.0))), vec![typed]);
    queue.fail(typed, "terminal closed");
    let inbox = queue.inbox("s-elias");
    assert_eq!(inbox.iter().map(|d| (d.id, d.read)).collect::<Vec<_>>(), vec![(note, false), (typed, false)]);
    assert_eq!(inbox[1].state, State::Failed("terminal closed".into()));
    assert!(queue.mark_read(note));
    assert!(queue.inbox("s-elias")[0].read);
    assert!(!queue.mark_read(999));
}

#[test]
fn limits_twenty_per_minute_and_five_waiting_per_agent() {
    let mut queue = Queue::default();
    for _ in 0..5 {
        send(&mut queue, 0.0, Kind::Prompt, Mode::WhenIdle, "x");
    }
    let to_elias = |text: &str| NewDelivery { kind: Kind::Prompt, mode: Mode::WhenIdle, send_at: None, to: "s-elias".into(), text: text.into() };
    assert!(queue.push(0.0, avery(), to_elias("sixth")).unwrap_err().contains("5 waiting"));
    for n in 0..15 {
        let to = format!("s-other-{n}");
        queue.push(1.0, avery(), NewDelivery { to, ..to_elias("y") }).unwrap();
    }
    assert!(queue.push(2.0, avery(), NewDelivery { to: "s-new".into(), ..to_elias("z") }).unwrap_err().contains("20 deliveries"));
    assert!(queue.push(61.0, avery(), NewDelivery { to: "s-new".into(), ..to_elias("z") }).is_ok());
}

#[test]
fn queue_round_trips_through_json() {
    let mut queue = Queue::default();
    send(&mut queue, 0.0, Kind::Message, Mode::Inbox, "saved");
    let saved = serde_json::to_string(&queue).unwrap();
    assert_eq!(serde_json::from_str::<Queue>(&saved).unwrap(), queue);
}

#[test]
fn hook_turn_state_replaces_the_output_clock_and_keeps_the_grace() {
    let mut queue = Queue::default();
    let hooked = |working: bool, seconds_since_output: f64| TargetState { turn_working: Some(working), ..elias(seconds_since_output) };
    let prompt = send(&mut queue, 0.0, Kind::Prompt, Mode::WhenIdle, "after the turn");
    assert!(queue.due(1.0, &hooked(true, 60.0)).is_empty());
    assert!(queue.due(2.0, &hooked(false, 0.2)).is_empty());
    assert_eq!(typed_ids(&queue.due(3.0, &hooked(false, 0.6))), vec![prompt]);
    let message = send(&mut queue, 10.0, Kind::Message, Mode::Now, "heads up");
    assert!(matches!(&queue.due(10.0, &hooked(true, 30.0))[..], [Action::InterruptThenType { id, .. }] if *id == message));
}

#[test]
fn prune_drops_old_finished_deliveries_and_old_read_inbox_items() {
    let mut queue = Queue::default();
    let day = 86_400.0;
    let delivered = send(&mut queue, 0.0, Kind::Prompt, Mode::Now, "done");
    queue.due(0.0, &elias(30.0));
    let read_note = send(&mut queue, 0.0, Kind::Message, Mode::Inbox, "read");
    let unread_note = send(&mut queue, 0.0, Kind::Message, Mode::Inbox, "unread");
    let waiting = queue.push(0.0, avery(), NewDelivery { kind: Kind::Prompt, mode: Mode::WhenIdle, send_at: Some(30.0 * day), to: "s-elias".into(), text: "later".into() }).unwrap();
    queue.mark_read(read_note);
    let ids = |queue: &Queue| queue.sent("s-avery").iter().map(|d| d.id).collect::<Vec<_>>();
    assert_eq!(queue.prune(day - 1.0), 0);
    assert_eq!(queue.prune(day + 1.0), 1);
    assert!(!ids(&queue).contains(&delivered));
    assert_eq!(queue.prune(8.0 * day), 1);
    assert_eq!(ids(&queue), vec![unread_note, waiting]);
}
