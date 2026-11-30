//! StatusNotifierItem 跟踪与闪烁识别（D-Bus 侧）。
//!
//! 与 Python 版 `sni.py` 的职责一致：找到 `Id == cfg.sni_id` 的托盘项，
//! 监听 `NewIcon` 并主动读取 `IconPixmap`，把像素交给 [`state::BlinkMachine`]，
//! 输出 `Attached / Detached / Start / End` 事件。本模块不做任何通知动作。

pub mod state;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use zbus::message::Type as MessageType;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{Connection, Message};

use crate::config::Config;
use crate::pixmap::{classify_value, Frame};
use crate::zvutil::{as_string as value_string, as_string_list as value_string_list};
use state::{BlinkMachine, FrameSig, SniEvent, SniState, Timings};

pub const WATCHER: &str = "org.kde.StatusNotifierWatcher";
pub const WATCHER_PATH: &str = "/StatusNotifierWatcher";
pub const WATCHER_IFACE: &str = "org.kde.StatusNotifierWatcher";
pub const SNI_IFACE: &str = "org.kde.StatusNotifierItem";
pub const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
pub const DBUS_NAME: &str = "org.freedesktop.DBus";
pub const DBUS_PATH: &str = "/org/freedesktop/DBus";

/// `'org.kde.StatusNotifierItem-6527-2'` 或 `':1.170/StatusNotifierItem'`
/// -> (bus name, path)
pub fn parse_service(service: &str) -> (String, String) {
    match service.split_once('/') {
        Some((name, path)) => (
            name.to_string(),
            format!("/{}", path.trim_start_matches('/')),
        ),
        None => (service.to_string(), "/StatusNotifierItem".to_string()),
    }
}

fn timings_from(cfg: &Config) -> Timings {
    Timings {
        blink_gap: Duration::from_secs_f64(cfg.blink_gap_sec.max(0.1)),
        ..Timings::default()
    }
}

#[derive(Debug, Clone)]
pub struct TrackedItem {
    pub name: String,
    pub path: String,
    /// 唯一名（`:1.xxx`），用于匹配信号
    pub unique: String,
    pub pid: Option<u32>,
}

/// 跟踪器对策略层输出的事件。
#[derive(Debug, Clone)]
pub enum TrackerEvent {
    Sni(SniEvent),
    Tooltip(String),
    /// true = 已跟踪托盘项；false = 丢失
    Tracked(bool),
}

pub struct SniTracker {
    conn: Connection,
    sni_id: String,
    blank_ratio: f64,
    timings: Timings,
    machine: BlinkMachine,
    item: Option<TrackedItem>,
    icon: Option<Frame>,
    tooltip: String,
    fetch_due: Option<Instant>,
    second_sample_due: Option<Instant>,
    tooltip_due: bool,
}

impl SniTracker {
    pub fn new(conn: Connection, cfg: &Config) -> Self {
        let timings = timings_from(cfg);
        Self {
            conn,
            sni_id: cfg.sni_id.clone(),
            blank_ratio: cfg.blank_opaque_ratio,
            timings,
            machine: BlinkMachine::new(timings),
            item: None,
            icon: None,
            tooltip: String::new(),
            fetch_due: None,
            second_sample_due: None,
            tooltip_due: false,
        }
    }

    pub fn item(&self) -> Option<&TrackedItem> {
        self.item.as_ref()
    }

    pub fn state(&self) -> SniState {
        self.machine.state()
    }

    pub fn icon(&self) -> Option<&Frame> {
        self.icon.as_ref()
    }

    pub fn tooltip(&self) -> &str {
        &self.tooltip
    }

    pub fn fetch_due(&self) -> Option<Instant> {
        self.fetch_due
    }

    pub fn second_sample_due(&self) -> Option<Instant> {
        self.second_sample_due
    }

    pub fn tooltip_due(&self) -> bool {
        self.tooltip_due
    }

    // ---------------------------------------------------------------- 扫描

