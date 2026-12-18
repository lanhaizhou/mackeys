use crate::autostart::{self, AutostartQuery};
use crate::config::{AppConfig, CommandKey, ImeSwitchShortcut};
use crate::hook::shutdown_background_threads;
use crate::state::SharedState;
use crate::tray::{self, TrayController, TrayEvent};
use crate::window_watcher;
use eframe::egui;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, HANDLE, HWND, WAIT_OBJECT_0};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, WaitForSingleObject, INFINITE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetWindowThreadProcessId, IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE,
    SW_SHOW,
};

// ── Design Tokens (Inspired by alma.now — Flat Editorial Light Gray) ───────
// 克制、扁平、无投影的浅冷灰色阶：画布 #F4F4F6 + 纯白卡片 #FFFFFF + 1px 细边框 #E3E3E8，
// 主操作与激活控件统一采用沉稳深炭灰 #45474E，仅在状态反馈处保留极简语义色。
const C_BG: egui::Color32 = egui::Color32::from_rgb(244, 244, 246); // --bg: #f4f4f6
const C_CARD: egui::Color32 = egui::Color32::from_rgb(255, 255, 255); // --card: #ffffff
const C_CARD_2: egui::Color32 = egui::Color32::from_rgb(249, 249, 251); // --card-2: #f9f9fb
const C_PILL: egui::Color32 = egui::Color32::from_rgb(241, 241, 244); // --pill: #f1f1f4
const C_PILL_HOVER: egui::Color32 = egui::Color32::from_rgb(233, 233, 238); // hover: #e9e9ee
const C_SEL: egui::Color32 = egui::Color32::from_rgb(236, 236, 239); // --sel: #ececef

const C_LINE: egui::Color32 = egui::Color32::from_rgb(227, 227, 232); // --line: #e3e3e8
const C_LINE_2: egui::Color32 = egui::Color32::from_rgb(236, 236, 240); // --line-2: #ececf0

const C_FG: egui::Color32 = egui::Color32::from_rgb(28, 28, 33); // --fg: #1c1c21
const C_FG_2: egui::Color32 = egui::Color32::from_rgb(75, 75, 83); // --fg-2: #4b4b53
const C_MUTED: egui::Color32 = egui::Color32::from_rgb(133, 133, 141); // --muted: #85858d
const C_FAINT: egui::Color32 = egui::Color32::from_rgb(185, 185, 194); // --faint: #b9b9c2

const C_ACCENT: egui::Color32 = egui::Color32::from_rgb(69, 71, 78); // --accent: #45474e
const C_ACCENT_HOVER: egui::Color32 = egui::Color32::from_rgb(56, 58, 64); // --accent-hover: #383a40
const C_TRACK_OFF: egui::Color32 = egui::Color32::from_rgb(220, 220, 228);
const C_TRACK_OFF_HOVER: egui::Color32 = egui::Color32::from_rgb(206, 206, 216);

const C_GREEN: egui::Color32 = egui::Color32::from_rgb(47, 158, 91); // --green: #2f9e5b
const C_GREEN_SOFT: egui::Color32 = egui::Color32::from_rgb(236, 247, 240);
const C_GREEN_BORDER: egui::Color32 = egui::Color32::from_rgb(194, 232, 209);
const C_AMBER: egui::Color32 = egui::Color32::from_rgb(217, 138, 28); // --amber: #d98a1c
const C_AMBER_SOFT: egui::Color32 = egui::Color32::from_rgb(253, 246, 234);
const C_AMBER_BORDER: egui::Color32 = egui::Color32::from_rgb(242, 214, 166);
const C_DANGER: egui::Color32 = egui::Color32::from_rgb(214, 54, 56);
const C_DANGER_SOFT: egui::Color32 = egui::Color32::from_rgb(253, 242, 242);
const C_DANGER_BORDER: egui::Color32 = egui::Color32::from_rgb(245, 200, 200);

const LABEL_COL_WIDTH: f32 = 58.0;

enum UiAsyncMsg {
    InitialAutostart(AutostartQuery),
    AutostartSaveResult {
        target: bool,
        result: Result<(), String>,
    },
}

pub struct MacKeysApp {
    state: Arc<SharedState>,
    draft_config: AppConfig,
    committed_config: AppConfig,
    committed_autostart: bool,
    saving_autostart: bool,
    tray: Option<TrayController>,
    tray_error: Option<String>,
    toast_msg: Option<(String, bool, Instant)>,
    async_tx: Sender<UiAsyncMsg>,
    async_rx: Receiver<UiAsyncMsg>,
    titlebar_styled: bool,
    confirm_close_modal: bool,
    pending_close_after_save: bool,
}

