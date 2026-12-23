//! 应用共享状态：进度、日志、配置、数据库句柄、取关队列与模板缓存。
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};
use serde_json::{json, Value};
use crate::base::config::{Config, Speed};
use crate::base::util::{local_hhmmss, lock, now_sec, random_token_hex, rlock, write_atomic, wlock};
use crate::infra::db::Db;
use crate::domain::douyin::unfollow::{load_template, template_summary, UnfollowTemplate};

pub struct LogEntry { pub seq: i64, pub t: String, pub msg: String, pub level: String }
#[derive(Clone, Default)]
pub struct ScanProgress {
    pub status: String, pub phase: String, pub total: i64, pub checked: i64,
    pub stale: i64, pub active: i64, pub error: i64, pub current_account: String,
    pub rate: f64, pub eta_seconds: Option<i64>, pub wait_text: String,
    pub started_at: Option<i64>,
}
impl ScanProgress { pub fn idle() -> Self { Self { status: "idle".into(), ..Default::default() } } }
#[derive(Clone, Default)]
pub struct UnfollowProgress {
    pub status: String, pub total: i64, pub done: i64, pub success: i64, pub failed: i64,
    pub current: String, pub wait_text: String, pub results: Vec<Value>, pub eta_seconds: Option<i64>,
}
impl UnfollowProgress { pub fn idle() -> Self { Self { status: "idle".into(), ..Default::default() } } }

// 各状态的判定条件（列表筛选与汇总统计共用，避免两处 SQL 漂移）
const P_STALE: &str = "unfollowed_at IS NULL AND last_update_ts > 0 AND (? - last_update_ts)/86400 > ?";
const P_ACTIVE: &str = "unfollowed_at IS NULL AND last_update_ts > 0 AND (? - last_update_ts)/86400 <= ?";
const P_ERROR: &str = "unfollowed_at IS NULL AND (last_update_ts IS NULL OR last_update_ts <= 0) AND last_checked_at > 0";
const P_PENDING: &str = "unfollowed_at IS NULL AND (last_update_ts IS NULL OR last_update_ts <= 0) AND (last_checked_at IS NULL OR last_checked_at <= 0)";
const P_UNFOLLOWED: &str = "unfollowed_at IS NOT NULL";
const COLS: &str = "sec_uid, uid, nickname, home_url, aweme_count, last_update_ts, \
                    last_update_date, note, last_checked_at, unfollowed_at";