    /// 扫描当前已注册的托盘项，寻找目标（启动时调用一次）。
    pub async fn scan(&mut self) -> Vec<TrackerEvent> {
        let items = match self
            .get_property(
                WATCHER,
                WATCHER_PATH,
                WATCHER_IFACE,
                "RegisteredStatusNotifierItems",
            )
            .await
        {
            Some(v) => value_string_list(&v),
            None => {
                warn!("读取 StatusNotifierWatcher 失败（dde-daemon 未运行？）");
                Vec::new()
            }
        };
        let mut events = Vec::new();
        for svc in items {
            events.extend(self.consider(&svc).await);
        }
        events
    }

    // ---------------------------------------------------------------- 信号

    pub async fn handle_message(&mut self, msg: &Message) -> Vec<TrackerEvent> {
        if msg.message_type() != MessageType::Signal {
            return Vec::new();
        }
        let header = msg.header();
        let iface = header
            .interface()
            .map(|i| i.as_str().to_string())
            .unwrap_or_default();
        let member = header
            .member()
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();

        // 1) 总线：跟踪的项消失
        if iface == DBUS_NAME && member == "NameOwnerChanged" {
            if self.item.is_some() {
                if let Ok((name, _old, new)) = msg.body().deserialize::<(String, String, String)>()
                {
                    let item = self.item.as_ref().expect("checked");
                    if (name == item.name || name == item.unique) && new.is_empty() {
                        info!("托盘项消失: {name}");
                        return self.detach();
                    }
                }
            }
            return Vec::new();
        }

        // 2) Watcher：新项注册 / 注销
        if iface == WATCHER_IFACE {
            match member.as_str() {
                "StatusNotifierItemRegistered" => {
                    if let Ok(service) = msg.body().deserialize::<String>() {
                        return self.consider(&service).await;
                    }
                }
                "StatusNotifierItemUnregistered" => {
                    if let (Ok(service), Some(item)) =
                        (msg.body().deserialize::<String>(), &self.item)
                    {
                        if parse_service(&service).0 == item.name {
                            return self.detach();
                        }
                    }
                }
                _ => {}
            }
            return Vec::new();
        }

        // 3) 只处理当前跟踪项发出的信号
        let Some(item) = self.item.as_ref() else {
            return Vec::new();
        };
        let sender_ok = header
            .sender()
            .map(|s| s.as_str() == item.unique)
            .unwrap_or(false);
        let path_ok = header
            .path()
            .map(|p| p.as_str() == item.path)
            .unwrap_or(false);
        if !sender_ok || !path_ok {
            return Vec::new();
        }

        match member.as_str() {
            "NewIcon" => {
                self.machine.on_signal(Instant::now());
                self.fetch_due = Some(Instant::now() + Duration::from_millis(20));
            }
            "NewToolTip" => self.tooltip_due = true,
            "PropertiesChanged" if iface == PROPS_IFACE => {
                if let Ok((_iface, changed, _invalid)) =
                    msg.body()
                        .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                {
                    if let Some(v) = changed.get("IconPixmap") {
                        self.machine.on_signal(Instant::now());
                        if let Some(frame) = classify_value(v, self.blank_ratio) {
                            return self.feed_frame(Instant::now(), frame);
                        }
                    }
                    if changed.contains_key("ToolTip") {
                        self.tooltip_due = true;
                    }
                }
            }
            "NewStatus" | "NewTitle" => debug!("SNI {member}"),
            _ => {}
        }
        Vec::new()
    }

    // ---------------------------------------------------------------- 定时

    /// 300ms 的 gap 检查。
    pub fn gap_tick(&mut self, now: Instant) -> Vec<TrackerEvent> {
        self.machine
            .gap_tick(now)
            .into_iter()
            .map(TrackerEvent::Sni)
            .collect()
    }

    /// 读取像素并喂给状态机（NewIcon 后由调度器触发）。
    pub async fn do_fetch(&mut self) -> Vec<TrackerEvent> {
        self.fetch_due = None;
        let Some(frame) = self.fetch_frame().await else {
            return Vec::new();
        };
        self.feed_frame(Instant::now(), frame)
    }

