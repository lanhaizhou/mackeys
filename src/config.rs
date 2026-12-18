use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// 物理键映射为 macOS Command 键的选项
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandKey {
    /// 物理左 Alt 键（默认，位置最接近 macOS Command）
    LeftAlt,
    /// 物理左 Win 键
    LeftWin,
}

impl Default for CommandKey {
    fn default() -> Self {
        Self::LeftAlt
    }
}


/// Caps Lock 短按触发的输入法切换快捷键
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImeSwitchShortcut {
    /// 单击 Left Shift（适用于微软拼音/搜狗等中文输入法中英切换）
    Shift,
    /// Ctrl + Space
    CtrlSpace,
}

impl Default for ImeSwitchShortcut {
    fn default() -> Self {
        Self::Shift
    }
}

/// 应用持久化配置（保存为本地 config.toml）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// 是否启用 Command 键映射
    pub command_enabled: bool,
    /// Command 键绑定的物理按键（默认 LAlt）
    pub command_key: CommandKey,
    /// 是否启用 Option (仅绑定 RAlt，不占用 LWin) 按词移动/删除（默认关闭）
    pub option_enabled: bool,
    /// 是否启用 Caps Lock 智能双模
    pub caps_lock_enabled: bool,
    /// Caps Lock 短按/长按判定阈值（毫秒，默认 250ms）
    pub caps_lock_threshold_ms: u64,
    /// Caps Lock 短按发送的输入法切换快捷键
    pub ime_switch_shortcut: ImeSwitchShortcut,
    /// 终端智能适配开关（终端内 Cmd+C/V -> Ctrl+Shift+C/V）
    pub terminal_smart_adapt: bool,
    /// 识别为终端的进程名列表（小写）
    pub terminal_processes: Vec<String>,
    /// 关闭主窗口时最小化到系统托盘
    pub minimize_to_tray: bool,
    /// 开机自启（通过 schtasks 最高权限任务计划程序）
    pub autostart: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            command_enabled: true,
            command_key: CommandKey::LeftAlt,
            option_enabled: false,
            caps_lock_enabled: true,
            caps_lock_threshold_ms: 250,
            ime_switch_shortcut: ImeSwitchShortcut::Shift,
            terminal_smart_adapt: true,
            // 默认仅包含原生支持 Ctrl+Shift+C/V 的现代终端，避免旧版 cmd/powershell 无法粘贴
            terminal_processes: vec![
                "windowsterminal.exe".to_string(),
                "wt.exe".to_string(),
                "wezterm-gui.exe".to_string(),
                "alacritty.exe".to_string(),
                "mintty.exe".to_string(),
                "tabby.exe".to_string(),
                "hyper.exe".to_string(),
                "warp.exe".to_string(),
            ],
            minimize_to_tray: true,
            autostart: false,
        }
    }
}

impl AppConfig {
    /// 获取可执行文件同级 config.toml 路径（优先绿色便携）
    pub fn primary_config_path() -> PathBuf {
        if let Ok(mut exe_dir) = std::env::current_exe() {
            exe_dir.pop();
            return exe_dir.join("config.toml");
        }
        PathBuf::from("config.toml")
    }

    /// 获取用户级兜底配置路径（%APPDATA%\MacKeys\config.toml，解决 Program Files 无写权限问题）
    pub fn fallback_config_path() -> Option<PathBuf> {
        std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("MacKeys").join("config.toml"))
    }

    /// 从本地加载配置并附带告警信息与解析失败标记；若配置文件已存在但解析失败，严禁覆盖原文件
    pub fn load_with_warning() -> (Self, Option<String>, bool) {
        let primary = Self::primary_config_path();
        if primary.exists() {
            return Self::load_existing_file(&primary);
        }

        if let Some(fallback) = Self::fallback_config_path() {
            if fallback.exists() {
                return Self::load_existing_file(&fallback);
            }
        }

        let default_cfg = Self::default();
        if let Err(err) = default_cfg.save() {
            return (
                default_cfg,
                Some(format!("初始化默认配置失败（将暂用默认配置运行）: {err}")),
                false,
            );
        }
        (default_cfg, None, false)
    }

    fn load_existing_file(path: &Path) -> (Self, Option<String>, bool) {
        match fs::read_to_string(path) {
            Ok(content) => match toml::from_str::<AppConfig>(&content) {
                Ok(mut cfg) => {
                    cfg.caps_lock_threshold_ms = cfg.caps_lock_threshold_ms.clamp(100, 600);
                    (cfg, None, false)
                }
                Err(e) => (
                    Self::default(),
                    Some(format!(
                        "配置文件 {} 格式有误，已保留原文件未覆盖并临时使用默认配置: {e}",
                        path.display()
                    )),
                    true,
                ),
            },
            Err(e) => (
                Self::default(),
                Some(format!(
                    "读取配置文件 {} 失败，已临时使用默认配置: {e}",
                    path.display()
                )),
                true,
            ),
        }
    }

    /// 将当前配置持久化到本地 config.toml（权限不足时自动回退到 %APPDATA%\MacKeys\config.toml）
    pub fn save(&self) -> Result<(), String> {
        let content =
            toml::to_string_pretty(self).map_err(|e| format!("序列化配置失败: {e}"))?;

        let primary = Self::primary_config_path();
        let fallback = Self::fallback_config_path();

        // 若 exe 同级尚无配置且用户目录已有配置，优先写回用户目录
        let target = if !primary.exists() {
            if let Some(ref fb) = fallback {
                if fb.exists() {
                    fb.clone()
                } else {
                    primary.clone()
                }
            } else {
                primary.clone()
            }
        } else {
            primary.clone()
        };

        match Self::write_file_ensuring_parent(&target, &content) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::PermissionDenied && target == primary => {
                if let Some(fb) = fallback {
                    Self::write_file_ensuring_parent(&fb, &content).map_err(|fb_err| {
                        format!("写入配置文件 {} 失败: {fb_err}", fb.display())
                    })
                } else {
                    Err(format!("写入配置文件 {} 权限不足: {e}", primary.display()))
                }
            }
            Err(e) => Err(format!("写入配置文件 {} 失败: {e}", target.display())),
        }
    }

    fn write_file_ensuring_parent(path: &Path, content: &str) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(path, content)
    }
}
