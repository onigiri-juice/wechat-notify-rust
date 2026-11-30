//! 调试 / 控制接口：
//! `busctl --user call org.deepin.WeChatNotify /org/deepin/WeChatNotify \
//!        org.deepin.WeChatNotify Status`

use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{mpsc, oneshot};

use crate::config::{Config, VERSION};
use crate::daemon::Cmd;

/// 只读运行态快照，由 worker 写、控制接口读。
#[derive(Debug, Clone, Serialize)]
pub struct IconInfo {
    pub sig: String,
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub state: String,
    pub tracked: bool,
    pub pid: Option<u32>,
    pub tooltip: String,
    pub icon: Option<IconInfo>,
    pub dnd: bool,
    pub fullscreen_active: bool,
    pub notification_id: u32,
    pub delivered: u32,
    pub last_error: String,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            state: "unknown".into(),
            tracked: false,
            pid: None,
            tooltip: String::new(),
            icon: None,
            dnd: false,
            fullscreen_active: false,
            notification_id: 0,
            delivered: 0,
            last_error: String::new(),
        }
    }
}

pub struct Control {
    snapshot: Arc<RwLock<Snapshot>>,
    cmd_tx: mpsc::UnboundedSender<Cmd>,
    cfg: Config,
}

impl Control {
    pub fn new(
        snapshot: Arc<RwLock<Snapshot>>,
        cmd_tx: mpsc::UnboundedSender<Cmd>,
        cfg: Config,
    ) -> Self {
        Self {
            snapshot,
            cmd_tx,
            cfg,
        }
    }

    fn read(&self) -> Snapshot {
        match self.snapshot.read() {
            Ok(g) => g.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

#[zbus::interface(name = "org.deepin.WeChatNotify")]
impl Control {
    #[zbus(name = "State")]
    async fn state(&self) -> String {
        let s = self.read();
        serde_json::json!({
            "version": VERSION,
            "state": s.state,
            "tracked": s.tracked,
            "pid": s.pid,
            "tooltip": s.tooltip,
            "icon": s.icon.map(|i| (i.sig, i.w, i.h)),
            "dnd": s.dnd,
            "fullscreen_active": s.fullscreen_active,
            "notification_id": s.notification_id,
            "delivered": s.delivered,
            "last_error": s.last_error,
            "config": self.cfg.as_value(),
        })
        .to_string()
    }

    #[zbus(name = "Test")]
    async fn test(&self) -> bool {
        let (tx, rx) = oneshot::channel();
        if self.cmd_tx.send(Cmd::Test(tx)).is_err() {
            return false;
        }
        match tokio::time::timeout(Duration::from_secs(5), rx).await {
            Ok(Ok(ok)) => ok,
            _ => false,
        }
    }

    #[zbus(name = "Status")]
    async fn status(&self) -> String {
        let s = self.read();
        format!(
            "state={} tracked={} pid={} dnd={} fullscreen={} delivered={}",
            s.state,
            s.tracked,
            s.pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "None".into()),
            s.dnd,
            s.fullscreen_active,
            s.delivered
        )
    }

    #[zbus(name = "Quit")]
    async fn quit(&self) {
        let _ = self.cmd_tx.send(Cmd::Quit);
    }
}
