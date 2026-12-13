use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    path::Path,
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

const PAGES: &str = include_str!("pages.js");
const SNAPSHOT: &str = include_str!("snapshot.js");
const LOCATE: &str = include_str!("locate.js");
const CURSOR: &str = include_str!("cursor.js");
const POLL: Duration = Duration::from_millis(100);
const LONGEST_WAIT: u64 = 600_000;
const DRAG_STEPS: i64 = 12;
const MODIFIERS: [(&str, u64); 4] = [("alt", 1), ("ctrl", 2), ("meta", 4), ("shift", 8)];
const KEYS: [(&str, &str, &str, u64); 16] = [
    ("enter", "Enter", "\r", 13),
    ("tab", "Tab", "", 9),
    ("esc", "Escape", "", 27),
    ("escape", "Escape", "", 27),
    ("backspace", "Backspace", "", 8),
    ("delete", "Delete", "", 46),
    ("space", " ", " ", 32),
    ("left", "ArrowLeft", "", 37),
    ("up", "ArrowUp", "", 38),
    ("right", "ArrowRight", "", 39),
    ("down", "ArrowDown", "", 40),
    ("home", "Home", "", 36),
    ("end", "End", "", 35),
    ("pageup", "PageUp", "", 33),
    ("pagedown", "PageDown", "", 34),
    ("insert", "Insert", "", 45),
];

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Tabs {
    pub ids: Vec<String>,
    pub active: Option<String>,
    pub visible: bool,
    pub dialogs: Vec<Value>,
    pub downloads: Vec<Value>,
}

pub trait Host: Send + Sync {
    fn tabs(&self, workspace: &str) -> Tabs;
    fn open_tab(&self, workspace: &str) -> Result<String, String>;
    fn activate(&self, workspace: &str, tab: &str) -> Result<(), String>;
    fn close_tab(&self, workspace: &str, tab: &str);
    fn call(&self, workspace: &str, tab: &str, method: &str, params: Value) -> Result<Value, String>;
    fn show(&self, workspace: &str, visible: bool) -> Result<(), String>;
    fn dialog(&self, workspace: &str, input: &Value) -> Result<Value, String>;
    fn close(&self, workspace: &str);
}

pub struct Browser {
    host: Box<dyn Host>,
    used: Mutex<HashMap<String, Instant>>,
    asks: Mutex<HashMap<String, Value>>,
}

type Answer = Result<Value, String>;

fn done() -> Answer {
    Ok(json!({ "ok": true }))
}

fn modifiers<'a>(names: impl Iterator<Item = &'a str>) -> Result<u64, String> {
    names.map(|name| MODIFIERS.iter().find(|(known, _)| *known == name).map(|(_, bit)| *bit).ok_or_else(|| format!("unknown modifier {name}"))).sum()
}

fn target(input: &Value) -> Result<Map<String, Value>, String> {
    let (key, value) = ["ref", "selector", "text"].iter().find_map(|key| Some((*key, input[*key].as_str()?))).ok_or("say where: ref, selector, text or x and y")?;
    Ok([(key.to_owned(), json!(value))].into_iter().collect())
}

impl Browser {
    pub fn new(host: Box<dyn Host>) -> Self {
        Self { host, used: Mutex::default(), asks: Mutex::default() }
    }

    pub fn close_idle(&self, idle: Duration) -> Vec<String> {
        let asked = self.asks.lock().unwrap();
        let quiet: Vec<String> = self.used.lock().unwrap().iter().filter(|(workspace, at)| at.elapsed() >= idle && !asked.contains_key(*workspace)).map(|(workspace, _)| workspace.clone()).collect();
        drop(asked);
        let stale: Vec<String> = quiet.into_iter().filter(|workspace| !self.host.tabs(workspace).visible).collect();
        for workspace in &stale {
            self.used.lock().unwrap().remove(workspace);
            self.host.close(workspace);
        }
        stale
    }

    fn state(&self, workspace: &str) -> Answer {
        let tabs = self.host.tabs(workspace);
        let describe = |id: &String| {
            let page = Page { host: self.host.as_ref(), workspace, tab: id.clone() }.evaluate("({ url: location.href, title: document.title })").unwrap_or_default();
            json!({ "id": id, "url": page["url"], "title": page["title"], "active": tabs.active.as_ref() == Some(id) })
        };
        Ok(json!({ "open": !tabs.ids.is_empty(), "visible": tabs.visible, "activeTab": tabs.active, "tabs": tabs.ids.iter().map(describe).collect::<Vec<_>>(), "dialogs": tabs.dialogs, "downloads": tabs.downloads, "ask": self.asks.lock().unwrap().get(workspace) }))
    }

    fn ask(&self, workspace: &str, input: &Value) -> Answer {
        match input["op"].as_str().unwrap_or("open") {
            "open" => {
                let reason = input["reason"].as_str().filter(|reason| !reason.trim().is_empty()).ok_or("ask needs a reason, like \"Log in to GitHub\"")?;
                if input.get("url").is_some() {
                    self.page(workspace, input)?.navigate(&json!({ "url": input["url"], "waitUntil": "none" }))?;
                }
                let ask = json!({ "reason": reason, "url": input["url"], "from": input["from"], "fromName": input["fromName"], "at": input["at"] });
                self.asks.lock().unwrap().insert(workspace.to_owned(), ask);
                self.state(workspace)
            }
            "done" | "cancel" => Ok(json!({ "closed": self.asks.lock().unwrap().remove(workspace), "op": input["op"] })),
            other => Err(format!("ask op is open, done or cancel, not {other}")),
        }
    }

