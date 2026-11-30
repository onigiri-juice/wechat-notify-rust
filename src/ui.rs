//! Worker -> 主线程（GTK/glib）的 UI 指令。只传纯数据，GTK 对象不出主线程。

use crate::pixmap::Frame;

#[derive(Debug, Clone)]
pub enum UiCommand {
    /// 显示全屏横幅；`None` 表示没有像素，回退主题图标
    Show(Option<Frame>),
    /// 隐藏横幅；`immediate` 为 true 时不走淡出
    Hide { immediate: bool },
    /// 退出 glib 主循环
    Quit,
}
