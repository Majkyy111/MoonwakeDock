use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::c_void,
    fs,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tao::{
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget},
    platform::windows::{IconExtWindows, WindowBuilderExtWindows, WindowExtWindows},
    window::{Icon, ResizeDirection, Window, WindowBuilder},
};
use webview2_com::{
    take_pwstr, CallDevToolsProtocolMethodCompletedHandler, DownloadStartingEventHandler,
    Microsoft::Web::WebView2::Win32::{ICoreWebView2Deferral, ICoreWebView2ScriptDialogOpeningEventArgs, ICoreWebView2_4, COREWEBVIEW2_DOWNLOAD_STATE, COREWEBVIEW2_SCRIPT_DIALOG_KIND},
    ScriptDialogOpeningEventHandler, StateChangedEventHandler,
};
use windows_core::{Interface, HSTRING, PWSTR};
use wry::WebViewExtWindows;
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem},
    MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
};

const TITLE: &str = "MoonwakeDock";
const ICON: u16 = 1;
const SMALLEST: (u32, u32) = (480, 320);
const ALREADY_EXISTS: u32 = 183;
const FOREVER: u32 = u32::MAX;
const PARKED: i32 = -32000;
const SHOWN: i32 = 120;
const SHOW_WITHOUT_ACTIVATING: i32 = 4;
const BROWSER_WAIT: Duration = Duration::from_secs(30);
const DIALOGS: [&str; 4] = ["alert", "confirm", "prompt", "beforeunload"];
const DIALOGS_KEPT: usize = 20;
const DOWNLOADS: [&str; 3] = ["in progress", "interrupted", "completed"];
const NCCALCSIZE: u32 = 0x0083;
const NCACTIVATE: u32 = 0x0086;
const FRAME_CHANGED: u32 = 0x0020 | 0x0010 | 0x0004;
const KEEP_PLACE: u32 = 0x0002 | 0x0001;
const TOP_EDGE: &str = r#"(() => {
  if (window.top !== window || !window.ipc) return;
  const edge = event => window.__dockMaximized || event.clientY > 4 ? "" : event.clientX < 10 ? "nw" : event.clientX > innerWidth - 10 ? "ne" : "n";
  const cursors = { n: "ns-resize", nw: "nwse-resize", ne: "nesw-resize" };
  addEventListener("mousemove", event => { document.documentElement.style.cursor = cursors[edge(event)] || ""; }, true);
  addEventListener("mousedown", event => {
    const at = edge(event);
    if (at && event.button === 0) { event.preventDefault(); event.stopPropagation(); window.ipc.postMessage("resize-" + at); }
  }, true);
})()"#;

extern "system" {
    fn CreateEventW(security: *const c_void, manual_reset: i32, signalled: i32, name: *const u16) -> isize;
    fn SetEvent(event: isize) -> i32;
    fn WaitForSingleObject(handle: isize, milliseconds: u32) -> u32;
    fn GetLastError() -> u32;
    fn ShowWindow(window: isize, command: i32) -> i32;
    fn IsZoomed(window: isize) -> i32;
    fn SetWindowPos(window: isize, after: isize, x: i32, y: i32, width: i32, height: i32, flags: u32) -> i32;
}

#[link(name = "comctl32")]
extern "system" {
    fn SetWindowSubclass(window: isize, procedure: unsafe extern "system" fn(isize, u32, usize, isize, usize, usize) -> isize, id: usize, data: usize) -> i32;
    fn DefSubclassProc(window: isize, message: u32, wparam: usize, lparam: isize) -> isize;
}

