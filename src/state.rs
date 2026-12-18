use crate::config::{AppConfig, CommandKey, ImeSwitchShortcut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

/// 供键盘钩子无锁读取的紧凑配置快照（打包于单个 AtomicU64 中）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookConfigSnapshot {
    pub command_enabled: bool,
    pub command_key: CommandKey,
    pub option_enabled: bool,
    pub caps_lock_enabled: bool,
    pub ime_switch_shortcut: ImeSwitchShortcut,
    pub terminal_smart_adapt: bool,
    pub caps_lock_threshold_ms: u64,
    pub generation: u32,
}

impl HookConfigSnapshot {
    const BIT_COMMAND_ENABLED: u64 = 1 << 0;
    const BIT_COMMAND_WIN: u64 = 1 << 1;
    const BIT_OPTION_ENABLED: u64 = 1 << 3;
    const BIT_CAPS_ENABLED: u64 = 1 << 4;
    const BIT_IME_CTRL_SPACE: u64 = 1 << 5;
    const BIT_TERM_ADAPT: u64 = 1 << 6;

    pub fn pack(cfg: &AppConfig, generation: u32) -> u64 {
        let mut bits = 0u64;
        if cfg.command_enabled {
            bits |= Self::BIT_COMMAND_ENABLED;
        }
        if cfg.command_key == CommandKey::LeftWin {
            bits |= Self::BIT_COMMAND_WIN;
        }
        if cfg.option_enabled {
            bits |= Self::BIT_OPTION_ENABLED;
        }
        if cfg.caps_lock_enabled {
            bits |= Self::BIT_CAPS_ENABLED;
        }
        if cfg.ime_switch_shortcut == ImeSwitchShortcut::CtrlSpace {
            bits |= Self::BIT_IME_CTRL_SPACE;
        }
        if cfg.terminal_smart_adapt {
            bits |= Self::BIT_TERM_ADAPT;
        }
        let threshold = cfg.caps_lock_threshold_ms.clamp(100, 600) as u64;
        bits |= (threshold & 0xFFFF) << 16;
        bits |= (generation as u64) << 32;
        bits
    }

    pub fn unpack(bits: u64) -> Self {
        let command_enabled = (bits & Self::BIT_COMMAND_ENABLED) != 0;
        let command_key = if (bits & Self::BIT_COMMAND_WIN) != 0 {
            CommandKey::LeftWin
        } else {
            CommandKey::LeftAlt
        };
        let option_enabled = (bits & Self::BIT_OPTION_ENABLED) != 0;
        let caps_lock_enabled = (bits & Self::BIT_CAPS_ENABLED) != 0;
        let ime_switch_shortcut = if (bits & Self::BIT_IME_CTRL_SPACE) != 0 {
            ImeSwitchShortcut::CtrlSpace
        } else {
            ImeSwitchShortcut::Shift
        };
        let terminal_smart_adapt = (bits & Self::BIT_TERM_ADAPT) != 0;
        let caps_lock_threshold_ms = ((bits >> 16) & 0xFFFF).clamp(100, 600);
        let generation = (bits >> 32) as u32;

        Self {
            command_enabled,
            command_key,
            option_enabled,
            caps_lock_enabled,
            ime_switch_shortcut,
            terminal_smart_adapt,
            caps_lock_threshold_ms,
            generation,
        }
    }
}

/// 全局共享状态，供键盘钩子、窗口监听、UI 与托盘线程协同访问
pub struct SharedState {
    /// 映射总开关（true = Running, false = Paused）
    pub running: AtomicBool,
    /// 前台窗口是否为终端（由 window_watcher 线程写入，keyboard_hook 线程无锁读取）
    pub is_terminal: AtomicBool,
    /// 是否请求彻底退出应用（用于区分“关闭最小化到托盘”与“托盘退出”）
    pub quit_requested: AtomicBool,
    /// 全局键盘钩子安装失败标记
    pub hook_failed: AtomicBool,
    /// 键盘钩子线程 ID（用于退出时投递 WM_QUIT）
    pub hook_thread_id: AtomicU32,
    /// 窗口监听线程 ID（用于退出时投递 WM_QUIT）
    pub watcher_thread_id: AtomicU32,
    /// 托盘线程 ID（用于唤醒刷新图标/菜单与退出时投递 WM_QUIT）
    pub tray_thread_id: AtomicU32,
    /// 异步注入队列中待执行的 SendBatch 数量（用于防止 GetAsyncKeyState 自愈与 SendInput 竞态）
    pub injector_in_flight: AtomicU32,
    /// UI 与托盘共享的 schtasks 并发互斥锁
    autostart_busy: AtomicBool,
    /// 启动时本地 config.toml 解析/读取失败标记（避免托盘操作静默覆盖原文件）
    config_parse_failed: AtomicBool,
    /// 配置代数（每次更新单调递增）
    config_generation: AtomicU32,
    /// 钩子热路径无锁配置快照
    hook_config_bits: AtomicU64,
    /// 热更新完整配置（UI / window_watcher 使用）
    pub config: RwLock<AppConfig>,
    /// 启动/钩子错误或配置解析警告提示
    startup_warning: RwLock<Option<String>>,
}