impl MacKeysApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        state: Arc<SharedState>,
        wakeup_event_raw: Option<usize>,
    ) -> Self {
        configure_light_theme_and_fonts(&cc.egui_ctx);

        let draft_config = state.get_config();
        let committed_config = draft_config.clone();
        let initial_autostart = draft_config.autostart;

        let (tray, tray_error) = match TrayController::start(
            Arc::clone(&state),
            initial_autostart,
            cc.egui_ctx.clone(),
        ) {
            Ok(t) => (Some(t), None),
            Err(e) => {
                // 托盘创建失败时强制显示主窗口，避免变成无入口的隐藏进程
                cc.egui_ctx
                    .send_viewport_cmd(egui::ViewportCommand::Visible(true));
                (None, Some(e))
            }
        };

        let (async_tx, async_rx) = mpsc::channel::<UiAsyncMsg>();
        let tx_init = async_tx.clone();
        let ctx_init = cc.egui_ctx.clone();
        let state_init = Arc::clone(&state);
        thread::Builder::new()
            .name("mackeys-autostart-probe".to_string())
            .spawn(move || {
                if !state_init.try_begin_autostart_op() {
                    return;
                }
                let query = autostart::query_autostart();
                match query {
                    AutostartQuery::Enabled => {
                        state_init.update_autostart_only(true);
                        tray::notify_tray_sync();
                    }
                    AutostartQuery::Disabled => {
                        state_init.update_autostart_only(false);
                        tray::notify_tray_sync();
                    }
                    // 权限不足等无法判断时，保留本地配置不覆盖
                    AutostartQuery::Unknown => {}
                }
                state_init.end_autostart_op();
                let _ = tx_init.send(UiAsyncMsg::InitialAutostart(query));
                ctx_init.request_repaint();
            })
            .ok();

        if let Some(raw_handle) = wakeup_event_raw {
            let ctx_wake = cc.egui_ctx.clone();
            let state_wake = Arc::clone(&state);
            thread::Builder::new()
                .name("mackeys-wakeup-listener".to_string())
                .spawn(move || {
                    let handle = HANDLE(raw_handle as *mut std::ffi::c_void);
                    loop {
                        let wait_res = unsafe { WaitForSingleObject(handle, INFINITE) };
                        if wait_res != WAIT_OBJECT_0
                            || state_wake.quit_requested.load(Ordering::Acquire)
                        {
                            break;
                        }
                        force_show_main_window(&ctx_wake);
                    }
                    unsafe {
                        let _ = CloseHandle(handle);
                    }
                })
                .ok();
        }

        Self {
            state,
            draft_config,
            committed_config,
            committed_autostart: initial_autostart,
            saving_autostart: false,
            tray,
            tray_error,
            toast_msg: None,
            async_tx,
            async_rx,
            titlebar_styled: false,
            confirm_close_modal: false,
            pending_close_after_save: false,
        }
    }

    fn has_unsaved_changes(&self) -> bool {
        self.draft_config != self.committed_config
    }

    fn set_toast(&mut self, msg: impl Into<String>, ok: bool) {
        self.toast_msg = Some((msg.into(), ok, Instant::now()));
    }

    fn perform_window_close(&mut self, ctx: &egui::Context) {
        self.confirm_close_modal = false;
        self.pending_close_after_save = false;
        if self.draft_config.minimize_to_tray && self.tray.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        } else {
            self.state.quit_requested.store(true, Ordering::Release);
            shutdown_background_threads();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn handle_tray_events(&mut self, ctx: &egui::Context) {
        let mut events = Vec::new();
        if let Some(tray) = &self.tray {
            while let Some(ev) = tray.try_recv_event() {
                events.push(ev);
            }
        }

        for ev in events {
            match ev {
                TrayEvent::OpenSettings => {
                    self.confirm_close_modal = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayEvent::AutostartUpdated { enabled, toast } => {
                    if self.draft_config.autostart == self.committed_autostart {
                        self.draft_config.autostart = enabled;
                    }
                    self.committed_autostart = enabled;
                    self.committed_config.autostart = enabled;
                    self.set_toast(toast.0, toast.1);
                }
            }
        }
    }

    fn handle_async_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.async_rx.try_recv() {
            match msg {
                UiAsyncMsg::InitialAutostart(query) => match query {
                    AutostartQuery::Enabled => {
                        if self.draft_config.autostart == self.committed_autostart {
                            self.draft_config.autostart = true;
                        }
                        self.committed_autostart = true;
                        self.committed_config.autostart = true;
                    }
                    AutostartQuery::Disabled => {
                        if self.draft_config.autostart == self.committed_autostart {
                            self.draft_config.autostart = false;
                        }
                        self.committed_autostart = false;
                        self.committed_config.autostart = false;
                    }
                    AutostartQuery::Unknown => {}
                },
                UiAsyncMsg::AutostartSaveResult { target, result } => {
                    self.saving_autostart = false;
                    match result {
                        Ok(()) => {
                            self.committed_autostart = target;
                            self.committed_config.autostart = target;
                            self.draft_config.autostart = target;
                            self.set_toast("配置与开机自启设置已保存并生效", true);
                            if self.pending_close_after_save {
                                self.perform_window_close(ctx);
                            }
                        }
                        Err(err) => {
                            self.draft_config.autostart = self.committed_autostart;
                            self.committed_config.autostart = self.committed_autostart;
                            self.pending_close_after_save = false;
                            self.set_toast(err, false);
                        }
                    }
                }
            }
        }
    }

    fn save_and_apply(&mut self, ctx: &egui::Context) -> bool {
        // 先即时应用非自启的热更新配置并刷新前台窗口判定
        let mut to_commit = self.draft_config.clone();
        to_commit.autostart = self.committed_autostart;

        self.state.update_config(to_commit.clone());
        window_watcher::refresh_current_foreground();

        if let Err(err) = to_commit.save() {
            self.set_toast(err, false);
            return false;
        }
        self.committed_config = to_commit;
        self.state.set_config_parse_failed(false);
        if !self.state.hook_failed.load(Ordering::Acquire) {
            self.state.clear_startup_warning();
        }

        let target_autostart = self.draft_config.autostart;
        if target_autostart != self.committed_autostart {
            if !self.state.try_begin_autostart_op() {
                self.set_toast("已有开机自启任务正在执行，请稍后再试", false);
                return false;
            }
            self.saving_autostart = true;
            self.set_toast("配置已生效，正在更新开机自启任务...", true);
            let tx = self.async_tx.clone();
            let ctx_clone = ctx.clone();
            let state_apply = Arc::clone(&self.state);
            let spawn_res = thread::Builder::new()
                .name("mackeys-autostart-apply".to_string())
                .spawn(move || {
                    let result = autostart::set_autostart(target_autostart);
                    if result.is_ok() {
                        let updated = state_apply.update_autostart_only(target_autostart);
                        if !state_apply.is_config_parse_failed() {
                            let _ = updated.save();
                        }
                    }
                    // 由工作线程直接收口并刷新托盘，即使设置窗口立即隐藏也不会死锁
                    state_apply.end_autostart_op();
                    tray::notify_tray_sync();
                    let _ = tx.send(UiAsyncMsg::AutostartSaveResult {
                        target: target_autostart,
                        result,
                    });
                    ctx_clone.request_repaint();
                });
            if let Err(err) = spawn_res {
                self.saving_autostart = false;
                self.state.end_autostart_op();
                self.draft_config.autostart = self.committed_autostart;
                self.set_toast(format!("启动开机自启更新线程失败: {err}"), false);
                return false;
            }
        } else {
            self.set_toast("配置已保存并实时生效", true);
        }
        true
    }
}

