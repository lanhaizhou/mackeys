use crate::autostart;
use crate::hook::{register_bg_handle, shutdown_background_threads};
use crate::state::{global_state, SharedState};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PostThreadMessageW, TranslateMessage, MSG,
};

/// 自定义 Win32 线程消息（WM_APP + 1）：唤醒独立托盘线程同步图标、文案与勾选框
const WM_TRAY_SYNC: u32 = 0x8001;

/// 托盘后台线程同步给 UI 主线程的通知事件
#[derive(Debug, Clone)]
pub enum TrayEvent {
    OpenSettings,
    AutostartUpdated {
        enabled: bool,
        toast: (String, bool),
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawMenuAction {
    ToggleRunning,
    OpenSettings,
    ToggleAutostart,
    Quit,
}

/// 通知独立托盘线程立即刷新菜单与图标状态（可在任意线程调用，不依赖设置窗口是否可见）
pub fn notify_tray_sync() {
    if let Some(state) = global_state() {
        let tid = state.tray_thread_id.load(Ordering::Acquire);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_TRAY_SYNC, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// 轻量级系统托盘句柄（托盘对象实际托管于独立 Win32 消息循环线程）
pub struct TrayController {
    event_rx: Receiver<TrayEvent>,
}

impl TrayController {
    pub fn start(
        state: Arc<SharedState>,
        initial_autostart: bool,
        egui_ctx: egui::Context,
    ) -> Result<Self, String> {
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let (event_tx, event_rx) = mpsc::channel::<TrayEvent>();

        let handle = thread::Builder::new()
            .name("mackeys-tray".to_string())
            .spawn(move || {
                run_tray_thread(state, initial_autostart, egui_ctx, event_tx, init_tx);
            })
            .map_err(|e| format!("启动系统托盘线程失败: {e}"))?;

        register_bg_handle(handle);

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self { event_rx }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("系统托盘线程异常退出".to_string()),
        }
    }

    pub fn try_recv_event(&self) -> Option<TrayEvent> {
        self.event_rx.try_recv().ok()
    }
}

fn run_tray_thread(
    state: Arc<SharedState>,
    initial_autostart: bool,
    egui_ctx: egui::Context,
    event_tx: mpsc::Sender<TrayEvent>,
    init_tx: mpsc::SyncSender<Result<(), String>>,
) {
    let hook_failed = state.hook_failed.load(Ordering::Acquire);
    let initial_running = state.is_running() && !hook_failed;

    let status_item = MenuItem::new(status_label(initial_running, hook_failed), false, None);
    let toggle_item = MenuItem::new(toggle_label(initial_running), !hook_failed, None);
    let open_item = MenuItem::new("打开设置", true, None);
    let autostart_item = CheckMenuItem::new(
        "开机自启 (管理员权限)",
        true,
        initial_autostart,
        None,
    );
    let quit_item = MenuItem::new("退出 MacKeys", true, None);

    let toggle_id = toggle_item.id().clone();
    let open_id = open_item.id().clone();
    let autostart_id = autostart_item.id().clone();
    let quit_id = quit_item.id().clone();

    let menu = Menu::new();
    let append_res = menu
        .append(&status_item)
        .and_then(|()| menu.append(&PredefinedMenuItem::separator()))
        .and_then(|()| menu.append(&toggle_item))
        .and_then(|()| menu.append(&open_item))
        .and_then(|()| menu.append(&autostart_item))
        .and_then(|()| menu.append(&PredefinedMenuItem::separator()))
        .and_then(|()| menu.append(&quit_item));

    if let Err(e) = append_res {
        let _ = init_tx.send(Err(format!("构建托盘菜单失败: {e}")));
        return;
    }

    let icon = match build_rgba_icon(initial_running) {
        Ok(i) => i,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };

    let tray_icon = match TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("MacKeys - macOS 风格改键工具")
        .with_icon(icon)
        .build()
    {
        Ok(t) => t,
        Err(e) => {
            let _ = init_tx.send(Err(format!("创建系统托盘失败: {e}")));
            return;
        }
    };

    // TrayIconBuilder::build 已创建本线程消息队列，此时安全注册 tray_thread_id
    let tid = unsafe { GetCurrentThreadId() };
    state.tray_thread_id.store(tid, Ordering::Release);

    // 托盘菜单点击监听线程
    let tx_menu = event_tx.clone();
    let ctx_menu = egui_ctx.clone();
    let state_menu = Arc::clone(&state);
    if let Err(e) = thread::Builder::new()
        .name("mackeys-tray-menu-listener".to_string())
        .spawn(move || {
            let receiver = MenuEvent::receiver();
            while let Ok(event) = receiver.recv() {
                let Some(action) =
                    map_menu_id(&event.id, &toggle_id, &open_id, &autostart_id, &quit_id)
                else {
                    continue;
                };

                match action {
                    RawMenuAction::ToggleRunning => {
                        let _ = state_menu.toggle_running();
                        notify_tray_sync();
                        ctx_menu.request_repaint();
                    }
                    RawMenuAction::OpenSettings => {
                        wake_window(&ctx_menu);
                        let _ = tx_menu.send(TrayEvent::OpenSettings);
                        ctx_menu.request_repaint();
                    }
                    RawMenuAction::ToggleAutostart => {
                        if !state_menu.try_begin_autostart_op() {
                            // 已有任务在执行时恢复托盘勾选状态，防止并发冲突
                            notify_tray_sync();
                            continue;
                        }
                        let state_worker = Arc::clone(&state_menu);
                        let tx_worker = tx_menu.clone();
                        let ctx_worker = ctx_menu.clone();
                        let spawn_res = thread::Builder::new()
                            .name("mackeys-tray-autostart".to_string())
                            .spawn(move || {
                                let current = state_worker.get_config().autostart;
                                let target = !current;
                                let res = autostart::set_autostart(target);
                                match res {
                                    Ok(()) => {
                                        let updated = state_worker.update_autostart_only(target);
                                        if !state_worker.is_config_parse_failed() {
                                            let _ = updated.save();
                                        }
                                        state_worker.end_autostart_op();
                                        notify_tray_sync();
                                        let msg = if target {
                                            "已开启最高权限开机自启".to_string()
                                        } else {
                                            "已关闭开机自启".to_string()
                                        };
                                        let _ = tx_worker.send(TrayEvent::AutostartUpdated {
                                            enabled: target,
                                            toast: (msg, true),
                                        });
                                    }
                                    Err(err) => {
                                        state_worker.end_autostart_op();
                                        notify_tray_sync();
                                        let _ = tx_worker.send(TrayEvent::AutostartUpdated {
                                            enabled: current,
                                            toast: (err, false),
                                        });
                                    }
                                }
                                ctx_worker.request_repaint();
                            });
                        if spawn_res.is_err() {
                            state_menu.end_autostart_op();
                            notify_tray_sync();
                        }
                    }
                    RawMenuAction::Quit => {
                        state_menu.quit_requested.store(true, Ordering::Release);
                        // 投递 WM_QUIT 并等待托盘线程 drop(tray_icon) 后再继续，消除幽灵图标
                        shutdown_background_threads();
                        ctx_menu.send_viewport_cmd(egui::ViewportCommand::Close);
                        ctx_menu.request_repaint();

                        thread::spawn(|| {
                            thread::sleep(Duration::from_millis(300));
                            std::process::exit(0);
                        });
                        break;
                    }
                }
            }
        })
    {
        state.tray_thread_id.store(0, Ordering::Release);
        drop(tray_icon);
        let _ = init_tx.send(Err(format!("启动托盘菜单监听失败: {e}")));
        return;
    }

    // 托盘左键单击/双击唤出设置窗口
    let ctx_icon = egui_ctx;
    if let Err(e) = thread::Builder::new()
        .name("mackeys-tray-icon-listener".to_string())
        .spawn(move || {
            let receiver = TrayIconEvent::receiver();
            while let Ok(event) = receiver.recv() {
                let should_open = matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    }
                );
                if should_open {
                    wake_window(&ctx_icon);
                    let _ = event_tx.send(TrayEvent::OpenSettings);
                    ctx_icon.request_repaint();
                }
            }
        })
    {
        state.tray_thread_id.store(0, Ordering::Release);
        drop(tray_icon);
        let _ = init_tx.send(Err(format!("启动托盘图标监听失败: {e}")));
        return;
    }

    let _ = init_tx.send(Ok(()));
    // 闭合启动瞬间的状态同步窗口（防止此前 hook_failed 等通知在 tray_thread_id 就绪前丢失）
    notify_tray_sync();

    // 独立托盘 Win32 消息泵：窗口隐藏时仍可即时刷新托盘图标、文案与勾选框
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            if msg.message == WM_TRAY_SYNC {
                let failed = state.hook_failed.load(Ordering::Acquire);
                let running = state.is_running() && !failed;
                let autostart_enabled = state.get_config().autostart;
                status_item.set_text(status_label(running, failed));
                toggle_item.set_text(toggle_label(running));
                toggle_item.set_enabled(!failed);
                if let Ok(new_icon) = build_rgba_icon(running) {
                    let _ = tray_icon.set_icon(Some(new_icon));
                }
                autostart_item.set_checked(autostart_enabled);
            } else {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    // 退出前显式销毁 TrayIcon，彻底避免通知栏残留幽灵图标
    drop(tray_icon);
}

fn wake_window(ctx: &egui::Context) {
    crate::ui::force_show_main_window(ctx);
}

fn map_menu_id(
    id: &MenuId,
    toggle_id: &MenuId,
    open_id: &MenuId,
    autostart_id: &MenuId,
    quit_id: &MenuId,
) -> Option<RawMenuAction> {
    if id == toggle_id {
        Some(RawMenuAction::ToggleRunning)
    } else if id == open_id {
        Some(RawMenuAction::OpenSettings)
    } else if id == autostart_id {
        Some(RawMenuAction::ToggleAutostart)
    } else if id == quit_id {
        Some(RawMenuAction::Quit)
    } else {
        None
    }
}

fn status_label(running: bool, hook_failed: bool) -> &'static str {
    if hook_failed {
        "状态：钩子异常 (Error)"
    } else if running {
        "状态：运行中 (Running)"
    } else {
        "状态：已暂停 (Paused)"
    }
}

fn toggle_label(running: bool) -> &'static str {
    if running {
        "暂停映射"
    } else {
        "恢复映射"
    }
}