pub struct AppState {
    cfg: RwLock<Config>,
    pub db: Mutex<Db>,
    pub progress: Mutex<ScanProgress>,
    pub logs: Mutex<Vec<LogEntry>>,
    log_seq: AtomicI64,
    pub paused: AtomicBool,
    pub stopped: AtomicBool,
    pub running: AtomicBool,
    pub login_busy: AtomicBool,
    pub unfollow: Mutex<UnfollowProgress>,
    pub unfollow_stop: AtomicBool,
    pub verify_done: AtomicBool,
    pub notices: Mutex<Vec<Value>>,
    pub notice_seq: AtomicI64,
    pub notice_floor: AtomicI64,
    pub token: String,
    /// 持久化在数据目录 agent_token.txt 的令牌，供外部 AI Agent / 脚本调用本地接口（不随重启变化）
    pub agent_token: String,
    pub boot_id: String,
    pub logged_in: Mutex<Option<bool>>,
    pub self_sec_uid: Mutex<String>,
    pub locked: Mutex<HashSet<String>>,
    tpl: RwLock<Option<UnfollowTemplate>>,
    uf_queue: Mutex<Vec<(String, String)>>,
    summary_cache: Mutex<Option<(Instant, Value)>>,
    pub settings_path: PathBuf,
    pub log_path: PathBuf,
}
fn row_json(r: &[Value], now: i64, sd: i64, locked: &HashSet<String>) -> Value {
    let g = |i: usize| r.get(i).and_then(Value::as_str).unwrap_or("").to_string(); let sec = g(0); let ts = g(5).parse::<i64>().ok().filter(|v| *v > 0);
    let checked = g(8).parse::<i64>().ok().filter(|v| *v > 0); let unf = g(9).parse::<i64>().ok().filter(|v| *v > 0); let days = ts.map(|t| (now - t) / 86400);
    let status = if unf.is_some() { "unfollowed" } else {
        match days {
            Some(d) if d > sd => "stale",
            Some(_) => "active",
            None if checked.is_none() => "pending",
            None => "error",
        }
    }; json!({
        "nickname": g(2), "uid": g(1), "secUid": sec, "homeUrl": g(3),
        "awemeCount": g(4).parse::<i64>().unwrap_or(0), "lastPostDate": g(6),
        "days": days, "status": status, "note": g(7), "unfollowedAt": unf,
        "locked": locked.contains(&sec),
    })
}
fn kind_filter(kind: &str, now: i64, sd: i64) -> (String, Vec<Value>) {
    let c = match kind {
        "stale" => P_STALE,
        "active" => P_ACTIVE,
        "error" => P_ERROR,
        "pending" => P_PENDING,
        "unfollowed" => P_UNFOLLOWED,
        _ => "1=1",
    }; let p = if kind == "stale" || kind == "active" { vec![json!(now), json!(sd)] } else { vec![] }; (c.to_string(), p)
}
impl AppState {
    pub fn new(cfg: Config, db: Db) -> Self {
        let agent_token = load_or_create_agent_token(&cfg.out_dir);
        AppState {
            settings_path: cfg.out_dir.join("app-settings.json"),
            log_path: cfg.out_dir.join("app.log"),
            cfg: RwLock::new(cfg), db: Mutex::new(db),
            progress: Mutex::new(ScanProgress::idle()), logs: Mutex::new(Vec::new()), log_seq: AtomicI64::new(0),
            paused: AtomicBool::new(false), stopped: AtomicBool::new(false), running: AtomicBool::new(false),
            login_busy: AtomicBool::new(false),
            logged_in: Mutex::new(None), self_sec_uid: Mutex::new(String::new()),
            locked: Mutex::new(HashSet::new()),
            unfollow: Mutex::new(UnfollowProgress::idle()), unfollow_stop: AtomicBool::new(false), verify_done: AtomicBool::new(false),
            notices: Mutex::new(Vec::new()), notice_seq: AtomicI64::new(0), notice_floor: AtomicI64::new(0),
            token: random_token_hex(16), agent_token, boot_id: random_token_hex(4),
            tpl: RwLock::new(None), uf_queue: Mutex::new(Vec::new()), summary_cache: Mutex::new(None),
        }
    }
    // ---------- 取关模板缓存（避免每次轮询都读文件） ----------
    pub fn reload_template(&self) { *wlock(&self.tpl) = load_template(&self.cfg().out_dir); }
    pub fn unfollow_ready(&self) -> bool { rlock(&self.tpl).is_some() }
    // ---------- 锁定列表 ----------
    fn locked_path(&self) -> PathBuf { self.cfg().out_dir.join("locked.json") }
    pub fn load_locked(&self) {
        let Ok(text) = std::fs::read_to_string(self.locked_path()) else { return };
        if let Ok(v) = serde_json::from_str::<Vec<String>>(&text) { *lock(&self.locked) = v.into_iter().collect(); }
    }
    pub fn is_locked(&self, sec: &str) -> bool { lock(&self.locked).contains(sec) }
    pub fn set_locked(&self, sec: &str, locked: bool) -> bool {
        {
            let mut s = lock(&self.locked);
            if locked { s.insert(sec.to_string()); } else { s.remove(sec); }
            let list: Vec<&String> = s.iter().collect();
            let _ = write_atomic(&self.locked_path(), &serde_json::to_string(&list).unwrap_or_default());
        }
        locked
    }
    pub fn clear_locked(&self) {
        lock(&self.locked).clear(); let _ = std::fs::remove_file(self.locked_path());
    }
    // ---------- 取关队列持久化（关掉页面/重启后仍可「继续取关剩余」） ----------
    fn uf_queue_path(&self) -> PathBuf { self.cfg().out_dir.join("unfollow_queue.json") }
    fn save_uf_queue(&self, q: &[(String, String)]) {
        let v: Vec<Value> = q.iter().map(|(uid, sec)| json!([uid, sec])).collect();
        let _ = write_atomic(&self.uf_queue_path(), &serde_json::to_string(&v).unwrap_or_default());
    }
    pub fn load_uf_queue(&self) {
        let Ok(text) = std::fs::read_to_string(self.uf_queue_path()) else { return };
        let Ok(v) = serde_json::from_str::<Vec<Value>>(&text) else { return };
        let q: Vec<(String, String)> = v.into_iter().filter_map(|x| {
            let a = x.as_array()?; Some((a.first()?.as_str()?.to_string(), a.get(1)?.as_str()?.to_string()))
        }).collect();
        *lock(&self.uf_queue) = q;
    }
    pub fn uf_queue_len(&self) -> i64 { lock(&self.uf_queue).len() as i64 }
    pub fn uf_queue_snapshot(&self) -> Vec<(String, String)> { lock(&self.uf_queue).clone() }
    pub fn uf_queue_replace(&self, q: Vec<(String, String)>) {
        let mut g = lock(&self.uf_queue); *g = q; self.save_uf_queue(&g);
    }
    pub fn uf_queue_pop(&self) -> Option<(String, String)> {
        // 持锁写盘：否则与 replace/clear 重叠时，旧的 rest 可能覆盖较新的队列文件
        let mut q = lock(&self.uf_queue); if q.is_empty() { return None; }
        let item = q.remove(0);
        if q.is_empty() { let _ = std::fs::remove_file(self.uf_queue_path()); } else { self.save_uf_queue(&q); }
        Some(item)
    }
    pub fn uf_queue_clear(&self) { let mut q = lock(&self.uf_queue); q.clear(); let _ = std::fs::remove_file(self.uf_queue_path()); }
    // ---------- 通知 ----------
    pub fn notify(&self, level: &str, msg: &str) {
        let id = self.notice_seq.fetch_add(1, Ordering::SeqCst) + 1; let mut v = lock(&self.notices);
        v.push(json!({ "id": id, "level": level, "msg": msg, "at": now_sec() }));
        if v.len() > 50 { let n = v.len() - 50; v.drain(0..n); }
    }
    pub fn ack_notices(&self, upto: i64) {
        if upto > self.notice_floor.load(Ordering::SeqCst) { self.notice_floor.store(upto, Ordering::SeqCst); }
    }
    pub fn update_unfollow<F: FnOnce(&mut UnfollowProgress)>(&self, f: F) { f(&mut lock(&self.unfollow)); }
    pub fn update<F: FnOnce(&mut ScanProgress)>(&self, f: F) { f(&mut lock(&self.progress)); }
    pub fn cfg(&self) -> Config { rlock(&self.cfg).clone() }
    pub fn update_cfg<F: FnOnce(&mut Config)>(&self, f: F) { f(&mut wlock(&self.cfg)); }
    pub fn is_stopped(&self) -> bool { self.stopped.load(Ordering::SeqCst) }
    /// 取关任务是否正在执行（录制或批量取关）
    pub fn unfollow_active(&self) -> bool {
        let s = lock(&self.unfollow).status.clone(); s == "running" || s == "capturing"
    }
    pub fn log(&self, msg: &str, level: &str) {
        let t = local_hhmmss(); let seq = self.log_seq.fetch_add(1, Ordering::SeqCst) + 1;
        println!("[{t}] {msg}");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.log_path) {
            use std::io::Write; let _ = writeln!(f, "[{t}] {msg}");
        }
        let mut logs = lock(&self.logs); logs.push(LogEntry { seq, t, msg: msg.to_string(), level: level.to_string() });
        if logs.len() > 400 { let n = logs.len() - 400; logs.drain(0..n); }
    }
    pub fn derive_rows(&self) -> Vec<Value> {
        let rows = { let db = lock(&self.db); db.query(&format!("SELECT {COLS} FROM accounts"), &[]).unwrap_or_default() };
        let (now, sd) = (now_sec(), self.cfg().stale_days); let locked = lock(&self.locked);
        rows.iter().map(|r| row_json(r, now, sd, &locked)).collect()
    }
    /// 汇总统计有 1 秒节流缓存：前端每 1.5 秒轮询一次，避免每次都对 accounts 全表 SUM
    pub fn invalidate_summary(&self) { *lock(&self.summary_cache) = None; }
    pub fn summary(&self) -> Value {
        const SUMMARY_TTL: Duration = Duration::from_millis(1000);
        if let Some((at, v)) = lock(&self.summary_cache).as_ref() {
            if at.elapsed() < SUMMARY_TTL { return v.clone(); }
        }
        let now = now_sec(); let sd = self.cfg().stale_days;
        let sql = format!(
            "SELECT SUM(CASE WHEN unfollowed_at IS NULL THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN {P_STALE} THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN {P_ACTIVE} THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN {P_ERROR} THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN {P_PENDING} THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN {P_UNFOLLOWED} THEN 1 ELSE 0 END) FROM accounts");
        let vals = { let db = lock(&self.db); db.query_int_row(&sql, &[json!(now), json!(sd), json!(now), json!(sd)]).unwrap_or_default() };
        let n = |i: usize| vals.get(i).copied().unwrap_or(0);
        let v = json!({
            "total": n(0), "stale": n(1), "active": n(2), "error": n(3),
            "pending": n(4), "unfollowed": n(5),
            "lastScanAt": lock(&self.progress).started_at,
        });
        *lock(&self.summary_cache) = Some((Instant::now(), v.clone()));
        v
    }
    pub fn query_rows(&self, kind: &str, kw: &str, limit: usize) -> (usize, Vec<Value>) {
        let now = now_sec(); let sd = self.cfg().stale_days; let (cond, mut params) = kind_filter(kind, now, sd); let kw = kw.trim();
        let mut where_sql = cond;
        if !kw.is_empty() {
            where_sql.push_str(" AND (nickname LIKE ? OR uid LIKE ?)"); let like = format!("%{kw}%"); params.push(json!(like)); params.push(json!(like));
        }
        let db = lock(&self.db);
        let total = db.query_int(&format!("SELECT COUNT(*) FROM accounts WHERE {where_sql}"), &params) as usize; let mut p2 = params.clone();
        p2.push(json!(limit as i64));
        let rows = db.query(
            &format!("SELECT {COLS} FROM accounts WHERE {where_sql} \
                      ORDER BY (unfollowed_at IS NOT NULL), (last_update_ts IS NULL), last_update_ts ASC LIMIT ?"),
            &p2,
        ).unwrap_or_default(); let locked = lock(&self.locked); (total, rows.iter().map(|r| row_json(r, now, sd, &locked)).collect())
    }
    pub fn homepages(&self, kind: &str, kw: &str) -> Vec<String> {
        let (mut where_sql, mut params) = kind_filter(kind, now_sec(), self.cfg().stale_days); let kw = kw.trim();
        if !kw.is_empty() {
            where_sql.push_str(" AND (nickname LIKE ? OR uid LIKE ?)"); let like = format!("%{kw}%"); params.push(json!(like.clone())); params.push(json!(like));
        }
        lock(&self.db).query(&format!("SELECT home_url FROM accounts WHERE {where_sql}"), &params)
            .unwrap_or_default().into_iter()
            .filter_map(|r| r.into_iter().next().and_then(|v| v.as_str().map(str::to_string)))
            .filter(|u| !u.is_empty()).collect()
    }
    pub fn settings(&self) -> Value {
        let cfg = self.cfg(); json!({
            "staleDays": cfg.stale_days,
            "speed": speed_key(cfg.speed),
            "riskEvery": cfg.risk_every,
            "speedOptions": [
                {"key": "conservative", "label": "保守（最慢，最安全）"},
                {"key": "standard", "label": "标准（推荐）"},
                {"key": "fast", "label": "快速（风险较高）"},
            ],
            "outDir": cfg.out_dir.to_string_lossy(),
        })
    }
    pub fn save_settings(&self) {
        let cfg = self.cfg(); let v = json!({ "staleDays": cfg.stale_days, "speed": speed_key(cfg.speed), "riskEvery": cfg.risk_every });
        let _ = write_atomic(&self.settings_path, &serde_json::to_string_pretty(&v).unwrap_or_default());
    }
    pub fn load_settings(&self) {
        let Ok(text) = std::fs::read_to_string(&self.settings_path) else { return }; let Ok(v) = serde_json::from_str::<Value>(&text) else { return };
        self.update_cfg(|cfg| {
            if let Some(n) = v.get("staleDays").and_then(Value::as_i64) {
                cfg.stale_days = n.clamp(crate::base::config::MIN_STALE_DAYS, crate::base::config::MAX_STALE_DAYS);
            }
            if let Some(s) = v.get("speed").and_then(Value::as_str) { cfg.apply_speed(Speed::parse(s)); }
            if let Some(n) = v.get("riskEvery").and_then(Value::as_i64) { cfg.risk_every = n.clamp(0, 1_000_000) as u32; }
        });
    }
    /// 状态快照；since_log 之后的新日志才会返回（增量拉取，避免每 1.5 秒全量传 400 条日志）
    pub fn snapshot(&self, since_log: i64) -> Value {
        let p = lock(&self.progress).clone(); let u = lock(&self.unfollow).clone(); let floor = self.notice_floor.load(Ordering::SeqCst);
        let (logs, log_min, log_seq): (Vec<Value>, i64, i64) = {
            let g = lock(&self.logs);
            let min = g.first().map(|l| l.seq).unwrap_or_else(|| self.log_seq.load(Ordering::SeqCst) + 1);
            let items: Vec<Value> = g.iter().filter(|l| l.seq > since_log)
                .map(|l| json!({ "seq": l.seq, "t": l.t, "msg": l.msg, "level": l.level })).collect();
            (items, min, self.log_seq.load(Ordering::SeqCst))
        };
        let tpl_json = rlock(&self.tpl).as_ref().map(template_summary);
        json!({
            "boot": self.boot_id,
            "login": { "loggedIn": *lock(&self.logged_in),
                       "secUid": lock(&self.self_sec_uid).clone(), "logging": self.login_busy.load(Ordering::SeqCst) },
            "scan": {
                "status": p.status, "phase": p.phase, "total": p.total, "checked": p.checked,
                "stale": p.stale, "active": p.active, "error": p.error,
                "currentAccount": p.current_account, "rate": p.rate, "etaSeconds": p.eta_seconds,
                "waitText": p.wait_text, "startedAt": p.started_at,
            },
            "summary": self.summary(),
            "settings": self.settings(),
            "log": logs, "logMin": log_min, "logSeq": log_seq,
            "notices": lock(&self.notices).iter()
                .filter(|n| n.get("id").and_then(Value::as_i64).unwrap_or(0) > floor).cloned().collect::<Vec<_>>(),
            "unfollow": {
                "ready": self.unfollow_ready(), "status": u.status, "total": u.total,
                "done": u.done, "success": u.success, "failed": u.failed, "current": u.current,
                "waitText": u.wait_text, "etaSeconds": u.eta_seconds, "results": u.results,
                "remaining": self.uf_queue_len(),
                "template": tpl_json,
            },
        })
    }
}
fn speed_key(s: Speed) -> &'static str {
    match s { Speed::Conservative => "conservative", Speed::Standard => "standard", Speed::Fast => "fast" }
}
/// 读取或生成持久化的 Agent 令牌（数据目录 agent_token.txt）
fn load_or_create_agent_token(out_dir: &std::path::Path) -> String {
    let p = out_dir.join("agent_token.txt");
    if let Ok(t) = std::fs::read_to_string(&p) {
        let t = t.trim().to_string();
        if t.len() >= 16 && t.chars().all(|c| c.is_ascii_hexdigit()) { return t; }
    }
    let t = random_token_hex(24);
    let _ = write_atomic(&p, &t);
    t
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::base::config::Config;
    fn tmp_state(tag: &str) -> (Arc<AppState>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("dyc_state_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default(); cfg.out_dir = dir.clone();
        let db = Db::open(dir.join("t.db").to_str().unwrap()).unwrap();
        (Arc::new(AppState::new(cfg, db)), dir)
    }
    #[test]
    fn unfollow_queue_and_locks_persist() {
        let (st, dir) = tmp_state("queue");
        st.uf_queue_replace(vec![("u1".into(), "s1".into()), ("u2".into(), "s2".into())]);
        assert_eq!(st.uf_queue_len(), 2);
        assert_eq!(st.uf_queue_pop(), Some(("u1".to_string(), "s1".to_string())));
        st.set_locked("s1", true);
        let mut cfg = Config::default(); cfg.out_dir = dir.clone();
        let st2 = Arc::new(AppState::new(cfg, Db::open(dir.join("t.db").to_str().unwrap()).unwrap()));
        st2.load_uf_queue(); st2.load_locked();
        assert_eq!(st2.uf_queue_snapshot(), vec![("u2".to_string(), "s2".to_string())]);
        assert!(st2.is_locked("s1"));
        assert_eq!(st2.uf_queue_pop(), Some(("u2".to_string(), "s2".to_string())));
        assert_eq!(st2.uf_queue_len(), 0);
        assert!(!dir.join("unfollow_queue.json").exists());
        drop(st); drop(st2); let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn snapshot_logs_are_incremental() {
        let (st, dir) = tmp_state("log");
        st.log("a", ""); st.log("b", "");
        let v = st.snapshot(0);
        assert_eq!(v["log"].as_array().unwrap().len(), 2);
        let seq = v["logSeq"].as_i64().unwrap();
        let v2 = st.snapshot(seq);
        assert_eq!(v2["log"].as_array().unwrap().len(), 0);
        st.log("c", "");
        let v3 = st.snapshot(seq);
        let logs = v3["log"].as_array().unwrap();
        assert_eq!(logs.len(), 1); assert_eq!(logs[0]["msg"], "c");
        drop(st); let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn summary_is_cached_until_invalidated() {
        let (st, dir) = tmp_state("sumcache");
        assert_eq!(st.summary()["total"], 0);
        { let db = lock(&st.db); db.execute("INSERT INTO accounts (sec_uid, nickname) VALUES (?,?)", &[json!("X"), json!("x")]).unwrap(); }
        // 1 秒内再次调用命中缓存，不重跑 SQL
        assert_eq!(st.summary()["total"], 0);
        st.invalidate_summary();
        assert_eq!(st.summary()["total"], 1);
        drop(st); let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn summary_counts_by_status() {
        let (st, dir) = tmp_state("sum");
        let now = now_sec();
        {
            let db = lock(&st.db);
            db.execute("INSERT INTO accounts (sec_uid, nickname, last_update_ts, last_checked_at) VALUES (?,?,?,?)", &[json!("A"), json!("a"), json!(now - 100 * 86400), json!(now)]).unwrap();
            db.execute("INSERT INTO accounts (sec_uid, nickname, last_update_ts, last_checked_at) VALUES (?,?,?,?)", &[json!("B"), json!("b"), json!(now - 86400), json!(now)]).unwrap();
            db.execute("INSERT INTO accounts (sec_uid, nickname, last_checked_at, note) VALUES (?,?,?,?)", &[json!("C"), json!("c"), json!(now), json!("err")]).unwrap();
            db.execute("INSERT INTO accounts (sec_uid, nickname, unfollowed_at) VALUES (?,?,?)", &[json!("D"), json!("d"), json!(now)]).unwrap();
            db.execute("INSERT INTO accounts (sec_uid, nickname) VALUES (?,?)", &[json!("E"), json!("e")]).unwrap();
        }
        let s = st.summary();
        assert_eq!(s["total"], 4); // 未取关的 A/B/C/E
        assert_eq!(s["stale"], 1); assert_eq!(s["active"], 1); assert_eq!(s["error"], 1);
        assert_eq!(s["pending"], 1); assert_eq!(s["unfollowed"], 1);
        drop(st); let _ = std::fs::remove_dir_all(&dir);
    }
}