impl eframe::App for MacKeysApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.titlebar_styled {
            self.titlebar_styled = apply_windows_light_titlebar();
        }

        self.handle_tray_events(ctx);
        self.handle_async_messages(ctx);

        // 支持 Ctrl + S 快速保存
        if self.has_unsaved_changes()
            && !self.saving_autostart
            && ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::S))
        {
            self.save_and_apply(ctx);
        }

        // 拦截窗口关闭按钮：存在未保存更改时弹窗确认，否则按原逻辑最小化到托盘或彻底退出
        if ctx.input(|i| i.viewport().close_requested()) {
            let force_quit = self.state.quit_requested.load(Ordering::Acquire);
            if !force_quit && self.has_unsaved_changes() && !self.saving_autostart {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.confirm_close_modal = true;
            } else if !force_quit && self.draft_config.minimize_to_tray && self.tray.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                shutdown_background_threads();
            }
        }

        // Toast 自动过期定时（无动画/无轮询，空闲时零 CPU 唤醒）
        if let Some((_, _, created_at)) = self.toast_msg {
            let elapsed = created_at.elapsed();
            if elapsed >= Duration::from_secs(4) {
                self.toast_msg = None;
            } else {
                ctx.request_repaint_after(Duration::from_secs(4) - elapsed);
            }
        }

        let hook_failed = self.state.hook_failed.load(Ordering::Acquire);
        let is_running = self.state.is_running();
        let has_changes = self.has_unsaved_changes();

        // ── 顶部状态与运行控制栏（与标题栏同色 #F4F4F6 无缝衔接） ──────────────
        egui::TopBottomPanel::top("mackeys_header")
            .frame(
                egui::Frame::none()
                    .fill(C_BG)
                    .inner_margin(egui::Margin::symmetric(16.0, 10.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (dot_color, status_text, subtitle) = if hook_failed {
                        (C_DANGER, "钩子异常", "全局键盘监听未就绪")
                    } else if is_running {
                        (C_GREEN, "运行中", "全局键位映射已激活")
                    } else {
                        (C_AMBER, "已暂停", "所有按键保持系统原生行为")
                    };

                    // 左侧：圆点在文字左侧 + 状态说明
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                        ui.painter().circle_filled(rect.center(), 4.0, dot_color);
                        ui.label(
                            egui::RichText::new(status_text)
                                .size(13.5)
                                .strong()
                                .color(C_FG),
                        );
                        ui.label(egui::RichText::new("·").size(12.0).color(C_FAINT));
                        ui.label(egui::RichText::new(subtitle).size(12.0).color(C_MUTED));
                    });

                    // 右侧：轮廓次按钮（白底细灰框）/ 恢复按钮（柔和翠绿底）
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (btn_label, btn_fill, btn_stroke, btn_text_color) = if is_running {
                            ("暂停映射", C_CARD, C_LINE, C_FG)
                        } else {
                            ("恢复映射", C_GREEN_SOFT, C_GREEN_BORDER, C_GREEN)
                        };
                        ui.add_enabled_ui(!hook_failed, |ui| {
                            let btn = egui::Button::new(
                                egui::RichText::new(btn_label)
                                    .size(12.0)
                                    .strong()
                                    .color(if hook_failed {
                                        C_FAINT
                                    } else {
                                        btn_text_color
                                    }),
                            )
                            .fill(btn_fill)
                            .stroke(egui::Stroke::new(1.0_f32, btn_stroke))
                            .rounding(8.0);
                            if ui
                                .add_sized([84.0, 28.0], btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                let _ = self.state.toggle_running();
                                tray::notify_tray_sync();
                            }
                        });
                    });
                });

                // 底部 1px 极细分隔线
                let panel_rect = ui.max_rect();
                ui.painter().line_segment(
                    [
                        egui::pos2(panel_rect.left() - 16.0, panel_rect.bottom() + 10.0),
                        egui::pos2(panel_rect.right() + 16.0, panel_rect.bottom() + 10.0),
                    ],
                    egui::Stroke::new(1.0_f32, C_LINE),
                );
            });

        // ── 底部状态与保存栏 ──────────────────────────────────────────────────
        egui::TopBottomPanel::bottom("mackeys_footer")
            .frame(
                egui::Frame::none()
                    .fill(C_BG)
                    .inner_margin(egui::Margin::symmetric(16.0, 10.0)),
            )
            .show(ctx, |ui| {
                // 顶部 1px 分隔线
                let panel_rect = ui.max_rect();
                ui.painter().line_segment(
                    [
                        egui::pos2(panel_rect.left() - 16.0, panel_rect.top() - 10.0),
                        egui::pos2(panel_rect.right() + 16.0, panel_rect.top() - 10.0),
                    ],
                    egui::Stroke::new(1.0_f32, C_LINE),
                );

                ui.horizontal(|ui| {
                    // 左侧：Toast 反馈或当前修改状态
                    if let Some((msg, ok, _)) = &self.toast_msg {
                        let color = if *ok { C_GREEN } else { C_DANGER };
                        ui.label(egui::RichText::new(msg).size(12.0).color(color));
                    } else if self.saving_autostart {
                        ui.label(
                            egui::RichText::new("正在更新开机自启任务...")
                                .size(12.0)
                                .color(C_MUTED),
                        );
                    } else if has_changes {
                        let (dot_rect, _) =
                            ui.allocate_exact_size(egui::vec2(6.0, 6.0), egui::Sense::hover());
                        ui.painter().circle_filled(dot_rect.center(), 3.0, C_AMBER);
                        ui.label(
                            egui::RichText::new("有未保存的更改")
                                .size(12.0)
                                .color(C_AMBER),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new("所有更改已生效")
                                .size(12.0)
                                .color(C_MUTED),
                        );
                    }

                    // 右侧：Alma 风格深炭灰主按钮（无改动时置灰） + 轮廓还原按钮
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let can_save = has_changes && !self.saving_autostart;
                        let save_label = if self.saving_autostart {
                            "保存中..."
                        } else if has_changes {
                            "保存并应用"
                        } else {
                            "已生效"
                        };

                        let (fill, stroke, text_color) = if can_save {
                            (C_ACCENT, C_ACCENT, C_CARD)
                        } else {
                            (C_PILL, C_LINE, C_FAINT)
                        };

                        let save_btn = egui::Button::new(
                            egui::RichText::new(save_label)
                                .size(12.5)
                                .strong()
                                .color(text_color),
                        )
                        .fill(fill)
                        .stroke(egui::Stroke::new(1.0_f32, stroke))
                        .rounding(8.0);

                        ui.add_enabled_ui(can_save, |ui| {
                            let resp = ui.add_sized([104.0, 30.0], save_btn);
                            if can_save
                                && resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("保存并立即应用当前配置 (Ctrl + S)")
                                    .clicked()
                            {
                                self.save_and_apply(ctx);
                            }
                        });

                        if can_save {
                            let revert_btn = egui::Button::new(
                                egui::RichText::new("还原").size(12.0).color(C_FG_2),
                            )
                            .fill(C_CARD)
                            .stroke(egui::Stroke::new(1.0_f32, C_LINE))
                            .rounding(8.0);
                            if ui
                                .add_sized([58.0, 30.0], revert_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("放弃未保存的更改")
                                .clicked()
                            {
                                self.draft_config = self.committed_config.clone();
                            }
                        }
                    });
                });
            });

        // ── 中央核心设置区 ────────────────────────────────────────────────────
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(C_BG)
                    .inner_margin(egui::Margin::symmetric(16.0, 12.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // 启动警告横幅
                        if let Some(warning) = self.state.get_startup_warning() {
                            egui::Frame::none()
                                .fill(C_DANGER_SOFT)
                                .stroke(egui::Stroke::new(1.0_f32, C_DANGER_BORDER))
                                .rounding(10.0)
                                .inner_margin(egui::Margin::symmetric(12.0, 8.0))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(&warning)
                                                .size(12.0)
                                                .color(C_DANGER),
                                        );
                                        if !hook_failed && ui.small_button("忽略").clicked() {
                                            self.state.clear_startup_warning();
                                        }
                                    });
                                });
                            ui.add_space(10.0);
                        }

                        // 托盘错误横幅
                        if let Some(ref err) = self.tray_error {
                            egui::Frame::none()
                                .fill(C_AMBER_SOFT)
                                .stroke(egui::Stroke::new(1.0_f32, C_AMBER_BORDER))
                                .rounding(10.0)
                                .inner_margin(egui::Margin::symmetric(12.0, 8.0))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "系统托盘初始化失败（关闭窗口将直接退出程序）: {err}"
                                        ))
                                        .size(12.0)
                                        .color(C_AMBER),
                                    );
                                });
                            ui.add_space(10.0);
                        }

                        // ── 卡片 1：Command 键映射 ───────────────────────────
                        let cmd_on = self.draft_config.command_enabled;
                        draw_module_card(ui, cmd_on, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("Command 键映射")
                                        .size(14.0)
                                        .strong()
                                        .color(if cmd_on { C_FG } else { C_MUTED }),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        toggle_switch(ui, &mut self.draft_config.command_enabled);
                                    },
                                );
                            });

                            ui.add_space(8.0);
                            ui.add_enabled_ui(cmd_on, |ui| {
                                // 物理键选择（分段选择器）
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        [LABEL_COL_WIDTH, 26.0],
                                        egui::Label::new(
                                            egui::RichText::new("物理键")
                                                .size(12.0)
                                                .color(if cmd_on { C_FG_2 } else { C_FAINT }),
                                        )
                                        .selectable(false),
                                    );
                                    segmented_control(
                                        ui,
                                        "seg_cmd_key",
                                        &mut self.draft_config.command_key,
                                        cmd_on,
                                        &[
                                            (
                                                CommandKey::LeftAlt,
                                                "左 Alt (LAlt)",
                                                Some("位置最接近 macOS 的 Command 键（推荐）"),
                                            ),
                                            (
                                                CommandKey::LeftWin,
                                                "左 Win (LWin)",
                                                Some("使用键盘左下角的 Win 键作为 Command"),
                                            ),
                                        ],
                                    );
                                });
                            });

                            ui.add_space(7.0);
                            let cmd_hint = match self.draft_config.command_key {
                                CommandKey::LeftAlt => {
                                    "支持常用编辑与浏览组合键（C/V/X/Z/A/S/F/W/T/R），不改变修饰键本身。Win\u{00A0}键快捷键以及 Alt\u{00A0}+\u{00A0}Tab、Alt\u{00A0}+\u{00A0}F4 等系统操作均保持 Windows 原生行为。"
                                }
                                CommandKey::LeftWin => {
                                    "支持常用编辑与浏览组合键（C/V/X/Z/A/S/F/W/T/R），不改变修饰键本身。Alt\u{00A0}键快捷键以及其余 Win\u{00A0}键操作（如 Win\u{00A0}+\u{00A0}D/E/L/Tab）均保持 Windows 原生行为。"
                                }
                            };
                            ui.label(
                                egui::RichText::new(cmd_hint)
                                    .size(11.5)
                                    .color(if cmd_on { C_MUTED } else { C_FAINT }),
                            );
                        });

                        ui.add_space(10.0);

                        // ── 卡片 2：Caps Lock 智能双模 ───────────────────────
                        let caps_on = self.draft_config.caps_lock_enabled;
                        draw_module_card(ui, caps_on, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("Caps Lock 智能双模")
                                        .size(14.0)
                                        .strong()
                                        .color(if caps_on { C_FG } else { C_MUTED }),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        toggle_switch(ui, &mut self.draft_config.caps_lock_enabled);
                                    },
                                );
                            });

                            ui.add_space(3.0);
                            ui.label(
                                egui::RichText::new(
                                    "短按切换输入法，按住超过阈值后触发原生大写锁定。",
                                )
                                .size(11.5)
                                .color(if caps_on { C_MUTED } else { C_FAINT }),
                            );

                            ui.add_space(8.0);
                            ui.add_enabled_ui(caps_on, |ui| {
                                // 长按阈值（带深炭灰填充轨道、刻度与独立凹陷数值输入框）
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        [LABEL_COL_WIDTH, 24.0],
                                        egui::Label::new(
                                            egui::RichText::new("长按阈值")
                                                .size(12.0)
                                                .color(if caps_on { C_FG_2 } else { C_FAINT }),
                                        )
                                        .selectable(false),
                                    );
                                    threshold_slider(
                                        ui,
                                        &mut self.draft_config.caps_lock_threshold_ms,
                                        caps_on,
                                    );
                                });

                                ui.add_space(6.0);

                                // 短按切换快捷键（分段选择器）
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        [LABEL_COL_WIDTH, 26.0],
                                        egui::Label::new(
                                            egui::RichText::new("短按切换")
                                                .size(12.0)
                                                .color(if caps_on { C_FG_2 } else { C_FAINT }),
                                        )
                                        .selectable(false),
                                    );
                                    segmented_control(
                                        ui,
                                        "seg_ime_shortcut",
                                        &mut self.draft_config.ime_switch_shortcut,
                                        caps_on,
                                        &[
                                            (
                                                ImeSwitchShortcut::Shift,
                                                "Shift",
                                                Some("适用于微软拼音、搜狗等输入法的中英文切换"),
                                            ),
                                            (
                                                ImeSwitchShortcut::CtrlSpace,
                                                "Ctrl\u{00A0}+\u{00A0}Space",
                                                Some("发送 Ctrl + Space 切换输入法"),
                                            ),
                                        ],
                                    );
                                });
                            });
                        });

                        ui.add_space(10.0);

                        // ── 卡片 3：Option 按词编辑 ──────────────────────────
                        let opt_on = self.draft_config.option_enabled;
                        draw_module_card(ui, opt_on, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("Option 按词编辑")
                                        .size(14.0)
                                        .strong()
                                        .color(if opt_on { C_FG } else { C_MUTED }),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        toggle_switch(ui, &mut self.draft_config.option_enabled);
                                    },
                                );
                            });

                            ui.add_space(3.0);
                            ui.label(
                                egui::RichText::new(
                                    "仅使用右 Alt (RAlt)，支持按词移动光标（右\u{00A0}Alt\u{00A0}+\u{00A0}←/→）与按词删除（右\u{00A0}Alt\u{00A0}+\u{00A0}Backspace）。",
                                )
                                .size(11.5)
                                .color(if opt_on { C_MUTED } else { C_FAINT }),
                            );
                        });

                        ui.add_space(14.0);

                        // ── 偏好设置卡片（统一 14px 圆角白底容器 + 细分割线） ──
                        ui.label(
                            egui::RichText::new("偏好设置")
                                .size(12.0)
                                .strong()
                                .color(C_MUTED),
                        );
                        ui.add_space(6.0);

                        draw_module_card(ui, true, |ui| {
                            preference_row(
                                ui,
                                "开机自启",
                                "以管理员权限静默启动至托盘，避免在部分系统窗口中失效",
                                &mut self.draft_config.autostart,
                            );
                            draw_row_divider(ui);
                            preference_row(
                                ui,
                                "终端智能适配",
                                "在 Windows Terminal、WezTerm 等现代终端中，Command\u{00A0}+\u{00A0}C/V 自动转为 Ctrl\u{00A0}+\u{00A0}Shift\u{00A0}+\u{00A0}C/V",
                                &mut self.draft_config.terminal_smart_adapt,
                            );
                            draw_row_divider(ui);
                            preference_row(
                                ui,
                                "关闭窗口时最小化到托盘",
                                "点击关闭按钮后继续在后台运行，可从系统托盘重新打开",
                                &mut self.draft_config.minimize_to_tray,
                            );
                        });

                        ui.add_space(4.0);
                    });
            });

        // ── 关闭前未保存更改确认弹窗 ──────────────────────────────────────────
        if self.confirm_close_modal {
            let screen_rect = ctx.screen_rect();
            egui::Area::new(egui::Id::new("unsaved_modal_backdrop"))
                .fixed_pos(screen_rect.min)
                .order(egui::Order::Middle)
                .show(ctx, |ui| {
                    ui.allocate_rect(screen_rect, egui::Sense::click());
                    ui.painter().rect_filled(
                        screen_rect,
                        egui::Rounding::ZERO,
                        egui::Color32::from_rgba_unmultiplied(28, 28, 33, 96),
                    );
                });

            egui::Window::new("有尚未保存的更改")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .default_width(340.0)
                .max_width(340.0)
                .frame(
                    egui::Frame::window(&ctx.style())
                        .fill(C_CARD)
                        .stroke(egui::Stroke::new(1.0_f32, C_LINE))
                        .rounding(14.0)
                        .shadow(egui::epaint::Shadow::NONE)
                        .inner_margin(egui::Margin::symmetric(18.0, 16.0)),
                )
                .show(ctx, |ui| {
                    let action_desc = if self.draft_config.minimize_to_tray && self.tray.is_some() {
                        "直接最小化到托盘不会自动生效当前修改。是否先保存并应用？"
                    } else {
                        "直接退出将丢失尚未保存的修改。是否先保存并应用？"
                    };
                    ui.label(egui::RichText::new(action_desc).size(12.5).color(C_FG_2));
                    ui.add_space(16.0);

                    ui.horizontal(|ui| {
                        let discard_btn = egui::Button::new(
                            egui::RichText::new("放弃更改").size(12.0).color(C_DANGER),
                        )
                        .fill(C_CARD)
                        .stroke(egui::Stroke::new(1.0_f32, C_DANGER_BORDER))
                        .rounding(8.0);
                        if ui
                            .add_sized([76.0, 28.0], discard_btn)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.draft_config = self.committed_config.clone();
                            self.perform_window_close(ctx);
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let save_btn = egui::Button::new(
                                egui::RichText::new("保存并应用")
                                    .size(12.0)
                                    .strong()
                                    .color(C_CARD),
                            )
                            .fill(C_ACCENT)
                            .stroke(egui::Stroke::new(1.0_f32, C_ACCENT))
                            .rounding(8.0);
                            if ui
                                .add_sized([92.0, 28.0], save_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.confirm_close_modal = false;
                                if self.save_and_apply(ctx) {
                                    if self.saving_autostart
                                        && !(self.draft_config.minimize_to_tray
                                            && self.tray.is_some())
                                    {
                                        self.pending_close_after_save = true;
                                    } else {
                                        self.perform_window_close(ctx);
                                    }
                                }
                            }

                            let cancel_btn = egui::Button::new(
                                egui::RichText::new("取消").size(12.0).color(C_FG),
                            )
                            .fill(C_CARD)
                            .stroke(egui::Stroke::new(1.0_f32, C_LINE))
                            .rounding(8.0);
                            if ui
                                .add_sized([60.0, 28.0], cancel_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.confirm_close_modal = false;
                            }
                        });
                    });
                });
        }
    }
}