unsafe extern "system" fn frameless(window: isize, message: u32, wparam: usize, lparam: isize, _: usize, _: usize) -> isize {
    match message {
        NCCALCSIZE if wparam != 0 => {
            let client = lparam as *mut [i32; 4];
            let [left, top, ..] = *client;
            let answer = DefSubclassProc(window, message, wparam, lparam);
            (*client)[1] = top + if IsZoomed(window) != 0 { (*client)[0] - left } else { 0 };
            answer
        }
        NCACTIVATE => {
            ACTIVE.store(wparam != 0, Ordering::Relaxed);
            if let Some(ui) = UI.get() {
                let _ = ui.lock().unwrap().send_event(Wake::Changed);
            }
            DefSubclassProc(window, message, wparam, lparam)
        }
        _ => DefSubclassProc(window, message, wparam, lparam),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Placement {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    maximized: bool,
}

type Screen = (i32, i32, u32, u32);

enum Wake {
    Loaded,
    Open,
    Quit,
    Close,
    Changed,
    Frame(String),
    Browser(Ask),
}

type Reply<T> = mpsc::Sender<Result<T, String>>;

enum Ask {
    Tabs { workspace: String, reply: Reply<dock_browser::Tabs> },
    OpenTab { workspace: String, url: String, reply: Option<Reply<String>> },
    Activate { workspace: String, tab: String, reply: Reply<()> },
    CloseTab { workspace: String, tab: String },
    Call { workspace: String, tab: String, method: String, params: String, reply: Reply<String> },
    Show { workspace: String, visible: bool, reply: Reply<()> },
    Close { workspace: String },
    Dialog { workspace: String, kind: &'static str, message: String, answer: &'static str },
    Answer { workspace: String, input: String, reply: Reply<String> },
    Download { workspace: String, file: String, url: String, state: i32 },
}

struct Tab {
    id: String,
    view: wry::WebView,
    _context: wry::WebContext,
    window: Window,
}

#[derive(Default)]
struct Space {
    tabs: Vec<Tab>,
    active: String,
    shown: bool,
    made: u32,
    dialogs: Vec<Value>,
    downloads: Vec<Value>,
}

static UI: OnceLock<Mutex<EventLoopProxy<Wake>>> = OnceLock::new();
static BLOCKED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
static ACTIVE: AtomicBool = AtomicBool::new(false);

thread_local! {
    static MANUAL: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static WAITING: RefCell<HashMap<String, (ICoreWebView2ScriptDialogOpeningEventArgs, ICoreWebView2Deferral)>> = RefCell::new(HashMap::new());
}

fn blocked(workspace: &str) -> Option<String> {
    BLOCKED.lock().unwrap().iter().find(|(waiting, _)| waiting == workspace).map(|(_, kind)| kind.clone())
}

fn forget(workspace: &str) {
    BLOCKED.lock().unwrap().retain(|(waiting, _)| waiting != workspace);
    WAITING.with(|waiting| waiting.borrow_mut().remove(workspace));
}

pub struct BrowserHost;

fn send(ask: Ask) -> Result<(), String> {
    let ui = UI.get().ok_or("the browser needs the app window")?;
    ui.lock().unwrap().send_event(Wake::Browser(ask)).map_err(|_| "the app is closing".into())
}

fn ask<T>(make: impl FnOnce(Reply<T>) -> Ask) -> Result<T, String> {
    let (reply, answer) = mpsc::channel();
    send(make(reply))?;
    answer.recv_timeout(BROWSER_WAIT).map_err(|_| "the browser did not answer in time")?
}

impl dock_browser::Host for BrowserHost {
    fn tabs(&self, workspace: &str) -> dock_browser::Tabs {
        ask(|reply| Ask::Tabs { workspace: workspace.to_owned(), reply }).unwrap_or_default()
    }

    fn open_tab(&self, workspace: &str) -> Result<String, String> {
        ask(|reply| Ask::OpenTab { workspace: workspace.to_owned(), url: "about:blank".into(), reply: Some(reply) })
    }

    fn activate(&self, workspace: &str, tab: &str) -> Result<(), String> {
        ask(|reply| Ask::Activate { workspace: workspace.to_owned(), tab: tab.to_owned(), reply })
    }

    fn close_tab(&self, workspace: &str, tab: &str) {
        let _ = send(Ask::CloseTab { workspace: workspace.to_owned(), tab: tab.to_owned() });
    }

    fn call(&self, workspace: &str, tab: &str, method: &str, params: Value) -> Result<Value, String> {
        let waiting = || blocked(workspace).map(|kind| format!("the page is waiting on a {kind} dialog: answer it with the dialog action"));
        let (reply, answer) = mpsc::channel();
        if let Some(problem) = waiting() {
            return Err(problem);
        }
        send(Ask::Call { workspace: workspace.to_owned(), tab: tab.to_owned(), method: method.to_owned(), params: params.to_string(), reply })?;
        let deadline = Instant::now() + BROWSER_WAIT;
        loop {
            match (answer.recv_timeout(Duration::from_millis(50)), waiting()) {
                (Ok(answer), _) => return serde_json::from_str(&answer?).map_err(|_| "the browser sent an unreadable answer".into()),
                (Err(mpsc::RecvTimeoutError::Disconnected), _) => return Err("the tab was closed before it answered".into()),
                (Err(_), Some(problem)) => return Err(problem),
                (Err(_), None) if Instant::now() > deadline => return Err("the browser did not answer in time".into()),
                (Err(_), None) => {}
            }
        }
    }

    fn dialog(&self, workspace: &str, input: &Value) -> Result<Value, String> {
        let answer = ask(|reply| Ask::Answer { workspace: workspace.to_owned(), input: input.to_string(), reply })?;
        serde_json::from_str(&answer).map_err(|_| "the browser sent an unreadable answer".into())
    }

    fn show(&self, workspace: &str, visible: bool) -> Result<(), String> {
        ask(|reply| Ask::Show { workspace: workspace.to_owned(), visible, reply })
    }

    fn close(&self, workspace: &str) {
        let _ = send(Ask::Close { workspace: workspace.to_owned() });
    }
}

fn arrange(space: &Space, focus: bool) {
    for tab in &space.tabs {
        let front = space.shown && tab.id == space.active;
        let _ = tab.window.set_skip_taskbar(!front);
        let corner = if front { SHOWN } else { PARKED };
        tab.window.set_outer_position(PhysicalPosition::new(corner, corner));
        if front && focus {
            tab.window.set_focus();
        }
    }
}

fn tab(target: &EventLoopWindowTarget<Wake>, data_dir: &Path, workspace: &str, id: String, url: &str) -> Result<Tab, String> {
    let folder: String = workspace.chars().filter(|letter| letter.is_ascii_alphanumeric() || *letter == '-').collect();
    let window = WindowBuilder::new()
        .with_title(format!("{TITLE} browser"))
        .with_inner_size(LogicalSize::new(1280.0, 800.0))
        .with_visible(false)
        .with_focused(false)
        .with_skip_taskbar(true)
        .with_window_icon(Icon::from_resource(ICON, None).ok())
        .build(target)
        .map_err(|error| error.to_string())?;
    let profile = data_dir.join("browser").join(folder);
    let mut context = wry::WebContext::new(Some(profile.clone()));
    let opener = workspace.to_owned();
    let view = wry::WebViewBuilder::new_with_web_context(&mut context)
        .with_new_window_req_handler(move |url, _| {
            let _ = send(Ask::OpenTab { workspace: opener.clone(), url, reply: None });
            wry::NewWindowResponse::Deny
        })
        .with_url(url)
        .build(&window)
        .map_err(|error| error.to_string())?;
    let (webview, noted) = (view.webview(), workspace.to_owned());
    let answering = ScriptDialogOpeningEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let (mut message, mut kind) = (PWSTR::null(), COREWEBVIEW2_SCRIPT_DIALOG_KIND::default());
        unsafe {
            args.Message(&mut message)?;
            args.Kind(&mut kind)?;
            let name = usize::try_from(kind.0).ok().and_then(|kind| DIALOGS.get(kind)).copied().unwrap_or("dialog");
            let manual = MANUAL.with(|manual| manual.borrow().contains(&noted)) && blocked(&noted).is_none();
            let _ = send(Ask::Dialog { workspace: noted.clone(), kind: name, message: take_pwstr(message), answer: if manual { "waiting" } else { "accepted" } });
            if !manual {
                return args.Accept();
            }
            let deferral = args.GetDeferral()?;
            BLOCKED.lock().unwrap().push((noted.clone(), name.to_owned()));
            WAITING.with(|waiting| waiting.borrow_mut().insert(noted.clone(), (args, deferral)));
            Ok(())
        }
    }));
    let (folder, owner) = (profile.join("downloads"), workspace.to_owned());
    let saving = DownloadStartingEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let (mut url, mut suggested) = (PWSTR::null(), PWSTR::null());
        unsafe {
            let operation = args.DownloadOperation()?;
            operation.Uri(&mut url)?;
            args.ResultFilePath(&mut suggested)?;
            let suggested = take_pwstr(suggested);
            let file = folder.join(Path::new(&suggested).file_name().unwrap_or("download".as_ref()));
            let _ = fs::create_dir_all(&folder);
            args.SetResultFilePath(&HSTRING::from(file.as_os_str()))?;
            args.SetHandled(true)?;
            let report = {
                let (owner, file, url) = (owner.clone(), file.display().to_string(), take_pwstr(url));
                move |state: i32| drop(send(Ask::Download { workspace: owner.clone(), file: file.clone(), url: url.clone(), state }))
            };
            report(0);
            let changed = StateChangedEventHandler::create(Box::new(move |operation, _| {
                let mut state = COREWEBVIEW2_DOWNLOAD_STATE::default();
                if let Some(operation) = operation {
                    operation.State(&mut state)?;
                }
                report(state.0);
                Ok(())
            }));
            operation.add_StateChanged(&changed, &mut 0)
        }
    }));
    let hooked = unsafe {
        webview
            .Settings()
            .and_then(|settings| settings.SetAreDefaultScriptDialogsEnabled(false))
            .and_then(|()| webview.add_ScriptDialogOpening(&answering, &mut 0))
            .and_then(|()| webview.cast::<ICoreWebView2_4>())
            .and_then(|webview| webview.add_DownloadStarting(&saving, &mut 0))
    };
    hooked.map_err(|error| error.message())?;
    window.set_outer_position(PhysicalPosition::new(PARKED, PARKED));
    unsafe { ShowWindow(window.hwnd(), SHOW_WITHOUT_ACTIVATING) };
    Ok(Tab { id, view, _context: context, window })
}

