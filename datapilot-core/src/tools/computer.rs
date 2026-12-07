//! `computer` tool: drives macOS apps through the bundled "DataPilot Computer Use" helper — the macOS Computer Use helper
//! of DeepSeek Harness (MIT, vendored in third_party/dsh-cua-macos). The helper is a signed app with its own
//! Accessibility / Screen Recording grants; it acts on one app's windows in the background (AX actions, events posted to
//! that process, window screenshots) without taking over the user's pointer. The core runs the helper's stdio proxy per
//! chat (JSON lines: {id, method, params} → {id, result | error}); stopping a turn kills the proxy, which cancels the
//! running operation and releases held keys / buttons inside the helper.
//! Model API (Codex-style): the model names an app; app handles, windows, snapshot ids and screenshot geometry stay here.
//! After a state-changing action the tool reads the app again and returns the accessibility-tree diff (+ a window
//! screenshot for vision models). `steps` runs up to 20 actions in one call and stops at the first failure.
//! Runs outside the kernel sandbox → state-changing actions are `external` risk (approval in ask / auto mode, denied in
//! plan mode, never available to sub-agents). Off unless settings.computerUseEnabled; per-turn action cap; keychain,
//! password managers, System Settings, DataPilot itself and web browsers are refused.
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::{imp, with_risk, Impl, ToolCtx, ToolResult};
use crate::paths::Paths;
use crate::permissions::Risk;
use crate::text;
use crate::types::ImagePart;

pub fn register(m: &mut HashMap<&'static str, Impl>) {
    m.insert("computer", with_risk(imp(computer, summary), risk));
}

const READ_ONLY: &[&str] = &["list_apps", "get_app_state", "wait", "sheet_read"];
pub const ACTIONS: &[&str] = &["list_apps", "get_app_state", "click", "set_value", "select_text", "perform_action", "type_text", "paste",
                               "press_key", "scroll", "drag", "activate", "wait", "sheet_read", "sheet_write", "sheet_format"];
pub const MAX_STEPS: usize = 20;

pub const BLOCKED_BUNDLES: &[&str] = &["com.apple.keychainaccess", "com.apple.systempreferences", "com.apple.Passwords",
                                       "com.1password.1password", "com.agilebits.onepassword7", "com.bitwarden.desktop"];
const SELF_BUNDLES: &[&str] = &["io.github.datapilot.desktop", "io.github.datapilot.computer-use", "io.github.datapilot.core"];

/// Web browsers: the computer tool refuses to drive them — web pages go through the browser tool (DataPilot's own Chrome
/// with real DOM access: iframes, dropdowns, downloads, waits), never the user's everyday browser.
pub const BROWSER_BUNDLES: &[&str] = &["com.google.Chrome", "com.google.Chrome.beta", "com.google.Chrome.dev", "com.google.Chrome.canary",
    "com.google.chrome.for.testing", "org.chromium.Chromium", "com.apple.Safari", "com.apple.SafariTechnologyPreview", "com.microsoft.edgemac",
    "com.microsoft.edgemac.Beta", "org.mozilla.firefox", "org.mozilla.firefoxdeveloperedition", "company.thebrowser.Browser", "com.brave.Browser",
    "com.operasoftware.Opera", "com.vivaldi.Vivaldi"];
pub const USE_BROWSER: &str = "computer 工具不能操作浏览器（Chrome / Safari / Edge 等）。网页任务请改用 browser 工具：它在 DataPilot 专用的 Chrome 窗口里按元素操作（支持登录后继续、iframe、下拉框、弹窗、下载、等待），不要再尝试用 computer 打开或操作浏览器。/ The computer tool does not operate web browsers: use the browser tool for web pages.";
const OFF: &str = "Computer Use 未开启（设置 → 扩展 → Computer Use）/ Computer Use is off";
const NO_COORDS: &str = "当前模型看不到截图，坐标无法对准：请用 element 编号（get_app_state 结果里的数字），或用键盘（press_key / type_text / paste）。/ This model sees no screenshot: use element ids or the keyboard, not coordinates.";
const MISSING: &str = "找不到 Computer Use 组件（DataPilot Computer Use.app），请重新安装 DataPilot / Computer Use helper not found";

/// Is this app (name or bundle id) a web browser?
pub fn is_browser(name_or_bundle: &str) -> bool {
    let l = name_or_bundle.trim().trim_end_matches(".app").to_lowercase();
    if l.is_empty() { return false; }
    BROWSER_BUNDLES.iter().any(|b| b.to_lowercase() == l)
        || ["chrome", "chromium", "safari", "firefox", "浏览器", "browser"].iter().any(|k| l.contains(k))
        || ["arc", "edge", "microsoft edge", "brave", "opera", "vivaldi"].contains(&l.as_str())
}

fn refuse(bundle: &str, name: &str) -> Result<(), String> {
    if BLOCKED_BUNDLES.contains(&bundle) { return Err(format!("出于安全考虑，不能操作「{name}」（{bundle}）/ refused for safety")); }
    if SELF_BUNDLES.contains(&bundle) { return Err("不能用 computer 操作 DataPilot 自己 / cannot operate DataPilot itself".into()); }
    if is_browser(bundle) || is_browser(name) { return Err(USE_BROWSER.into()); }
    Ok(())
}

fn risk(a: &Value) -> Risk {
    match expand(a) {
        Ok(steps) if steps.iter().all(|s| READ_ONLY.contains(&s["action"].as_str().unwrap_or(""))) => Risk::ReadOnly,
        _ => Risk::External,
    }
}

fn one(a: &Value) -> String {
    let mut s = a["action"].as_str().unwrap_or("").to_string();
    if let Some(x) = a["app"].as_str() { s += &format!(" {x}"); }
    if let Some(e) = elem(a, "element") { s += &format!(" [{e}]"); }
    for k in ["coordinate", "to_coordinate"] {
        if let Some(c) = a[k].as_array() { s += &format!(" @{:?}", c.iter().filter_map(|v| v.as_f64()).map(|v| v as i64).collect::<Vec<_>>()); }
    }
    if let Some(e) = elem(a, "to_element") { s += &format!(" → [{e}]"); }
    if let Some(n) = a["name"].as_str() { s += &format!(" {n}"); }
    if let Some(t) = a["text"].as_str() { s += &format!(" “{}”", text::prefix(t, 40)); }
    if !a["value"].is_null() { s += &format!(" = {}", text::prefix(&a["value"].as_str().map(String::from).unwrap_or_else(|| a["value"].to_string()), 40)); }
    if let Some(k) = a["key"].as_str() { let (k, m) = split_key(k, &modifiers(&a["modifiers"])); s += &format!(" {}", m.into_iter().chain([k]).collect::<Vec<_>>().join("+")); }
    if let Some(d) = a["direction"].as_str() { s += &format!(" {d}"); }
    for k in ["workbook", "sheet", "cell", "range"] { if let Some(v) = a[k].as_str() { s += &format!(" {k}={v}"); } }
    if a["new_workbook"] == true { s += " （新建工作簿）"; }
    if a["overwrite"] == true { s += " （覆盖已有内容）"; }
    s
}

fn summary(a: &Value) -> String {
    match expand(a) {
        Ok(steps) if a["action"] == "steps" =>
            format!("电脑操作（{} 步）：{}", steps.len(), steps.iter().enumerate().map(|(i, s)| format!("{}. {}", i + 1, one(s))).collect::<Vec<_>>().join("；")),
        _ => format!("电脑操作：{}", one(a)),
    }
}

/// `steps` → its steps (each inherits the top-level `app`); any other action → itself.
pub fn expand(a: &Value) -> Result<Vec<Value>, String> {
    let act = a["action"].as_str().unwrap_or("");
    if act != "steps" {
        if !ACTIONS.contains(&act) { return Err(format!("unknown action '{act}'")); }
        return Ok(vec![a.clone()]);
    }
    let steps = a["steps"].as_array().filter(|s| !s.is_empty()).ok_or("action=steps 需要非空的 steps 数组 / steps must be a non-empty array")?;
    if steps.len() > MAX_STEPS { return Err(format!("steps 最多 {MAX_STEPS} 步 / at most {MAX_STEPS} steps")); }
    steps.iter().enumerate().map(|(n, s)| {
        if !s.is_object() { return Err(format!("第 {} 步必须是对象 / step {} must be an object", n + 1, n + 1)); }
        let sa = s["action"].as_str().unwrap_or("");
        if !ACTIONS.contains(&sa) { return Err(format!("第 {} 步的 action「{sa}」无效 / invalid action in step {}", n + 1, n + 1)); }
        let mut s = s.clone();
        if s.get("app").is_none_or(Value::is_null) { if let Some(app) = a.get("app").filter(|v| v.is_string()) { s["app"] = app.clone(); } }
        Ok(s)
    }).collect()
}

/// Settings / per-turn cap check before an action. None = go.
pub fn gate(enabled: bool, action: &str, steps_taken: usize, cap: usize) -> Option<String> {
    if !enabled { return Some(OFF.into()); }
    if !READ_ONLY.contains(&action) && steps_taken > cap.max(1) {
        return Some(format!("本轮电脑操作已达上限（{cap} 步，设置中可调）。请停止操作并向用户汇报进度。/ Per-turn desktop action limit reached."));
    }
    None
}

// ---------- helper process ----------
const HELPER: &str = "DataPilot Computer Use.app/Contents/MacOS/datapilot-cua";

/// DP_CUA_HELPER, else DataPilot.app/Contents/Helpers/… next to this binary, else <repo>/build/cua/… (development).
pub fn helper_path(paths: &Paths) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("DP_CUA_HELPER") { let p = PathBuf::from(p); if p.exists() { return Some(p); } }
    let bundled = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.parent()?.join("Helpers").join(HELPER)));
    if let Some(p) = bundled.filter(|p| p.exists()) { return Some(p); }
    paths.resources.parent().map(|r| r.join("build/cua").join(HELPER)).filter(|p| p.exists())
}

#[derive(Debug, Clone)]
pub struct CuaError { pub code: String, pub message: String }

impl CuaError {
    fn new(code: &str, m: impl Into<String>) -> Self { CuaError { code: code.into(), message: m.into() } }
    /// The connection (and every handle / snapshot it owned) is gone.
    fn fatal(&self) -> bool { ["HOST_EOF", "HOST_TIMEOUT", "CANCELLED"].contains(&self.code.as_str()) }
}

struct Conn { child: Child, stdin: ChildStdin, rx: Receiver<Value>, next: u64, stderr: Arc<Mutex<VecDeque<String>>> }

