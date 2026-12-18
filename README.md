# MacKeys

<p align="center">
  <b>简体中文</b> · <a href="README.en.md">English</a>
</p>

轻量级、高性能的 Windows 桌面端 macOS 风格改键工具，使用纯 Rust（Edition 2021）与 Win32 底层 API 构建。无需依赖 AutoHotkey 或 Python 运行时，单可执行文件即可常驻系统托盘，在**不破坏 Windows 原生快捷键**的前提下提供接近 macOS 的复制粘贴、常用编辑与输入法切换体验。

<p align="center">
  <img src="docs/preview.svg" alt="MacKeys 设置界面预览" width="460" />
</p>

## 快速开始

### 直接下载使用（推荐）

无需安装和配置开发环境，绿色单文件开箱即用：

1. 直接点击 [**下载最新版 `mackeys.exe`**](https://github.com/lanhaizhou/mackeys/releases/latest/download/mackeys.exe)，或前往 [Releases 页面](https://github.com/lanhaizhou/mackeys/releases) 查看历史版本与更新日志。
2. 将 `mackeys.exe` 放到任意常用目录（如 `D:\Tools\MacKeys\`）后双击运行即可。
3. 首次运行若遇到 Windows Defender / SmartScreen 提示未签名，点击「更多信息」→「仍要运行」即可。

### 开启管理员权限开机自启

1. 右键以 **管理员身份运行** `mackeys.exe`。
2. 在设置面板底部开启 **开机自启** 开关并点击 **保存并应用**（或通过托盘右键菜单勾选）。
3. 可在管理员 PowerShell 中验证任务计划程序是否创建成功：
   ```powershell
   schtasks /Query /TN MacKeysAutoStart /V /FO LIST
   ```

### 从源码编译

需要 Rust 工具链（Edition 2021，推荐使用 `rustup` + `stable-x86_64-pc-windows-msvc`）：

```powershell
# 静态检查
cargo check

# 编译 Release 版本（不弹控制台黑框，开启 LTO 优化）
cargo build --release

# 运行（如需静默启动到托盘可加 --minimized）
.\target\release\mackeys.exe
```

## 核心特性（零冲突透传设计）

### 1. Command 键映射（默认 `左 Alt (LAlt)`，支持切换 `左 Win (LWin)`）
- **透明放行、不劫持修饰键本身**：按下 `左 Alt` 或 `左 Win` 时原样透传给系统，仅在命中目标组合键时通过未分配键码 `0xE8`（MenuMaskKey）静默取消菜单激活并发送对应 `Ctrl` 组合。
  - 使用默认 `左 Alt (LAlt)` 时：`Win + *` 系统快捷键以及 `Alt + Tab`、`Alt + F4`、`Alt + Space`、`Alt + 鼠标点击/拖拽`、`Ctrl + Alt + *` 均保持 Windows 原生行为。
  - 切换为 `左 Win (LWin)` 时（适合外接 Mac 键盘或切到 Mac 模式的机械键盘）：`Alt + *` 快捷键以及其余 `Win + D / E / L / Tab / 方向键` 等原生操作保持不变。
- **开箱即用 10 个常用编辑与浏览组合键**：直接映射 `Command + C / V / X / Z / A / S / F / W / T / R` 为对应的 `Ctrl` 组合键；物理 `Shift` 自然透传（`Command + Shift + Z` 原生转为 `Ctrl + Shift + Z`，不误触中文输入法切换）。
- **终端智能适配**：自动识别前台现代终端窗口，在终端内将 `Command + C / V` 自动转为 `Ctrl + Shift + C / V`（复制/粘贴），同时保留物理 `Ctrl + C` 用于中断进程（`SIGINT`），与 macOS 终端分工一致。
  - 默认支持终端：`windowsterminal.exe`、`wt.exe`、`wezterm-gui.exe`、`alacritty.exe`、`mintty.exe`、`tabby.exe`、`hyper.exe`、`warp.exe`（可在 `config.toml` 中自定义，如需兼容已开启快捷复制粘贴的 `cmd.exe`/`powershell.exe` 可自行追加）。

### 2. Caps Lock 智能双模（实时指示灯反馈）
- **短按（默认 `< 250 ms`）**：吞掉原生大写锁定事件，发送输入法切换快捷键（默认 `Shift`，可在设置中切换为 `Ctrl + Space`）。
- **长按（默认 `>= 250 ms`）**：由独立定时器在按住达到阈值瞬间**立即触发原生 `Caps Lock`**（键盘 Caps 指示灯实时亮起，无需等松手确认）。
- 长按判定阈值支持在界面中 `100 ms ~ 600 ms` 自由拖动或直接输入数值微调。

### 3. Option 按词编辑（默认关闭，仅使用 `右 Alt (RAlt)`）
- 为避免影响左侧 `Alt` 与 `Win` 系统快捷键，Option 按词编辑仅绑定右侧 `右 Alt (RAlt)`，可按需开启。
- 开启后支持 `右 Alt + ← / →`（按词移动光标，配合 `Shift` 按词选中）与 `右 Alt + Backspace`（按词删除）。

## 快捷映射速查表

| 场景 / 功能 | macOS 风格按键 | Windows 实际触发 |
| :--- | :--- | :--- |
| 复制 / 粘贴 / 剪切 | `Command + C / V / X` | `Ctrl + C / V / X` |
| 常用编辑与浏览 | `Command + Z / A / S / F / W / T / R` | `Ctrl + Z / A / S / F / W / T / R` |
| 终端内复制 / 粘贴 | `Command + C / V`（现代终端窗口） | `Ctrl + Shift + C / V` |
| 终端内中断进程 | `Ctrl + C`（物理左 Ctrl） | `Ctrl + C`（原样透传） |
| 切换窗口 / 关闭窗口 / 系统热键 | `Alt + Tab` / `Alt + F4` / `Win + *` | 保持 Windows 原生行为 |
| 切换输入法 / 大写锁定 | 短按 / 长按 `Caps Lock` | `Shift`（或 `Ctrl + Space`）/ 原生 `Caps Lock` |
| 按词移动 / 删除（需开启） | `右 Alt + ← / → / Backspace` | `Ctrl + ← / → / Backspace` |

## 系统与运行环境

- **操作系统**：支持 **Windows 10 / Windows 11（64 位）**；不支持 Windows 7 / 8。
- **零外部运行时依赖**：单可执行文件即可运行，无需安装 AutoHotkey、Python 或 .NET 运行时；配置优先写入程序同级 `config.toml`，若放在 `Program Files` 等只读目录则自动回退至 `%APPDATA%\MacKeys\config.toml`。
- **界面与标题栏适配**：Windows 11 会自动启用与界面同色（`#F4F4F6`）的原生融合标题栏；Windows 10 不支持 `DWMWA_CAPTION_COLOR`，会自动退回系统默认浅色标题栏，不影响功能使用。
- **图形与权限说明**：设置窗口基于 OpenGL 渲染，需常规显卡/核显驱动（无 GPU 加速的远程桌面或极简虚拟机可能无法打开设置窗口）；如需在任务管理器、管理员终端等高权限窗口中生效，请以管理员身份运行或开启内置的管理员权限开机自启。

## 界面与架构设计

- **扁平浅色桌面界面**：基于 `egui` / `eframe` 打造的低饱和浅冷灰（`#F4F4F6` + `#FFFFFF`）极简设置界面，适配 Windows 11 原生 DWM 浅色标题栏与内置 64×64 抗锯齿 `⌘` 图标；支持 `Ctrl + S` 快捷保存、未保存改动状态提示与关闭前二次确认。
- **独立托盘与可靠唤醒**：系统托盘运行于独立 Win32 消息循环线程，窗口最小化隐藏后仍可实时同步运行状态图标与菜单；通过 Win32 `ShowWindow` 强制唤醒机制，保证从托盘「打开设置」、单击托盘图标或重复启动都能即时唤出主窗口。
- **异步注入解耦（防超时卸载 / 防重入）**：`WH_KEYBOARD_LL` 回调内无 `RwLock`、无 `SendInput` 阻塞调用、无堆分配，仅读取单个 `AtomicU64` 快照与 `AtomicBool` 状态，并将待注入键序通过有界通道发往独立 `mackeys-injector` 线程；注入事件自动填充 `MapVirtualKeyW` 硬件扫描码与 `MACKEYS_MAGIC` 魔数标记。
- **单实例互斥与防卡键保护**：启动时创建 `Local\MacKeys_SingleInstance_Mutex` 防止多开冲突；配合 `GetAsyncKeyState` 实时修饰键校验与超时复位机制，避免 UAC/锁屏导致的粘键。
- **非破坏性配置加载**：优先读写可执行文件同级 `config.toml`，权限不足时自动回退至 `%APPDATA%\MacKeys\config.toml`；若现有配置文件格式损坏，保留原文件不覆盖并在界面提示。
- **最高权限静默自启**：通过 `schtasks` 创建带 `/RL HIGHEST` 且附带 `--minimized` 参数的计划任务，开机静默常驻托盘，同时适配中文 Windows 的 OEM/ACP 错误输出解码。
