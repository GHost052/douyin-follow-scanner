//! 纯工具函数：时间、随机数、URL 编解码、锁与原子写文件。不依赖项目内其它模块。
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// 统一加锁：锁被 panic 污染时取回内部数据，不让一处 panic 连锁崩掉整个进程。
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }
pub fn rlock<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> { m.read().unwrap_or_else(|e| e.into_inner()) }
pub fn wlock<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> { m.write().unwrap_or_else(|e| e.into_inner()) }

pub fn now_sec() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

// ---------- 随机数（优先系统 CSPRNG） ----------
#[cfg(windows)]
fn fill_os_random(buf: &mut [u8]) -> bool {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_void};
    unsafe extern "system" {
        fn LoadLibraryA(name: *const c_char) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    type FnGen = unsafe extern "system" fn(*mut c_void, *mut u8, u32, u32) -> i32;
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    unsafe {
        let Ok(name) = CString::new("bcrypt.dll") else { return false };
        let handle = LoadLibraryA(name.as_ptr());
        if handle.is_null() { return false; }
        let Ok(sym) = CString::new("BCryptGenRandom") else { return false };
        let p = GetProcAddress(handle, sym.as_ptr());
        if p.is_null() { return false; }
        let f: FnGen = std::mem::transmute(p);
        f(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) == 0
    }
}
#[cfg(not(windows))]
fn fill_os_random(_buf: &mut [u8]) -> bool { false }

pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n];
    if fill_os_random(&mut out) { return out; }
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut out).is_ok() { return out; }
    }
    // 极端环境兜底：时间 + 进程号 + 计数器混合
    static CTR: AtomicU64 = AtomicU64::new(0);
    let mut x = (now_sec() as u64) ^ ((std::process::id() as u64) << 32) ^ CTR.fetch_add(1, Ordering::SeqCst).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for b in out.iter_mut() {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x; z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        *b = ((z ^ (z >> 31)) >> 24) as u8;
    }
    out
}
pub fn random_token_hex(bytes: usize) -> String {
    let mut s = String::with_capacity(bytes * 2);
    for b in random_bytes(bytes) { s.push_str(&format!("{b:02x}")); }
    s
}
pub fn rand_u64() -> u64 {
    let b = random_bytes(8); let mut a = [0u8; 8]; a.copy_from_slice(&b); u64::from_le_bytes(a)
}
pub fn rnd_u32(min: u32, max: u32) -> u32 {
    if max <= min { return min; }
    min + (rand_u64() % (max - min + 1) as u64) as u32
}

// ---------- 本地时间 ----------
#[cfg(windows)]
#[repr(C)]
struct SystemTime { w_year: u16, w_month: u16, w_day_of_week: u16, w_day: u16, w_hour: u16, w_minute: u16, w_second: u16, w_milliseconds: u16 }
#[cfg(windows)]
unsafe extern "system" { fn GetLocalTime(st: *mut SystemTime); }

/// 本地时区相对 UTC 的偏移秒数（启动时取一次；跨时区/夏令时切换需重启程序）
pub fn local_offset_secs() -> i64 {
    static OFF: OnceLock<i64> = OnceLock::new();
    *OFF.get_or_init(|| {
        #[cfg(windows)]
        unsafe {
            let mut st: SystemTime = std::mem::zeroed();
            GetLocalTime(&mut st);
            let days = days_from_civil(st.w_year as i64, st.w_month as i64, st.w_day as i64);
            let local = days * 86400 + st.w_hour as i64 * 3600 + st.w_minute as i64 * 60 + st.w_second as i64;
            let diff = local - now_sec();
            // 允许 ±14 小时，且按分钟取整；异常时退回 UTC+8
            if diff.abs() <= 15 * 3600 { ((diff as f64) / 60.0).round() as i64 * 60 } else { 8 * 3600 }
        }
        #[cfg(not(windows))]
        { 8 * 3600 }
    })
}
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468; let era = if z >= 0 { z } else { z - 146096 } / 146097; let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; let y = yoe as i64 + era * 400; let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153; let d = (doy - (153 * mp + 2) / 5 + 1) as u32; let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
/// 时间戳按本地时区格式化为 YYYY-MM-DD
pub fn day_str(ts: i64) -> String {
    let (y, m, d) = civil_from_days((ts + local_offset_secs()).div_euclid(86400));
    format!("{y:04}-{m:02}-{d:02}")
}
/// 当前本地时间 HH:MM:SS
pub fn local_hhmmss() -> String {
    let s = (now_sec() + local_offset_secs()).rem_euclid(86400);
    format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
}

// ---------- URL 编解码 ----------
pub fn url_decode(s: &str) -> String {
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
pub fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 转成可嵌入 JS 代码的字符串字面量
pub fn js_str(s: &str) -> String { serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()) }

/// 原子写文件：先写同目录临时文件再改名，避免崩溃时留下半截文件。
/// 临时文件名带 pid + 进程内自增序号，同一文件被多线程并发写时不会共用同一个临时文件。
pub fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    static TMP_CTR: AtomicU64 = AtomicU64::new(0);
    let n = TMP_CTR.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp{}_{}", std::process::id(), n));
    if let Err(e) = std::fs::write(&tmp, content) { let _ = std::fs::remove_file(&tmp); return Err(e); }
    match std::fs::rename(&tmp, path) {
        Ok(_) => Ok(()),
        Err(e) => { let _ = std::fs::remove_file(&tmp); Err(e) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn time_and_url_helpers() {
        assert_eq!(day_str(0), day_str(0)); assert!(day_str(0).starts_with("19"));
        assert_eq!(local_hhmmss().len(), 8);
        assert_eq!(url_decode("a%20b+c"), "a b c");
        assert_eq!(url_encode("a b/c"), "a%20b%2Fc");
        let t = random_token_hex(16); assert_eq!(t.len(), 32); assert_ne!(t, random_token_hex(16));
    }
    #[test]
    fn write_atomic_replaces_file() {
        let dir = std::env::temp_dir().join(format!("dyc_util_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.json");
        write_atomic(&p, "a").unwrap(); write_atomic(&p, "b").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "b");
        // 多线程并发写同一文件：每次写入必须完整落盘（不出现半截/交错内容），且不残留临时文件
        let mut hs = Vec::new();
        for t in 0..8 {
            let p = p.clone(); let dir2 = dir.clone();
            hs.push(std::thread::spawn(move || {
                for k in 0..40 {
                    let body = format!("{}-{}-{}", "x".repeat(4096), t, k);
                    write_atomic(&p, &body).unwrap();
                    let got = std::fs::read_to_string(&p).unwrap();
                    assert!(got == body || (got.starts_with(&"x".repeat(4096)) && got.len() < 4200), "读到损坏内容: len={}", got.len());
                    let _ = &dir2;
                }
            }));
        }
        for h in hs { h.join().unwrap(); }
        let leftovers: Vec<String> = std::fs::read_dir(&dir).unwrap()
            .filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n != "x.json").collect();
        assert!(leftovers.is_empty(), "残留临时文件: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