fn answer(spaces: &mut HashMap<String, Space>, workspace: &str, input: &Value) -> Result<Value, String> {
    match input["op"].as_str().unwrap_or("status") {
        "status" => {}
        "policy" => {
            let manual = match input["policy"].as_str() {
                Some("manual") => true,
                Some("auto") => false,
                _ => return Err("policy is manual or auto".into()),
            };
            MANUAL.with(|known| {
                let mut known = known.borrow_mut();
                known.retain(|listed| listed != workspace);
                known.extend(manual.then(|| workspace.to_owned()));
            });
        }
        op @ ("accept" | "dismiss") => {
            let (args, deferral) = WAITING.with(|waiting| waiting.borrow_mut().remove(workspace)).ok_or("no dialog is open")?;
            forget(workspace);
            let answered = unsafe {
                let text = input["promptText"].as_str().filter(|_| op == "accept").map_or(Ok(()), |text| args.SetResultText(&HSTRING::from(text)));
                let accepted = if op == "accept" { text.and_then(|()| args.Accept()) } else { Ok(()) };
                accepted.and_then(|()| deferral.Complete())
            };
            answered.map_err(|error| error.message())?;
            if let Some(last) = spaces.get_mut(workspace).and_then(|space| space.dialogs.iter_mut().rfind(|dialog| dialog["answer"] == "waiting")) {
                last["answer"] = json!(if op == "accept" { "accepted" } else { "dismissed" });
            }
        }
        other => return Err(format!("unknown dialog op {other}")),
    }
    let manual = MANUAL.with(|known| known.borrow().iter().any(|listed| listed == workspace));
    Ok(json!({ "policy": if manual { "manual" } else { "auto" }, "pending": blocked(workspace) }))
}

