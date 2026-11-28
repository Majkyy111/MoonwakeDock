use serde::{Deserialize, Serialize};

pub const BUSY_SECONDS: f64 = 4.0;
pub const IDLE_GRACE_SECONDS: f64 = 0.5;
pub const EXPIRY_SECONDS: f64 = 600.0;
pub const DELIVERIES_PER_MINUTE: usize = 20;
pub const WAITING_PER_AGENT: usize = 5;
pub const DONE_KEPT_SECONDS: f64 = 86_400.0;
pub const READ_INBOX_KEPT_SECONDS: f64 = 7.0 * 86_400.0;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Prompt,
    Message,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Now,
    WhenIdle,
    Inbox,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum State {
    Waiting,
    Delivered,
    Failed(String),
    Expired,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Sender {
    pub session_id: String,
    pub name: String,
    pub workspace: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Delivery {
    pub id: u64,
    pub from: Sender,
    pub to: String,
    pub text: String,
    pub kind: Kind,
    pub mode: Mode,
    pub created: f64,
    pub send_at: Option<f64>,
    pub state: State,
    pub delivered_at: Option<f64>,
    pub in_inbox: bool,
    pub read: bool,
}

impl Delivery {
    fn starts(&self) -> f64 {
        self.send_at.unwrap_or(self.created).max(self.created)
    }

    pub fn typed_text(&self) -> String {
        let kind = match self.kind {
            Kind::Prompt => "Prompt",
            Kind::Message => "Message",
        };
        let Sender { session_id, name, workspace } = &self.from;
        if session_id == "owner" {
            return self.text.clone();
        }
        format!("[{kind} from agent {name} (session {session_id}, workspace {workspace}). Reply through the Agent Harbor API if a response is needed.]\n{}", self.text)
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct NewDelivery {
    pub kind: Kind,
    pub mode: Mode,
    pub send_at: Option<f64>,
    pub to: String,
    pub text: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct TargetState {
    pub session_id: String,
    pub live: bool,
    pub seconds_since_output: f64,
    pub needs_user: bool,
    pub turn_working: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum Action {
    Type { id: u64, to: String, text: String },
    InterruptThenType { id: u64, to: String, text: String },
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
pub struct Queue {
    next_id: u64,
    deliveries: Vec<Delivery>,
}

impl Queue {
    pub fn push(&mut self, now: f64, from: Sender, new: NewDelivery) -> Result<u64, String> {
        let sent_last_minute = self.deliveries.iter().filter(|d| d.from.session_id == from.session_id && now - d.created < 60.0).count();
        if sent_last_minute >= DELIVERIES_PER_MINUTE {
            return Err(format!("limit: {DELIVERIES_PER_MINUTE} deliveries per minute"));
        }
        let waiting = self.deliveries.iter().filter(|d| d.to == new.to && d.state == State::Waiting).count();
        if new.mode != Mode::Inbox && waiting >= WAITING_PER_AGENT {
            return Err(format!("limit: {WAITING_PER_AGENT} waiting for {}", new.to));
        }
        self.next_id += 1;
        let to_inbox = new.mode == Mode::Inbox;
        self.deliveries.push(Delivery {
            id: self.next_id,
            from,
            to: new.to,
            text: new.text,
            kind: new.kind,
            mode: new.mode,
            created: now,
            send_at: new.send_at,
            state: if to_inbox { State::Delivered } else { State::Waiting },
            delivered_at: to_inbox.then_some(now),
            in_inbox: to_inbox,
            read: false,
        });
        Ok(self.next_id)
    }

    pub fn due(&mut self, now: f64, target: &TargetState) -> Vec<Action> {
        for delivery in self.deliveries.iter_mut().filter(|d| d.state == State::Waiting && now - d.starts() > EXPIRY_SECONDS) {
            delivery.state = State::Expired;
            delivery.in_inbox = delivery.kind == Kind::Message;
        }
        if !target.live || target.needs_user {
            return Vec::new();
        }
        let (busy, settled) = match target.turn_working {
            Some(working) => (working, !working && target.seconds_since_output >= IDLE_GRACE_SECONDS),
            None => (target.seconds_since_output < BUSY_SECONDS, target.seconds_since_output >= BUSY_SECONDS + IDLE_GRACE_SECONDS),
        };
        let last_typed = self.deliveries.iter().filter(|d| d.to == target.session_id && !d.in_inbox).filter_map(|d| d.delivered_at).fold(f64::MIN, f64::max);
        let recently_typed = now - last_typed < BUSY_SECONDS + IDLE_GRACE_SECONDS;
        let Some(delivery) = self.deliveries.iter_mut().find(|d| {
            d.to == target.session_id && d.state == State::Waiting && d.starts() <= now && (d.mode == Mode::Now || (settled && !recently_typed))
        }) else {
            return Vec::new();
        };
        delivery.state = State::Delivered;
        delivery.delivered_at = Some(now);
        let (id, to, text) = (delivery.id, delivery.to.clone(), delivery.typed_text());
        vec![if busy && delivery.kind == Kind::Message { Action::InterruptThenType { id, to, text } } else { Action::Type { id, to, text } }]
    }

    pub fn fail(&mut self, id: u64, reason: &str) {
        if let Some(delivery) = self.deliveries.iter_mut().find(|d| d.id == id) {
            delivery.state = State::Failed(reason.into());
            delivery.delivered_at = None;
            delivery.in_inbox = delivery.kind == Kind::Message;
        }
    }

    pub fn prune(&mut self, now: f64) -> usize {
        let before = self.deliveries.len();
        self.deliveries.retain(|d| {
            let age = now - d.created;
            match (d.in_inbox, &d.state) {
                (true, _) => !d.read || age <= READ_INBOX_KEPT_SECONDS,
                (false, State::Waiting) => true,
                (false, _) => age <= DONE_KEPT_SECONDS,
            }
        });
        before - self.deliveries.len()
    }

    pub fn inbox(&self, to: &str) -> Vec<&Delivery> {
        self.deliveries.iter().filter(|d| d.to == to && d.in_inbox).collect()
    }

    pub fn mark_read(&mut self, id: u64) -> bool {
        self.deliveries.iter_mut().find(|d| d.id == id && d.in_inbox).map(|d| d.read = true).is_some()
    }

    pub fn sent(&self, from: &str) -> Vec<&Delivery> {
        self.deliveries.iter().filter(|d| d.from.session_id == from).collect()
    }
}