impl SharedState {
    pub fn new(config: AppConfig) -> Self {
        let initial_gen = 1u32;
        let bits = HookConfigSnapshot::pack(&config, initial_gen);
        Self {
            running: AtomicBool::new(true),
            is_terminal: AtomicBool::new(false),
            quit_requested: AtomicBool::new(false),
            hook_failed: AtomicBool::new(false),
            hook_thread_id: AtomicU32::new(0),
            watcher_thread_id: AtomicU32::new(0),
            tray_thread_id: AtomicU32::new(0),
            injector_in_flight: AtomicU32::new(0),
            autostart_busy: AtomicBool::new(false),
            config_parse_failed: AtomicBool::new(false),
            config_generation: AtomicU32::new(initial_gen),
            hook_config_bits: AtomicU64::new(bits),
            config: RwLock::new(config),
            startup_warning: RwLock::new(None),
        }
    }

    #[inline]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    #[inline]
    pub fn set_running(&self, val: bool) {
        self.running.store(val, Ordering::Release);
    }

    #[inline]
    pub fn toggle_running(&self) -> bool {
        if self.hook_failed.load(Ordering::Acquire) {
            return false;
        }
        let prev = self.running.fetch_xor(true, Ordering::AcqRel);
        !prev
    }

    #[inline]
    pub fn is_terminal(&self) -> bool {
        self.is_terminal.load(Ordering::Acquire)
    }

    #[inline]
    pub fn set_terminal(&self, val: bool) {
        self.is_terminal.store(val, Ordering::Release);
    }

    #[inline]
    pub fn hook_config(&self) -> HookConfigSnapshot {
        HookConfigSnapshot::unpack(self.hook_config_bits.load(Ordering::Acquire))
    }

    pub fn get_config(&self) -> AppConfig {
        self.config
            .read()
            .map(|c| c.clone())
            .unwrap_or_default()
    }

    pub fn update_config(&self, new_cfg: AppConfig) {
        let next_gen = self
            .config_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let bits = HookConfigSnapshot::pack(&new_cfg, next_gen);
        if let Ok(mut guard) = self.config.write() {
            *guard = new_cfg;
        }
        self.hook_config_bits.store(bits, Ordering::Release);
    }

    /// 仅更新已提交配置中的 autostart 字段，绝不把 UI 草稿中的未保存改动连带提交
    pub fn update_autostart_only(&self, enabled: bool) -> AppConfig {
        let mut updated = None;
        if let Ok(mut guard) = self.config.write() {
            guard.autostart = enabled;
            updated = Some(guard.clone());
        }
        updated.unwrap_or_else(|| {
            let mut cfg = AppConfig::default();
            cfg.autostart = enabled;
            cfg
        })
    }

    pub fn set_startup_warning(&self, msg: String) {
        if let Ok(mut guard) = self.startup_warning.write() {
            *guard = Some(msg);
        }
    }

    pub fn get_startup_warning(&self) -> Option<String> {
        self.startup_warning
            .read()
            .ok()
            .and_then(|g| g.clone())
    }

    pub fn clear_startup_warning(&self) {
        if let Ok(mut guard) = self.startup_warning.write() {
            *guard = None;
        }
    }

    #[inline]
    pub fn try_begin_autostart_op(&self) -> bool {
        self.autostart_busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    #[inline]
    pub fn end_autostart_op(&self) {
        self.autostart_busy.store(false, Ordering::Release);
    }

    #[inline]
    pub fn is_config_parse_failed(&self) -> bool {
        self.config_parse_failed.load(Ordering::Acquire)
    }

    #[inline]
    pub fn set_config_parse_failed(&self, val: bool) {
        self.config_parse_failed.store(val, Ordering::Release);
    }
}

/// 全局单例引用，供 Win32 裸回调（WH_KEYBOARD_LL / SetWinEventHook）零开销访问
static GLOBAL_STATE: OnceLock<Arc<SharedState>> = OnceLock::new();

pub fn init_global_state(state: Arc<SharedState>) {
    let _ = GLOBAL_STATE.set(state);
}

#[inline]
pub fn global_state() -> Option<&'static Arc<SharedState>> {
    GLOBAL_STATE.get()
}
