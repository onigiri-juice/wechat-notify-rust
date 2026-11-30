//! 策略层：把 SNI 闪烁事件变成通知/横幅，并承载 D-Bus 控制指令。
//!
//! 与 Python 版 `daemon.py` 一一对应，但由于 worker 是单线程顺序执行，
//! 不需要 Python 版的 `_delivering` / `_ticking` 重入保护。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use futures_util::TryStreamExt;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::message::Type as MessageType;
use zbus::{Connection, MatchRule, Message, MessageStream};

use crate::config::{Config, VERSION};
use crate::dbus::control::{Control, IconInfo, Snapshot};
use crate::dbus::notifier::{Notifier, NotifierEvent};
use crate::dbus::{BUS_NAME, OBJ_PATH};
use crate::sni::state::{SniEvent, SniState};
use crate::sni::{SniTracker, TrackerEvent};
use crate::ui::UiCommand;
use crate::x11::{self, X11};

/// 控制接口/信号处理投递到 worker 的指令。
pub enum Cmd {
    Test(oneshot::Sender<bool>),
    Quit,
    /// 横幅被点击：先隐藏，再唤起微信
    Activated,
}

pub struct Daemon {
    cfg: Config,
    tracker: SniTracker,
    notifier: Notifier,
    x11: Option<X11>,
    ui_tx: async_channel::Sender<UiCommand>,
    snapshot: Arc<RwLock<Snapshot>>,
    overlay_ready: Arc<AtomicBool>,
    /// 保持发送端存活，避免 cmd_rx 因无人发送而立刻返回 None
    _cmd_tx: mpsc::UnboundedSender<Cmd>,

    // ---- 运行态
    dnd: bool,
    fullscreen: bool,
    suppressed_active: bool,
    pending_dnd: bool,
    deliver_count: u32,
    last_notify: Option<Instant>,
    last_policy_tick: Instant,
    last_error: String,
    quit: bool,
}

impl Daemon {
    #[allow(clippy::too_many_arguments)]
    fn new(
        conn: Connection,
        cfg: Config,
        ui_tx: async_channel::Sender<UiCommand>,
        cmd_tx: mpsc::UnboundedSender<Cmd>,
        overlay_ready: Arc<AtomicBool>,
        snapshot: Arc<RwLock<Snapshot>>,
    ) -> Self {
        let tracker = SniTracker::new(conn.clone(), &cfg);
        let notifier = Notifier::new(conn, &cfg);
        let x11 = if x11::is_x11() {
            match X11::connect() {
                Ok(c) => Some(c),
                Err(e) => {
                    warn!("X11 不可用：{e}（前台静默/全屏判定禁用）");
                    None
                }
            }
        } else {
            None
        };
        Self {
            cfg,
            tracker,
            notifier,
            x11,
            ui_tx,
            snapshot,
            overlay_ready,
            _cmd_tx: cmd_tx,
            dnd: false,
            fullscreen: false,
            suppressed_active: false,
            pending_dnd: false,
            deliver_count: 0,
            last_notify: None,
            last_policy_tick: Instant::now(),
            last_error: String::new(),
            quit: false,
        }
    }

    // ---------------------------------------------------------------- 主循环

    async fn run(
        mut self,
        mut signals: MessageStream,
        mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    ) -> Result<()> {
        let events = self.tracker.scan().await;
        self.apply(events).await;
        match self.tracker.item() {
            Some(item) => info!("已找到托盘项 pid={:?}", item.pid),
            None => info!("尚未找到微信托盘项（微信未运行？），等待其注册…"),
        }
        self.publish();

        let mut gap = tokio::time::interval(Duration::from_millis(300));
        gap.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        while !self.quit {
            let fetch_wait = fetch_wait(self.tracker.fetch_due());
            tokio::select! {
                biased;
                cmd = cmd_rx.recv() => match cmd {
                    Some(Cmd::Test(tx)) => {
                        let ok = self.deliver("test").await;
                        let _ = tx.send(ok);
                    }
                    Some(Cmd::Quit) | None => self.quit = true,
                    Some(Cmd::Activated) => self.activate().await,
                },
                msg = signals.try_next() => match msg {
                    Ok(Some(msg)) => self.on_message(msg).await,
                    Ok(None) => break,
                    Err(e) => {
                        warn!("D-Bus 信号流中断: {e}");
                        break;
                    }
                },
                _ = fetch_wait => {
                    let events = self.tracker.do_fetch().await;
                    self.apply(events).await;
                }
                _ = gap.tick() => self.on_tick().await,
            }
            self.publish();
        }

        self.shutdown().await;
        Ok(())
    }

