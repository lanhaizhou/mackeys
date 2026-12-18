# MacKeys

<p align="center">
  <a href="README.md">简体中文</a> · <b>English</b>
</p>

A lightweight, high-performance macOS-style keyboard remapper for Windows built with pure Rust (Edition 2021) and native Win32 APIs. No AutoHotkey or Python runtime required — a single portable executable runs quietly in the system tray, bringing macOS copy/paste, common editing, and IME switching ergonomics to Windows **without breaking native Windows shortcuts**.

<p align="center">
  <img src="docs/preview.svg" alt="MacKeys Settings Preview" width="460" />
</p>

## Quick Start

### Download & Run (Recommended)

No installation or build tools required — single portable executable:

1. [**Download the latest `mackeys.exe`**](https://github.com/lanhaizhou/mackeys/releases/latest/download/mackeys.exe), or browse all versions on the [Releases page](https://github.com/lanhaizhou/mackeys/releases).
2. Place `mackeys.exe` in any preferred folder (e.g., `D:\Tools\MacKeys\`) and double-click to run.
3. On first launch, if Windows Defender / SmartScreen warns about an unsigned app, click **More info** → **Run anyway**.

### Enable Elevated Autostart

1. Right-click `mackeys.exe` and choose **Run as administrator**.
2. Toggle **开机自启 (Autostart)** on in the Preferences card and click **保存并应用 (Save & Apply)** (or toggle it from the tray menu).
3. You can verify the scheduled task in an elevated PowerShell window:
   ```powershell
   schtasks /Query /TN MacKeysAutoStart /V /FO LIST
   ```

### Build from Source

Requires the Rust toolchain (Edition 2021, `rustup` + `stable-x86_64-pc-windows-msvc` recommended):

```powershell
# Static check
cargo check

# Build release binary (no console window, LTO enabled)
cargo build --release

# Run (pass --minimized to start silently in the system tray)
.\target\release\mackeys.exe
```

## Key Features (Zero-Conflict Passthrough)

### 1. Command Key Remapping (Default `Left Alt (LAlt)`, Optional `Left Win (LWin)`)
- **Transparent modifier passthrough**: Holding `LAlt` or `LWin` alone passes through untouched. Only when a target combo is pressed does MacKeys suppress menu activation via the unassigned `0xE8` (`MenuMaskKey`) and send the corresponding `Ctrl` shortcut.
  - With `Left Alt (LAlt)` (default): `Win + *` system shortcuts as well as `Alt + Tab`, `Alt + F4`, `Alt + Space`, `Alt + Mouse click/drag`, and `Ctrl + Alt + *` remain completely native.
  - With `Left Win (LWin)` (ideal for external Mac keyboards or mechanical keyboards in Mac mode): `Alt + *` shortcuts and remaining native `Win` shortcuts (`Win + D / E / L / Tab / Arrows`) remain intact.
- **10 essential editing & browser shortcuts out of the box**: Maps `Command + C / V / X / Z / A / S / F / W / T / R` to their `Ctrl` equivalents, with physical `Shift` naturally passed through (`Command + Shift + Z` → `Ctrl + Shift + Z` without triggering IME toggles).
- **Smart Terminal Adaptation**: Detects modern terminal windows in the foreground and translates `Command + C / V` into `Ctrl + Shift + C / V` (copy/paste), while keeping physical `Ctrl + C` intact for process interrupt (`SIGINT`) — matching macOS terminal ergonomics.
  - Built-in terminal list: `windowsterminal.exe`, `wt.exe`, `wezterm-gui.exe`, `alacritty.exe`, `mintty.exe`, `tabby.exe`, `hyper.exe`, `warp.exe` (customizable in `config.toml`; you can also append `cmd.exe` or `powershell.exe` if needed).

### 2. Dual-Mode Caps Lock (Live LED Feedback)
- **Short tap (default `< 250 ms`)**: Suppresses native Caps Lock and sends the configured IME switch shortcut (default `Shift`, switchable to `Ctrl + Space`).
- **Long press (default `>= 250 ms`)**: A dedicated timer immediately triggers native **Caps Lock** the instant the threshold is reached (lighting up the keyboard Caps LED before you release the key).
- Adjustable threshold from `100 ms` to `600 ms` via slider or direct numeric input.

### 3. Option Word Editing (Off by Default, `Right Alt (RAlt)` Only)
- Bound exclusively to `Right Alt (RAlt)` to avoid interfering with left-hand `Alt` and `Win` shortcuts.
- When enabled, supports `Right Alt + ← / →` (move cursor by word; combine with `Shift` to select by word) and `Right Alt + Backspace` (delete word backward).

## Shortcut Quick Reference

| Action / Context | macOS-Style Shortcut | Windows Output |
| :--- | :--- | :--- |
| Copy / Paste / Cut | `Command + C / V / X` | `Ctrl + C / V / X` |
| Common Edit & Browser | `Command + Z / A / S / F / W / T / R` | `Ctrl + Z / A / S / F / W / T / R` |
| Terminal Copy / Paste | `Command + C / V` (modern terminals) | `Ctrl + Shift + C / V` |
| Terminal Interrupt | `Ctrl + C` (physical Left Ctrl) | `Ctrl + C` (native passthrough) |
| Window Switch / Close / System | `Alt + Tab` / `Alt + F4` / `Win + *` | Native Windows behavior |
| Switch IME / Caps Lock | Tap / Hold `Caps Lock` | `Shift` (or `Ctrl + Space`) / Native `Caps Lock` |
| Word Navigation / Deletion (optional) | `Right Alt + ← / → / Backspace` | `Ctrl + ← / → / Backspace` |

## System Requirements & Compatibility

- **Operating System**: **Windows 10 / Windows 11 (64-bit)**. Windows 7 / 8 are not supported.
- **Zero External Runtime Dependencies**: Single portable `.exe` with no AutoHotkey, Python, or .NET runtime required. Reads/writes `config.toml` alongside the executable and automatically falls back to `%APPDATA%\MacKeys\config.toml` if placed in a read-only directory such as `Program Files`.
- **Title Bar Adaptation**: Automatically applies a matching `#F4F4F6` native DWM light title bar on Windows 11; gracefully falls back to the default light title bar on Windows 10.
- **Graphics & Permissions**: The settings UI renders via OpenGL and requires standard GPU/integrated graphics drivers (headless/non-accelerated RDP sessions or minimal VMs may not render the settings window). To remap inside elevated windows (Task Manager, Admin PowerShell, etc.), run MacKeys as Administrator or enable elevated autostart.

## UI & Architecture Highlights

- **Flat Light Desktop UI**: Built with `egui` / `eframe` in a calm, flat light palette (`#F4F4F6` canvas + `#FFFFFF` cards) with Windows 11 DWM title bar blending, a procedurally generated 64×64 anti-aliased `⌘` icon, `Ctrl + S` quick save, dirty-state indicators, and an unsaved-changes close confirmation dialog.
- **Dedicated Tray & Reliable Wake-Up**: The system tray runs on its own Win32 message loop thread so icon/menu state stays synchronized while hidden, using Win32 `ShowWindow` + `SetForegroundWindow` to reliably wake the settings window from the tray or on relaunch.
- **Decoupled Async Injection**: The `WH_KEYBOARD_LL` hook performs zero locks, zero heap allocations, and zero blocking `SendInput` calls — reading a lock-free `AtomicU64` config snapshot and dispatching key batches to a dedicated `mackeys-injector` thread with `MapVirtualKeyW` hardware scan codes and `MACKEYS_MAGIC` tagging.
- **Single-Instance & Anti-Stuck-Key Protection**: Uses `Local\MacKeys_SingleInstance_Mutex` to prevent duplicate instances, paired with `GetAsyncKeyState` self-healing and timeout resets to prevent stuck modifiers across UAC prompts or lock screens.
- **Non-Destructive Config Loading**: Preserves malformed `config.toml` files without overwriting them and surfaces a clear warning banner in the UI.
- **Silent Elevated Autostart**: Registers a `/RL HIGHEST` Windows Task Scheduler task with `--minimized` for silent startup to the tray.
