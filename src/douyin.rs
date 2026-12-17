//! 抖音接口封装：打开会话、拉关注列表、查最新作品时间、录制/重放取关请求。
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
    qs: Vec<(String, String)>,
}
pub struct FollowAccount {
    pub sec: String,
    pub uid: String,
    pub nick: String,
    pub aweme_count: i64,
    pub avatar: String,
}
pub struct ListPage {
    pub blocked: bool,
    pub block_detail: String,
    pub error: Option<String>,
    pub sc: i64,
    pub has_more: bool,
    pub total: i64,
    pub list: Vec<FollowAccount>,
}
pub struct Latest {
    pub blocked: bool,
    pub error: Option<String>,
    pub sc: i64,
    pub count: i64,
    pub newest: Option<i64>,
}
fn js_str(s: &str) -> String { serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()) }
pub fn open_session<F: Fn(&str, &str)>(cfg: &Config, headless: bool, log: F, wait_login: Duration) -> Result<Session, String> {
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
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline && captured.lock().unwrap().is_none() { thread::sleep(Duration::from_millis(500)); }
    let url = captured.lock().unwrap().clone(); let Some(url) = url else {
        browser.close();
        return Err("未捕获到关注列表请求，请稍后重试".into());
    }; let mut qs = Vec::new(); let mut self_sec_uid = String::new();
    for pair in url.split('?').nth(1).unwrap_or("").split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let val = urldecode(v);
            if k == "sec_user_id" { self_sec_uid = val.clone(); }
            qs.push((k.to_string(), val));
        }
    }
    Ok(Session { browser, page, self_sec_uid, qs })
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
impl Session {
    pub fn list_page(&self, offset: i64) -> ListPage {
        let mut parts: Vec<String> = self.qs.iter().filter(|(k, _)| k != "a_bogus")
            .map(|(k, v)| format!("{}={}", k, urlencode(v))).collect();
        parts.retain(|p| !["count=", "offset=", "max_time=", "min_time=", "is_top="].iter().any(|x| p.starts_with(x))); parts.push("count=20".into());
        parts.push(format!("offset={offset}")); parts.push("max_time=0".into()); parts.push("min_time=0".into()); parts.push("is_top=0".into());
        let url = format!("{FOLLOWING_API}?{}", parts.join("&")); let expr = format!(r#"(async () => {{
  let resp, text;
  try {{ resp = await fetch({url}, {{ credentials: 'include', signal: AbortSignal.timeout(20000) }}); text = await resp.text(); }}
  catch (e) {{ return {{ blocked: true, len: 0, status: 0, text: '请求超时/异常: ' + String(e).slice(0, 60) }}; }}
  let j; try {{ j = JSON.parse(text); }} catch (e) {{ return {{ blocked: true, len: text.length, status: resp.status, text: text.replace(/\s+/g, ' ').slice(0, 100) }}; }}
  return {{ sc: j.status_code, has_more: j.has_more, total: j.total,
    list: (j.followings || []).map(x => ({{ sec: x.sec_uid, uid: String(x.uid || ''), nick: x.nickname,
      aweme_count: x.aweme_count,
      avatar: (x.avatar_thumb && x.avatar_thumb.url_list && x.avatar_thumb.url_list[0]) || '' }})) }};
}})()"#, url = js_str(&url));
        let empty = |err: Option<String>, blocked: bool| ListPage { blocked, block_detail: String::new(), error: err, sc: 0, has_more: false, total: 0, list: vec![] };
        match self.page.evaluate(&expr) {
            Err(e) => {
                let w = self.page.eval_quick("location.href + ' ｜ ' + document.title");
                empty(Some(if w.is_empty() { e } else { format!("{e}（当前页面：{w}）") }), false)
            }
            Ok(Value::Null) => empty(Some("空响应".into()), false),
            Ok(v) => {
                if v.get("blocked").and_then(Value::as_bool).unwrap_or(false) {
                    let status = v.get("status").and_then(Value::as_i64).unwrap_or(0);
                    let text = v.get("text").and_then(Value::as_str).unwrap_or("");
                    return ListPage { blocked: true, block_detail: format!("HTTP {status}｜{text}"), ..empty(None, true) };
                }
                ListPage {
                    blocked: false, block_detail: String::new(), error: None,
                    sc: v.get("sc").and_then(Value::as_i64).unwrap_or(0),
                    has_more: v.get("has_more").and_then(Value::as_bool).unwrap_or(false),
                    total: v.get("total").and_then(Value::as_i64).unwrap_or(0),
                    list: v.get("list").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().map(|x| FollowAccount {
                        sec: x.get("sec").and_then(Value::as_str).unwrap_or("").to_string(),
                        uid: x.get("uid").and_then(Value::as_str).unwrap_or("").to_string(),
                        nick: x.get("nick").and_then(Value::as_str).unwrap_or("").to_string(),
                        aweme_count: x.get("aweme_count").and_then(Value::as_i64).unwrap_or(0),
                        avatar: x.get("avatar").and_then(Value::as_str).unwrap_or("").to_string(),
                    }).filter(|a| !a.sec.is_empty()).collect(),
                }
            }
        }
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
    let mut session = open_session(cfg, false, log, timeout)?; let sec = session.self_sec_uid.clone(); session.close(); Ok(sec)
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
