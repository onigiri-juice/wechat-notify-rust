//! 模拟微信托盘项（联调用），等价 `../wechat-tray-notify/tools/fake_sni.py`。
//!
//! 行为：有未读（blinking）时每 500ms 发一次 `NewIcon`，`IconPixmap` 在
//! 「32×32 真图标」与「16×16 全透明熄灭帧」之间交替；安静时保持真图标。
//!
//! 控制：
//! ```text
//! busctl --user call org.fake.Sni /StatusNotifierItem org.fake.Sni Blink
//! busctl --user call org.fake.Sni /StatusNotifierItem org.fake.Sni Quiet
//! busctl --user call org.fake.Sni /StatusNotifierItem org.fake.Sni Icon uuu 255 0 0
//! busctl --user call org.fake.Sni /StatusNotifierItem org.fake.Sni Activations
//! ```

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use tracing::{info, warn};
use zbus::object_server::SignalEmitter;
use zbus::Connection;

use crate::sni::{WATCHER, WATCHER_IFACE, WATCHER_PATH};

const PATH: &str = "/StatusNotifierItem";

type Pixmaps = Vec<(i32, i32, Vec<u8>)>;

fn argb_image(w: i32, h: i32, a: u8, r: u8, g: u8, b: u8) -> Vec<u8> {
    [a, r, g, b].repeat((w * h) as usize)
}

struct FakeState {
    item_id: String,
    color: (u8, u8, u8),
    real: Vec<u8>,
    blank: Vec<u8>,
    show_blank: bool,
    blinking: bool,
    activations: u32,
}

impl FakeState {
    fn new(item_id: &str) -> Self {
        let color = (0x07, 0xC1, 0x60);
        Self {
            item_id: item_id.to_string(),
            color,
            real: argb_image(32, 32, 255, color.0, color.1, color.2),
            blank: argb_image(16, 16, 0, 0, 0, 0),
            show_blank: false,
            blinking: false,
            activations: 0,
        }
    }

    fn pixmaps(&self) -> Pixmaps {
        if self.show_blank {
            vec![(16, 16, self.blank.clone()), (16, 16, self.blank.clone())]
        } else {
            vec![(32, 32, self.real.clone()), (16, 16, self.real.clone())]
        }
    }
}

// ------------------------------------------------------------------ SNI 接口

#[derive(Clone)]
struct FakeSni {
    state: Arc<Mutex<FakeState>>,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl FakeSni {
    #[zbus(property)]
    fn id(&self) -> String {
        self.state.lock().unwrap().item_id.clone()
    }

    #[zbus(property)]
    fn title(&self) -> String {
        self.state.lock().unwrap().item_id.clone()
    }

    #[zbus(property)]
    fn category(&self) -> String {
        "ApplicationStatus".to_string()
    }

    #[zbus(property)]
    fn status(&self) -> String {
        "Active".to_string()
    }

    #[zbus(property)]
    fn icon_name(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Pixmaps {
        self.state.lock().unwrap().pixmaps()
    }

    #[zbus(property)]
    fn attention_icon_name(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> Pixmaps {
        Vec::new()
    }

    #[zbus(property)]
    fn overlay_icon_name(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn overlay_icon_pixmap(&self) -> Pixmaps {
        Vec::new()
    }

    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn tool_tip(&self) -> (String, Pixmaps, String, String) {
        (String::new(), Vec::new(), "微信".to_string(), String::new())
    }

    // Qt 的 SNI 适配器只发 NewIcon，没有 PropertiesChanged
    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    async fn activate(&self, _x: i32, _y: i32) {
        let n = {
            let mut s = self.state.lock().unwrap();
            s.activations += 1;
            s.activations
        };
        println!("FAKE ACTIVATED #{n}");
    }

    async fn secondary_activate(&self, _x: i32, _y: i32) {}

    async fn scroll(&self, _delta: i32, _orientation: String) {}
}

// ------------------------------------------------------------------ 控制接口

#[derive(Clone)]
struct FakeControl {
    state: Arc<Mutex<FakeState>>,
}

#[zbus::interface(name = "org.fake.Sni")]
impl FakeControl {
    #[zbus(name = "Blink")]
    async fn blink(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> bool {
        {
            let mut s = self.state.lock().unwrap();
            if s.blinking {
                return false;
            }
            s.blinking = true;
            s.show_blank = true;
        }
        let _ = FakeSni::new_icon(&emitter).await;
        println!("blink ON");
        true
    }

    #[zbus(name = "Quiet")]
    async fn quiet(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> bool {
        {
            let mut s = self.state.lock().unwrap();
            if !s.blinking {
                return false;
            }
            s.blinking = false;
            s.show_blank = false;
        }
        let _ = FakeSni::new_icon(&emitter).await;
        println!("blink OFF");
        true
    }

    #[zbus(name = "Icon")]
    async fn icon(
        &self,
        r: u32,
        g: u32,
        b: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Vec<u32> {
        let (r8, g8, b8) = (r as u8, g as u8, b as u8);
        {
            let mut s = self.state.lock().unwrap();
            s.color = (r8, g8, b8);
            s.real = argb_image(32, 32, 255, r8, g8, b8);
        }
        let _ = FakeSni::new_icon(&emitter).await;
        println!("icon color -> ({r8}, {g8}, {b8})");
        vec![r, g, b]
    }

    #[zbus(name = "Activations")]
    async fn activations(&self) -> u32 {
        self.state.lock().unwrap().activations
    }
}

// ------------------------------------------------------------------ 启动

pub fn run(id: Option<String>) -> Result<()> {
    let id = id.unwrap_or_else(|| "wechat-fake".to_string());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 tokio 运行时失败")?;
    rt.block_on(async move { serve(id).await })
}

async fn serve(id: String) -> Result<()> {
    let conn = Connection::session().await.context("连接会话总线失败")?;
    let name = format!("org.kde.StatusNotifierItem-fake-{}", std::process::id());
    conn.request_name(name.as_str())
        .await
        .with_context(|| format!("申请 D-Bus 名失败: {name}"))?;

    let state = Arc::new(Mutex::new(FakeState::new(&id)));
    let sni = FakeSni {
        state: state.clone(),
    };
    let control = FakeControl {
        state: state.clone(),
    };
    conn.object_server()
        .at(PATH, sni)
        .await
        .context("注册 SNI 对象失败")?;
    conn.object_server()
        .at(PATH, control)
        .await
        .context("注册控制对象失败")?;

    // 向 watcher 注册（与 Qt / Python fake 一致，直接传 bus name）
    let args = (name.as_str(),);
    match conn
        .call_method(
            Some(WATCHER),
            WATCHER_PATH,
            Some(WATCHER_IFACE),
            "RegisterStatusNotifierItem",
            &args,
        )
        .await
    {
        Ok(_) => {}
        Err(e) => warn!("注册到 StatusNotifierWatcher 失败: {e}"),
    }

    println!("fake SNI ready: {name} id={id}");
    info!("fake SNI ready: {name} id={id}");

    let emitter = SignalEmitter::new(&conn, PATH)?;
    let mut ticker = tokio::time::interval(Duration::from_millis(500));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await; // 跳过 interval 的立即触发

    loop {
        ticker.tick().await;
        let emit = {
            let mut s = state.lock().unwrap();
            if s.blinking {
                s.show_blank = !s.show_blank;
                true
            } else {
                false
            }
        };
        if emit {
            if let Err(e) = FakeSni::new_icon(&emitter).await {
                warn!("发送 NewIcon 失败: {e}");
            }
        }
    }
}
