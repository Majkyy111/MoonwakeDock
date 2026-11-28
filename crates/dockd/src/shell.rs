use serde::{Deserialize, Serialize};
use std::{ffi::c_void, fs, path::Path};
use tao::{
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    platform::windows::IconExtWindows,
    window::{Icon, Window, WindowBuilder},
};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem},
    MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
};

const TITLE: &str = "MoonwakeDock";
const ICON: u16 = 1;
const SMALLEST: (u32, u32) = (480, 320);
const ALREADY_EXISTS: u32 = 183;
const FOREVER: u32 = u32::MAX;

extern "system" {
    fn CreateEventW(security: *const c_void, manual_reset: i32, signalled: i32, name: *const u16) -> isize;
    fn SetEvent(event: isize) -> i32;
    fn WaitForSingleObject(handle: isize, milliseconds: u32) -> u32;
    fn GetLastError() -> u32;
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
    let (position, size) = (window.outer_position().ok()?, window.inner_size());
    let fills = window.current_monitor().is_some_and(|monitor| size.width >= monitor.size().width);
    (!fills && !window.is_maximized() && !window.is_minimized() && size.width > 0).then_some(Placement { x: position.x, y: position.y, width: size.width, height: size.height, maximized: false })
}

fn page(window: &Window, url: &str, profile: &Path, proxy: EventLoopProxy<Wake>) -> (wry::WebView, wry::WebContext) {
    let mut context = wry::WebContext::new(Some(profile.to_path_buf()));
    let view = wry::WebViewBuilder::new_with_web_context(&mut context)
        .with_background_color((0, 0, 0, 255))
        .with_clipboard(true)
        .with_on_page_load_handler(move |event, _| {
            if matches!(event, wry::PageLoadEvent::Finished) {
                let _ = proxy.send_event(Wake::Loaded);
            }
        })
        .with_url(url)
        .build(window)
        .expect("WebView2");
    (view, context)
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
    let wake = |proxy: EventLoopProxy<Wake>, event: fn() -> Wake| move || drop(proxy.send_event(event()));
    std::thread::spawn({
        let open = wake(event_loop.create_proxy(), || Wake::Open);
        move || loop {
            unsafe { WaitForSingleObject(shown, FOREVER) };
            open();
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
    let (url, profile, proxy) = (url.to_owned(), data_dir.join("webview"), event_loop.create_proxy());
    let mut view = Some(page(&window, &url, &profile, proxy.clone()));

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
    event_loop.run(move |event, _, flow| {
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
            }
            Event::UserEvent(Wake::Open) if view.is_none() => view = Some(page(&window, &url, &profile, proxy.clone())),
            Event::UserEvent(Wake::Open) => open(&window),
            Event::UserEvent(Wake::Quit) => {
                remember(normal);
                *flow = ControlFlow::Exit;
            }
            Event::WindowEvent { event: WindowEvent::Moved(_) | WindowEvent::Resized(_), .. } => normal = measured(&window).or(normal),
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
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
