//! 配置：默认值 + config.json 覆盖 + 速度档位预设。
use std::path::PathBuf;
use serde_json::Value;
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
    pub list_retry_wait_sec: u64,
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
            list_retry_wait_sec: 1800,
            batch_min: 50, batch_max: 100,
            batch_pause_min: 1, batch_pause_max: 5,
            long_rest: true,
            rest_min: 800, rest_max: 950,
            rest_minutes_min: 50, rest_minutes_max: 75,
            delay_min: 150, delay_max: 400,
        }
    }
}
impl Config {
    pub fn load() -> Config {
        let mut cfg = Config::default(); let mut out_set = false;
        for p in [
            std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("config.json"))),
            Some(PathBuf::from("config.json")),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(text) = std::fs::read_to_string(&p) {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    cfg.apply_json(&v); out_set = v.get("outDir").is_some(); break;
                }
            }
        }
        for arg in std::env::args().skip(1) {
            if let Some(v) = arg.strip_prefix("--out=") {
                cfg.out_dir = PathBuf::from(v); out_set = true;
            } else if let Some(v) = arg.strip_prefix("--port=") {
                if let Ok(p) = v.parse() { cfg.port = p; }
            } else if let Some(v) = arg.strip_prefix("--speed=") { cfg.speed = Speed::parse(v); }
        }
        if !out_set {
            if let Some(d) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) { cfg.out_dir = d.join("data"); }
        }
        cfg.apply_speed(cfg.speed); cfg
    }
    fn apply_json(&mut self, v: &Value) {
        if let Some(s) = v.get("outDir").and_then(Value::as_str) { self.out_dir = PathBuf::from(s); }
        if let Some(n) = v.get("staleDays").and_then(Value::as_i64) { self.stale_days = n; }
        if let Some(n) = v.get("port").and_then(Value::as_u64) { self.port = n as u16; }
        if let Some(s) = v.get("speed").and_then(Value::as_str) { self.speed = Speed::parse(s); }
        if let Some(n) = v.get("recheckHours").and_then(Value::as_u64) { self.recheck_hours = n.max(1) as u32; }
        if let Some(b) = v.get("browser") {
            if let Some(s) = b.get("channel").and_then(Value::as_str) { self.channel = s.to_string(); }
            if let Some(h) = b.get("headless").and_then(Value::as_bool) { self.headless = h; }
        }
        if let Some(r) = v.get("retry") {
            if let Some(n) = r.get("maxRetry").and_then(Value::as_u64) { self.retry_max = n as u32; }
            if let Some(n) = r.get("retryWaitSec").and_then(Value::as_u64) { self.retry_wait_sec = n; }
        }
    }
    pub fn apply_speed(&mut self, speed: Speed) {
        self.speed = speed; let (bm, bx, pm, px, lr, rmin, rmax, mmin, mmax, dmin, dmax) = match speed {
            Speed::Conservative => (25, 50, 3, 8, true, 500, 650, 60, 90, 300, 800),
            Speed::Standard => (50, 100, 1, 3, true, 1500, 2000, 20, 30, 120, 300),
            Speed::Fast => (100, 200, 0, 1, false, 800, 950, 10, 20, 50, 150),
        }; self.batch_min = bm; self.batch_max = bx; self.batch_pause_min = pm; self.batch_pause_max = px; self.long_rest = lr; self.rest_min = rmin;
        self.rest_max = rmax; self.rest_minutes_min = mmin; self.rest_minutes_max = mmax; self.delay_min = dmin; self.delay_max = dmax;
    }
}
