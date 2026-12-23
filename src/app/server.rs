//! 本地 HTTP 服务：只负责「HTTP 解析 → 来源/令牌校验 → 路由 → 响应」，业务逻辑在 app 层各模块。
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use serde_json::{json, Value};
use crate::base::config::Speed;
use crate::base::util::{lock, now_sec, url_decode};
use crate::domain::douyin;
use crate::app::report;
use crate::app::scanner;
use crate::app::state::{AppState, ScanProgress, UnfollowProgress};
use crate::app::unfollow::{estimate_unfollow_eta, fmt_eta, run_unfollow};

const APP_HTML: &str = include_str!("../../assets/app.html");
fn app_html(token: &str) -> &'static str {
    static H: std::sync::OnceLock<String> = std::sync::OnceLock::new(); H.get_or_init(|| {
        APP_HTML.replace(
            "<head>",
            &format!("<head>\n<script>window.__DESKTOP__ = true; window.__TOKEN__ = {token:?};</script>"),
        )
    })
}
fn open_with_os(target: &str) -> Result<(), String> {
    if cfg!(windows) {
        // 通过 rundll32 调系统默认程序，不经过 cmd，避免参数里的 & " 被当成命令分隔符
        std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", target]).spawn().map(|_| ()).map_err(|e| e.to_string())
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(target).spawn().map(|_| ()).map_err(|e| e.to_string())
    } else {
        std::process::Command::new("xdg-open").arg(target).spawn().map(|_| ()).map_err(|e| e.to_string())
    }
}
fn reveal(path: &std::path::Path) -> Result<(), String> {
    if cfg!(windows) {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn().map(|_| ()).map_err(|e| e.to_string())
    } else {
        open_with_os(&path.parent().unwrap_or(path).to_string_lossy())
    }
}
fn is_allowed_url(url: &str) -> bool {
    url.starts_with("https://www.douyin.com/") || url.starts_with("http://127.0.0.1:")
}
/// 请求来源校验（防 DNS Rebinding 与跨站请求）：
/// Host 必须是 127.0.0.1:<port> 或 localhost:<port>；非 GET 请求若带 Origin，必须是本页面自身。
pub fn check_guard(method: &str, host: &str, origin: Option<&str>, port: u16) -> Result<(), &'static str> {
    let host = host.trim();
    let ok_host = host.eq_ignore_ascii_case(&format!("127.0.0.1:{port}")) || host.eq_ignore_ascii_case(&format!("localhost:{port}"));
    if !ok_host { return Err("invalid host"); }
    if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
        if let Some(o) = origin {
            let o = o.trim();
            let ok_origin = o.eq_ignore_ascii_case(&format!("http://127.0.0.1:{port}")) || o.eq_ignore_ascii_case(&format!("http://localhost:{port}"));
            if !ok_origin { return Err("invalid origin"); }
        }
    }
    Ok(())
}
pub fn start(state: Arc<AppState>) -> u16 {
    let want = state.cfg().port; let mut bound = None;
    for p in want..want.saturating_add(20) {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", p)) {
            bound = Some((l, p)); break;
        }
    }
    let Some((listener, port)) = bound else {
        let m = format!("端口 {want}~{} 都被占用，界面服务无法启动", want.saturating_add(19)); state.log(&m, "err"); state.notify("err", &m);
        return 0;
    };
    if port != want {
        state.log(&format!("端口 {want} 被占用，已自动改用 {port}"), "warn");
    }
    let _ = app_html(&state.token); state.log(&format!("界面服务已启动：http://127.0.0.1:{port}/"), "");
    state.log(&format!("AI Agent 接口：GET http://127.0.0.1:{port}/api/agent/help（令牌文件：{}）", state.cfg().out_dir.join("agent_token.txt").display()), "");
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if CONNS.fetch_add(1, Ordering::SeqCst) >= MAX_CONNS {
                CONNS.fetch_sub(1, Ordering::SeqCst);
                drop(stream);
                continue;
            }
            let st = Arc::clone(&state); thread::spawn(move || {
                let _g = ConnGuard;
                let _ = handle(st, stream, port);
            });
        }
    }); port
}
/// 并发连接上限：每个 TCP 连接一个线程，防止本机恶意/异常客户端无限开连接耗尽线程
const MAX_CONNS: usize = 64;
static CONNS: AtomicUsize = AtomicUsize::new(0);
struct ConnGuard;
impl Drop for ConnGuard { fn drop(&mut self) { CONNS.fetch_sub(1, Ordering::SeqCst); } }
struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    body: String,
}
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;
fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<(String, String)>> {
    let mut raw: Vec<u8> = Vec::with_capacity(8192); let mut buf = [0u8; 8192]; let head_end = loop {
        if let Some(p) = raw.windows(4).position(|w| w == b"\r\n\r\n") { break p + 4; }
        if raw.len() > MAX_HEAD { return Ok(None); }
        let n = stream.read(&mut buf)?;
        if n == 0 { return Ok(None); }
        raw.extend_from_slice(&buf[..n]);
    }; let head = String::from_utf8_lossy(&raw[..head_end]).to_string(); let want: usize = head
        .split("\r\n")
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(MAX_BODY);
    while raw.len() < head_end + want {
        let n = stream.read(&mut buf)?;
        if n == 0 { break; }
        raw.extend_from_slice(&buf[..n]);
        if raw.len() > head_end + MAX_BODY { break; }
    }
    Ok(Some((head, String::from_utf8_lossy(&raw[head_end..]).to_string())))
}
struct Headers { token: String, host: String, origin: Option<String> }
fn parse_headers(lines: &mut std::str::Split<'_, &str>) -> Headers {
    let mut h = Headers { token: String::new(), host: String::new(), origin: None };
    for l in lines {
        if l.is_empty() { break; }
        if let Some((k, v)) = l.split_once(':') {
            let k = k.trim(); let v = v.trim();
            if k.eq_ignore_ascii_case("x-token") { h.token = v.to_string(); }
            else if k.eq_ignore_ascii_case("authorization") {
                // 兼容 AI Agent / 脚本常用的 Authorization: Bearer <token>
                let t = v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")).unwrap_or(v);
                h.token = t.trim().to_string();
            }
            else if k.eq_ignore_ascii_case("host") { h.host = v.to_string(); }
            else if k.eq_ignore_ascii_case("origin") { h.origin = Some(v.to_string()); }
        }
    }
    h
}
/// 接口令牌校验：界面令牌（每次启动随机）与 Agent 令牌（数据目录 agent_token.txt，跨重启固定）都可用
pub fn token_ok(provided: &str, ui_token: &str, agent_token: &str) -> bool {
    let p = provided.trim();
    !p.is_empty() && (p == ui_token || p == agent_token)
}
fn handle(state: Arc<AppState>, mut stream: TcpStream, port: u16) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(15)))?; stream.set_write_timeout(Some(Duration::from_secs(15)))?; let Some((head, body)) = read_request(&mut stream)? else {
        return Ok(());
    }; let mut lines = head.split("\r\n"); let mut parts = lines.next().unwrap_or("").split_whitespace(); let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string(); let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (target, Vec::new()),
    };
    let h = parse_headers(&mut lines);
    if let Err(reason) = check_guard(&method, &h.host, h.origin.as_deref(), port) {
        let _ = write_response(&mut stream, 403, "application/json; charset=utf-8", r#"{"ok":false,"message":"来源校验失败"}"#);
        let _ = reason;
        return Ok(());
    }
    if path.starts_with("/api/") && !token_ok(&h.token, &state.token, &state.agent_token) {
        let b = r#"{"ok":false,"message":"缺少或错误的接口令牌"}"#;
        let _ = write_response(&mut stream, 403, "application/json; charset=utf-8", b);
        return Ok(());
    }
    let req = Request { method, path, query, body };
    match route(&state, &req) {
        Reply::Json(v) => send_json(&mut stream, &v),
        Reply::Html(h) => send_html(&mut stream, &h),
        Reply::Empty => send_json(&mut stream, &json!({ "ok": true })),
    }
    Ok(())
}
enum Reply {
    Json(Value),
    Html(String),
    Empty,
}
fn q(req: &Request, key: &str) -> String {
    req.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap_or_default()
}
fn body_json(req: &Request) -> Value {
    serde_json::from_str(&req.body).unwrap_or(json!({}))
}
/// 清空所有数据；also_login 为 true 时同时清除登录状态（profile 目录）
fn clear_all_data(state: &Arc<AppState>, also_login: bool) {
    let out = state.cfg().out_dir.clone(); {
        let db = lock(&state.db); let _ = db.exec("DELETE FROM accounts; DELETE FROM runs;"); let _ = db.exec("VACUUM;");
    }
    for f in ["following_all.json", "following_meta.json", "report.html", "stale_accounts.csv",
        "stale_accounts.json", "error_accounts.csv", "all_accounts.csv", "app-settings.json", "app.log",
        "unfollow_template.json", "browser.port"] { let _ = std::fs::remove_file(out.join(f)); }
    state.clear_locked();
    state.uf_queue_clear();
    // 模板已从磁盘删除，必须同步清掉内存缓存，否则 unfollow_ready() 仍为 true
    state.reload_template();
    state.invalidate_summary();
    if also_login { let _ = std::fs::remove_dir_all(out.join("profile")); }
    state.update(|p| *p = ScanProgress::idle()); lock(&state.logs).clear();
    if also_login {
        *lock(&state.logged_in) = None; lock(&state.self_sec_uid).clear();
    }
    state.update_cfg(|cfg| {
        cfg.stale_days = 60; cfg.apply_speed(Speed::Standard); cfg.risk_every = 0;
    });
    // app-settings.json 已被删除，把重置后的默认设置写回磁盘，避免磁盘/内存不一致
    state.save_settings();
    state.log(if also_login {
        "已从零开始：账号数据、报告、列表缓存、登录状态全部清除，请重新登录抖音"
    } else {
        "已从零开始：账号数据、报告、列表缓存全部清除（登录状态保留）"
    }, "warn");
}
/// 供 AI Agent / 脚本读取的接口说明（不含令牌本身；令牌见数据目录 agent_token.txt）
fn agent_help(state: &Arc<AppState>) -> Value {
    let cfg = state.cfg();
    json!({
        "ok": true,
        "name": "douyin-follow-cleaner",
        "version": env!("CARGO_PKG_VERSION"),
        "outDir": cfg.out_dir.to_string_lossy(),
        "tokenFile": cfg.out_dir.join("agent_token.txt").to_string_lossy(),
        "auth": "请求头 X-Token: <token> 或 Authorization: Bearer <token>；token 从 tokenFile 读取",
        "notes": [
            "只监听 127.0.0.1；Host 必须是 127.0.0.1:<实际端口> 或 localhost:<实际端口>（端口被占用时会自动往后找，启动日志会打印实际地址）",
            "所有 /api/* 都需要令牌；GET /api/state 每 1.5 秒轮询即可获取进度与日志（日志用 since 增量拉取）",
            "登录、扫描、取关、录制同一时间只能进行一个；扫描/取关是异步任务，接口立即返回，用 GET /api/state 查询进度",
            "取关属于不可逆操作，请先用 1 个账号验证"
        ],
        "endpoints": [
            {"method":"GET","path":"/api/agent/help","desc":"本接口说明"},
            {"method":"GET","path":"/api/state?since=<logSeq>","desc":"完整状态快照：登录状态、扫描进度、汇总统计、设置、增量日志、取关进度与队列剩余、通知"},
            {"method":"GET","path":"/api/settings","desc":"读取当前设置"},
            {"method":"POST","path":"/api/settings","body":{"staleDays":"1~3650","speed":"conservative|standard|fast"},"desc":"修改设置并立即保存（界面已改为改动即保存）"},
            {"method":"POST","path":"/api/login","desc":"打开扫码登录窗口（需人工扫码，1200 秒超时）"},
            {"method":"POST","path":"/api/scan/start","desc":"开始扫描关注列表并检查账号（异步）"},
            {"method":"POST","path":"/api/scan/pause","desc":"暂停扫描"},
            {"method":"POST","path":"/api/scan/resume","desc":"继续扫描"},
            {"method":"POST","path":"/api/scan/stop","desc":"停止扫描（等线程收尾后复位状态）"},
            {"method":"GET","path":"/api/results?type=stale|active|error|pending|unfollowed|all&q=<kw>","desc":"查询账号列表（最多 1000 条）"},
            {"method":"GET","path":"/api/homepages?type=...&q=<kw>","desc":"获取账号主页 URL 列表"},
            {"method":"GET","path":"/api/export?type=...","desc":"导出 CSV 到数据目录并打开所在文件夹"},
            {"method":"GET","path":"/api/open-report","desc":"用默认程序打开 report.html"},
            {"method":"POST","path":"/api/lock","body":{"secUid":"...","locked":true},"desc":"锁定/解锁账号（锁定后不会被取关）"},
            {"method":"POST","path":"/api/unfollow/capture","body":{"secUid":"<示例账号>"},"desc":"录制取关请求（需在弹出的浏览器里手动取消关注一次）"},
            {"method":"POST","path":"/api/unfollow/start","body":{"targets":[{"uid":"...","secUid":"..."}]},"desc":"开始取关指定账号（异步）；传 {\"resume\":true} 继续剩余队列"},
            {"method":"POST","path":"/api/unfollow/stop","desc":"停止取关（当前账号处理完后停止，剩余队列保留）"},
            {"method":"POST","path":"/api/data/clear","body":{"alsoLogin":false},"desc":"清空所有数据（含模板、报告、缓存、设置）；alsoLogin=true 同时清登录状态"},
            {"method":"POST","path":"/api/verify/done","desc":"通知程序已手动完成滑块/安全验证"},
            {"method":"POST","path":"/api/notices/ack","body":{"id":1},"desc":"确认通知"}
        ]
    })
}
fn route(state: &Arc<AppState>, req: &Request) -> Reply {
    {
        static HITS: AtomicU64 = AtomicU64::new(0); let n = HITS.fetch_add(1, Ordering::Relaxed) + 1;
        if req.path != "/api/state" || n <= 3 || n % 40 == 0 {
            state.log(&format!("[HTTP] {} {} (第 {n} 次)", req.method, req.path), "");
        }
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => Reply::Html(app_html(&state.token).to_string()),
        ("GET", "/report") => Reply::Html(
            std::fs::read_to_string(state.cfg().out_dir.join("report.html"))
                .unwrap_or_else(|_| "<h1>报告尚未生成</h1>".into()),
        ),
        ("GET", "/api/state") => Reply::Json(state.snapshot(q(req, "since").parse::<i64>().unwrap_or(0))),
        ("GET", "/api/agent/help") | ("GET", "/api/agent") => Reply::Json(agent_help(state)),
        ("GET", "/api/settings") => Reply::Json(json!({ "ok": true, "settings": state.settings() })),
        ("POST", "/api/login") => {
            if state.running.load(Ordering::SeqCst) {
                return Reply::Json(json!({ "ok": false, "message": "扫描进行中，请先停止扫描再登录" }));
            }
            if state.unfollow_active() {
                return Reply::Json(json!({ "ok": false, "message": "取关进行中，请稍后再登录" }));
            }
            if state.login_busy.swap(true, Ordering::SeqCst) {
                return Reply::Json(json!({ "ok": false, "message": "登录窗口已打开" }));
            }
            let st = Arc::clone(state);
            thread::spawn(move || {
                st.log("正在打开登录窗口，请扫码…", "");
                match douyin::login_once(&st.cfg(), |m, l| st.log(m, l), Duration::from_secs(1200)) {
                    Ok(sec) => {
                        *lock(&st.logged_in) = Some(true); *lock(&st.self_sec_uid) = sec; st.log("登录成功", "ok");
                    }
                    Err(e) => {
                        *lock(&st.logged_in) = Some(false); st.log(&format!("登录失败：{e}"), "err");
                    }
                }
                st.login_busy.store(false, Ordering::SeqCst);
            });
            Reply::Empty
        }
        ("POST", "/api/scan/start") => {
            if state.login_busy.load(Ordering::SeqCst) {
                return Reply::Json(json!({ "ok": false, "error": "正在登录，请稍候" }));
            }
            if state.unfollow_active() {
                return Reply::Json(json!({ "ok": false, "error": "取关进行中，请先停止取关" }));
            }
            if state.running.swap(true, Ordering::SeqCst) {
                return Reply::Json(json!({ "ok": false, "error": "已有扫描在运行" }));
            }
            state.stopped.store(false, Ordering::SeqCst); state.paused.store(false, Ordering::SeqCst); state.update(|p| {
                *p = ScanProgress::idle(); p.status = "running".into(); p.phase = "准备中".into(); p.started_at = Some(now_sec() * 1000);
            }); state.log("开始扫描", ""); let st = Arc::clone(state); thread::spawn(move || {
                let seed = scanner::jump_seed(&st);
                match douyin::open_session(&st.cfg(), true, |m, l| st.log(m, l), Duration::from_secs(60), seed) {
                    Ok(session) => {
                        *lock(&st.logged_in) = Some(true); *lock(&st.self_sec_uid) = session.self_sec_uid.clone();
                        scanner::run_scan(Arc::clone(&st), session);
                    }
                    Err(e) if e == "NEED_LOGIN" => {
                        *lock(&st.logged_in) = Some(false); st.update(|p| {
                            p.status = "need_login".into(); p.wait_text = "尚未登录，请点击「登录抖音」".into();
                        }); st.log("尚未登录，请先点击「登录抖音」", "warn"); st.notify("warn", "尚未登录，请先点击「登录抖音」");
                    }
                    Err(e) => {
                        st.update(|p| p.status = "error".into()); st.log(&format!("扫描出错：{e}"), "err"); st.notify("err", &format!("扫描出错：{e}"));
                    }
                }
                let cfg = st.cfg(); let rows = st.derive_rows();
                let _ = report::write_reports(&cfg.out_dir, &rows, cfg.stale_days);
                st.running.store(false, Ordering::SeqCst);
            }); Reply::Empty
        }
        ("POST", "/api/scan/pause") => { state.paused.store(true, Ordering::SeqCst); Reply::Empty }
        ("POST", "/api/scan/resume") => { state.paused.store(false, Ordering::SeqCst); Reply::Empty }
        ("POST", "/api/scan/stop") => {
            state.stopped.store(true, Ordering::SeqCst); state.paused.store(false, Ordering::SeqCst);
            let st = Arc::clone(state); thread::spawn(move || {
                // 只等扫描线程自己退出并复位 running，不强制改写状态：
                // 否则线程还在跑时就能再开一轮扫描，两个扫描会抢同一个浏览器 profile。
                for _ in 0..120 {
                    thread::sleep(Duration::from_millis(500));
                    if !st.running.load(Ordering::SeqCst) { return; }
                }
                if st.running.load(Ordering::SeqCst) { st.log("扫描线程仍在收尾（可能在等待网络响应），请稍候再试", "warn"); }
            }); Reply::Empty
        }
        ("GET", "/api/results") => {
            let (total, rows) = state.query_rows(&q(req, "type"), &q(req, "q"), 1000); Reply::Json(json!({ "total": total, "rows": rows }))
        }
        ("GET", "/api/homepages") => {
            let urls = state.homepages(&q(req, "type"), &q(req, "q")); Reply::Json(json!({ "total": urls.len(), "urls": urls }))
        }
        ("GET", "/api/export") => {
            let kind = q(req, "type"); let rows = state.derive_rows(); let out = state.cfg().out_dir;
            match report::export_csv(&out, &kind, &rows) {
                Ok((file, n)) => {
                    let _ = reveal(&file); state.log(&format!("已导出 CSV：{}", file.display()), "ok");
                    Reply::Json(json!({ "ok": true, "message": format!("已导出 {n} 行\n文件位置：{}", file.display()),
                        "path": file.to_string_lossy() }))
                }
                Err(e) => Reply::Json(json!({ "ok": false, "message": format!("写入失败：{e}") })),
            }
        }
        ("GET", "/api/open-report") => {
            let file = state.cfg().out_dir.join("report.html");
            if !file.exists() {
                return Reply::Json(json!({ "ok": false, "message": "报告尚未生成，请先扫描一次" }));
            }
            match open_with_os(&file.to_string_lossy()) {
                Ok(_) => Reply::Json(json!({ "ok": true, "message": "已用默认程序打开报告" })),
                Err(e) => Reply::Json(json!({ "ok": false, "message": format!("打开失败：{e}") })),
            }
        }
        ("GET", "/api/open") => {
            let url = q(req, "url");
            if !is_allowed_url(&url) {
                return Reply::Json(json!({ "ok": false, "message": "不允许打开该地址" }));
            }
            match open_with_os(&url) {
                Ok(_) => Reply::Json(json!({ "ok": true })),
                Err(e) => Reply::Json(json!({ "ok": false, "message": format!("打开失败：{e}") })),
            }
        }
        ("POST", "/api/settings") => {
            if let Ok(v) = serde_json::from_str::<Value>(&req.body) {
                state.update_cfg(|cfg| {
                    if let Some(n) = v.get("staleDays").and_then(|x| {
                        x.as_str().and_then(|s| s.parse::<i64>().ok()).or_else(|| x.as_i64())
                    }) { cfg.stale_days = n.clamp(crate::base::config::MIN_STALE_DAYS, crate::base::config::MAX_STALE_DAYS); }
                    if let Some(s) = v.get("speed").and_then(Value::as_str) { cfg.apply_speed(Speed::parse(s)); }
                }); state.save_settings(); let cfg = state.cfg(); state.log(&format!("设置已保存：阈值 {} 天，速度档 {}", cfg.stale_days, cfg.speed.label()), "");
            }
            Reply::Json(json!({ "ok": true, "settings": state.settings() }))
        }
        ("POST", "/api/data/clear") => {
            if state.running.load(Ordering::SeqCst) || state.login_busy.load(Ordering::SeqCst) || state.unfollow_active() {
                return Reply::Json(json!({ "ok": false, "message": "有任务正在进行，请先停止再清空" }));
            }
            let also_login = body_json(req).get("alsoLogin").and_then(Value::as_bool).unwrap_or(false);
            clear_all_data(state, also_login);
            Reply::Json(json!({ "ok": true, "alsoLogin": also_login, "message": if also_login {
                "已清空所有数据，并清除了登录状态。\n下次使用请重新点击「登录抖音」扫码。"
            } else {
                "已清空所有数据，回到初始状态。\n（登录状态已保留，无需重新扫码）"
            } }))
        }
        ("POST", "/api/unfollow/capture") => {
            let sample = body_json(req).get("secUid").and_then(Value::as_str).unwrap_or("").to_string();
            if sample.is_empty() {
                return Reply::Json(json!({ "ok": false, "message": "缺少用于录制的账号" }));
            }
            if state.running.load(Ordering::SeqCst) || state.login_busy.load(Ordering::SeqCst) {
                return Reply::Json(json!({ "ok": false, "message": "扫描或登录进行中，请先停止" }));
            }
            {
                let mut u = lock(&state.unfollow);
                if u.status == "running" || u.status == "capturing" {
                    return Reply::Json(json!({ "ok": false, "message": "取关正在执行中" }));
                }
                *u = UnfollowProgress::idle(); u.status = "capturing".into(); u.wait_text = "正在录制取关请求，请在弹出的浏览器里点一次「取消关注」".into();
            }
            let st = Arc::clone(state); thread::spawn(move || {
                let cfg = st.cfg(); let r = douyin::capture_unfollow(&cfg, &sample, |m, l| st.log(m, l), Duration::from_secs(300))
                    .and_then(|tpl| douyin::save_template(&cfg.out_dir, &tpl));
                match r {
                    Ok(_) => {
                        st.reload_template();
                        st.log("取关请求录制完成，可以执行取关了", "ok"); st.update_unfollow(|p| { p.status = "ready".into(); p.wait_text.clear(); });
                    }
                    Err(e) => {
                        st.log(&format!("录制失败：{e}"), "err"); st.notify("err", &format!("录制取关请求失败：{e}"));
                        st.update_unfollow(|p| { p.status = "idle".into(); p.wait_text.clear(); });
                    }
                }
            }); Reply::Empty
        }
        ("POST", "/api/unfollow/start") => {
            let body: Value = serde_json::from_str::<Value>(&req.body).unwrap_or_else(|e| {
                state.log(&format!("取关请求体解析失败（{} 字节）：{e}", req.body.len()), "err"); json!({})
            });
            if state.running.load(Ordering::SeqCst) {
                state.log("取关请求被拒绝：扫描仍在运行中（若扫描已结束，请点一次「停止扫描」复位）", "warn");
                return Reply::Json(json!({ "ok": false, "message": "扫描进行中，请先停止扫描" }));
            }
            if state.login_busy.load(Ordering::SeqCst) {
                return Reply::Json(json!({ "ok": false, "message": "正在登录，请稍候" }));
            }
            if !state.unfollow_ready() {
                state.log("取关请求被拒绝：尚未录制取关请求", "warn");
                return Reply::Json(json!({ "ok": false, "message": "尚未录制取关请求。请先点「录制取关请求」，在浏览器中手动取消关注一次。" }));
            }
            let resume = body.get("resume").and_then(Value::as_bool).unwrap_or(false);
            let raw: Vec<(String, String)> = if resume {
                state.uf_queue_snapshot()
            } else {
                body.get("targets").and_then(Value::as_array).map(|a| {
                    a.iter().filter_map(|x| {
                        let uid = x.get("uid").and_then(Value::as_str).unwrap_or("").to_string();
                        let sec = x.get("secUid").and_then(Value::as_str).unwrap_or("").to_string();
                        // 缺 secUid 的目标直接丢弃，避免模板里残留录制时的示例账号
                        if sec.is_empty() { None } else { Some((uid, sec)) }
                    }).collect()
                }).unwrap_or_default()
            };
            if raw.is_empty() {
                state.log(&format!("取关请求被拒绝：请求里没有账号（body {} 字节）", req.body.len()), "warn");
                return Reply::Json(json!({ "ok": false, "message": "没有选中任何账号" }));
            }
            let targets: Vec<(String, String)> = raw.into_iter().filter(|(_, sec)| !state.is_locked(sec)).collect();
            if targets.is_empty() {
                state.log("取关请求被拒绝：选中的账号都被锁定了", "warn");
                return Reply::Json(json!({ "ok": false, "message": "选中的账号都被锁定了。请先解锁，或改选其它账号。" }));
            }
            {
                let mut u = lock(&state.unfollow);
                if u.status == "running" || u.status == "capturing" {
                    let msg = format!("取关请求被拒绝：当前取关状态为 {}", u.status); drop(u); state.log(&msg, "warn");
                    return Reply::Json(json!({ "ok": false, "message": "取关正在执行中" }));
                }
                let n = targets.len() as i64; let eta = estimate_unfollow_eta(n, 0, 0.0);
                *u = UnfollowProgress::idle(); u.status = "running".into(); u.total = n; u.eta_seconds = Some(eta);
            }
            state.uf_queue_replace(targets.clone());
            state.unfollow_stop.store(false, Ordering::SeqCst);
            let n = targets.len() as i64; let eta = estimate_unfollow_eta(n, 0, 0.0);
            state.log(&format!("开始取关：本次 {} 个账号｜预计耗时 {}", n, fmt_eta(eta)), "warn");
            let st = Arc::clone(state); thread::spawn(move || run_unfollow(st)); Reply::Empty
        }
        ("POST", "/api/notices/ack") => { state.ack_notices(body_json(req).get("id").and_then(Value::as_i64).unwrap_or(0)); Reply::Empty }
        ("POST", "/api/unfollow/stop") => { state.unfollow_stop.store(true, Ordering::SeqCst); Reply::Empty }
        ("POST", "/api/verify/done") => { state.verify_done.store(true, Ordering::SeqCst); Reply::Empty }
        ("POST", "/api/lock") => {
            let body = body_json(req); let sec = body.get("secUid").and_then(Value::as_str).unwrap_or("").to_string();
            if sec.is_empty() {
                return Reply::Json(json!({ "ok": false, "message": "缺少账号标识" }));
            }
            let locked = body.get("locked").and_then(Value::as_bool).unwrap_or(true);
            Reply::Json(json!({ "ok": true, "secUid": sec, "locked": state.set_locked(&sec, locked) }))
        }
        _ => Reply::Json(json!({ "ok": false, "error": "not found" })),
    }
}
fn parse_query(s: &str) -> Vec<(String, String)> {
    s.split('&').filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_string(), url_decode(v))).collect()
}
fn write_response(stream: &mut TcpStream, status: u16, ctype: &str, body: &str) -> std::io::Result<()> {
    let reason = match status { 403 => "Forbidden", _ => "OK" };
    write!(stream, "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nCache-Control: no-store\r\n\
X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\
Content-Security-Policy: default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; connect-src 'self'; frame-src 'none'; base-uri 'none'; form-action 'none'\r\n\
Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
}
fn send_json(stream: &mut TcpStream, v: &Value) {
    let body = serde_json::to_string(v).unwrap_or_else(|_| "{}".into());
    let _ = write_response(stream, 200, "application/json; charset=utf-8", &body);
}
fn send_html(stream: &mut TcpStream, html: &str) {
    let _ = write_response(stream, 200, "text/html; charset=utf-8", html);
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::state::AppState;
    use crate::base::config::Config;
    use crate::infra::db::Db;
    use std::sync::Arc;
    #[test]
    fn agent_token_accepts_ui_or_agent_only() {
        assert!(token_ok("ui-token", "ui-token", "agent-token"));
        assert!(token_ok(" agent-token ", "ui-token", "agent-token"));
        assert!(!token_ok("", "ui-token", "agent-token"));
        assert!(!token_ok("wrong", "ui-token", "agent-token"));
    }
    #[test]
    fn agent_help_and_settings_routes() {
        let dir = std::env::temp_dir().join(format!("dyc_agent_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default(); cfg.out_dir = dir.clone();
        let st = Arc::new(AppState::new(cfg, Db::open(dir.join("t.db").to_str().unwrap()).unwrap()));
        assert!(dir.join("agent_token.txt").exists(), "应生成持久化 Agent 令牌文件");
        let help = route(&st, &Request { method: "GET".into(), path: "/api/agent/help".into(), query: vec![], body: String::new() });
        match help {
            Reply::Json(v) => {
                assert_eq!(v["ok"], true);
                assert!(v["endpoints"].as_array().unwrap().len() >= 10);
                assert!(v["tokenFile"].as_str().unwrap().ends_with("agent_token.txt"));
            }
            _ => panic!("agent help 应返回 JSON"),
        }
        let settings = route(&st, &Request { method: "GET".into(), path: "/api/settings".into(), query: vec![], body: String::new() });
        match settings {
            Reply::Json(v) => assert_eq!(v["settings"]["riskEvery"], 0),
            _ => panic!("settings 应返回 JSON"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn guard_rejects_dns_rebinding_and_cross_origin() {
        assert!(check_guard("GET", "127.0.0.1:8799", None, 8799).is_ok());
        assert!(check_guard("GET", "localhost:8799", None, 8799).is_ok());
        assert!(check_guard("GET", "evil.example:8799", None, 8799).is_err());
        assert!(check_guard("GET", "127.0.0.1:9999", None, 8799).is_err());
        assert!(check_guard("GET", "", None, 8799).is_err());
        assert!(check_guard("POST", "127.0.0.1:8799", Some("http://127.0.0.1:8799"), 8799).is_ok());
        assert!(check_guard("POST", "127.0.0.1:8799", Some("http://evil.example"), 8799).is_err());
        assert!(check_guard("POST", "127.0.0.1:8799", None, 8799).is_ok());
    }
    #[test]
    fn clear_data_removes_template_and_cached_ready_flag() {
        let dir = std::env::temp_dir().join(format!("dyc_clear_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default(); cfg.out_dir = dir.clone();
        let st = Arc::new(AppState::new(cfg, Db::open(dir.join("t.db").to_str().unwrap()).unwrap()));
        let tpl_path = dir.join("unfollow_template.json");
        std::fs::write(&tpl_path, r#"{"method":"POST","url":"https://www.douyin.com/aweme/v1/web/commit/follow/user/?a=1","postData":"type=0&user_id=1"}"#).unwrap();
        std::fs::write(dir.join("browser.port"), "9333").unwrap();
        st.reload_template();
        assert!(st.unfollow_ready());
        clear_all_data(&st, true);
        assert!(!tpl_path.exists());
        assert!(!dir.join("browser.port").exists());
        assert!(!st.unfollow_ready());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
