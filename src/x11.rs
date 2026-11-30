//! X11 辅助：活动窗口 / 全屏判定 / 按 PID 唤起。
//!
//! 与 Python 版 `x11.py` 功能一致，但改用 x11rb 直连，不再 fork `xprop` / `xdotool`。

use std::collections::HashMap;

use anyhow::{Context, Result};
use tracing::debug;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt, EventMask, Window,
};
use x11rb::rust_connection::RustConnection;

const NET_ACTIVE_WINDOW: &str = "_NET_ACTIVE_WINDOW";
const NET_WM_STATE: &str = "_NET_WM_STATE";
const NET_WM_PID: &str = "_NET_WM_PID";
const NET_CLIENT_LIST: &str = "_NET_CLIENT_LIST";

/// `$XDG_SESSION_TYPE`，统一小写。
pub fn session_type() -> String {
    std::env::var("XDG_SESSION_TYPE")
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// 只有 X11 会话且 DISPLAY 存在时才启用 X11 相关能力（与 Python 版一致）。
pub fn is_x11() -> bool {
    session_type() == "x11" && std::env::var_os("DISPLAY").is_some()
}

#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub state: Vec<String>,
    pub pid: Option<u32>,
}

impl WindowInfo {
    pub fn is_fullscreen(&self) -> bool {
        self.state.iter().any(|s| s == "_NET_WM_STATE_FULLSCREEN")
    }
}

pub struct X11 {
    conn: RustConnection,
    root: Window,
    atoms: HashMap<String, Atom>,
}

impl X11 {
    pub fn connect() -> Result<Self> {
        let (conn, screen_num) =
            x11rb::connect(None).context("连接 X11 显示失败（DISPLAY 不可用？）")?;
        let root = conn.setup().roots[screen_num].root;
        Ok(Self {
            conn,
            root,
            atoms: HashMap::new(),
        })
    }

    // ------------------------------------------------------------ 内部工具

    fn atom(&mut self, name: &str) -> Option<Atom> {
        if let Some(a) = self.atoms.get(name) {
            return Some(*a);
        }
        match self.conn.intern_atom(false, name.as_bytes()).ok()?.reply() {
            Ok(r) => {
                self.atoms.insert(name.to_string(), r.atom);
                Some(r.atom)
            }
            Err(e) => {
                debug!("intern_atom {name} 失败: {e}");
                None
            }
        }
    }

    fn atom_name(&self, atom: Atom) -> String {
        match self
            .conn
            .get_atom_name(atom)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            Some(r) => String::from_utf8_lossy(&r.name).into_owned(),
            None => format!("<atom {atom}>"),
        }
    }

    /// 读属性原始字节；属性不存在时返回 None。
    fn get_raw(
        &self,
        win: Window,
        prop: Atom,
        type_: Atom,
    ) -> Option<x11rb::protocol::xproto::GetPropertyReply> {
        if win == 0 {
            return None;
        }
        match self
            .conn
            .get_property(false, win, prop, type_, 0, u32::MAX)
            .ok()?
            .reply()
        {
            Ok(r) if r.format != 0 => Some(r),
            _ => None,
        }
    }

    fn get_u32_list(&self, win: Window, prop: Atom, type_: Atom) -> Option<Vec<u32>> {
        let r = self.get_raw(win, prop, type_)?;
        if r.format != 32 {
            return None;
        }
        Some(r.value32().map(|it| it.collect()).unwrap_or_default())
    }

    fn get_u32(&self, win: Window, prop: Atom, type_: Atom) -> Option<u32> {
        self.get_u32_list(win, prop, type_)
            .and_then(|v| v.first().copied())
    }

    // ------------------------------------------------------------ 公共接口

    pub fn active_window(&mut self) -> Option<Window> {
        let atom = self.atom(NET_ACTIVE_WINDOW)?;
        let win = self.get_u32(self.root, atom, AtomEnum::WINDOW.into())?;
        if win == 0 {
            None
        } else {
            Some(win)
        }
    }

    /// 读取窗口信息；窗口不存在或关键属性都读不到时返回 None。
    pub fn window_info(&mut self, win: Window) -> Option<WindowInfo> {
        let state_atom = self.atom(NET_WM_STATE)?;
        let pid_atom = self.atom(NET_WM_PID)?;

        let state_atoms = self.get_u32_list(win, state_atom, AtomEnum::ATOM.into());
        let pid = self.get_u32(win, pid_atom, AtomEnum::CARDINAL.into());
        if state_atoms.is_none() && pid.is_none() {
            return None;
        }

        let state = state_atoms
            .unwrap_or_default()
            .into_iter()
            .map(|a| self.atom_name(a))
            .collect::<Vec<_>>();

        Some(WindowInfo { state, pid })
    }

    pub fn active_window_info(&mut self) -> Option<WindowInfo> {
        let win = self.active_window()?;
        self.window_info(win)
    }

    /// 按 PID 找到窗口并请求激活（SNI Activate 失败时的兜底）。
    pub fn activate_by_pid(&mut self, pid: u32) -> bool {
        let Some(list_atom) = self.atom(NET_CLIENT_LIST) else {
            return false;
        };
        let Some(pid_atom) = self.atom(NET_WM_PID) else {
            return false;
        };
        let Some(active_atom) = self.atom(NET_ACTIVE_WINDOW) else {
            return false;
        };
        let Some(windows) = self.get_u32_list(self.root, list_atom, AtomEnum::WINDOW.into()) else {
            return false;
        };

        for win in windows {
            let Some(wpid) = self.get_u32(win, pid_atom, AtomEnum::CARDINAL.into()) else {
                continue;
            };
            if wpid != pid {
                continue;
            }
            let data = ClientMessageData::from([2u32, 0, 0, 0, 0]);
            let event = ClientMessageEvent::new(32, win, active_atom, data);
            let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
            if let Err(e) = self.conn.send_event(false, self.root, mask, event) {
                debug!("发送 _NET_ACTIVE_WINDOW 失败: {e}");
                return false;
            }
            let _ = self.conn.flush();
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fullscreen_detection() {
        let mut info = WindowInfo {
            state: vec!["_NET_WM_STATE_FOCUSED".into()],
            pid: None,
        };
        assert!(!info.is_fullscreen());
        info.state.push("_NET_WM_STATE_FULLSCREEN".into());
        assert!(info.is_fullscreen());
    }
}