impl Conn {
    fn spawn(exe: &Path) -> Result<Conn, CuaError> {
        let mut child = Command::new(exe).args(["--timeout-ms", "30000", "--ax-timeout-ms", "3000", "--screenshot-timeout-ms", "5000"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
            .map_err(|e| CuaError::new("HOST_EOF", format!("无法启动 Computer Use 组件 / cannot start helper: {e}")))?;
        let (stdin, stdout, stderr) = (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                if v["type"] == "diagnostic" { continue; }
                if tx.send(v).is_err() { break; }
            }
        });
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let t = tail.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut g = t.lock().unwrap();
                g.push_back(text::prefix(&line, 300));
                if g.len() > 5 { g.pop_front(); }
            }
        });
        Ok(Conn { child, stdin, rx, next: 0, stderr: tail })
    }

    fn exited(&self) -> CuaError {
        let tail: Vec<String> = self.stderr.lock().unwrap().iter().cloned().collect();
        CuaError::new("HOST_EOF", format!("Computer Use 组件已退出 / helper exited{}", if tail.is_empty() { String::new() } else { format!("：{}", tail.join(" | ")) }))
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration, cancel: &AtomicBool) -> Result<Value, CuaError> {
        self.next += 1;
        let id = self.next.to_string();
        let line = json!({"id": id, "method": method, "params": params}).to_string();
        if writeln!(self.stdin, "{line}").and_then(|_| self.stdin.flush()).is_err() { return Err(self.exited()); }
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.load(Ordering::SeqCst) { return Err(CuaError::new("CANCELLED", "已被用户停止 / stopped by user")); }
            match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(v) => {
                    // the proxy itself failed (startup, protocol): it exits after this frame
                    if v["type"] == "error" { return Err(CuaError::new("HOST_EOF", format!("{}: {}", sv(&v["code"]), sv(&v["message"])))); }
                    if v["id"].as_str() != Some(id.as_str()) { continue; }
                    if let Some(e) = v.get("error") { return Err(CuaError::new(e["code"].as_str().unwrap_or("NATIVE_ERROR"), sv(&e["message"]))); }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
                Err(RecvTimeoutError::Timeout) if Instant::now() >= deadline => return Err(CuaError::new("HOST_TIMEOUT", format!("{method} 超时 / timed out"))),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(self.exited()),
            }
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); }
}

fn sv(v: &Value) -> &str { v.as_str().unwrap_or("") }
fn id_of(v: &Value) -> Option<String> { v.as_str().map(String::from).or_else(|| v.as_i64().map(|n| n.to_string())) }

/// Element id from the model: "12", 12 or "[12]".
fn elem(a: &Value, k: &str) -> Option<String> {
    let s = match &a[k] {
        Value::String(s) => s.trim().trim_matches(|c| c == '[' || c == ']').trim().to_string(),
        Value::Number(n) => n.as_i64()?.to_string(),
        _ => return None,
    };
    (!s.is_empty()).then_some(s)
}

/// Model modifier names → helper names.
fn modifiers(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|m| m.as_str()).map(norm_mod).filter(|m| !m.is_empty()).collect()
}
fn norm_mod(m: &str) -> String {
    match m.trim().to_lowercase().as_str() {
        "cmd" | "command" | "meta" | "super" | "⌘" => "command".into(),
        "ctrl" | "control" | "⌃" => "control".into(),
        "alt" | "option" | "opt" | "⌥" => "option".into(),
        "shift" | "⇧" => "shift".into(),
        "fn" => "fn".into(),
        _ => String::new(),
    }
}

/// "cmd+shift+s" → ("s", [command, shift]) merged with explicit modifiers; "+" alone stays a key.
pub fn split_key(key: &str, mods: &[String]) -> (String, Vec<String>) {
    let mut out: Vec<String> = mods.to_vec();
    let key = key.trim();
    let parts: Vec<&str> = if key.len() > 1 && key.contains('+') { key.split('+').filter(|p| !p.is_empty()).collect() } else { vec![key] };
    let mut main = parts.last().map(|s| s.to_string()).unwrap_or_default();
    for p in &parts[..parts.len().saturating_sub(1)] {
        let m = norm_mod(p);
        if !m.is_empty() && !out.contains(&m) { out.push(m); }
    }
    if key.ends_with("++") { main = "+".into(); }
    let main = match main.to_lowercase().as_str() { "enter" | "return" | "↩" => "return".into(), "esc" => "escape".into(), _ => main };
    (main, out)
}

/// Model coordinates → window-local points. relative1000: thousandths of the window; absolutePixels: pixels of the
/// latest screenshot of that window.
pub fn map_point(x: f64, y: f64, mode: &str, size: (f64, f64), img: Option<(f64, f64)>) -> Result<(f64, f64), String> {
    if !(x.is_finite() && y.is_finite()) || x < 0.0 || y < 0.0 { return Err("坐标必须是非负数 / coordinates must be >= 0".into()); }
    if mode == "absolutePixels" {
        let (iw, ih) = img.ok_or("用像素坐标前先 get_app_state 取得该窗口的截图 / take a screenshot of the window first")?;
        if x >= iw || y >= ih { return Err(format!("坐标超出截图范围（{iw}×{ih}）/ outside the screenshot")); }
        Ok((x * size.0 / iw, y * size.1 / ih))
    } else {
        if x > 1000.0 || y > 1000.0 { return Err("相对坐标的范围是 0-1000 / relative coordinates are 0-1000".into()); }
        Ok(((x / 1000.0 * size.0).min(size.0 - 1.0).max(0.0), (y / 1000.0 * size.1).min(size.1 - 1.0).max(0.0)))
    }
}

/// Helper error → message for the model (code, helper text, what to do next).
pub fn explain(e: CuaError) -> String {
    let hint = match e.code.as_str() {
        "STALE_SNAPSHOT" | "WINDOW_CHANGED" | "AX_OBSERVATION_UNAVAILABLE" => "界面已变化：先 get_app_state 重新读取，再用新的 element 编号操作。",
        "SCREENSHOT_REQUIRED" => "像素坐标需要先截图：调用 get_app_state（视觉模型会附上截图）。",
        "FOREGROUND_REQUIRED" => "这个操作需要应用在前台：先向用户说明原因，再用 action=activate 切到前台，然后重新 get_app_state。",
        "SESSION_LOCKED" | "SESSION_UNAVAILABLE" => "屏幕已锁定或桌面不可用：停止操作，请用户解锁后再继续。",
        "PERMISSION_DENIED" => "缺少系统权限：请用户在 DataPilot 设置 → 扩展 → Computer Use 中授权（辅助功能 / 屏幕录制，授权对象是「DataPilot Computer Use」）。",
        "STALE_APP" | "APP_UNAVAILABLE" => "应用已退出或已变化：重新 get_app_state。",
        "AMBIGUOUS_APP" => "有多个同名应用：改用 bundle id 或完整路径。",
        "PASTE_NOT_CONSUMED" => "应用没有接收粘贴：先 get_app_state 检查结果，不要直接重试。",
        "HOVER_UNAVAILABLE" | "UNSUPPORTED" => "该控件不支持这个操作：换一种方式（perform_action、坐标点击或键盘）。",
        "NATIVE_TIMEOUT" | "NATIVE_UNRESPONSIVE" => "应用没有响应：稍后 get_app_state 查看，不要重复输入。",
        "HOST_EOF" | "HOST_TIMEOUT" => "Computer Use 组件已重启，之前的界面编号失效：重新 get_app_state。",
        _ => "",
    };
    if e.code == "CANCELLED" { return e.message; }
    format!("[{}] {}{}{}", e.code, e.message, if hint.is_empty() { "" } else { " → " }, hint)
}

/// Shrink a PNG to at most `max` px wide (sips); returns (png, width, height).
fn shrink_png(png: &[u8], max: u32) -> Option<(Vec<u8>, f64, f64)> {
    let f = std::env::temp_dir().join(format!("dp-cua-{}.png", text::short_id(8)));
    std::fs::write(&f, png).ok()?;
    let dims = |f: &Path| -> Option<(u32, u32)> {
        let o = Command::new("/usr/bin/sips").args(["-g", "pixelWidth", "-g", "pixelHeight"]).arg(f).output().ok()?;
        let s = String::from_utf8_lossy(&o.stdout).to_string();
        let get = |k: &str| s.lines().find_map(|l| l.trim().strip_prefix(k).and_then(|v| v.trim().parse::<u32>().ok()));
        Some((get("pixelWidth:")?, get("pixelHeight:")?))
    };
    let r = (|| {
        let (w, _) = dims(&f)?;
        if w > max { Command::new("/usr/bin/sips").args(["--resampleWidth", &max.to_string()]).arg(&f).output().ok()?; }
        let (w, h) = dims(&f)?;
        Some((std::fs::read(&f).ok()?, w as f64, h as f64))
    })();
    let _ = std::fs::remove_file(&f);
    r
}

fn sleep_cancellable(secs: f64, cancel: &AtomicBool) {
    let end = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
    while Instant::now() < end && !cancel.load(Ordering::SeqCst) { std::thread::sleep(Duration::from_millis(50)); }
}

// ---------- per-chat state ----------
#[derive(Clone, Debug)]
struct Win { id: String, title: String, b: [f64; 4], on_screen: bool }
#[derive(Clone, Debug)]
struct Shot { window: String, img: (f64, f64), size: (f64, f64) }

#[derive(Default, Debug)]
struct App {
    handle: String, name: String, bundle: String,
    snapshot: Option<String>,
    /// windows ("" = whole app) whose last read was complete: the helper keeps a diff baseline for them
    base: HashSet<String>,
    /// the app's focused window at the last read (when it changes, e.g. a new document window, the tool moves to it)
    focused: Option<String>,
    window: Option<String>,
    windows: Vec<Win>,
    /// element id → global bounds [x, y, w, h] from the latest read
    elements: HashMap<String, [f64; 4]>,
    shot: Option<Shot>,
}

/// `consent`: asks the user before the first use of an app in this chat ({id, name, bundle, persistable} → allowed?).
/// None = allowed (tests).
struct Cx<'a> { cancel: &'a AtomicBool, vision: bool, mode: String, consent: Option<&'a dyn Fn(&Value) -> Result<bool, String>> }

#[derive(Default)]
struct Obs { window: Option<String>, include_menus: bool, max_elements: i64 }

#[derive(Debug)]
struct Out { text: String, app: Option<usize>, changed: bool, image: Option<ImagePart> }

/// `allowed` / `denied`: per-chat app consent by authorization id (kept when the helper restarts).
struct Sess { exe: PathBuf, conn: Option<Conn>, apps: Vec<App>, alias: HashMap<String, usize>, current: Option<usize>,
              allowed: HashSet<String>, denied: HashSet<String> }

static SESSIONS: LazyLock<Mutex<HashMap<String, Arc<Mutex<Sess>>>>> = LazyLock::new(Default::default);
static NO_CANCEL: AtomicBool = AtomicBool::new(false);

fn sess(id: &str, exe: PathBuf) -> Arc<Mutex<Sess>> {
    let mut g = SESSIONS.lock().unwrap();
    let s = g.entry(id.to_string()).or_insert_with(|| Arc::new(Mutex::new(Sess::new(exe.clone()))));
    if let Ok(mut x) = s.try_lock() { if x.exe != exe { x.reset(); x.exe = exe; } }
    s.clone()
}

