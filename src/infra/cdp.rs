//! 极简 CDP 客户端：直接驱动系统已装的 Edge / Chrome。只依赖标准库、tungstenite 与基础层。
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use serde_json::{json, Value};
use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::{Message, Role, WebSocket};
use crate::base::util::lock;

type Handler = Arc<dyn Fn(Value, String) + Send + Sync>;

pub fn find_browser(channel: &str, explicit: Option<&str>) -> Option<String> {
    if let Some(p) = explicit {
        if std::path::Path::new(p).is_file() { return Some(p.to_string()); }
    }
    let edge = [r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge", "/usr/bin/microsoft-edge"];
    let chrome = [r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/usr/bin/google-chrome", "/usr/bin/chromium"];
    let order: [&[&str]; 2] = if channel == "chrome" { [&chrome, &edge] } else { [&edge, &chrome] };
    for group in order {
        for p in group {
            if std::path::Path::new(p).is_file() { return Some(p.to_string()); }
        }
    }
    None
}
fn browser_version(exe: &str) -> Option<String> {
    let dir = std::path::Path::new(exe).parent()?; let mut best: Option<(Vec<u64>, String)> = None;
    for e in std::fs::read_dir(dir).ok()? {
        let Ok(e) = e else { continue }; let name = e.file_name().to_string_lossy().to_string();
        let parts: Vec<&str> = name.split('.').collect();
        if parts.len() < 3 { continue; }
        let Some(nums) = parts.iter().map(|x| x.parse::<u64>().ok()).collect::<Option<Vec<u64>>>() else { continue };
        if best.as_ref().map(|(b, _)| nums > *b).unwrap_or(true) { best = Some((nums, name)); }
    }
    best.map(|(_, n)| n)
}
fn clean_ua(channel: &str, exe: &str) -> Option<String> {
    let ver = browser_version(exe)?;
    let is_chrome = channel == "chrome" || exe.to_ascii_lowercase().contains("chrome");
    Some(if is_chrome {
        format!("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{ver} Safari/537.36")
    } else {
        format!("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{ver} Safari/537.36 Edg/{ver}")
    })
}
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).unwrap_or(0)
}
fn port_alive(port: u16) -> bool {
    TcpStream::connect_timeout(&format!("127.0.0.1:{port}").parse().unwrap(), Duration::from_millis(400)).is_ok()
}
/// netstat 行里本地监听端口是否精确等于 port（避免 :933 误匹配 :9333）
fn netstat_local_port(line: &str) -> Option<u16> {
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 5 || !cols[3].eq_ignore_ascii_case("LISTENING") { return None; }
    let (_, port) = cols[1].rsplit_once(':')?;
    port.parse::<u16>().ok()
}
/// 只杀「确实在监听该 DevTools 端口」的浏览器进程：先确认 /json/version 可访问，
/// 再按 netstat 精确端口匹配 PID，只杀该 PID（不带 /T，不连带子进程与无关进程）。
pub fn force_kill_by_port(port: u16) {
    #[cfg(windows)]
    {
        if http_get(&format!("http://127.0.0.1:{port}/json/version")).is_err() { return; }
        let Ok(out) = Command::new("netstat").args(["-ano", "-p", "TCP"]).output() else { return };
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if netstat_local_port(line) != Some(port) { continue; }
            if let Some(pid) = line.split_whitespace().last() {
                if pid.chars().all(|c| c.is_ascii_digit()) && pid != "0" {
                    let _ = Command::new("taskkill").args(["/F", "/PID", pid]).output();
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("pkill").arg("-f").arg(format!("remote-debugging-port={port}")).output();
    }
}
fn remove_stale_locks(dir: &str) {
    for name in ["lockfile", "SingletonLock", "SingletonCookie", "SingletonSocket"] { let _ = std::fs::remove_file(std::path::Path::new(dir).join(name)); }
}
fn port_file(dir: &str) -> std::path::PathBuf {
    let d = std::path::Path::new(dir); d.parent().unwrap_or(d).join("browser.port")
}
fn read_saved_port(dir: &str) -> Option<u16> {
    std::fs::read_to_string(port_file(dir)).ok()?.split_whitespace().next()?.parse().ok()
}
fn save_port(dir: &str, port: u16) { let _ = std::fs::write(port_file(dir), port.to_string()); }
fn clear_port(dir: &str) { let _ = std::fs::remove_file(port_file(dir)); }
fn close_stale_instance(dir: &str) {
    let Some(port) = read_saved_port(dir) else { return };
    if !port_alive(port) { clear_port(dir); return; }
    if let Ok(body) = http_get(&format!("http://127.0.0.1:{port}/json/version")) {
        if let Ok(v) = serde_json::from_str::<Value>(&body) {
            if let Some(ws) = v.get("webSocketDebuggerUrl").and_then(Value::as_str) {
                if let Ok(cdp) = Cdp::connect(ws) { let _ = cdp.send_timeout("Browser.close", json!({}), None, Duration::from_secs(3)); }
            }
        }
    }
    for _ in 0..20 { thread::sleep(Duration::from_millis(200)); if !port_alive(port) { break; } }
    if port_alive(port) { force_kill_by_port(port); }
    clear_port(dir);
}
fn ensure_profile_free(dir: &str) {
    let d = std::path::Path::new(dir); let lock_path = d.join("lockfile");
    if !lock_path.exists() { return; }
    let probe = d.join("lockfile.probe");
    if std::fs::rename(&lock_path, &probe).is_ok() {
        let _ = std::fs::rename(&probe, &lock_path); return;
    }
    kill_browsers_using_profile(dir); thread::sleep(Duration::from_millis(800));
}
/// 结束使用指定 --user-data-dir 的浏览器进程（精确匹配目录，不用通配符，不碰其它应用/用户浏览器）
fn kill_browsers_using_profile(dir: &str) {
    #[cfg(windows)]
    {
        let esc = dir.replace('\'', "''");
        let script = format!(
            "$pat = '--user-data-dir=\"?' + [regex]::Escape('{esc}') + '\"?(\\s|$)'; \
             Get-CimInstance Win32_Process -Filter \"name='msedge.exe' or name='chrome.exe'\" -ErrorAction SilentlyContinue | \
             Where-Object {{ $_.CommandLine -and $_.CommandLine -match $pat }} | \
             ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }}"
        );
        let _ = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &script]).output();
    }
    #[cfg(not(windows))]
    { let _ = Command::new("pkill").arg("-f").arg(format!("--user-data-dir={dir}")).output(); }
}
/// 退出时清理本应用启动的浏览器进程与临时文件。
pub fn cleanup_all(out_dir: &std::path::Path) {
    let out_dir = std::fs::canonicalize(out_dir).unwrap_or_else(|_| out_dir.to_path_buf());
    let profile = out_dir.join("profile").to_string_lossy().to_string();
    let mut need_sweep = false;
    if let Some(port) = read_saved_port(&profile) {
        if port_alive(port) {
            if let Ok(body) = http_get(&format!("http://127.0.0.1:{port}/json/version")) {
                if let Ok(v) = serde_json::from_str::<Value>(&body) {
                    if let Some(ws) = v.get("webSocketDebuggerUrl").and_then(Value::as_str) {
                        if let Ok(cdp) = Cdp::connect(ws) { let _ = cdp.send_timeout("Browser.close", json!({}), None, Duration::from_secs(2)); }
                    }
                }
            }
            for _ in 0..20 { thread::sleep(Duration::from_millis(150)); if !port_alive(port) { break; } }
            if port_alive(port) { force_kill_by_port(port); thread::sleep(Duration::from_millis(300)); }
            if port_alive(port) { need_sweep = true; }
        }
        clear_port(&profile);
    }
    remove_stale_locks(&profile);
    if !need_sweep { return; }
    kill_browsers_using_profile(&profile);
}
pub struct Cdp {
    tx: Sender<Message>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, Sender<Value>>>,
    handlers: Mutex<HashMap<(String, String), Vec<Handler>>>,
    once: Mutex<HashMap<(String, String), Handler>>,
    closed: AtomicBool,
}
impl Cdp {
    fn connect(url: &str) -> Result<Arc<Self>, String> {
        let (host, port, _path) = parse_ws_url(url)?; let stream = TcpStream::connect((host.as_str(), port)).map_err(|e| format!("连接 CDP 失败: {e}"))?;
        stream.set_nodelay(true).ok(); let request = url.into_client_request().map_err(|e| format!("构造握手请求失败: {e}"))?;
        let (ws, _resp) = tungstenite::client::client(request, stream).map_err(|e| format!("CDP 握手失败: {e}"))?; let raw = ws.into_inner();
        let read_half = raw.try_clone().map_err(|e| e.to_string())?; let reader = WebSocket::from_raw_socket(read_half, Role::Client, None);
        let writer = WebSocket::from_raw_socket(raw, Role::Client, None); let (tx, rx) = mpsc::channel::<Message>(); let me = Arc::new(Cdp {
            tx, next_id: AtomicU64::new(0), pending: Mutex::new(HashMap::new()),
            handlers: Mutex::new(HashMap::new()), once: Mutex::new(HashMap::new()), closed: AtomicBool::new(false),
        }); thread::spawn(move || {
            let mut writer = writer;
            while let Ok(msg) = rx.recv() {
                if writer.send(msg).is_err() { break; }
                let _ = writer.flush();
            }
            let _ = writer.close(None);
        }); let state = Arc::clone(&me); thread::spawn(move || {
            let mut reader = reader; loop {
                match reader.read() {
                    Ok(Message::Text(t)) => state.dispatch(t.as_str()),
                    Ok(Message::Binary(b)) => {
                        if let Ok(s) = std::str::from_utf8(&b) { state.dispatch(s); }
                    }
                    Ok(Message::Ping(p)) => { let _ = state.tx.send(Message::Pong(p)); }
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            state.closed.store(true, Ordering::SeqCst);
            for (_, tx) in lock(&state.pending).drain() { let _ = tx.send(Value::Null); }
        }); Ok(me)
    }
    fn dispatch(&self, raw: &str) {
        let Ok(v) = serde_json::from_str::<Value>(raw) else { return };
        if let Some(id) = v.get("id").and_then(Value::as_u64) {
            if let Some(tx) = lock(&self.pending).remove(&id) { let _ = tx.send(v); }
            return;
        }
        let Some(method) = v.get("method").and_then(Value::as_str) else { return };
        let session = v.get("sessionId").and_then(Value::as_str).unwrap_or("").to_string();
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        // 先在锁内拷贝回调清单（并取走一次性回调），释放锁后再调用：
        // 回调里可以安全地再次注册监听或取其它锁，不会自死锁。
        let mut calls: Vec<(Handler, String)> = Vec::new();
        for key in [(session.clone(), method.to_string()), ("*".to_string(), method.to_string())] {
            let list = lock(&self.handlers).get(&key).map(|l| l.to_vec()).unwrap_or_default();
            for f in list { calls.push((f, key.0.clone())); }
            if let Some(f) = lock(&self.once).remove(&key) { calls.push((f, key.0.clone())); }
        }
        for (f, s) in calls { f(params.clone(), s); }
    }
    pub fn on<F>(&self, method: &str, session: &str, f: F)
    where F: Fn(Value) + Send + Sync + 'static {
        let handler: Handler = Arc::new(move |p, _s| f(p));
        lock(&self.handlers).entry((session.to_string(), method.to_string())).or_default().push(handler);
    }
    /// 只触发一次的监听（例如页面加载完成），触发后自动移除，避免重复 goto 累积回调
    pub fn on_once<F>(&self, method: &str, session: &str, f: F)
    where F: Fn(Value) + Send + Sync + 'static {
        let handler: Handler = Arc::new(move |p, _s| f(p));
        lock(&self.once).insert((session.to_string(), method.to_string()), handler);
    }
    pub fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, String> {
        self.send_timeout(method, params, session, Duration::from_secs(30))
    }
    pub fn send_timeout(&self, method: &str, params: Value, session: Option<&str>, timeout: Duration) -> Result<Value, String> {
        if self.closed.load(Ordering::SeqCst) { return Err("CDP 连接已断开".into()); }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1; let (tx, rx) = mpsc::channel(); lock(&self.pending).insert(id, tx);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session { msg["sessionId"] = json!(s); }
        if self.tx.send(Message::text(msg.to_string())).is_err() {
            lock(&self.pending).remove(&id);
            return Err("CDP 写入失败".into());
        }
        match rx.recv_timeout(timeout) {
            Ok(v) if v.is_null() => Err("CDP 连接已关闭".into()),
            Ok(v) => {
                if let Some(err) = v.get("error") { return Err(err.get("message").and_then(Value::as_str).unwrap_or("CDP 错误").to_string()); }
                Ok(v.get("result").cloned().unwrap_or(Value::Null))
            }
            Err(_) => {
                lock(&self.pending).remove(&id); Err(format!("CDP 超时: {method}"))
            }
        }
    }
}
fn parse_ws_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url.strip_prefix("ws://").ok_or("只支持 ws:// 地址")?; let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    match host_port.rsplit_once(':') {
        Some((h, p)) => Ok((h.to_string(), p.parse::<u16>().map_err(|e| e.to_string())?, path.to_string())),
        None => Ok((host_port.to_string(), 80, path.to_string())),
    }
}
#[derive(Clone)]
pub struct Page {
    cdp: Arc<Cdp>,
    pub session_id: String,
}
impl Page {
    pub fn evaluate(&self, expression: &str) -> Result<Value, String> {
        let res = self.cdp.send_timeout("Runtime.evaluate", json!({
            "expression": expression, "awaitPromise": true, "returnByValue": true,
            "allowUnsafeEvalBlockedByCSP": true,
        }), Some(&self.session_id), Duration::from_secs(40))?;
        if let Some(d) = res.get("exceptionDetails") {
            let desc = d.get("exception").and_then(|e| e.get("description")).and_then(Value::as_str)
                .or_else(|| d.get("text").and_then(Value::as_str)).unwrap_or("页面脚本执行出错");
            return Err(desc.lines().next().unwrap_or("页面脚本执行出错").to_string());
        }
        Ok(res.get("result").and_then(|r| r.get("value")).cloned().unwrap_or(Value::Null))
    }
    /// 读取某个已完成请求的响应体
    pub fn response_body(&self, request_id: &str) -> Result<String, String> {
        let res = self.cdp.send_timeout("Network.getResponseBody", json!({ "requestId": request_id }), Some(&self.session_id), Duration::from_secs(10))?;
        Ok(res.get("body").and_then(Value::as_str).unwrap_or("").to_string())
    }
    /// 在请求阶段拦截匹配的请求（不自动放行），返回被暂停的 (requestId, url) 队列，由调用方控制放行节奏
    pub fn intercept_requests(&self, url_part: &str) -> Arc<Mutex<Vec<(String, String)>>> {
        let q: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let _ = self.cdp.send("Fetch.enable", json!({ "patterns": [{ "urlPattern": format!("*{url_part}*"), "requestStage": "Request" }] }), Some(&self.session_id));
        let qq = Arc::clone(&q);
        self.cdp.on("Fetch.requestPaused", &self.session_id, move |ev| {
            let id = ev.get("requestId").and_then(Value::as_str).unwrap_or("").to_string();
            let url = ev.get("request").and_then(|r| r.get("url")).and_then(Value::as_str).unwrap_or("").to_string();
            if !id.is_empty() { lock(&qq).push((id, url)); }
        });
        q
    }
    /// 用本地构造的响应体直接回给页面（请求不会发往抖音）
    pub fn fulfill_request(&self, request_id: &str, body: &str) -> bool {
        let b64 = b64(body.as_bytes());
        self.cdp.send_timeout("Fetch.fulfillRequest", json!({
            "requestId": request_id, "responseCode": 200,
            "responseHeaders": [{ "name": "Content-Type", "value": "application/json; charset=utf-8" }],
            "body": b64
        }), Some(&self.session_id), Duration::from_secs(15)).is_ok()
    }
    /// 放行被暂停的请求
    pub fn continue_request(&self, request_id: &str) -> bool {
        self.cdp.send_timeout("Fetch.continueRequest", json!({ "requestId": request_id }), Some(&self.session_id), Duration::from_secs(10)).is_ok()
    }
    pub fn stop_intercept(&self) { let _ = self.cdp.send_timeout("Fetch.disable", json!({}), Some(&self.session_id), Duration::from_secs(5)); }
    pub fn goto(&self, url: &str) {
        let done = Arc::new((Mutex::new(false), std::sync::Condvar::new())); let d = Arc::clone(&done);
        self.cdp.on_once("Page.loadEventFired", &self.session_id, move |_| {
            let (m, c) = &*d; *lock(m) = true; c.notify_all();
        });
        if self.cdp.send("Page.navigate", json!({ "url": url }), Some(&self.session_id)).is_err() { return; }
        let (m, c) = &*done; let guard = lock(m);
        if !*guard { let _ = c.wait_timeout(guard, Duration::from_secs(30)); }
    }
}
pub fn url_offset(url: &str) -> Option<i64> {
    for pair in url.split('?').nth(1)?.split('&') {
        if let Some(v) = pair.strip_prefix("offset=") { return v.parse().ok(); }
    }
    None
}
pub fn b64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for c in data.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if c.len() > 1 { T[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(b[2] & 63) as usize] as char } else { '=' });
    }
    out
}
pub struct Browser {
    proc: Option<Child>,
    pub cdp: Arc<Cdp>,
    pub port: u16,
    pub version: String,
    user_data_dir: String,
}
impl Browser {
    pub fn launch(channel: &str, executable: Option<&str>, headless: bool, user_data_dir: &str) -> Result<Self, String> {
        let abs = if std::path::Path::new(user_data_dir).is_relative() { std::env::current_dir().ok().map(|c| c.join(user_data_dir)) } else { None };
        let user_data_dir: &str = abs.as_ref().and_then(|p| p.to_str()).unwrap_or(user_data_dir);
        close_stale_instance(user_data_dir);
        ensure_profile_free(user_data_dir);
        match Self::launch_once(channel, executable, headless, user_data_dir) {
            Ok(b) => Ok(b),
            Err(first) => {
                remove_stale_locks(user_data_dir); kill_browsers_using_profile(user_data_dir); thread::sleep(Duration::from_millis(800));
                Self::launch_once(channel, executable, headless, user_data_dir)
                    .map_err(|second| format!("{second}\n（首次尝试失败：{first}）"))
            }
        }
    }
    fn launch_once(channel: &str, executable: Option<&str>, headless: bool, dir: &str) -> Result<Self, String> {
        let exe = find_browser(channel, executable).ok_or("未找到 Edge 或 Chrome，请先安装其中之一")?;
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let port = free_port(); let mut args: Vec<String> = vec![
            format!("--remote-debugging-port={port}"), format!("--user-data-dir={dir}"),
            "--window-size=1280,860".into(), "--no-first-run".into(), "--no-default-browser-check".into(),
            "--disable-blink-features=AutomationControlled".into(), "--disable-features=Translate,MediaRouter".into(),
            "--disable-background-networking".into(), "--disable-sync".into(), "--metrics-recording-only".into(),
            "--no-service-autorun".into(),
            "--disable-extensions".into(), "--disable-component-extensions-with-background-pages".into(), "--disable-component-update".into(), "--disable-default-apps".into(),
        ];
        if headless {
            args.push("--headless=new".into()); args.push("--disable-gpu".into());
            args.push("--in-process-gpu".into()); args.push("--enable-features=NetworkServiceInProcess2".into());
            if let Some(ua) = clean_ua(channel, &exe) { args.push(format!("--user-agent={ua}")); }
        } else { args.push("--start-maximized".into()); }
        args.push("about:blank".into()); let mut cmd = Command::new(&exe); cmd.args(&args).stdout(Stdio::null()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt; cmd.creation_flags(0x0800_0000);
        }
        let mut proc = cmd.spawn().map_err(|e| format!("启动浏览器失败: {e}"))?; let stderr_buf: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        if let Some(err) = proc.stderr.take() {
            let buf = Arc::clone(&stderr_buf); thread::spawn(move || {
                use std::io::{BufRead, BufReader};
                for line in BufReader::new(err).lines() {
                    let Ok(l) = line else { break }; let mut b = lock(&buf); b.push_str(&l); b.push('\n');
                    if b.len() > 4000 {
                        let cut = b.len() - 4000; b.drain(0..cut);
                    }
                }
            });
        }
        let deadline = Instant::now() + Duration::from_secs(30); let (mut version, mut ws_url) = (String::new(), String::new());
        while Instant::now() < deadline {
            if let Ok(body) = http_get(&format!("http://127.0.0.1:{port}/json/version")) {
                if let Ok(v) = serde_json::from_str::<Value>(&body) {
                    if let Some(u) = v.get("webSocketDebuggerUrl").and_then(Value::as_str) {
                        ws_url = u.to_string(); version = v.get("Browser").and_then(Value::as_str).unwrap_or("").to_string(); break;
                    }
                }
            }
            thread::sleep(Duration::from_millis(250));
        }
        if ws_url.is_empty() {
            force_kill_by_port(port); let collected = lock(&stderr_buf).clone();
            let detail = collected.lines().filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join(" ｜ ");
            let tail: String = detail.chars().rev().take(300).collect::<String>().chars().rev().collect();
            return Err(format!("浏览器启动失败：{}", if tail.trim().is_empty() {
                "DevTools 端口未就绪。浏览器可能已被其它程序占用该数据目录，或被安全软件拦截".to_string()
            } else {
                format!("浏览器输出：{tail}")
            }));
        }
        save_port(dir, port); Ok(Browser { proc: Some(proc), cdp: Cdp::connect(&ws_url)?, port, version, user_data_dir: dir.to_string() })
    }
    pub fn new_page(&self) -> Result<Page, String> {
        let target = self.cdp.send("Target.createTarget", json!({ "url": "about:blank" }), None)?;
        let target_id = target.get("targetId").and_then(Value::as_str).ok_or("创建页面失败")?.to_string();
        let session = self.cdp.send("Target.attachToTarget", json!({ "targetId": target_id, "flatten": true }), None)?;
        let session_id = session.get("sessionId").and_then(Value::as_str).ok_or("附加页面失败")?.to_string();
        for domain in ["Page", "Runtime", "Network"] {
            self.cdp.send(&format!("{domain}.enable"), json!({}), Some(&session_id))?;
        }
        Ok(Page { cdp: Arc::clone(&self.cdp), session_id })
    }
    pub fn watch_requests_full(&self, page: &Page, f: impl Fn(String, String, String) + Send + Sync + 'static) {
        self.cdp.on("Network.requestWillBeSent", &page.session_id, move |p| {
            let req = p.get("request").cloned().unwrap_or(Value::Null); let method = req.get("method").and_then(Value::as_str).unwrap_or("GET").to_string();
            let Some(url) = req.get("url").and_then(Value::as_str).map(str::to_string) else { return };
            f(method, url, req.get("postData").and_then(Value::as_str).unwrap_or("").to_string());
        });
    }
    /// 监听某个 URL 片段的响应：加载完成后把 (requestId, HTTP 状态) 放入 sink，
    /// 由调用方在主线程调用 response_body() 取响应体（事件回调里不能阻塞发命令）。
    pub fn watch_responses(&self, page: &Page, url_part: &str, sink: Arc<Mutex<Vec<(String, i64)>>>) {
        let pending: Arc<Mutex<HashMap<String, (String, i64)>>> = Arc::new(Mutex::new(HashMap::new()));
        let p1 = Arc::clone(&pending);
        self.cdp.on("Network.requestWillBeSent", &page.session_id, move |p| {
            let url = p.get("request").and_then(|r| r.get("url")).and_then(Value::as_str).unwrap_or("").to_string();
            if let Some(id) = p.get("requestId").and_then(Value::as_str) { lock(&p1).insert(id.to_string(), (url, 0)); }
        });
        let p2 = Arc::clone(&pending);
        self.cdp.on("Network.responseReceived", &page.session_id, move |p| {
            if let Some(id) = p.get("requestId").and_then(Value::as_str) {
                let status = p.get("response").and_then(|r| r.get("status")).and_then(Value::as_i64).unwrap_or(0);
                if let Some(e) = lock(&p2).get_mut(id) { e.1 = status; }
            }
        });
        let (p3, part, s) = (Arc::clone(&pending), url_part.to_string(), Arc::clone(&sink));
        self.cdp.on("Network.loadingFinished", &page.session_id, move |p| {
            if let Some(id) = p.get("requestId").and_then(Value::as_str) {
                if let Some((url, status)) = lock(&p3).remove(id) {
                    if url.contains(&part) { lock(&s).push((id.to_string(), status)); }
                }
            }
        });
        let (p4, part2, s2) = (Arc::clone(&pending), url_part.to_string(), Arc::clone(&sink));
        self.cdp.on("Network.loadingFailed", &page.session_id, move |p| {
            if let Some(id) = p.get("requestId").and_then(Value::as_str) {
                if let Some((url, _)) = lock(&p4).remove(id) {
                    if url.contains(&part2) { lock(&s2).push((id.to_string(), -1)); }
                }
            }
        });
    }
    pub fn is_alive(&self) -> bool { port_alive(self.port) }
    pub fn watch_requests(&self, page: &Page, f: impl Fn(String) + Send + Sync + 'static) {
        self.cdp.on("Network.requestWillBeSent", &page.session_id, move |p| {
            if let Some(u) = p.get("request").and_then(|r| r.get("url")).and_then(Value::as_str) { f(u.to_string()); }
        });
    }
    pub fn cookies(&self) -> Vec<Value> {
        self.cdp.send("Storage.getCookies", json!({}), None).ok()
            .and_then(|r| r.get("cookies").and_then(Value::as_array).cloned()).unwrap_or_default()
    }
    pub fn close(&mut self) {
        let _ = self.cdp.send_timeout("Browser.close", json!({}), None, Duration::from_secs(3));
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(250));
            if !port_alive(self.port) { break; }
        }
        if port_alive(self.port) { force_kill_by_port(self.port); }
        if let Some(p) = self.proc.as_mut() { let _ = p.kill(); }
        if read_saved_port(&self.user_data_dir) == Some(self.port) { clear_port(&self.user_data_dir); }
    }
}
impl Drop for Browser {
    fn drop(&mut self) { self.close(); }
}
pub fn http_get(url: &str) -> Result<String, String> {
    let rest = url.strip_prefix("http://").ok_or("只支持 http://")?; let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    }; let mut stream = TcpStream::connect(host_port).map_err(|e| e.to_string())?; stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n").as_bytes())
        .map_err(|e| e.to_string())?;
    let mut buf = Vec::new(); let _ = stream.read_to_end(&mut buf); Ok(String::from_utf8_lossy(&buf).split("\r\n\r\n").nth(1).unwrap_or("").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn netstat_port_match_is_exact() {
        let l = "  TCP    127.0.0.1:933            0.0.0.0:0              LISTENING       1234";
        assert_eq!(netstat_local_port(l), Some(933));
        let l2 = "  TCP    127.0.0.1:9333           0.0.0.0:0              LISTENING       5678";
        assert_eq!(netstat_local_port(l2), Some(9333));
        assert_ne!(netstat_local_port(l2), Some(933));
        assert_eq!(netstat_local_port("  TCP    127.0.0.1:933    127.0.0.1:5000   ESTABLISHED  1"), None);
    }
}
