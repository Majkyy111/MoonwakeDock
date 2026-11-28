use std::{
    env,
    ffi::c_void,
    fs, io,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{self, Command},
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const NAME: &str = "MoonwakeDock";
const EXE: &str = "MoonwakeDock.exe";
const LOADER: &str = "WebView2Loader.dll";
const LOADER_BYTES: &[u8] = include_bytes!("../assets/WebView2Loader.dll");
const HKCU: isize = 0x8000_0001_u32 as i32 as isize;
const KEY_WRITE: u32 = 0x20006;
const TEXT: u32 = 1;
const NUMBER: u32 = 4;
const READ_TEXT: u32 = 2;
const NO_WINDOW: u32 = 0x0800_0000;
const INFORMATION: u32 = 0x40;
const FAILURE: u32 = 0x10;

#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(owner: isize, text: *const u16, caption: *const u16, kind: u32) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn RegCreateKeyExW(key: isize, sub: *const u16, reserved: u32, class: *const u16, options: u32, access: u32, security: *const c_void, opened: *mut isize, disposition: *mut u32) -> i32;
    fn RegSetValueExW(key: isize, name: *const u16, reserved: u32, kind: u32, data: *const u8, size: u32) -> i32;
    fn RegGetValueW(key: isize, sub: *const u16, name: *const u16, flags: u32, kind: *mut u32, data: *mut c_void, size: *mut u32) -> i32;
    fn RegDeleteTreeW(key: isize, sub: *const u16) -> i32;
    fn RegDeleteKeyValueW(key: isize, sub: *const u16, name: *const u16) -> i32;
    fn RegCloseKey(key: isize) -> i32;
}

pub struct Places {
    pub program_dir: PathBuf,
    pub start_menu: PathBuf,
    pub uninstall_key: String,
    pub run_key: String,
}

impl Places {
    pub fn real() -> Self {
        let folder = |variable: &str| PathBuf::from(env::var_os(variable).unwrap_or_default());
        Self {
            program_dir: folder("LOCALAPPDATA").join("Programs").join(NAME),
            start_menu: folder("APPDATA").join(r"Microsoft\Windows\Start Menu\Programs"),
            uninstall_key: format!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{NAME}"),
            run_key: r"Software\Microsoft\Windows\CurrentVersion\Run".into(),
        }
    }

    fn exe(&self) -> PathBuf {
        self.program_dir.join(EXE)
    }

    fn shortcut(&self) -> PathBuf {
        self.start_menu.join(format!("{NAME}.lnk"))
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn checked(status: i32) -> io::Result<()> {
    if status == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(status)) }
}

fn write(key: &str, name: &str, kind: u32, data: &[u8]) -> io::Result<()> {
    let mut opened = 0;
    unsafe {
        checked(RegCreateKeyExW(HKCU, wide(key).as_ptr(), 0, std::ptr::null(), 0, KEY_WRITE, std::ptr::null(), &mut opened, std::ptr::null_mut()))?;
        let written = RegSetValueExW(opened, wide(name).as_ptr(), 0, kind, data.as_ptr(), data.len() as u32);
        RegCloseKey(opened);
        checked(written)
    }
}

fn write_text(key: &str, name: &str, text: &str) -> io::Result<()> {
    write(key, name, TEXT, &wide(text).iter().flat_map(|unit| unit.to_le_bytes()).collect::<Vec<u8>>())
}

fn read_text(key: &str, name: &str) -> Option<String> {
    let mut buffer = [0u16; 1024];
    let mut size = std::mem::size_of_val(&buffer) as u32;
    let status = unsafe { RegGetValueW(HKCU, wide(key).as_ptr(), wide(name).as_ptr(), READ_TEXT, std::ptr::null_mut(), buffer.as_mut_ptr().cast(), &mut size) };
    (status == 0).then(|| String::from_utf16_lossy(&buffer[..(size as usize / 2).saturating_sub(1)]))
}