/// Chat closed: drop its helper connection (immediately, or when its running call returns).
pub fn close(id: &str) {
    let s = SESSIONS.lock().unwrap().remove(id);
    if let Some(s) = s { if let Ok(mut g) = s.try_lock() { g.reset(); } }
}

/// Tree text kept per result (the agent lets computer results grow to 16k characters before spilling to a file).
const TREE_FULL: usize = 14000;
const TREE_DIFF: usize = 6000;
const MAX_ELEMENTS: i64 = 800;

impl Sess {
    fn new(exe: PathBuf) -> Sess { Sess { exe, conn: None, apps: vec![], alias: HashMap::new(), current: None, allowed: HashSet::new(), denied: HashSet::new() } }

    fn reset(&mut self) { self.conn = None; self.apps.clear(); self.alias.clear(); self.current = None; }

    fn call(&mut self, method: &str, params: Value, secs: u64, cancel: &AtomicBool) -> Result<Value, CuaError> {
        if self.conn.is_none() { self.conn = Some(Conn::spawn(&self.exe)?); }
        let r = self.conn.as_mut().unwrap().request(method, params, Duration::from_secs(secs), cancel);
        if let Err(e) = &r { if e.fatal() { self.reset(); } }
        r
    }

    fn forget(&mut self, i: usize) {
        if let Some(a) = self.apps.get_mut(i) { a.handle.clear(); a.snapshot = None; }
        self.alias.retain(|_, v| *v != i);
        if self.current == Some(i) { self.current = None; }
    }

    /// Call on app `i`; an app that quit is forgotten so the next call selects it again.
    fn run(&mut self, i: usize, method: &str, params: Value, secs: u64, cx: &Cx) -> Result<Value, String> {
        let r = self.call(method, params, secs, cx.cancel);
        r.map_err(|e| { if matches!(e.code.as_str(), "STALE_APP" | "APP_UNAVAILABLE") { self.forget(i); } explain(e) })
    }

    /// The app named in `a["app"]` (else the last one used): resolved, consented by the helper, launched if needed.
    fn app(&mut self, a: &Value, cx: &Cx) -> Result<usize, String> {
        let Some(name) = a["app"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return self.current.ok_or_else(|| "请用 app 参数指定应用（应用名或 bundle id）/ app is required".to_string());
        };
        let key = name.to_lowercase();
        if let Some(&i) = self.alias.get(&key) { if !self.apps[i].handle.is_empty() { self.current = Some(i); return Ok(i); } }
        if is_browser(name) { return Err(USE_BROWSER.into()); }
        let selector = self.selector(name, cx)?;
        let r = self.call("getApp", json!({"selector": selector}), 30, cx.cancel).map_err(explain)?;
        let (bundle, app_name, handle) = (sv(&r["bundleId"]).to_string(), sv(&r["name"]).to_string(), sv(&r["appHandle"]).to_string());
        refuse(&bundle, &app_name)?;
        self.consent(&r, &bundle, &app_name, cx)?;
        if handle.is_empty() { return Err("helper 没有返回应用句柄 / no app handle".into()); }
        if r["running"] == false {
            self.call("launchApp", json!({"appHandle": handle}), 60, cx.cancel).map_err(explain)?;
            self.wait_window(&handle, cx);
        }
        let i = match self.apps.iter().position(|x| x.handle == handle) {
            Some(i) => i,
            None => { self.apps.push(App { handle, name: app_name.clone(), bundle: bundle.clone(), ..Default::default() }); self.apps.len() - 1 }
        };
        for k in [key, bundle.to_lowercase(), app_name.to_lowercase()] { if !k.is_empty() { self.alias.insert(k, i); } }
        self.current = Some(i);
        Ok(i)
    }

    /// Per-app consent (Codex-style): asked once per chat unless the user chose "always" (see `grants`).
    fn consent(&mut self, r: &Value, bundle: &str, name: &str, cx: &Cx) -> Result<(), String> {
        let auth = &r["authorization"];
        let id = auth["id"].as_str().filter(|s| !s.is_empty()).unwrap_or(bundle).to_string();
        if self.allowed.contains(&id) { return Ok(()); }
        let no = || format!("用户没有允许操作「{name}」。不要再尝试操作这个应用，也不要换其他方式绕过；请告诉用户，如需继续请他允许。/ The user did not allow operating {name}; do not retry or work around it.");
        if self.denied.contains(&id) { return Err(no()); }
        let Some(ask) = cx.consent else { self.allowed.insert(id); return Ok(()) };
        let info = json!({"id": id, "name": if name.is_empty() { sv(&auth["name"]) } else { name }, "bundle": bundle,
                          "persistable": auth["persistable"] == true, "path": auth["executablePath"]});
        if ask(&info)? { self.allowed.insert(id); Ok(()) } else { self.denied.insert(id); Err(no()) }
    }

    /// Name / bundle id / path → a selector getApp accepts (running apps by bundle path, installed apps by path).
    fn selector(&mut self, name: &str, cx: &Cx) -> Result<String, String> {
        if name.starts_with('/') { return Ok(name.into()); }
        let l = name.to_lowercase();
        let stem = |p: &str| Path::new(p).file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
        let running = self.call("listApps", json!({}), 20, cx.cancel).map_err(explain)?.as_array().cloned().unwrap_or_default();
        let sel_running = |x: &Value| if sv(&x["identity"]).is_empty() { x["pid"].to_string() } else { sv(&x["identity"]).to_string() };
        if let Some(x) = running.iter().find(|x| sv(&x["name"]).to_lowercase() == l || sv(&x["bundleId"]).to_lowercase() == l || stem(sv(&x["identity"])) == l) {
            return Ok(sel_running(x));
        }
        let found = match self.call("findApps", json!({"query": name, "maxAppMatches": 20}), 30, cx.cancel) {
            Ok(v) => v.as_array().cloned().unwrap_or_default(),
            Err(e) if e.code == "INVALID_ARGUMENT" => return Err(format!("「{name}」匹配到太多应用，请用完整名称或 bundle id / too many matches")),
            Err(e) => return Err(explain(e)),
        };
        let sel_found = |x: &Value| if sv(&x["identity"]).is_empty() { sv(&x["id"]).to_string() } else { sv(&x["identity"]).to_string() };
        if let Some(x) = found.iter().find(|x| sv(&x["displayName"]).to_lowercase() == l || sv(&x["id"]).to_lowercase() == l || stem(sv(&x["identity"])) == l) {
            return Ok(sel_found(x));
        }
        match found.len() {
            1 => Ok(sel_found(&found[0])),
            0 => {
                let loose: Vec<&Value> = running.iter().filter(|x| sv(&x["name"]).to_lowercase().contains(&l)).collect();
                if loose.len() == 1 { Ok(sel_running(loose[0])) }
                else { Err(format!("找不到应用「{name}」。可先用 list_apps（带 query）查找 / app not found")) }
            }
            _ => Err(format!("「{name}」匹配到多个应用：{}。请用完整名称或 bundle id 再试 / ambiguous",
                             found.iter().take(8).map(|x| format!("{}（{}）", sv(&x["displayName"]), sv(&x["id"]))).collect::<Vec<_>>().join("、"))),
        }
    }

    /// After a launch: until a window is on screen (≤ 10 s).
    fn wait_window(&mut self, handle: &str, cx: &Cx) {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(10) && !cx.cancel.load(Ordering::SeqCst) {
            match self.call("listWindows", json!({"appHandle": handle}), 10, cx.cancel) {
                Ok(v) if v.as_array().is_some_and(|w| w.iter().any(|x| x["isOnScreen"] == true)) => { sleep_cancellable(0.5, cx.cancel); return; }
                Err(e) if e.fatal() => return,
                _ => sleep_cancellable(0.4, cx.cancel),
            }
        }
    }

    /// Read one window of the app (the requested one, else the one in use, else the focused / frontmost one): full tree
    /// (`full`) or the diff since the last read of that window; optional window screenshot. Follows the app's focus
    /// when it moves to another window (new document, dialog). Window-scoped reads keep the tree short.
    fn observe(&mut self, i: usize, full: bool, shot: bool, o: &Obs, cx: &Cx) -> Result<(String, Option<ImagePart>), CuaError> {
        let max = if o.max_elements > 0 { o.max_elements.clamp(50, 5000) } else { MAX_ELEMENTS };
        let handle = self.apps[i].handle.clone();
        let mut target = o.window.clone().or_else(|| self.apps[i].window.clone());
        if target.is_none() { target = self.front_window(i, cx)?; }
        let mut r = Value::Null;
        for attempt in 0..3 {
            let key = target.clone().unwrap_or_default();
            let mut p = json!({"appHandle": handle, "maxElements": max, "maxDepth": 30, "showDiff": !full || !self.apps[i].base.contains(&key)});
            if let Some(w) = &target { p["windowId"] = json!(w); }
            if o.include_menus { p["includeMenus"] = json!(true); }
            r = match self.call("getState", p, 45, cx.cancel) {
                // the window in use closed: read the app's front window instead
                Err(e) if attempt < 2 && o.window.is_none() && target.is_some() && e.code == "WINDOW_UNAVAILABLE" => {
                    self.apps[i].base.remove(&key);
                    target = self.front_window(i, cx)?;
                    continue;
                }
                r => r?,
            };
            let app = &mut self.apps[i];
            if r["truncated"] != true && r["hasUnreadableElements"] != true { app.base.insert(key); } else { app.base.remove(&key); }
            let focused = r["focusedWindowId"].as_str().map(String::from);
            let moved = o.window.is_none() && attempt < 2 && focused.is_some() && focused != target && focused != app.focused
                && windows(&r["windows"]).iter().any(|w| Some(&w.id) == focused.as_ref());
            app.focused = focused.clone();
            if moved { target = focused; continue; }
            break;
        }
        let app = &mut self.apps[i];
        app.snapshot = r["snapshotId"].as_str().map(String::from);
        app.windows = windows(&r["windows"]);
        app.elements = r["elements"].as_array().into_iter().flatten().filter_map(|e| {
            let b: Vec<f64> = e["bounds"].as_array()?.iter().filter_map(|x| x.as_f64()).collect();
            (b.len() == 4).then(|| (id_of(&e["elementId"]).unwrap_or_default(), [b[0], b[1], b[2], b[3]]))
        }).collect();
        app.window = target.filter(|t| app.windows.iter().any(|w| &w.id == t)).or_else(|| choose(None, None, app.focused.as_deref(), &app.windows));
        if app.shot.as_ref().is_some_and(|s| Some(&s.window) != app.window.as_ref()) { app.shot = None; }
        let mut out = format!("{}\n{}", header(app), text::truncate_middle(sv(&r["tree"]), if full { TREE_FULL } else { TREE_DIFF }));
        let win = app.window.clone();
        let mut img = None;
        if shot {
            if let Some(w) = win {
                match self.screenshot(i, &w, cx) {
                    Ok(p) => {
                        img = Some(p);
                        if let Some(s) = &self.apps[i].shot { out += &coord_note(&cx.mode, s.img); }
                    }
                    Err(e) if e.fatal() => return Err(e),
                    Err(e) => { self.apps[i].shot = None; out += &format!("\n（截图失败：{}）", explain(e)); }
                }
            }
        }
        Ok((out, img))
    }

