use crate::config::{CommandKey, ImeSwitchShortcut};
use crate::state::{global_state, HookConfigSnapshot};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, VIRTUAL_KEY,
    VK_A, VK_BACK, VK_C, VK_CAPITAL, VK_DELETE, VK_DOWN, VK_END, VK_F, VK_F4, VK_HOME, VK_INSERT,
    VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_NEXT, VK_PRIOR, VK_R, VK_RCONTROL,
    VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_S, VK_SPACE, VK_T, VK_TAB, VK_UP, VK_V, VK_W,
    VK_X, VK_Z,
};

/// SendInput 注入事件的自定义魔数（ASCII "MACK"），钩子检测到后直接放行以防止死循环
pub const MACKEYS_MAGIC: usize = 0x4D41_434B;

/// Windows 未分配虚拟键码（MenuMaskKey），用于在合成组合键前静默取消 Alt/Win 菜单激活
pub const VK_MENU_MASK: u16 = 0xE8;

/// 若物理键释放事件在 UAC/锁屏期间丢失，超过该时间后的再次按下将视为失步
const STALE_KEY_TIMEOUT: Duration = Duration::from_millis(1200);
/// 组合键进入 suppressed 态后（按下普通键后硬件停止连发修饰键），允许较长的停顿时间再继续组合操作
const STALE_SUPPRESSED_TIMEOUT: Duration = Duration::from_millis(10_000);
const STALE_CAPS_TIMEOUT: Duration = Duration::from_millis(10_000);

/// 钩子回调决策结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookAction {
    /// 放行给下一个钩子或目标应用
    Pass,
    /// 吞掉原始按键事件
    Block,
}

/// 单步键盘注入指令
#[derive(Debug, Clone, Copy)]
pub struct KeyStep {
    pub vk: u16,
    pub key_up: bool,
}

/// 钩子线程发往独立注入线程的消息（纯 Copy、零堆分配）
#[derive(Debug, Clone, Copy)]
pub enum InjectorMsg {
    SendBatch { steps: [KeyStep; 10], len: usize },
    CapsPressed { token: u64, threshold_ms: u64 },
    CapsReleased { token: u64, shortcut: ImeSwitchShortcut },
    CapsCancel,
    Shutdown,
}

/// 零堆分配的单次回调输出消息缓冲区（防止配置热更新的 CapsCancel 被同帧消息覆写）
pub struct MsgBuf {
    pub items: [Option<InjectorMsg>; 2],
    pub len: usize,
}

impl MsgBuf {
    pub const fn new() -> Self {
        Self {
            items: [None, None],
            len: 0,
        }
    }

    #[inline]
    pub fn push(&mut self, msg: InjectorMsg) {
        if self.len < self.items.len() {
            self.items[self.len] = Some(msg);
            self.len += 1;
        }
    }
}

/// 零堆分配的小容量键码集合，用于记录被映射吞掉的 KeyDown，确保 KeyUp 成对吞掉
struct SmallVkSet {
    items: [u16; 16],
    len: usize,
}

impl SmallVkSet {
    const fn new() -> Self {
        Self {
            items: [0; 16],
            len: 0,
        }
    }

    fn insert(&mut self, vk: u16) {
        if self.contains(vk) {
            return;
        }
        if self.len < self.items.len() {
            self.items[self.len] = vk;
            self.len += 1;
        }
    }

    fn contains(&self, vk: u16) -> bool {
        self.items[..self.len].contains(&vk)
    }

    fn remove(&mut self, vk: u16) -> bool {
        if let Some(pos) = self.items[..self.len].iter().position(|&x| x == vk) {
            self.len -= 1;
            self.items[pos] = self.items[self.len];
            true
        } else {
            false
        }
    }

    fn clear(&mut self) {
        self.len = 0;
    }
}

/// 核心改键状态机（仅在键盘钩子单线程内访问，无锁、零堆分配、不直接调用 SendInput）
pub struct KeyMapper {
    last_generation: u32,

