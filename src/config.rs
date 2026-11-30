//! 配置：默认值 + 用户 JSON 合并。
//!
//! 与 Python 版 `wechat_notify/config.py` 保持键名、默认值、路径一致：
//! `~/.config/wechat-notify/config.json`（可缺省，键可选）。

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};

pub const APP_NAME: &str = "wechat-notify";

/// 全部配置项。字段名即 JSON 键名，默认值见 [`Default`]。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    // ---- 目标应用
    /// StatusNotifierItem 的 Id 属性
    pub sni_id: String,
    /// 通知的 desktop-entry hint，决定通知中心里的应用归属
    pub desktop_entry: String,
    /// Notify 的 app_name
    pub app_name: String,

    // ---- 通知文案
    pub notify_title: String,
    pub notify_body: String,
    pub notify_action_label: String,
    /// 标准气泡停留毫秒数
    pub notify_timeout_ms: i32,

    // ---- 行为策略
    /// 未读持续期间的重复提醒间隔（秒），0 = 不重复
    pub remind_interval_sec: u64,
    /// 微信窗口在前台时不提醒，离开后若仍未读再提醒
    pub suppress_when_active: bool,
    /// 尊重系统勿扰模式
    pub respect_dnd: bool,
    /// 活动窗口轮询间隔（X11）
    pub poll_interval_sec: u64,

    // ---- 自绘全屏横幅（仅 X11，且活动窗口为全屏时启用）
    pub overlay_enabled: bool,
    pub overlay_timeout_sec: u64,
    /// 横幅距屏幕顶部像素
    pub overlay_top_offset: i32,
    pub overlay_width: i32,

    // ---- 闪烁识别
    /// 超过该时长没有 NewIcon 则认为闪烁结束
    pub blink_gap_sec: f64,
    /// 不透明像素占比低于该值视为「熄灭帧」
    pub blank_opaque_ratio: f64,

    // ---- 日志
    pub log_level: String,
    pub log_to_file: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            sni_id: "wechat".into(),
            desktop_entry: "wechat".into(),
            app_name: "wechat".into(),
            notify_title: "微信".into(),
            notify_body: "有新消息，点击查看".into(),
            notify_action_label: "打开微信".into(),
            notify_timeout_ms: 5000,
            remind_interval_sec: 300,
            suppress_when_active: true,
            respect_dnd: true,
            poll_interval_sec: 2,
            overlay_enabled: true,
            overlay_timeout_sec: 5,
            overlay_top_offset: 36,
            overlay_width: 340,
            blink_gap_sec: 1.2,
            blank_opaque_ratio: 0.01,
            log_level: "INFO".into(),
            log_to_file: true,
        }
    }
}

impl Config {
    /// 全部键名（用于识别用户配置里的未知键）。
    pub fn known_keys() -> &'static [&'static str] {
        &[
            "sni_id",
            "desktop_entry",
            "app_name",
            "notify_title",
            "notify_body",
            "notify_action_label",
            "notify_timeout_ms",
            "remind_interval_sec",
            "suppress_when_active",
            "respect_dnd",
            "poll_interval_sec",
            "overlay_enabled",
            "overlay_timeout_sec",
            "overlay_top_offset",
            "overlay_width",
            "blink_gap_sec",
            "blank_opaque_ratio",
            "log_level",
            "log_to_file",
        ]
    }

    pub fn as_value(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("Config 序列化不应失败")
    }

    pub fn log_level_filter(&self) -> tracing::Level {
        match self.log_level.to_ascii_uppercase().as_str() {
            "TRACE" => tracing::Level::TRACE,
            "DEBUG" => tracing::Level::DEBUG,
            "WARN" => tracing::Level::WARN,
            "ERROR" => tracing::Level::ERROR,
            _ => tracing::Level::INFO,
        }
    }
}

/// 加载结果：配置本体 + 来源路径 + 用户写了但无法识别的键。
#[derive(Debug, Clone)]
pub struct Loaded {
    pub config: Config,
    /// 实际读取的路径（即使文件不存在）；用于日志展示
    pub path: PathBuf,
    /// 是否真的读到了文件
    pub exists: bool,
    pub unknown_keys: Vec<String>,
}

