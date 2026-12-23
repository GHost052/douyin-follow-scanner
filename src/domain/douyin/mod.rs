//! 抖音会话：打开浏览器、关注列表抓取（闸门 + 断点跳转）、作品时间查询。
//! 依赖基础层（配置 / 工具）与基础设施层（CDP）；不感知应用状态与 HTTP。
pub mod follow;
pub mod unfollow;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use serde_json::Value;
use crate::base::config::Config;
use crate::base::util::{js_str, lock, url_decode};
use crate::infra::cdp::{Browser, Page};
pub use follow::JumpSeed;
use follow::FollowGate;

pub use unfollow::{capture_unfollow, do_unfollow, load_template, save_template};

const FOLLOW_PAGE: &str = "https://www.douyin.com/follow";
pub(crate) const FOLLOWING_API: &str = "/aweme/v1/web/user/following/list/";
const AWEME_QUERY: &str = "/aweme/v1/web/aweme/post/?device_platform=webapp&aid=6383&channel=channel_pc_web&sec_user_id=";
const AWEME_TAIL: &str = "&max_cursor=0&locate_query=false&show_live_replay_strategy=1&count=18\
&publish_video_strategy_type=2&pc_client_type=1&version_code=170400&version_name=17.4.0\
&cookie_enabled=true&screen_width=1366&screen_height=768&browser_language=zh-CN\
&browser_platform=Win32&browser_name=Edge&browser_online=true&engine_name=Blink\
&os_name=Windows&os_version=10&platform=PC";
pub(crate) const FOLLOW_COMMIT_HINT: &str = "/commit/follow/";

pub struct Session {
    pub browser: Browser,
    pub page: Page,
    pub self_sec_uid: String,
    pub follow_sink: Arc<Mutex<Vec<(String, i64)>>>,
    pub gate: Option<FollowGate>,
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
pub fn open_session<F: Fn(&str, &str)>(cfg: &Config, headless: bool, log: F, wait_login: Duration, jump: Option<JumpSeed>) -> Result<Session, String> {
    let profile = cfg.out_dir.join("profile").to_string_lossy().to_string(); let mut browser = Browser::launch(&cfg.channel, None, headless, &profile)?;
    log(&format!("浏览器已就绪（{}）", browser.version), ""); let page = browser.new_page()?;
    let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None)); {
        let cap = Arc::clone(&captured); browser.watch_requests(&page, move |url| {
            if url.contains(FOLLOWING_API) {
                let mut c = lock(&cap);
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
    while Instant::now() < deadline && lock(&captured).is_none() && lock(&follow_sink).is_empty() { thread::sleep(Duration::from_millis(300)); }
    let url = lock(&captured).clone();
    if url.is_none() && lock(&follow_sink).is_empty() {
        browser.close();
        return Err("未捕获到关注列表请求，请稍后重试".into());
    }
    let mut self_sec_uid = String::new();
    if let Some(url) = &url {
        for pair in url.split('?').nth(1).unwrap_or("").split('&') {
            if let Some((k, v)) = pair.split_once('=') { if k == "sec_user_id" { self_sec_uid = url_decode(v); } }
        }
    }
    Ok(Session { browser, page, self_sec_uid, follow_sink, gate })
}
impl Session {
    /// 取出已完成的 following/list 响应并读取响应体（在主线程调用）；
    /// with_bodies=false 时只清空队列（补进度阶段的响应全是本地伪造的，不必逐个取响应体）
    pub fn drain_follow_pages(&self, sink: &Arc<Mutex<Vec<(String, i64)>>>, with_bodies: bool) -> Vec<(i64, String)> {
        let items: Vec<(String, i64)> = { let mut g = lock(sink); std::mem::take(&mut *g) };
        if !with_bodies { return Vec::new(); }
        let mut out = Vec::new();
        for (rid, status) in items {
            if status == 200 {
                if let Ok(body) = self.page.response_body(&rid) { out.push((status, body)); }
            } else { out.push((status, String::new())); }
        }
        out
    }
    pub fn scroll_follow_sidebar(&self) -> Value { follow::scroll_follow_sidebar_js(&self.page) }
    /// 暂停/恢复放行关注列表的真实请求（暂停扫描或等待重试时用，避免空耗额度）
    pub fn hold_gate(&self, hold: bool) { if let Some(g) = &self.gate { g.set_hold(hold); } }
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