    /// The app's focused window, else its frontmost on-screen window (listWindows is front to back).
    fn front_window(&mut self, i: usize, cx: &Cx) -> Result<Option<String>, CuaError> {
        let v = self.call("listWindows", json!({"appHandle": self.apps[i].handle}), 10, cx.cancel)?;
        let ws = windows(&v);
        let w = choose(None, None, self.apps[i].focused.as_deref(), &ws);
        self.apps[i].windows = ws;
        Ok(w)
    }

    fn screenshot(&mut self, i: usize, win: &str, cx: &Cx) -> Result<ImagePart, CuaError> {
        let r = self.call("screenshot", json!({"appHandle": self.apps[i].handle, "windowId": win}), 20, cx.cancel)?;
        let raw = base64::engine::general_purpose::STANDARD.decode(sv(&r["data"]).as_bytes()).map_err(|e| CuaError::new("NATIVE_ERROR", e.to_string()))?;
        let (png, iw, ih) = shrink_png(&raw, 1280)
            .unwrap_or_else(|| (raw.clone(), r["pixelWidth"].as_f64().unwrap_or(1.0), r["pixelHeight"].as_f64().unwrap_or(1.0)));
        let b = &r["bounds"];
        let size = (b["width"].as_f64().unwrap_or(iw), b["height"].as_f64().unwrap_or(ih));
        self.apps[i].shot = Some(Shot { window: win.into(), img: (iw, ih), size });
        Ok(ImagePart { data_url: format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&png)) })
    }

    /// Point for scroll / drag / coordinate clicks: from an element (its centre) or [x, y] model coordinates.
    /// → (window id, window-local x, y) in points.
    fn point(&self, i: usize, a: &Value, ck: &str, ek: &str, mode: &str) -> Result<Option<(String, f64, f64)>, String> {
        let app = &self.apps[i];
        if let Some(e) = elem(a, ek) {
            let b = app.elements.get(&e).ok_or_else(|| format!("element {e} 不在最近一次读取的结果里或没有位置，请先 get_app_state / unknown element"))?;
            let (x, y) = (b[0] + b[2] / 2.0, b[1] + b[3] / 2.0);
            let w = app.windows.iter().filter(|w| x >= w.b[0] && y >= w.b[1] && x < w.b[0] + w.b[2] && y < w.b[1] + w.b[3])
                .min_by_key(|w| (Some(&w.id) != app.window.as_ref()) as u8)
                .ok_or("该控件不在应用的任何窗口内 / element is outside the app's windows")?;
            return Ok(Some((w.id.clone(), x - w.b[0], y - w.b[1])));
        }
        let Some(c) = a[ck].as_array() else { return Ok(None) };
        let v: Vec<f64> = c.iter().filter_map(|x| x.as_f64()).collect();
        if v.len() != 2 { return Err(format!("{ck} 需要 [x, y]")); }
        let win = app.window.clone().ok_or("该应用没有可操作的窗口，请先 get_app_state / no window")?;
        let w = app.windows.iter().find(|w| w.id == win).ok_or("窗口已变化，请先 get_app_state / window changed")?;
        let shot = app.shot.as_ref().filter(|s| s.window == win);
        let (x, y) = map_point(v[0], v[1], mode, shot.map(|s| s.size).unwrap_or((w.b[2], w.b[3])), shot.map(|s| s.img))?;
        Ok(Some((win, x, y)))
    }

    fn list_apps(&mut self, a: &Value, cx: &Cx) -> Result<String, String> {
        let q = a["query"].as_str().map(str::trim).filter(|s| !s.is_empty());
        let v = match q {
            Some(q) => self.call("findApps", json!({"query": q, "maxAppMatches": 50}), 30, cx.cancel),
            None => self.call("listApps", json!({}), 20, cx.cancel),
        }.map_err(explain)?;
        let rows: Vec<String> = v.as_array().into_iter().flatten().filter_map(|x| {
            let name = x["name"].as_str().or(x["displayName"].as_str())?;
            let bundle = x["bundleId"].as_str().or(x["id"].as_str()).unwrap_or("");
            if SELF_BUNDLES.contains(&bundle) { return None; }
            let note = if BLOCKED_BUNDLES.contains(&bundle) { "（不可操作）" } else if is_browser(bundle) || is_browser(name) { "（浏览器：用 browser 工具）" }
                       else if x["isRunning"] == false { "（未运行，操作时自动启动）" } else { "" };
            Some(format!("- {name} · {bundle}{note}"))
        }).take(80).collect();
        Ok(match q {
            Some(q) => format!("已安装且匹配「{q}」的应用（{}）：\n{}", rows.len(), rows.join("\n")),
            None => format!("运行中的应用（{}）：\n{}", rows.len(), rows.join("\n")),
        })
    }

    fn step(&mut self, a: &Value, cx: &Cx) -> Result<Out, String> {
        let act = a["action"].as_str().unwrap_or("");
        match act {
            "list_apps" => Ok(Out { text: self.list_apps(a, cx)?, app: None, changed: false, image: None }),
            "wait" => {
                let secs = a["seconds"].as_f64().unwrap_or(1.0).clamp(0.0, 30.0);
                sleep_cancellable(secs, cx.cancel);
                let app = if a["app"].is_string() || self.current.is_some() { self.app(a, cx).ok() } else { None };
                Ok(Out { text: format!("已等待 {secs} 秒"), app, changed: app.is_some(), image: None })
            }
            "get_app_state" => {
                let mut i = self.app(a, cx)?;
                let o = Obs { window: id_of(&a["window"]), include_menus: a["include_menus"] == true, max_elements: a["max_elements"].as_i64().unwrap_or(0) };
                let shot = cx.vision && a["screenshot"].as_bool().unwrap_or(true);
                let r = match self.observe(i, true, shot, &o, cx) {
                    Err(e) if matches!(e.code.as_str(), "STALE_APP" | "APP_UNAVAILABLE") => { self.forget(i); i = self.app(a, cx)?; self.observe(i, true, shot, &o, cx) }
                    r => r,
                };
                let (text, image) = r.map_err(explain)?;
                Ok(Out { text, app: Some(i), changed: false, image })
            }
            "sheet_read" | "sheet_write" | "sheet_format" => {
                // Excel through its scripting interface (same per-app consent as UI actions)
                let mut sel = a.clone();
                if !sel["app"].is_string() { sel["app"] = json!("Microsoft Excel"); }
                let i = self.app(&sel, cx)?;
                if self.apps[i].bundle != EXCEL { return Err(SHEET_ONLY_EXCEL.into()); }
                let text = match act { "sheet_read" => sheet_read(a, cx.cancel)?, "sheet_format" => sheet_format(a, cx.cancel)?, _ => sheet_write(a, cx.cancel)? };
                Ok(Out { text, app: Some(i), changed: false, image: None })
            }
            _ => {
                let i = self.app(a, cx)?;
                let text = self.act(i, act, a, cx)?;
                Ok(Out { text, app: Some(i), changed: true, image: None })
            }
        }
    }

    fn act(&mut self, i: usize, act: &str, a: &Value, cx: &Cx) -> Result<String, String> {
        let h = self.apps[i].handle.clone();
        let el = elem(a, "element");
        let snap = self.apps[i].snapshot.clone();
        let target = |el: &Option<String>| -> Result<Value, String> {
            let e = el.clone().ok_or("需要 element（get_app_state 结果里的编号）/ element is required")?;
            let s = snap.clone().ok_or("请先 get_app_state 读取该应用的界面 / call get_app_state first")?;
            Ok(json!({"appHandle": h, "snapshotId": s, "elementId": e}))
        };
        let done = |r: &Value, msg: String| -> String {
            if r["dispatched"] == false { return format!("未执行：{msg} 没有可用的操作 / not dispatched"); }
            if r["foregroundChanged"] == true { format!("{msg}（前台应用已切换）") } else { msg }
        };
        let text_arg = || a["text"].as_str().map(String::from).ok_or("需要 text / text is required".to_string());
        if !cx.vision && ["coordinate", "to_coordinate"].iter().any(|k| a[*k].is_array()) { return Err(NO_COORDS.into()); }
        match act {
            "click" => {
                let button = a["button"].as_str().unwrap_or("left");
                let clicks = a["clicks"].as_i64().unwrap_or(1).clamp(1, 2);
                let mods = modifiers(&a["modifiers"]);
                let mut p = if el.is_some() {
                    let base = target(&el)?;
                    if button == "left" && clicks == 1 && mods.is_empty() {
                        // AX default action first; when the app refuses it (e.g. AXError -25205 in Excel's start
                        // window) fall back to a pointer click on the element
                        match self.call("invoke", base.clone(), 30, cx.cancel) {
                            Ok(r) if r["dispatched"] == true => return Ok(done(&r, format!("已点击 element {}", el.unwrap()))),
                            Err(e) if !matches!(e.code.as_str(), "NATIVE_ERROR" | "UNSUPPORTED") => {
                                if matches!(e.code.as_str(), "STALE_APP" | "APP_UNAVAILABLE") { self.forget(i); }
                                return Err(explain(e));
                            }
                            _ => {}
                        }
                    }
                    base
                } else {
                    let (w, x, y) = self.point(i, a, "coordinate", "", &cx.mode)?.ok_or("click 需要 element 或 coordinate / element or coordinate required")?;
                    json!({"appHandle": h, "windowId": w, "x": x, "y": y})
                };
                p["mouseButton"] = json!(button);
                p["clickCount"] = json!(clicks);
                if !mods.is_empty() { p["modifiers"] = json!(mods); }
                let r = self.run(i, "click", p, 30, cx)?;
                Ok(done(&r, format!("已{}{}", if clicks == 2 { "双击" } else if button == "right" { "右键点击" } else { "点击" },
                                    el.map(|e| format!(" element {e}")).unwrap_or_default())))
            }
            "set_value" => {
                let mut p = target(&el)?;
                p["value"] = if a["value"].is_null() { a["text"].clone() } else { a["value"].clone() };
                if p["value"].is_null() { return Err("set_value 需要 value / value is required".into()); }
                let r = self.run(i, "setValue", p, 30, cx)?;
                Ok(done(&r, format!("已设置 element {} 的值", el.unwrap())))
            }
            "select_text" => {
                let mut p = target(&el)?;
                p["text"] = json!(text_arg()?);
                for (k, n) in [("prefix", "prefix"), ("suffix", "suffix"), ("selection_type", "selectionType")] {
                    if let Some(v) = a[k].as_str() { p[n] = json!(v); }
                }
                let r = self.run(i, "selectText", p, 30, cx)?;
                Ok(done(&r, "已选中文本".into()))
            }
            "perform_action" => {
                let mut p = target(&el)?;
                let name = a["name"].as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or("perform_action 需要 name（控件 actions 里列出的名称）")?;
                p["action"] = json!(if name.starts_with("AX") || name.contains('.') { name.to_string() } else { format!("AX{name}") });
                let r = self.run(i, "performAction", p, 30, cx)?;
                Ok(done(&r, format!("已执行 {name}")))
            }
            "type_text" => {
                let t = text_arg()?;
                let r = self.run(i, "typeText", json!({"appHandle": h, "text": t}), 60, cx)?;
                Ok(done(&r, format!("已输入 {} 个字符", t.chars().count())))
            }
            "paste" => {
                let t = text_arg()?;
                let r = self.run(i, "paste", json!({"appHandle": h, "text": t, "maxClipboardBytes": 33554432, "pasteReadTimeoutMs": 1000,
                                                    "maxElements": 2000, "maxDepth": 25}), 60, cx)?;
                Ok(done(&r, format!("已粘贴 {} 个字符", t.chars().count())))
            }
            "press_key" => {
                let (key, mods) = split_key(a["key"].as_str().ok_or("press_key 需要 key / key is required")?, &modifiers(&a["modifiers"]));
                if key.is_empty() { return Err("key 为空 / empty key".into()); }
                let r = self.run(i, "pressKey", json!({"appHandle": h, "key": key, "modifiers": mods}), 30, cx)?;
                Ok(done(&r, format!("已按 {}", mods.iter().cloned().chain([key]).collect::<Vec<_>>().join("+"))))
            }
            "scroll" => {
                let (w, x, y) = match self.point(i, a, "coordinate", "element", &cx.mode)? {
                    Some(p) => p,
                    None => {
                        let app = &self.apps[i];
                        let w = app.window.as_ref().and_then(|id| app.windows.iter().find(|w| &w.id == id)).ok_or("该应用没有可操作的窗口，请先 get_app_state")?;
                        (w.id.clone(), w.b[2] / 2.0, w.b[3] / 2.0)
                    }
                };
                let n = a["amount"].as_i64().unwrap_or(5).clamp(1, 10);
                let dir = a["direction"].as_str().unwrap_or("down");
                let (dx, dy) = match dir { "up" => (0, n), "left" => (n, 0), "right" => (-n, 0), _ => (0, -n) };
                let r = self.run(i, "scroll", json!({"appHandle": h, "windowId": w, "x": x, "y": y, "deltaLinesX": dx, "deltaLinesY": dy}), 30, cx)?;
                Ok(done(&r, format!("已向{}滚动 {n} 行", match dir { "up" => "上", "left" => "左", "right" => "右", _ => "下" })))
            }
            "drag" => {
                let (w1, x1, y1) = self.point(i, a, "coordinate", "element", &cx.mode)?.ok_or("drag 需要起点 element 或 coordinate")?;
                let (w2, x2, y2) = self.point(i, a, "to_coordinate", "to_element", &cx.mode)?.ok_or("drag 需要终点 to_element 或 to_coordinate")?;
                if w1 != w2 { return Err("起点和终点必须在同一个窗口 / both points must be in one window".into()); }
                let r = self.run(i, "drag", json!({"appHandle": h, "windowId": w1, "fromX": x1, "fromY": y1, "toX": x2, "toY": y2,
                                                   "durationMs": 400, "steps": 20}), 30, cx)?;
                Ok(done(&r, "已拖动".into()))
            }
            "activate" => {
                let r = self.run(i, "activate", json!({"appHandle": h}), 30, cx)?;
                Ok(done(&r, format!("已把 {} 切到前台", self.apps.get(i).map(|x| x.name.clone()).unwrap_or_default())))
            }
            other => Err(format!("unknown action '{other}'")),
        }
    }
}

