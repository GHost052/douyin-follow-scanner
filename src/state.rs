//! 应用共享状态：进度、日志、配置、数据库句柄。
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Mutex, RwLock};
use serde_json::{json, Value};
use crate::config::{Config, Speed};
use crate::db::Db;
pub struct LogEntry { pub t: String, pub msg: String, pub level: String }
#[derive(Clone, Default)]
pub struct ScanProgress {
    pub status: String, pub phase: String, pub total: i64, pub checked: i64,
    pub stale: i64, pub active: i64, pub error: i64, pub current_account: String,
    pub rate: f64, pub eta_seconds: Option<i64>, pub wait_text: String,
    pub started_at: Option<i64>, pub stale_list: Vec<Value>, pub error_list: Vec<Value>,
}
impl ScanProgress { pub fn idle() -> Self { Self { status: "idle".into(), ..Default::default() } } }
#[derive(Clone, Default)]
pub struct UnfollowProgress {
    pub status: String, pub total: i64, pub done: i64, pub success: i64, pub failed: i64,
    pub current: String, pub wait_text: String, pub results: Vec<Value>, pub eta_seconds: Option<i64>,
}
impl UnfollowProgress { pub fn idle() -> Self { Self { status: "idle".into(), ..Default::default() } } }
pub struct AppState {
    cfg: RwLock<Config>,
    pub db: Mutex<Db>,
    pub progress: Mutex<ScanProgress>,
    pub logs: Mutex<Vec<LogEntry>>,
    pub paused: AtomicBool,
    pub stopped: AtomicBool,
    pub running: AtomicBool,
    pub unfollow: Mutex<UnfollowProgress>,
    pub unfollow_stop: AtomicBool,
    pub verify_done: AtomicBool,
    pub notices: Mutex<Vec<Value>>,
    pub notice_seq: AtomicI64,
    pub notice_floor: AtomicI64,
    pub token: String,
    pub logged_in: Mutex<Option<bool>>,
    pub self_sec_uid: Mutex<String>,
    pub locked: Mutex<HashSet<String>>,
    pub settings_path: PathBuf,
    pub log_path: PathBuf,
}
fn gen_token() -> String {
    let mut seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64).unwrap_or(0)
        ^ ((std::process::id() as u64) << 32) ^ (&gen_token as *const _ as u64);
    let mut out = String::with_capacity(32);
    for _ in 0..2 {
        seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15); let mut z = seed; z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB); out.push_str(&format!("{:016x}", z ^ (z >> 31)));
    }
    out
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
const COLS: &str = "sec_uid, uid, nickname, home_url, aweme_count, last_update_ts, \
                    last_update_date, note, last_checked_at, unfollowed_at";