fn browse(ask: Ask, spaces: &mut HashMap<String, Space>, target: &EventLoopWindowTarget<Wake>, data_dir: &Path) {
    match ask {
        Ask::Tabs { workspace, reply } => {
            let tabs = spaces.get(&workspace).map(|space| dock_browser::Tabs { ids: space.tabs.iter().map(|tab| tab.id.clone()).collect(), active: Some(space.active.clone()), visible: space.shown, dialogs: space.dialogs.clone(), downloads: space.downloads.clone() });
            let _ = reply.send(Ok(tabs.unwrap_or_default()));
        }
        Ask::OpenTab { workspace, url, reply } => {
            let space = spaces.entry(workspace.clone()).or_default();
            space.made += 1;
            let opened = tab(target, data_dir, &workspace, space.made.to_string(), &url).map(|fresh| {
                space.active = fresh.id.clone();
                space.tabs.push(fresh);
                arrange(space, false);
                space.active.clone()
            });
            if space.tabs.is_empty() {
                spaces.remove(&workspace);
            }
            if let Some(reply) = reply {
                let _ = reply.send(opened);
            }
        }
        Ask::Activate { workspace, tab, reply } => {
            let found = spaces.get_mut(&workspace).filter(|space| space.tabs.iter().any(|open| open.id == tab)).map(|space| {
                space.active = tab.clone();
                arrange(space, false);
            });
            let _ = reply.send(found.ok_or_else(|| format!("there is no tab {tab}")));
        }
        Ask::CloseTab { workspace, tab } => {
            if let Some(space) = spaces.get_mut(&workspace) {
                space.tabs.retain(|open| open.id != tab);
                if space.active == tab {
                    space.active = space.tabs.last().map(|open| open.id.clone()).unwrap_or_default();
                }
                arrange(space, false);
                if space.tabs.is_empty() {
                    spaces.remove(&workspace);
                    forget(&workspace);
                }
            }
        }
        Ask::Close { workspace } => {
            spaces.remove(&workspace);
            forget(&workspace);
        }
        Ask::Dialog { workspace, kind, message, answer } => {
            if let Some(space) = spaces.get_mut(&workspace) {
                space.dialogs.push(json!({ "type": kind, "message": message, "answer": answer }));
                let extra = space.dialogs.len().saturating_sub(DIALOGS_KEPT);
                space.dialogs.drain(..extra);
            }
        }
        Ask::Answer { workspace, input, reply } => drop(reply.send(answer(spaces, &workspace, &serde_json::from_str(&input).unwrap_or_default()).map(|status| status.to_string()))),
        Ask::Download { workspace, file, url, state } => {
            if let Some(space) = spaces.get_mut(&workspace) {
                let entry = json!({ "file": file, "url": url, "state": usize::try_from(state).ok().and_then(|state| DOWNLOADS.get(state)).unwrap_or(&"unknown") });
                match space.downloads.iter_mut().find(|known| known["file"] == entry["file"]) {
                    Some(known) => *known = entry,
                    None => space.downloads.push(entry),
                }
            }
        }
        Ask::Show { workspace, visible, reply } => {
            let shown = spaces.get_mut(&workspace).map(|space| {
                space.shown = visible;
                arrange(space, true);
            });
            let _ = reply.send(shown.ok_or_else(|| "this workspace has no browser open yet".to_owned()));
        }
        Ask::Call { workspace, tab, method, params, reply } => {
            let Some(open) = spaces.get(&workspace).and_then(|space| space.tabs.iter().find(|open| open.id == tab)) else {
                return drop(reply.send(Err(format!("there is no tab {tab}"))));
            };
            let done = reply.clone();
            let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |status, answer| {
                let _ = done.send(status.map(|()| answer).map_err(|error| error.message()));
                Ok(())
            }));
            let started = unsafe { open.view.webview().CallDevToolsProtocolMethod(&HSTRING::from(method), &HSTRING::from(params), &handler) };
            if let Err(error) = started {
                let _ = reply.send(Err(error.message()));
            }
        }
    }
}