/// Tells a vision model which coordinates the tool expects for the attached screenshot.
fn coord_note(mode: &str, img: (f64, f64)) -> String {
    if mode == "absolutePixels" {
        format!("\n（已附当前窗口截图，{}×{} 像素。坐标 [x, y] 用这张截图的像素值，原点在截图左上角；能用 element 编号时优先用编号。）", img.0 as i64, img.1 as i64)
    } else {
        "\n（已附当前窗口截图。坐标 [x, y] 用 0-1000 的相对值：x = 横向千分比，y = 纵向千分比，原点在截图左上角；能用 element 编号时优先用编号。）".into()
    }
}

fn windows(v: &Value) -> Vec<Win> {
    v.as_array().into_iter().flatten().filter_map(|w| {
        let b = &w["bounds"];
        Some(Win { id: id_of(&w["windowId"])?, title: sv(&w["title"]).to_string(),
                   b: [b["x"].as_f64()?, b["y"].as_f64()?, b["width"].as_f64()?, b["height"].as_f64()?], on_screen: w["isOnScreen"] != false })
    }).collect()
}

/// Requested window, else the one in use, else the focused one, else the first on screen.
fn choose(req: Option<&str>, cur: Option<&str>, focused: Option<&str>, ws: &[Win]) -> Option<String> {
    let has = |id: &&str| ws.iter().any(|w| w.id == *id);
    req.filter(has).or(cur.filter(has)).or(focused.filter(has)).map(String::from)
        .or_else(|| ws.iter().find(|w| w.on_screen).or(ws.first()).map(|w| w.id.clone()))
}

fn header(app: &App) -> String {
    let mut h = format!("应用：{}（{}）", app.name, app.bundle);
    if let Some(w) = app.window.as_ref().and_then(|id| app.windows.iter().find(|x| &x.id == id)) {
        h += &format!(" · 当前窗口 {}「{}」{}×{}", w.id, w.title, w.b[2] as i64, w.b[3] as i64);
    }
    let others: Vec<String> = app.windows.iter().filter(|w| Some(&w.id) != app.window.as_ref()).take(8).map(|w| format!("{}「{}」", w.id, w.title)).collect();
    if !others.is_empty() { h += &format!("\n其他窗口（用 window 参数切换）：{}", others.join("，")); }
    if app.windows.is_empty() { h += "\n（该应用目前没有窗口）"; }
    h
}

// ---------- Excel through its scripting interface (sheet_read / sheet_write) ----------
// Codex drives Excel through an add-in rather than the UI; the AppleScript interface gives the same kind of structured
// access on macOS: cells are read / written directly (no focus, keyboard, Name Box or paste dialogs) and every write is
// read back. Needs macOS Automation permission for DataPilot → Microsoft Excel (asked by the system on first use).
const EXCEL: &str = "com.microsoft.Excel";
const EXCEL_SCRIPT: &str = include_str!("excel.applescript");
const SHEET_MAX_ROWS: usize = 200;
const SHEET_MAX_CHARS: usize = 200_000;
const SHEET_ONLY_EXCEL: &str = "sheet_read / sheet_write / sheet_format 只支持 Microsoft Excel；Numbers、WPS 等请用界面操作（get_app_state → 按编号操作）/ sheet_* works with Microsoft Excel only";

/// /usr/bin/osascript -e script args…; killed on cancel or after `secs`. Ok = stdout without the final newline.
fn osascript(script: &str, args: &[&str], secs: u64, cancel: &AtomicBool) -> Result<String, String> {
    use std::io::Read;
    let mut child = Command::new("/usr/bin/osascript").arg("-e").arg(script).args(args)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("osascript: {e}"))?;
    let (mut so, mut se) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let to = std::thread::spawn(move || { let mut b = vec![]; let _ = so.read_to_end(&mut b); String::from_utf8_lossy(&b).to_string() });
    let te = std::thread::spawn(move || { let mut b = vec![]; let _ = se.read_to_end(&mut b); String::from_utf8_lossy(&b).to_string() });
    let t0 = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? { break st; }
        if cancel.load(Ordering::SeqCst) { let _ = child.kill(); let _ = child.wait(); return Err("已被用户停止 / stopped by user".into()); }
        if t0.elapsed() > Duration::from_secs(secs) {
            let _ = child.kill(); let _ = child.wait();
            return Err("Excel 没有响应（超时）：可能有对话框在等待用户，先 get_app_state 查看，不要重复写入 / Excel did not respond".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let (out, err) = (to.join().unwrap_or_default(), te.join().unwrap_or_default());
    if status.success() { Ok(out.strip_suffix('\n').unwrap_or(&out).to_string()) } else { Err(err.trim().to_string()) }
}

/// osascript error text ("12:34: execution error: MSG (code)") → message for the model.
fn excel_err(e: &str) -> String {
    let msg = e.split("execution error: ").nth(1).unwrap_or(e).trim();
    let (body, code) = match msg.rsplit_once(" (") {
        Some((b, c)) => (b, c.trim_end_matches(')').parse::<i64>().ok()),
        None => (msg, None),
    };
    let rest = || body.split('\t').skip(1).filter(|x| !x.is_empty()).collect::<Vec<_>>().join("、");
    match code {
        Some(9001) => "Excel 里没有打开的工作簿：要新建请传 new_workbook: true / no workbook is open".into(),
        Some(9002) => format!("找不到这个工作簿。打开的工作簿：{} / no such workbook", rest()),
        Some(9003) => format!("找不到这个工作表。该工作簿的工作表：{} / no such sheet", rest()),
        Some(-1743) | Some(-1744) => "macOS 没有允许 DataPilot 控制 Microsoft Excel：请用户到 系统设置 → 隐私与安全性 → 自动化，在 DataPilot 下打开 Microsoft Excel 后再试；\
                                     在此之前可以改用界面操作（get_app_state → 按编号操作）/ Automation permission for Excel is missing".into(),
        Some(-50) => format!("Excel 拒绝了参数（多半是单元格地址或工作表名无效，地址写成 A1 或 B2:D10）：{body}"),
        Some(-1712) => "Excel 没有响应（可能有对话框在等待用户）：先 get_app_state 查看，不要重复写入 / Excel timed out".into(),
        _ => format!("Excel 脚本出错：{body} / Excel scripting error"),
    }
}

/// "$B$2:$D$4" → (column 2, row 2).
fn cell_start(addr: &str) -> Option<(u32, u32)> {
    let a = addr.split(':').next()?.replace('$', "");
    let letters: String = a.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    if letters.is_empty() || letters.len() > 3 { return None; }
    let row: u32 = a[letters.len()..].parse().ok()?;
    let col = letters.to_ascii_uppercase().bytes().fold(0u32, |n, b| n * 26 + (b - b'A' + 1) as u32);
    Some((col, row))
}

fn col_name(mut n: u32) -> String {
    let mut s = vec![];
    while n > 0 { s.push((b'A' + ((n - 1) % 26) as u8) as char); n = (n - 1) / 26; }
    s.iter().rev().collect()
}

/// TSV starting at `addr` → the same rows with column letters on top and row numbers in front.
fn grid(addr: &str, tsv: &str) -> String {
    let Some((c0, r0)) = cell_start(addr) else { return tsv.to_string() };
    let rows: Vec<&str> = tsv.split('\n').collect();
    let n = rows.iter().map(|r| r.split('\t').count()).max().unwrap_or(1) as u32;
    let mut out = vec![std::iter::once(String::new()).chain((0..n).map(|i| col_name(c0 + i))).collect::<Vec<_>>().join("\t")];
    out.extend(rows.iter().enumerate().map(|(i, r)| format!("{}\t{r}", r0 + i as u32)));
    text::prefix(&out.join("\n"), 12000)
}

/// "wb\tsheet\tsheets…" + "\n" + "open workbooks…" → one line.
fn sheet_head(l1: &str, l2: &str) -> (String, String) {
    let p: Vec<&str> = l1.split('\t').collect();
    let wb = p.first().copied().unwrap_or("").to_string();
    let line = format!("Excel：工作簿「{wb}」· 工作表「{}」（全部工作表：{}；打开的工作簿：{}）", p.get(1).copied().unwrap_or(""),
                       p.iter().skip(2).copied().collect::<Vec<_>>().join("、"), l2.split('\t').collect::<Vec<_>>().join("、"));
    (wb, line)
}

fn sheet_args<'a>(a: &'a Value) -> (&'a str, &'a str) {
    (a["workbook"].as_str().map(str::trim).unwrap_or(""), a["sheet"].as_str().map(str::trim).unwrap_or(""))
}

