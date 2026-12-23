//! 扫描引擎：拉关注列表（缓存 + 断点续传）→ 逐个查最新作品时间 → 生成报告。
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use serde_json::{json, Value};
use crate::base::util::{day_str, lock, now_sec, rnd_u32};
use crate::domain::douyin::{self, FollowAccount, JumpSeed, Session};
use crate::app::report;
use crate::app::state::AppState;

fn wait_pause(state: &Arc<AppState>) -> bool {
    if !state.paused.load(Ordering::SeqCst) { return !state.is_stopped(); }
    state.update(|p| {
        p.status = "paused".into(); p.wait_text = "已暂停，点击「继续」恢复扫描".into();
    });
    while state.paused.load(Ordering::SeqCst) && !state.is_stopped() { thread::sleep(Duration::from_millis(300)); }
    if !state.is_stopped() {
        state.update(|p| { p.status = "running".into(); p.wait_text.clear(); });
    }
    !state.is_stopped()
}
/// 等待指定秒数（带倒计时文案）。等待期间同样响应「停止」与「暂停」：
/// 暂停时不扣倒计时，恢复后继续剩余秒数。
fn wait_secs(state: &Arc<AppState>, total: u64, text: Option<&dyn Fn(u64) -> String>) -> bool {
    let mut left = total;
    while left > 0 {
        if state.is_stopped() { return false; }
        if state.paused.load(Ordering::SeqCst) {
            if !wait_pause(state) { return false; }
            continue;
        }
        if let Some(f) = text {
            let t = f(left); state.update(|p| p.wait_text = t);
        }
        for _ in 0..4 {
            if state.is_stopped() { return false; }
            if state.paused.load(Ordering::SeqCst) { break; }
            thread::sleep(Duration::from_millis(250));
        }
        if state.paused.load(Ordering::SeqCst) { continue; }
        left -= 1;
    }
    !state.is_stopped()
}
fn fmt_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 { format!("{h}时{m}分") } else if m > 0 { format!("{m}分{s}秒") } else { format!("{s}秒") }
}
fn list_file(out: &PathBuf) -> PathBuf { out.join("following_all.json") }
fn meta_file(out: &PathBuf) -> PathBuf { out.join("following_meta.json") }
struct Cached {
    accounts: Vec<FollowAccount>,
    offset: i64,
    total: i64,
    done: bool,
    skip_fetch: bool,
    full_read: bool,
    age: i64,
}
fn load_cache(state: &Arc<AppState>) -> Cached {
    let mut out = Cached { accounts: Vec::new(), offset: 0, total: 0, done: false, skip_fetch: false, full_read: false, age: 0 }; let out_dir = state.cfg().out_dir;
    let (Ok(list_text), Ok(meta_text)) = (
        std::fs::read_to_string(list_file(&out_dir)),
        std::fs::read_to_string(meta_file(&out_dir)),
    ) else {
        return out;
    }; let (Ok(list), Ok(meta)) = (
        serde_json::from_str::<Vec<Value>>(&list_text),
        serde_json::from_str::<Value>(&meta_text),
    ) else {
        return out;
    }; out.accounts = list.into_iter().map(|x| FollowAccount {
        sec: x.get("sec").and_then(Value::as_str).unwrap_or("").to_string(),
        uid: x.get("uid").and_then(Value::as_str).unwrap_or("").to_string(),
        nick: x.get("nick").and_then(Value::as_str).unwrap_or("").to_string(),
        aweme_count: x.get("aweme_count").and_then(Value::as_i64).unwrap_or(0),
        avatar: x.get("avatar").and_then(Value::as_str).unwrap_or("").to_string(),
    }).filter(|a| !a.sec.is_empty()).collect(); let age = now_sec() - meta.get("updatedAt").and_then(Value::as_i64).unwrap_or(0);
    let done = meta.get("done").and_then(Value::as_bool).unwrap_or(false); out.total = meta.get("total").and_then(Value::as_i64).unwrap_or(0); out.done = done; out.age = age;
    if done && age < 86400 {
        out.skip_fetch = true;
    } else if !done && age < 12 * 3600 {
        out.offset = meta.get("offset").and_then(Value::as_i64).unwrap_or(0);
    } else {
        out.accounts.clear(); out.offset = 0; out.full_read = true;
    }
    out
}
/// 打开关注页前给会话的断点种子：已有缓存时页面直接跳到已缓存的进度（前面的分页用本地数据应答，不消耗抖音额度）
pub fn jump_seed(state: &Arc<AppState>) -> Option<JumpSeed> {
    let c = load_cache(state);
    if c.skip_fetch { return None; }
    let total = c.total.max(c.accounts.len() as i64);
    Some(JumpSeed { accounts: c.accounts, total })
}
fn save_cache(state: &Arc<AppState>, accounts: &[FollowAccount], offset: i64, total: i64, done: bool) {
    let list: Vec<Value> = accounts.iter()
        .map(|a| json!({ "sec": a.sec, "uid": a.uid, "nick": a.nick, "aweme_count": a.aweme_count, "avatar": a.avatar }))
        .collect();
    let out = state.cfg().out_dir; let _ = std::fs::write(list_file(&out), serde_json::to_string(&list).unwrap_or_default());
    let meta = json!({ "offset": offset, "total": total, "done": done, "updatedAt": now_sec(), "count": accounts.len() });
    let _ = std::fs::write(meta_file(&out), serde_json::to_string(&meta).unwrap_or_default());
}
struct ListFetch {
    accounts: Vec<FollowAccount>,
    complete: bool,
    full_read: bool,
}
fn is_local_jump(body: &str) -> bool { body.contains("\"__local_jump\":1") }
fn parse_follow_page(body: &str) -> Result<(Vec<FollowAccount>, bool, i64, i64), String> {
    let v: Value = serde_json::from_str(body).map_err(|_| format!("响应不是 JSON：{}", body.chars().take(80).collect::<String>()))?;
    let sc = v.get("status_code").and_then(Value::as_i64).unwrap_or(0);
    if sc != 0 { return Err(format!("接口码 {sc}")); }
    let arr = v.get("followings").and_then(Value::as_array).ok_or_else(|| "接口未返回 followings（可能被限流）".to_string())?;
    let list: Vec<FollowAccount> = arr.iter().cloned().map(|x| {
        let uid = x.get("uid").and_then(Value::as_str).map(str::to_string)
            .or_else(|| x.get("uid").and_then(Value::as_i64).map(|n| n.to_string())).unwrap_or_default();
        FollowAccount {
            sec: x.get("sec_uid").and_then(Value::as_str).unwrap_or("").to_string(),
            uid,
            nick: x.get("nickname").and_then(Value::as_str).unwrap_or("").to_string(),
            aweme_count: x.get("aweme_count").and_then(Value::as_i64).unwrap_or(0),
            avatar: x.get("avatar_thumb").and_then(|a| a.get("url_list")).and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str).unwrap_or("").to_string(),
        }
    }).filter(|a| !a.sec.is_empty()).collect();
    Ok((list, v.get("has_more").and_then(Value::as_bool).unwrap_or(false), v.get("total").and_then(Value::as_i64).unwrap_or(0), v.get("offset").and_then(Value::as_i64).unwrap_or(0)))
}
/// 从 sink 里找一页「真实的」正常响应（跳过本地伪造的跳转分页），找到就返回 true；异常响应会被丢掉
fn peek_valid_real(session: &Session, sink: &Arc<Mutex<Vec<(String, i64)>>>) -> bool {
    loop {
        let rid = { let g = lock(sink); g.iter().find(|(_, st)| *st == 200).map(|(r, _)| r.clone()) };
        let Some(rid) = rid else { return false };
        let body = session.page.response_body(&rid).unwrap_or_default();
        { let mut g = lock(sink); g.retain(|(r, _)| r != &rid); }
        if is_local_jump(&body) { continue; }
        if parse_follow_page(&body).is_ok() { return true; }
    }
}
/// 检测到滑块/安全验证：切到可见浏览器窗口让用户手动完成，完成后继续用该会话拉列表。
fn enter_verify_mode(state: &Arc<AppState>, session: &mut Session, sink: &mut Arc<Mutex<Vec<(String, i64)>>>, accounts: &[FollowAccount], total: i64) -> bool {
    state.log("检测到抖音滑块/安全验证，正在打开可见浏览器窗口，请在弹出的窗口中完成验证…", "warn");
    state.notify("warn", "需要手动完成抖音验证：请在弹出的浏览器窗口中完成滑块验证，完成后点「我已完成验证，继续」");
    state.update(|p| { p.status = "verify".into(); p.wait_text = "需要手动完成抖音验证：请在弹出的浏览器窗口中完成滑块/安全验证，完成后点「我已完成验证，继续」".into(); });
    state.verify_done.store(false, Ordering::SeqCst);
    session.browser.close();
    let seed = Some(JumpSeed { accounts: accounts.to_vec(), total });
    match douyin::open_session(&state.cfg(), false, |m, l| state.log(m, l), Duration::from_secs(180), seed) {
        Ok(ns) => { *session = ns; *sink = Arc::clone(&session.follow_sink); }
        Err(e) => { state.log(&format!("打开验证窗口失败：{e}"), "err"); return false; }
    }
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        if state.is_stopped() { return false; }
        if peek_valid_real(session, sink) {
            state.update(|p| { p.status = "running".into(); p.wait_text.clear(); });
            state.log("验证已通过，继续拉取关注列表", "ok");
            return true;
        }
        if state.verify_done.swap(false, Ordering::SeqCst) {
            session.scroll_follow_sidebar();
            state.log("已收到确认，等待验证结果…（若仍在验证，请再完成验证后点一次）", "");
        }
        if !session.browser.is_alive() {
            state.log("验证窗口已关闭，改用无头浏览器继续…", "warn");
            let seed = Some(JumpSeed { accounts: accounts.to_vec(), total });
            match douyin::open_session(&state.cfg(), true, |m, l| state.log(m, l), Duration::from_secs(30), seed) {
                Ok(ns) => { *session = ns; *sink = Arc::clone(&session.follow_sink); state.update(|p| { p.status = "running".into(); p.wait_text.clear(); }); return true; }
                Err(e) => { state.log(&format!("重新打开浏览器失败：{e}"), "err"); return false; }
            }
        }
        if Instant::now() > deadline { state.log("等待验证超时（10 分钟），扫描停止", "err"); return false; }
        thread::sleep(Duration::from_millis(300));
    }
}
/// 关掉当前浏览器并重新打开关注页（用当前已有账号做断点种子，直接跳回进度）
fn reopen_session(state: &Arc<AppState>, session: &mut Session, sink: &mut Arc<Mutex<Vec<(String, i64)>>>, accounts: &[FollowAccount], total: i64, why: &str) -> bool {
    state.log(why, "warn");
    session.browser.close();
    let seed = Some(JumpSeed { accounts: accounts.to_vec(), total });
    match douyin::open_session(&state.cfg(), true, |m, l| state.log(m, l), Duration::from_secs(30), seed) {
        Ok(ns) => { *session = ns; *sink = Arc::clone(&session.follow_sink); true }
        Err(e) => { state.log(&format!("重新打开浏览器失败：{e}"), "err"); false }
    }
}
fn fetch_following_list(state: &Arc<AppState>, session: &mut Session) -> Result<ListFetch, String> {
    let mut cache = load_cache(state); let mut accounts = std::mem::take(&mut cache.accounts);
    if cache.skip_fetch {
        state.log(&format!("使用缓存的关注列表：{} 个", accounts.len()), "");
        return Ok(ListFetch { accounts, complete: true, full_read: false });
    }
    if cache.full_read { state.log(&format!("距上次读取关注列表已 {} 小时，重新完整读取", cache.age.max(0) / 3600), ""); }
    else if cache.offset > 0 && !accounts.is_empty() { state.log(&format!("从上次中断处继续读取关注列表：已有 {} 个，offset={}", accounts.len(), cache.offset), ""); }
    let mut total = cache.total; let mut done = false; let mut page_no = 0i64;
    let mut seen: HashSet<String> = accounts.iter().map(|a| a.sec.clone()).collect();
    let max_retry = state.cfg().retry_max.max(1);
    let mut sink = Arc::clone(&session.follow_sink);
    let (mut stopped_by_user, mut gave_up) = (false, false);
    let (mut bad_rounds, mut retry_attempt) = (0u32, 0u32);
    if accounts.is_empty() { state.log("开始拉取关注列表（关注页自己发带签名的请求，程序按固定节奏一页页放行）…", ""); }
    else { state.log(&format!("从上次中断处继续拉取关注列表（已有 {} 个，页面先在本地补回进度，再接着往后拉）…", accounts.len()), ""); }
    let mut idle_since = Instant::now();
    let mut jump_since = Instant::now();
    loop {
        if state.paused.load(Ordering::SeqCst) {
            session.hold_gate(true);
            let ok = wait_pause(state);
            session.hold_gate(false);
            if !ok { stopped_by_user = true; break; }
        } else if state.is_stopped() { stopped_by_user = true; break; }
        let items = session.drain_follow_pages(&sink, session.gate_reached());
        let mut progressed = false;
        for (status, body) in items {
            if is_local_jump(&body) { continue; }
            if status != 200 { state.log(&format!("关注列表请求返回 HTTP {status}"), "warn"); bad_rounds += 1; continue; }
            match parse_follow_page(&body) {
                Ok((list, has_more, t, next_off)) => {
                    if t > 0 { total = t; }
                    let n_items = list.len() as i64;
                    for a in list { if seen.insert(a.sec.clone()) { accounts.push(a); } }
                    if next_off > 0 && n_items > 0 { session.gate_put_body(next_off - n_items, &body); }
                    page_no += 1; progressed = true; bad_rounds = 0; retry_attempt = 0; idle_since = Instant::now();
                    state.update(|p| p.current_account = format!("获取关注列表中… {}/{}", accounts.len(), total));
                    if page_no % 5 == 0 { save_cache(state, &accounts, accounts.len() as i64, total, false); }
                    if page_no % 10 == 0 { state.log(&format!("已获取 {}/{}", accounts.len(), total), ""); }
                    if !has_more || (total > 0 && accounts.len() as i64 >= total) { done = true; }
                }
                Err(e) => { state.log(&format!("关注列表响应异常：{e}"), "warn"); bad_rounds += 1; }
            }
            if done { break; }
        }
        if done { break; }
        if bad_rounds > 0 {
            if session.verify_visible() {
                if !enter_verify_mode(state, session, &mut sink, &accounts, total) { stopped_by_user = true; break; }
                bad_rounds = 0; idle_since = Instant::now(); jump_since = Instant::now(); continue;
            }
            retry_attempt += 1;
            if retry_attempt > max_retry { gave_up = true; break; }
            let wait_s = state.cfg().retry_wait_sec;
            state.log(&format!("关注列表请求失败，第 {retry_attempt}/{max_retry} 次重试，等待 {} 分钟", wait_s / 60), "warn");
            state.update(|p| p.status = "waiting".into());
            session.hold_gate(true);
            let ok = wait_secs(state, wait_s, Some(&|s| format!("关注列表被限流，第 {retry_attempt}/{max_retry} 次重试｜{} 后自动重试", fmt_duration(s))));
            state.update(|p| { p.wait_text.clear(); p.status = "running".into(); });
            if !ok { stopped_by_user = true; break; }
            if !reopen_session(state, session, &mut sink, &accounts, total, "重新打开关注页，先在本地补回进度再继续…") { gave_up = true; break; }
            bad_rounds = 0; idle_since = Instant::now(); jump_since = Instant::now();
            continue;
        }
        if !progressed {
            if !session.gate_reached() {
                // 页面正在本地补回进度（不消耗抖音额度），5 分钟还没补完才重开
                idle_since = Instant::now();
                if jump_since.elapsed() > Duration::from_secs(300) {
                    if !reopen_session(state, session, &mut sink, &accounts, total, "补回进度超时，重新打开关注页…") { gave_up = true; break; }
                    jump_since = Instant::now(); idle_since = Instant::now(); continue;
                }
                thread::sleep(Duration::from_millis(120));
                continue;
            }
            // 首屏（还没拿到任何一页）给 90 秒宽限；之后 45 秒无新响应就重开
            if idle_since.elapsed() > Duration::from_secs(if page_no == 0 { 90 } else { 45 }) {
                if session.verify_visible() {
                    if !enter_verify_mode(state, session, &mut sink, &accounts, total) { stopped_by_user = true; break; }
                    idle_since = Instant::now(); jump_since = Instant::now(); continue;
                }
                if !reopen_session(state, session, &mut sink, &accounts, total, "45 秒没有收到新的关注列表响应，重新打开关注页…") { gave_up = true; break; }
                idle_since = Instant::now(); jump_since = Instant::now(); continue;
            }
            thread::sleep(Duration::from_millis(120));
        }
    }
    save_cache(state, &accounts, accounts.len() as i64, total, done);
    if gave_up { return Err(format!("关注列表拉取中断，已保存 {} 个（未完成）。建议稍后再点「开始扫描」，12 小时内会继续", accounts.len())); }
    if done {
        state.log(&format!("关注列表获取完成：累计 {} 个", accounts.len()), "");
        if total > 0 && accounts.len() as i64 != total {
            state.log(&format!("接口报告关注数 {}，实际取到 {} 个（超过 1 万时接口只返回前 1 万），本次以实际取到的列表为准", total, accounts.len()), "warn");
        } else { state.log(&format!("关注列表已读到底（{} 个）", accounts.len()), "ok"); }
    } else if stopped_by_user {
        state.log(&format!("已停止拉取关注列表：已保存 {} 个（未完成），下次会继续", accounts.len()), "warn");
    } else {
        state.log(&format!("关注列表读取中断：已保存 {} 个（未完成）", accounts.len()), "warn");
    }
    Ok(ListFetch { accounts, complete: done, full_read: true })
}