    // 物理修饰键状态（仅由非 MACKEYS_MAGIC 事件更新，彻底消除与异步 SendInput 的竞态）
    phys_lctrl: bool,
    phys_rctrl: bool,
    phys_lshift: bool,
    phys_rshift: bool,
    phys_lwin: bool,
    phys_rwin: bool,
    phys_lalt: bool,
    phys_ralt: bool,

    cmd_phys_down: bool,
    cmd_suppressed: bool,
    /// 非 0 时表示已通过异步通道重按 cmd_vk（如 LAlt+C 后不松手切 Tab/F4），释放时必须经同一 FIFO 通道发出 Up
    cmd_async_vk: u16,
    cmd_last_event: Option<Instant>,

    opt_phys_down: bool,
    opt_suppressed: bool,
    opt_last_event: Option<Instant>,

    caps_phys_down: bool,
    caps_token: u64,
    caps_last_event: Option<Instant>,

    swallowed_up_keys: SmallVkSet,
    /// 记录经由异步注入通道发送 Down 的按键，释放时经同一 FIFO 通道发送 Up 保证严格保序
    async_up_keys: SmallVkSet,
}

impl KeyMapper {
    pub const fn new() -> Self {
        Self {
            last_generation: 0,
            phys_lctrl: false,
            phys_rctrl: false,
            phys_lshift: false,
            phys_rshift: false,
            phys_lwin: false,
            phys_rwin: false,
            phys_lalt: false,
            phys_ralt: false,
            cmd_phys_down: false,
            cmd_suppressed: false,
            cmd_async_vk: 0,
            cmd_last_event: None,
            opt_phys_down: false,
            opt_suppressed: false,
            opt_last_event: None,
            caps_phys_down: false,
            caps_token: 0,
            caps_last_event: None,
            swallowed_up_keys: SmallVkSet::new(),
            async_up_keys: SmallVkSet::new(),
        }
    }

    /// 暂停或配置热更新时复位状态机，取消未完成的 Caps Lock 定时并安全释放异步按下的修饰键
    pub fn reset_if_needed(&mut self, out: &mut MsgBuf) {
        let cancel_caps = self.caps_phys_down;
        let async_cmd_vk = self.cmd_async_vk;
        self.phys_lctrl = false;
        self.phys_rctrl = false;
        self.phys_lshift = false;
        self.phys_rshift = false;
        self.phys_lwin = false;
        self.phys_rwin = false;
        self.phys_lalt = false;
        self.phys_ralt = false;
        self.cmd_phys_down = false;
        self.cmd_suppressed = false;
        self.cmd_async_vk = 0;
        self.cmd_last_event = None;
        self.opt_phys_down = false;
        self.opt_suppressed = false;
        self.opt_last_event = None;
        self.caps_phys_down = false;
        self.caps_last_event = None;
        self.swallowed_up_keys.clear();
        self.async_up_keys.clear();
        if cancel_caps {
            out.push(InjectorMsg::CapsCancel);
        }
        if async_cmd_vk != 0 {
            let mut steps = [KeyStep {
                vk: 0,
                key_up: false,
            }; 10];
            steps[0] = KeyStep {
                vk: async_cmd_vk,
                key_up: true,
            };
            out.push(InjectorMsg::SendBatch { steps, len: 1 });
        }
    }