fn sheet_read(a: &Value, cancel: &AtomicBool) -> Result<String, String> {
    let (wb, sh) = sheet_args(a);
    let range = a["range"].as_str().or(a["cell"].as_str()).map(str::trim).unwrap_or("");
    let flags = if a["formulas"] == true { "formulas" } else { "" };
    let max = SHEET_MAX_ROWS.to_string();
    let out = osascript(EXCEL_SCRIPT, &["read", wb, sh, range, "", flags, &max], 90, cancel).map_err(|e| excel_err(&e))?;
    let mut l = out.splitn(5, '\n');
    let (_ok, dims, h1, h2, tsv) = (l.next().unwrap_or(""), l.next().unwrap_or(""), l.next().unwrap_or(""), l.next().unwrap_or(""), l.next().unwrap_or(""));
    let d: Vec<&str> = dims.split('\t').collect();
    let (addr, rows, cols) = (d.first().copied().unwrap_or(""), d.get(1).copied().unwrap_or("?"), d.get(2).copied().unwrap_or("?"));
    let more = if rows.parse::<usize>().unwrap_or(0) > SHEET_MAX_ROWS { format!("，只显示前 {SHEET_MAX_ROWS} 行，其余用 range 分段读取") } else { String::new() };
    Ok(format!("{}\n{} {addr}（{rows} 行 × {cols} 列{more}）{}\n{}", sheet_head(h1, h2).1, if range.is_empty() { "使用区域" } else { "区域" },
               if flags.is_empty() { "" } else { "，显示公式" }, grid(addr, tsv)))
}

fn sheet_write(a: &Value, cancel: &AtomicBool) -> Result<String, String> {
    let (wb, sh) = sheet_args(a);
    let data = a["text"].as_str().ok_or("sheet_write 需要 text（制表符分隔列、换行分隔行）/ text is required")?.replace("\r\n", "\n").replace('\r', "\n");
    let data = data.trim_end_matches('\n');
    if data.is_empty() { return Err("text 为空 / empty text".into()); }
    if data.len() > SHEET_MAX_CHARS { return Err("数据太大（超过 20 万字符）：请用 data_export 导出 xlsx 文件 / too much data".into()); }
    let cell = a["cell"].as_str().or(a["range"].as_str()).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("A1");
    let cell = cell.split(':').next().unwrap_or("A1");
    let new = a["new_workbook"] == true;
    let flags = [new.then_some("new"), (a["overwrite"] == true).then_some("overwrite")].into_iter().flatten().collect::<Vec<_>>().join(",");
    let out = osascript(EXCEL_SCRIPT, &["write", if new { "" } else { wb }, if new { "" } else { sh }, cell, data, &flags, "0"], 90, cancel)
        .map_err(|e| excel_err(&e))?;
    let mut l = out.splitn(5, '\n');
    let (status, addr, h1, h2, tsv) = (l.next().unwrap_or(""), l.next().unwrap_or(""), l.next().unwrap_or(""), l.next().unwrap_or(""), l.next().unwrap_or(""));
    let (book, head) = sheet_head(h1, h2);
    if status == "NONEMPTY" {
        return Err(format!("目标区域 {addr} 已有内容，没有写入：\n{}\n{head}\n不要覆盖用户已有的内容：换一个空白位置，或新建工作簿（new_workbook: true）；\
                            只有用户明确要求覆盖时才传 overwrite: true。/ The target range is not empty; nothing was written.", grid(addr, tsv)));
    }
    let (rows, cols) = (tsv.split('\n').count(), tsv.split('\n').map(|r| r.split('\t').count()).max().unwrap_or(1));
    Ok(format!("已写入 {addr}（{rows} 行 × {cols} 列）{}。\n{head}\n读回（单元格显示的值）：\n{}",
               if new { format!("，新建的工作簿是「{book}」，之后读写它请传 workbook: \"{book}\"") } else { String::new() }, grid(addr, tsv)))
}

/// "#4472C4" / "4472C4" → "68,114,196".
fn rgb(s: &str) -> Option<String> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) { return None; }
    let n = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).unwrap_or(0);
    Some(format!("{},{},{}", n(0), n(2), n(4)))
}

/// sheet_format arguments → "key\tvalue" lines for excel.applescript (order: values first, then layout).
fn format_lines(a: &Value) -> Result<String, String> {
    let f = &a["format"];
    if !f.is_object() { return Err("sheet_format 需要 format 对象，如 {\"bold\": true, \"number_format\": \"0.00%\"} / format object is required".into()); }
    let mut l: Vec<String> = vec![];
    let flag = |k: &str| f[k].as_bool().map(|b| if b { "1" } else { "0" });
    if let Some(s) = f["number_format"].as_str().filter(|s| !s.is_empty()) {
        if s.contains('\t') || s.contains('\n') { return Err("number_format 不能含制表符或换行".into()); }
        l.push(format!("number_format\t{s}"));
    }
    if let Some(b) = flag("bold") { l.push(format!("bold\t{b}")); }
    if let Some(s) = f["fill"].as_str() {
        if s.eq_ignore_ascii_case("none") { l.push("fill\tnone".into()); } else { l.push(format!("fill\t{}", rgb(s).ok_or("fill 写成 #RRGGBB 或 none")?)); }
    }
    if let Some(s) = f["font_color"].as_str() { l.push(format!("font_color\t{}", rgb(s).ok_or("font_color 写成 #RRGGBB")?)); }
    if let Some(s) = f["align"].as_str() {
        if !matches!(s, "left" | "center" | "right") { return Err("align 只能是 left / center / right".into()); }
        l.push(format!("align\t{s}"));
    }
    if let Some(b) = flag("wrap") { l.push(format!("wrap\t{b}")); }
    if let Some(s) = f["sort"].as_object() {
        let col = s.get("column").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if col.is_empty() || col.len() > 3 || !col.chars().all(|c| c.is_ascii_alphabetic()) { return Err("sort.column 写列字母，如 \"C\"".into()); }
        let order = if s.get("descending").and_then(Value::as_bool).unwrap_or(false) { "desc" } else { "asc" };
        let header = if s.get("header").and_then(Value::as_bool).unwrap_or(true) { "1" } else { "0" };
        l.push(format!("sort\t{}1\t{order}\t{header}", col.to_ascii_uppercase()));
    }
    if let Some(b) = flag("autofilter") { l.push(format!("autofilter\t{b}")); }
    if f["autofit"] == true { l.push("autofit\t1".into()); }
    if let Some(n) = f["freeze_rows"].as_u64() { l.push(format!("freeze_rows\t{}", n.min(50))); }
    if l.is_empty() { return Err("format 里没有可用的设置（number_format / bold / fill / font_color / align / wrap / autofit / autofilter / sort / freeze_rows）".into()); }
    Ok(l.join("\n"))
}

fn sheet_format(a: &Value, cancel: &AtomicBool) -> Result<String, String> {
    let (wb, sh) = sheet_args(a);
    let range = a["range"].as_str().or(a["cell"].as_str()).map(str::trim).filter(|s| !s.is_empty())
        .ok_or("sheet_format 需要 range，如 A1:D1 / range is required")?;
    let lines = format_lines(a)?;
    let out = osascript(EXCEL_SCRIPT, &["format", wb, sh, range, &lines, "", "0"], 90, cancel).map_err(|e| excel_err(&e))?;
    let mut l = out.splitn(5, '\n');
    let (_ok, addr, h1, h2, done) = (l.next().unwrap_or(""), l.next().unwrap_or(""), l.next().unwrap_or(""), l.next().unwrap_or(""), l.next().unwrap_or(""));
    Ok(format!("已设置 {addr} 的格式：{}。\n{}\n（格式不会读回；要确认效果可 get_app_state 看截图）", done.replace(',', "、"), sheet_head(h1, h2).1))
}

// ---------- the tool ----------
fn computer(a: &Value, c: &ToolCtx) -> Result<ToolResult, String> {
    let settings = &c.shared.settings;
    if !settings.computer_use_enabled { return Ok(ToolResult::err(OFF)); }
    let steps = match expand(a) { Ok(s) => s, Err(e) => return Ok(ToolResult::err(e)) };
    let Some(exe) = helper_path(&c.shared.paths) else { return Ok(ToolResult::err(MISSING)); };
    let caps = c.shared.model_caps.lock().unwrap().clone().unwrap_or_default();
    let paths = &c.shared.paths;
    let ask = |info: &Value| -> Result<bool, String> {
        use crate::permissions::Choice;
        let id = sv(&info["id"]);
        if grant(paths, id).as_deref() == Some("allow") { return Ok(true); }
        let name = sv(&info["name"]);
        let rid = format!("{}:app:{}", c.call_id, text::prefix(id, 12));
        (c.emit)(crate::events::approval_required(&rid, "computer", &format!("允许 DataPilot 查看并操作「{name}」？"), "external", info, "app", sv(&info["bundle"])));
        let choice = c.shared.broker.wait_approval(&rid).0;
        if c.shared.cancelled() { return Err("已被用户停止 / stopped by user".into()); }
        match choice {
            Choice::Deny => Ok(false),
            Choice::AllowAlways => { if info["persistable"] == true { set_grant(paths, info, Some("allow"))?; } Ok(true) }
            _ => Ok(true),
        }
    };
    let cx = Cx { cancel: &c.shared.broker.cancel, vision: caps.supports_vision, mode: caps.coordinate_mode.clone(), consent: Some(&ask) };
    let batch = a["action"] == "steps";
    let s = sess(&c.shared.id, exe);
    let mut g = s.lock().unwrap_or_else(|e| e.into_inner());
    let (mut lines, mut failed, mut changed, mut image) = (Vec::<String>::new(), false, None::<usize>, None::<ImagePart>);
    for (n, st) in steps.iter().enumerate() {
        let act = st["action"].as_str().unwrap_or("");
        if c.shared.cancelled() { lines.push("已被用户停止 / stopped by user".into()); failed = true; break; }
        if !READ_ONLY.contains(&act) {
            let taken = c.shared.computer_steps.fetch_add(1, Ordering::SeqCst) + 1;
            if let Some(e) = gate(true, act, taken, settings.computer_max_steps_per_turn) { lines.push(e); failed = true; break; }
        }
        match g.step(st, &cx) {
            Ok(o) => {
                if o.changed { changed = o.app; } else if o.app.is_some() && o.app == changed { changed = None; }
                if o.image.is_some() { image = o.image; }
                lines.push(if batch { format!("{}. {act}：{}", n + 1, o.text) } else { o.text });
            }
            Err(e) => {
                let rest = if n + 1 < steps.len() { "（后续步骤未执行）" } else { "" };
                lines.push(if batch { format!("{}. {act} 失败：{e}{rest}", n + 1) } else { e });
                failed = true;
                break;
            }
        }
    }
    // after a state change: what changed (tree diff) + a fresh screenshot for vision models
    if let Some(i) = changed.filter(|_| !c.shared.cancelled()) {
        sleep_cancellable(0.5, cx.cancel);
        if g.apps.get(i).is_some_and(|x| !x.handle.is_empty()) {
            match g.observe(i, false, cx.vision, &Obs::default(), &cx) {
                Ok((t, img)) => { lines.push(format!("\n操作后的界面 / after:\n{t}")); if img.is_some() { image = img; } }
                Err(e) => lines.push(format!("（操作后读取界面失败：{}）", explain(e))),
            }
        }
    }
    Ok(ToolResult { content: lines.join("\n"), is_error: failed, images: image.map(|i| vec![i]), ..Default::default() })
}

