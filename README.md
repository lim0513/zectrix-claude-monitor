# zectrix-claude-monitor

把这台电脑上所有 Claude Code 会话的状态、订阅用量显示在 ZECTRIX Note 4 墨水屏上；Claude 要批准、要提问时，直接在设备上按键回答，按住 OK 还能说话。

Windows · Claude Code（VS Code / 命令行）· ZECTRIX Note 4 · Rust

> 当前仅支持 Windows（10 1803 以上）。程序名是 `cc-monitor.exe`，绿色版，不用安装。

## 实际效果

| 横放 | 竖放 |
|:---:|:---:|
| [![横屏：左栏是 5 小时 / 7 天用量和时钟，右边是会话列表，第一行 cc-monitor 等待批准](assets/readme/preview-landscape.png)](assets/readme/preview-landscape.png) | [![竖屏：顶部黑条是用量、时钟和设备电量，下面是会话列表](assets/readme/preview-portrait.png)](assets/readme/preview-portrait.png) |

（截图来自程序自带的模拟器，画的就是真机：侧边的上下键和右下的 OK 键都能点。演示数据。）

屏幕上有：

- **订阅用量**：5 小时 / 7 天已用百分比、进度条、重置倒计时、套餐（Pro / Max / Ultra，没有 5 小时窗口的套餐只显示 7 天）
- **设备状态**：Wi-Fi 信号、电量、充电
- **会话列表**：本机每个 Claude Code 会话一行，状态是「批准 / 输入 / 运行 / 完成」，等你的排在最前，第二行是会话标题
- **对话页**：选中会话按 OK，看最近两轮对话（Markdown 和表格按墨水屏重新排版）
- **批准和提问**：Claude 要用工具或问你问题时，整屏变成选项，上下选、OK 定

## 项目亮点

1. **在设备上处理 Claude 的请求**：权限批准（允许 / 以后不再问 / 拒绝 / 交回电脑）和 AskUserQuestion 的选择题都能在设备上答完，答案直接回到 VS Code。
2. **按住 OK 说话**：本机 Whisper 识别，用 Vulkan 走显卡（NVIDIA / AMD / Intel 核显都行，没有就用 CPU）。在对话页说话发给这个会话；在列表页说话问「助手」，让它打开工程、找文件。
3. **局域网直连，不经云端**：用官方 SDK 走 UDP 推图、收按键和录音；DHCP 换了 IP 会按设备 ID 自动找回，多台电脑、多台设备互不干扰。
4. **不写临时文件**：画面在内存里渲染、推送；录音经管道交给 Whisper，文字从管道读回。
5. **横竖都能放**：四个方向，竖放有单独的排版。
6. **没有设备也能用**：自带模拟器窗口，外观和按键位置与真机一致。
7. **一键接入**：第一次运行时确认一下，自动写好 Claude Code 的 hook（改之前备份）；托盘里随时可以撤销。

## 快速开始

### 1. 准备环境