/// 读取配置。`path` 为空时使用默认用户配置路径；文件不存在时返回默认值。
pub fn load(path: Option<&Path>) -> Result<Loaded> {
    let path = path.map(Path::to_path_buf).unwrap_or_else(user_config_path);
    if !path.is_file() {
        return Ok(Loaded {
            config: Config::default(),
            path,
            exists: false,
            unknown_keys: Vec::new(),
        });
    }

    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("读取配置失败 {}: 无法读取文件", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("读取配置失败 {}: JSON 解析错误", path.display()))?;
    let obj = value.as_object().ok_or_else(|| {
        anyhow!(
            "读取配置失败 {}: 配置文件顶层必须是 JSON 对象",
            path.display()
        )
    })?;

    let known = Config::known_keys();
    let mut unknown_keys: Vec<String> = Vec::new();
    let mut known_obj = serde_json::Map::new();
    for (k, v) in obj {
        if known.contains(&k.as_str()) {
            known_obj.insert(k.clone(), v.clone());
        } else {
            unknown_keys.push(k.clone());
        }
    }
    unknown_keys.sort();

    let config: Config = serde_json::from_value(serde_json::Value::Object(known_obj))
        .with_context(|| format!("读取配置失败 {}: 字段类型不正确", path.display()))?;

    Ok(Loaded {
        config,
        path,
        exists: true,
        unknown_keys,
    })
}

// ------------------------------------------------------------------ XDG 路径

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `$XDG_CONFIG_HOME|~/.config/wechat-notify/config.json`
pub fn user_config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"));
    base.join(APP_NAME).join("config.json")
}

/// 日志等运行期文件目录（存在则创建）。
pub fn state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local").join("state"));
    let dir = base.join(APP_NAME);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn log_file_path() -> PathBuf {
    state_dir().join("daemon.log")
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_temp(name: &str, content: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wechat-notify-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        path
    }

    #[test]
    fn defaults_match_python() {
        let c = Config::default();
        assert_eq!(c.sni_id, "wechat");
        assert_eq!(c.notify_title, "微信");
        assert_eq!(c.notify_timeout_ms, 5000);
        assert_eq!(c.remind_interval_sec, 300);
        assert_eq!(c.poll_interval_sec, 2);
        assert_eq!(c.overlay_width, 340);
        assert_eq!(c.blink_gap_sec, 1.2);
        assert_eq!(c.blank_opaque_ratio, 0.01);
        assert_eq!(c.log_level, "INFO");
        assert!(c.log_to_file);
        assert_eq!(Config::known_keys().len(), 19);
    }

    #[test]
    fn partial_override_and_unknown_keys() {
        let path = write_temp(
            "partial.json",
            r#"{"sni_id":"wechat-fake","remind_interval_sec":8,"log_level":"DEBUG","whatever":1}"#,
        );
        let loaded = load(Some(&path)).unwrap();
        assert!(loaded.exists);
        assert_eq!(loaded.config.sni_id, "wechat-fake");
        assert_eq!(loaded.config.remind_interval_sec, 8);
        assert_eq!(loaded.config.log_level, "DEBUG");
        // 未覆盖的键保持默认值
        assert_eq!(loaded.config.notify_title, "微信");
        assert_eq!(loaded.unknown_keys, vec!["whatever".to_string()]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn missing_file_is_default() {
        let path = std::env::temp_dir().join("wechat-notify-does-not-exist.json");
        let loaded = load(Some(&path)).unwrap();
        assert!(!loaded.exists);
        assert_eq!(loaded.config.sni_id, "wechat");
    }

    #[test]
    fn top_level_must_be_object() {
        let path = write_temp("array.json", "[1,2,3]");
        let err = load(Some(&path)).unwrap_err().to_string();
        assert!(err.contains("顶层必须是 JSON 对象"), "err={err}");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn wrong_type_reports_error() {
        let path = write_temp("badtype.json", r#"{"notify_timeout_ms":"five thousand"}"#);
        assert!(load(Some(&path)).is_err());
        let _ = std::fs::remove_file(path);
    }
}