    /// 处理单次非注入键盘钩子事件
    pub fn handle_key_event(
        &mut self,
        vk_code: u32,
        is_down: bool,
        is_terminal: bool,
        injector_idle: bool,
        cfg: &HookConfigSnapshot,
        out: &mut MsgBuf,
    ) -> HookAction {
        if self.last_generation != cfg.generation {
            self.last_generation = cfg.generation;
            self.reset_if_needed(out);
        }

        let vk = VIRTUAL_KEY(vk_code as u16);

        // 0. 跟踪非注入物理修饰键状态
        match vk {
            VK_LCONTROL => {
                self.phys_lctrl = is_down;
                return HookAction::Pass;
            }
            VK_RCONTROL => {
                self.phys_rctrl = is_down;
                return HookAction::Pass;
            }
            VK_LSHIFT => {
                self.phys_lshift = is_down;
                return HookAction::Pass;
            }
            VK_RSHIFT => {
                self.phys_rshift = is_down;
                return HookAction::Pass;
            }
            VK_RWIN => {
                self.phys_rwin = is_down;
                return HookAction::Pass;
            }
            VK_LMENU => self.phys_lalt = is_down,
            VK_RMENU => self.phys_ralt = is_down,
            VK_LWIN => self.phys_lwin = is_down,
            _ => {}
        }

        // 1. Caps Lock 智能双模（按下即刻开始计时，满阈值立即亮灯触发）
        if cfg.caps_lock_enabled && vk == VK_CAPITAL {
            return self.handle_caps_lock(is_down, injector_idle, cfg, out);
        }

        // 根据配置决定物理 Command 键（Option 仅绑定 RAlt，绝不占用 LWin）
        let cmd_vk = match cfg.command_key {
            CommandKey::LeftAlt => VK_LMENU,
            CommandKey::LeftWin => VK_LWIN,
        };

        // 2. 物理 Command 键透明放行/状态跟踪
        if cfg.command_enabled && vk == cmd_vk {
            return self.handle_cmd_modifier(is_down, out);
        }

        // 3. 物理 Option 键（仅 RAlt）透明放行/状态跟踪
        if cfg.option_enabled && vk == VK_RMENU {
            return self.handle_opt_modifier(is_down);
        }

        // 4. 成对处理此前被拦截或经异步通道发送 Down 的普通键 KeyUp
        if !is_down {
            if self.async_up_keys.remove(vk.0) {
                let mut steps = [KeyStep {
                    vk: 0,
                    key_up: false,
                }; 10];
                steps[0] = KeyStep {
                    vk: vk.0,
                    key_up: true,
                };
                out.push(InjectorMsg::SendBatch { steps, len: 1 });
                return HookAction::Block;
            }
            if self.swallowed_up_keys.remove(vk.0) {
                return HookAction::Block;
            }
            return HookAction::Pass;
        }

        // 5. Command 组合键处理（仅拦截目标白名单键，其余一律原生放行）
        if cfg.command_enabled && self.cmd_phys_down {
            return self.handle_cmd_combo_down(
                vk,
                cmd_vk,
                is_terminal,
                injector_idle,
                cfg,
                out,
            );
        }

        // 6. Option (RAlt) 按词移动/删除
        if cfg.option_enabled && self.opt_phys_down {
            return self.handle_opt_combo_down(vk, cmd_vk, injector_idle, out);
        }

        HookAction::Pass
    }

    fn handle_cmd_modifier(&mut self, is_down: bool, out: &mut MsgBuf) -> HookAction {
        let now = Instant::now();
        if is_down {
            if self.cmd_suppressed || self.cmd_async_vk != 0 {
                let stale = self
                    .cmd_last_event
                    .map(|t| now.duration_since(t) > STALE_KEY_TIMEOUT)
                    .unwrap_or(true);
                if !stale {
                    // 已被抑制或处于异步恢复态的按住连发，吞掉避免与异步状态冲突
                    self.cmd_last_event = Some(now);
                    return HookAction::Block;
                }
                self.cmd_suppressed = false;
                self.cmd_async_vk = 0;
            }
            self.cmd_phys_down = true;
            self.cmd_last_event = Some(now);
            // 透明放行：保证 Alt+Tab、Alt+F4、Alt+鼠标、Win+D/E/L 等原生快捷键 100% 正常
            return HookAction::Pass;
        }

        self.cmd_phys_down = false;
        self.cmd_last_event = None;
        if self.cmd_async_vk != 0 {
            let async_vk = self.cmd_async_vk;
            self.cmd_async_vk = 0;
            let mut steps = [KeyStep {
                vk: 0,
                key_up: false,
            }; 10];
            steps[0] = KeyStep {
                vk: async_vk,
                key_up: true,
            };
            out.push(InjectorMsg::SendBatch { steps, len: 1 });
            return HookAction::Block;
        }
        if self.cmd_suppressed {
            self.cmd_suppressed = false;
            // 触发组合键时已代发过 cmd_vk Up，此处吞掉物理释放事件
            return HookAction::Block;
        }
        HookAction::Pass
    }

