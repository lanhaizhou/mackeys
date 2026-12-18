use crate::hook::register_bg_handle;
use crate::state::global_state;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::thread;
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HMODULE, HWND};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, PeekMessageW,
    TranslateMessage, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, MSG, PM_NOREMOVE,
    WINEVENT_OUTOFCONTEXT,
};

/// 启动独立的前台窗口监听线程：
/// 仅在窗口切换或恢复时查询进程名并更新全局 AtomicBool `is_terminal`，
/// 彻底解耦键盘钩子，保证键盘钩子回调零延迟。
pub fn spawn_window_watcher() {
    if let Ok(handle) = thread::Builder::new()
        .name("mackeys-window-watcher".to_string())
        .spawn(|| unsafe {
            let mut msg = MSG::default();
            // 强制提前初始化 Win32 线程消息队列，确保发布 thread_id 后 PostThreadMessageW 必定就绪
            let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);

            let tid = GetCurrentThreadId();
            if let Some(state) = global_state() {
                state.watcher_thread_id.store(tid, Ordering::Release);
            }

            // 启动时先检测一次当前前台窗口，初始化 is_terminal 状态
            refresh_current_foreground();

            // 不使用 WINEVENT_SKIPOWNPROCESS，确保切回 MacKeys 设置窗口时也能及时复位 is_terminal
            let fg_hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                HMODULE::default(),
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );

            let min_hook = SetWinEventHook(
                EVENT_SYSTEM_MINIMIZEEND,
                EVENT_SYSTEM_MINIMIZEEND,
                HMODULE::default(),
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );

            while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            if !fg_hook.is_invalid() {
                let _ = UnhookWinEvent(fg_hook);
            }
            if !min_hook.is_invalid() {
                let _ = UnhookWinEvent(min_hook);
            }
        })
    {
        register_bg_handle(handle);
    }
}

/// 立即按当前最新配置刷新前台窗口的终端标记（保存配置后可调用）
pub fn refresh_current_foreground() {
    unsafe {
        let hwnd = GetForegroundWindow();
        update_terminal_flag_for_hwnd(hwnd);
    }
}

/// WinEvent 回调：系统前台窗口变化或窗口取消最小化时触发
unsafe extern "system" fn win_event_proc(
    _h_win_event_hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    if event == EVENT_SYSTEM_FOREGROUND {
        update_terminal_flag_for_hwnd(hwnd);
    } else if event == EVENT_SYSTEM_MINIMIZEEND {
        update_terminal_flag_for_hwnd(GetForegroundWindow());
    }
}

/// 根据 HWND 查询所属进程可执行文件名（小写），并更新全局原子变量
unsafe fn update_terminal_flag_for_hwnd(hwnd: HWND) {
    let Some(state) = global_state() else {
        return;
    };

    if hwnd.0.is_null() {
        state.set_terminal(false);
        return;
    }

    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 {
        state.set_terminal(false);
        return;
    }

    let is_term = query_process_exe_name(pid)
        .map(|exe_lower| {
            state
                .config
                .read()
                .map(|cfg| {
                    cfg.terminal_processes
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case(&exe_lower))
                })
                .unwrap_or(false)
        })
        .unwrap_or(false);

    state.set_terminal(is_term);
}

/// 使用最小权限 PROCESS_QUERY_LIMITED_INFORMATION 查询进程名（支持长路径）
unsafe fn query_process_exe_name(pid: u32) -> Option<String> {
    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut buf = [0u16; 1024];
    let mut size = buf.len() as u32;

    let res = QueryFullProcessImageNameW(
        handle,
        PROCESS_NAME_WIN32,
        PWSTR::from_raw(buf.as_mut_ptr()),
        &mut size,
    );
    let _ = CloseHandle(handle);

    if res.is_err() || size == 0 {
        return None;
    }

    let full_path = String::from_utf16_lossy(&buf[..size as usize]);
    Path::new(&full_path)
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())
}