- Windows 10 1803 以上
- [Claude Code](https://docs.anthropic.com/claude-code)，用订阅账号登录（用量从这里读）
- ZECTRIX Note 4，固件 3.7.5 以上，和电脑在同一个局域网（隔着 VPN 等会丢包的线路也能用，但语音识别不可靠）
- 自己编译时：Rust（MSVC 工具链）、Visual Studio C++ 生成工具、CMake

### 2. 安装

从 [Releases](../../releases) 下载 `cc-monitor-<版本>-win-x64.zip`，解压到任意文件夹，双击 `cc-monitor.exe`。

或者自己编译：

```powershell
git clone https://github.com/lim0513/zectrix-claude-monitor.git
cd zectrix-claude-monitor
cargo build --release          # 得到 target\release\cc-monitor.exe
.\build-whisper.ps1            # 可选：编译 Vulkan 版 whisper-cli（需要 Vulkan SDK）
.\package.ps1                  # 可选：打出和 Releases 一样的 zip
```

第一次运行：

1. 托盘出现小屏幕图标，弹出「接入 Claude Code」，选「是」（在 `%USERPROFILE%\.claude\settings.json` 里加 hook，改之前自动备份）。
2. 后台下载语音模型（约 550 MB）到 `whisper\`（Hugging Face），可续传，下载完核对 SHA-256。下载完之前其他功能照常用。
3. 已经开着的 Claude Code 会话重开一次，就会出现在列表上。

### 3. 连接设备

1. 设备连上 Wi-Fi，在设备的「设置 → 网络同步」里打开「联网保持」。
2. 左键点托盘图标打开模拟器窗口，点下方 IP 框右边的 ▾，约 6 秒后列出附近的设备，点一台就连上；也可以直接填 IP 回车。
3. 圆点变绿就连上了。第一次连上会记下设备 ID，以后 IP 变了自动找回。

设备和电脑不在同一网段（比如隔着 VPN）时，先在 IP 框里填设备那个网段的前三段（如 `192.168.0.`）再点 ▾。

### 4. 启动 Claude Code

照常在 VS Code 或命令行里用 Claude Code，屏幕会跟着变。

## 设备上的操作

| 按键 | 列表页 | 对话页 | 批准 / 提问 |
|---|---|---|---|
| 上 / 下 | 选会话 | 翻页 | 选选项 |
| OK | 打开对话页 | 回到列表 | 确定 |
| 按住 OK | 说话问「助手」 | 说话发给这个会话 | — |

60 秒不按键，列表取消选中。设备竖放、倒放时，上下键按实际位置自动互换。

## 工作方式

- Claude Code 的 hook 和状态栏把事件发给本机 `127.0.0.1:47800`（`cc-monitor.exe hook` 转发，不需要 curl）。
- `PermissionRequest` 是同步的：有人在设备前时，cc-monitor 把请求显示到屏幕上等回答，最后一次按键后 30 秒没动静才交回 VS Code（最长 10 分钟）。
- 会话列表来自 hook 事件和 `~/.claude/sessions`；对话页读会话的 transcript；用量来自状态栏数据，没有时每 5～30 分钟用一个后台 `claude -p` 查一次。
- 画面画成 400×300 黑白图，只在内容变了时推送（普通变化至少隔 10 秒，等你的事立即推）。
- 只看运行 cc-monitor 的这台电脑；服务只监听本机，设置接口只接受本机模拟器页面的请求。

详细的实现说明和踩过的坑见 [docs/开发说明.md](docs/开发说明.md)。

## 配置项

`cc-monitor.exe` 旁边的 `config.toml`，第一次运行时生成。设备地址和方向在模拟器窗口和托盘菜单里改就行，会自动写回。

| 键 | 默认值 | 说明 |
|---|---|---|
| `device` | 空 | 设备 IP（或 `IP:端口`、12 位设备 ID）；空 = 只用模拟器 |
| `device_id` | 空 | 第一次连上时自动记下，用来在 IP 变化后找回设备 |
| `rotation` | `0` | 0 横屏按键在右，180 横屏按键在左，90 竖屏按键在上，270 竖屏按键在下 |
| `projects` | `%USERPROFILE%\source\repos` | 「助手」在这里找工程 |
| `port` | `47800` | 本机端口；改了要在托盘里重新「接入 Claude Code」 |
| `claude` | `claude` | claude 命令，不在 PATH 里时写完整路径 |

## 排查问题

### 屏幕没有刷新

- 圆点不是绿色：看后面的原因。设备要开着「联网保持」；`data\cc-monitor.log` 里有每次连接和推送的记录。
- 「设备忙碌」：刚强制结束过 cc-monitor 时，设备要等约 20 秒旧连接超时。平时从托盘「退出」就不会这样。
- 会话不在列表里：开着的会话要在接入后重开一次；只显示本机会话，Remote-SSH / WSL 和云端会话不显示。

### 在设备上回答了，VS Code 没反应

- 看托盘菜单「接入 Claude Code」是不是勾着。升级后提示重新接入时选「是」（新版需要更长的 hook 超时）。
- 30 秒没按键，请求会交回 VS Code 自己的对话框，这时在设备上的选择不再生效。

### 设备 IP 变了

不用管，cc-monitor 会在原来的网段里按设备 ID 找回来。换了网段的话，在模拟器里点 ▾ 重新选一次。

### 语音识别不准，或提示「录音没收全」

设备的录音走 UDP，丢了不会重发，设备和电脑最好在同一个局域网里。隔着 VPN 或信号差的 Wi-Fi 时，录音会缺段，识别结果就不对。`data\cc-monitor.log` 里每段录音记一行时长和音量；要看录音本身，设环境变量 `CC_MONITOR_KEEP_AUDIO=<目录>` 再启动，每段录音存成 WAV，识别结果存在旁边（平时不写盘）。

### 如何卸载

托盘菜单取消勾选「接入 Claude Code」（从 `settings.json` 里删掉 cc-monitor 的 hook，其他设置不动），退出后删掉整个文件夹。

## 项目结构

| 路径 | 说明 |
|---|---|
| `src/main.rs` | 本机 HTTP 服务、主循环、设置接口 |
| `src/state.rs` | 会话状态机、用量、批准和提问 |
| `src/render.rs` | 400×300 黑白画面（横屏 / 竖屏） |
| `src/device.rs` | 用 SDK 连设备：推图、按键、录音、电量 |
| `src/finder.rs` | 按设备 ID 在网段里找设备（mDNS 单播查询） |
| `src/transcript.rs` | 读会话记录，Markdown 转成墨水屏排版 |
| `src/voice.rs` / `src/assistant.rs` | 语音识别、列表页的「助手」 |
| `src/setup.rs` / `src/hookcmd.rs` | 接入 Claude Code、hook 转发 |
| `src/tray.rs` / `src/simwin.rs` / `src/sim.html` | 托盘、模拟器窗口和页面 |
| `assets/fonts/` | Terminus、Fusion Pixel 点阵字体（OFL） |
| `licenses/` | 编译进程序的第三方代码的许可证（官方 SDK、Opus），打包时一起放进 zip |
| `package/使用说明.txt` | 随绿色版附带的使用说明 |
| `docs/开发说明.md` | 实现细节 |

## 致谢

- [zectrix-local-push-sdk](https://github.com/itopinion/zectrix-local-push-sdk)：ZECTRIX 官方局域网 SDK（MIT）
- [whisper.cpp](https://github.com/ggml-org/whisper.cpp)（MIT）和 Whisper large-v3-turbo 模型
- [Terminus Font](https://terminus-font.sourceforge.net/)、[Fusion Pixel Font](https://github.com/TakWolf/fusion-pixel-font)（SIL OFL 1.1）

## License

[MIT](LICENSE)