    fn handle_opt_modifier(&mut self, is_down: bool) -> HookAction {
        let now = Instant::now();
        if is_down {
            if self.opt_suppressed {
                let stale = self
                    .opt_last_event
                    .map(|t| now.duration_since(t) > STALE_KEY_TIMEOUT)
                    .unwrap_or(true);
                if !stale {
                    self.opt_last_event = Some(now);
                    return HookAction::Block;
                }
                self.opt_suppressed = false;
            }
            self.opt_phys_down = true;
            self.opt_last_event = Some(now);
            return HookAction::Pass;
        }

        self.opt_phys_down = false;
        self.opt_last_event = None;
        if self.opt_suppressed {
            self.opt_suppressed = false;
            return HookAction::Block;
        }
        HookAction::Pass
    }

    fn handle_cmd_combo_down(
        &mut self,
        vk: VIRTUAL_KEY,
        cmd_vk: VIRTUAL_KEY,
        is_terminal: bool,
        injector_idle: bool,
        cfg: &HookConfigSnapshot,
        out: &mut MsgBuf,
    ) -> HookAction {
        // 锁屏 (Win+L) / UAC 丢失 KeyUp 后的自愈校验
        if !self.cmd_suppressed {
            if injector_idle && !is_key_async_down(cmd_vk) {
                self.clear_cmd_state(cmd_vk);
                return HookAction::Pass;
            }
        } else {
            let stale = self
                .cmd_last_event
                .map(|t| t.elapsed() > STALE_SUPPRESSED_TIMEOUT)
                .unwrap_or(true);
            if stale {
                self.clear_cmd_state(cmd_vk);
                return HookAction::Pass;
            }
        }

        // 冲突保护：基于物理状态判定，不与异步注入的 LCtrl/LShift 产生竞态
        if self.is_phys_ctrl_down(injector_idle) || self.is_phys_ralt_down() {
            return HookAction::Pass;
        }
        if cmd_vk == VK_LMENU && self.is_phys_win_down(cmd_vk) {
            return HookAction::Pass;
        }
        if cmd_vk == VK_LWIN && self.is_phys_lalt_down(cmd_vk) {
            return HookAction::Pass;
        }

        if !is_target_cmd_key(vk) {
            // 按住 LAlt 先 Cmd+C 再不松手直接 Tab / F4：
            // 将恢复 Down 与后续 Up 全部纳入同一异步 FIFO 队列，确保绝对保序、零粘键竞态
            if matches!(vk, VK_TAB | VK_F4) {
                if self.cmd_suppressed {
                    let mut steps = [KeyStep {
                        vk: 0,
                        key_up: false,
                    }; 10];
                    steps[0] = KeyStep {
                        vk: cmd_vk.0,
                        key_up: false,
                    };
                    steps[1] = KeyStep {
                        vk: vk.0,
                        key_up: false,
                    };
                    out.push(InjectorMsg::SendBatch { steps, len: 2 });
                    self.cmd_suppressed = false;
                    self.cmd_async_vk = cmd_vk.0;
                    self.async_up_keys.insert(vk.0);
                    self.cmd_last_event = Some(Instant::now());
                    return HookAction::Block;
                } else if self.cmd_async_vk != 0 {
                    let mut steps = [KeyStep {
                        vk: 0,
                        key_up: false,
                    }; 10];
                    steps[0] = KeyStep {
                        vk: vk.0,
                        key_up: false,
                    };
                    out.push(InjectorMsg::SendBatch { steps, len: 1 });
                    self.async_up_keys.insert(vk.0);
                    self.cmd_last_event = Some(Instant::now());
                    return HookAction::Block;
                }
            }
            return HookAction::Pass;
        }

        let mut steps = [KeyStep {
            vk: 0,
            key_up: false,
        }; 10];
        let mut len = 0usize;

        // 首次命中目标键时，先用 MenuMaskKey (0xE8) 静默释放物理 cmd_vk，防止松键弹出菜单/开始菜单
        if !self.cmd_suppressed {
            self.cmd_async_vk = 0;
            steps[len] = KeyStep {
                vk: VK_MENU_MASK,
                key_up: false,
            };
            len += 1;
            steps[len] = KeyStep {
                vk: cmd_vk.0,
                key_up: true,
            };
            len += 1;
            steps[len] = KeyStep {
                vk: VK_MENU_MASK,
                key_up: true,
            };
            len += 1;
            self.cmd_suppressed = true;
        }
        self.cmd_last_event = Some(Instant::now());

        let need_shift = cfg.terminal_smart_adapt
            && is_terminal
            && !self.is_phys_shift_down(injector_idle)
            && (vk == VK_C || vk == VK_V);

        steps[len] = KeyStep {
            vk: VK_LCONTROL.0,
            key_up: false,
        };
        len += 1;

        if need_shift {
            steps[len] = KeyStep {
                vk: VK_LSHIFT.0,
                key_up: false,
            };
            len += 1;
        }

        steps[len] = KeyStep {
            vk: vk.0,
            key_up: false,
        };
        len += 1;
        steps[len] = KeyStep {
            vk: vk.0,
            key_up: true,
        };
        len += 1;

        if need_shift {
            steps[len] = KeyStep {
                vk: VK_LSHIFT.0,
                key_up: true,
            };
            len += 1;
        }

        steps[len] = KeyStep {
            vk: VK_LCONTROL.0,
            key_up: true,
        };
        len += 1;

        out.push(InjectorMsg::SendBatch { steps, len });
        self.swallowed_up_keys.insert(vk.0);
        HookAction::Block
    }