// ── Custom Flat Editorial Components (alma.now inspired) ───────────────────

fn draw_module_card(ui: &mut egui::Ui, enabled: bool, add_contents: impl FnOnce(&mut egui::Ui)) {
    let (fill, border) = if enabled {
        (C_CARD, C_LINE)
    } else {
        (C_CARD_2, C_LINE_2)
    };
    egui::Frame::none()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0_f32, border))
        .rounding(14.0)
        .inner_margin(egui::Margin::symmetric(15.0, 12.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

fn draw_row_divider(ui: &mut egui::Ui) {
    ui.add_space(7.0);
    let rect = ui.available_rect_before_wrap();
    let y = rect.top();
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
        egui::Stroke::new(1.0_f32, C_LINE_2),
    );
    ui.add_space(8.0);
}

/// 标准胶囊式 Toggle 开关（深炭灰开启态 + 柔和浅灰关闭态 + 纯白圆点）
fn toggle_switch(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let desired_size = egui::vec2(36.0, 20.0);
    let (rect, mut response) = ui.allocate_exact_size(desired_size, egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response = response.on_hover_cursor(egui::CursorIcon::PointingHand);

    if ui.is_rect_visible(rect) {
        let how_on = ui.ctx().animate_bool_with_time(response.id, *on, 0.12);
        let radius = rect.height() * 0.5;

        let track_color = if *on {
            if response.hovered() {
                C_ACCENT_HOVER
            } else {
                C_ACCENT
            }
        } else if response.hovered() {
            C_TRACK_OFF_HOVER
        } else {
            C_TRACK_OFF
        };

        ui.painter()
            .rect_filled(rect, egui::Rounding::same(radius), track_color);

        let knob_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
        let knob_center = egui::pos2(knob_x, rect.center().y);
        ui.painter().circle_filled(knob_center, radius - 2.5, C_CARD);
    }

    response
}

/// 浅色扁平分段选择器（--pill 浅灰轨道 + 纯白选中滑块 + 1px 细边框）
fn segmented_control<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    _id_salt: &str,
    current: &mut T,
    enabled: bool,
    options: &[(T, &str, Option<&str>)],
) {
    let track_bg = if enabled { C_PILL } else { C_CARD_2 };
    let track_border = if enabled { C_LINE } else { C_LINE_2 };

    egui::Frame::none()
        .fill(track_bg)
        .stroke(egui::Stroke::new(1.0_f32, track_border))
        .rounding(9.0)
        .inner_margin(egui::Margin::same(2.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for (val, label, tooltip) in options {
                    let is_selected = *current == *val;
                    let galley = ui.painter().layout_no_wrap(
                        (*label).to_owned(),
                        egui::FontId::proportional(12.0),
                        C_FG,
                    );
                    let size = egui::vec2(galley.size().x + 20.0, 24.0);
                    let (rect, mut resp) = ui.allocate_exact_size(
                        size,
                        if enabled {
                            egui::Sense::click()
                        } else {
                            egui::Sense::hover()
                        },
                    );

                    if enabled {
                        resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        if resp.clicked() {
                            *current = *val;
                        }
                    }

                    if let Some(tip) = tooltip {
                        resp = resp.on_hover_text(*tip);
                    }

                    let (bg, stroke, text_color) = if is_selected {
                        if enabled {
                            (C_CARD, egui::Stroke::new(1.0_f32, C_LINE), C_FG)
                        } else {
                            (C_PILL, egui::Stroke::new(1.0_f32, C_LINE_2), C_MUTED)
                        }
                    } else if enabled && resp.hovered() {
                        (C_PILL_HOVER, egui::Stroke::NONE, C_FG)
                    } else {
                        (
                            egui::Color32::TRANSPARENT,
                            egui::Stroke::NONE,
                            if enabled { C_FG_2 } else { C_FAINT },
                        )
                    };

                    if bg != egui::Color32::TRANSPARENT {
                        ui.painter()
                            .rect_filled(rect, egui::Rounding::same(7.0), bg);
                    }
                    if stroke != egui::Stroke::NONE {
                        ui.painter()
                            .rect_stroke(rect, egui::Rounding::same(7.0), stroke);
                    }

                    let text_pos = egui::pos2(
                        rect.center().x - galley.size().x * 0.5,
                        rect.center().y - galley.size().y * 0.5,
                    );
                    let colored_galley = ui.painter().layout_no_wrap(
                        (*label).to_owned(),
                        egui::FontId::proportional(12.0),
                        text_color,
                    );
                    ui.painter().galley(text_pos, colored_galley, text_color);
                }
            });
        });
}

