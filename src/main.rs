//! 进程入口：CLI 分派、日志初始化、守护进程/联调工具启动。

mod cli;
mod config;
mod daemon;
mod dbus;
mod fake_sni;
mod logging;
mod overlay;
mod pixmap;
mod sni;
mod ui;
mod x11;
mod zvutil;

use std::future::Future;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use clap::Parser;
use tracing::{info, warn};

use crate::config::Config;

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::from(1)
        }
    }
}

fn real_main() -> Result<ExitCode> {
    let cli = cli::Cli::parse();

    if let Some(cli::Command::FakeSni { id }) = cli.command {
        fake_sni::run(id)?;
        return Ok(ExitCode::SUCCESS);
    }

    let loaded = match config::load(cli.config.as_deref()) {
        Ok(loaded) => loaded,
        Err(e) => {
            // 与 Python 版一致：配置错误以退出码 2 结束
            eprintln!("{e:#}");
            return Ok(ExitCode::from(2));
        }
    };
    let cfg = loaded.config.clone();

    if cli.print_config {
        println!("{}", serde_json::to_string_pretty(&cfg.as_value())?);
        return Ok(ExitCode::SUCCESS);
    }

    if cli.status || cli.quit {
        let method = if cli.quit { "Quit" } else { "Status" };
        match block_on(call_control(method)) {
            Ok(reply) => {
                if cli.quit {
                    println!("已请求退出");
                } else {
                    let text = reply.body().deserialize::<String>().unwrap_or_default();
                    println!("{text}");
                }
                return Ok(ExitCode::SUCCESS);
            }
            Err(e) => {
                eprintln!("守护进程未运行或不可达: {e}");
                return Ok(ExitCode::from(1));
            }
        }
    }

    if cli.test {
        match block_on(call_control("Test")) {
            Ok(reply) => {
                let ok = reply.body().deserialize::<bool>().unwrap_or(false);
                println!(
                    "已由运行中的守护进程发送测试通知: {}",
                    if ok {
                        "成功"
                    } else {
                        "未投递（可能处于勿扰）"
                    }
                );
                return Ok(ExitCode::SUCCESS);
            }
            Err(_) => {
                // 守护进程未运行：就地发一条测试通知
                setup_logging(&cfg, &loaded);
                run_daemon(cfg, true)?;
                return Ok(ExitCode::SUCCESS);
            }
        }
    }

    setup_logging(&cfg, &loaded);
    run_daemon(cfg, false)?;
    Ok(ExitCode::SUCCESS)
}

fn setup_logging(cfg: &Config, loaded: &config::Loaded) {
    let path = cfg.log_to_file.then(config::log_file_path);
    logging::init(cfg.log_level_filter(), path);
    if !loaded.unknown_keys.is_empty() {
        warn!(
            "配置文件含未知键（已忽略）: {}",
            loaded.unknown_keys.join(", ")
        );
    }
    info!(
        "配置文件: {}",
        if loaded.exists {
            loaded.path.display().to_string()
        } else {
            "(默认)".to_string()
        }
    );
}

async fn call_control(method: &str) -> zbus::Result<zbus::Message> {
    let conn = zbus::Connection::session().await?;
    conn.call_method(
        Some(dbus::BUS_NAME),
        dbus::OBJ_PATH,
        Some(dbus::IFACE),
        method,
        &(),
    )
    .await
}

fn block_on<F: Future>(fut: F) -> F::Output {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("创建 tokio 运行时失败");
    rt.block_on(fut)
}

/// 主线程跑 glib 主循环（GTK 横幅也在这里），worker 线程跑 tokio + zbus。
fn run_daemon(cfg: Config, inline: bool) -> Result<()> {
    let (ui_tx, ui_rx) = async_channel::unbounded();
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let overlay_ready = Arc::new(AtomicBool::new(false));

    // GTK 必须在主线程初始化；worker 只通过 ui_tx 发指令。
    let overlay = if overlay::init() {
        overlay_ready.store(true, std::sync::atomic::Ordering::Relaxed);
        let tx = cmd_tx.clone();
        Some(overlay::Overlay::new(cfg.clone(), move || {
            let _ = tx.send(daemon::Cmd::Activated);
        }))
    } else {
        None
    };

    let main_loop = glib::MainLoop::new(None, false);

    // UI 指令消费
    {
        let ml = main_loop.clone();
        glib::MainContext::default().spawn_local(async move {
            let overlay = overlay;
            while let Ok(cmd) = ui_rx.recv().await {
                match cmd {
                    ui::UiCommand::Quit => {
                        if let Some(ov) = &overlay {
                            ov.handle(ui::UiCommand::Hide { immediate: true });
                        }
                        ml.quit();
                        break;
                    }
                    other => {
                        if let Some(ov) = &overlay {
                            ov.handle(other);
                        }
                    }
                }
            }
        });
    }

    // SIGINT / SIGTERM -> 退出；SIGHUP 忽略（关闭终端不带走进程）
    for signum in [libc::SIGINT, libc::SIGTERM] {
        let tx = cmd_tx.clone();
        glib::source::unix_signal_add_local(signum, move || {
            let _ = tx.send(daemon::Cmd::Quit);
            glib::ControlFlow::Continue
        });
    }
    // SAFETY: 仅把 SIGHUP 设为忽略，无内存安全风险。
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }

    let worker_ui = ui_tx.clone();
    let worker = std::thread::Builder::new()
        .name("wechat-notify-worker".to_string())
        .spawn(move || -> Result<()> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let result = rt.block_on(daemon::run_worker(
                cfg,
                worker_ui.clone(),
                overlay_ready,
                cmd_tx,
                cmd_rx,
                inline,
            ));
            // 无论成功失败都让主线程退出
            let _ = worker_ui.try_send(ui::UiCommand::Quit);
            result
        })?;

    main_loop.run();

    match worker.join() {
        Ok(result) => result,
        Err(_) => Err(anyhow!("worker 线程崩溃")),
    }
}
