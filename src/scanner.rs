//! 扫描引擎：拉关注列表（缓存 + 断点续传）→ 逐个查最新作品时间 → 生成报告。
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use serde_json::{json, Value};
use crate::douyin::{FollowAccount, Session};
use crate::state::{day_str, now_sec, AppState};
use crate::report;
fn rnd(min: u32, max: u32) -> u32 {
    if max <= min { return min; }
    use std::cell::Cell; thread_local! { static SEED: Cell<u64> = Cell::new(0); }
    SEED.with(|s| {
        let mut x = s.get();
        if x == 0 { x = (now_sec() as u64) ^ ((std::process::id() as u64) << 32) ^ 0x9E37_79B9_7F4A_7C15; }
        x ^= x << 13; x ^= x >> 7; x ^= x << 17; s.set(x); min + (x % (max - min + 1) as u64) as u32
    })
}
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
fn wait_secs(state: &Arc<AppState>, total: u64, text: Option<&dyn Fn(u64) -> String>) -> bool {
    for s in (1..=total).rev() {
        if state.is_stopped() { return false; }
        if let Some(f) = text {
            let t = f(s); state.update(|p| p.wait_text = t);
        }
        thread::sleep(Duration::from_secs(1));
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
}
fn load_cache(state: &Arc<AppState>) -> Cached {
    let mut out = Cached { accounts: Vec::new(), offset: 0, total: 0, done: false, skip_fetch: false, full_read: false }; let out_dir = state.cfg().out_dir;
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
    let done = meta.get("done").and_then(Value::as_bool).unwrap_or(false); out.total = meta.get("total").and_then(Value::as_i64).unwrap_or(0); out.done = done;
    if done && age < 86400 {
        out.skip_fetch = true;
    } else if !done && age < 7 * 86400 {
        out.offset = meta.get("offset").and_then(Value::as_i64).unwrap_or(0);
        if out.offset > 0 { state.log(&format!("从上次中断处继续读取关注列表：已有 {} 个，offset={}", out.accounts.len(), out.offset), ""); }
    } else {
        out.accounts.clear(); out.offset = 0; out.full_read = true; state.log(&format!("距上次读取关注列表已 {} 小时，重新完整读取", age.max(0) / 3600), "");
    }
    out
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
fn fetch_following_list(state: &Arc<AppState>, session: &Session) -> Result<ListFetch, String> {
    let mut cache = load_cache(state); let full_read = cache.full_read; let mut accounts = std::mem::take(&mut cache.accounts);
    if cache.skip_fetch {
        state.log(&format!("使用缓存的关注列表：{} 个", accounts.len()), "");
        return Ok(ListFetch { accounts, complete: true, full_read: false });
    }
    let mut offset = cache.offset; let mut total = cache.total; let mut done = false; let mut page_no = offset / 20;
    let mut seen: HashSet<String> = accounts.iter().map(|a| a.sec.clone()).collect();
    let max_retry = state.cfg().retry_max.max(1);
    let (mut dmin, mut dmax) = (4000u32, 8000u32); let mut stopped_by_user = false; let mut gave_up = false;
    loop {
        if !wait_pause(state) { stopped_by_user = true; break; }
        page_no += 1; let mut r = session.list_page(offset); let mut attempt = 0;
        while attempt < max_retry && (r.blocked || r.error.is_some() || r.sc != 0) {
            attempt += 1; let wait_s: u64 = match attempt { 1 => 60, 2 => 300, _ => 900 };
            let why = if r.blocked { format!("接口限流{}", if r.block_detail.is_empty() { String::new() } else { format!("（{}）", r.block_detail) }) }
                else if let Some(e) = &r.error { format!("请求出错：{e}") } else { format!("接口码 {}", r.sc) };
            state.log(&format!("关注列表第 {page_no} 页失败：{why}；第 {attempt}/{max_retry} 次重试，等待 {} 分钟", wait_s / 60), "warn");
            state.update(|p| p.status = "waiting".into());
            let ok = wait_secs(state, wait_s, Some(&|s| {
                format!("关注列表被限流，第 {attempt}/{max_retry} 次重试｜{} 后自动重试", fmt_duration(s))
            })); state.update(|p| { p.wait_text.clear(); p.status = "running".into(); });
            if !ok { stopped_by_user = true; break; }
            r = session.list_page(offset);
        }
        if stopped_by_user { break; }
        if r.blocked || r.error.is_some() || r.sc != 0 {
            gave_up = true; break;
        }
        if attempt > 0 { dmin = (dmin * 2).min(20000); dmax = (dmax * 2).min(35000); }
        if r.total > 0 { total = r.total; }
        let n = r.list.len();
        for a in r.list {
            if seen.insert(a.sec.clone()) { accounts.push(a); }
        }
        state.update(|p| p.current_account = format!("获取关注列表中… {}/{}", accounts.len(), total));
        if !r.has_more {
            done = true; break;
        }
        offset += n.max(20) as i64;
        if total > 0 && accounts.len() as i64 >= total {
            done = true; break;
        }
        if page_no > 1500 { break; }
        if page_no % 5 == 0 { save_cache(state, &accounts, offset, total, false); }
        if page_no % 10 == 0 { state.log(&format!("已获取 {}/{}", accounts.len(), total), ""); }
        thread::sleep(Duration::from_millis(rnd(dmin, dmax) as u64));
    }
    save_cache(state, &accounts, offset, total, done);
    if gave_up {
        return Err(format!("关注列表被限流，已保存 {} 个（未完成）。建议 1~2 小时后再点「开始扫描」，会从第 {} 个继续", accounts.len(), accounts.len()));
    }
    if done { state.log(&format!("关注列表获取完成：累计 {} 个", accounts.len()), ""); } else if stopped_by_user { state.log(&format!("已停止拉取关注列表：已保存 {} 个（未完成），下次会从中断处继续", accounts.len()), "warn"); } else { state.log(&format!("关注列表读取中断：已保存 {} 个（未完成）", accounts.len()), "warn"); }
    if done {
        if total > 0 && accounts.len() as i64 != total {
            state.log(&format!("接口报告关注数 {}，实际取到 {} 个（超过 1 万时接口只返回前 1 万），本次以实际取到的列表为准", total, accounts.len()), "warn");
        } else {
            state.log(&format!("关注列表已读到底（{} 个）", accounts.len()), "ok");
        }
    }
    Ok(ListFetch { accounts, complete: done, full_read })
}
fn bulk_unfollowed(db: &crate::db::Db, secs: &[String], ts: Option<i64>) {
    if secs.is_empty() { return; }
    let _ = db.exec("BEGIN"); let (sql, head) = match ts {
        Some(_) => ("UPDATE accounts SET unfollowed_at=? WHERE sec_uid IN (", vec![json!(ts.unwrap())]),
        None => ("UPDATE accounts SET unfollowed_at=NULL WHERE sec_uid IN (", vec![]),
    };
    for chunk in secs.chunks(400) {
        let ph = vec!["?"; chunk.len()].join(","); let mut params = head.clone(); params.extend(chunk.iter().map(|s| json!(s)));
        if db.execute(&format!("{sql}{ph})"), &params).is_err() { break; }
    }
    let _ = db.exec("COMMIT");
}
pub fn run_scan(state: Arc<AppState>, session: Session) {
    state.update(|p| {
        p.status = "running".into(); p.phase = "获取关注列表".into(); p.started_at = Some(now_sec() * 1000);
    }); let fetched = match fetch_following_list(&state, &session) {
        Ok(a) => a,
        Err(e) => {
            state.log(&format!("获取关注列表失败：{e}"), "err"); state.notify("err", &format!("获取关注列表失败：{e}")); state.update(|p| p.status = "error".into()); return;
        }
    }; let accounts = fetched.accounts;
    if accounts.is_empty() {
        state.log("未获取到任何关注账号，请确认已登录", "err"); state.notify("err", "未获取到任何关注账号，请确认已登录"); state.update(|p| p.status = "error".into()); return;
    }
    {
        let db = state.db.lock().unwrap(); let now = now_sec();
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
        let db = state.db.lock().unwrap(); let now = now_sec(); let existing: Vec<String> = db.query("SELECT sec_uid FROM accounts", &[]).unwrap_or_default()
            .into_iter().filter_map(|r| r.get(0).and_then(Value::as_str).map(str::to_string)).collect();
        let marked: HashSet<String> = db.query("SELECT sec_uid FROM accounts WHERE unfollowed_at IS NOT NULL", &[]).unwrap_or_default()
            .into_iter().filter_map(|r| r.get(0).and_then(Value::as_str).map(str::to_string)).collect();
        let existing_set: HashSet<&str> = existing.iter().map(String::as_str).collect(); let live: HashSet<&str> = accounts.iter().map(|a| a.sec.as_str()).collect();
        let new_count = accounts.iter().filter(|a| !existing_set.contains(a.sec.as_str())).count();
        let gone: Vec<String> = existing.iter().filter(|s| !live.contains(s.as_str()) && !marked.contains(*s)).cloned().collect();
        let back: Vec<String> = accounts.iter().filter(|a| marked.contains(&a.sec)).map(|a| a.sec.clone()).collect(); bulk_unfollowed(&db, &gone, Some(now));
        bulk_unfollowed(&db, &back, None); state.log(&format!("关注列表差异（本次取到 {} 个）：新增 {} 个（按未检查处理），消失 {} 个（按已取关处理）",
            accounts.len(), new_count, gone.len()), "ok");
        if !back.is_empty() {
            state.log(&format!("其中 {} 个重新出现在列表里，已清除「已取关」标记", back.len()), "");
        }
    }
    let cfg = state.cfg(); let stale_sec = cfg.stale_days * 86400; let recheck_sec = cfg.recheck_hours.max(1) as i64 * 3600; let now = now_sec();
    let queue: Vec<Vec<Value>> = {
        let db = state.db.lock().unwrap(); db.query(
            "SELECT sec_uid, uid, nickname, home_url, avatar, aweme_count FROM accounts \
             WHERE (last_update_ts IS NULL OR (? - last_update_ts) > ?) \
               AND (last_checked_at IS NULL OR (? - last_checked_at) > ?) \
             ORDER BY (last_checked_at IS NULL) DESC, last_checked_at ASC, (last_update_ts IS NULL) DESC, last_update_ts ASC",
            &[json!(now), json!(stale_sec), json!(now), json!(recheck_sec)],
        ).unwrap_or_default()
    }; let db_total = state.db.lock().unwrap().query_int("SELECT COUNT(*) FROM accounts", &[]); state.log(&format!("待检查 {} 个｜跳过 {} 个（近 {} 天内已更新，或 {} 小时内已检查过）",
        queue.len(), db_total - queue.len() as i64, cfg.stale_days, cfg.recheck_hours), "");
    state.update(|p| {
        p.phase = format!("检查最新更新时间（阈值 {} 天）", cfg.stale_days); p.total = queue.len() as i64; p.checked = 0; p.stale = 0; p.active = 0; p.error = 0;
    }); let mut batch_left = rnd(cfg.batch_min, cfg.batch_max); let mut rest_left = rnd(cfg.rest_min, cfg.rest_max); let mut rest_no = 0;
    if cfg.long_rest {
        state.log(&format!("预防性休息：每 {}-{} 个账号，主动暂停 {}-{} 分钟",
            cfg.rest_min, cfg.rest_max, cfg.rest_minutes_min, cfg.rest_minutes_max), "");
    }
    let t0 = Instant::now(); let (mut i, mut s_stale, mut s_active, mut s_err) = (0i64, 0i64, 0i64, 0i64); let mut stale_list: Vec<Value> = Vec::new();
    let mut error_list: Vec<Value> = Vec::new();
    for row in &queue {
        if state.is_stopped() || !wait_pause(&state) { break; }
        i += 1; let g = |k: usize| row.get(k).and_then(Value::as_str).unwrap_or("").to_string(); let (sec, uid, nick, home, avatar) = (g(0), g(1), g(2), g(3), g(4));
        let aweme_count = g(5).parse::<i64>().unwrap_or(0); state.update(|p| p.current_account = if nick.is_empty() { sec.clone() } else { nick.clone() });
        let mut res = session.fetch_latest(&sec); let mut block_retry = 0;
        while res.blocked {
            block_retry += 1;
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
        state.update(|p| p.status = "running".into()); let (status, days, note, ts): (&str, Option<i64>, String, Option<i64>) = if let Some(e) = &res.error {
            ("error", None, e.clone(), None)
        } else if res.sc != 0 {
            ("error", None, format!("接口码{}", res.sc), None)
        } else if res.newest.is_none() {
            ("error", None, if res.count == 0 { "无作品/私密".into() } else { "无时间".into() }, None)
        } else {
            let t = res.newest.unwrap(); let d = (now_sec() - t) / 86400;
            if d > cfg.stale_days { ("stale", Some(d), String::new(), Some(t)) } else { ("active", Some(d), String::new(), Some(t)) }
        }; {
            let db = state.db.lock().unwrap(); let _ = db.execute(
                "UPDATE accounts SET last_update_ts=?, last_update_date=?, status=?, note=?, last_checked_at=? WHERE sec_uid=?",
                &[ts.map(|t| json!(t)).unwrap_or(Value::Null), ts.map(|t| json!(day_str(t))).unwrap_or(Value::Null),
                  json!(status), json!(note), json!(now_sec()), json!(sec)],
            );
        }
        match status {
            "stale" => {
                s_stale += 1; stale_list.push(json!({ "nickname": nick, "uid": uid, "secUid": sec, "homeUrl": home, "avatar": avatar,
                    "awemeCount": aweme_count, "lastPostDate": ts.map(day_str).unwrap_or_default(), "days": days }));
                stale_list.sort_by(|a, b| b["days"].as_i64().unwrap_or(0).cmp(&a["days"].as_i64().unwrap_or(0))); state.update(|p| p.stale_list = stale_list.clone());
            }
            "active" => s_active += 1,
            _ => {
                s_err += 1; error_list.push(json!({ "nickname": nick, "uid": uid, "secUid": sec, "homeUrl": home, "avatar": avatar, "note": note }));
                state.update(|p| p.error_list = error_list.clone());
            }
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
            batch_left = rnd(cfg.batch_min, cfg.batch_max);
            if !wait_secs(&state, rnd(cfg.batch_pause_min, cfg.batch_pause_max) as u64, None) { break; }
        } else { thread::sleep(Duration::from_millis(rnd(cfg.delay_min as u32, cfg.delay_max as u32) as u64)); }
        if cfg.long_rest {
            rest_left = rest_left.saturating_sub(1);
            if rest_left == 0 {
                rest_no += 1; let wait_min = rnd(cfg.rest_minutes_min, cfg.rest_minutes_max); rest_left = rnd(cfg.rest_min, cfg.rest_max);
                state.log(&format!("预防性休息（第 {rest_no} 次）：主动暂停 {wait_min} 分钟，避免触发风控"), "warn"); state.update(|p| p.status = "waiting".into());
                let ok = wait_secs(&state, wait_min as u64 * 60, Some(&|s| {
                    format!("预防性休息（第 {rest_no} 次）｜{} 后自动继续｜已检查 {i} 个", fmt_duration(s))
                })); state.update(|p| p.wait_text.clear());
                if !ok { break; }
                state.update(|p| p.status = "running".into()); state.log("预防性休息结束，继续扫描", "");
            }
        }
    }
    let _ = report::write_reports(&state); state.update(|p| p.status = if state.is_stopped() { "stopped".into() } else { "done".into() });
    state.update(|p| p.current_account = "已完成".into()); state.log(&format!("本轮结束：检查 {i} 个｜停更 {s_stale}｜正常 {s_active}｜异常 {s_err}"), "ok");
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    #[test]
    fn bulk_mark_and_clear_across_batches() {
        let dir = std::env::temp_dir().join("dyc_test_bulk_mark"); let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(dir.join("t.db").to_str().unwrap()).unwrap(); let all: Vec<String> = (0..1000).map(|i| format!("SEC{i}")).collect();
        for s in &all { db.execute("INSERT INTO accounts (sec_uid) VALUES (?)", &[json!(s)]).unwrap(); }
        bulk_unfollowed(&db, &all, Some(12345)); assert_eq!(db.query_int("SELECT COUNT(*) FROM accounts WHERE unfollowed_at=12345", &[]), 1000);
        bulk_unfollowed(&db, &all, None); assert_eq!(db.query_int("SELECT COUNT(*) FROM accounts WHERE unfollowed_at IS NOT NULL", &[]), 0);
        bulk_unfollowed(&db, &[], Some(1)); drop(db); let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn resume_window_is_seven_days() {
        use crate::config::Config;
        let dir = std::env::temp_dir().join("dyc_test_resume"); let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default(); cfg.out_dir = dir.clone();
        let db = Db::open(dir.join("t.db").to_str().unwrap()).unwrap();
        let state = Arc::new(AppState::new(cfg, db));
        let now = now_sec();
        std::fs::write(dir.join("following_all.json"), json!([{ "sec": "S1", "uid": "1", "nick": "a", "aweme_count": 1, "avatar": "" }]).to_string()).unwrap();
        std::fs::write(dir.join("following_meta.json"), json!({"offset":62,"total":100,"done":false,"updatedAt":now-3600}).to_string()).unwrap();
        let c = load_cache(&state);
        assert_eq!(c.offset, 62); assert_eq!(c.accounts.len(), 1); assert!(!c.skip_fetch && !c.full_read);
        std::fs::write(dir.join("following_meta.json"), json!({"offset":62,"total":100,"done":false,"updatedAt":now-8*86400}).to_string()).unwrap();
        let c2 = load_cache(&state);
        assert_eq!(c2.offset, 0); assert!(c2.full_read); assert!(c2.accounts.is_empty());
        drop(state); let _ = std::fs::remove_dir_all(&dir);
    }
}