    fn handle_opt_combo_down(
        &mut self,
        vk: VIRTUAL_KEY,
        cmd_vk: VIRTUAL_KEY,
        injector_idle: bool,
        out: &mut MsgBuf,
    ) -> HookAction {
        // 失步自愈校验
        if !self.opt_suppressed {
            if injector_idle && !is_key_async_down(VK_RMENU) {
                self.clear_opt_state();
                return HookAction::Pass;
            }
        } else {
            let stale = self
                .opt_last_event
                .map(|t| t.elapsed() > STALE_SUPPRESSED_TIMEOUT)
                .unwrap_or(true);
            if stale {
                self.clear_opt_state();
                return HookAction::Pass;
            }
        }

        if self.is_phys_ctrl_down(injector_idle)
            || self.is_phys_win_down(cmd_vk)
            || self.is_phys_lalt_down(cmd_vk)
        {
            return HookAction::Pass;
        }

        if vk != VK_LEFT && vk != VK_RIGHT && vk != VK_BACK {
            return HookAction::Pass;
        }

        let mut steps = [KeyStep {
            vk: 0,
            key_up: false,
        }; 10];
        let mut len = 0usize;

        if !self.opt_suppressed {
            steps[len] = KeyStep {
                vk: VK_MENU_MASK,
                key_up: false,
            };
            len += 1;
            steps[len] = KeyStep {
                vk: VK_RMENU.0,
                key_up: true,
            };
            len += 1;
            steps[len] = KeyStep {
                vk: VK_MENU_MASK,
                key_up: true,
            };
            len += 1;
            self.opt_suppressed = true;
        }
        self.opt_last_event = Some(Instant::now());

        steps[len] = KeyStep {
            vk: VK_LCONTROL.0,
            key_up: false,
        };
        len += 1;
        steps[len] = KeyStep {
            vk: vk.0,
            key_up: false,
        };
        len += 1;
        steps[len] = KeyStep {
            vk: vk.0,
            key_up: true,
        };
        len += 1;
        steps[len] = KeyStep {
            vk: VK_LCONTROL.0,
            key_up: true,
        };
        len += 1;

        out.push(InjectorMsg::SendBatch { steps, len });
        self.swallowed_up_keys.insert(vk.0);
        HookAction::Block
    }