    fn page<'a>(&'a self, workspace: &'a str, input: &Value) -> Result<Page<'a>, String> {
        let tabs = self.host.tabs(workspace);
        let tab = match input["tabId"].as_str() {
            Some(asked) if tabs.ids.iter().any(|id| id == asked) => asked.to_owned(),
            Some(asked) => return Err(format!("there is no tab {asked}")),
            None if input["newTab"] == true => self.host.open_tab(workspace)?,
            None => match tabs.active {
                Some(active) => active,
                None => self.host.open_tab(workspace)?,
            },
        };
        self.used.lock().unwrap().insert(workspace.to_owned(), Instant::now());
        Ok(Page { host: self.host.as_ref(), workspace, tab })
    }

    fn tab(&self, workspace: &str, input: &Value) -> Answer {
        match input["op"].as_str().unwrap_or("list") {
            "list" => {}
            "new" => {
                let page = self.page(workspace, &json!({ "newTab": true }))?;
                if input.get("url").is_some() {
                    page.navigate(input)?;
                }
            }
            "close" => {
                let page = self.page(workspace, input)?;
                self.host.close_tab(workspace, &page.tab);
            }
            "activate" => self.host.activate(workspace, input["tabId"].as_str().ok_or("activate needs a tabId")?)?,
            "back" | "forward" => self.page(workspace, input)?.travel(input, if input["op"] == "back" { -1 } else { 1 })?,
            "reload" => {
                let page = self.page(workspace, input)?;
                page.leave("Page.reload", json!({}))?;
                page.arrive(input, "complete", "the page did not finish reloading")?;
            }
            "stop" => drop(self.page(workspace, input)?.call("Page.stopLoading", json!({}))?),
            other => return Err(format!("unknown tab op {other}")),
        }
        self.state(workspace)
    }

    pub fn command(&self, workspace: &str, input: &Value) -> Answer {
        let action = input["action"].as_str().unwrap_or("state");
        match action {
            "state" => return self.state(workspace),
            "tab" => return self.tab(workspace, input),
            "show" | "hide" => return self.host.show(workspace, action == "show").and_then(|()| done()),
            "dialog" => return self.host.dialog(workspace, input),
            "ask" => return self.ask(workspace, input),
            "close" => {
                self.used.lock().unwrap().remove(workspace);
                self.asks.lock().unwrap().remove(workspace);
                self.host.close(workspace);
                return done();
            }
            _ => {}
        }
        let page = self.page(workspace, input)?;
        match action {
            "navigate" => page.navigate(input).and_then(|()| self.state(workspace)),
            "snapshot" => page.run(SNAPSHOT, &json!({ "maxChars": input["maxChars"].as_u64().unwrap_or(20_000), "max": input["max"].as_u64().unwrap_or(400) })),
            "click" => page.click(input, input["clickCount"].as_u64().unwrap_or(1)),
            "dblclick" => page.click(input, 2),
            "hover" => page.point(input).and_then(|(x, y)| page.mouse("mouseMoved", x, y, "none", 0, 0)).and_then(|()| done()),
            "type" => page.type_text(input),
            "key" => page.keys(input),
            "scroll" => page.scroll(input),
            "drag" => page.drag(input),
            "mouse" => page.raw_mouse(input),
            "select" => page.find(input, json!({ "select": input["values"].as_array().ok_or("select needs values")? })),
            "check" => page.check(input),
            "upload" => page.upload(input),
            "emulate" => page.emulate(input),
            "clear" => page.clear(input),
            "evaluate" => page.evaluate(input["expression"].as_str().ok_or("evaluate needs an expression")?).map(|value| json!({ "value": value })),
            "wait" => page.wait(input),
            other => Err(format!("unknown browser action {other}")),
        }
    }

    pub fn screenshot(&self, workspace: &str) -> Result<Vec<u8>, String> {
        let shot = self.page(workspace, &json!({}))?.call("Page.captureScreenshot", json!({ "format": "png" }))?;
        BASE64.decode(shot["data"].as_str().unwrap_or("")).map_err(|_| "the browser sent an unreadable screenshot".into())
    }
}

struct Page<'a> {
    host: &'a dyn Host,
    workspace: &'a str,
    tab: String,
}