/// 自定义长按阈值滑块：深炭灰高亮进度条、纯白描边圆形滑块、范围刻度与浅灰凹陷数值框
fn threshold_slider(ui: &mut egui::Ui, value: &mut u64, enabled: bool) {
    const MIN_MS: u64 = 100;
    const MAX_MS: u64 = 600;

    let total_w = ui.available_width();
    let input_w = 74.0;
    let gap = 12.0;
    let slider_w = (total_w - input_w - gap).max(120.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;

        // 左侧：滑块轨道 + 下方最小/最大刻度
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            let (rect, mut response) = ui.allocate_exact_size(
                egui::vec2(slider_w, 20.0),
                if enabled {
                    egui::Sense::click_and_drag()
                } else {
                    egui::Sense::hover()
                },
            );

            let thumb_r = 6.5_f32;
            let track_left = rect.left() + thumb_r;
            let track_right = rect.right() - thumb_r;
            let track_w = (track_right - track_left).max(1.0);

            if enabled {
                response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
                if (response.dragged() || response.clicked())
                    && response.interact_pointer_pos().is_some()
                {
                    if let Some(pos) = response.interact_pointer_pos() {
                        let t = ((pos.x - track_left) / track_w).clamp(0.0, 1.0);
                        let raw = MIN_MS as f32 + t * (MAX_MS - MIN_MS) as f32;
                        let snapped = ((raw / 10.0).round() as u64 * 10).clamp(MIN_MS, MAX_MS);
                        *value = snapped;
                    }
                }
            }

            let t = ((*value).clamp(MIN_MS, MAX_MS) - MIN_MS) as f32 / (MAX_MS - MIN_MS) as f32;
            let thumb_x = track_left + t * track_w;
            let cy = rect.center().y;
            let track_h = 4.0;

            // 底轨
            let full_track = egui::Rect::from_min_max(
                egui::pos2(track_left, cy - track_h * 0.5),
                egui::pos2(track_right, cy + track_h * 0.5),
            );
            ui.painter()
                .rect_filled(full_track, egui::Rounding::same(2.0), C_LINE);

            // 左侧已填充轨道（Alma 深炭灰）
            let active_track = egui::Rect::from_min_max(
                egui::pos2(track_left, cy - track_h * 0.5),
                egui::pos2(thumb_x, cy + track_h * 0.5),
            );
            let active_color = if enabled { C_ACCENT } else { C_FAINT };
            ui.painter()
                .rect_filled(active_track, egui::Rounding::same(2.0), active_color);

            // 悬停/拖动光晕
            if enabled && (response.hovered() || response.dragged()) {
                ui.painter().circle_filled(
                    egui::pos2(thumb_x, cy),
                    thumb_r + 3.0,
                    egui::Color32::from_rgba_unmultiplied(69, 71, 78, 32),
                );
            }

            // 实心白色滑块 + 炭灰细描边
            ui.painter()
                .circle_filled(egui::pos2(thumb_x, cy), thumb_r, C_CARD);
            ui.painter().circle_stroke(
                egui::pos2(thumb_x, cy),
                thumb_r,
                egui::Stroke::new(1.5_f32, if enabled { C_ACCENT } else { C_FAINT }),
            );

            // 最小 / 最大值刻度
            ui.allocate_ui_with_layout(
                egui::vec2(slider_w, 12.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.label(egui::RichText::new("100 ms").size(10.0).color(C_MUTED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new("600 ms").size(10.0).color(C_MUTED));
                    });
                },
            );
        });

        // 右侧：浅灰凹陷数值输入框（与选项按钮清晰区分）
        ui.scope(|ui| {
            let visuals = ui.visuals_mut();
            visuals.widgets.inactive.bg_fill = C_CARD_2;
            visuals.widgets.inactive.weak_bg_fill = C_CARD_2;
            visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, C_LINE);
            visuals.widgets.inactive.fg_stroke =
                egui::Stroke::new(1.0_f32, if enabled { C_FG } else { C_FAINT });
            visuals.widgets.hovered.bg_fill = C_CARD;
            visuals.widgets.hovered.weak_bg_fill = C_CARD;
            visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, C_ACCENT);
            visuals.widgets.active.bg_fill = C_CARD;
            visuals.widgets.active.bg_stroke = egui::Stroke::new(1.2_f32, C_ACCENT);

            let drag = egui::DragValue::new(value)
                .range(MIN_MS..=MAX_MS)
                .speed(2.0)
                .suffix(" ms");
            ui.add_sized([input_w, 26.0], drag)
                .on_hover_text("点击直接输入数值，或左右拖动微调（100–600 ms）");
        });
    });
}