    fn handle_caps_lock(
        &mut self,
        is_down: bool,
        injector_idle: bool,
        cfg: &HookConfigSnapshot,
        out: &mut MsgBuf,
    ) -> HookAction {
        let cmd_vk = match cfg.command_key {
            CommandKey::LeftAlt => VK_LMENU,
            CommandKey::LeftWin => VK_LWIN,
        };
        let now = Instant::now();
        if is_down {
            // 若与其他物理修饰键联用，交由系统原样处理
            if !self.caps_phys_down
                && (self.is_phys_ctrl_down(injector_idle)
                    || self.is_phys_lalt_down(cmd_vk)
                    || self.is_phys_ralt_down()
                    || self.is_phys_win_down(cmd_vk))
            {
                return HookAction::Pass;
            }

            if self.caps_phys_down {
                let stale = self
                    .caps_last_event
                    .map(|t| now.duration_since(t) > STALE_CAPS_TIMEOUT)
                    .unwrap_or(true);
                if !stale {
                    self.caps_last_event = Some(now);
                    return HookAction::Block;
                }
            }

            self.caps_phys_down = true;
            self.caps_token = self.caps_token.wrapping_add(1);
            self.caps_last_event = Some(now);
            out.push(InjectorMsg::CapsPressed {
                token: self.caps_token,
                threshold_ms: cfg.caps_lock_threshold_ms,
            });
            return HookAction::Block;
        }

        if self.caps_phys_down {
            self.caps_phys_down = false;
            self.caps_last_event = None;
            out.push(InjectorMsg::CapsReleased {
                token: self.caps_token,
                shortcut: cfg.ime_switch_shortcut,
            });
            return HookAction::Block;
        }

        HookAction::Pass
    }

    #[inline]
    fn clear_cmd_state(&mut self, cmd_vk: VIRTUAL_KEY) {
        self.cmd_phys_down = false;
        self.cmd_suppressed = false;
        self.cmd_async_vk = 0;
        self.cmd_last_event = None;
        if cmd_vk == VK_LMENU {
            self.phys_lalt = false;
        } else {
            self.phys_lwin = false;
        }
    }

    #[inline]
    fn clear_opt_state(&mut self) {
        self.opt_phys_down = false;
        self.opt_suppressed = false;
        self.opt_last_event = None;
        self.phys_ralt = false;
    }

    #[inline]
    fn is_phys_ctrl_down(&mut self, injector_idle: bool) -> bool {
        if self.phys_lctrl && injector_idle && !is_key_async_down(VK_LCONTROL) {
            self.phys_lctrl = false;
        }
        if self.phys_rctrl && !is_key_async_down(VK_RCONTROL) {
            self.phys_rctrl = false;
        }
        self.phys_lctrl || self.phys_rctrl
    }

    #[inline]
    fn is_phys_shift_down(&mut self, injector_idle: bool) -> bool {
        if self.phys_lshift && injector_idle && !is_key_async_down(VK_LSHIFT) {
            self.phys_lshift = false;
        }
        if self.phys_rshift && !is_key_async_down(VK_RSHIFT) {
            self.phys_rshift = false;
        }
        self.phys_lshift || self.phys_rshift
    }

    #[inline]
    fn is_phys_win_down(&mut self, cmd_vk: VIRTUAL_KEY) -> bool {
        if self.phys_lwin
            && !(cmd_vk == VK_LWIN && self.cmd_suppressed)
            && !is_key_async_down(VK_LWIN)
        {
            self.phys_lwin = false;
        }
        if self.phys_rwin && !is_key_async_down(VK_RWIN) {
            self.phys_rwin = false;
        }
        self.phys_lwin || self.phys_rwin
    }

    #[inline]
    fn is_phys_lalt_down(&mut self, cmd_vk: VIRTUAL_KEY) -> bool {
        if self.phys_lalt
            && !(cmd_vk == VK_LMENU && self.cmd_suppressed)
            && !is_key_async_down(VK_LMENU)
        {
            self.phys_lalt = false;
        }
        self.phys_lalt
    }

    #[inline]
    fn is_phys_ralt_down(&mut self) -> bool {
        if self.phys_ralt && !self.opt_suppressed && !is_key_async_down(VK_RMENU) {
            self.phys_ralt = false;
        }
        self.phys_ralt
    }
}

/// 判断按键是否属于当前配置的 Command 映射范围
#[inline]
fn is_target_cmd_key(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_C | VK_V | VK_X | VK_Z | VK_A | VK_S | VK_F | VK_W | VK_T | VK_R
    )
}