fn fit(saved: Placement, screens: &[Screen]) -> Option<Placement> {
    let overlap = |&(x, y, width, height): &Screen| {
        let wide = (saved.x + saved.width as i32).min(x + width as i32) - saved.x.max(x);
        let high = (saved.y + saved.height as i32).min(y + height as i32) - saved.y.max(y);
        i64::from(wide.max(0)) * i64::from(high.max(0))
    };
    let &(x, y, width, height) = screens.iter().max_by_key(|screen| overlap(screen)).filter(|screen| overlap(screen) > 0)?;
    let (wide, high) = (saved.width.clamp(SMALLEST.0.min(width), width), saved.height.clamp(SMALLEST.1.min(height), height));
    Some(Placement { x: saved.x.clamp(x, x + (width - wide) as i32), y: saved.y.clamp(y, y + (height - high) as i32), width: wide, height: high, ..saved })
}

fn load(file: &Path) -> Option<Placement> {
    serde_json::from_slice(&fs::read(file).ok()?).ok()
}

fn save(file: &Path, placement: Placement) {
    let _ = fs::write(file, serde_json::to_vec(&placement).unwrap_or_default());
}

fn instance_name(url: &str) -> Vec<u16> {
    let address = url.split("//").nth(1).unwrap_or(url).split('/').next().unwrap_or("");
    let safe: String = address.chars().map(|letter| if letter.is_ascii_alphanumeric() { letter } else { '-' }).collect();
    format!("Local\\{TITLE}-{safe}\0").encode_utf16().collect()
}

