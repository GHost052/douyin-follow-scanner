//! 抖音接口封装：打开会话、拉关注列表、查最新作品时间、录制/重放取关请求。
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use serde_json::{json, Value};
use crate::cdp::{Browser, Page};
use crate::config::Config;
const FOLLOW_PAGE: &str = "https://www.douyin.com/follow";
const FOLLOWING_API: &str = "/aweme/v1/web/user/following/list/";
const AWEME_QUERY: &str = "/aweme/v1/web/aweme/post/?device_platform=webapp&aid=6383&channel=channel_pc_web&sec_user_id=";
const AWEME_TAIL: &str = "&max_cursor=0&locate_query=false&show_live_replay_strategy=1&count=18\
&publish_video_strategy_type=2&pc_client_type=1&version_code=170400&version_name=17.4.0\
&cookie_enabled=true&screen_width=1366&screen_height=768&browser_language=zh-CN\
&browser_platform=Win32&browser_name=Edge&browser_online=true&engine_name=Blink\
&os_name=Windows&os_version=10&platform=PC";
const FOLLOW_COMMIT_HINT: &str = "/commit/follow/";
pub struct Session {
    pub browser: Browser,
    pub page: Page,
    pub self_sec_uid: String,
    pub follow_sink: Arc<Mutex<Vec<(String, i64)>>>,
    pub gate: Option<FollowGate>,
}
/// 打开关注页前交给会话的「断点种子」：已有缓存账号 + 接口报告的总数
pub struct JumpSeed {
    pub accounts: Vec<FollowAccount>,
    pub total: i64,
}
/// 关注列表请求闸门：已缓存的 offset 用本地数据直接应答（不消耗抖音额度）；
/// 真实分页按固定间隔一页页放行；页面超时重试同一页时用已取到的响应体本地应答，不重复请求抖音。
struct GateState {
    pending: Mutex<Vec<(String, i64)>>,
    bodies: Mutex<std::collections::HashMap<i64, String>>,
    in_flight: Mutex<std::collections::HashSet<i64>>,
}
pub struct FollowGate {
    stop: Arc<AtomicBool>,
    hold: Arc<AtomicBool>,
    pub reached: Arc<AtomicBool>,
    state: Arc<GateState>,
    page: Page,
}
impl Drop for FollowGate {
    fn drop(&mut self) { self.stop.store(true, Ordering::SeqCst); }
}
fn rnd_ms(min: u32, max: u32) -> u64 {
    if max <= min { return min as u64; }
    use std::cell::Cell;
    thread_local! { static SEED: Cell<u64> = Cell::new(0); }
    SEED.with(|s| {
        let mut x = s.get();
        if x == 0 { x = (crate::state::now_sec() as u64) ^ ((std::process::id() as u64) << 32) ^ 0x9E37_79B9_7F4A_7C15; }
        x ^= x << 13; x ^= x >> 7; x ^= x << 17; s.set(x);
        min as u64 + (x % (max - min + 1) as u64)
    })
}
const TINY_IMG: &str = "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
const JUMP_STEP: i64 = 200;
/// 补进度阶段返回给页面的占位响应：每页只放 1 条占位条目，offset 一次推进最多 200，
/// 最后一页精确落在已有缓存条数 n 上。页面 DOM 不会因几千条缓存而膨胀。
fn craft_jump_page(total: i64, off: i64, n: i64) -> String {
    let total = total.max(n);
    let next_off = (off + JUMP_STEP).min(n);
    // 头像用 1x1 透明图占位，避免页面去加载几千张真实头像
    let img = || json!({ "height": 720, "width": 720, "uri": "", "url_list": [TINY_IMG] });
    let item = json!({
        "uid": "0", "sec_uid": "LOCALJUMP", "nickname": "", "aweme_count": 0,
        "follower_count": 0, "following_count": 0, "unique_id": "", "short_id": "", "signature": "",
        "custom_verify": "", "enterprise_verify_reason": "",
        "avatar_thumb": img(), "avatar_medium": img(), "avatar_larger": img(), "avatar_168x168": img(), "avatar_300x300": img(),
        "follow_status": 1, "follower_status": 0, "remark_name": null, "is_star": false, "is_private_account": null,
        "account_cert_info": null, "account_region": "", "authority_status": 0, "apple_account": 0, "mix_count": null
    });
    json!({
        "status_code": 0, "followings": [item], "has_more": true, "total": total, "offset": next_off,
        "min_time": 0, "max_time": 0, "mix_count": total, "store_page": "{}", "extra": {}, "log_pb": {},
        "myself_user_id": "", "__local_jump": 1
    }).to_string()
}
/// 给响应体打上「本地应答」标记（扫描端据此跳过，不重复计数）
fn with_marker(body: &str) -> String {
    let t = body.trim_end();
    match t.strip_suffix('}') { Some(head) => format!("{head},\"__local_jump\":1}}"), None => body.to_string() }
}
impl FollowGate {
    pub fn start(page: &Page, accounts: Vec<FollowAccount>, total: i64, pace_ms: (u32, u32)) -> Self {
        let queue = page.intercept_requests(FOLLOWING_API);
        let stop = Arc::new(AtomicBool::new(false));
        let hold = Arc::new(AtomicBool::new(false));
        let reached = Arc::new(AtomicBool::new(accounts.is_empty()));
        let state = Arc::new(GateState { pending: Mutex::new(Vec::new()), bodies: Mutex::new(std::collections::HashMap::new()), in_flight: Mutex::new(std::collections::HashSet::new()) });
        let (q, st, hd, rc, sd, pg) = (Arc::clone(&queue), Arc::clone(&stop), Arc::clone(&hold), Arc::clone(&reached), Arc::clone(&state), page.clone());
        let n = accounts.len() as i64;
        drop(accounts);
        thread::spawn(move || {
            let mut next_release = Instant::now() + Duration::from_millis(800);
            let mut last_req = Instant::now();
            let mut last_scroll = Instant::now() - Duration::from_secs(5);
            while !st.load(Ordering::SeqCst) {
                let items: Vec<(String, String)> = { let mut g = q.lock().unwrap(); std::mem::take(&mut *g) };
                for (id, url) in items {
                    last_req = Instant::now();
                    let off = crate::cdp::url_offset(&url).unwrap_or(-1);
                    if off >= 0 && off < n {
                        let body = craft_jump_page(total, off, n);
                        if pg.fulfill_request(&id, &body) { continue; }
                    }
                    if !rc.load(Ordering::SeqCst) { rc.store(true, Ordering::SeqCst); }
                    let cached = if off >= 0 { sd.bodies.lock().unwrap().get(&off).cloned() } else { None };
                    if let Some(b) = cached { if pg.fulfill_request(&id, &with_marker(&b)) { continue; } }
                    sd.pending.lock().unwrap().push((id, off));
                }
                let held = hd.load(Ordering::SeqCst);
                if !held && Instant::now() >= next_release {
                    let pick = {
                        let mut pend = sd.pending.lock().unwrap();
                        let mut infl = sd.in_flight.lock().unwrap();
                        let pos = pend.iter().position(|(_, off)| *off < 0 || !infl.contains(off));
                        pos.map(|i| { let (id, off) = pend.remove(i); if off >= 0 { infl.insert(off); } id })
                    };
                    if let Some(id) = pick {
                        if pg.continue_request(&id) { next_release = Instant::now() + Duration::from_millis(rnd_ms(pace_ms.0, pace_ms.1)); }
                    }
                }
                let real_phase = rc.load(Ordering::SeqCst);
                let (wait_idle, wait_scroll) = if real_phase { (Duration::from_millis(3500), Duration::from_millis(2500)) } else { (Duration::from_millis(250), Duration::from_millis(200)) };
                if !held && sd.pending.lock().unwrap().is_empty() && last_req.elapsed() > wait_idle && last_scroll.elapsed() > wait_scroll {
                    scroll_follow_sidebar_js(&pg);
                    last_scroll = Instant::now();
                }
                thread::sleep(Duration::from_millis(25));
            }
            let ids: Vec<String> = { let mut p = sd.pending.lock().unwrap(); p.drain(..).map(|(id, _)| id).collect() };
            for id in ids { pg.continue_request(&id); }
            pg.stop_intercept();
        });
        FollowGate { stop, hold, reached, state, page: page.clone() }
    }
    /// 真实分页的响应体到达后登记：同一 offset 的重复请求直接用本地缓存应答，不再重复发往抖音
    pub fn put_body(&self, off: i64, body: &str) {
        if off < 0 { return; }
        self.state.bodies.lock().unwrap().insert(off, body.to_string());
        self.state.in_flight.lock().unwrap().remove(&off);
        let ids: Vec<String> = {
            let mut pend = self.state.pending.lock().unwrap();
            let (hit, rest): (Vec<_>, Vec<_>) = pend.drain(..).partition(|(_, o)| *o == off);
            *pend = rest;
            hit.into_iter().map(|(id, _)| id).collect()
        };
        let marked = with_marker(body);
        for id in ids { self.page.fulfill_request(&id, &marked); }
    }
}
#[derive(Clone)]
pub struct FollowAccount {
    pub sec: String,
    pub uid: String,
    pub nick: String,
    pub aweme_count: i64,
    pub avatar: String,
}
pub struct Latest {
    pub blocked: bool,
    pub error: Option<String>,
    pub sc: i64,
    pub count: i64,
    pub newest: Option<i64>,
}
fn js_str(s: &str) -> String { serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()) }
pub fn open_session<F: Fn(&str, &str)>(cfg: &Config, headless: bool, log: F, wait_login: Duration, jump: Option<JumpSeed>) -> Result<Session, String> {
    let profile = cfg.out_dir.join("profile").to_string_lossy().to_string(); let mut browser = Browser::launch(&cfg.channel, None, headless, &profile)?;
    log(&format!("浏览器已就绪（{}）", browser.version), ""); let page = browser.new_page()?;
    let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None)); {
        let cap = Arc::clone(&captured); browser.watch_requests(&page, move |url| {
            if url.contains(FOLLOWING_API) {
                let mut c = cap.lock().unwrap();
                if c.is_none() { *c = Some(url); }
            }
        });
    }
    let follow_sink: Arc<Mutex<Vec<(String, i64)>>> = Arc::new(Mutex::new(Vec::new()));
    browser.watch_responses(&page, FOLLOWING_API, Arc::clone(&follow_sink));
    let gate = jump.map(|s| FollowGate::start(&page, s.accounts, s.total, (6500, 9500)));
    let logged_in = |b: &Browser| -> bool {
        b.cookies().iter().any(|c| {
            c.get("name").and_then(Value::as_str) == Some("sessionid")
                && c.get("value").and_then(Value::as_str).map(|v| v.len() > 5).unwrap_or(false)
        })
    }; page.goto(FOLLOW_PAGE);
    if !logged_in(&browser) {
        if headless {
            browser.close();
            return Err("NEED_LOGIN".into());
        }
        log("请在弹出的浏览器窗口中扫码登录抖音…", "warn"); let deadline = Instant::now() + wait_login;
        while Instant::now() < deadline && !logged_in(&browser) { thread::sleep(Duration::from_millis(1500)); }
        if !logged_in(&browser) {
            browser.close();
            return Err("登录超时，请重试".into());
        }
        log("登录成功", "ok"); page.goto(FOLLOW_PAGE);
    }
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline && captured.lock().unwrap().is_none() && follow_sink.lock().unwrap().is_empty() { thread::sleep(Duration::from_millis(300)); }
    let url = captured.lock().unwrap().clone();
    if url.is_none() && follow_sink.lock().unwrap().is_empty() {
        browser.close();
        return Err("未捕获到关注列表请求，请稍后重试".into());
    }
    let mut self_sec_uid = String::new();
    if let Some(url) = &url {
        for pair in url.split('?').nth(1).unwrap_or("").split('&') {
            if let Some((k, v)) = pair.split_once('=') { if k == "sec_user_id" { self_sec_uid = urldecode(v); } }
        }
    }
    Ok(Session { browser, page, self_sec_uid, follow_sink, gate })
}
fn urldecode(s: &str) -> String {
    let b = s.as_bytes(); let mut out = Vec::with_capacity(b.len()); let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                if let Ok(x) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) {
                    out.push(x); i += 3; continue;
                }
                out.push(b'%'); i += 1;
            }
            b'+' => { out.push(b' '); i += 1; }
            c => { out.push(c); i += 1; }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}
fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
/// 向下滚动关注页左侧「我的关注」列表容器，让页面自己发带 a_bogus 签名的下一页请求
pub fn scroll_follow_sidebar_js(page: &Page) -> Value {
    let expr = r#"(() => {
  const cands = [...document.querySelectorAll('div')].filter(el => {
    const st = getComputedStyle(el); const oy = st.overflowY;
    if (!(oy === 'auto' || oy === 'scroll' || oy === 'overlay')) return false;
    if (el.clientHeight < 150 || el.scrollHeight <= el.clientHeight + 20) return false;
    return /我的关注/.test(el.textContent || '');
  });
  if (!cands.length) return { ok: false };
  cands.sort((a, b) => b.scrollHeight - a.scrollHeight);
  const sc = cands[0];
  sc.scrollTop = Math.min(sc.scrollHeight, sc.scrollTop + Math.max(240, Math.floor(sc.clientHeight * 0.85)));
  sc.dispatchEvent(new Event('scroll', { bubbles: true }));
  return { ok: true, top: Math.round(sc.scrollTop), sh: sc.scrollHeight, ch: sc.clientHeight };
})()"#;
    page.evaluate(expr).unwrap_or(Value::Null)
}
impl Session {
    /// 取出已完成的 following/list 响应并读取响应体（在主线程调用）；
    /// with_bodies=false 时只清空队列（补进度阶段的响应全是本地伪造的，不必逐个取响应体）
    pub fn drain_follow_pages(&self, sink: &Arc<Mutex<Vec<(String, i64)>>>, with_bodies: bool) -> Vec<(i64, String)> {
        let items: Vec<(String, i64)> = { let mut g = sink.lock().unwrap(); std::mem::take(&mut *g) };
        if !with_bodies { return Vec::new(); }
        let mut out = Vec::new();
        for (rid, status) in items {
            if status == 200 {
                match self.page.response_body(&rid) {
                    Ok(body) => out.push((status, body)),
                    Err(_) => {}
                }
            } else { out.push((status, String::new())); }
        }
        out
    }
    pub fn scroll_follow_sidebar(&self) -> Value { scroll_follow_sidebar_js(&self.page) }
    /// 暂停/恢复放行关注列表的真实请求（暂停扫描或等待重试时用，避免空耗额度）
    pub fn hold_gate(&self, hold: bool) { if let Some(g) = &self.gate { g.hold.store(hold, Ordering::SeqCst); } }
    pub fn gate_put_body(&self, off: i64, body: &str) { if let Some(g) = &self.gate { g.put_body(off, body); } }
    /// 页面是否已经补回缓存的进度（补进度阶段不消耗抖音额度，不算卡住）
    pub fn gate_reached(&self) -> bool { self.gate.as_ref().map(|g| g.reached.load(Ordering::SeqCst)).unwrap_or(true) }
    /// 页面上是否出现滑块/安全验证（可见的验证 iframe、验证文案或验证页地址）
    pub fn verify_visible(&self) -> bool {
        let expr = r#"(() => {
  const frames = [...document.querySelectorAll('iframe')];
  const vis = frames.some(f => /verifycenter|verify|secsdk|captcha/i.test(f.src || '') && (f.offsetWidth > 40 || f.offsetHeight > 40) && getComputedStyle(f).visibility !== 'hidden' && getComputedStyle(f).display !== 'none');
  const txt = document.body ? (document.body.innerText || '') : '';
  const hasText = /拖动滑块|滑块验证|请完成验证|安全验证|完成验证|向右滑动/.test(txt);
  return vis || hasText || /verify|challenge|captcha/i.test(location.href);
})()"#;
        matches!(self.page.evaluate(expr), Ok(Value::Bool(true)))
    }
    pub fn fetch_latest(&self, sec_uid: &str) -> Latest {
        let url = format!("{AWEME_QUERY}{sec_uid}{AWEME_TAIL}"); let expr = format!(r#"(async () => {{
  let resp, text;
  try {{ resp = await fetch({url}, {{ credentials: 'include', signal: AbortSignal.timeout(15000) }}); text = await resp.text(); }}
  catch (e) {{ return {{ err: '请求超时/异常: ' + String(e).slice(0, 50) }}; }}
  let j; try {{ j = JSON.parse(text); }} catch (e) {{ return {{ blocked: true, len: text.length }}; }}
  const arr = j.aweme_list || [];
  const ts = arr.map(a => a.create_time).filter(Boolean);
  return {{ sc: j.status_code, n: arr.length, newest: ts.length ? Math.max(...ts) : null }};
}})()"#, url = js_str(&url));
        let empty = |err: Option<String>, blocked: bool| Latest { blocked, error: err, sc: 0, count: 0, newest: None };
        match self.page.evaluate(&expr) {
            Err(e) => empty(Some(e), false),
            Ok(Value::Null) => empty(Some("空响应".into()), false),
            Ok(v) => {
                if let Some(err) = v.get("err").and_then(Value::as_str) { return empty(Some(err.to_string()), false); }
                if v.get("blocked").and_then(Value::as_bool).unwrap_or(false) { return empty(None, true); }
                Latest {
                    blocked: false, error: None,
                    sc: v.get("sc").and_then(Value::as_i64).unwrap_or(0),
                    count: v.get("n").and_then(Value::as_i64).unwrap_or(0),
                    newest: v.get("newest").and_then(Value::as_i64),
                }
            }
        }
    }
    pub fn close(&mut self) { self.browser.close(); }
}
pub fn login_once<F: Fn(&str, &str)>(cfg: &Config, log: F, timeout: Duration) -> Result<String, String> {
    let mut session = open_session(cfg, false, log, timeout, None)?; let sec = session.self_sec_uid.clone(); session.close(); Ok(sec)
}
#[derive(Clone, Debug)]
pub struct UnfollowTemplate {
    pub method: String,
    pub url: String,
    pub post_data: String,
    pub captured_at: i64,
}
pub fn template_path(out_dir: &std::path::Path) -> std::path::PathBuf { out_dir.join("unfollow_template.json") }
pub fn load_template(out_dir: &std::path::Path) -> Option<UnfollowTemplate> {
    let text = std::fs::read_to_string(template_path(out_dir)).ok()?; let v: Value = serde_json::from_str(&text).ok()?; Some(UnfollowTemplate {
        method: v.get("method").and_then(Value::as_str).unwrap_or("GET").to_string(),
        url: v.get("url").and_then(Value::as_str)?.to_string(),
        post_data: v.get("postData").and_then(Value::as_str).unwrap_or("").to_string(),
        captured_at: v.get("capturedAt").and_then(Value::as_i64).unwrap_or(0),
    })
}
pub fn save_template(out_dir: &std::path::Path, tpl: &UnfollowTemplate) -> Result<(), String> {
    let v = json!({ "method": tpl.method, "url": tpl.url, "postData": tpl.post_data, "capturedAt": tpl.captured_at });
    std::fs::write(template_path(out_dir), serde_json::to_string_pretty(&v).unwrap_or_default()).map_err(|e| e.to_string())
}
pub fn capture_unfollow<F: Fn(&str, &str)>(cfg: &Config, sample_sec: &str, log: F, timeout: Duration) -> Result<UnfollowTemplate, String> {
    let profile = cfg.out_dir.join("profile").to_string_lossy().to_string(); let mut browser = Browser::launch(&cfg.channel, None, false, &profile)?;
    let page = browser.new_page()?; let captured: Arc<Mutex<Option<(String, String, String)>>> = Arc::new(Mutex::new(None)); {
        let cap = Arc::clone(&captured); browser.watch_requests_full(&page, move |method, url, post| {
            if url.contains(FOLLOW_COMMIT_HINT) {
                let mut c = cap.lock().unwrap();
                if c.is_none() { *c = Some((method, url, post)); }
            }
        });
    }
    log("已打开一个账号主页。请在弹出的浏览器里手动点击「已关注」→「取消关注」，程序会自动记录这次请求。", "warn"); log("（录制只会记录请求格式，不会用于其它账号；录完会自动关闭浏览器）", "");
    page.goto(&format!("https://www.douyin.com/user/{sample_sec}")); let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && captured.lock().unwrap().is_none() { thread::sleep(Duration::from_millis(500)); }
    let got = captured.lock().unwrap().clone(); browser.close();
    match got {
        Some((method, url, post_data)) => {
            log(&format!("已录制取关请求（{method}）"), "ok"); Ok(UnfollowTemplate { method, url, post_data, captured_at: crate::state::now_sec() })
        }
        None => Err("未捕获到取关请求。请在打开的页面里点一次「已关注」→「取消关注」后重试。".into()),
    }
}
fn replace_ids(s: &str, uid: &str, sec_uid: &str) -> String {
    replace_param(&replace_param(s, "user_id", uid), "sec_user_id", sec_uid)
}
fn param_of(s: &str, key: &str) -> Option<String> {
    let needle = format!("{key}="); let b = s.as_bytes(); let mut from = 0;
    while let Some(rel) = s[from..].find(&needle) {
        let i = from + rel;
        if i == 0 || b[i - 1] == b'?' || b[i - 1] == b'&' {
            let after = &s[i + needle.len()..];
            return Some(after[..after.find('&').unwrap_or(after.len())].to_string());
        }
        from = i + needle.len();
    }
    None
}
pub fn template_summary(tpl: &UnfollowTemplate) -> Value {
    json!({
        "method": tpl.method,
        "type": param_of(&tpl.post_data, "type").or_else(|| param_of(&tpl.url, "type")),
        "byUserId": param_of(&tpl.post_data, "user_id").is_some() || param_of(&tpl.url, "user_id").is_some(),
        "bySecUid": param_of(&tpl.post_data, "sec_user_id").is_some() || param_of(&tpl.url, "sec_user_id").is_some(),
        "capturedAt": tpl.captured_at,
    })
}
fn replace_param(s: &str, key: &str, value: &str) -> String {
    if value.is_empty() { return s.to_string(); }
    let encoded = urlencode(value); let needle = format!("{key}="); let mut out = String::with_capacity(s.len() + 32); let mut rest = s;
    while let Some(i) = rest.find(&needle) {
        let boundary_ok = i == 0 || rest.as_bytes()[i - 1] == b'?' || rest.as_bytes()[i - 1] == b'&'; out.push_str(&rest[..i]); out.push_str(&needle);
        if boundary_ok {
            out.push_str(&encoded); let after = &rest[i + needle.len()..]; rest = &after[after.find('&').unwrap_or(after.len())..];
        } else { rest = &rest[i + needle.len()..]; }
    }
    out.push_str(rest); out
}
pub fn do_unfollow(page: &Page, tpl: &UnfollowTemplate, uid: &str, sec_uid: &str) -> Result<Value, String> {
    let url = replace_ids(&tpl.url, uid, sec_uid); let body = if tpl.post_data.is_empty() { String::new() } else { replace_ids(&tpl.post_data, uid, sec_uid) };
    let init = if body.is_empty() {
        format!("{{ method: {}, credentials: 'include' }}", js_str(&tpl.method))
    } else {
        format!("{{ method: {}, credentials: 'include', headers: {{ 'content-type': 'application/x-www-form-urlencoded' }}, body: {} }}",
            js_str(&tpl.method), js_str(&body))
    }; page.evaluate(&format!(r#"(async () => {{
  const resp = await fetch({url}, {init});
  const text = await resp.text(); let j; try {{ j = JSON.parse(text); }} catch (e) {{ return {{ blocked: true, len: text.length }}; }}
  return j;
}})()"#, url = js_str(&url), init = init))
}
#[cfg(test)]
mod tests {
    use super::*;
    const SAMPLE_BODY: &str = "type=0&user_id=1234567890123";
    const SAMPLE_URL: &str = "https://www.douyin.com/aweme/v1/web/commit/follow/user/?device_platform=webapp&pc_client_type=1&type=0&msToken=abc123&a_bogus=xyz";
    #[test]
    fn replace_and_keep_params() {
        assert_eq!(replace_ids(SAMPLE_BODY, "999", "SEC"), "type=0&user_id=999"); let got = replace_param(SAMPLE_URL, "type", "9");
        assert!(got.contains("pc_client_type=1") && got.contains("&type=9")); let got = replace_param(SAMPLE_URL, "type", "1");
        assert!(got.contains("msToken=abc123") && got.contains("a_bogus=xyz") && got.contains("device_platform=webapp"));
        assert_eq!(replace_ids("sec_user_id=OLD&user_id=111&x=1", "222", "NEW"), "sec_user_id=NEW&user_id=222&x=1");
        assert_eq!(replace_ids(SAMPLE_BODY, "", ""), SAMPLE_BODY);
    }
    #[test]
    fn param_of_respects_boundary() {
        assert_eq!(param_of(SAMPLE_BODY, "type").as_deref(), Some("0")); assert_eq!(param_of(SAMPLE_BODY, "user_id").as_deref(), Some("1234567890123"));
        assert_eq!(param_of(SAMPLE_URL, "type").as_deref(), Some("0")); assert_eq!(param_of(SAMPLE_BODY, "nope"), None);
    }
    #[test]
    fn summary_reflects_captured_request() {
        let tpl = UnfollowTemplate { method: "POST".into(), url: SAMPLE_URL.into(), post_data: SAMPLE_BODY.into(), captured_at: 0 }; let s = template_summary(&tpl);
        assert_eq!(s["method"], "POST"); assert_eq!(s["type"], "0"); assert_eq!(s["byUserId"], true); assert_eq!(s["bySecUid"], false);
    }
}