// ---------- per-app grants ("always allow"), Settings → Extensions → Computer Use ----------
fn grants_file(paths: &Paths) -> PathBuf { paths.app_support.join("computer_apps.json") }

/// [{id, name, bundle, decision: "allow", t}] — keyed by the helper's authorization id (code identity of the app).
pub fn grants(paths: &Paths) -> Vec<Value> {
    std::fs::read_to_string(grants_file(paths)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_array().cloned()).unwrap_or_default()
}

fn grant(paths: &Paths, id: &str) -> Option<String> {
    grants(paths).into_iter().find(|g| g["id"] == id).and_then(|g| g["decision"].as_str().map(String::from))
}

/// Add / replace (`decision` Some) or remove (None) a grant; atomic write.
pub fn set_grant(paths: &Paths, info: &Value, decision: Option<&str>) -> Result<(), String> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap();
    let id = info["id"].as_str().ok_or("missing id")?;
    let mut v: Vec<Value> = grants(paths).into_iter().filter(|g| g["id"] != id).collect();
    if let Some(d) = decision {
        v.push(json!({"id": id, "name": info["name"], "bundle": info["bundle"], "decision": d, "t": text::now()}));
    }
    let f = grants_file(paths);
    if let Some(d) = f.parent() { std::fs::create_dir_all(d).map_err(|e| e.to_string())?; }
    let tmp = f.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&v).unwrap()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &f).map_err(|e| e.to_string())
}

/// Also forget it in open chats (revoking takes effect at once).
pub fn revoke(paths: &Paths, id: &str) -> Result<(), String> {
    set_grant(paths, &json!({"id": id}), None)?;
    for s in SESSIONS.lock().unwrap().values() {
        if let Ok(mut g) = s.try_lock() { g.allowed.remove(id); g.reset(); }
    }
    Ok(())
}

// ---------- permissions (settings page) ----------
/// Accessibility / Screen Recording of the helper app (never prompts).
pub fn permissions(paths: &Paths) -> Value {
    let Some(exe) = helper_path(paths) else { return json!({"supported": true, "helper": false, "accessibility": false, "screen_recording": false}) };
    let s = sess("_ui", exe);
    let mut g = s.lock().unwrap_or_else(|e| e.into_inner());
    match g.call("permissionStatus", json!({}), 30, &NO_CANCEL) {
        Ok(v) => json!({"supported": true, "helper": true, "accessibility": v["accessibility"] == true, "screen_recording": v["screenRecording"] == true,
                        "helper_name": v["helper"]["name"]}),
        Err(e) => json!({"supported": true, "helper": true, "accessibility": false, "screen_recording": false, "error": explain(e)}),
    }
}

