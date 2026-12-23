//! 配置：默认值 + config.json 覆盖 + 速度档位预设。
//! 相对路径统一基于 exe 所在目录解析，不受启动时工作目录影响。
use std::path::{Path, PathBuf};
use serde_json::Value;

pub const MIN_STALE_DAYS: i64 = 1;
pub const MAX_STALE_DAYS: i64 = 3650;
pub const MAX_RECHECK_HOURS: u32 = 24 * 30;
pub const MAX_RETRY: u32 = 10;
pub const MIN_RETRY_WAIT_SEC: u64 = 60;
pub const MAX_RETRY_WAIT_SEC: u64 = 24 * 3600;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Speed { Conservative, Standard, Fast }
impl Speed {
    pub fn parse(s: &str) -> Speed {
        match s { "conservative" => Speed::Conservative, "fast" => Speed::Fast, _ => Speed::Standard }
    }
    pub fn label(self) -> &'static str {
        match self {
            Speed::Conservative => "保守（最慢，最安全）",
            Speed::Standard => "标准（推荐）",
            Speed::Fast => "快速（风险较高）",
        }
    }
}
#[derive(Clone, Debug)]
pub struct Config {
    pub out_dir: PathBuf,
    pub stale_days: i64,
    pub channel: String,
    pub headless: bool,
    pub port: u16,
    pub speed: Speed,
    pub recheck_hours: u32,
    pub retry_max: u32,
    pub retry_wait_sec: u64,
    pub batch_min: u32,
    pub batch_max: u32,
    pub batch_pause_min: u32,
    pub batch_pause_max: u32,
    pub long_rest: bool,
    pub rest_min: u32,
    pub rest_max: u32,
    pub rest_minutes_min: u32,
    pub rest_minutes_max: u32,
    pub delay_min: u64,
    pub delay_max: u64,
    /// 风控学习得到的主动休息间隔（0 表示尚未触发过风控，按速度档的 rest_min~rest_max 随机）
    pub risk_every: u32,
}
impl Default for Config {
    fn default() -> Self {
        Config {
            out_dir: PathBuf::from("./data"),
            stale_days: 60,
            channel: "msedge".into(),
            headless: true,
            port: 8799,
            speed: Speed::Standard,
            recheck_hours: 24,
            retry_max: 3,
            retry_wait_sec: 1800,
            batch_min: 50, batch_max: 100,
            batch_pause_min: 1, batch_pause_max: 3,
            long_rest: true,
            rest_min: 600, rest_max: 900,
            rest_minutes_min: 15, rest_minutes_max: 25,
            delay_min: 900, delay_max: 1500,
            risk_every: 0,
        }
    }
}
/// 相对路径基于 base（exe 所在目录）解析；绝对路径原样返回
pub fn resolve_path(base: &Path, p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    if pb.is_absolute() { pb } else { base.join(pb) }
}
fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_else(|| PathBuf::from("."))
}
impl Config {
    pub fn load() -> Config {
        let mut cfg = Config::default(); let base = exe_dir(); let mut out_set = false;
        for p in [base.join("config.json"), PathBuf::from("config.json")] {
            if let Ok(text) = std::fs::read_to_string(&p) {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    cfg.apply_json(&v); out_set = v.get("outDir").and_then(Value::as_str).is_some(); break;
                }
            }
        }
        for arg in std::env::args().skip(1) {
            if let Some(v) = arg.strip_prefix("--out=") {
                cfg.out_dir = resolve_path(&base, v); out_set = true;
            } else if let Some(v) = arg.strip_prefix("--port=") {
                if let Ok(p) = v.parse::<i64>() { cfg.port = clamp_port(p); }
            } else if let Some(v) = arg.strip_prefix("--speed=") { cfg.apply_speed(Speed::parse(v)); }
        }
        if !out_set { cfg.out_dir = base.join("data"); }
        cfg.apply_speed(cfg.speed); cfg
    }
    fn apply_json(&mut self, v: &Value) {
        let base = exe_dir();
        if let Some(s) = v.get("outDir").and_then(Value::as_str) { self.out_dir = resolve_path(&base, s); }
        if let Some(n) = v.get("staleDays").and_then(Value::as_i64) { self.stale_days = n.clamp(MIN_STALE_DAYS, MAX_STALE_DAYS); }
        if let Some(n) = v.get("port").and_then(Value::as_i64) { self.port = clamp_port(n); }
        if let Some(s) = v.get("speed").and_then(Value::as_str) { self.speed = Speed::parse(s); }
        if let Some(n) = v.get("recheckHours").and_then(Value::as_i64) { self.recheck_hours = n.clamp(1, MAX_RECHECK_HOURS as i64) as u32; }
        if let Some(n) = v.get("riskEvery").and_then(Value::as_i64) { self.risk_every = n.clamp(0, 1_000_000) as u32; }
        if let Some(b) = v.get("browser") {
            if let Some(s) = b.get("channel").and_then(Value::as_str) { self.channel = s.to_string(); }
            if let Some(h) = b.get("headless").and_then(Value::as_bool) { self.headless = h; }
        }
        if let Some(r) = v.get("retry") {
            if let Some(n) = r.get("maxRetry").and_then(Value::as_i64) { self.retry_max = n.clamp(0, MAX_RETRY as i64) as u32; }
            if let Some(n) = r.get("retryWaitSec").and_then(Value::as_i64) { self.retry_wait_sec = n.clamp(MIN_RETRY_WAIT_SEC as i64, MAX_RETRY_WAIT_SEC as i64) as u64; }
        }
    }
    pub fn apply_speed(&mut self, speed: Speed) {
        self.speed = speed; let (bm, bx, pm, px, lr, rmin, rmax, mmin, mmax, dmin, dmax) = match speed {
            Speed::Conservative => (20, 40, 8, 15, true, 300, 500, 25, 40, 1500, 2800),
            Speed::Standard => (40, 70, 5, 10, true, 600, 900, 15, 25, 900, 1500),
            Speed::Fast => (80, 150, 2, 5, true, 1200, 1800, 10, 20, 300, 600),
        }; self.batch_min = bm; self.batch_max = bx; self.batch_pause_min = pm; self.batch_pause_max = px; self.long_rest = lr; self.rest_min = rmin;
        self.rest_max = rmax; self.rest_minutes_min = mmin; self.rest_minutes_max = mmax; self.delay_min = dmin; self.delay_max = dmax;
    }
}
fn clamp_port(n: i64) -> u16 { n.clamp(1, 65535) as u16 }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relative_out_dir_resolves_against_base() {
        let base = Path::new("C:/app");
        assert_eq!(resolve_path(base, "./data"), Path::new("C:/app/./data"));
        assert_eq!(resolve_path(base, "D:/dy/data"), Path::new("D:/dy/data"));
    }
    #[test]
    fn json_values_are_clamped() {
        let mut cfg = Config::default();
        cfg.apply_json(&serde_json::json!({
            "staleDays": 999999, "port": 70000, "recheckHours": 0,
            "retry": { "maxRetry": 99, "retryWaitSec": 1 }
        }));
        assert_eq!(cfg.stale_days, MAX_STALE_DAYS);
        assert_eq!(cfg.port, 65535);
        assert_eq!(cfg.recheck_hours, 1);
        assert_eq!(cfg.retry_max, MAX_RETRY);
        assert_eq!(cfg.retry_wait_sec, MIN_RETRY_WAIT_SEC);
        cfg.apply_json(&serde_json::json!({ "staleDays": -5, "port": -1 }));
        assert_eq!(cfg.stale_days, MIN_STALE_DAYS);
        assert_eq!(cfg.port, 1);
    }
}