/// 偏好设置单行：左侧“炭黑标题 + 柔和灰副标题”，右侧标准 Toggle 开关
fn preference_row(ui: &mut egui::Ui, title: &str, subtitle: &str, value: &mut bool) {
    ui.horizontal(|ui| {
        let toggle_slot_w = 48.0;
        let text_w = (ui.available_width() - toggle_slot_w).max(160.0);
        ui.allocate_ui_with_layout(
            egui::vec2(text_w, 0.0),
            egui::Layout::top_down(egui::Align::LEFT),
            |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(egui::RichText::new(title).size(13.0).strong().color(C_FG));
                ui.label(egui::RichText::new(subtitle).size(11.5).color(C_MUTED));
            },
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            toggle_switch(ui, value);
        });
    });
}

// ── Window Icon & Native Windows Light Titlebar ────────────────────────────

/// 生成 64x64 抗锯齿炭灰圆角 Command (⌘) 窗口图标，在浅色标题栏与任务栏均清晰锐利
pub fn build_window_icon() -> egui::IconData {
    const SIZE: usize = 64;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    let half = SIZE as f32 * 0.5;
    let corner_r = 15.0_f32;
    let box_half = half - 2.0;

    let sdf_round_box = |px: f32, py: f32, bx: f32, by: f32, r: f32| -> f32 {
        let qx = px.abs() - bx + r;
        let qy = py.abs() - by + r;
        let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
        let inside = qx.max(qy).min(0.0);
        outside + inside - r
    };

    let sdf_command_glyph = |x: f32, y: f32| -> f32 {
        let px = x - half;
        let py = y - half;
        let stroke = 2.15_f32;
        let bar = 8.5_f32;
        let loop_r = 6.2_f32;
        let loop_c = bar + loop_r;

        let h_top = sdf_round_box(px, py + bar, loop_c, stroke, stroke);
        let h_bot = sdf_round_box(px, py - bar, loop_c, stroke, stroke);
        let v_left = sdf_round_box(px + bar, py, stroke, loop_c, stroke);
        let v_right = sdf_round_box(px - bar, py, stroke, loop_c, stroke);
        let mut d = h_top.min(h_bot).min(v_left).min(v_right);

        for &(sx, sy) in &[(-1.0_f32, -1.0_f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
            let cx = sx * loop_c;
            let cy = sy * loop_c;
            let ring = ((px - cx).hypot(py - cy) - loop_r).abs() - stroke;
            let in_quad = if (px * sx) >= (bar - stroke) || (py * sy) >= (bar - stroke) {
                ring
            } else {
                100.0
            };
            d = d.min(in_quad);
        }
        d
    };

    for y in 0..SIZE {
        for x in 0..SIZE {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let d_bg = sdf_round_box(fx - half, fy - half, box_half, box_half, corner_r);
            let bg_alpha = (0.5 - d_bg).clamp(0.0, 1.0);
            if bg_alpha <= 0.0 {
                continue;
            }

            // Alma 深炭灰基底 (#45474e -> #383a40)
            let grad = (fy / SIZE as f32).clamp(0.0, 1.0);
            let mut r = egui::lerp(74.0..=56.0, grad);
            let mut g = egui::lerp(76.0..=58.0, grad);
            let mut b = egui::lerp(84.0..=64.0, grad);

            // 叠加抗锯齿纯白 ⌘ 图标
            let d_glyph = sdf_command_glyph(fx, fy);
            let glyph_alpha = (0.6 - d_glyph).clamp(0.0, 1.0);
            r = egui::lerp(r..=255.0, glyph_alpha);
            g = egui::lerp(g..=255.0, glyph_alpha);
            b = egui::lerp(b..=255.0, glyph_alpha);

            let idx = (y * SIZE + x) * 4;
            rgba[idx] = r.round() as u8;
            rgba[idx + 1] = g.round() as u8;
            rgba[idx + 2] = b.round() as u8;
            rgba[idx + 3] = (bg_alpha * 255.0).round() as u8;
        }
    }

    egui::IconData {
        rgba,
        width: SIZE as u32,
        height: SIZE as u32,
    }
}

/// 查找当前进程拥有的 MacKeys 主窗口句柄（包含已隐藏到托盘的窗口）
pub fn find_main_window_hwnd() -> Option<HWND> {
    let title_utf16: Vec<u16> = "MacKeys\0".encode_utf16().collect();
    let hwnd =
        unsafe { FindWindowW(PCWSTR::null(), PCWSTR::from_raw(title_utf16.as_ptr())) }.ok()?;
    if hwnd.is_invalid() {
        return None;
    }
    let mut window_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut window_pid));
        if window_pid != GetCurrentProcessId() {
            return None;
        }
    }
    Some(hwnd)
}