/// Opens System Settings at the pane with the helper's drag-to-allow guide. kind: accessibility | screen_recording.
pub fn request_permission(paths: &Paths, kind: &str, zh: bool) -> Result<Value, String> {
    let exe = helper_path(paths).ok_or(MISSING)?;
    let (perm, zh_name, en_name) = match kind {
        "accessibility" => ("accessibility", "辅助功能", "Accessibility"),
        "screen_recording" | "screenRecording" => ("screenRecording", "屏幕与系统录音", "Screen & System Audio Recording"),
        k => return Err(format!("unknown kind {k}")),
    };
    let p = if zh {
        json!({"permission": perm, "instruction": format!("将 {{application}} 拖入上方列表以允许{zh_name}"), "backLabel": "返回", "finderLabel": "在 Finder 中显示",
               "settingsMessage": format!("请手动打开 系统设置 > 隐私与安全性 > {zh_name}"), "unavailableMessage": MISSING, "pollIntervalMs": 500})
    } else {
        json!({"permission": perm, "instruction": format!("Drag {{application}} into the list above to allow {en_name}"), "backLabel": "Back", "finderLabel": "Show in Finder",
               "settingsMessage": format!("Open System Settings > Privacy & Security > {en_name} manually"), "unavailableMessage": MISSING, "pollIntervalMs": 500})
    };
    let s = sess("_ui", exe);
    let mut g = s.lock().unwrap_or_else(|e| e.into_inner());
    let v = g.call("requestPermission", p, 60, &NO_CANCEL).map_err(explain)?;
    Ok(json!({"granted": v[if perm == "accessibility" { "accessibility" } else { "screenRecording" }] == true}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pure_helpers() {
        for b in ["Google Chrome", "com.google.Chrome", "Safari", "Microsoft Edge", "Arc", "Firefox", "Chromium"] { assert!(is_browser(b), "{b}"); }
        for b in ["Microsoft Excel", "Archive Utility", "Finder", "Numbers", "DataPilot", ""] { assert!(!is_browser(b), "{b}"); }
        assert!(refuse("com.apple.keychainaccess", "钥匙串访问").is_err());
        assert!(refuse("io.github.datapilot.desktop", "DataPilot").is_err());
        assert!(refuse("com.apple.iWork.Numbers", "Numbers").is_ok());
        assert_eq!(risk(&json!({"action": "get_app_state", "app": "Numbers"})), Risk::ReadOnly);
        assert_eq!(risk(&json!({"action": "click"})), Risk::External);
        assert_eq!(risk(&json!({"action": "steps", "steps": [{"action": "wait"}, {"action": "list_apps"}]})), Risk::ReadOnly);
        assert_eq!(risk(&json!({"action": "steps", "steps": [{"action": "wait"}, {"action": "type_text", "text": "x"}]})), Risk::External);
        assert_eq!(risk(&json!({"action": "nope"})), Risk::External);
        assert_eq!(split_key("cmd+S", &[]), ("S".into(), vec!["command".to_string()]));
        assert_eq!(split_key("tab", &["shift".into()]), ("tab".into(), vec!["shift".to_string()]));
        assert_eq!(split_key("+", &[]), ("+".into(), vec![]));
        assert_eq!(split_key("ctrl+shift+Enter", &[]), ("return".into(), vec!["control".to_string(), "shift".to_string()]));
        assert_eq!(modifiers(&json!(["cmd", "opt", "bogus"])), vec!["command".to_string(), "option".to_string()]);
        assert_eq!(map_point(500.0, 250.0, "relative1000", (800.0, 600.0), None).unwrap(), (400.0, 150.0));
        assert_eq!(map_point(1000.0, 1000.0, "relative1000", (800.0, 600.0), None).unwrap(), (799.0, 599.0));
        assert_eq!(map_point(640.0, 400.0, "absolutePixels", (800.0, 500.0), Some((1280.0, 800.0))).unwrap(), (400.0, 250.0));
        assert!(map_point(1.0, 1.0, "absolutePixels", (800.0, 500.0), None).is_err());
        assert!(map_point(1300.0, 1.0, "absolutePixels", (800.0, 500.0), Some((1280.0, 800.0))).is_err());
        assert!(gate(false, "wait", 0, 40).unwrap().contains("未开启"));
        assert!(gate(true, "click", 2, 2).is_none());
        assert!(gate(true, "click", 3, 2).unwrap().contains("上限"));
        assert!(gate(true, "get_app_state", 99, 2).is_none());
        assert_eq!(elem(&json!({"element": "[12]"}), "element").as_deref(), Some("12"));
        assert_eq!(elem(&json!({"element": 7}), "element").as_deref(), Some("7"));
        let st = expand(&json!({"action": "steps", "app": "Numbers", "steps": [{"action": "click", "element": "3"}, {"action": "type_text", "app": "Notes", "text": "hi"}]})).unwrap();
        assert_eq!(st[0]["app"], "Numbers");
        assert_eq!(st[1]["app"], "Notes");
        assert!(expand(&json!({"action": "steps", "steps": []})).is_err());
        assert!(expand(&json!({"action": "steps", "steps": [{"action": "steps"}]})).is_err());
        assert!(expand(&json!({"action": "steps", "steps": vec![json!({"action": "wait"}); 21]})).is_err());
        assert!(summary(&json!({"action": "press_key", "app": "Numbers", "key": "cmd+s"})).ends_with("command+s"));
        assert!(summary(&json!({"action": "steps", "app": "Numbers", "steps": [{"action": "click", "element": 3}, {"action": "type_text", "text": "x"}]}))
            .contains("2. type_text Numbers “x”"));
        assert!(explain(CuaError::new("STALE_SNAPSHOT", "old")).contains("get_app_state"));
        assert_eq!(explain(CuaError::new("CANCELLED", "已被用户停止")), "已被用户停止");
        let ws = windows(&json!([{"windowId": "7", "title": "A", "bounds": {"x": 0, "y": 0, "width": 10, "height": 10}, "isOnScreen": false},
                                 {"windowId": 8, "title": "B", "bounds": {"x": 0, "y": 0, "width": 10, "height": 10}, "isOnScreen": true}]));
        assert_eq!(choose(None, None, None, &ws).as_deref(), Some("8"));
        assert_eq!(choose(Some("7"), Some("8"), None, &ws).as_deref(), Some("7"));
        assert_eq!(choose(Some("99"), None, Some("7"), &ws).as_deref(), Some("7"));
    }

    /// A stand-in helper (sh + sed) speaking the JSON-lines protocol: resolution, observation, element click,
    /// error guidance, cancellation.
    #[test]
    fn excel_helpers() {
        assert_eq!(cell_start("$B$2:$D$4"), Some((2, 2)));
        assert_eq!(cell_start("AA10"), Some((27, 10)));
        assert_eq!(cell_start("x"), None);
        assert_eq!(col_name(1), "A");
        assert_eq!(col_name(26), "Z");
        assert_eq!(col_name(28), "AB");
        assert_eq!(grid("$B$2:$C$3", "a\t1\nb\t2"), "\tB\tC\n2\ta\t1\n3\tb\t2");
        assert!(excel_err("1515:1568: execution error: NO_SUCH_SHEET\tSheet1\tData (9003)").contains("Sheet1、Data"));
        assert!(excel_err("0:5: execution error: Not authorized to send Apple events to Microsoft Excel. (-1743)").contains("自动化"));
        assert!(excel_err("weird").contains("weird"));
        let (wb, h) = sheet_head("工作簿1\tSheet1\tSheet1\tSheet2", "a.xlsx\t工作簿1");
        assert_eq!(wb, "工作簿1");
        assert!(h.contains("「Sheet1」") && h.contains("Sheet1、Sheet2") && h.contains("a.xlsx、工作簿1"), "{h}");
        assert_eq!(risk(&json!({"action": "sheet_read"})), Risk::ReadOnly);
        assert_eq!(risk(&json!({"action": "sheet_write", "text": "x"})), Risk::External);
        assert_eq!(risk(&json!({"action": "sheet_format"})), Risk::External);
        assert_eq!(rgb("#4472c4").as_deref(), Some("68,114,196"));
        assert!(rgb("blue").is_none());
        let l = format_lines(&json!({"format": {"bold": true, "fill": "#FFFF00", "sort": {"column": "c", "descending": true}, "autofit": true, "number_format": "0.0%"}})).unwrap();
        assert_eq!(l, "number_format\t0.0%\nbold\t1\nfill\t255,255,0\nsort\tC1\tdesc\t1\nautofit\t1");
        assert!(format_lines(&json!({"format": {"align": "middle"}})).is_err());
        assert!(format_lines(&json!({"format": {}})).is_err());
    }

    /// Real Excel: new workbook → write → refuse overwrite → read formulas → close without saving.
    #[test]
    #[ignore]
    fn real_excel_roundtrip() {
        let c = AtomicBool::new(false);
        let w = sheet_write(&json!({"text": "月份\t价格\t公式\n'2025-12\t4309.5\t=B2*2", "new_workbook": true}), &c).unwrap();
        println!("{w}");
        assert!(w.contains("$A$1:$C$2") && w.contains("8619"), "{w}");
        let book = w.split("workbook: \"").nth(1).unwrap().split('"').next().unwrap().to_string();
        let e = sheet_write(&json!({"text": "x", "cell": "B2", "workbook": book}), &c).unwrap_err();
        assert!(e.contains("已有内容"), "{e}");
        let r = sheet_read(&json!({"workbook": book, "formulas": true}), &c).unwrap();
        println!("{r}");
        assert!(r.contains("=B2*2") && r.contains("2025-12"), "{r}");
        assert!(sheet_read(&json!({"workbook": book, "sheet": "NoSuch"}), &c).unwrap_err().contains("找不到这个工作表"));
        osascript(&format!("tell application id \"com.microsoft.Excel\" to close workbook \"{book}\" saving no"), &[], 30, &c).unwrap();
    }

    /// Real Excel: new workbook → sheet_format (all settings) → read the properties back → close without saving.
    #[test]
    #[ignore]
    fn real_excel_format() {
        let c = AtomicBool::new(false);
        let w = sheet_write(&json!({"text": "城市\t销售额\t占比\n上海\t120\t0.3\n北京\t300\t0.5\n广州\t80\t0.2", "new_workbook": true}), &c).unwrap();
        let book = w.split("workbook: \"").nth(1).unwrap().split('"').next().unwrap().to_string();
        let close = || osascript(&format!("tell application id \"com.microsoft.Excel\" to close workbook \"{book}\" saving no"), &[], 30, &c);
        let r = (|| -> Result<(), String> {
            let f = sheet_format(&json!({"workbook": book, "range": "A1:C1", "format": {"bold": true, "fill": "#4472C4", "font_color": "#FFFFFF", "align": "center"}}), &c)?;
            println!("{f}");
            sheet_format(&json!({"workbook": book, "range": "C2:C4", "format": {"number_format": "0.0%"}}), &c)?;
            sheet_format(&json!({"workbook": book, "range": "A1:C4", "format": {"sort": {"column": "B", "descending": true}, "autofilter": true, "autofit": true, "wrap": false, "freeze_rows": 1}}), &c)?;
            let q = format!("tell application id \"com.microsoft.Excel\"\nset ws to active sheet of workbook \"{book}\"\n\
                set o to {{bold of font object of range \"A1\" of ws, color of interior object of range \"A1\" of ws, color of font object of range \"A1\" of ws, \
                number format of range \"C2\" of ws, string value of range \"C2\" of ws, value of range \"A2\" of ws, value of range \"A4\" of ws, autofilter mode of ws, freeze panes of active window, \
                horizontal alignment of range \"B1\" of ws}}\nend tell\nreturn o");
            let got = osascript(&q, &[], 30, &c)?;
            println!("{got}");
            for want in ["true, 68, 114, 196, 255, 255, 255", "0.0%", "50.0%", "北京", "广州", "true, true", "horizontal align center"] {
                if !got.contains(want) { return Err(format!("missing {want}: {got}")); }
            }
            Ok(())
        })();
        close().unwrap();
        r.unwrap();
    }

    #[test]
    fn talks_to_a_helper() {
        let dir = std::env::temp_dir().join(format!("dp-cua-test-{}", text::short_id(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("fake-cua");
        std::fs::write(&exe, r#"#!/bin/sh
while IFS= read -r l; do
  id=$(printf '%s' "$l" | sed -E 's/^\{"id":"([^"]*)".*/\1/')
  m=$(printf '%s' "$l" | sed -E 's/.*"method":"([^"]*)".*/\1/')
  case "$m" in
    listApps) r='[{"name":"Numbers","bundleId":"com.apple.iWork.Numbers","identity":"/Applications/Numbers.app","isRunning":true,"pid":42}]';;
    getApp) r='{"appHandle":"h1","name":"Numbers","bundleId":"com.apple.iWork.Numbers","running":true,"authorization":{"id":"x"}}';;
    listWindows) r='[{"windowId":"7","appName":"Numbers","title":"Doc","bounds":{"x":100,"y":50,"width":800,"height":600},"isOnScreen":true,"onCurrentSpace":true}]';;
    getState) r='{"appHandle":"h1","windowId":null,"focusedWindowId":"7","snapshotId":"s1","tree":"- [0] AXButton Save","windows":[{"windowId":"7","appName":"Numbers","title":"Doc","bounds":{"x":100,"y":50,"width":800,"height":600},"isOnScreen":true,"onCurrentSpace":true}],"elements":[{"elementId":"0","role":"AXButton","bounds":[120,60,40,20]}],"truncated":false}';;
    scroll) printf '{"id":"%s","error":{"code":"STALE_SNAPSHOT","message":"old snapshot"}}\n' "$id"; continue;;
    slow) sleep 5; r='{}';;
    *) r='{"dispatched":true}';;
  esac
  printf '{"type":"diagnostic","requestId":"%s","stage":"x","elapsedMs":1}\n' "$id"
  printf '{"id":"%s","result":%s}\n' "$id" "$r"
done
"#).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cancel = AtomicBool::new(false);
        let cx = Cx { cancel: &cancel, vision: false, mode: "relative1000".into(), consent: None };
        let mut s = Sess::new(exe.clone());
        assert!(s.step(&json!({"action": "get_app_state", "app": "Safari"}), &cx).unwrap_err().contains("browser"));
        let o = s.step(&json!({"action": "get_app_state", "app": "numbers"}), &cx).unwrap();
        assert!(o.text.contains("AXButton Save") && o.text.contains("「Doc」") && !o.changed, "{}", o.text);
        assert_eq!(s.apps[0].snapshot.as_deref(), Some("s1"));
        let o = s.step(&json!({"action": "click", "element": "0"}), &cx).unwrap();
        assert!(o.changed && o.text.contains("element 0"), "{}", o.text);
        assert_eq!(s.point(0, &json!({"element": 0}), "coordinate", "element", "relative1000").unwrap(), Some(("7".into(), 40.0, 20.0)));
        assert_eq!(s.point(0, &json!({"coordinate": [500, 500]}), "coordinate", "element", "relative1000").unwrap(), Some(("7".into(), 400.0, 300.0)));
        assert!(s.step(&json!({"action": "press_key", "key": "cmd+s"}), &cx).unwrap().text.contains("command+s"));
        let e = s.step(&json!({"action": "scroll", "direction": "down"}), &cx).unwrap_err();
        assert!(e.contains("STALE_SNAPSHOT") && e.contains("get_app_state"), "{e}");
        // Stop: the request returns at once and the connection (with its handles) is dropped
        let t0 = Instant::now();
        std::thread::scope(|sc| {
            sc.spawn(|| { std::thread::sleep(Duration::from_millis(200)); cancel.store(true, Ordering::SeqCst); });
            let e = s.call("slow", json!({}), 30, &cancel).unwrap_err();
            assert_eq!(e.code, "CANCELLED");
        });
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert!(s.conn.is_none() && s.apps.is_empty());
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn grants_roundtrip() {
        let dir = std::env::temp_dir().join(format!("dp-cua-grants-{}", text::short_id(6)));
        let paths = Paths::new(dir.join("r"), dir.join("py"), dir.clone());
        assert!(grants(&paths).is_empty());
        set_grant(&paths, &json!({"id": "abc", "name": "Numbers", "bundle": "com.apple.iWork.Numbers"}), Some("allow")).unwrap();
        assert_eq!(grant(&paths, "abc").as_deref(), Some("allow"));
        assert_eq!(grants(&paths)[0]["name"], "Numbers");
        revoke(&paths, "abc").unwrap();
        assert!(grant(&paths, "abc").is_none());
        // a denied app stays denied for the chat; consent is asked once per app
        let mut s = Sess::new(dir.join("none"));
        let asked = std::cell::Cell::new(0);
        let no = |_: &Value| { asked.set(asked.get() + 1); Ok(false) };
        let cancel = AtomicBool::new(false);
        let cx = Cx { cancel: &cancel, vision: false, mode: "relative1000".into(), consent: Some(&no) };
        let r = json!({"authorization": {"id": "x1", "persistable": true}});
        assert!(s.consent(&r, "b", "App", &cx).unwrap_err().contains("没有允许"));
        assert!(s.consent(&r, "b", "App", &cx).is_err());
        assert_eq!(asked.get(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The real helper, when built (scripts/build_cua_helper.sh): permission status only (never prompts).
    #[test]
    #[ignore]
    fn real_helper_permission_status() {
        let paths = Paths::dev(std::env::temp_dir());
        if helper_path(&paths).is_none() { return; }
        let v = permissions(&paths);
        assert_eq!(v["helper"], true, "{v}");
        assert!(v["accessibility"].is_boolean() && v.get("error").is_none(), "{v}");
        close("_ui");
    }
}