fn kind_filter(kind: &str, now: i64, sd: i64) -> (String, Vec<Value>) {
    let c = match kind {
        "stale" => "unfollowed_at IS NULL AND last_update_ts > 0 AND (? - last_update_ts)/86400 > ?",
        "active" => "unfollowed_at IS NULL AND last_update_ts > 0 AND (? - last_update_ts)/86400 <= ?",
        "error" => "unfollowed_at IS NULL AND (last_update_ts IS NULL OR last_update_ts <= 0) AND last_checked_at > 0",
        "pending" => "unfollowed_at IS NULL AND (last_update_ts IS NULL OR last_update_ts <= 0) AND (last_checked_at IS NULL OR last_checked_at <= 0)",
        "unfollowed" => "unfollowed_at IS NOT NULL",
        _ => "1=1",
    }; let p = if kind == "stale" || kind == "active" { vec![json!(now), json!(sd)] } else { vec![] }; (c.to_string(), p)
}
impl AppState {
    pub fn new(cfg: Config, db: Db) -> Self {
        AppState {
            settings_path: cfg.out_dir.join("app-settings.json"),
            log_path: cfg.out_dir.join("app.log"),
            cfg: RwLock::new(cfg), db: Mutex::new(db),
            progress: Mutex::new(ScanProgress::idle()), logs: Mutex::new(Vec::new()),
            paused: AtomicBool::new(false), stopped: AtomicBool::new(false), running: AtomicBool::new(false),
            logged_in: Mutex::new(None), self_sec_uid: Mutex::new(String::new()),
            locked: Mutex::new(HashSet::new()),
            unfollow: Mutex::new(UnfollowProgress::idle()), unfollow_stop: AtomicBool::new(false), verify_done: AtomicBool::new(false),
            notices: Mutex::new(Vec::new()), notice_seq: AtomicI64::new(0), notice_floor: AtomicI64::new(0),
            token: gen_token(),
        }
    }
    pub fn unfollow_ready(&self) -> bool {
        crate::douyin::load_template(&self.cfg().out_dir).is_some()
    }
    fn locked_path(&self) -> PathBuf { self.cfg().out_dir.join("locked.json") }
    pub fn load_locked(&self) {
        let Ok(text) = std::fs::read_to_string(self.locked_path()) else { return };
        if let Ok(v) = serde_json::from_str::<Vec<String>>(&text) { *self.locked.lock().unwrap() = v.into_iter().collect(); }
    }
    pub fn is_locked(&self, sec: &str) -> bool { self.locked.lock().unwrap().contains(sec) }
    pub fn set_locked(&self, sec: &str, locked: bool) -> bool {
        {
            let mut s = self.locked.lock().unwrap();
            if locked { s.insert(sec.to_string()); } else { s.remove(sec); }
            let list: Vec<&String> = s.iter().collect(); let _ = std::fs::write(self.locked_path(), serde_json::to_string(&list).unwrap_or_default());
        }
        locked
    }
    pub fn clear_locked(&self) {
        self.locked.lock().unwrap().clear(); let _ = std::fs::remove_file(self.locked_path());
    }
    pub fn notify(&self, level: &str, msg: &str) {
        let id = self.notice_seq.fetch_add(1, Ordering::SeqCst) + 1; let mut v = self.notices.lock().unwrap();
        v.push(json!({ "id": id, "level": level, "msg": msg, "at": now_sec() }));
        if v.len() > 50 { let n = v.len() - 50; v.drain(0..n); }
    }
    pub fn ack_notices(&self, upto: i64) {
        if upto > self.notice_floor.load(Ordering::SeqCst) { self.notice_floor.store(upto, Ordering::SeqCst); }
    }
    pub fn update_unfollow<F: FnOnce(&mut UnfollowProgress)>(&self, f: F) { f(&mut self.unfollow.lock().unwrap()); }
    pub fn update<F: FnOnce(&mut ScanProgress)>(&self, f: F) { f(&mut self.progress.lock().unwrap()); }
    pub fn cfg(&self) -> Config { self.cfg.read().unwrap().clone() }
    pub fn update_cfg<F: FnOnce(&mut Config)>(&self, f: F) { f(&mut self.cfg.write().unwrap()); }
    pub fn is_stopped(&self) -> bool { self.stopped.load(Ordering::SeqCst) }
    pub fn log(&self, msg: &str, level: &str) {
        let t = local_hhmmss(); println!("[{t}] {msg}");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.log_path) {
            use std::io::Write; let _ = writeln!(f, "[{t}] {msg}");
        }
        let mut logs = self.logs.lock().unwrap(); logs.push(LogEntry { t, msg: msg.to_string(), level: level.to_string() });
        if logs.len() > 400 { let n = logs.len() - 400; logs.drain(0..n); }
    }
    pub fn derive_rows(&self) -> Vec<Value> {
        let db = self.db.lock().unwrap(); let rows = db.query(&format!("SELECT {COLS} FROM accounts"), &[]).unwrap_or_default();
        let (now, sd) = (now_sec(), self.cfg().stale_days); let locked = self.locked.lock().unwrap(); rows.iter().map(|r| row_json(r, now, sd, &locked)).collect()
    }
    pub fn summary(&self) -> Value {
        let db = self.db.lock().unwrap(); let now = now_sec(); let sd = self.cfg().stale_days; let r = db.query(
            "SELECT \
               SUM(CASE WHEN unfollowed_at IS NULL THEN 1 ELSE 0 END), \
               SUM(CASE WHEN unfollowed_at IS NULL AND last_update_ts > 0 AND (? - last_update_ts)/86400 > ? THEN 1 ELSE 0 END), \
               SUM(CASE WHEN unfollowed_at IS NULL AND last_update_ts > 0 AND (? - last_update_ts)/86400 <= ? THEN 1 ELSE 0 END), \
               SUM(CASE WHEN unfollowed_at IS NULL AND (last_update_ts IS NULL OR last_update_ts <= 0) AND last_checked_at > 0 THEN 1 ELSE 0 END), \
               SUM(CASE WHEN unfollowed_at IS NULL AND (last_update_ts IS NULL OR last_update_ts <= 0) AND (last_checked_at IS NULL OR last_checked_at <= 0) THEN 1 ELSE 0 END), \
               SUM(CASE WHEN unfollowed_at IS NOT NULL THEN 1 ELSE 0 END) \
             FROM accounts",
            &[json!(now), json!(sd), json!(now), json!(sd)],
        ).unwrap_or_default(); let n = |i: usize| r.first().and_then(|row| row.get(i)).and_then(|v| v.as_str()).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0); json!({
            "total": n(0), "stale": n(1), "active": n(2), "error": n(3),
            "pending": n(4), "unfollowed": n(5),
            "lastScanAt": self.progress.lock().unwrap().started_at,
        })
    }
    pub fn query_rows(&self, kind: &str, kw: &str, limit: usize) -> (usize, Vec<Value>) {
        let db = self.db.lock().unwrap(); let now = now_sec(); let sd = self.cfg().stale_days; let (cond, mut params) = kind_filter(kind, now, sd); let kw = kw.trim();
        let mut where_sql = cond;
        if !kw.is_empty() {
            where_sql.push_str(" AND (nickname LIKE ? OR uid LIKE ?)"); let like = format!("%{kw}%"); params.push(json!(like)); params.push(json!(like));
        }
        let total = db.query_int(&format!("SELECT COUNT(*) FROM accounts WHERE {where_sql}"), &params) as usize; let mut p2 = params.clone();
        p2.push(json!(limit as i64)); let rows = db.query(
            &format!("SELECT {COLS} FROM accounts WHERE {where_sql} \
                      ORDER BY (unfollowed_at IS NOT NULL), (last_update_ts IS NULL), last_update_ts ASC LIMIT ?"),
            &p2,
        ).unwrap_or_default(); let locked = self.locked.lock().unwrap(); (total, rows.iter().map(|r| row_json(r, now, sd, &locked)).collect())
    }
    pub fn homepages(&self, kind: &str, kw: &str) -> Vec<String> {
        let db = self.db.lock().unwrap(); let (mut where_sql, mut params) = kind_filter(kind, now_sec(), self.cfg().stale_days); let kw = kw.trim();
        if !kw.is_empty() {
            where_sql.push_str(" AND (nickname LIKE ? OR uid LIKE ?)"); let like = format!("%{kw}%"); params.push(json!(like.clone())); params.push(json!(like));
        }
        db.query(&format!("SELECT home_url FROM accounts WHERE {where_sql}"), &params)
            .unwrap_or_default().into_iter()
            .filter_map(|r| r.into_iter().next().and_then(|v| v.as_str().map(str::to_string)))
            .filter(|u| !u.is_empty()).collect()
    }
    pub fn settings(&self) -> Value {
        let cfg = self.cfg(); json!({
            "staleDays": cfg.stale_days,
            "speed": speed_key(cfg.speed),
            "speedOptions": [
                {"key": "conservative", "label": "保守（最慢，最安全）"},
                {"key": "standard", "label": "标准（推荐）"},
                {"key": "fast", "label": "快速（风险较高）"},
            ],
            "outDir": cfg.out_dir.to_string_lossy(),
        })
    }
    pub fn save_settings(&self) {
        let cfg = self.cfg(); let v = json!({ "staleDays": cfg.stale_days, "speed": speed_key(cfg.speed) });
        let _ = std::fs::write(&self.settings_path, serde_json::to_string_pretty(&v).unwrap_or_default());
    }
    pub fn load_settings(&self) {
        let Ok(text) = std::fs::read_to_string(&self.settings_path) else { return }; let Ok(v) = serde_json::from_str::<Value>(&text) else { return };
        self.update_cfg(|cfg| {
            if let Some(n) = v.get("staleDays").and_then(Value::as_i64) { cfg.stale_days = n; }
            if let Some(s) = v.get("speed").and_then(Value::as_str) { cfg.apply_speed(Speed::parse(s)); }
        });
    }
    pub fn snapshot(&self) -> Value {
        let p = self.progress.lock().unwrap().clone(); let u = self.unfollow.lock().unwrap().clone(); let floor = self.notice_floor.load(Ordering::SeqCst);
        let logs: Vec<Value> = self.logs.lock().unwrap().iter()
            .map(|l| json!({ "t": l.t, "msg": l.msg, "level": l.level })).collect();
        json!({
            "login": { "loggedIn": *self.logged_in.lock().unwrap(),
                       "secUid": self.self_sec_uid.lock().unwrap().clone(), "logging": false },
            "scan": {
                "status": p.status, "phase": p.phase, "total": p.total, "checked": p.checked,
                "stale": p.stale, "active": p.active, "error": p.error,
                "currentAccount": p.current_account, "rate": p.rate, "etaSeconds": p.eta_seconds,
                "waitText": p.wait_text, "startedAt": p.started_at,
                "staleList": p.stale_list, "errorList": p.error_list,
            },
            "summary": self.summary(),
            "settings": self.settings(),
            "log": logs,
            "notices": self.notices.lock().unwrap().iter()
                .filter(|n| n.get("id").and_then(Value::as_i64).unwrap_or(0) > floor).cloned().collect::<Vec<_>>(),
            "unfollow": {
                "ready": self.unfollow_ready(), "status": u.status, "total": u.total,
                "done": u.done, "success": u.success, "failed": u.failed, "current": u.current,
                "waitText": u.wait_text, "etaSeconds": u.eta_seconds, "results": u.results,
                "template": crate::douyin::load_template(&self.cfg().out_dir)
                    .map(|t| crate::douyin::template_summary(&t)),
            },
        })
    }
}
fn speed_key(s: Speed) -> &'static str {
    match s { Speed::Conservative => "conservative", Speed::Standard => "standard", Speed::Fast => "fast" }
}
pub fn now_sec() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
pub fn day_str(ts: i64) -> String {
    let (y, m, d) = civil_from_days(ts.div_euclid(86400)); format!("{y:04}-{m:02}-{d:02}")
}
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468; let era = if z >= 0 { z } else { z - 146096 } / 146097; let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; let y = yoe as i64 + era * 400; let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153; let d = (doy - (153 * mp + 2) / 5 + 1) as u32; let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
fn local_hhmmss() -> String {
    let s = now_sec(); format!("{:02}:{:02}:{:02}", ((s / 3600) % 24 + 8) % 24, (s / 60) % 60, s % 60)
}
