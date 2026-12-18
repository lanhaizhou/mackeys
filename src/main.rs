#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod config;
mod hook;
mod mapper;
mod state;
mod tray;
mod ui;
mod window_watcher;

use crate::config::AppConfig;
use crate::state::{init_global_state, SharedState};
use crate::ui::MacKeysApp;
use eframe::egui;
use std::sync::Arc;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, SetEvent, EVENT_MODIFY_STATE,
};

const MUTEX_NAME: &str = "Local\\MacKeys_SingleInstance_Mutex\0";
const WAKEUP_EVENT_NAME: &str = "Local\\MacKeys_Wakeup_Event\0";

fn main() -> eframe::Result<()> {
    // 解析静默自启参数（开机自启时直接常驻托盘，不弹窗打扰）
    let start_minimized = std::env::args().any(|a| a.eq_ignore_ascii_case("--minimized"));

    // 0. 单实例互斥保护；若非静默重复启动，则唤醒已运行实例的设置窗口
    let mutex_name: Vec<u16> = MUTEX_NAME.encode_utf16().collect();
    let instance_mutex =
        unsafe { CreateMutexW(None, false, PCWSTR::from_raw(mutex_name.as_ptr())).ok() };
    if let Some(handle) = instance_mutex {
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            if !start_minimized {
                let event_name: Vec<u16> = WAKEUP_EVENT_NAME.encode_utf16().collect();
                if let Ok(ev) = unsafe {
                    OpenEventW(
                        EVENT_MODIFY_STATE,
                        false,
                        PCWSTR::from_raw(event_name.as_ptr()),
                    )
                } {
                    unsafe {
                        let _ = SetEvent(ev);
                        let _ = CloseHandle(ev);
                    }
                }
            }
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Ok(());
        }
    }

    // 创建命名唤醒事件供后续手动启动实例唤起本实例窗口
    let wakeup_event_name: Vec<u16> = WAKEUP_EVENT_NAME.encode_utf16().collect();
    let wakeup_event_raw = unsafe {
        CreateEventW(
            None,
            false,
            false,
            PCWSTR::from_raw(wakeup_event_name.as_ptr()),
        )
        .ok()
        .map(|h| h.0 as usize)
    };

    // 1. 加载本地 config.toml 并初始化全局共享状态（解析异常时不覆盖原文件）
    let (config, config_warning, config_parse_failed) = AppConfig::load_with_warning();
    let state = Arc::new(SharedState::new(config));
    state.set_config_parse_failed(config_parse_failed);
    if let Some(warn) = config_warning {
        state.set_startup_warning(warn);
    }
    init_global_state(Arc::clone(&state));

    // 2. 启动独立的前台窗口监听线程（SetWinEventHook -> AtomicBool is_terminal）
    window_watcher::spawn_window_watcher();

    // 3. 启动独立注入线程与底层全局键盘钩子线程（WH_KEYBOARD_LL + SendInput 异步注入）
    hook::spawn_keyboard_hook();

    // 4. 启动轻量级 egui 浅色主窗口与系统托盘
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([500.0, 636.0])
            .with_min_inner_size([460.0, 530.0])
            .with_maximize_button(false)
            .with_resizable(true)
            .with_visible(!start_minimized)
            .with_title("MacKeys")
            .with_icon(crate::ui::build_window_icon()),
        ..Default::default()
    };

    let res = eframe::run_native(
        "MacKeys",
        native_options,
        Box::new(move |cc| Ok(Box::new(MacKeysApp::new(cc, state, wakeup_event_raw)))),
    );

    if let Some(handle) = instance_mutex {
        unsafe {
            let _ = CloseHandle(handle);
        }
    }

    res
}
