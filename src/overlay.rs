//! 自绘全屏横幅：GTK3 override-redirect 窗口（仅 X11）。
//!
//! 与 Python 版 `overlay.py` 一一对应：
//! - `GtkWindowType::Popup` 即 override-redirect，能压在全屏窗口之上（同 fcitx 候选窗原理）；
//! - 深色圆角横幅（图标 + 标题 + 正文），顶部居中，150ms 淡入 / 180ms 淡出；
//! - 点击立即隐藏并回调（唤起微信）；
//! - 默认 5 秒后自动淡出。
//!
//! 所有 GTK 对象都留在主线程；worker 只能通过 [`crate::ui::UiCommand`] 发纯数据。

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gdk_pixbuf::{Colorspace, InterpType, Pixbuf};
use gtk::prelude::*;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::pixmap::Frame;
use crate::ui::UiCommand;

const CSS: &[u8] = br#"
window { background-color: transparent; }
.banner {
    background-color: alpha(#1b1b1b, 0.94);
    border-radius: 18px;
    padding: 12px 20px 12px 14px;
}
.banner .title { color: #ffffff; font-size: 15px; font-weight: 600; }
.banner .body  { color: rgba(255, 255, 255, 0.72); font-size: 13px; }
"#;

const FADE_IN_MS: u64 = 150;
const FADE_OUT_MS: u64 = 180;
const FADE_STEP_MS: u64 = 16;
const ICON_SIZE: i32 = 40;

/// 在主线程、主循环启动前调用一次；返回 false 表示横幅整体禁用。
pub fn init() -> bool {
    if !crate::x11::is_x11() {
        info!("非 X11 会话，自绘全屏横幅禁用");
        return false;
    }
    match gtk::init() {
        Ok(()) => true,
        Err(e) => {
            warn!("Gtk 初始化失败，自绘横幅不可用: {e}");
            false
        }
    }
}

pub struct Overlay {
    inner: Rc<RefCell<Inner>>,
}

impl Overlay {
    pub fn new(cfg: Config, on_click: impl Fn() + 'static) -> Self {
        Self {
            inner: Rc::new(RefCell::new(Inner {
                cfg,
                widgets: None,
                visible: Rc::new(Cell::new(false)),
                hide_source: Rc::new(RefCell::new(None)),
                anim_source: Rc::new(RefCell::new(None)),
                on_click: Rc::new(on_click),
            })),
        }
    }

    pub fn handle(&self, cmd: UiCommand) {
        let mut inner = self.inner.borrow_mut();
        match cmd {
            UiCommand::Show(frame) => inner.show(frame.as_ref()),
            UiCommand::Hide { immediate } => inner.hide(immediate),
            UiCommand::Quit => inner.hide(true),
        }
    }
}

struct Widgets {
    win: gtk::Window,
    icon: gtk::Image,
}

struct Inner {
    cfg: Config,
    widgets: Option<Widgets>,
    visible: Rc<Cell<bool>>,
    hide_source: Rc<RefCell<Option<glib::SourceId>>>,
    anim_source: Rc<RefCell<Option<glib::SourceId>>>,
    on_click: Rc<dyn Fn()>,
}

impl Inner {
    // ---------------------------------------------------------------- 显示

    fn show(&mut self, frame: Option<&Frame>) {
        self.ensure_window();
        self.set_icon(frame);
        self.position();

        cancel(&self.hide_source);

        let Some(w) = &self.widgets else {
            return;
        };
        w.win.show_all();
        if let Some(gdkwin) = w.win.window() {
            gdkwin.raise();
        }
        self.visible.set(true);
        animate(&w.win, 1.0, &self.anim_source, None);

        // 自动隐藏
        let win = w.win.clone();
        let visible = self.visible.clone();
        let anim = self.anim_source.clone();
        let slot = self.hide_source.clone();
        let timeout = Duration::from_secs(self.cfg.overlay_timeout_sec.max(1));
        let id = glib::timeout_add_local_once(timeout, move || {
            *slot.borrow_mut() = None;
            hide_animated(&win, &visible, &anim);
        });
        *self.hide_source.borrow_mut() = Some(id);

        info!("全屏横幅已显示");
    }

    fn hide(&mut self, immediate: bool) {
        cancel(&self.hide_source);
        if !self.visible.get() {
            return;
        }
        let Some(w) = &self.widgets else {
            self.visible.set(false);
            return;
        };
        if immediate {
            cancel(&self.anim_source);
            w.win.hide();
            self.visible.set(false);
        } else {
            hide_animated(&w.win, &self.visible, &self.anim_source);
        }
    }

    // ---------------------------------------------------------------- 构建

    fn ensure_window(&mut self) {
        if self.widgets.is_some() {
            return;
        }
        let Some(screen) = gtk::gdk::Screen::default() else {
            warn!("无法获取 GdkScreen，横幅不可用");
            return;
        };

        let provider = gtk::CssProvider::new();
        if let Err(e) = provider.load_from_data(CSS) {
            debug!("横幅 CSS 加载失败: {e}");
        }
        gtk::StyleContext::add_provider_for_screen(
            &screen,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let win = gtk::Window::new(gtk::WindowType::Popup);
        if let Some(visual) = screen.rgba_visual() {
            win.set_visual(Some(&visual));
        }
        win.set_app_paintable(true);
        win.set_keep_above(true);
        win.set_accept_focus(false);
        win.set_skip_taskbar_hint(true);
        win.set_skip_pager_hint(true);
        win.set_type_hint(gtk::gdk::WindowTypeHint::Notification);
        win.set_title("wechat-notify-overlay");
        win.set_default_size(self.cfg.overlay_width, -1);

        let icon = gtk::Image::new();
        icon.set_pixel_size(ICON_SIZE);

        let title = gtk::Label::new(Some(&self.cfg.notify_title));
        title.set_halign(gtk::Align::Start);
        title.style_context().add_class("title");

        let body = gtk::Label::new(Some(&self.cfg.notify_body));
        body.set_halign(gtk::Align::Start);
        body.style_context().add_class("body");

        let text = gtk::Box::new(gtk::Orientation::Vertical, 3);
        text.pack_start(&title, false, false, 0);
        text.pack_start(&body, false, false, 0);

        let banner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        banner.pack_start(&icon, false, false, 0);
        banner.pack_start(&text, true, true, 0);
        banner.style_context().add_class("banner");
        // 留出透明边距，圆角不被裁切
        banner.set_margin_start(8);
        banner.set_margin_end(8);
        banner.set_margin_top(8);
        banner.set_margin_bottom(8);

        win.add(&banner);

        // 点击：立即隐藏 + 唤起微信
        let win_c = win.clone();
        let visible = self.visible.clone();
        let anim = self.anim_source.clone();
        let hide_slot = self.hide_source.clone();
        let on_click = self.on_click.clone();
        win.connect_button_press_event(move |_, _| {
            cancel(&hide_slot);
            cancel(&anim);
            win_c.hide();
            visible.set(false);
            info!("全屏横幅被点击");
            on_click();
            glib::Propagation::Stop
        });

        self.widgets = Some(Widgets { win, icon });
    }

    fn set_icon(&mut self, frame: Option<&Frame>) {
        let Some(w) = &self.widgets else {
            return;
        };
        match frame.and_then(pixbuf_from_frame) {
            Some(pix) => w.icon.set_from_pixbuf(Some(&pix)),
            None => w
                .icon
                .set_from_icon_name(Some(&self.cfg.desktop_entry), gtk::IconSize::Dialog),
        }
    }

    fn position(&mut self) {
        let Some(w) = &self.widgets else {
            return;
        };

        let display = gtk::gdk::Display::default();
        let (px, py) = display
            .as_ref()
            .and_then(|d| d.default_seat())
            .and_then(|s| s.pointer())
            .map(|p| {
                let (_screen, x, y) = p.position();
                (x, y)
            })
            .unwrap_or((0, 0));
        let geom = display
            .as_ref()
            .and_then(|d| d.monitor_at_point(px, py))
            .map(|m| m.geometry());

        w.win.realize();
        let (_min, nat) = w.win.preferred_size();
        let width = nat.width.max(self.cfg.overlay_width);
        let (x, y) = match geom {
            Some(g) => (
                g.x() + (g.width() - width) / 2,
                g.y() + self.cfg.overlay_top_offset,
            ),
            None => (0, self.cfg.overlay_top_offset),
        };
        w.win.resize(width, nat.height);
        w.win.move_(x, y);
    }
}

// ------------------------------------------------------------------ 工具

fn pixbuf_from_frame(frame: &Frame) -> Option<Pixbuf> {
    if !frame.is_usable() {
        return None;
    }
    let pix = Pixbuf::from_mut_slice(
        frame.rgba.clone(),
        Colorspace::Rgb,
        true,
        8,
        frame.w,
        frame.h,
        frame.w * 4,
    );
    pix.scale_simple(ICON_SIZE, ICON_SIZE, InterpType::Bilinear)
}

fn cancel(slot: &Rc<RefCell<Option<glib::SourceId>>>) {
    if let Some(id) = slot.borrow_mut().take() {
        id.remove();
    }
}

fn hide_animated(
    win: &gtk::Window,
    visible: &Rc<Cell<bool>>,
    anim: &Rc<RefCell<Option<glib::SourceId>>>,
) {
    if !visible.get() {
        return;
    }
    let win_c = win.clone();
    let visible_c = visible.clone();
    animate(
        win,
        0.0,
        anim,
        Some(Box::new(move || {
            win_c.hide();
            visible_c.set(false);
        })),
    );
}

/// 透明度线性过渡；`done` 在动画结束时执行一次。
fn animate(
    win: &gtk::Window,
    target: f64,
    slot: &Rc<RefCell<Option<glib::SourceId>>>,
    done: Option<Box<dyn FnOnce()>>,
) {
    cancel(slot);
    let Some(gdkwin) = win.window() else {
        if let Some(f) = done {
            f();
        }
        return;
    };

    let total = if target > 0.0 {
        FADE_IN_MS
    } else {
        FADE_OUT_MS
    };
    let steps = (total / FADE_STEP_MS).max(1) as f64;
    let from = 1.0 - target;
    let counter = Rc::new(Cell::new(0u32));
    let slot2 = slot.clone();
    let mut done = done;

    gdkwin.set_opacity(from);
    let id = glib::timeout_add_local(Duration::from_millis(FADE_STEP_MS), move || {
        let n = counter.get() + 1;
        counter.set(n);
        let frac = (n as f64 / steps).min(1.0);
        gdkwin.set_opacity(from + (target - from) * frac);
        if frac >= 1.0 {
            *slot2.borrow_mut() = None;
            if let Some(f) = done.take() {
                f();
            }
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
    *slot.borrow_mut() = Some(id);
}
