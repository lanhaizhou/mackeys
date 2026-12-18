use crate::mapper::{run_injector_loop, HookAction, InjectorMsg, KeyMapper, MsgBuf, MACKEYS_MAGIC};
use crate::state::global_state;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG,
    PM_NOREMOVE, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

thread_local! {
    /// 键盘钩子线程独占的状态机实例，避免任何互斥锁竞争
    static MAPPER: RefCell<KeyMapper> = const { RefCell::new(KeyMapper::new()) };
}

static INJECTOR_TX: OnceLock<SyncSender<InjectorMsg>> = OnceLock::new();
static BG_HANDLES: OnceLock<Mutex<Vec<JoinHandle<()>>>> = OnceLock::new();
static SHUTDOWN_STARTED: AtomicBool = AtomicBool::new(false);

pub fn register_bg_handle(handle: JoinHandle<()>) {
    let lock = BG_HANDLES.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut vec) = lock.lock() {
        vec.push(handle);
    }
}

/// 启动独立 SendInput 注入线程与底层全局键盘钩子线程（WH_KEYBOARD_LL + 独立消息泵）
pub fn spawn_keyboard_hook() {
    let (tx, rx) = mpsc::sync_channel::<InjectorMsg>(64);
    let _ = INJECTOR_TX.set(tx);

    if let Ok(injector_handle) = thread::Builder::new()
        .name("mackeys-injector".to_string())
        .spawn(move || run_injector_loop(rx))
    {
        register_bg_handle(injector_handle);
    }

    if let Ok(hook_handle) = thread::Builder::new()
        .name("mackeys-keyboard-hook".to_string())
        .spawn(|| unsafe {
            let h_instance = GetModuleHandleW(PCWSTR::null())
                .map(|h| HINSTANCE(h.0))
                .unwrap_or_default();

            let hook_res = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), h_instance, 0);

            let hook = match hook_res {
                Ok(h) => h,
                Err(e) => {
                    if let Some(state) = global_state() {
                        state.hook_failed.store(true, Ordering::Release);
                        state.set_running(false);
                        state.set_startup_warning(format!(
                            "安装全局键盘钩子失败，改键功能不可用: {e}"
                        ));
                        crate::tray::notify_tray_sync();
                    }
                    return;
                }
            };

            let mut msg = MSG::default();
            // 强制提前初始化 Win32 线程消息队列，确保发布 thread_id 后 PostThreadMessageW 必定就绪
            let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);

            let tid = GetCurrentThreadId();
            if let Some(state) = global_state() {
                state.hook_thread_id.store(tid, Ordering::Release);
            }

            while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let _ = UnhookWindowsHookEx(hook);
        })
    {
        register_bg_handle(hook_handle);
    }
}

/// 优雅关闭键盘钩子、注入线程、窗口监听线程与独立托盘线程（幂等）
pub fn shutdown_background_threads() {
    if SHUTDOWN_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }

    // 使用阻塞 send 确保 Shutdown 不会在通道满时丢失，从而保证后续 join 不死锁
    if let Some(tx) = INJECTOR_TX.get() {
        let _ = tx.send(InjectorMsg::Shutdown);
    }

    let mut hook_tid = 0;
    let mut watcher_tid = 0;
    let mut tray_tid = 0;
    let mut posted_hook = false;
    let mut posted_watcher = false;
    let mut posted_tray = false;

    if let Some(state) = global_state() {
        hook_tid = state.hook_thread_id.swap(0, Ordering::AcqRel);
        if hook_tid != 0 {
            unsafe {
                posted_hook = PostThreadMessageW(hook_tid, WM_QUIT, WPARAM(0), LPARAM(0)).is_ok();
            }
        }
        watcher_tid = state.watcher_thread_id.swap(0, Ordering::AcqRel);
        if watcher_tid != 0 {
            unsafe {
                posted_watcher =
                    PostThreadMessageW(watcher_tid, WM_QUIT, WPARAM(0), LPARAM(0)).is_ok();
            }
        }
        tray_tid = state.tray_thread_id.swap(0, Ordering::AcqRel);
        if tray_tid != 0 {
            unsafe {
                posted_tray = PostThreadMessageW(tray_tid, WM_QUIT, WPARAM(0), LPARAM(0)).is_ok();
            }
        }
    }

    // 仅在投递 WM_QUIT 成功（或对应线程未运行/已退出）时 join，避免阻塞退出
    if (hook_tid == 0 || posted_hook)
        && (watcher_tid == 0 || posted_watcher)
        && (tray_tid == 0 || posted_tray)
    {
        if let Some(lock) = BG_HANDLES.get() {
            if let Ok(mut handles) = lock.lock() {
                for handle in handles.drain(..) {
                    let _ = handle.join();
                }
            }
        }
    }
}

/// WH_KEYBOARD_LL 底层键盘钩子回调
/// 严格保证：无锁、无进程查询、无文件 I/O、无堆分配、不直接阻塞调用 SendInput
unsafe extern "system" fn keyboard_proc(n_code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if n_code < 0 {
        return CallNextHookEx(HHOOK::default(), n_code, w_param, l_param);
    }

    let info = &*(l_param.0 as *const KBDLLHOOKSTRUCT);

    // 防死循环检查：本程序通过 SendInput 写入 MACKEYS_MAGIC 的事件一律直接放行
    if info.dwExtraInfo == MACKEYS_MAGIC {
        return CallNextHookEx(HHOOK::default(), n_code, w_param, l_param);
    }

    let Some(state) = global_state() else {
        return CallNextHookEx(HHOOK::default(), n_code, w_param, l_param);
    };

    // 暂停状态时直接放行，并复位状态机与 Caps 定时器
    if !state.is_running() {
        let mut msg_buf = MsgBuf::new();
        MAPPER.with(|m| {
            if let Ok(mut mapper) = m.try_borrow_mut() {
                mapper.reset_if_needed(&mut msg_buf);
            }
        });
        dispatch_msg_buf(state, &msg_buf);
        return CallNextHookEx(HHOOK::default(), n_code, w_param, l_param);
    }

    let msg_type = w_param.0 as u32;
    let is_down = match msg_type {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return CallNextHookEx(HHOOK::default(), n_code, w_param, l_param),
    };

    let is_terminal = state.is_terminal();
    let injector_idle = state.injector_in_flight.load(Ordering::Acquire) == 0;
    let cfg = state.hook_config();
    let mut msg_buf = MsgBuf::new();

    let action = MAPPER.with(|m| match m.try_borrow_mut() {
        Ok(mut mapper) => mapper.handle_key_event(
            info.vkCode,
            is_down,
            is_terminal,
            injector_idle,
            &cfg,
            &mut msg_buf,
        ),
        // 极端重入场景下绝不 panic/abort 跨 FFI 边界，安全放行
        Err(_) => HookAction::Pass,
    });

    dispatch_msg_buf(state, &msg_buf);

    match action {
        HookAction::Block => LRESULT(1),
        HookAction::Pass => CallNextHookEx(HHOOK::default(), n_code, w_param, l_param),
    }
}

#[inline]
fn dispatch_msg_buf(state: &crate::state::SharedState, msg_buf: &MsgBuf) {
    if msg_buf.len == 0 {
        return;
    }
    if let Some(tx) = INJECTOR_TX.get() {
        for msg in msg_buf.items[..msg_buf.len].iter().flatten() {
            let is_batch = matches!(msg, InjectorMsg::SendBatch { .. });
            if is_batch {
                state.injector_in_flight.fetch_add(1, Ordering::AcqRel);
            }
            if tx.try_send(*msg).is_err() && is_batch {
                state.injector_in_flight.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}