impl Page<'_> {
    fn call(&self, method: &str, params: Value) -> Answer {
        self.host.call(self.workspace, &self.tab, method, params)
    }

    fn evaluated(&self, expression: &str, by_value: bool) -> Answer {
        let reply = self.call("Runtime.evaluate", json!({ "expression": expression, "returnByValue": by_value, "awaitPromise": true }))?;
        match reply.get("exceptionDetails") {
            Some(problem) => Err(problem["exception"]["description"].as_str().or(problem["text"].as_str()).and_then(|text| text.lines().next()).unwrap_or("the page script failed").to_owned()),
            None => Ok(reply["result"].clone()),
        }
    }

    fn evaluate(&self, expression: &str) -> Answer {
        self.evaluated(expression, true).map(|result| result["value"].clone())
    }

    fn script(script: &str, argument: &Value) -> String {
        format!("(() => {{ {PAGES} return ({script})({argument}); }})()")
    }

    fn run(&self, script: &str, argument: &Value) -> Answer {
        self.evaluate(&Self::script(script, argument))
    }

    fn until(&self, input: &Value, what: &str, ready: impl Fn() -> bool) -> Result<(), String> {
        let wait = Duration::from_millis(input["timeout"].as_u64().unwrap_or(30_000).min(LONGEST_WAIT));
        let deadline = Instant::now() + wait;
        while !ready() {
            if Instant::now() > deadline {
                return Err(format!("{what} within {} s", wait.as_secs_f32()));
            }
            thread::sleep(POLL);
        }
        Ok(())
    }

    fn leave(&self, method: &str, params: Value) -> Answer {
        self.evaluate("window.__dockLeaving = true")?;
        self.call(method, params)
    }

    fn arrive(&self, input: &Value, ready: &str, what: &str) -> Result<(), String> {
        let arrived = format!("!window.__dockLeaving && (document.readyState === 'complete' || document.readyState === '{ready}')");
        self.until(input, what, || self.evaluate(&arrived) == Ok(json!(true)))
    }

    fn navigate(&self, input: &Value) -> Result<(), String> {
        let url = input["url"].as_str().filter(|url| !url.is_empty()).ok_or("navigate needs a url")?;
        let ready = match input["waitUntil"].as_str().unwrap_or("load") {
            "load" => Some("complete"),
            "domcontentloaded" => Some("interactive"),
            "none" => None,
            other => return Err(format!("waitUntil is load, domcontentloaded or none, not {other}")),
        };
        let started = self.leave("Page.navigate", json!({ "url": url }))?;
        if let Some(problem) = started["errorText"].as_str().filter(|problem| !problem.is_empty()) {
            return Err(format!("{url} could not be opened: {problem}"));
        }
        match (ready, started.get("loaderId")) {
            (Some(ready), Some(_)) => self.arrive(input, ready, &format!("{url} did not finish loading")),
            _ => Ok(()),
        }
    }

    fn travel(&self, input: &Value, step: i64) -> Result<(), String> {
        let history = self.call("Page.getNavigationHistory", json!({}))?;
        let wanted = history["currentIndex"].as_i64().unwrap_or(0) + step;
        let entry = usize::try_from(wanted).ok().and_then(|index| history["entries"].get(index)).ok_or("there is no page in that direction")?;
        self.leave("Page.navigateToHistoryEntry", json!({ "entryId": entry["id"] }))?;
        self.arrive(input, "complete", "the page did not finish loading")
    }

    fn find(&self, input: &Value, extra: Value) -> Answer {
        let mut asked = target(input)?;
        asked.extend(extra.as_object().cloned().unwrap_or_default());
        let found = self.run(LOCATE, &Value::Object(asked))?;
        match found["error"].as_str() {
            Some(problem) => Err(problem.to_owned()),
            None => Ok(found),
        }
    }

    fn point(&self, input: &Value) -> Result<(i64, i64), String> {
        let at = match (input["x"].as_f64(), input["y"].as_f64()) {
            (Some(x), Some(y)) => (x.round() as i64, y.round() as i64),
            _ => {
                let found = self.find(input, json!({}))?;
                found["x"].as_i64().zip(found["y"].as_i64()).ok_or("the element could not be found")?
            }
        };
        self.run(CURSOR, &json!({ "x": at.0, "y": at.1 }))?;
        Ok(at)
    }

    fn mouse(&self, kind: &str, x: i64, y: i64, button: &str, count: u64, modifiers: u64) -> Result<(), String> {
        let buttons = u64::from(kind != "mouseReleased" && button == "left");
        self.call("Input.dispatchMouseEvent", json!({ "type": kind, "x": x, "y": y, "button": button, "buttons": buttons, "clickCount": count, "modifiers": modifiers })).map(drop)
    }

    fn click(&self, input: &Value, count: u64) -> Answer {
        let (x, y) = self.point(input)?;
        let button = input["button"].as_str().unwrap_or("left");
        let modifiers = modifiers(input["modifiers"].as_array().into_iter().flatten().filter_map(Value::as_str))?;
        self.mouse("mouseMoved", x, y, "none", 0, modifiers)?;
        for press in 1..=count.max(1) {
            self.mouse("mousePressed", x, y, button, press, modifiers)?;
            self.mouse("mouseReleased", x, y, button, press, modifiers)?;
        }
        Ok(json!({ "ok": true, "x": x, "y": y }))
    }

    fn raw_mouse(&self, input: &Value) -> Answer {
        let kind = match input["op"].as_str() {
            Some("down") => "mousePressed",
            Some("up") => "mouseReleased",
            Some("move") => "mouseMoved",
            _ => return Err("mouse needs op: down, up or move".into()),
        };
        let (x, y) = self.point(input)?;
        let button = input["button"].as_str().unwrap_or(if kind == "mouseMoved" { "none" } else { "left" });
        self.mouse(kind, x, y, button, u64::from(kind != "mouseMoved"), 0).and_then(|()| done())
    }

    fn drag(&self, input: &Value) -> Answer {
        let (from, to) = (self.point(input.get("from").unwrap_or(input))?, self.point(input.get("to").ok_or("drag needs to: where to drop")?)?);
        self.mouse("mouseMoved", from.0, from.1, "none", 0, 0)?;
        self.mouse("mousePressed", from.0, from.1, "left", 1, 0)?;
        for step in 1..=DRAG_STEPS {
            self.mouse("mouseMoved", from.0 + (to.0 - from.0) * step / DRAG_STEPS, from.1 + (to.1 - from.1) * step / DRAG_STEPS, "left", 0, 0)?;
        }
        self.mouse("mouseReleased", to.0, to.1, "left", 1, 0).and_then(|()| done())
    }

    fn scroll(&self, input: &Value) -> Answer {
        if target(input).is_ok() {
            return self.point(input).and_then(|_| done());
        }
        let (x, y) = (input["x"].as_i64().unwrap_or(200), input["y"].as_i64().unwrap_or(200));
        let wheel = json!({ "type": "mouseWheel", "x": x, "y": y, "deltaX": input["deltaX"].as_f64().unwrap_or(0.0), "deltaY": input["deltaY"].as_f64().unwrap_or(600.0) });
        self.call("Input.dispatchMouseEvent", wheel).and_then(|_| done())
    }

    fn check(&self, input: &Value) -> Answer {
        let found = self.find(input, json!({}))?;
        let wanted = input["checked"].as_bool().unwrap_or(true);
        if found["checked"] != wanted {
            self.click(&json!({ "x": found["x"], "y": found["y"] }), 1)?;
        }
        Ok(json!({ "ok": true, "checked": wanted }))
    }

    fn upload(&self, input: &Value) -> Answer {
        let files: Vec<&str> = input["files"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if let Some(missing) = files.iter().find(|file| !Path::new(file).is_file()) {
            return Err(format!("there is no file {missing}"));
        }
        if files.is_empty() || self.find(input, json!({}))?["file"] != true {
            return Err("upload needs files and a file input to put them in".into());
        }
        let mut asked = target(input)?;
        asked.insert("element".into(), json!(true));
        let element = self.evaluated(&Self::script(LOCATE, &Value::Object(asked)), false)?;
        self.call("DOM.setFileInputFiles", json!({ "files": files, "objectId": element["objectId"] })).and_then(|_| done())
    }

    fn emulate(&self, input: &Value) -> Answer {
        if input["reset"] == true {
            self.call("Emulation.clearDeviceMetricsOverride", json!({}))?;
            self.call("Emulation.setTouchEmulationEnabled", json!({ "enabled": false }))?;
            return self.call("Emulation.setUserAgentOverride", json!({ "userAgent": "" })).and_then(|_| done());
        }
        if let (Some(width), Some(height)) = (input["width"].as_u64(), input["height"].as_u64()) {
            let metrics = json!({ "width": width, "height": height, "deviceScaleFactor": input["deviceScaleFactor"].as_f64().unwrap_or(1.0), "mobile": input["mobile"] == true });
            self.call("Emulation.setDeviceMetricsOverride", metrics)?;
        }
        if let Some(touch) = input["touch"].as_bool() {
            self.call("Emulation.setTouchEmulationEnabled", json!({ "enabled": touch }))?;
        }
        if let Some(agent) = input["userAgent"].as_str() {
            self.call("Emulation.setUserAgentOverride", json!({ "userAgent": agent }))?;
        }
        done()
    }

    fn clear(&self, input: &Value) -> Answer {
        let what = input["what"].as_str().unwrap_or("all");
        if !["storage", "cache", "cookies", "all"].contains(&what) {
            return Err(format!("clear takes storage, cache, cookies or all, not {what}"));
        }
        if what == "cookies" || what == "all" {
            self.call("Network.clearBrowserCookies", json!({}))?;
        }
        if what == "cache" || what == "all" {
            self.call("Network.clearBrowserCache", json!({}))?;
        }
        if what == "storage" || what == "all" {
            let origin = self.evaluate("location.origin")?;
            self.call("Storage.clearDataForOrigin", json!({ "origin": origin, "storageTypes": "local_storage,session_storage,indexeddb,cache_storage,service_workers,websql" }))?;
        }
        done()
    }

    fn wait(&self, input: &Value) -> Answer {
        if let Some(pause) = input["ms"].as_u64() {
            thread::sleep(Duration::from_millis(pause));
            return done();
        }
        let asked = Value::Object(target(input)?);
        self.until(input, &format!("{asked} did not appear"), || self.find(&asked, json!({ "peek": true })).is_ok()).and_then(|()| done())
    }

    fn press(&self, key: &str, text: &str, code: u64, modifiers: u64) -> Result<(), String> {
        let event = |kind: &str| json!({ "type": kind, "key": key, "text": text, "unmodifiedText": text, "windowsVirtualKeyCode": code, "nativeVirtualKeyCode": code, "modifiers": modifiers });
        self.call("Input.dispatchKeyEvent", event(if text.is_empty() { "rawKeyDown" } else { "keyDown" }))?;
        self.call("Input.dispatchKeyEvent", event("keyUp")).map(drop)
    }

    fn keys(&self, input: &Value) -> Answer {
        for combo in input["keys"].as_array().ok_or("key needs keys, like [\"ctrl+a\", \"enter\"]")?.iter().filter_map(Value::as_str) {
            let mut parts: Vec<&str> = combo.split('+').collect();
            let name = parts.pop().unwrap_or("").to_lowercase();
            let held = modifiers(parts.into_iter())?;
            let plain = held & !8 == 0;
            match (KEYS.iter().find(|(known, ..)| *known == name), name.chars().next().filter(|_| name.chars().count() == 1)) {
                (Some((_, key, text, code)), _) => self.press(key, if plain { text } else { "" }, *code, held)?,
                (None, Some(letter)) => {
                    let typed = if held & 8 == 8 { letter.to_ascii_uppercase() } else { letter }.to_string();
                    self.press(&typed, if plain { &typed } else { "" }, u64::from(letter.to_ascii_uppercase() as u8), held)?;
                }
                (None, None) => match name.strip_prefix('f').and_then(|number| number.parse::<u64>().ok()).filter(|number| (1..=12).contains(number)) {
                    Some(number) => self.press(&format!("F{number}"), "", 111 + number, held)?,
                    None => return Err(format!("unknown key {combo}")),
                },
            }
        }
        done()
    }

    fn type_text(&self, input: &Value) -> Answer {
        let text = input["text"].as_str().ok_or("type needs text")?;
        if input.get("ref").is_some() || input.get("selector").is_some() || input.get("x").is_some() {
            let mut field = input.clone();
            field["text"] = Value::Null;
            self.click(&field, 1)?;
        }
        if input["clear"] == true {
            self.evaluate("document.execCommand('selectAll')")?;
            self.press("Delete", "", 46, 0)?;
        }
        let delay = Duration::from_millis(input["delay"].as_u64().unwrap_or(0));
        for letter in text.chars() {
            match letter {
                '\n' => self.press("Enter", "\r", 13, 0)?,
                letter if letter.is_ascii() => self.press(&letter.to_string(), &letter.to_string(), u64::from(letter.to_ascii_uppercase() as u8), 0)?,
                letter => drop(self.call("Input.insertText", json!({ "text": letter.to_string() }))?),
            }
            thread::sleep(delay);
        }
        if input["submit"] == true {
            self.press("Enter", "\r", 13, 0)?;
        }
        done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Default)]
    struct Recorded {
        calls: Mutex<Vec<(String, Value)>>,
        tabs: Mutex<Tabs>,
        polls: Mutex<u32>,
        history: Mutex<i64>,
    }

    struct Fake(Arc<Recorded>);

    impl Host for Fake {
        fn tabs(&self, _: &str) -> Tabs {
            self.0.tabs.lock().unwrap().clone()
        }

        fn open_tab(&self, _: &str) -> Result<String, String> {
            let mut tabs = self.0.tabs.lock().unwrap();
            let id = (tabs.ids.len() + 1).to_string();
            tabs.ids.push(id.clone());
            tabs.active = Some(id.clone());
            Ok(id)
        }

        fn activate(&self, _: &str, tab: &str) -> Result<(), String> {
            let mut tabs = self.0.tabs.lock().unwrap();
            if !tabs.ids.iter().any(|id| id == tab) {
                return Err(format!("there is no tab {tab}"));
            }
            tabs.active = Some(tab.to_owned());
            Ok(())
        }

        fn close_tab(&self, _: &str, tab: &str) {
            let mut tabs = self.0.tabs.lock().unwrap();
            tabs.ids.retain(|id| id != tab);
            tabs.active = tabs.ids.last().cloned();
        }

        fn call(&self, workspace: &str, tab: &str, method: &str, params: Value) -> Result<Value, String> {
            assert_eq!(workspace, "ws");
            assert!(self.0.tabs.lock().unwrap().ids.iter().any(|id| id == tab), "call into a tab that is not open: {tab}");
            self.0.calls.lock().unwrap().push((method.to_owned(), params.clone()));
            let expression = params["expression"].as_str().unwrap_or("");
            let value = |value: Value| Ok(json!({ "result": { "value": value } }));
            let poll = || {
                let mut polls = self.0.polls.lock().unwrap();
                *polls += 1;
                *polls >= 3
            };
            match method {
                "Page.navigate" if params["url"] == "bad://" => Ok(json!({ "errorText": "net::ERR_UNKNOWN_URL_SCHEME" })),
                "Page.navigate" if params["url"] == "https://a.test/#part" => Ok(json!({ "frameId": "f" })),
                "Page.navigate" => Ok(json!({ "frameId": "f", "loaderId": "l" })),
                "Page.getNavigationHistory" => Ok(json!({ "currentIndex": *self.0.history.lock().unwrap(), "entries": [{ "id": 10 }, { "id": 11 }] })),
                "Page.captureScreenshot" => Ok(json!({ "data": BASE64.encode(b"\x89PNG") })),
                "Runtime.evaluate" if expression.starts_with("!window.__dockLeaving") => value(json!(poll())),
                "Runtime.evaluate" if expression.contains("location.href, title") => value(json!({ "url": format!("https://a.test/{tab}"), "title": "A" })),
                "Runtime.evaluate" if expression == "location.origin" => value(json!("https://a.test")),
                "Runtime.evaluate" if expression == "1 + 1" => value(json!(2)),
                "Runtime.evaluate" if expression == "boom" => Ok(json!({ "exceptionDetails": { "exception": { "description": "ReferenceError: boom is not defined\n    at <anonymous>:1:1" } } })),
                "Runtime.evaluate" if expression.contains("__dockRefs = refs") => value(json!({ "title": "A", "elements": [{ "ref": "e1" }], "asked": expression.contains(r#"({"max":5,"maxChars":20000})"#) })),
                "Runtime.evaluate" if expression.contains("cursor.style.left") => value(Value::Null),
                "Runtime.evaluate" if expression.contains(r#""ref":"e9""#) => value(json!({ "error": "ref e9 is not on this page any more: take a new snapshot" })),
                "Runtime.evaluate" if expression.contains("Never") => value(json!({ "error": "no visible element shows the text Never" })),
                "Runtime.evaluate" if expression.contains(r#""peek":true"#) => value(if poll() { json!({ "found": true }) } else { json!({ "error": "nothing matches" }) }),
                "Runtime.evaluate" if expression.contains(r#""element":true"#) => Ok(json!({ "result": { "type": "object", "subtype": "node", "objectId": "node-7" } })),
                "Runtime.evaluate" if expression.contains(r#""select":["b"]"#) => value(json!({ "value": ["b"] })),
                "Runtime.evaluate" if expression.contains("#file") => value(json!({ "x": 1, "y": 2, "checked": false, "file": true })),
                "Runtime.evaluate" if expression.contains("#on") => value(json!({ "x": 10, "y": 20, "checked": true })),
                "Runtime.evaluate" if expression.contains("#drop") => value(json!({ "x": 160, "y": 170, "checked": false })),
                "Runtime.evaluate" if expression.contains("scrollIntoView") => value(json!({ "x": 40, "y": 50, "checked": false })),
                _ => Ok(json!({})),
            }
        }

        fn show(&self, _: &str, visible: bool) -> Result<(), String> {
            self.0.tabs.lock().unwrap().visible = visible;
            Ok(())
        }

        fn dialog(&self, _: &str, input: &Value) -> Result<Value, String> {
            Ok(json!({ "asked": input["op"] }))
        }

        fn close(&self, _: &str) {
            *self.0.tabs.lock().unwrap() = Tabs::default();
        }
    }

    fn browser() -> (Browser, Arc<Recorded>) {
        let recorded = Arc::new(Recorded::default());
        (Browser::new(Box::new(Fake(recorded.clone()))), recorded)
    }

    fn sent(recorded: &Recorded, method: &str) -> Vec<Value> {
        std::mem::take(&mut *recorded.calls.lock().unwrap()).into_iter().filter(|(called, _)| called == method).map(|(_, params)| params).collect()
    }

    fn methods(recorded: &Recorded) -> Vec<String> {
        std::mem::take(&mut *recorded.calls.lock().unwrap()).into_iter().map(|(called, _)| called).filter(|called| called != "Runtime.evaluate").collect()
    }

    fn mouse(recorded: &Recorded) -> Vec<(String, i64, i64, u64)> {
        let events = sent(recorded, "Input.dispatchMouseEvent");
        events.iter().map(|event| (event["type"].as_str().unwrap().trim_start_matches("mouse").to_owned(), event["x"].as_i64().unwrap(), event["y"].as_i64().unwrap(), event["clickCount"].as_u64().unwrap_or(0))).collect()
    }

    fn keys(recorded: &Recorded) -> Vec<(String, String, String, u64)> {
        let events = sent(recorded, "Input.dispatchKeyEvent");
        let text = |event: &Value, field: &str| event[field].as_str().unwrap().to_owned();
        events.iter().filter(|event| event["type"] != "keyUp").map(|event| (text(event, "type"), text(event, "key"), text(event, "text"), event["modifiers"].as_u64().unwrap())).collect()
    }

    fn run(browser: &Browser, input: Value) -> Value {
        browser.command("ws", &input).unwrap_or_else(|problem| panic!("{input}: {problem}"))
    }

    fn fails(browser: &Browser, input: Value) -> String {
        browser.command("ws", &input).unwrap_err()
    }

    #[test]
    fn state_does_not_open_a_browser_and_navigate_waits_for_the_new_page() {
        let (browser, recorded) = browser();
        assert_eq!(run(&browser, json!({})), json!({ "open": false, "visible": false, "activeTab": null, "tabs": [], "dialogs": [], "downloads": [], "ask": null }));
        assert!(recorded.calls.lock().unwrap().is_empty());
        let state = run(&browser, json!({ "action": "navigate", "url": "https://a.test/" }));
        assert_eq!(state, json!({ "open": true, "visible": false, "activeTab": "1", "tabs": [{ "id": "1", "url": "https://a.test/1", "title": "A", "active": true }], "dialogs": [], "downloads": [], "ask": null }));
        assert_eq!(*recorded.polls.lock().unwrap(), 3);
        assert_eq!(sent(&recorded, "Page.navigate"), [json!({ "url": "https://a.test/" })]);

        run(&browser, json!({ "action": "navigate", "url": "https://a.test/#part" }));
        run(&browser, json!({ "action": "navigate", "url": "https://a.test/", "waitUntil": "none" }));
        assert_eq!(*recorded.polls.lock().unwrap(), 3);
        assert!(fails(&browser, json!({ "action": "navigate", "url": "bad://" })).contains("ERR_UNKNOWN_URL_SCHEME"));
        assert!(fails(&browser, json!({ "action": "navigate" })).contains("needs a url"));
        assert!(fails(&browser, json!({ "action": "navigate", "url": "https://a.test/", "waitUntil": "soon" })).contains("soon"));
        run(&browser, json!({ "action": "show" }));
        assert_eq!(run(&browser, json!({ "action": "state" }))["visible"], true);
        run(&browser, json!({ "action": "hide" }));
        run(&browser, json!({ "action": "close" }));
        assert_eq!(run(&browser, json!({ "action": "state" }))["open"], false);
    }

    #[test]
    fn snapshot_click_type_and_screenshot_send_the_right_protocol_calls() {
        let (browser, recorded) = browser();
        let snapshot = run(&browser, json!({ "action": "snapshot", "max": 5 }));
        assert_eq!((&snapshot["elements"][0]["ref"], &snapshot["asked"]), (&json!("e1"), &json!(true)));
        recorded.calls.lock().unwrap().clear();

        assert_eq!(run(&browser, json!({ "action": "click", "ref": "e1", "modifiers": ["ctrl", "shift"] })), json!({ "ok": true, "x": 40, "y": 50 }));
        let cursor = recorded.calls.lock().unwrap().iter().filter(|(_, params)| params["expression"].as_str().is_some_and(|script| script.contains("cursor.style.left") && script.contains(r#"({"x":40,"y":50})"#))).count();
        assert_eq!(cursor, 1);
        let events = sent(&recorded, "Input.dispatchMouseEvent");
        assert_eq!(events.iter().map(|event| (event["type"].as_str().unwrap(), event["clickCount"].as_u64().unwrap(), event["modifiers"].as_u64().unwrap())).collect::<Vec<_>>(), [("mouseMoved", 0, 10), ("mousePressed", 1, 10), ("mouseReleased", 1, 10)]);

        run(&browser, json!({ "action": "dblclick", "x": 7.4, "y": 9.6, "button": "right" }));
        assert_eq!(mouse(&recorded), [("Moved", 7, 10, 0), ("Pressed", 7, 10, 1), ("Released", 7, 10, 1), ("Pressed", 7, 10, 2), ("Released", 7, 10, 2)].map(|(kind, x, y, count)| (kind.to_owned(), x, y, count)));
        run(&browser, json!({ "action": "hover", "selector": "#menu" }));
        assert_eq!(mouse(&recorded), [("Moved".to_owned(), 40, 50, 0)]);
        assert!(fails(&browser, json!({ "action": "click", "ref": "e9" })).contains("take a new snapshot"));
        assert!(fails(&browser, json!({ "action": "click" })).contains("say where"));
        assert!(fails(&browser, json!({ "action": "click", "x": 1, "y": 1, "modifiers": ["hyper"] })).contains("hyper"));
        recorded.calls.lock().unwrap().clear();

        run(&browser, json!({ "action": "type", "selector": "#q", "text": "a\u{e9}\n", "clear": true, "submit": true }));
        let pressed: Vec<(String, Value)> = recorded.calls.lock().unwrap().iter().filter(|(method, params)| method.starts_with("Input.") && params["type"] != "keyUp").map(|(method, params)| (method.clone(), params.get("key").or(params.get("type")).or(params.get("text")).unwrap().clone())).collect();
        let expected = [("Mouse", "mouseMoved"), ("Mouse", "mousePressed"), ("Mouse", "mouseReleased"), ("Key", "Delete"), ("Key", "a"), ("insertText", "\u{e9}"), ("Key", "Enter"), ("Key", "Enter")];
        assert_eq!(pressed.len(), expected.len());
        for ((method, what), (wanted_method, wanted)) in pressed.iter().zip(expected) {
            assert!(method.contains(wanted_method) && what == wanted, "{method} {what} is not {wanted_method} {wanted}");
        }
        assert!(fails(&browser, json!({ "action": "type" })).contains("needs text"));
        assert_eq!(browser.screenshot("ws").unwrap(), b"\x89PNG");
        assert_eq!(fails(&browser, json!({ "action": "fly" })), "unknown browser action fly");
        assert_eq!(run(&browser, json!({ "action": "dialog", "op": "status" })), json!({ "asked": "status" }));
    }

    #[test]
    fn keys_scroll_drag_select_check_evaluate_and_wait() {
        let (browser, recorded) = browser();
        run(&browser, json!({ "action": "key", "keys": ["ctrl+a", "Enter", "shift+x", "z", "F5", "alt+left"] }));
        let expected = [("rawKeyDown", "a", "", 2), ("keyDown", "Enter", "\r", 0), ("keyDown", "X", "X", 8), ("keyDown", "z", "z", 0), ("rawKeyDown", "F5", "", 0), ("rawKeyDown", "ArrowLeft", "", 1)];
        assert_eq!(keys(&recorded), expected.map(|(kind, key, text, held)| (kind.to_owned(), key.to_owned(), text.to_owned(), held)));
        assert!(fails(&browser, json!({ "action": "key", "keys": ["hyper+a"] })).contains("hyper"));
        assert!(fails(&browser, json!({ "action": "key", "keys": ["nokey"] })).contains("nokey"));
        assert!(fails(&browser, json!({ "action": "key" })).contains("needs keys"));
        recorded.calls.lock().unwrap().clear();

        run(&browser, json!({ "action": "scroll", "deltaY": -300 }));
        let wheel = sent(&recorded, "Input.dispatchMouseEvent");
        assert_eq!((&wheel[0]["type"], &wheel[0]["deltaY"], &wheel[0]["deltaX"]), (&json!("mouseWheel"), &json!(-300.0), &json!(0.0)));
        run(&browser, json!({ "action": "scroll", "selector": "#far" }));
        assert!(mouse(&recorded).is_empty());

        run(&browser, json!({ "action": "drag", "from": { "x": 40, "y": 50 }, "to": { "selector": "#drop" } }));
        let moves = mouse(&recorded);
        assert_eq!((moves.len(), &moves[1], &moves[7], moves.last().unwrap()), (15, &("Pressed".to_owned(), 40, 50, 1), &("Moved".to_owned(), 100, 110, 0), &("Released".to_owned(), 160, 170, 1)));
        assert!(fails(&browser, json!({ "action": "drag", "x": 1, "y": 1 })).contains("needs to"));

        run(&browser, json!({ "action": "mouse", "op": "down", "x": 5, "y": 6 }));
        run(&browser, json!({ "action": "mouse", "op": "move", "x": 9, "y": 6 }));
        run(&browser, json!({ "action": "mouse", "op": "up", "x": 9, "y": 6 }));
        assert_eq!(mouse(&recorded), [("Pressed", 5, 6, 1), ("Moved", 9, 6, 0), ("Released", 9, 6, 1)].map(|(kind, x, y, count)| (kind.to_owned(), x, y, count)));
        assert!(fails(&browser, json!({ "action": "mouse", "x": 1, "y": 1 })).contains("op"));

        assert_eq!(run(&browser, json!({ "action": "select", "selector": "#pick", "values": ["b"] })), json!({ "value": ["b"] }));
        assert!(fails(&browser, json!({ "action": "select", "selector": "#pick" })).contains("needs values"));
        recorded.calls.lock().unwrap().clear();
        assert_eq!(run(&browser, json!({ "action": "check", "selector": "#on" })), json!({ "ok": true, "checked": true }));
        assert!(mouse(&recorded).is_empty());
        run(&browser, json!({ "action": "check", "selector": "#on", "checked": false }));
        assert_eq!(mouse(&recorded).len(), 3);

        assert_eq!(run(&browser, json!({ "action": "evaluate", "expression": "1 + 1" })), json!({ "value": 2 }));
        assert_eq!(fails(&browser, json!({ "action": "evaluate", "expression": "boom" })), "ReferenceError: boom is not defined");
        run(&browser, json!({ "action": "wait", "selector": "#late" }));
        assert_eq!(*recorded.polls.lock().unwrap(), 3);
        run(&browser, json!({ "action": "wait", "ms": 1 }));
        assert!(fails(&browser, json!({ "action": "wait", "text": "Never", "timeout": 150 })).contains("did not appear within 0.15 s"));
    }

    #[test]
    fn tabs_upload_emulate_clear_and_idle_close() {
        let (browser, recorded) = browser();
        run(&browser, json!({ "action": "navigate", "url": "https://a.test/", "waitUntil": "none" }));
        let two = run(&browser, json!({ "action": "navigate", "url": "https://b.test/", "newTab": true, "waitUntil": "none" }));
        assert_eq!((&two["activeTab"], two["tabs"].as_array().unwrap().len(), &two["tabs"][0]["active"]), (&json!("2"), 2, &json!(false)));
        let three = run(&browser, json!({ "action": "tab", "op": "new" }));
        assert_eq!(three["activeTab"], "3");
        assert_eq!(run(&browser, json!({ "action": "tab", "op": "activate", "tabId": "1" }))["activeTab"], "1");
        assert!(fails(&browser, json!({ "action": "tab", "op": "activate", "tabId": "9" })).contains("no tab 9"));
        assert!(fails(&browser, json!({ "action": "click", "tabId": "9", "x": 1, "y": 1 })).contains("no tab 9"));
        assert_eq!(run(&browser, json!({ "action": "evaluate", "expression": "1 + 1", "tabId": "2" })), json!({ "value": 2 }));
        let closed = run(&browser, json!({ "action": "tab", "op": "close", "tabId": "3" }));
        assert_eq!(closed["tabs"].as_array().unwrap().len(), 2);
        assert_eq!(run(&browser, json!({ "action": "tab" }))["tabs"][1]["url"], "https://a.test/2");
        recorded.calls.lock().unwrap().clear();

        *recorded.polls.lock().unwrap() = 0;
        run(&browser, json!({ "action": "tab", "op": "forward" }));
        assert_eq!(sent(&recorded, "Page.navigateToHistoryEntry"), [json!({ "entryId": 11 })]);
        assert!(fails(&browser, json!({ "action": "tab", "op": "back" })).contains("no page in that direction"));
        *recorded.history.lock().unwrap() = 1;
        assert!(fails(&browser, json!({ "action": "tab", "op": "forward" })).contains("no page in that direction"));
        recorded.calls.lock().unwrap().clear();
        *recorded.polls.lock().unwrap() = 0;
        run(&browser, json!({ "action": "tab", "op": "reload" }));
        run(&browser, json!({ "action": "tab", "op": "stop" }));
        assert_eq!(methods(&recorded), ["Page.reload", "Page.stopLoading"]);
        assert!(fails(&browser, json!({ "action": "tab", "op": "spin" })).contains("spin"));

        let file = std::env::current_exe().unwrap().display().to_string();
        run(&browser, json!({ "action": "upload", "selector": "#file", "files": [file] }));
        assert_eq!(sent(&recorded, "DOM.setFileInputFiles"), [json!({ "files": [file], "objectId": "node-7" })]);
        assert!(fails(&browser, json!({ "action": "upload", "selector": "#file", "files": ["Z:/no/such/file.txt"] })).contains("no file Z:/no/such/file.txt"));
        assert!(fails(&browser, json!({ "action": "upload", "selector": "#on", "files": [file] })).contains("file input"));
        recorded.calls.lock().unwrap().clear();

        run(&browser, json!({ "action": "emulate", "width": 390, "height": 844, "mobile": true, "touch": true, "userAgent": "Phone" }));
        run(&browser, json!({ "action": "emulate", "reset": true }));
        let emulated = methods(&recorded);
        assert_eq!(emulated[..3], ["Emulation.setDeviceMetricsOverride", "Emulation.setTouchEmulationEnabled", "Emulation.setUserAgentOverride"]);
        assert_eq!(emulated[3], "Emulation.clearDeviceMetricsOverride");
        run(&browser, json!({ "action": "clear", "what": "cookies" }));
        assert_eq!(methods(&recorded), ["Network.clearBrowserCookies"]);
        run(&browser, json!({ "action": "clear" }));
        assert_eq!(methods(&recorded), ["Network.clearBrowserCookies", "Network.clearBrowserCache", "Storage.clearDataForOrigin"]);
        assert!(fails(&browser, json!({ "action": "clear", "what": "history" })).contains("history"));

        assert!(browser.close_idle(Duration::from_secs(60)).is_empty());
        run(&browser, json!({ "action": "show" }));
        assert!(browser.close_idle(Duration::ZERO).is_empty());
        run(&browser, json!({ "action": "hide" }));
        assert!(fails(&browser, json!({ "action": "ask" })).contains("needs a reason"));
        let asked = run(&browser, json!({ "action": "ask", "reason": "Log in", "url": "https://a.test/login", "from": "s1" }));
        assert_eq!((&asked["ask"]["reason"], &asked["ask"]["from"]), (&json!("Log in"), &json!("s1")));
        assert_eq!(sent(&recorded, "Page.navigate"), [json!({ "url": "https://a.test/login" })]);
        assert!(browser.close_idle(Duration::ZERO).is_empty());
        assert_eq!(run(&browser, json!({ "action": "ask", "op": "done" }))["closed"]["from"], "s1");
        assert_eq!(run(&browser, json!({}))["ask"], Value::Null);
        assert_eq!(browser.close_idle(Duration::ZERO), ["ws"]);
        assert_eq!(run(&browser, json!({}))["open"], false);
    }
}
