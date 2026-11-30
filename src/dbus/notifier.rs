//! 标准系统通知（`org.freedesktop.Notifications`），兼容 deepin dde-shell 通知服务。
//!
//! 与 Python 版 `notifier.py` 行为一致：
//! - 用 `replaces_id` 复用同一条通知，重复提醒时更新而不是堆叠；
//! - 收到 `NotificationClosed` 立即把 id 清零（过期 id 不能复用，否则服务端返回 0 不显示）；
//! - `NotificationClosed` 只在 `/org/freedesktop/Notifications` 路径上处理（dde-shell 会发两次）；
//! - 勿扰通过 `org.deepin.dde.Notification1.GetSystemInfo` 查询，含按时段（可跨午夜），结果缓存 1 秒。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use zbus::message::Type as MessageType;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{Connection, Message};

use crate::config::Config;
use crate::pixmap::Frame;
use crate::zvutil::{as_bool, as_string};

pub const NOTIF_NAME: &str = "org.freedesktop.Notifications";
pub const NOTIF_PATH: &str = "/org/freedesktop/Notifications";
pub const NOTIF_IFACE: &str = "org.freedesktop.Notifications";
pub const DDE_IFACE: &str = "org.deepin.dde.Notification1";

// dde-shell GetSystemInfo 的枚举序号（按 org.deepin.dde.shell.notification.json 的键顺序）
const SYS_DND_MODE: u32 = 0;
const SYS_OPEN_BY_TIME: u32 = 1;
const SYS_START_TIME: u32 = 3;
const SYS_END_TIME: u32 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifierEvent {
    /// 通知被点击，参数是 action key（`default` 或空串表示点正文）
    Action(String),
    /// 通知已关闭
    Closed(u32),
}

pub struct Notifier {
    conn: Connection,
    cfg: Config,
    current_id: u32,
    sent_count: u32,
    dnd_cache: Option<(Instant, bool)>,
}

impl Notifier {
    pub fn new(conn: Connection, cfg: &Config) -> Self {
        Self {
            conn,
            cfg: cfg.clone(),
            current_id: 0,
            sent_count: 0,
            dnd_cache: None,
        }
    }

    pub fn current_id(&self) -> u32 {
        self.current_id
    }

    /// 新一轮未读开始前调用：不复用上一轮的通知 id。
    pub fn reset(&mut self) {
        self.current_id = 0;
        self.sent_count = 0;
    }

    /// 提交一条通知；返回是否已提交（通知 id 在回复到达后写入）。
    pub async fn notify(&mut self, frame: Option<&Frame>) -> bool {
        let mut hints: HashMap<String, Value<'static>> = HashMap::new();
        hints.insert(
            "desktop-entry".to_string(),
            Value::from(self.cfg.desktop_entry.clone()),
        );
        if let Some(f) = frame.filter(|f| f.is_usable()) {
            // 规范签名 (iiibiiay)；写成 (iiay) 会让 dde-shell SIGABRT。
            // Value::Value 是 variant 包装，等价 Python 的 Dictionary(signature="sv")。
            hints.insert(
                "image-data".to_string(),
                Value::Value(Box::new(image_data_value(f))),
            );
        }

        let actions = vec!["default".to_string(), self.cfg.notify_action_label.clone()];
        let args = (
            self.cfg.app_name.clone(),
            self.current_id,
            self.cfg.desktop_entry.clone(),
            self.cfg.notify_title.clone(),
            self.cfg.notify_body.clone(),
            actions,
            hints,
            self.cfg.notify_timeout_ms,
        );

        let call = self.conn.call_method(
            Some(NOTIF_NAME),
            NOTIF_PATH,
            Some(NOTIF_IFACE),
            "Notify",
            &args,
        );
        let Some(reply) = call_with_timeout(call, 5).await else {
            return false;
        };
        match reply.body().deserialize::<u32>() {
            Ok(id) => {
                self.current_id = id;
                self.sent_count += 1;
                info!(
                    "已发送通知 id={}{}",
                    id,
                    if self.sent_count > 1 { " (更新)" } else { "" }
                );
                true
            }
            Err(e) => {
                warn!("解析通知 id 失败: {e}");
                false
            }
        }
    }