fn powershell(script: &str) -> io::Result<()> {
    let ran = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", script]).creation_flags(NO_WINDOW).status()?;
    if ran.success() { Ok(()) } else { Err(io::Error::other("a setup step did not finish")) }
}

fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}

fn stop_running(exe: &Path) -> io::Result<()> {
    powershell(&format!("Get-CimInstance Win32_Process | Where-Object {{ $_.ExecutablePath -eq {} -and $_.ProcessId -ne {} }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}", quoted(exe), process::id()))
}

pub fn install(places: &Places, source: &Path) -> io::Result<PathBuf> {
    let exe = places.exe();
    fs::create_dir_all(&places.program_dir)?;
    fs::create_dir_all(&places.start_menu)?;
    if source != exe {
        stop_running(&exe)?;
        fs::copy(source, &exe)?;
    }
    let loader = places.program_dir.join(LOADER);
    if fs::read(&loader).ok().as_deref() != Some(LOADER_BYTES) {
        fs::write(&loader, LOADER_BYTES)?;
    }
    powershell(&format!("$link = (New-Object -ComObject WScript.Shell).CreateShortcut({}); $link.TargetPath = {exe}; $link.WorkingDirectory = {}; $link.IconLocation = {exe}; $link.Save()", quoted(&places.shortcut()), quoted(&places.program_dir), exe = quoted(&exe)))?;
    let shown = exe.display().to_string();
    for (name, text) in [("DisplayName", NAME), ("DisplayVersion", VERSION), ("Publisher", "Moonwake Society"), ("DisplayIcon", &shown), ("InstallLocation", &places.program_dir.display().to_string()), ("UninstallString", &format!("\"{shown}\" --uninstall"))] {
        write_text(&places.uninstall_key, name, text)?;
    }
    for name in ["NoModify", "NoRepair"] {
        write(&places.uninstall_key, name, NUMBER, &1u32.to_le_bytes())?;
    }
    Ok(exe)
}