    /// attach 后 600ms 的二次采样。
    pub async fn do_second_sample(&mut self, now: Instant) -> Vec<TrackerEvent> {
        self.second_sample_due = None;
        let frame = self.fetch_frame().await;
        let mut events = Vec::new();
        if let Some(f) = &frame {
            if !f.blank {
                self.update_icon(f);
            }
        }
        let sig = frame.as_ref().map(FrameSig::from);
        events.extend(
            self.machine
                .second_sample(now, sig)
                .into_iter()
                .map(TrackerEvent::Sni),
        );
        events
    }

    pub async fn do_tooltip(&mut self) -> Vec<TrackerEvent> {
        self.tooltip_due = false;
        let Some(item) = self.item.as_ref() else {
            return Vec::new();
        };
        let (name, path) = (item.name.clone(), item.path.clone());
        let Some(value) = self.get_property(&name, &path, SNI_IFACE, "ToolTip").await else {
            return Vec::new();
        };
        let Some(text) = tooltip_text(&value) else {
            return Vec::new();
        };
        if text == self.tooltip {
            return Vec::new();
        }
        debug!("ToolTip={text:?}");
        self.tooltip = text.clone();
        vec![TrackerEvent::Tooltip(text)]
    }

    // ---------------------------------------------------------------- 内部

    fn feed_frame(&mut self, now: Instant, frame: Frame) -> Vec<TrackerEvent> {
        if !frame.blank {
            self.update_icon(&frame);
        }
        let sig = FrameSig::from(&frame);
        self.machine
            .feed(now, sig)
            .into_iter()
            .map(TrackerEvent::Sni)
            .collect()
    }

    fn update_icon(&mut self, frame: &Frame) {
        let changed = self
            .icon
            .as_ref()
            .map(|old| old.sig != frame.sig)
            .unwrap_or(true);
        if changed {
            self.icon = Some(frame.clone());
        }
    }

    async fn consider(&mut self, service: &str) -> Vec<TrackerEvent> {
        if self.item.is_some() {
            // 已在跟踪，忽略其他项（包括同名 Id 的其他实例）
            return Vec::new();
        }
        let (name, path) = parse_service(service);

        let Some(id) = self.get_property(&name, &path, SNI_IFACE, "Id").await else {
            return Vec::new();
        };
        let id = value_string(&id).unwrap_or_default();
        if id != self.sni_id {
            return Vec::new();
        }

        let Some(unique) = self.get_name_owner(&name).await else {
            return Vec::new();
        };
        let pid = self.get_pid(&name).await;

        info!("已跟踪托盘项 {name} ({path}) pid={pid:?}");
        self.item = Some(TrackedItem {
            name,
            path,
            unique,
            pid,
        });
        self.machine = BlinkMachine::new(self.timings);
        self.second_sample_due = None;
        self.fetch_due = None;
        self.tooltip_due = true;

        let mut events = vec![TrackerEvent::Tracked(true)];

        let now = Instant::now();
        let first = self.fetch_frame().await;
        if let Some(f) = &first {
            if !f.blank {
                self.update_icon(f);
            }
        }
        let sig = first.as_ref().map(FrameSig::from);
        events.extend(
            self.machine
                .attach(now, sig)
                .into_iter()
                .map(TrackerEvent::Sni),
        );

        // 首帧不是熄灭帧（或读取失败）→ 600ms 后二次采样
        let already_blinking = matches!(
            events.last(),
            Some(TrackerEvent::Sni(SniEvent::Attached {
                state: SniState::Blinking
            }))
        );
        if !already_blinking {
            self.second_sample_due = Some(now + Duration::from_millis(600));
        }
        events
    }

    fn detach(&mut self) -> Vec<TrackerEvent> {
        self.item = None;
        self.fetch_due = None;
        self.second_sample_due = None;
        self.tooltip_due = false;
        let mut events = vec![TrackerEvent::Tracked(false)];
        events.extend(self.machine.detach().into_iter().map(TrackerEvent::Sni));
        events
    }