    pub async fn close(&mut self) {
        if self.current_id == 0 {
            return;
        }
        let nid = self.current_id;
        self.current_id = 0;
        let args = (nid,);
        let call = self.conn.call_method(
            Some(NOTIF_NAME),
            NOTIF_PATH,
            Some(NOTIF_IFACE),
            "CloseNotification",
            &args,
        );
        if call_with_timeout(call, 2).await.is_some() {
            info!("已请求关闭通知 id={nid}");
        } else {
            debug!("关闭通知失败: id={nid}");
        }
    }

    /// 处理 `ActionInvoked` / `NotificationClosed` 信号。
    pub fn handle_signal(&mut self, msg: &Message) -> Option<NotifierEvent> {
        if msg.message_type() != MessageType::Signal {
            return None;
        }
        let header = msg.header();
        if header.interface().map(|i| i.as_str()) != Some(NOTIF_IFACE) {
            return None;
        }
        let member = header.member().map(|m| m.as_str()).unwrap_or_default();

        match member {
            "ActionInvoked" => {
                let (nid, key) = msg.body().deserialize::<(u32, String)>().ok()?;
                if nid != self.current_id {
                    return None;
                }
                info!("通知 {nid} 触发动作 {key:?}");
                if key == "default" || key.is_empty() {
                    Some(NotifierEvent::Action(key))
                } else {
                    None
                }
            }
            "NotificationClosed" => {
                // dde-shell 会在两个对象路径上各发一次，只处理标准路径
                if header.path().map(|p| p.as_str()) != Some(NOTIF_PATH) {
                    return None;
                }
                let (nid, reason) = msg.body().deserialize::<(u32, u32)>().ok()?;
                if nid != self.current_id {
                    return None;
                }
                info!("通知 {nid} 已关闭 (reason={reason})");
                self.current_id = 0;
                Some(NotifierEvent::Closed(nid))
            }
            _ => None,
        }
    }

    /// 系统是否处于勿扰（含按时段开启）。只在 deepin dde-shell 下有效。
    pub async fn is_dnd(&mut self) -> bool {
        if !self.cfg.respect_dnd {
            return false;
        }
        let now = Instant::now();
        if let Some((t, value)) = self.dnd_cache {
            if now.duration_since(t) < Duration::from_secs(1) {
                return value;
            }
        }

        let dnd = self.sys_info(SYS_DND_MODE).await.and_then(|v| as_bool(&v));
        let Some(dnd) = dnd else {
            // 查询失败：不缓存，下次重试
            debug!("读取勿扰状态失败");
            return false;
        };
        let mut value = dnd;
        if !value {
            let by_time = self
                .sys_info(SYS_OPEN_BY_TIME)
                .await
                .and_then(|v| as_bool(&v))
                .unwrap_or(false);
            if by_time {
                let start = self
                    .sys_info(SYS_START_TIME)
                    .await
                    .and_then(|v| as_string(&v));
                let end = self
                    .sys_info(SYS_END_TIME)
                    .await
                    .and_then(|v| as_string(&v));
                if let (Some(start), Some(end)) = (start, end) {
                    value = in_interval(&start, &end, local_minutes_of_day());
                }
            }
        }

        self.dnd_cache = Some((now, value));
        value
    }

    /// 通知服务信息（仅启动日志用）。
    pub async fn server_info(&self) -> String {
        let call = self.conn.call_method(
            Some(NOTIF_NAME),
            NOTIF_PATH,
            Some(NOTIF_IFACE),
            "GetServerInformation",
            &(),
        );
        match call_with_timeout(call, 2).await {
            Some(reply) => match reply
                .body()
                .deserialize::<(String, String, String, String)>()
            {
                Ok((name, vendor, version, spec)) => {
                    format!("{name} {version} ({vendor}, spec {spec})")
                }
                Err(_) => "unknown".to_string(),
            },
            None => "unavailable".to_string(),
        }
    }

