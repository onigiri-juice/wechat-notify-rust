//! 命令行定义。参数与 Python 版 `wechat_notify/__main__.py` 对齐，另加内置 `fake-sni`。

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "wechat-notify",
    version,
    about = "微信托盘闪烁 → 系统通知（含 X11 全屏自绘横幅）"
)]
pub struct Cli {
    /// 配置文件路径（默认 ~/.config/wechat-notify/config.json）
    #[arg(long, value_name = "路径")]
    pub config: Option<PathBuf>,

    /// 发一条测试通知（守护进程在运行则经由它发送）
    #[arg(long)]
    pub test: bool,

    /// 查看运行状态
    #[arg(long)]
    pub status: bool,

    /// 让运行中的守护进程退出
    #[arg(long)]
    pub quit: bool,

    /// 打印生效配置后退出
    #[arg(long = "print-config")]
    pub print_config: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// 启动一个模拟托盘项（联调用，等价 tools/fake_sni.py）
    FakeSni {
        /// SNI 的 Id，默认 wechat-fake
        id: Option<String>,
    },
}