fn measured(window: &Window) -> Option<Placement> {
    let (position, size) = (window.outer_position().ok()?, window.outer_size());
    let fills = window.current_monitor().is_some_and(|monitor| size.width >= monitor.size().width);
    (!fills && !window.is_maximized() && !window.is_minimized() && size.width > 0).then_some(Placement { x: position.x, y: position.y, width: size.width, height: size.height, maximized: false })
}

fn page(window: &Window, url: &str, profile: &Path, proxy: EventLoopProxy<Wake>) -> Option<(wry::WebView, wry::WebContext)> {
    let mut context = wry::WebContext::new(Some(profile.to_path_buf()));
    let built = wry::WebViewBuilder::new_with_web_context(&mut context)
        .with_background_color((0, 0, 0, 255))
        .with_clipboard(true)
        .with_initialization_script(TOP_EDGE)
        .with_ipc_handler({
            let proxy = proxy.clone();
            move |message| drop(proxy.send_event(if message.body() == "close" { Wake::Close } else { Wake::Frame(message.body().clone()) }))
        })
        .with_on_page_load_handler(move |event, _| {
            if matches!(event, wry::PageLoadEvent::Finished) {
                let _ = proxy.send_event(Wake::Loaded);
            }
        })
        .with_url(url)
        .build(window);
    match built {
        Ok(view) => Some((view, context)),
        Err(problem) => {
            crate::install::tell_failure(&format!("{TITLE} could not open its window: {problem}. It needs the Microsoft Edge WebView2 Runtime."));
            None
        }
    }
}

fn frame(window: &Window, wanted: &str) {
    let edge = match wanted {
        "drag" => return drop(window.drag_window()),
        "minimize" => return window.set_minimized(true),
        "maximize" => return window.set_maximized(!window.is_maximized()),
        "resize-n" => ResizeDirection::North,
        "resize-nw" => ResizeDirection::NorthWest,
        "resize-ne" => ResizeDirection::NorthEast,
        _ => return,
    };
    let _ = window.drag_resize_window(edge);
}