    async fn sys_info(&self, idx: u32) -> Option<OwnedValue> {
        let args = (idx,);
        let call = self.conn.call_method(
            Some(NOTIF_NAME),
            NOTIF_PATH,
            Some(DDE_IFACE),
            "GetSystemInfo",
            &args,
        );
        let reply = call_with_timeout(call, 2).await?;
        reply.body().deserialize::<OwnedValue>().ok()
    }
}

// ------------------------------------------------------------------ 小工具

/// `image-data` hint：签名必须精确为 `(iiibiiay)`。
fn image_data_value(f: &Frame) -> Value<'static> {
    Value::from((f.w, f.h, f.w * 4, true, (8i32), (4i32), f.rgba.clone()))
}

async fn call_with_timeout<F, T>(fut: F, secs: u64) -> Option<T>
where
    F: std::future::Future<Output = zbus::Result<T>>,
{
    match tokio::time::timeout(Duration::from_secs(secs), fut).await {
        Ok(Ok(v)) => Some(v),
        Ok(Err(e)) => {
            debug!("D-Bus 调用失败: {e}");
            None
        }
        Err(_) => {
            debug!("D-Bus 调用超时");
            None
        }
    }
}

/// `"09:30"` -> 从零点起的分钟数。
pub fn parse_hhmm(s: &str) -> Option<u32> {
    let mut parts = s.trim().split([':', '：', ' ']).filter(|p| !p.is_empty());
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    Some(h * 60 + m)
}

/// 判断当前分钟是否落在 `[start, end)` 内（支持跨午夜）。
pub fn in_interval(start: &str, end: &str, now_minutes: u32) -> bool {
    let (Some(s), Some(e)) = (parse_hhmm(start), parse_hhmm(end)) else {
        return false;
    };
    if s <= e {
        s <= now_minutes && now_minutes < e
    } else {
        // 跨午夜，例如 23:00 - 07:00
        now_minutes >= s || now_minutes < e
    }
}

fn local_minutes_of_day() -> u32 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    // SAFETY: localtime_r 只写入我们提供的 tm，且 tm 已零初始化。
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if ok {
        (tm.tm_hour as u32) * 60 + tm.tm_min as u32
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> Frame {
        Frame {
            sig: "abc".into(),
            blank: false,
            w: 2,
            h: 2,
            rgba: vec![255; 16],
            opaque_ratio: 1.0,
        }
    }

    #[test]
    fn image_data_signature_is_exact() {
        let v = image_data_value(&frame());
        assert_eq!(v.value_signature().to_string(), "(iiibiiay)");
    }

    #[test]
    fn parse_hhmm_accepts_colon_and_space() {
        assert_eq!(parse_hhmm("09:30"), Some(570));
        assert_eq!(parse_hhmm("9:5"), Some(545));
        assert_eq!(parse_hhmm("23 00"), Some(1380));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("abc"), None);
    }

    #[test]
    fn interval_normal_and_cross_midnight() {
        assert!(in_interval("09:00", "18:00", 9 * 60));
        assert!(in_interval("09:00", "18:00", 17 * 60 + 59));
        assert!(!in_interval("09:00", "18:00", 18 * 60));
        assert!(!in_interval("09:00", "18:00", 8 * 60 + 59));

        // 跨午夜
        assert!(in_interval("23:00", "07:00", 23 * 60 + 30));
        assert!(in_interval("23:00", "07:00", 0));
        assert!(in_interval("23:00", "07:00", 6 * 60 + 59));
        assert!(!in_interval("23:00", "07:00", 12 * 60));
    }

    #[test]
    fn invalid_times_mean_not_in_interval() {
        assert!(!in_interval("", "07:00", 0));
        assert!(!in_interval("x", "y", 100));
    }
}