pub fn uninstall(places: &Places, purge: Option<&Path>) -> io::Result<()> {
    stop_running(&places.exe())?;
    let _ = fs::remove_file(places.shortcut());
    unsafe {
        RegDeleteKeyValueW(HKCU, wide(&places.run_key).as_ptr(), wide(NAME).as_ptr());
        RegDeleteTreeW(HKCU, wide(&places.uninstall_key).as_ptr());
    }
    if let Some(data) = purge {
        let _ = fs::remove_dir_all(data);
    }
    if env::current_exe()?.starts_with(&places.program_dir) {
        return Ok(());
    }
    match fs::remove_dir_all(&places.program_dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

pub fn starts_with_windows(places: &Places) -> bool {
    read_text(&places.run_key, NAME).is_some()
}

pub fn set_starts_with_windows(places: &Places, exe: &Path, on: bool) -> io::Result<()> {
    if on {
        return write_text(&places.run_key, NAME, &format!("\"{}\" --tray", exe.display()));
    }
    unsafe { RegDeleteKeyValueW(HKCU, wide(&places.run_key).as_ptr(), wide(NAME).as_ptr()) };
    Ok(())
}

pub fn autostart() -> bool {
    starts_with_windows(&Places::real())
}

pub fn set_autostart(on: bool) -> io::Result<()> {
    set_starts_with_windows(&Places::real(), &env::current_exe()?, on)
}

fn tell(text: &str, kind: u32) {
    unsafe { MessageBoxW(0, wide(text).as_ptr(), wide(NAME).as_ptr(), kind) };
}

pub fn tell_failure(text: &str) {
    tell(text, FAILURE);
}

pub fn run(argument: &str, purge: Option<&Path>) -> io::Result<()> {
    let places = Places::real();
    let removing = argument == "--uninstall";
    let (done, said) = if removing {
        (uninstall(&places, purge), if purge.is_some() { "MoonwakeDock and its data were removed." } else { "MoonwakeDock was removed. Your sessions and settings were kept." })
    } else {
        let started = env::current_exe().and_then(|source| install(&places, &source)).and_then(|exe| Command::new(exe).current_dir(&places.program_dir).spawn().map(drop));
        (started, "MoonwakeDock is installed. You can start it from the Start menu.")
    };
    let (text, kind) = match &done {
        Ok(()) => (said.to_owned(), INFORMATION),
        Err(problem) => (format!("{} did not finish: {problem}", if removing { "Removing MoonwakeDock" } else { "Installing MoonwakeDock" }), FAILURE),
    };
    tell(&text, kind);
    if removing && done.is_ok() && env::current_exe()?.starts_with(&places.program_dir) {
        let later = format!("/c ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"", places.program_dir.display());
        Command::new("cmd").raw_arg(later).current_dir(env::temp_dir()).creation_flags(NO_WINDOW).spawn()?;
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_KEY: &str = r"Software\MoonwakeDockTest";

    struct Cleanup;

    impl Drop for Cleanup {
        fn drop(&mut self) {
            unsafe { RegDeleteTreeW(HKCU, wide(TEST_KEY).as_ptr()) };
        }
    }

    #[test]
    fn install_autostart_and_uninstall_leave_no_traces() {
        let _cleanup = Cleanup;
        let dir = tempfile::tempdir().unwrap();
        let places = Places {
            program_dir: dir.path().join("Programs").join(NAME),
            start_menu: dir.path().join("Start Menu"),
            uninstall_key: format!(r"{TEST_KEY}\Uninstall\{NAME}"),
            run_key: format!(r"{TEST_KEY}\Run"),
        };
        let (source, data) = (dir.path().join("fresh.exe"), dir.path().join("data"));
        fs::write(&source, b"new build").unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("state.json"), "{}").unwrap();

        let exe = install(&places, &source).unwrap();
        assert_eq!((exe.clone(), fs::read(&exe).unwrap()), (places.program_dir.join("MoonwakeDock.exe"), b"new build".to_vec()));
        assert_eq!(fs::read(places.program_dir.join(LOADER)).unwrap(), LOADER_BYTES);
        assert!(fs::metadata(places.shortcut()).unwrap().len() > 100);
        let value = |name: &str| read_text(&places.uninstall_key, name).unwrap_or_else(|| panic!("{name} is missing"));
        assert_eq!((value("DisplayName"), value("DisplayVersion"), value("DisplayIcon")), ("MoonwakeDock".to_owned(), VERSION.to_owned(), exe.display().to_string()));
        assert_eq!(value("UninstallString"), format!("\"{}\" --uninstall", exe.display()));
        assert_eq!(value("InstallLocation"), places.program_dir.display().to_string());
        fs::write(&source, b"newer build").unwrap();
        install(&places, &source).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"newer build");
        install(&places, &exe).unwrap();

        assert!(!starts_with_windows(&places));
        set_starts_with_windows(&places, &exe, true).unwrap();
        assert_eq!(read_text(&places.run_key, NAME), Some(format!("\"{}\" --tray", exe.display())));
        assert!(starts_with_windows(&places));
        set_starts_with_windows(&places, &exe, false).unwrap();
        assert!(!starts_with_windows(&places));
        set_starts_with_windows(&places, &exe, true).unwrap();

        uninstall(&places, None).unwrap();
        assert!(!places.program_dir.exists() && !places.shortcut().exists() && data.join("state.json").exists());
        assert!(read_text(&places.uninstall_key, "DisplayName").is_none() && !starts_with_windows(&places));
        uninstall(&places, Some(&data)).unwrap();
        assert!(!data.exists());

        drop(_cleanup);
        assert!(read_text(&format!(r"{TEST_KEY}\Run"), NAME).is_none());
        assert!(VERSION.split('.').count() == 3 && Places::real().exe().ends_with(r"Programs\MoonwakeDock\MoonwakeDock.exe"));
    }
}