fn tell(view: &Option<(wry::WebView, wry::WebContext)>, window: &Window, told: &mut Option<(bool, bool)>) {
    let now = (window.is_maximized(), ACTIVE.load(Ordering::Relaxed));
    if let Some((page, _)) = view.as_ref().filter(|_| *told != Some(now)) {
        let (maximized, focused) = now;
        *told = page.evaluate_script(&format!("window.__dockMaximized = {maximized}; window.dockWindow && window.dockWindow({{ maximized: {maximized}, focused: {focused} }})")).ok().map(|()| now);
    }
}

fn open(window: &Window) {
    window.set_visible(true);
    window.set_minimized(false);
    window.set_focus();
}

pub fn window(url: &str, data_dir: &Path) {
    let name = instance_name(url);
    let shown = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
    if unsafe { GetLastError() } == ALREADY_EXISTS {
        unsafe { SetEvent(shown) };
        return;
    }
    let event_loop = EventLoopBuilder::<Wake>::with_user_event().build();
    let _ = UI.set(Mutex::new(event_loop.create_proxy()));
    let wake = |proxy: EventLoopProxy<Wake>, event: fn() -> Wake| move || drop(proxy.send_event(event()));
    std::thread::spawn({
        let open = wake(event_loop.create_proxy(), || Wake::Open);
        move || {
            while unsafe { WaitForSingleObject(shown, FOREVER) } == 0 {
                open();
            }
        }
    });

    let file = data_dir.join("window.json");
    let screens: Vec<Screen> = event_loop.available_monitors().map(|monitor| (monitor.position().x, monitor.position().y, monitor.size().width, monitor.size().height)).collect();
    let restored = load(&file).and_then(|saved| fit(saved, &screens));
    let mut builder = WindowBuilder::new().with_title(TITLE).with_visible(false).with_window_icon(Icon::from_resource(ICON, None).ok());
    builder = match restored {
        Some(placed) => builder.with_position(PhysicalPosition::new(placed.x, placed.y)).with_inner_size(PhysicalSize::new(placed.width, placed.height)),
        None => builder.with_inner_size(LogicalSize::new(1400.0, 900.0)),
    };
    let window = builder.build(&event_loop).expect("the window");
    unsafe {
        SetWindowSubclass(window.hwnd(), frameless, 1, 0);
        match restored {
            Some(placed) => SetWindowPos(window.hwnd(), 0, placed.x, placed.y, placed.width as i32, placed.height as i32, FRAME_CHANGED),
            None => SetWindowPos(window.hwnd(), 0, 0, 0, 0, 0, FRAME_CHANGED | KEEP_PLACE),
        };
    }
    let (url, profile, proxy) = (url.to_owned(), data_dir.join("webview"), event_loop.create_proxy());
    let mut view = if std::env::args().any(|argument| argument == "--tray") { None } else { page(&window, &url, &profile, proxy.clone()) };

    let menu = Menu::new();
    let _ = menu.append_items(&[&MenuItem::with_id("open", "Open", true, None), &MenuItem::with_id("quit", "Quit", true, None)]);
    let tray = tray_icon::Icon::from_resource(ICON, None).ok().and_then(|icon| TrayIconBuilder::new().with_icon(icon).with_tooltip(TITLE).with_menu(Box::new(menu)).with_menu_on_left_click(false).build().ok());
    let (open_menu, quit_menu, open_tray) = (wake(event_loop.create_proxy(), || Wake::Open), wake(event_loop.create_proxy(), || Wake::Quit), wake(event_loop.create_proxy(), || Wake::Open));
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| if event.id.as_ref() == "quit" { quit_menu() } else { open_menu() })));
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if matches!(event, TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }) {
            open_tray();
        }
    }));

    let mut normal = restored.map(|placed| Placement { maximized: false, ..placed });
    let mut first = true;
    let mut told = None;
    let data_dir = data_dir.to_path_buf();
    let mut spaces = HashMap::new();
    event_loop.run(move |event, target, flow| {
        *flow = ControlFlow::Wait;
        let remember = |normal: Option<Placement>| {
            if let Some(placed) = normal {
                save(&file, Placement { maximized: window.is_maximized(), ..placed });
            }
        };
        match event {
            Event::UserEvent(Wake::Loaded) => {
                if std::mem::take(&mut first) {
                    window.set_maximized(restored.is_some_and(|placed| placed.maximized));
                }
                open(&window);
                told = None;
                tell(&view, &window, &mut told);
            }
            Event::UserEvent(Wake::Changed) => tell(&view, &window, &mut told),
            Event::UserEvent(Wake::Frame(wanted)) => frame(&window, &wanted),
            Event::UserEvent(Wake::Open) if view.is_none() => view = page(&window, &url, &profile, proxy.clone()),
            Event::UserEvent(Wake::Open) => open(&window),
            Event::UserEvent(Wake::Quit) => {
                remember(normal);
                *flow = ControlFlow::Exit;
            }
            Event::UserEvent(Wake::Browser(ask)) => browse(ask, &mut spaces, target, &data_dir),
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } if window_id != window.id() => {
                if let Some(space) = spaces.values_mut().find(|space| space.tabs.iter().any(|tab| tab.window.id() == window_id)) {
                    space.shown = false;
                    arrange(space, false);
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::Moved(_) | WindowEvent::Resized(_), .. } if window_id == window.id() => {
                normal = measured(&window).or(normal);
                tell(&view, &window, &mut told);
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } | Event::UserEvent(Wake::Close) => {
                remember(normal);
                if tray.is_some() {
                    window.set_visible(false);
                    view = None;
                } else {
                    *flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: Screen = (0, 0, 2560, 1440);
    const LEFT: Screen = (-1920, 0, 1920, 1080);

    fn placed(x: i32, y: i32, width: u32, height: u32) -> Placement {
        Placement { x, y, width, height, maximized: false }
    }

    #[test]
    fn fit_keeps_a_visible_window_and_clamps_the_rest() {
        assert_eq!(fit(placed(100, 80, 1400, 900), &[MAIN, LEFT]), Some(placed(100, 80, 1400, 900)));
        assert_eq!(fit(placed(-1800, 100, 1000, 700), &[MAIN, LEFT]), Some(placed(-1800, 100, 1000, 700)));
        assert_eq!(fit(placed(2000, 1200, 1400, 900), &[MAIN]), Some(placed(1160, 540, 1400, 900)));
        assert_eq!(fit(placed(-300, -50, 1400, 900), &[MAIN]), Some(placed(0, 0, 1400, 900)));
        assert_eq!(fit(placed(-1800, 100, 1000, 700), &[MAIN]), None);
        assert_eq!(fit(placed(100, 100, 5000, 3000), &[MAIN]), Some(placed(0, 0, 2560, 1440)));
        assert_eq!(fit(placed(100, 100, 10, 10), &[MAIN]), Some(placed(100, 100, 480, 320)));
        assert_eq!(fit(placed(100, 100, 800, 600), &[]), None);
        let maximized = Placement { maximized: true, ..placed(100, 80, 1400, 900) };
        assert_eq!(fit(maximized, &[MAIN]), Some(maximized));
    }

    #[test]
    fn placement_is_saved_and_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("window.json");
        assert_eq!(load(&file), None);
        let placement = Placement { maximized: true, ..placed(-40, 12, 900, 700) };
        save(&file, placement);
        assert_eq!(load(&file), Some(placement));
        fs::write(&file, "not json").unwrap();
        assert_eq!(load(&file), None);
    }

    #[test]
    fn instances_are_told_apart_by_address() {
        let name = |url: &str| String::from_utf16(&instance_name(url)).unwrap();
        assert_eq!(name("http://127.0.0.1:8870/?token=secret"), "Local\\MoonwakeDock-127-0-0-1-8870\0");
        assert_ne!(name("http://127.0.0.1:8871/?token=secret"), name("http://127.0.0.1:8870/?token=secret"));
    }
}
