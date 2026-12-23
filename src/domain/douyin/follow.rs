//! 关注列表请求闸门：已缓存的 offset 用本地占位数据直接应答（不消耗抖音额度）；
//! 真实分页按固定间隔一页页放行；页面超时重试同一页时用已取到的响应体本地应答，不重复请求抖音。
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use serde_json::{json, Value};
use crate::base::util::{lock, rnd_u32};
use crate::infra::cdp::{url_offset, Page};
use super::{FollowAccount, FOLLOWING_API};

/// 打开关注页前交给会话的「断点种子」：已有缓存账号 + 接口报告的总数
pub struct JumpSeed {
    pub accounts: Vec<FollowAccount>,
    pub total: i64,
}
struct GateState {
    pending: Mutex<Vec<(String, i64)>>,
    bodies: Mutex<HashMap<i64, String>>,
    in_flight: Mutex<HashSet<i64>>,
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
const TINY_IMG: &str = "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
const JUMP_STEP: i64 = 200;
/// 补进度阶段返回给页面的占位响应：每页只放 1 条占位条目，offset 一次推进最多 200，
/// 最后一页精确落在已有缓存条数 n 上。页面 DOM 不会因几千条缓存而膨胀。
pub fn craft_jump_page(total: i64, off: i64, n: i64) -> String {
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
        let state = Arc::new(GateState {
            pending: Mutex::new(Vec::new()), bodies: Mutex::new(HashMap::new()), in_flight: Mutex::new(HashSet::new()),
        });
        let (q, st, hd, rc, sd, pg) = (Arc::clone(&queue), Arc::clone(&stop), Arc::clone(&hold), Arc::clone(&reached), Arc::clone(&state), page.clone());
        let n = accounts.len() as i64;
        drop(accounts);
        thread::spawn(move || {
            let mut next_release = Instant::now() + Duration::from_millis(800);
            let mut last_req = Instant::now();
            let mut last_scroll = Instant::now() - Duration::from_secs(5);
            while !st.load(Ordering::SeqCst) {
                let items: Vec<(String, String)> = { let mut g = lock(&q); std::mem::take(&mut *g) };
                for (id, url) in items {
                    last_req = Instant::now();
                    let off = url_offset(&url).unwrap_or(-1);
                    if off >= 0 && off < n {
                        if pg.fulfill_request(&id, &craft_jump_page(total, off, n)) { continue; }
                    }
                    if !rc.load(Ordering::SeqCst) { rc.store(true, Ordering::SeqCst); }
                    let cached = if off >= 0 { lock(&sd.bodies).get(&off).cloned() } else { None };
                    if let Some(b) = cached { if pg.fulfill_request(&id, &with_marker(&b)) { continue; } }
                    lock(&sd.pending).push((id, off));
                }
                let held = hd.load(Ordering::SeqCst);
                if !held && Instant::now() >= next_release {
                    let pick = {
                        let mut pend = lock(&sd.pending);
                        let mut infl = lock(&sd.in_flight);
                        let pos = pend.iter().position(|(_, off)| *off < 0 || !infl.contains(off));
                        pos.map(|i| { let (id, off) = pend.remove(i); if off >= 0 { infl.insert(off); } id })
                    };
                    if let Some(id) = pick {
                        if pg.continue_request(&id) { next_release = Instant::now() + Duration::from_millis(rnd_u32(pace_ms.0, pace_ms.1) as u64); }
                    }
                }
                let real_phase = rc.load(Ordering::SeqCst);
                let (wait_idle, wait_scroll) = if real_phase { (Duration::from_millis(3500), Duration::from_millis(2500)) } else { (Duration::from_millis(250), Duration::from_millis(200)) };
                if !held && lock(&sd.pending).is_empty() && last_req.elapsed() > wait_idle && last_scroll.elapsed() > wait_scroll {
                    scroll_follow_sidebar_js(&pg);
                    last_scroll = Instant::now();
                }
                thread::sleep(Duration::from_millis(25));
            }
            let ids: Vec<String> = { let mut p = lock(&sd.pending); p.drain(..).map(|(id, _)| id).collect() };
            for id in ids { pg.continue_request(&id); }
            pg.stop_intercept();
        });
        FollowGate { stop, hold, reached, state, page: page.clone() }
    }
    /// 暂停 / 恢复放行真实分页
    pub fn set_hold(&self, hold: bool) { self.hold.store(hold, Ordering::SeqCst); }
    /// 真实分页的响应体到达后登记：同一 offset 的重复请求直接用本地缓存应答，不再重复发往抖音
    pub fn put_body(&self, off: i64, body: &str) {
        if off < 0 { return; }
        lock(&self.state.bodies).insert(off, body.to_string());
        lock(&self.state.in_flight).remove(&off);
        let ids: Vec<String> = {
            let mut pend = lock(&self.state.pending);
            let (hit, rest): (Vec<_>, Vec<_>) = pend.drain(..).partition(|(_, o)| *o == off);
            *pend = rest;
            hit.into_iter().map(|(id, _)| id).collect()
        };
        let marked = with_marker(body);
        for id in ids { self.page.fulfill_request(&id, &marked); }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jump_page_steps_and_lands_on_cache_count() {
        let v: Value = serde_json::from_str(&craft_jump_page(9780, 0, 6023)).unwrap();
        assert_eq!(v["followings"].as_array().unwrap().len(), 1);
        assert_eq!(v["offset"], 200);
        assert_eq!(v["__local_jump"], 1);
        let v: Value = serde_json::from_str(&craft_jump_page(9780, 6000, 6023)).unwrap();
        assert_eq!(v["offset"], 6023);
        let v: Value = serde_json::from_str(&craft_jump_page(100, 20, 100)).unwrap();
        assert_eq!(v["offset"], 100);
        assert_eq!(v["total"], 100);
    }
    #[test]
    fn marker_is_appended_before_closing_brace() {
        let m = with_marker("{\"a\":1}");
        assert!(m.ends_with(",\"__local_jump\":1}"));
        assert_eq!(with_marker("not-json"), "not-json");
    }
}
