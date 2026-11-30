# wechat-notify（Rust 版）

把 deepin 上微信（Linux 原生版）的**托盘闪烁**镜像成**系统通知**：静音、全屏时也能知道来消息。
本目录是 `../wechat-tray-notify/wechat_notify/`（Python 版）的等价 Rust 实现，行为、配置、D-Bus 契约一致。

设计细节与验收清单见 [实现计划.md](实现计划.md)。

## 与 Python 版的关系

- 两者占用同一个 D-Bus 名 `org.deepin.WeChatNotify`，**不能同时运行**，后启动者会报
  「已有实例在运行」并退出。
- 配置、日志路径完全相同，切换实现无需改任何配置。
- 想切回 Python 版：停掉本程序，再启动 `../wechat-tray-notify/run.py` 即可。

## 依赖

构建：

```bash
sudo apt install libgtk-3-dev pkg-config
```

运行期只需 GTK3 运行库（deepin 25 自带）。X11 查询已改为 x11rb 直连，
不再需要 `xprop` / `xdotool`。

## 构建

```bash
cd wechat-notify-rust
cargo build --release
./target/release/wechat-notify --version
```

## 运行

```bash
# 前台运行（日志直接看）
./target/release/wechat-notify

# 后台运行（日志写 ~/.local/state/wechat-notify/daemon.log）
./target/release/wechat-notify >/dev/null 2>&1 &

# 调试
./target/release/wechat-notify --status
./target/release/wechat-notify --test          # 守护进程在跑则由它发，否则就地发一条
./target/release/wechat-notify --print-config
./target/release/wechat-notify --quit
./target/release/wechat-notify --config path/to/config.json
```

D-Bus 控制接口与 Python 版完全一致：

```bash
busctl --user call org.deepin.WeChatNotify /org/deepin/WeChatNotify \
       org.deepin.WeChatNotify Status
```

## 配置

`~/.config/wechat-notify/config.json`（可选，按需覆盖默认值，键与 Python 版相同）：

| 键 | 默认 | 说明 |
|---|---|---|
| `sni_id` | wechat | 目标 SNI 项的 `Id` |
| `desktop_entry` / `app_name` | wechat | 通知归属的应用 |
| `notify_title` / `notify_body` | 微信 / 有新消息，点击查看 | 通知文案 |
| `notify_action_label` | 打开微信 | 动作按钮文案 |
| `notify_timeout_ms` | 5000 | 气泡停留时长 |
| `remind_interval_sec` | 300 | 未读期间重复提醒间隔，0 = 不重复 |
| `suppress_when_active` | true | 微信在前台时不打扰，离开后补发 |
| `respect_dnd` | true | 尊重系统勿扰（含时段），解除后补发 |
| `poll_interval_sec` | 2 | 前台窗口/策略轮询间隔（X11） |
| `overlay_enabled` | true | 全屏时自绘横幅（仅 X11） |
| `overlay_timeout_sec` / `overlay_top_offset` / `overlay_width` | 5 / 36 / 340 | 横幅时长、距顶距离、宽度 |
| `blink_gap_sec` | 1.2 | 多久没有 `NewIcon` 视为闪烁结束 |
| `blank_opaque_ratio` | 0.01 | 不透明像素占比低于该值视为熄灭帧 |
| `log_level` | INFO | DEBUG 可看像素分类细节 |
| `log_to_file` | true | 是否写滚动日志文件 |

## 不依赖微信联调

内置了等价于 `../wechat-tray-notify/tools/fake_sni.py` 的模拟托盘项（同一个二进制，无需额外 bin）：

```bash
# 终端 1：起一个 Id=wechat-fake 的假托盘项
./target/release/wechat-notify fake-sni wechat-fake

# 终端 2：让守护进程跟踪它（用联调配置：快速重复提醒、DEBUG 日志）
./target/release/wechat-notify --config ../wechat-tray-notify/tools/test_config.json

# 终端 3：控制闪烁
busctl --user call org.fake.Sni /StatusNotifierItem org.fake.Sni Blink   # 开始闪烁
busctl --user call org.fake.Sni /StatusNotifierItem org.fake.Sni Quiet   # 停止闪烁
busctl --user call org.fake.Sni /StatusNotifierItem org.fake.Sni Activations  # 被唤起次数
```

`fake-sni` 的默认 Id 为 `wechat-fake`，与 `../wechat-tray-notify/tools/test_config.json` 中的 `sni_id` 匹配。

## 调试

- 日志：`~/.local/state/wechat-notify/daemon.log`（512KB × 3 轮转）。
- `--status` 输出：`state / tracked / pid / dnd / fullscreen / delivered`。
- 全屏横幅只在 X11 且活动窗口带 `_NET_WM_STATE_FULLSCREEN` 时出现。
- 横幅不可用（非 X11 或 GTK 初始化失败）不影响系统通知。

## 打包与安装

```bash
cargo install cargo-deb      # 首次需要
cargo deb                    # 产出 target/debian/wechat-notify_<ver>_amd64.deb
dpkg -c target/debian/*.deb  # 检查内容

sudo dpkg -i target/debian/wechat-notify_0.1.0-1_amd64.deb   # 安装
sudo dpkg -r wechat-notify                                    # 卸载
```

deb 会安装：

- `/usr/bin/wechat-notify`
- `/etc/xdg/autostart/wechat-notify.desktop`（**登录自动启动**，对所有用户生效）
- `/usr/share/doc/wechat-notify/{README.md,实现计划.md,copyright}`

安装后本次会话想立刻启动：`/usr/bin/wechat-notify &`；下次登录自动运行。

## 已知边界（与 Python 版相同）

- 只能感知「从无未读到有未读」的跳变；未读期间再来的消息在托盘/D-Bus 上没有痕迹，
  只能靠 `remind_interval_sec` 重复提醒。
- 拿不到发送者、消息内容、未读数。
- 依赖微信当前的闪烁实现（两种像素交替）；若微信改实现，需要适配分类阈值。
- Wayland 会话不做自绘横幅（未验证）。