/// 纯代码生成 32x32 暗色圆角托盘图标，无需外部 .ico 文件依赖
fn build_rgba_icon(running: bool) -> Result<Icon, String> {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];

    let (accent_r, accent_g, accent_b) = if running {
        (52u8, 211u8, 153u8) // 翠绿：运行中
    } else {
        (251u8, 191u8, 36u8) // 琥珀：已暂停
    };

    for y in 0..SIZE {
        for x in 0..SIZE {
            let idx = (y * SIZE + x) * 4;
            let in_corner = (x < 4 || x >= SIZE - 4) && (y < 4 || y >= SIZE - 4);
            if in_corner {
                rgba[idx + 3] = 0;
                continue;
            }

            let is_ring_h = (y == 11 || y == 20) && (8..=23).contains(&x);
            let is_ring_v = (x == 11 || x == 20) && (8..=23).contains(&y);
            let is_loop_tl = (x == 8 || y == 8) && (8..=11).contains(&x) && (8..=11).contains(&y);
            let is_loop_tr =
                (x == 23 || y == 8) && (20..=23).contains(&x) && (8..=11).contains(&y);
            let is_loop_bl =
                (x == 8 || y == 23) && (8..=11).contains(&x) && (20..=23).contains(&y);
            let is_loop_br =
                (x == 23 || y == 23) && (20..=23).contains(&x) && (20..=23).contains(&y);

            if is_ring_h || is_ring_v || is_loop_tl || is_loop_tr || is_loop_bl || is_loop_br {
                rgba[idx] = accent_r;
                rgba[idx + 1] = accent_g;
                rgba[idx + 2] = accent_b;
                rgba[idx + 3] = 255;
            } else {
                rgba[idx] = 28;
                rgba[idx + 1] = 32;
                rgba[idx + 2] = 40;
                rgba[idx + 3] = 255;
            }
        }
    }

    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).map_err(|e| format!("生成托盘图标失败: {e}"))
}
