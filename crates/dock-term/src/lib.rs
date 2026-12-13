mod history;

use bytes::Bytes;
pub use history::{read_history_tail, History};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use regex::Regex;
use std::{
    io::{self, Read, Write},
    num::NonZeroU16,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    thread,
    time::Instant,
};
use tokio::sync::broadcast;

const SCROLLBACK_LINES: usize = 1000;
const CURSOR_QUERY: &[u8] = b"\x1b[6n";

fn read_answering_cursor_queries(parser: &mut vt100::Parser<Title>, chunk: &[u8]) -> Vec<u8> {
    let mut replies = Vec::new();
    let mut rest = chunk;
    while let Some(at) = rest.windows(CURSOR_QUERY.len()).position(|window| window == CURSOR_QUERY) {
        let (asked, after) = rest.split_at(at + CURSOR_QUERY.len());
        parser.process(asked);
        let (row, column) = parser.screen().cursor_position();
        replies.extend_from_slice(format!("\x1b[{};{}R", row + 1, column + 1).as_bytes());
        rest = after;
    }
    parser.process(rest);
    replies
}

#[derive(Default)]
pub struct SpawnSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
}

pub struct Terminal {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    parser: Arc<Mutex<vt100::Parser<Title>>>,
    last_output: Arc<Mutex<Instant>>,
    output: broadcast::Sender<Bytes>,
}

fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }
}

fn nonzero(value: u16) -> io::Result<NonZeroU16> {
    NonZeroU16::new(value).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "terminal size must be above zero"))
}

#[derive(Default)]
struct Title(Option<String>);

impl vt100::Callbacks for Title {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.0 = Some(String::from_utf8_lossy(title).into_owned()).filter(|title| !title.is_empty());
    }
}

impl Terminal {
    pub fn spawn(spec: SpawnSpec) -> io::Result<Terminal> {
        Self::start(spec, None)
    }

    pub fn spawn_recording(spec: SpawnSpec, history_path: &Path, cap_bytes: u64) -> io::Result<Terminal> {
        Self::start(spec, Some(History::open(history_path, cap_bytes)?))
    }

    fn start(spec: SpawnSpec, mut history: Option<History>) -> io::Result<Terminal> {
        let (rows, cols) = (nonzero(spec.rows)?, nonzero(spec.cols)?);
        let pair = native_pty_system().openpty(size(spec.cols, spec.rows)).map_err(other)?;
        let mut command = CommandBuilder::new(&spec.program);
        command.args(&spec.args);
        command.cwd(&spec.cwd);
        for key in &spec.env_remove {
            command.env_remove(key);
        }
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        let child = pair.slave.spawn_command(command).map_err(other)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().map_err(other)?;
        let writer = Arc::new(Mutex::new(pair.master.take_writer().map_err(other)?));
        let parser = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(rows, cols, SCROLLBACK_LINES, Title::default())));
        let last_output = Arc::new(Mutex::new(Instant::now()));
        let (output, _) = broadcast::channel(256);
        thread::spawn({
            let (writer, parser, last_output, output) = (writer.clone(), parser.clone(), last_output.clone(), output.clone());
            move || {
                let mut buffer = [0u8; 16384];
                while let Ok(read) = reader.read(&mut buffer) {
                    if read == 0 {
                        break;
                    }
                    let chunk = &buffer[..read];
                    let replies = read_answering_cursor_queries(&mut parser.lock().unwrap(), chunk);
                    if !replies.is_empty() {
                        let _ = writer.lock().unwrap().write_all(&replies);
                    }
                    if let Some(history) = &mut history {
                        let _ = history.append(chunk);
                    }
                    *last_output.lock().unwrap() = Instant::now();
                    let _ = output.send(Bytes::copy_from_slice(chunk));
                }
            }
        });
        Ok(Terminal { master: Mutex::new(pair.master), writer, child: Mutex::new(child), parser, last_output, output })
    }

    pub fn write(&self, bytes: &[u8]) -> io::Result<()> {
        let mut writer = self.writer.lock().unwrap();
        writer.write_all(bytes)?;
        writer.flush()
    }

    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let (rows_nonzero, cols_nonzero) = (nonzero(rows)?, nonzero(cols)?);
        self.master.lock().unwrap().resize(size(cols, rows)).map_err(other)?;
        self.parser.lock().unwrap().set_size(rows_nonzero, cols_nonzero);
        Ok(())
    }

    pub fn screen_text(&self) -> String {
        self.parser.lock().unwrap().screen().contents()
    }

    pub fn scrollback_text(&self, lines: usize) -> String {
        let mut parser = self.parser.lock().unwrap();
        let screen = parser.screen_mut();
        let cols = screen.size().1.get();
        screen.set_scrollback(lines);
        let history = screen.scrollback();
        let mut text: Vec<String> = (1..=history)
            .rev()
            .map(|offset| {
                screen.set_scrollback(offset);
                screen.rows(0, cols).next().unwrap_or_default()
            })
            .collect();
        screen.set_scrollback(0);
        text.extend(screen.rows(0, cols));
        while text.last().is_some_and(|line| line.trim().is_empty()) {
            text.pop();
        }
        text.drain(..text.len().saturating_sub(lines));
        text.join("\n")
    }

    pub fn snapshot_formatted(&self) -> Vec<u8> {
        let parser = self.parser.lock().unwrap();
        let title = parser.callbacks().0.as_deref().map(|title| format!("]2;{title}")).unwrap_or_default();
        (title + &parser.screen().state_formatted()).into_bytes()
    }

    pub fn title(&self) -> Option<String> {
        self.parser.lock().unwrap().callbacks().0.clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Bytes> {
        self.output.subscribe()
    }

    pub fn seconds_since_output(&self) -> f64 {
        self.last_output.lock().unwrap().elapsed().as_secs_f64()
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.child.lock().unwrap().try_wait().ok().flatten().map(|status| status.exit_code() as i32)
    }

    pub fn kill(&self) {
        let _ = self.child.lock().unwrap().kill();
    }
}

