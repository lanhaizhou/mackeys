use std::os::windows::process::CommandExt;
use std::process::Command;
use windows::Win32::Globalization::{
    MultiByteToWideChar, CP_ACP, CP_OEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS,
};

const TASK_NAME: &str = "MacKeysAutoStart";
/// 隐藏子进程控制台窗口，避免执行 schtasks 时闪黑框
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 开机自启任务查询结果（区分明确未开启与权限受限无法确定）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartQuery {
    Enabled,
    Disabled,
    Unknown,
}

/// 查询 Windows 任务计划程序中是否已存在指向当前可执行文件的自启任务
pub fn query_autostart() -> AutostartQuery {
    let Ok(output) = Command::new("schtasks")
        .args(["/Query", "/TN", TASK_NAME, "/XML"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return AutostartQuery::Unknown;
    };

    if !output.status.success() {
        let stderr = decode_windows_output(&output.stderr);
        let stdout = decode_windows_output(&output.stdout);
        let combined = format!("{stderr} {stdout}").to_ascii_lowercase();
        if is_not_found_message(&combined) {
            return AutostartQuery::Disabled;
        }
        return AutostartQuery::Unknown;
    }

    let Ok(exe_path) = std::env::current_exe() else {
        return AutostartQuery::Unknown;
    };
    let Some(exe_str) = exe_path.to_str() else {
        return AutostartQuery::Unknown;
    };

    let raw_xml = decode_windows_output(&output.stdout);
    match extract_command_from_xml(&raw_xml) {
        Some(cmd_path) if cmd_path.eq_ignore_ascii_case(exe_str) => AutostartQuery::Enabled,
        _ => AutostartQuery::Disabled,
    }
}

/// 启用或禁用开机自启（使用 /RL HIGHEST 解决管理员窗口 UIPI 拦截，并带 --minimized 静默启动）
pub fn set_autostart(enable: bool) -> Result<(), String> {
    if enable {
        let exe_path =
            std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {e}"))?;
        let exe_str = exe_path
            .to_str()
            .ok_or_else(|| "程序路径包含非 UTF-8 字符".to_string())?;
        let task_run = format!("\"{exe_str}\" --minimized");

        let output = Command::new("schtasks")
            .args([
                "/Create",
                "/TN",
                TASK_NAME,
                "/TR",
                &task_run,
                "/SC",
                "ONLOGON",
                "/RL",
                "HIGHEST",
                "/F",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("调用 schtasks 失败: {e}"))?;

        if output.status.success() {
            Ok(())
        } else {
            let stderr = decode_windows_output(&output.stderr);
            let stdout = decode_windows_output(&output.stdout);
            Err(format!(
                "创建最高权限开机自启任务失败（请以管理员身份运行 MacKeys 后重试）: {} {}",
                stderr.trim(),
                stdout.trim()
            ))
        }
    } else {
        let output = Command::new("schtasks")
            .args(["/Delete", "/TN", TASK_NAME, "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("调用 schtasks 删除任务失败: {e}"))?;

        if output.status.success() {
            Ok(())
        } else {
            let stderr = decode_windows_output(&output.stderr);
            let stdout = decode_windows_output(&output.stdout);
            let combined = format!("{stderr} {stdout}").to_ascii_lowercase();
            if is_not_found_message(&combined) {
                Ok(())
            } else {
                Err(format!(
                    "删除开机自启任务失败（可能需要管理员权限）: {}",
                    stderr.trim()
                ))
            }
        }
    }
}

fn is_not_found_message(lower_msg: &str) -> bool {
    lower_msg.contains("cannot find")
        || lower_msg.contains("does not exist")
        || lower_msg.contains("找不到")
        || lower_msg.contains("不存在")
}

fn extract_command_from_xml(xml: &str) -> Option<String> {
    let lower = xml.to_ascii_lowercase();
    let open_idx = lower.find("<command>")?;
    let content_start = open_idx + "<command>".len();
    let rel_close = lower[content_start..].find("</command>")?;
    let raw = &xml[content_start..content_start + rel_close];
    let unescaped = unescape_xml_entities(raw);
    let trimmed = unescaped.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn unescape_xml_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

/// 正确解码 Windows 命令行输出（兼容 UTF-16LE BOM、UTF-8 以及中文 Windows 的 OEM/ACP 代码页）
fn decode_windows_output(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }

    if bytes.starts_with(&[0xFF, 0xFE]) {
        let wide: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&wide);
    }

    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }

    multibyte_to_string(CP_OEMCP, bytes)
        .or_else(|| multibyte_to_string(CP_ACP, bytes))
        .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned())
}

fn multibyte_to_string(codepage: u32, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    unsafe {
        let len = MultiByteToWideChar(codepage, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, None);
        if len <= 0 {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        let written = MultiByteToWideChar(
            codepage,
            MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0),
            bytes,
            Some(&mut buf),
        );
        if written <= 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..written as usize]))
    }
}