    async fn fetch_frame(&mut self) -> Option<Frame> {
        let item = self.item.as_ref()?;
        let (name, path) = (item.name.clone(), item.path.clone());
        let value = self
            .get_property(&name, &path, SNI_IFACE, "IconPixmap")
            .await?;
        classify_value(&value, self.blank_ratio)
    }

    async fn get_property(
        &self,
        name: &str,
        path: &str,
        iface: &str,
        prop: &str,
    ) -> Option<OwnedValue> {
        let args = (iface, prop);
        let call = self
            .conn
            .call_method(Some(name), path, Some(PROPS_IFACE), "Get", &args);
        let reply = with_timeout(call).await?;
        reply.body().deserialize::<OwnedValue>().ok()
    }

    async fn get_name_owner(&self, name: &str) -> Option<String> {
        let args = (name,);
        let call = self.conn.call_method(
            Some(DBUS_NAME),
            DBUS_PATH,
            Some(DBUS_NAME),
            "GetNameOwner",
            &args,
        );
        let reply = with_timeout(call).await?;
        reply.body().deserialize::<String>().ok()
    }

    async fn get_pid(&self, name: &str) -> Option<u32> {
        let args = (name,);
        let call = self.conn.call_method(
            Some(DBUS_NAME),
            DBUS_PATH,
            Some(DBUS_NAME),
            "GetConnectionUnixProcessID",
            &args,
        );
        let reply = with_timeout(call).await?;
        reply.body().deserialize::<u32>().ok()
    }

    /// 通过 SNI `Activate(0,0)` 唤起微信（等价左键点托盘图标）。
    pub async fn activate(&self) -> bool {
        let Some(item) = self.item.as_ref() else {
            return false;
        };
        let args = (0i32, 0i32);
        let call = self.conn.call_method(
            Some(item.name.as_str()),
            item.path.as_str(),
            Some(SNI_IFACE),
            "Activate",
            &args,
        );
        match with_timeout(call).await {
            Some(_) => {
                info!("已通过 SNI Activate 唤起微信");
                true
            }
            None => {
                warn!("SNI Activate 失败，尝试按窗口唤起");
                false
            }
        }
    }
}

// ------------------------------------------------------------------ 小工具

async fn with_timeout<F, T>(fut: F) -> Option<T>
where
    F: std::future::Future<Output = zbus::Result<T>>,
{
    match tokio::time::timeout(Duration::from_secs(2), fut).await {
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

/// `ToolTip` 属性 `(sa(iiay)ss)`：优先取 description，空则取 title。
fn tooltip_text(v: &Value<'_>) -> Option<String> {
    match v {
        Value::Value(inner) => tooltip_text(inner),
        Value::Structure(st) => {
            let fields = st.fields();
            if fields.len() < 4 {
                return None;
            }
            let title = value_string(&fields[2]).unwrap_or_default();
            let description = value_string(&fields[3]).unwrap_or_default();
            if description.is_empty() {
                Some(title)
            } else {
                Some(description)
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_service_plain_name() {
        assert_eq!(
            parse_service("org.kde.StatusNotifierItem-6527-2"),
            (
                "org.kde.StatusNotifierItem-6527-2".to_string(),
                "/StatusNotifierItem".to_string()
            )
        );
    }

    #[test]
    fn parse_service_with_path() {
        assert_eq!(
            parse_service(":1.170/StatusNotifierItem"),
            (":1.170".to_string(), "/StatusNotifierItem".to_string())
        );
        assert_eq!(
            parse_service(":1.170/org/example/Tray"),
            (":1.170".to_string(), "/org/example/Tray".to_string())
        );
    }

    #[test]
    fn string_list_from_value() {
        let v = Value::from(vec!["a".to_string(), "b".to_string()]);
        assert_eq!(value_string_list(&v), vec!["a", "b"]);
    }
}