/// 强制唤醒可能已隐藏（SW_HIDE）或最小化的主窗口：
/// 窗口隐藏时 winit 不会收到 WM_PAINT，仅靠 egui ViewportCommand 无法触发首帧唤醒，
/// 必须先通过 Win32 ShowWindow 让窗口重新可见，再同步 egui 状态并请求重绘。
pub fn force_show_main_window(ctx: &egui::Context) {
    if let Some(hwnd) = find_main_window_hwnd() {
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.request_repaint();
}

/// 通过 Windows DWM API 将原生标题栏配色与 #F4F4F6 浅灰主界面无缝融合（Windows 11）
fn apply_windows_light_titlebar() -> bool {
    type DwmSetWindowAttributeFn = unsafe extern "system" fn(
        hwnd: *mut std::ffi::c_void,
        dw_attribute: u32,
        pv_attribute: *const std::ffi::c_void,
        cb_attribute: u32,
    ) -> i32;

    let Some(hwnd) = find_main_window_hwnd() else {
        return false;
    };

    let dll_utf16: Vec<u16> = "dwmapi.dll\0".encode_utf16().collect();
    let Ok(module) = (unsafe { LoadLibraryW(PCWSTR::from_raw(dll_utf16.as_ptr())) }) else {
        return false;
    };

    let proc_opt =
        unsafe { GetProcAddress(module, PCSTR::from_raw(b"DwmSetWindowAttribute\0".as_ptr())) };
    if let Some(proc_fn) = proc_opt {
        let dwm_set: DwmSetWindowAttributeFn = unsafe { std::mem::transmute(proc_fn) };

        const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
        const DWMWA_BORDER_COLOR: u32 = 34;
        const DWMWA_CAPTION_COLOR: u32 = 35;
        const DWMWA_TEXT_COLOR: u32 = 36;

        // 关闭深色标题栏，使用浅色控件图标
        let dark: i32 = 0;
        // COLORREF: 0x00BBGGRR
        let caption_color: u32 = 0x00F6_F4F4; // C_BG rgb(244, 244, 246)
        let text_color: u32 = 0x0021_1C1C; // C_FG rgb(28, 28, 33)
        let border_color: u32 = 0x00E8_E3E3; // C_LINE rgb(227, 227, 232)

        unsafe {
            let _ = dwm_set(
                hwnd.0,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&dark as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
            let _ = dwm_set(
                hwnd.0,
                DWMWA_CAPTION_COLOR,
                (&caption_color as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            let _ = dwm_set(
                hwnd.0,
                DWMWA_TEXT_COLOR,
                (&text_color as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            let _ = dwm_set(
                hwnd.0,
                DWMWA_BORDER_COLOR,
                (&border_color as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
        }
    }

    unsafe {
        let _ = FreeLibrary(module);
    }
    true
}

/// 配置浅色极简主题与统一中英文字体栈（优先加载微软雅黑，保证中英文与全角符号字重一致）
fn configure_light_theme_and_fonts(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Light);

    let rounding = egui::Rounding::same(8.0);
    let mut visuals = egui::Visuals::light();
    visuals.panel_fill = C_BG;
    visuals.window_fill = C_CARD;
    visuals.window_stroke = egui::Stroke::new(1.0_f32, C_LINE);
    visuals.window_shadow = egui::epaint::Shadow::NONE;
    visuals.popup_shadow = egui::epaint::Shadow::NONE;
    visuals.extreme_bg_color = C_CARD_2;
    visuals.faint_bg_color = C_PILL;
    visuals.code_bg_color = C_PILL;
    visuals.hyperlink_color = C_ACCENT;
    visuals.warn_fg_color = C_AMBER;
    visuals.error_fg_color = C_DANGER;

    visuals.selection.bg_fill = C_SEL;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, C_ACCENT);

    visuals.widgets.noninteractive = egui::style::WidgetVisuals {
        bg_fill: C_CARD,
        weak_bg_fill: C_CARD,
        bg_stroke: egui::Stroke::new(1.0_f32, C_LINE),
        fg_stroke: egui::Stroke::new(1.0_f32, C_FG),
        rounding,
        expansion: 0.0,
    };
    visuals.widgets.inactive = egui::style::WidgetVisuals {
        bg_fill: C_CARD,
        weak_bg_fill: C_CARD,
        bg_stroke: egui::Stroke::new(1.0_f32, C_LINE),
        fg_stroke: egui::Stroke::new(1.0_f32, C_FG),
        rounding,
        expansion: 0.0,
    };
    visuals.widgets.hovered = egui::style::WidgetVisuals {
        bg_fill: C_CARD_2,
        weak_bg_fill: C_CARD_2,
        bg_stroke: egui::Stroke::new(1.0_f32, C_ACCENT),
        fg_stroke: egui::Stroke::new(1.5_f32, C_FG),
        rounding,
        expansion: 0.0,
    };
    visuals.widgets.active = egui::style::WidgetVisuals {
        bg_fill: C_PILL,
        weak_bg_fill: C_PILL,
        bg_stroke: egui::Stroke::new(1.0_f32, C_ACCENT),
        fg_stroke: egui::Stroke::new(2.0_f32, C_FG),
        rounding,
        expansion: 0.0,
    };
    visuals.widgets.open = egui::style::WidgetVisuals {
        bg_fill: C_CARD,
        weak_bg_fill: C_CARD,
        bg_stroke: egui::Stroke::new(1.0_f32, C_LINE),
        fg_stroke: egui::Stroke::new(1.0_f32, C_FG),
        rounding,
        expansion: 0.0,
    };
    ctx.set_visuals(visuals);

    let mut fonts = egui::FontDefinitions::default();
    let candidate_paths = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];

    for path in candidate_paths {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("windows_cjk".to_owned(), egui::FontData::from_owned(bytes));
            // 插入到 Proportional 首位：中英文、键名与全角括号共享同一字重与基线，避免回退粗细不一
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                family.insert(0, "windows_cjk".to_owned());
            }
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                family.push("windows_cjk".to_owned());
            }
            break;
        }
    }

    ctx.set_fonts(fonts);
}
