//! 取关任务执行：从持久化队列逐个取出目标、按随机间隔执行、更新进度与 ETA。
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use serde_json::Value;
use crate::base::util::{lock, now_sec, rand_u64};
use crate::domain::douyin;
use crate::app::state::AppState;

const UF_BASE_MIN_MS: u64 = 3_000;
const UF_BASE_SPAN_MS: u64 = 5_001;
const UF_EXTRA_MIN_MS: u64 = 10_000;
const UF_EXTRA_SPAN_MS: u64 = 10_001;
const UF_EXTRA_EVERY: i64 = 10;

pub fn estimate_unfollow_eta(rest: i64, done: i64, elapsed_ms: f64) -> i64 {
    if rest <= 0 { return 0; }
    let avg_base = (UF_BASE_MIN_MS as f64 + (UF_BASE_MIN_MS + UF_BASE_SPAN_MS - 1) as f64) / 2.0;
    let avg_extra = (UF_EXTRA_MIN_MS as f64 + (UF_EXTRA_MIN_MS + UF_EXTRA_SPAN_MS - 1) as f64) / 2.0;
    let theory = rest as f64 * avg_base + (rest / UF_EXTRA_EVERY) as f64 * avg_extra;
    let per = if done >= 3 && elapsed_ms > 0.0 { elapsed_ms / done as f64 } else { avg_base + avg_extra / UF_EXTRA_EVERY as f64 };
    (theory.max(rest as f64 * per) / 1000.0).round() as i64
}
pub fn fmt_eta(secs: i64) -> String {
    let s = secs.max(0); let (h, m) = (s / 3600, (s % 3600) / 60);
    if h > 0 { format!("{h}时{m}分") } else if m > 0 { format!("{m}分") } else { format!("{s}秒") }
}
fn wait_ms(state: &Arc<AppState>, ms: u64) {
    for _ in 0..(ms / 200).max(1) {
        if state.unfollow_stop.load(Ordering::SeqCst) { return; }
        thread::sleep(Duration::from_millis(200));
    }
}
pub fn run_unfollow(state: Arc<AppState>) {
    let cfg = state.cfg(); let mut session = match douyin::open_session(&cfg, true, |m, l| state.log(m, l), Duration::from_secs(60), None) {
        Ok(s) => s,
        Err(e) => {
            state.log(&format!("取关失败：{e}"), "err"); state.notify("err", &format!("取关失败：{e}")); state.update_unfollow(|p| p.status = "error".into()); return;
        }
    };
    let Some(tpl) = douyin::load_template(&cfg.out_dir) else {
        state.log("没有可用的取关模板", "err"); state.notify("err", "没有可用的取关模板，请到「设置」里重新录制"); state.update_unfollow(|p| p.status = "error".into()); session.close(); return;
    };
    let (mut ok, mut bad, mut i) = (0i64, 0i64, 0i64); let t0 = Instant::now();
    while !state.unfollow_stop.load(Ordering::SeqCst) {
        let Some((uid, sec)) = state.uf_queue_pop() else { break };
        i += 1;
        state.update_unfollow(|p| p.current = sec.clone());
        match douyin::do_unfollow(&session.page, &tpl, &uid, &sec) {
            Ok(v) => {
                if v.get("blocked").and_then(Value::as_bool).unwrap_or(false) {
                    bad += 1; state.log(&format!("触发风控，立即停止取关（已完成 {} 个）", i - 1), "err");
                    state.notify("err", &format!("取关触发风控，已立即停止（完成 {} 个）", i - 1));
                    state.unfollow_stop.store(true, Ordering::SeqCst); break;
                }
                if v.get("status_code").and_then(Value::as_i64).unwrap_or(-1) == 0 {
                    ok += 1; state.log(&format!("[{i}/{}] 取关成功", i), "ok"); lock(&state.db).mark_unfollowed(&sec, now_sec());
                } else {
                    bad += 1; let sc = v.get("status_code").and_then(Value::as_i64).unwrap_or(-1);
                    state.log(&format!("[{i}] 取关失败（接口码 {sc}）"), "warn");
                }
            }
            Err(e) => {
                bad += 1; state.log(&format!("[{i}] 取关出错：{e}"), "warn");
            }
        }
        let rest = state.uf_queue_len(); let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let eta = estimate_unfollow_eta(rest, i, elapsed_ms);
        state.update_unfollow(|p| { p.done = i; p.success = ok; p.failed = bad; p.eta_seconds = Some(eta); });
        if rest > 0 {
            let base = UF_BASE_MIN_MS + rand_u64() % UF_BASE_SPAN_MS;
            let extra = if i % UF_EXTRA_EVERY == 0 { UF_EXTRA_MIN_MS + rand_u64() % UF_EXTRA_SPAN_MS } else { 0 };
            let wait = base + extra;
            state.update_unfollow(|p| {
                p.wait_text = if extra > 0 {
                    format!("已完成 {} 个，长休息 {} 秒…｜预计剩余 {}", i, wait / 1000, fmt_eta(eta))
                } else {
                    format!("间隔 {} 秒后继续…｜预计剩余 {}", wait / 1000, fmt_eta(eta))
                };
            });
            wait_ms(&state, wait); state.update_unfollow(|p| p.wait_text.clear());
        }
    }
    session.close();
    let remaining = state.uf_queue_len();
    state.update_unfollow(|p| {
        p.status = "done".into(); p.current.clear(); p.wait_text.clear(); p.eta_seconds = Some(0);
    });
    state.log(&format!("取关结束：成功 {ok}，失败 {bad}｜剩余 {remaining} 个"), if bad > 0 { "warn" } else { "ok" });
    if bad > 0 && ok == 0 {
        state.notify("err", &format!("取关全部失败（{bad} 个）。若反复失败，可能是录制到的请求已失效，请到「设置」重新录制。"));
    } else if bad > 0 {
        state.notify("warn", &format!("取关结束：成功 {ok} 个，失败 {bad} 个"));
    }
}

#[cfg(test)]
mod tests {
    use super::estimate_unfollow_eta;
    #[test]
    fn eta_formula() {
        assert_eq!(estimate_unfollow_eta(10, 0, 0.0), 70); assert_eq!(estimate_unfollow_eta(100, 0, 0.0), 700); assert_eq!(estimate_unfollow_eta(1, 0, 0.0), 7);
        assert_eq!(estimate_unfollow_eta(9, 0, 0.0), 63); assert_eq!(estimate_unfollow_eta(0, 100, 10_000.0), 0);
        assert_eq!(estimate_unfollow_eta(10, 10, 200_000.0), 200);
    }
}