fn key_bytes(key: &str) -> Option<Vec<u8>> {
    let named: &[u8] = match key {
        "enter" | "return" => b"\r",
        "esc" | "escape" => b"\x1b",
        "tab" => b"\t",
        "shift+tab" => b"\x1b[Z",
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        "backspace" => b"\x7f",
        "delete" => b"\x1b[3~",
        "home" => b"\x1b[H",
        "end" => b"\x1b[F",
        "pageup" => b"\x1b[5~",
        "pagedown" => b"\x1b[6~",
        "space" => b" ",
        _ => {
            return match key.strip_prefix("ctrl+").map(str::as_bytes) {
                Some([letter]) if letter.is_ascii_lowercase() => Some(vec![letter & 0x1f]),
                Some(_) => None,
                None => (key.chars().count() == 1).then(|| key.as_bytes().to_vec()),
            };
        }
    };
    Some(named.to_vec())
}

pub fn keys_to_bytes(keys: &[String]) -> Result<Vec<u8>, String> {
    keys.iter().try_fold(Vec::new(), |mut bytes, key| {
        let lower = key.to_lowercase();
        let name = if lower.chars().count() == 1 { key } else { &lower };
        bytes.extend(key_bytes(name).ok_or_else(|| format!("unknown key: {key}"))?);
        Ok(bytes)
    })
}

static NEEDS_USER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)do you want to|would you like to|[\[(]y/n[\])]|esc to cancel|enter to (select|confirm)|press enter to continue|allow (once|always)|do you trust|authorization code|^\s*❯\s*1\.\s*yes").unwrap()
});

pub fn needs_user(screen: &str) -> bool {
    NEEDS_USER.is_match(screen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_queries_get_the_position_at_the_moment_they_were_asked() {
        let mut parser = vt100::Parser::new_with_callbacks(nonzero(24).unwrap(), nonzero(80).unwrap(), 0, Title::default());
        let replies = read_answering_cursor_queries(&mut parser, b"ab\r\ncd\x1b[6nef\x1b[6n");
        assert_eq!(replies, b"\x1b[2;3R\x1b[2;5R");
        assert_eq!(parser.screen().contents(), "ab\ncdef");
        assert!(read_answering_cursor_queries(&mut parser, b"plain output").is_empty());
        assert_eq!(read_answering_cursor_queries(&mut parser, b"\x1b[H\x1b[6n"), b"\x1b[1;1R");
    }
}
