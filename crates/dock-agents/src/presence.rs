use serde_json::{json, Value};
use std::{
    io::{self, Read, Write},
    process,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const RESEND: Duration = Duration::from_secs(15);
const HANDSHAKE: u32 = 0;
const FRAME: u32 = 1;
const REPLY_LIMIT: usize = 1 << 20;

type Shown = (String, String);
type Image = Option<(String, String)>;

pub struct Presence {
    updates: Sender<Shown>,
}

impl Presence {
    pub fn start(client_id: &str, image: Option<(&str, &str)>) -> Self {
        Self::start_with(client_id, image, RESEND, connect)
    }

    fn start_with<S: Read + Write>(client_id: &str, image: Option<(&str, &str)>, resend: Duration, connect: impl FnMut() -> io::Result<S> + Send + 'static) -> Self {
        let (updates, queue) = mpsc::channel();
        let client_id = client_id.to_owned();
        let image: Image = image.map(|(key, text)| (key.to_owned(), text.to_owned()));
        thread::spawn(move || run(&client_id, &image, resend, connect, &queue));
        Self { updates }
    }

    pub fn set(&self, details: &str, state: &str) {
        let _ = self.updates.send((details.to_owned(), state.to_owned()));
    }
}

#[cfg(windows)]
fn connect() -> io::Result<std::fs::File> {
    let open = |index: u8| std::fs::OpenOptions::new().read(true).write(true).open(format!(r"\\.\pipe\discord-ipc-{index}"));
    (0..10).find_map(|index| open(index).ok()).ok_or_else(|| io::ErrorKind::NotFound.into())
}

#[cfg(unix)]
fn connect() -> io::Result<std::os::unix::net::UnixStream> {
    let dir = ["XDG_RUNTIME_DIR", "TMPDIR"].iter().find_map(std::env::var_os).unwrap_or_else(|| "/tmp".into());
    let open = |index: u8| std::os::unix::net::UnixStream::connect(std::path::Path::new(&dir).join(format!("discord-ipc-{index}")));
    (0..10).find_map(|index| open(index).ok()).ok_or_else(|| io::ErrorKind::NotFound.into())
}

fn run<S: Read + Write>(client_id: &str, image: &Image, resend: Duration, mut connect: impl FnMut() -> io::Result<S>, queue: &Receiver<Shown>) {
    let started = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
    let (mut wanted, mut shown, mut pipe, mut nonce) = (None::<Shown>, None::<Shown>, None::<S>, 0u64);
    loop {
        match queue.recv_timeout(resend) {
            Ok(update) => {
                wanted = queue.try_iter().last().or(Some(update));
                if wanted == shown {
                    continue;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let Some((details, state)) = &wanted else { continue };
        nonce += 1;
        let sent = show(&mut pipe, &mut connect, client_id, &activity(details, state, image, started), nonce);
        shown = sent.is_ok().then(|| wanted.clone()).flatten();
        if sent.is_err() {
            pipe = None;
        }
    }
}

fn activity(details: &str, state: &str, image: &Image, started: u64) -> Value {
    let mut activity = json!({ "timestamps": { "start": started } });
    if let Some((key, text)) = image {
        activity["assets"] = json!({ "large_image": key, "large_text": text });
    }
    for (key, text) in [("details", details), ("state", state)] {
        if !text.is_empty() {
            activity[key] = json!(text);
        }
    }
    activity
}

fn show<S: Read + Write>(pipe: &mut Option<S>, connect: &mut impl FnMut() -> io::Result<S>, client_id: &str, activity: &Value, nonce: u64) -> io::Result<()> {
    if pipe.is_none() {
        let mut fresh = connect()?;
        exchange(&mut fresh, HANDSHAKE, &json!({ "v": 1, "client_id": client_id }))?;
        *pipe = Some(fresh);
    }
    let command = json!({ "cmd": "SET_ACTIVITY", "args": { "pid": process::id(), "activity": activity }, "nonce": nonce.to_string() });
    exchange(pipe.as_mut().unwrap(), FRAME, &command)
}

fn exchange(pipe: &mut (impl Read + Write), op: u32, payload: &Value) -> io::Result<()> {
    let body = payload.to_string().into_bytes();
    let mut frame = [op.to_le_bytes(), (body.len() as u32).to_le_bytes()].concat();
    frame.extend(body);
    pipe.write_all(&frame)?;
    let mut header = [0u8; 8];
    pipe.read_exact(&mut header)?;
    let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if length > REPLY_LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut reply = vec![0u8; length];
    pipe.read_exact(&mut reply)?;
    let reply: Value = serde_json::from_slice(&reply)?;
    if reply["evt"] == "ERROR" {
        return Err(io::Error::other(reply["data"]["message"].to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::{TcpListener, TcpStream},
        time::Instant,
    };

    fn read_frame(stream: &mut TcpStream) -> io::Result<(u32, Value)> {
        let mut header = [0u8; 8];
        stream.read_exact(&mut header)?;
        let mut body = vec![0u8; u32::from_le_bytes(header[4..].try_into().unwrap()) as usize];
        stream.read_exact(&mut body)?;
        Ok((u32::from_le_bytes(header[..4].try_into().unwrap()), serde_json::from_slice(&body).unwrap()))
    }

    fn reply(stream: &mut TcpStream, payload: &Value) {
        let body = payload.to_string().into_bytes();
        stream.write_all(&[1u32.to_le_bytes().to_vec(), (body.len() as u32).to_le_bytes().to_vec(), body].concat()).unwrap();
    }

    fn fake_discord(listener: TcpListener, frames_per_connection: usize, seen: Sender<(usize, u32, Value)>) {
        thread::spawn(move || {
            for (connection, stream) in listener.incoming().enumerate() {
                let mut stream = stream.unwrap();
                for _ in 0..frames_per_connection {
                    let Ok((op, payload)) = read_frame(&mut stream) else { break };
                    let answer = if payload["args"]["activity"]["details"] == "refuse me" { json!({ "evt": "ERROR", "data": { "message": "no" } }) } else { json!({ "evt": "READY" }) };
                    reply(&mut stream, &answer);
                    if seen.send((connection, op, payload)).is_err() {
                        return;
                    }
                }
            }
        });
    }

    #[test]
    fn presence_shakes_hands_sets_activity_and_reconnects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (seen, frames) = mpsc::channel();
        fake_discord(listener, 3, seen);
        let presence = Presence::start_with("12345", Some(("dock", "MoonwakeDock")), Duration::from_millis(40), move || TcpStream::connect(address));
        presence.set("old", "old");
        presence.set("3 agents working", "1 waiting");
        let next = || frames.recv_timeout(Duration::from_secs(5)).unwrap();

        assert_eq!(next(), (0, HANDSHAKE, json!({ "v": 1, "client_id": "12345" })));
        let (connection, op, command) = next();
        let activity = &command["args"]["activity"];
        assert_eq!((connection, op, &command["cmd"], &command["args"]["pid"]), (0, FRAME, &json!("SET_ACTIVITY"), &json!(process::id())));
        assert!(["old", "3 agents working"].contains(&activity["details"].as_str().unwrap()));
        assert!(activity["timestamps"]["start"].as_u64().unwrap() > 1_700_000_000);
        assert_eq!(activity["assets"], json!({ "large_image": "dock", "large_text": "MoonwakeDock" }));
        assert!(super::activity("a", "b", &None, 1).get("assets").is_none());
        let (_, _, again) = next();
        assert_eq!((&again["args"]["activity"]["details"], &again["args"]["activity"]["state"]), (&json!("3 agents working"), &json!("1 waiting")));
        assert_ne!(again["nonce"], command["nonce"]);

        assert_eq!(next(), (1, HANDSHAKE, json!({ "v": 1, "client_id": "12345" })));
        assert_eq!(next().2["args"]["activity"]["state"], "1 waiting");

        presence.set("refuse me", "");
        let refused = loop {
            let (connection, _, payload) = next();
            if payload["args"]["activity"]["details"] == "refuse me" {
                break (connection, payload);
            }
        };
        assert!(refused.1["args"]["activity"].get("state").is_none());
        let after = loop {
            let (connection, op, _) = next();
            if op == HANDSHAKE {
                break connection;
            }
        };
        assert!(after > refused.0);
    }

    #[test]
    fn set_never_blocks_when_discord_is_closed() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let presence = Presence::start_with("12345", None, Duration::from_millis(20), move || TcpStream::connect(closed));
        let started = Instant::now();
        for count in 0..200 {
            presence.set(&format!("{count} agents working"), "0 waiting");
        }
        assert!(started.elapsed() < Duration::from_millis(200));
        thread::sleep(Duration::from_millis(100));
        presence.set("still fine", "");
        let real = Presence::start("12345", None);
        let started = Instant::now();
        drop(real);
        assert!(started.elapsed() < Duration::from_millis(200));
    }
}