    /// `--test` 且守护进程未运行时的就地测试：发一条通知，6 秒后退出。
    async fn run_inline(mut self, mut signals: MessageStream) -> Result<()> {
        let events = self.tracker.scan().await;
        self.apply(events).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.deliver_with("test", true).await;
        println!(
            "测试通知已提交；全屏横幅={}",
            if self.fullscreen { "是" } else { "否" }
        );

        let start = Instant::now();
        let mut gap = tokio::time::interval(Duration::from_millis(300));
        gap.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut hidden = false;
        while start.elapsed() < Duration::from_secs(6) {
            tokio::select! {
                _ = gap.tick() => {
                    let now = Instant::now();
                    let events = self.tracker.gap_tick(now);
                    self.apply(events).await;
                    if let Some(due) = self.tracker.second_sample_due() {
                        if now >= due {
                            let events = self.tracker.do_second_sample(now).await;
                            self.apply(events).await;
                        }
                    }
                    if !hidden && start.elapsed() >= Duration::from_secs(3) {
                        let _ = self.ui_tx.try_send(UiCommand::Hide { immediate: false });
                        hidden = true;
                    }
                }
                msg = signals.try_next() => {
                    if let Ok(Some(msg)) = msg {
                        self.on_message(msg).await;
                    }
                }
            }
        }
        let _ = self.ui_tx.try_send(UiCommand::Hide { immediate: true });
        self.notifier.close().await;
        Ok(())
    }

    async fn shutdown(mut self) {
        info!("退出：共投递通知 {} 次", self.deliver_count);
        let _ = self.ui_tx.try_send(UiCommand::Hide { immediate: true });
        self.notifier.close().await;
    }

    // ---------------------------------------------------------------- 事件

    async fn on_message(&mut self, msg: Message) {
        let events = self.tracker.handle_message(&msg).await;
        self.apply(events).await;
        if let Some(event) = self.notifier.handle_signal(&msg) {
            if matches!(event, NotifierEvent::Action(_)) {
                self.activate().await;
            }
        }
    }

    async fn on_tick(&mut self) {
        let now = Instant::now();
        let events = self.tracker.gap_tick(now);
        self.apply(events).await;

        if let Some(due) = self.tracker.second_sample_due() {
            if now >= due {
                let events = self.tracker.do_second_sample(now).await;
                self.apply(events).await;
            }
        }
        if self.tracker.tooltip_due() {
            let events = self.tracker.do_tooltip().await;
            self.apply(events).await;
        }
        if now.duration_since(self.last_policy_tick) >= self.poll_interval() {
            self.last_policy_tick = now;
            self.policy_tick().await;
        }
    }

    async fn apply(&mut self, events: Vec<TrackerEvent>) {
        for event in events {
            match event {
                TrackerEvent::Sni(SniEvent::Attached { state }) => {
                    info!("托盘项就绪，初始状态={state}");
                }
                TrackerEvent::Sni(SniEvent::Detached { prev_state }) => {
                    if prev_state == SniState::Blinking {
                        self.on_unread_end().await;
                    }
                }
                TrackerEvent::Sni(SniEvent::Start) => self.on_unread_start().await,
                TrackerEvent::Sni(SniEvent::End) => self.on_unread_end().await,
                TrackerEvent::Tooltip(text) => debug!("ToolTip={text:?}"),
                TrackerEvent::Tracked(yes) => {
                    if yes {
                        info!("开始跟踪托盘项");
                    } else {
                        info!("托盘项已丢失");
                    }
                }
            }
        }
    }

    async fn on_unread_start(&mut self) {
        self.last_notify = None;
        self.suppressed_active = false;
        self.pending_dnd = false;
        self.notifier.reset();

        if self.cfg.suppress_when_active && self.app_is_active() {
            info!("有新未读，但微信在前台：暂不提醒，离开后仍未读再提醒");
            self.suppressed_active = true;
            return;
        }
        self.deliver("unread_start").await;
    }

    async fn on_unread_end(&mut self) {
        info!("未读已清");
        self.suppressed_active = false;
        self.pending_dnd = false;
        let _ = self.ui_tx.try_send(UiCommand::Hide { immediate: false });
        self.notifier.close().await;
    }

    // ---------------------------------------------------------------- 策略

    async fn deliver(&mut self, reason: &str) -> bool {
        self.deliver_with(reason, false).await
    }

    async fn deliver_with(&mut self, reason: &str, force: bool) -> bool {
        if !force && self.cfg.respect_dnd && self.notifier.is_dnd().await {
            self.dnd = true;
            self.pending_dnd = true;
            info!("[{reason}] 处于勿扰模式，跳过；勿扰解除后补发");
            self.publish();
            return false;
        }
        self.dnd = false;
        self.pending_dnd = false;

        let submitted = self.notifier.notify(self.tracker.icon()).await;
        self.fullscreen = self.should_use_overlay();
        let icon = self.tracker.icon().cloned();
        if self.fullscreen {
            let _ = self.ui_tx.try_send(UiCommand::Show(icon));
        }
        self.last_notify = Some(Instant::now());
        self.deliver_count += 1;
        info!(
            "[{reason}] 已提交：系统通知={}，全屏横幅={}",
            if submitted { "是" } else { "失败" },
            if self.fullscreen { "是" } else { "否" }
        );
        self.publish();
        submitted || self.fullscreen
    }

