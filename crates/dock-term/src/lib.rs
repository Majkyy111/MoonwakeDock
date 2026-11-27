use bytes::Bytes;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::Instant,
};
use tokio::sync::broadcast;

const SCROLLBACK_LINES: usize = 1000;
const CURSOR_QUERY: &[u8] = b"\x1b[6n";
const CURSOR_REPLY: &[u8] = b"\x1b[1;1R";

pub struct SpawnSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
}

pub struct Terminal {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    parser: Arc<Mutex<vt100::Parser>>,
    last_output: Arc<Mutex<Instant>>,
    output: broadcast::Sender<Bytes>,
}

fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }
}

impl Terminal {
    pub fn spawn(spec: SpawnSpec) -> io::Result<Terminal> {
        let pair = native_pty_system().openpty(size(spec.cols, spec.rows)).map_err(other)?;
        let mut command = CommandBuilder::new(&spec.program);
        command.args(&spec.args);
        command.cwd(&spec.cwd);
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        let child = pair.slave.spawn_command(command).map_err(other)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().map_err(other)?;
        let writer = Arc::new(Mutex::new(pair.master.take_writer().map_err(other)?));
        let parser = Arc::new(Mutex::new(vt100::Parser::new(spec.rows, spec.cols, SCROLLBACK_LINES)));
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
                    if chunk.windows(CURSOR_QUERY.len()).any(|window| window == CURSOR_QUERY) {
                        let _ = writer.lock().unwrap().write_all(CURSOR_REPLY);
                    }
                    parser.lock().unwrap().process(chunk);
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
        self.master.lock().unwrap().resize(size(cols, rows)).map_err(other)?;
        self.parser.lock().unwrap().set_size(rows, cols);
        Ok(())
    }

    pub fn screen_text(&self) -> String {
        self.parser.lock().unwrap().screen().contents()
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