#[inline]
fn is_key_async_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000) != 0 }
}

/// 独立注入线程主循环：负责异步执行 SendInput 以及 Caps Lock 实时长按计时
pub fn run_injector_loop(rx: Receiver<InjectorMsg>) {
    // (token, trigger_deadline, already_triggered_capslock)
    let mut caps_pending: Option<(u64, Instant, bool)> = None;

    loop {
        let msg = if let Some((token, deadline, false)) = caps_pending {
            let now = Instant::now();
            if now >= deadline {
                if global_state().map(|s| s.is_running()).unwrap_or(false) {
                    send_tap_vk(VK_CAPITAL.0);
                    caps_pending = Some((token, deadline, true));
                } else {
                    caps_pending = None;
                }
                continue;
            }
            match rx.recv_timeout(deadline.saturating_duration_since(now)) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => {
                    if global_state().map(|s| s.is_running()).unwrap_or(false) {
                        send_tap_vk(VK_CAPITAL.0);
                        caps_pending = Some((token, deadline, true));
                    } else {
                        caps_pending = None;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(m) => m,
                Err(_) => break,
            }
        };

        match msg {
            InjectorMsg::SendBatch { steps, len } => {
                send_step_batch(&steps[..len.min(steps.len())]);
                if let Some(state) = global_state() {
                    state.injector_in_flight.fetch_sub(1, Ordering::AcqRel);
                }
            }
            InjectorMsg::CapsPressed {
                token,
                threshold_ms,
            } => {
                caps_pending = Some((
                    token,
                    Instant::now() + Duration::from_millis(threshold_ms),
                    false,
                ));
            }
            InjectorMsg::CapsReleased { token, shortcut } => {
                if let Some((pending_token, _, triggered)) = caps_pending {
                    if pending_token == token {
                        caps_pending = None;
                        if !triggered && global_state().map(|s| s.is_running()).unwrap_or(false) {
                            send_ime_switch(shortcut);
                        }
                    }
                }
            }
            InjectorMsg::CapsCancel => {
                caps_pending = None;
            }
            InjectorMsg::Shutdown => {
                break;
            }
        }
    }
}

fn send_ime_switch(shortcut: ImeSwitchShortcut) {
    match shortcut {
        ImeSwitchShortcut::Shift => send_tap_vk(VK_LSHIFT.0),
        ImeSwitchShortcut::CtrlSpace => {
            let steps = [
                KeyStep {
                    vk: VK_LCONTROL.0,
                    key_up: false,
                },
                KeyStep {
                    vk: VK_SPACE.0,
                    key_up: false,
                },
                KeyStep {
                    vk: VK_SPACE.0,
                    key_up: true,
                },
                KeyStep {
                    vk: VK_LCONTROL.0,
                    key_up: true,
                },
            ];
            send_step_batch(&steps);
        }
    }
}

fn send_tap_vk(vk: u16) {
    let steps = [
        KeyStep { vk, key_up: false },
        KeyStep { vk, key_up: true },
    ];
    send_step_batch(&steps);
}

fn send_step_batch(steps: &[KeyStep]) {
    if steps.is_empty() {
        return;
    }
    let mut buf = [INPUT::default(); 10];
    let count = steps.len().min(buf.len());
    for (dst, step) in buf.iter_mut().zip(steps.iter()).take(count) {
        *dst = make_key_input(step.vk, step.key_up);
    }
    unsafe {
        SendInput(&buf[..count], std::mem::size_of::<INPUT>() as i32);
    }
}

#[inline]
fn is_extended_vk(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_INSERT
            | VK_DELETE
            | VK_RCONTROL
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
    )
}

#[inline]
fn make_key_input(vk_u16: u16, key_up: bool) -> INPUT {
    let vk = VIRTUAL_KEY(vk_u16);
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    if is_extended_vk(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let scan = if vk_u16 == VK_MENU_MASK {
        0
    } else {
        unsafe { MapVirtualKeyW(vk_u16 as u32, MAPVK_VK_TO_VSC) as u16 }
    };

    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: MACKEYS_MAGIC,
            },
        },
    }
}
