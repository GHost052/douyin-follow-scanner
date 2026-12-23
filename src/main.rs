//! 抖音关注清理助手 —— 轻量原生桌面应用。
//!
//! 分层（依赖方向自上而下，无环）：
//!   base   （L0）工具函数、配置
//!   infra  （L1）SQLite、CDP 浏览器封装
//!   domain （L2）抖音会话 / 关注列表闸门 / 取关模板
//!   app    （L3）共享状态、扫描与取关编排、报告、本地 HTTP 服务
//!   main         组装入口与窗口
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod app;
mod base;
mod domain;
mod infra;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::window::WindowBuilder;
use wry::WebViewBuilder;
#[cfg(windows)]
use wry::WebViewBuilderExtWindows;

use app::state::AppState;
use base::config::Config;
use base::util::lock;
use infra::{cdp, db};

/// panic 时写一份到临时目录，避免 release（panic = "abort"）下无迹可查
fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = format!("[{:?}] {}\n", std::time::SystemTime::now(), info);
        let path = std::env::temp_dir().join("douyin-follow-cleaner-panic.log");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            use std::io::Write; let _ = f.write_all(msg.as_bytes());
        }
        eprintln!("{msg}");
        prev(info);
    }));
}
fn main() {
    install_panic_hook();
    let cfg = Config::load();
    if std::fs::create_dir_all(&cfg.out_dir).is_err() {
        eprintln!("无法创建数据目录：{}", cfg.out_dir.display());
    }
    let db_path = cfg.out_dir.join("douyin_accounts.db");
    let db = match db::Db::open(&db_path.to_string_lossy()) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("打开数据库失败：{e}"); std::process::exit(1);
        }
    };
    let state = Arc::new(AppState::new(cfg, db));
    state.load_settings(); state.load_locked(); state.reload_template(); state.load_uf_queue();
    state.log("抖音关注清理助手已启动", "ok");
    state.log(&format!("数据目录：{}", state.cfg().out_dir.display()), "");
    let port = app::server::start(Arc::clone(&state));
    if port == 0 {
        state.log("界面服务启动失败，退出", "err"); return;
    }
    run_window(state, port);
}
fn run_window(state: Arc<AppState>, port: u16) {
    let event_loop = EventLoop::new(); let window = WindowBuilder::new()
        .with_title("抖音关注清理助手")
        .with_inner_size(LogicalSize::new(1320.0, 860.0))
        .with_min_inner_size(LogicalSize::new(960.0, 640.0))
        .build(&event_loop)
        .expect("创建窗口失败");
    let url = format!("http://127.0.0.1:{port}/"); let webview_data = state.cfg().out_dir.join("webview2");
    if let Err(e) = std::fs::create_dir_all(&webview_data) {
        state.log(&format!("创建 WebView2 数据目录失败：{e}"), "err");
    }
    state.log(&format!("正在打开窗口：{url}"), ""); let mut web_context = wry::WebContext::new(Some(webview_data));
    let mut builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_url(&url);
    if let Ok(debug_port) = std::env::var("DYC_DEBUG_PORT") {
        builder = builder.with_additional_browser_args(format!("--remote-debugging-port={debug_port}")); state.log(&format!("已开启调试端口 {debug_port}"), "warn");
    }
    let built = builder.build(&window);
    if let Err(e) = built {
        state.log(&format!("创建 WebView 失败：{e}"), "err"); eprintln!("创建 WebView 失败：{e}"); eprintln!("请确认系统已安装 Microsoft Edge WebView2 运行时（Windows 10/11 通常已内置）。");
        std::process::exit(1);
    }
    state.log("窗口已创建", "ok"); event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait; let _ = &web_context; // 保持 WebContext 存活
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            state.log("正在退出，清理浏览器进程与资源…", "");
            state.stopped.store(true, Ordering::SeqCst); state.paused.store(false, Ordering::SeqCst); state.unfollow_stop.store(true, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(300));
            { let db = lock(&state.db); let _ = db.exec("PRAGMA wal_checkpoint(TRUNCATE)"); }
            cdp::cleanup_all(&state.cfg().out_dir);
            state.log("已清理进程与资源，退出", "ok");
            std::process::exit(0);
        }
    });
}