/// 风控学习：上次休息后被风控的账号数按 500 向下取整（最小 500），用于提前下一次主动休息
pub fn learn_rest_every(since_rest: u32) -> u32 { ((since_rest / 500) * 500).max(500) }
/// 已学习到风控间隔时取「学习值」与速度档最小间隔中更小的那个；未学习返回 0（按档位随机）
pub fn effective_rest_every(risk_every: u32, rest_min: u32) -> u32 {
    if risk_every > 0 { risk_every.min(rest_min) } else { 0 }
}
fn next_rest_every(cfg: &crate::base::config::Config) -> u32 {
    let eff = effective_rest_every(cfg.risk_every, cfg.rest_min);
    if eff > 0 { eff } else { rnd_u32(cfg.rest_min, cfg.rest_max) }
}
/// 批量标记 / 清除已取关：单个事务，出错回滚，避免半提交
fn bulk_unfollowed(db: &crate::infra::db::Db, secs: &[String], ts: Option<i64>) -> Result<(), String> {
    if secs.is_empty() { return Ok(()); }
    let (sql, head) = match ts {
        Some(ts) => ("UPDATE accounts SET unfollowed_at=? WHERE sec_uid IN (", vec![json!(ts)]),
        None => ("UPDATE accounts SET unfollowed_at=NULL WHERE sec_uid IN (", vec![]),
    };
    db.exec("BEGIN")?;
    let result = (|| -> Result<(), String> {
        for chunk in secs.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(","); let mut params = head.clone(); params.extend(chunk.iter().map(|s| json!(s)));
            db.execute(&format!("{sql}{ph})"), &params)?;
        }
        Ok(())
    })();
    match result {
        Ok(_) => db.exec("COMMIT"),
        Err(e) => { let _ = db.exec("ROLLBACK"); Err(e) }
    }
}
fn write_reports_for(state: &Arc<AppState>) {
    let cfg = state.cfg(); let rows = state.derive_rows();
    if let Err(e) = report::write_reports(&cfg.out_dir, &rows, cfg.stale_days) {
        state.log(&format!("写入报告失败：{e}"), "warn");
    }
}
pub fn run_scan(state: Arc<AppState>, mut session: Session) {
    state.update(|p| {
        p.status = "running".into(); p.phase = "获取关注列表".into(); p.started_at = Some(now_sec() * 1000);
    }); let fetched = match fetch_following_list(&state, &mut session) {
        Ok(a) => a,
        Err(e) => {
            state.log(&format!("获取关注列表失败：{e}"), "err"); state.notify("err", &format!("获取关注列表失败：{e}")); state.update(|p| p.status = "error".into()); return;
        }
    }; let accounts = fetched.accounts;
    if accounts.is_empty() {
        state.log("未获取到任何关注账号，请确认已登录", "err"); state.notify("err", "未获取到任何关注账号，请确认已登录"); state.update(|p| p.status = "error".into()); return;
    }
    {
        let db = lock(&state.db); let now = now_sec();
        for a in &accounts {
            let _ = db.execute(
                "INSERT INTO accounts (sec_uid, uid, nickname, home_url, avatar, aweme_count, first_seen_at) VALUES (?,?,?,?,?,?,?) \
                 ON CONFLICT(sec_uid) DO UPDATE SET uid=excluded.uid, nickname=excluded.nickname, home_url=excluded.home_url, avatar=excluded.avatar, aweme_count=excluded.aweme_count",
                &[json!(a.sec), json!(a.uid), json!(a.nick), json!(format!("https://www.douyin.com/user/{}", a.sec)),
                  json!(a.avatar), json!(a.aweme_count), json!(now)],
            );
        }
    }
    if fetched.full_read && fetched.complete {
        let (existing, marked) = {
            let db = lock(&state.db);
            let existing: Vec<String> = db.query("SELECT sec_uid FROM accounts", &[]).unwrap_or_default()
                .into_iter().filter_map(|r| r.get(0).and_then(Value::as_str).map(str::to_string)).collect();
            let marked: HashSet<String> = db.query("SELECT sec_uid FROM accounts WHERE unfollowed_at IS NOT NULL", &[]).unwrap_or_default()
                .into_iter().filter_map(|r| r.get(0).and_then(Value::as_str).map(str::to_string)).collect();
            (existing, marked)
        };
        let existing_set: HashSet<&str> = existing.iter().map(String::as_str).collect(); let live: HashSet<&str> = accounts.iter().map(|a| a.sec.as_str()).collect();
        let new_count = accounts.iter().filter(|a| !existing_set.contains(a.sec.as_str())).count();
        let gone: Vec<String> = existing.iter().filter(|s| !live.contains(s.as_str()) && !marked.contains(*s)).cloned().collect();
        let back: Vec<String> = accounts.iter().filter(|a| marked.contains(&a.sec)).map(|a| a.sec.clone()).collect();
        let db = lock(&state.db);
        if let Err(e) = bulk_unfollowed(&db, &gone, Some(now_sec())) { state.log(&format!("标记消失账号失败（已回滚）：{e}"), "warn"); }
        if let Err(e) = bulk_unfollowed(&db, &back, None) { state.log(&format!("清除重新关注标记失败（已回滚）：{e}"), "warn"); }
        drop(db);
        state.log(&format!("关注列表差异（本次取到 {} 个）：新增 {} 个（按未检查处理），消失 {} 个（按已取关处理）",
            accounts.len(), new_count, gone.len()), "ok");
        if !back.is_empty() {
            state.log(&format!("其中 {} 个重新出现在列表里，已清除「已取关」标记", back.len()), "");
        }
    }
    let mut cfg = state.cfg(); let stale_sec = cfg.stale_days * 86400; let recheck_sec = cfg.recheck_hours.max(1) as i64 * 3600; let now = now_sec();
    let queue: Vec<Vec<Value>> = {
        let db = lock(&state.db); db.query(
            "SELECT sec_uid, uid, nickname, home_url, avatar, aweme_count FROM accounts \
             WHERE (last_update_ts IS NULL OR (? - last_update_ts) > ?) \
               AND (last_checked_at IS NULL OR (? - last_checked_at) > ?) \
             ORDER BY (last_checked_at IS NULL) DESC, last_checked_at ASC, (last_update_ts IS NULL) DESC, last_update_ts ASC",
            &[json!(now), json!(stale_sec), json!(now), json!(recheck_sec)],
        ).unwrap_or_default()
    }; let db_total = lock(&state.db).query_int("SELECT COUNT(*) FROM accounts", &[]); state.log(&format!("待检查 {} 个｜跳过 {} 个（近 {} 天内已更新，或 {} 小时内已检查过）",
        queue.len(), db_total - queue.len() as i64, cfg.stale_days, cfg.recheck_hours), "");
    state.update(|p| {
        p.phase = format!("检查最新更新时间（阈值 {} 天）", cfg.stale_days); p.total = queue.len() as i64; p.checked = 0; p.stale = 0; p.active = 0; p.error = 0;
    }); let mut batch_left = rnd_u32(cfg.batch_min, cfg.batch_max); let mut rest_left = next_rest_every(&cfg); let mut rest_no = 0;
    let mut since_rest: u32 = 0;
    if cfg.long_rest {
        let eff = effective_rest_every(cfg.risk_every, cfg.rest_min);
        if eff > 0 {
            state.log(&format!("预防性休息：已按历史风控收紧为每 {} 个账号，主动暂停 {}-{} 分钟（提前休息）",
                eff, cfg.rest_minutes_min, cfg.rest_minutes_max), "warn");
        } else {
            state.log(&format!("预防性休息：每 {}-{} 个账号，主动暂停 {}-{} 分钟",
                cfg.rest_min, cfg.rest_max, cfg.rest_minutes_min, cfg.rest_minutes_max), "");
        }
    }
    let t0 = Instant::now(); let (mut i, mut s_stale, mut s_active, mut s_err) = (0i64, 0i64, 0i64, 0i64);
    for row in &queue {
        if state.is_stopped() || !wait_pause(&state) { break; }
        i += 1; let g = |k: usize| row.get(k).and_then(Value::as_str).unwrap_or("").to_string(); let (sec, _uid, nick) = (g(0), g(1), g(2));
        state.update(|p| p.current_account = if nick.is_empty() { sec.clone() } else { nick.clone() });
        let mut res = session.fetch_latest(&sec); let mut block_retry = 0;
        while res.blocked {
            block_retry += 1;
            if block_retry == 1 {
                // 风控学习：按「上次主动休息后已检查多少个账号」向下取整到 500 的倍数，并提前下一次主动休息
                let learned = learn_rest_every(since_rest.max(1));
                if learned != cfg.risk_every {
                    cfg.risk_every = learned;
                    state.update_cfg(|c| c.risk_every = learned);
                    state.save_settings();
                    state.log(&format!("触发风控：距上次休息约 {} 个账号，已将主动休息间隔收紧为每 {} 个账号（提前休息）", since_rest, learned), "warn");
                }
                rest_left = learned.saturating_sub(since_rest).max(1);
            }
            if block_retry > cfg.retry_max {
                let m = format!("触发风控且重试已满 {} 次，本轮已停止（进度已保存，可稍后继续）", cfg.retry_max); state.log(&m, "err"); state.notify("err", &m);
                state.update(|p| { p.status = "error".into(); p.wait_text.clear(); }); state.stopped.store(true, Ordering::SeqCst); break;
            }
            state.update(|p| p.status = "waiting".into()); state.log(&format!("触发风控（{nick}），第 {block_retry}/{} 次等待重试…", cfg.retry_max), "warn");
            let ok = wait_secs(&state, cfg.retry_wait_sec, Some(&|s| {
                format!("触发风控，第 {block_retry}/{} 次重试｜{} 后重试", cfg.retry_max, fmt_duration(s))
            }));
            if !ok { break; }
            res = session.fetch_latest(&sec);
        }
        state.update(|p| p.wait_text.clear());
        if state.is_stopped() { break; }
        state.update(|p| p.status = "running".into()); let (status, _days, note, ts): (&str, Option<i64>, String, Option<i64>) = if let Some(e) = &res.error {
            ("error", None, e.clone(), None)
        } else if res.sc != 0 {
            ("error", None, format!("接口码{}", res.sc), None)
        } else if res.newest.is_none() {
            ("error", None, if res.count == 0 { "无作品/私密".into() } else { "无时间".into() }, None)
        } else {
            let t = res.newest.unwrap(); let d = (now_sec() - t) / 86400;
            if d > cfg.stale_days { ("stale", Some(d), String::new(), Some(t)) } else { ("active", Some(d), String::new(), Some(t)) }
        }; {
            let db = lock(&state.db); let _ = db.execute(
                "UPDATE accounts SET last_update_ts=?, last_update_date=?, status=?, note=?, last_checked_at=? WHERE sec_uid=?",
                &[ts.map(|t| json!(t)).unwrap_or(Value::Null), ts.map(|t| json!(day_str(t))).unwrap_or(Value::Null),
                  json!(status), json!(note), json!(now_sec()), json!(sec)],
            );
        }
        match status {
            "stale" => s_stale += 1,
            "active" => s_active += 1,
            _ => s_err += 1,
        }
        let elapsed = t0.elapsed().as_secs_f64(); let rate = if elapsed > 0.0 { i as f64 / elapsed } else { 0.0 }; state.update(|p| {
            p.checked = i; p.stale = s_stale; p.active = s_active; p.error = s_err; p.rate = rate;
            p.eta_seconds = if rate > 0.0 { Some(((queue.len() as f64 - i as f64) / rate) as i64) } else { None };
        });
        if i % 25 == 0 {
            state.log(&format!("进度 {}/{}｜停更 {}｜正常 {}｜异常 {}｜{:.2}/s", i, queue.len(), s_stale, s_active, s_err, rate), "");
        }
        batch_left = batch_left.saturating_sub(1);
        if batch_left == 0 {
            batch_left = rnd_u32(cfg.batch_min, cfg.batch_max);
            if !wait_secs(&state, rnd_u32(cfg.batch_pause_min, cfg.batch_pause_max) as u64, None) { break; }
        } else { thread::sleep(Duration::from_millis(rnd_u32(cfg.delay_min as u32, cfg.delay_max as u32) as u64)); }
        if cfg.long_rest {
            since_rest += 1;
            rest_left = rest_left.saturating_sub(1);
            if rest_left == 0 {
                rest_no += 1; let wait_min = rnd_u32(cfg.rest_minutes_min, cfg.rest_minutes_max); rest_left = next_rest_every(&cfg); since_rest = 0;
                state.log(&format!("预防性休息（第 {rest_no} 次）：主动暂停 {wait_min} 分钟，避免触发风控"), "warn"); state.update(|p| p.status = "waiting".into());
                let ok = wait_secs(&state, wait_min as u64 * 60, Some(&|s| {
                    format!("预防性休息（第 {rest_no} 次）｜{} 后自动继续｜已检查 {i} 个", fmt_duration(s))
                })); state.update(|p| p.wait_text.clear());
                if !ok { break; }
                state.update(|p| p.status = "running".into()); state.log("预防性休息结束，继续扫描", "");
            }
        }
    }
    write_reports_for(&state); state.update(|p| p.status = if state.is_stopped() { "stopped".into() } else { "done".into() });
    state.update(|p| p.current_account = "已完成".into()); state.log(&format!("本轮结束：检查 {i} 个｜停更 {s_stale}｜正常 {s_active}｜异常 {s_err}"), "ok");
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::db::Db;
    #[test]
    fn learned_rest_interval_floors_to_500() {
        assert_eq!(learn_rest_every(1370), 1000);
        assert_eq!(learn_rest_every(1500), 1500);
        assert_eq!(learn_rest_every(2400), 2000);
        assert_eq!(learn_rest_every(500), 500);
        assert_eq!(learn_rest_every(499), 500);
        assert_eq!(learn_rest_every(0), 500);
        // 已学习间隔与速度档最小间隔取更小值；未学习为 0（按档位随机）
        assert_eq!(effective_rest_every(1000, 600), 600);
        assert_eq!(effective_rest_every(500, 600), 500);
        assert_eq!(effective_rest_every(0, 600), 0);
    }
    #[test]
    fn bulk_mark_and_clear_across_batches() {
        let dir = std::env::temp_dir().join("dyc_test_bulk_mark"); let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(dir.join("t.db").to_str().unwrap()).unwrap(); let all: Vec<String> = (0..1000).map(|i| format!("SEC{i}")).collect();
        for s in &all { db.execute("INSERT INTO accounts (sec_uid) VALUES (?)", &[json!(s)]).unwrap(); }
        bulk_unfollowed(&db, &all, Some(12345)).unwrap(); assert_eq!(db.query_int("SELECT COUNT(*) FROM accounts WHERE unfollowed_at=12345", &[]), 1000);
        bulk_unfollowed(&db, &all, None).unwrap(); assert_eq!(db.query_int("SELECT COUNT(*) FROM accounts WHERE unfollowed_at IS NOT NULL", &[]), 0);
        bulk_unfollowed(&db, &[], Some(1)).unwrap(); drop(db); let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn resume_window_is_twelve_hours() {
        use crate::base::config::Config;
        let dir = std::env::temp_dir().join("dyc_test_resume"); let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default(); cfg.out_dir = dir.clone();
        let db = Db::open(dir.join("t.db").to_str().unwrap()).unwrap();
        let state = Arc::new(AppState::new(cfg, db));
        let now = now_sec();
        std::fs::write(dir.join("following_all.json"), json!([{ "sec": "S1", "uid": "1", "nick": "a", "aweme_count": 1, "avatar": "" }]).to_string()).unwrap();
        std::fs::write(dir.join("following_meta.json"), json!({"offset":62,"total":100,"done":false,"updatedAt":now-3600}).to_string()).unwrap();
        let c = load_cache(&state);
        assert_eq!(c.offset, 62); assert_eq!(c.accounts.len(), 1); assert!(!c.skip_fetch && !c.full_read);
        std::fs::write(dir.join("following_meta.json"), json!({"offset":62,"total":100,"done":false,"updatedAt":now-13*3600}).to_string()).unwrap();
        let c2 = load_cache(&state);
        assert_eq!(c2.offset, 0); assert!(c2.full_read); assert!(c2.accounts.is_empty());
        drop(state); let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn parse_follow_page_extracts_fields() {
        let body = r#"{"status_code":0,"followings":[{"sec_uid":"S1","uid":"42","nickname":"n","aweme_count":3,"avatar_thumb":{"url_list":["http://a"]}}],"has_more":true,"total":100,"offset":20}"#;
        let (list, has_more, total, off) = parse_follow_page(body).unwrap();
        assert_eq!(list.len(), 1); assert_eq!(list[0].sec, "S1"); assert_eq!(list[0].uid, "42"); assert_eq!(list[0].avatar, "http://a");
        assert!(has_more); assert_eq!(total, 100); assert_eq!(off, 20);
        assert!(parse_follow_page(r#"{"status_code":8}"#).is_err());
    }
}
