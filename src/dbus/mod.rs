//! D-Bus 侧的对外接口：系统通知与控制对象。

pub mod control;
pub mod notifier;

/// 自身服务名（与 Python 版一致，二者不能同时运行）
pub const BUS_NAME: &str = "org.deepin.WeChatNotify";
pub const OBJ_PATH: &str = "/org/deepin/WeChatNotify";
pub const IFACE: &str = "org.deepin.WeChatNotify";
