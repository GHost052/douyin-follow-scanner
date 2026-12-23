//! 取关：录制/保存请求模板，把模板里的账号参数替换成目标账号后执行。
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use serde_json::{json, Value};
use crate::base::config::Config;
use crate::base::util::{js_str, lock, now_sec, url_encode};
use crate::infra::cdp::{Browser, Page};
use super::FOLLOW_COMMIT_HINT;

#[derive(Clone, Debug)]
pub struct UnfollowTemplate {
    pub method: String,
    pub url: String,
    pub post_data: String,
    pub captured_at: i64,
}
pub fn template_path(out_dir: &std::path::Path) -> std::path::PathBuf { out_dir.join("unfollow_template.json") }
/// 模板 URL 归属校验：只接受抖音域名下的取关提交接口，防止本机模板被改写后把带 cookie 的请求发往外部站点
pub fn is_allowed_template_url(url: &str) -> bool {
    url.starts_with("https://www.douyin.com/") && url.contains(FOLLOW_COMMIT_HINT)
}
pub fn load_template(out_dir: &std::path::Path) -> Option<UnfollowTemplate> {
    let text = std::fs::read_to_string(template_path(out_dir)).ok()?; let v: Value = serde_json::from_str(&text).ok()?;
    let url = v.get("url").and_then(Value::as_str)?.to_string();
    if !is_allowed_template_url(&url) { return None; }
    Some(UnfollowTemplate {
        method: v.get("method").and_then(Value::as_str).unwrap_or("GET").to_string(),
        url,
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
            if is_allowed_template_url(&url) {
                let mut c = lock(&cap);
                if c.is_none() { *c = Some((method, url, post)); }
            }
        });
    }
    log("已打开一个账号主页。请在弹出的浏览器里手动点击「已关注」→「取消关注」，程序会自动记录这次请求。", "warn"); log("（录制只会记录请求格式，不会用于其它账号；录完会自动关闭浏览器）", "");
    page.goto(&format!("https://www.douyin.com/user/{sample_sec}")); let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && lock(&captured).is_none() { thread::sleep(Duration::from_millis(500)); }
    let got = lock(&captured).clone(); browser.close();
    match got {
        Some((method, url, post_data)) => {
            log(&format!("已录制取关请求（{method}）"), "ok"); Ok(UnfollowTemplate { method, url, post_data, captured_at: now_sec() })
        }
        None => Err("未捕获到取关请求。请在打开的页面里点一次「已关注」→「取消关注」后重试。".into()),
    }
}
fn replace_ids(s: &str, uid: &str, sec_uid: &str) -> String {
    replace_param(&replace_param(s, "user_id", uid), "sec_user_id", sec_uid)
}
pub fn param_of(s: &str, key: &str) -> Option<String> {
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
    let encoded = url_encode(value); let needle = format!("{key}="); let mut out = String::with_capacity(s.len() + 32); let mut rest = s;
    while let Some(i) = rest.find(&needle) {
        let boundary_ok = i == 0 || rest.as_bytes()[i - 1] == b'?' || rest.as_bytes()[i - 1] == b'&'; out.push_str(&rest[..i]); out.push_str(&needle);
        if boundary_ok {
            out.push_str(&encoded); let after = &rest[i + needle.len()..]; rest = &after[after.find('&').unwrap_or(after.len())..];
        } else { rest = &rest[i + needle.len()..]; }
    }
    out.push_str(rest); out
}
/// 执行前校验：模板里带哪个账号参数，目标就必须有对应值，否则会把录制时的示例账号原样发出去
pub fn validate_target(tpl: &UnfollowTemplate, uid: &str, sec_uid: &str) -> Result<(), String> {
    if sec_uid.is_empty() { return Err("缺少 secUid，已跳过（避免误用模板里的示例账号）".into()); }
    let uses_uid = param_of(&tpl.url, "user_id").is_some() || param_of(&tpl.post_data, "user_id").is_some();
    if uses_uid && uid.is_empty() { return Err("缺少 uid，已跳过（避免误用模板里的示例账号）".into()); }
    Ok(())
}
pub fn do_unfollow(page: &Page, tpl: &UnfollowTemplate, uid: &str, sec_uid: &str) -> Result<Value, String> {
    validate_target(tpl, uid, sec_uid)?;
    if !is_allowed_template_url(&tpl.url) { return Err("模板地址不是抖音取关接口，已拒绝执行（请重新录制）".into()); }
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
    #[test]
    fn load_template_rejects_foreign_url() {
        let dir = std::env::temp_dir().join(format!("dyc_tpl_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
        // 外部站点的 URL：即使含 /commit/follow/ 也必须拒绝
        for bad in ["https://evil.example/commit/follow/user/", "http://www.douyin.com/aweme/v1/web/commit/follow/user/", "https://www.douyin.com/aweme/v1/web/other/"] {
            std::fs::write(template_path(&dir), json!({ "method": "POST", "url": bad, "postData": SAMPLE_BODY }).to_string()).unwrap();
            assert!(load_template(&dir).is_none(), "应拒绝: {bad}");
        }
        // 合法模板可正常加载
        std::fs::write(template_path(&dir), json!({ "method": "POST", "url": SAMPLE_URL, "postData": SAMPLE_BODY }).to_string()).unwrap();
        let tpl = load_template(&dir).expect("合法模板应能加载");
        assert_eq!(tpl.method, "POST"); assert_eq!(tpl.url, SAMPLE_URL);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn validate_target_rejects_missing_ids() {
        let tpl = UnfollowTemplate { method: "POST".into(), url: SAMPLE_URL.into(), post_data: SAMPLE_BODY.into(), captured_at: 0 };
        assert!(validate_target(&tpl, "123", "SEC").is_ok());
        assert!(validate_target(&tpl, "123", "").is_err());
        assert!(validate_target(&tpl, "", "SEC").is_err());
        let sec_only = UnfollowTemplate { method: "POST".into(), url: "https://x/?sec_user_id=OLD".into(), post_data: "".into(), captured_at: 0 };
        assert!(validate_target(&sec_only, "", "SEC").is_ok());
        assert!(validate_target(&sec_only, "", "").is_err());
    }
}
