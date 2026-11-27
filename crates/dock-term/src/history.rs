use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

pub struct History {
    path: PathBuf,
    file: File,
    len: u64,
    half_cap: u64,
}

fn previous(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    name.into()
}

fn append_to(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

fn read_or_empty(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        other => other,
    }
}

impl History {
    pub fn open(path: &Path, cap_bytes: u64) -> io::Result<History> {
        let file = append_to(path)?;
        let len = file.metadata()?.len();
        Ok(History { path: path.into(), file, len, half_cap: (cap_bytes / 2).max(1) })
    }

    pub fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.len > 0 && self.len + bytes.len() as u64 > self.half_cap {
            fs::rename(&self.path, previous(&self.path))?;
            self.file = append_to(&self.path)?;
            self.len = 0;
        }
        self.file.write_all(bytes)?;
        self.len += bytes.len() as u64;
        Ok(())
    }
}

pub fn read_history_tail(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut bytes = read_or_empty(&previous(path))?;
    bytes.extend(read_or_empty(path)?);
    bytes.drain(..bytes.len().saturating_sub(max_bytes));
    Ok(bytes)
}