    async fn policy_tick(&mut self) {
        self.dnd = self.notifier.is_dnd().await;
        self.fullscreen = self.should_use_overlay();

        if self.tracker.state() != SniState::Blinking {
            return;
        }
        let now = Instant::now();
        if self.suppressed_active && !self.app_is_active() {
            info!("微信离开前台且仍有未读：补发提醒");
            self.suppressed_active = false;
            self.deliver("leave_active").await;
        } else if self.pending_dnd && !self.dnd {
            self.deliver("dnd_off").await;
        } else if self.cfg.remind_interval_sec > 0 && !self.suppressed_active {
            if let Some(last) = self.last_notify {
                if now.duration_since(last) >= Duration::from_secs(self.cfg.remind_interval_sec) {
                    self.deliver("remind").await;
                }
            }
        }
    }

    fn poll_interval(&self) -> Duration {
        Duration::from_secs(self.cfg.poll_interval_sec.max(1))
    }

    fn app_is_active(&mut self) -> bool {
        let pid = self.tracker.item().and_then(|i| i.pid);
        let Some(pid) = pid else {
            return false;
        };
        let Some(x11) = self.x11.as_mut() else {
            return false;
        };
        x11.active_window_info()
            .map(|info| info.pid == Some(pid))
            .unwrap_or(false)
    }

    /// 是否需要叠加全屏横幅：GTK 就绪 + 配置启用 + 活动窗口全屏。
    fn should_use_overlay(&mut self) -> bool {
        if !self.cfg.overlay_enabled || !self.overlay_ready.load(Ordering::Relaxed) {
            return false;
        }
        let Some(x11) = self.x11.as_mut() else {
            return false;
        };
        x11.active_window_info()
            .map(|info| info.is_fullscreen())
            .unwrap_or(false)
    }

    async fn activate(&mut self) {
        if self.tracker.activate().await {
            return;
        }
        let pid = self.tracker.item().and_then(|i| i.pid);
        if let (Some(pid), Some(x11)) = (pid, self.x11.as_mut()) {
            if x11.activate_by_pid(pid) {
                info!("已按窗口唤起微信");
            } else {
                warn!("按窗口唤起失败");
            }
        }
    }

    // ---------------------------------------------------------------- 状态

    fn publish(&mut self) {
        let icon = self.tracker.icon().map(|f| IconInfo {
            sig: f.sig.clone(),
            w: f.w,
            h: f.h,
        });
        let mut s = match self.snapshot.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        s.state = self.tracker.state().as_str().to_string();
        s.tracked = self.tracker.item().is_some();
        s.pid = self.tracker.item().and_then(|i| i.pid);
        s.tooltip = self.tracker.tooltip().to_string();
        s.icon = icon;
        s.dnd = self.dnd;
        s.fullscreen_active = self.fullscreen;
        s.notification_id = self.notifier.current_id();
        s.delivered = self.deliver_count;
        s.last_error = self.last_error.clone();
    }
}

// ------------------------------------------------------------------ 启动

/// 建立连接、注册控制对象、抢 D-Bus 名，然后进入主循环。
pub async fn run_worker(
    cfg: Config,
    ui_tx: async_channel::Sender<UiCommand>,
    overlay_ready: Arc<AtomicBool>,
    cmd_tx: mpsc::UnboundedSender<Cmd>,
    cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    inline: bool,
) -> Result<()> {
    let conn = Connection::session()
        .await
        .context("连接 D-Bus 会话总线失败")?;

    let rule = MatchRule::builder().msg_type(MessageType::Signal).build();
    let signals = MessageStream::for_match_rule(rule, &conn, Some(256))
        .await
        .context("订阅 D-Bus 信号失败")?;

    let snapshot = Arc::new(RwLock::new(Snapshot::default()));
    let daemon = Daemon::new(
        conn.clone(),
        cfg.clone(),
        ui_tx,
        cmd_tx.clone(),
        overlay_ready,
        snapshot.clone(),
    );

    if inline {
        return daemon.run_inline(signals).await;
    }

    // 先注册对象、再抢 D-Bus 名，避免名字可见但方法尚未就绪的竞态
    let control = Control::new(snapshot, cmd_tx, cfg);
    conn.object_server()
        .at(OBJ_PATH, control)
        .await
        .context("注册控制对象失败")?;

    let flags: RequestNameFlags = RequestNameFlags::DoNotQueue;
    match conn.request_name_with_flags(BUS_NAME, flags.into()).await? {
        RequestNameReply::PrimaryOwner => {}
        other => bail!("已有实例在运行（D-Bus 名 {BUS_NAME} 被占用：{other}）"),
    }

    let session = x11::session_type();
    info!(
        "wechat-notify {} 启动；会话类型={}；通知服务: {}",
        VERSION,
        if session.is_empty() {
            "unknown"
        } else {
            &session
        },
        daemon.notifier.server_info().await
    );

    daemon.run(signals, cmd_rx).await
}

async fn fetch_wait(due: Option<Instant>) {
    match due {
        Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
        None => std::future::pending().await,
    }
}
