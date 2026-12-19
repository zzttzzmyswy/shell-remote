//! MCP Computer Use desktop control (MYS-3622).
//!
//! 将 `shell-remote-ui` 既有桌面能力（DXGI/GDI/X11/Wayland 抓屏、`SendInput`/XTEST
//! 键鼠注入、剪贴板）封装为无状态、可按需调用的原语：
//! - `monitors`: 静态查询显示器拓扑与虚拟桌面物理范围（无需先开启视频流）
//! - `screenshot`: 按需抓单帧（支持与浏览器视频流共存复用同一采集源），编码 JPEG/PNG
//!   并附带物理分辨率、输出分辨率、缩放比、原点与 DPI 信息
//! - `mouse`: 统一坐标语义（默认物理像素，与未缩放截图 1:1；可选 `coord_width`/`coord_height`
//!   直传缩放图坐标），支持 move/click/double_click/right_click/drag/scroll/down/up
//! - `key`: 单键与组合快捷键（Ctrl+C / Alt+Tab / Win+R / Ctrl+Shift+Esc 等）
//! - `type`: Unicode 直输或剪贴板粘贴（支持中文与任意多行文本，不受输入法状态干扰）

use std::time::Duration;

use serde_json::{json, Value};

use super::capture::{self, Frame, MonitorInfo};
use super::input::{clamp_scroll, InputEvent};
use super::{x_display_from_config, DesktopManager};

/// 单张编码后截图的安全上限（12 MiB，base64 后约 16 MiB，远低于 relay 32 MiB 上限）。
pub const MAX_SCREENSHOT_BYTES: usize = 12 * 1024 * 1024;
/// 单次 `desktop_type` 文本字节上限（64 KiB）。
pub const MAX_TYPE_BYTES: usize = 64 * 1024;
/// 单次快捷键组合允许的最大同时按键数。
pub const MAX_COMBO_KEYS: usize = 6;
/// `desktop_key` 的最大重复次数。
pub const MAX_KEY_REPEAT: u32 = 20;
/// `desktop_mouse` 拖拽插值最大步数。
pub const MAX_DRAG_STEPS: u32 = 50;

/// 正在运行的浏览器视频流挂出的按需抓帧句柄（与视频流共享同一采集源）。
#[derive(Clone)]
pub(crate) struct LiveStreamSnapshot {
    pub monitor_index: usize,
    pub backend: String,
    pub hub: std::sync::Arc<capture::SnapshotHub>,
    pub monitor: Option<MonitorInfo>,
}

/// 编码完成的一张单帧截图。
#[derive(Debug, Clone)]
pub struct EncodedImage {
    pub bytes: Vec<u8>,
    pub format: &'static str,
    pub mime_type: &'static str,
    pub image_width: u32,
    pub image_height: u32,
}

/// 坐标映射结果（同时保留显示器内物理坐标与虚拟桌面全局物理坐标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedPoint {
    pub monitor_x: i32,
    pub monitor_y: i32,
    pub desktop_x: i32,
    pub desktop_y: i32,
}

/// 按请求序号或主屏语义从显示器列表中选出一台显示器。
pub fn select_monitor(
    monitors: &[MonitorInfo],
    requested: Option<usize>,
) -> Result<(usize, &MonitorInfo), String> {
    if monitors.is_empty() {
        return Err("no active desktop monitors available".to_string());
    }
    if let Some(idx) = requested {
        let m = monitors.get(idx).ok_or_else(|| {
            format!(
                "monitor index {idx} out of range (available: 0..{})",
                monitors.len()
            )
        })?;
        if m.width == 0 || m.height == 0 {
            return Err(format!(
                "monitor #{idx} ({}) has no active display mode ({}x{})",
                m.name, m.width, m.height
            ));
        }
        return Ok((idx, m));
    }
    if let Some((idx, m)) = monitors
        .iter()
        .enumerate()
        .find(|(_, m)| m.is_primary && m.width > 0 && m.height > 0)
    {
        return Ok((idx, m));
    }
    monitors
        .iter()
        .enumerate()
        .find(|(_, m)| m.width > 0 && m.height > 0)
        .ok_or_else(|| "no monitor has an active resolution".to_string())
}

/// 计算可选缩放后的输出尺寸（只缩不放，保持纵横比）。
pub fn compute_scaled_dims(
    phys_w: u32,
    phys_h: u32,
    max_w: Option<u32>,
    max_h: Option<u32>,
) -> (u32, u32) {
    if phys_w == 0 || phys_h == 0 {
        return (0, 0);
    }
    let rw = max_w
        .filter(|&m| m > 0 && m < phys_w)
        .map(|m| m as f64 / phys_w as f64)
        .unwrap_or(1.0);
    let rh = max_h
        .filter(|&m| m > 0 && m < phys_h)
        .map(|m| m as f64 / phys_h as f64)
        .unwrap_or(1.0);
    let r = rw.min(rh);
    if (r - 1.0).abs() < f64::EPSILON {
        return (phys_w, phys_h);
    }
    let out_w = ((phys_w as f64 * r).round() as u32).clamp(1, phys_w);
    let out_h = ((phys_h as f64 * r).round() as u32).clamp(1, phys_h);
    (out_w, out_h)
}

/// 将 packed BGRA 帧缩放（可选）并编码为 JPEG 或 PNG。
pub fn encode_bgra_image(
    bgra: &[u8],
    phys_w: u32,
    phys_h: u32,
    format: &str,
    quality: u8,
    max_w: Option<u32>,
    max_h: Option<u32>,
) -> Result<EncodedImage, String> {
    if phys_w == 0 || phys_h == 0 {
        return Err(format!("invalid capture resolution {phys_w}x{phys_h}"));
    }
    let expected = (phys_w as usize)
        .checked_mul(phys_h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "capture dimensions overflow".to_string())?;
    if bgra.len() < expected {
        return Err(format!(
            "capture buffer too short: got {} bytes, expected {expected}",
            bgra.len()
        ));
    }

    let fmt = match format.trim().to_ascii_lowercase().as_str() {
        "" | "jpeg" | "jpg" => "jpeg",
        "png" => "png",
        other => {
            return Err(format!(
                "unsupported screenshot format {other:?} (expected \"jpeg\" or \"png\")"
            ));
        }
    };

    // BGRA -> RGB（桌面截屏不透明，省 25% 内存与 PNG 编码体积）
    let mut rgb = Vec::with_capacity((phys_w as usize) * (phys_h as usize) * 3);
    for px in bgra[..expected].chunks_exact(4) {
        rgb.push(px[2]); // R
        rgb.push(px[1]); // G
        rgb.push(px[0]); // B
    }
    let img = image::RgbImage::from_raw(phys_w, phys_h, rgb)
        .ok_or_else(|| "failed to build RGB image from capture frame".to_string())?;

    let (out_w, out_h) = compute_scaled_dims(phys_w, phys_h, max_w, max_h);
    let final_img = if (out_w, out_h) != (phys_w, phys_h) {
        image::imageops::resize(&img, out_w, out_h, image::imageops::FilterType::Triangle)
    } else {
        img
    };

    let mut out = Vec::new();
    let mime_type = match fmt {
        "jpeg" => {
            let q = quality.clamp(1, 100);
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, q);
            enc.encode_image(&final_img)
                .map_err(|e| format!("JPEG encode failed: {e}"))?;
            "image/jpeg"
        }
        "png" => {
            use image::codecs::png::{CompressionType, FilterType, PngEncoder};
            use image::ImageEncoder;
            let enc = PngEncoder::new_with_quality(
                &mut out,
                CompressionType::Fast,
                FilterType::Adaptive,
            );
            enc.write_image(
                final_img.as_raw(),
                out_w,
                out_h,
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| format!("PNG encode failed: {e}"))?;
            "image/png"
        }
        _ => unreachable!(),
    };

    if out.len() > MAX_SCREENSHOT_BYTES {
        return Err(format!(
            "encoded screenshot ({} bytes) exceeds {} byte limit — use format=\"jpeg\" or specify max_width (e.g. 1920 or 1280)",
            out.len(),
            MAX_SCREENSHOT_BYTES
        ));
    }

    Ok(EncodedImage {
        bytes: out,
        format: fmt,
        mime_type,
        image_width: out_w,
        image_height: out_h,
    })
}

/// 将 MCP 传入的 `(x, y)` 映射到目标显示器的物理像素坐标和虚拟桌面全局物理像素坐标。
///
/// - `coord_space = None`：`x`/`y` 直接作为目标显示器的物理像素坐标（与未缩放截屏 1:1）；
/// - `coord_space = Some((cw, ch))`：`x`/`y` 按缩放图分辨率 `(cw, ch)` 线性换算到物理像素。
pub fn map_monitor_coords(
    x: f64,
    y: f64,
    monitor: &MonitorInfo,
    coord_space: Option<(u32, u32)>,
) -> Result<MappedPoint, String> {
    if !x.is_finite() || !y.is_finite() {
        return Err("mouse coordinates must be finite numbers".to_string());
    }
    if monitor.width == 0 || monitor.height == 0 {
        return Err(format!("monitor {} has invalid size", monitor.name));
    }
    let (mx_f, my_f) = match coord_space {
        Some((cw, ch)) => {
            if cw == 0 || ch == 0 {
                return Err("coord_width and coord_height must be positive integers".to_string());
            }
            (
                x * (monitor.width as f64) / (cw as f64),
                y * (monitor.height as f64) / (ch as f64),
            )
        }
        None => (x, y),
    };
    let max_x = (monitor.width as i64) - 1;
    let max_y = (monitor.height as i64) - 1;
    let mx = (mx_f.round() as i64).clamp(0, max_x) as i32;
    let my = (my_f.round() as i64).clamp(0, max_y) as i32;
    Ok(MappedPoint {
        monitor_x: mx,
        monitor_y: my,
        desktop_x: monitor.x.saturating_add(mx),
        desktop_y: monitor.y.saturating_add(my),
    })
}

/// 解析鼠标按键名（默认左键）。
pub fn parse_mouse_button(s: Option<&str>) -> Result<(u8, &'static str), String> {
    match s.unwrap_or("left").trim().to_ascii_lowercase().as_str() {
        "" | "left" | "0" => Ok((0, "left")),
        "middle" | "1" => Ok((1, "middle")),
        "right" | "2" => Ok((2, "right")),
        other => Err(format!(
            "invalid mouse button {other:?} (expected left, middle, or right)"
        )),
    }
}

/// 根据鼠标动作构造原子执行的 `InputEvent` 序列（纯函数，便于单测）。
pub fn build_mouse_events(
    action: &str,
    pos: Option<MappedPoint>,
    end_pos: Option<MappedPoint>,
    button: u8,
    dx: i32,
    dy: i32,
    steps: u32,
) -> Result<Vec<InputEvent>, String> {
    let mut events = Vec::new();
    match action {
        "move" => {
            let p = pos.ok_or_else(|| "action \"move\" requires x and y".to_string())?;
            events.push(InputEvent::MouseMove {
                x: p.desktop_x,
                y: p.desktop_y,
            });
        }
        "click" => {
            if let Some(p) = pos {
                events.push(InputEvent::MouseMove {
                    x: p.desktop_x,
                    y: p.desktop_y,
                });
                events.push(InputEvent::Sleep { ms: 10 });
            }
            events.push(InputEvent::MouseDown { button });
            events.push(InputEvent::Sleep { ms: 15 });
            events.push(InputEvent::MouseUp { button });
        }
        "right_click" => {
            if let Some(p) = pos {
                events.push(InputEvent::MouseMove {
                    x: p.desktop_x,
                    y: p.desktop_y,
                });
                events.push(InputEvent::Sleep { ms: 10 });
            }
            events.push(InputEvent::MouseDown { button: 2 });
            events.push(InputEvent::Sleep { ms: 15 });
            events.push(InputEvent::MouseUp { button: 2 });
        }
        "double_click" => {
            if let Some(p) = pos {
                events.push(InputEvent::MouseMove {
                    x: p.desktop_x,
                    y: p.desktop_y,
                });
                events.push(InputEvent::Sleep { ms: 10 });
            }
            events.push(InputEvent::MouseDown { button });
            events.push(InputEvent::Sleep { ms: 15 });
            events.push(InputEvent::MouseUp { button });
            events.push(InputEvent::Sleep { ms: 45 });
            events.push(InputEvent::MouseDown { button });
            events.push(InputEvent::Sleep { ms: 15 });
            events.push(InputEvent::MouseUp { button });
        }
        "down" => {
            if let Some(p) = pos {
                events.push(InputEvent::MouseMove {
                    x: p.desktop_x,
                    y: p.desktop_y,
                });
                events.push(InputEvent::Sleep { ms: 10 });
            }
            events.push(InputEvent::MouseDown { button });
        }
        "up" => {
            if let Some(p) = pos {
                events.push(InputEvent::MouseMove {
                    x: p.desktop_x,
                    y: p.desktop_y,
                });
                events.push(InputEvent::Sleep { ms: 10 });
            }
            events.push(InputEvent::MouseUp { button });
        }
        "drag" => {
            let start = pos.ok_or_else(|| "action \"drag\" requires x and y".to_string())?;
            let end = end_pos.ok_or_else(|| "action \"drag\" requires end_x and end_y".to_string())?;
            let n = steps.clamp(1, MAX_DRAG_STEPS);
            events.push(InputEvent::MouseMove {
                x: start.desktop_x,
                y: start.desktop_y,
            });
            events.push(InputEvent::Sleep { ms: 15 });
            events.push(InputEvent::MouseDown { button });
            events.push(InputEvent::Sleep { ms: 20 });
            for i in 1..=n {
                let t = i as f64 / n as f64;
                let ix = (start.desktop_x as f64
                    + (end.desktop_x - start.desktop_x) as f64 * t)
                    .round() as i32;
                let iy = (start.desktop_y as f64
                    + (end.desktop_y - start.desktop_y) as f64 * t)
                    .round() as i32;
                events.push(InputEvent::MouseMove { x: ix, y: iy });
                events.push(InputEvent::Sleep { ms: 10 });
            }
            events.push(InputEvent::Sleep { ms: 15 });
            events.push(InputEvent::MouseUp { button });
        }
        "scroll" => {
            if let Some(p) = pos {
                events.push(InputEvent::MouseMove {
                    x: p.desktop_x,
                    y: p.desktop_y,
                });
                events.push(InputEvent::Sleep { ms: 10 });
            }
            let (cdx, cdy) = clamp_scroll(dx, dy);
            if cdx == 0 && cdy == 0 {
                return Err("action \"scroll\" requires non-zero dx or dy".to_string());
            }
            events.push(InputEvent::Scroll { dx: cdx, dy: cdy });
        }
        other => {
            return Err(format!(
                "unknown mouse action {other:?} (expected move, click, double_click, right_click, drag, scroll, down, or up)"
            ));
        }
    }
    Ok(events)
}

/// 将友好按键名或浏览器 `KeyboardEvent.code` 归一化为标准 `KeyboardEvent.code`。
pub fn normalize_key_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty key name".to_string());
    }
    // 单字母 / 单数字
    if trimmed.len() == 1 {
        let ch = trimmed.chars().next().unwrap();
        if ch.is_ascii_alphabetic() {
            return Ok(format!("Key{}", ch.to_ascii_uppercase()));
        }
        if ch.is_ascii_digit() {
            return Ok(format!("Digit{ch}"));
        }
        return match ch {
            ' ' => Ok("Space".to_string()),
            '`' | '~' => Ok("Backquote".to_string()),
            '-' | '_' => Ok("Minus".to_string()),
            '=' | '+' => Ok("Equal".to_string()),
            '[' | '{' => Ok("BracketLeft".to_string()),
            ']' | '}' => Ok("BracketRight".to_string()),
            '\\' | '|' => Ok("Backslash".to_string()),
            ';' | ':' => Ok("Semicolon".to_string()),
            '\'' | '"' => Ok("Quote".to_string()),
            ',' | '<' => Ok("Comma".to_string()),
            '.' | '>' => Ok("Period".to_string()),
            '/' | '?' => Ok("Slash".to_string()),
            _ => Err(format!("unknown key: {raw:?}")),
        };
    }

    let lower = trimmed.to_ascii_lowercase();
    // 兼容标准 KeyboardEvent.code: KeyA..KeyZ, Digit0..Digit9, Numpad0..Numpad9
    if lower.len() == 4 && lower.starts_with("key") && lower.as_bytes()[3].is_ascii_alphabetic() {
        return Ok(format!("Key{}", (lower.as_bytes()[3] as char).to_ascii_uppercase()));
    }
    if lower.len() == 6 && lower.starts_with("digit") && lower.as_bytes()[5].is_ascii_digit() {
        return Ok(format!("Digit{}", lower.as_bytes()[5] as char));
    }
    if lower.len() == 7 && lower.starts_with("numpad") && lower.as_bytes()[6].is_ascii_digit() {
        return Ok(format!("Numpad{}", lower.as_bytes()[6] as char));
    }

    let mapped = match lower.as_str() {
        "ctrl" | "control" | "lctrl" | "leftctrl" | "controlleft" => "ControlLeft",
        "rctrl" | "rightctrl" | "controlright" => "ControlRight",
        "alt" | "option" | "lalt" | "leftalt" | "altleft" => "AltLeft",
        "ralt" | "rightalt" | "altgr" | "altright" => "AltRight",
        "shift" | "lshift" | "leftshift" | "shiftleft" => "ShiftLeft",
        "rshift" | "rightshift" | "shiftright" => "ShiftRight",
        "win" | "windows" | "meta" | "super" | "cmd" | "command" | "lwin" | "metaleft" => {
            "MetaLeft"
        }
        "rwin" | "metaright" => "MetaRight",
        "enter" | "return" | "ret" => "Enter",
        "numpadenter" => "NumpadEnter",
        "esc" | "escape" => "Escape",
        "tab" => "Tab",
        "space" | "spacebar" => "Space",
        "backspace" | "bs" | "back" => "Backspace",
        "del" | "delete" => "Delete",
        "ins" | "insert" => "Insert",
        "home" => "Home",
        "end" => "End",
        "pgup" | "pageup" | "page_up" => "PageUp",
        "pgdn" | "pagedown" | "page_down" => "PageDown",
        "up" | "arrowup" => "ArrowUp",
        "down" | "arrowdown" => "ArrowDown",
        "left" | "arrowleft" => "ArrowLeft",
        "right" | "arrowright" => "ArrowRight",
        "capslock" | "caps" => "CapsLock",
        "printscreen" | "prtsc" | "print" | "snapshot" => "PrintScreen",
        "pause" => "Pause",
        "f1" => "F1",
        "f2" => "F2",
        "f3" => "F3",
        "f4" => "F4",
        "f5" => "F5",
        "f6" => "F6",
        "f7" => "F7",
        "f8" => "F8",
        "f9" => "F9",
        "f10" => "F10",
        "f11" => "F11",
        "f12" => "F12",
        "backquote" | "grave" => "Backquote",
        "minus" => "Minus",
        "equal" | "equals" | "plus" => "Equal",
        "bracketleft" => "BracketLeft",
        "bracketright" => "BracketRight",
        "backslash" => "Backslash",
        "semicolon" => "Semicolon",
        "quote" => "Quote",
        "comma" => "Comma",
        "period" | "dot" => "Period",
        "slash" => "Slash",
        "numpadadd" => "NumpadAdd",
        "numpadsubtract" => "NumpadSubtract",
        "numpadmultiply" => "NumpadMultiply",
        "numpaddivide" => "NumpadDivide",
        "numpaddecimal" => "NumpadDecimal",
        _ => return Err(format!("unknown key: {raw:?}")),
    };
    Ok(mapped.to_string())
}

/// 解析组合键字符串（如 `"Ctrl+C"`、`"Alt+Tab"`、`"Win+R"`、`"Ctrl++"`、`"Enter"`）。
pub fn parse_key_combo(keys: &str) -> Result<Vec<String>, String> {
    let trimmed = keys.trim();
    if trimmed.is_empty() {
        return Err("keys must not be empty".to_string());
    }
    if trimmed == "+" {
        return Ok(vec!["Equal".to_string()]);
    }
    // 支持末尾 `++`（例如 `Ctrl++` 表示 Ctrl + Equal/Plus）
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '+' {
            if cur.trim().is_empty() {
                // 紧跟在前一个 `+` 后面，或开头的 `+`：视为 `+` 键本身
                parts.push("+".to_string());
            } else {
                parts.push(cur.trim().to_string());
                cur.clear();
            }
        } else {
            cur.push(chars[i]);
        }
        i += 1;
    }
    if !cur.trim().is_empty() {
        parts.push(cur.trim().to_string());
    } else if trimmed.ends_with("++") && parts.last().map(|s| s.as_str()) != Some("+") {
        parts.push("+".to_string());
    }
    if parts.is_empty() {
        return Err("keys must not be empty".to_string());
    }
    if parts.len() > MAX_COMBO_KEYS {
        return Err(format!(
            "too many keys in combination ({} > {MAX_COMBO_KEYS})",
            parts.len()
        ));
    }
    parts.into_iter().map(|p| normalize_key_name(&p)).collect()
}

/// 根据解析后的键码和动作构造 `InputEvent` 序列（纯函数，保证逆序释放修饰键）。
pub fn build_key_events(
    codes: &[String],
    action: &str,
    repeat: u32,
) -> Result<Vec<InputEvent>, String> {
    if codes.is_empty() {
        return Err("empty key sequence".to_string());
    }
    let mut events = Vec::new();
    match action {
        "" | "tap" => {
            let rep = repeat.clamp(1, MAX_KEY_REPEAT);
            for r in 0..rep {
                if r > 0 {
                    events.push(InputEvent::Sleep { ms: 25 });
                }
                for (i, c) in codes.iter().enumerate() {
                    if i > 0 {
                        events.push(InputEvent::Sleep { ms: 10 });
                    }
                    events.push(InputEvent::KeyDown { code: c.clone() });
                }
                events.push(InputEvent::Sleep { ms: 15 });
                for (i, c) in codes.iter().rev().enumerate() {
                    if i > 0 {
                        events.push(InputEvent::Sleep { ms: 10 });
                    }
                    events.push(InputEvent::KeyUp { code: c.clone() });
                }
            }
        }
        "down" => {
            for (i, c) in codes.iter().enumerate() {
                if i > 0 {
                    events.push(InputEvent::Sleep { ms: 10 });
                }
                events.push(InputEvent::KeyDown { code: c.clone() });
            }
        }
        "up" => {
            for (i, c) in codes.iter().rev().enumerate() {
                if i > 0 {
                    events.push(InputEvent::Sleep { ms: 10 });
                }
                events.push(InputEvent::KeyUp { code: c.clone() });
            }
        }
        other => {
            return Err(format!(
                "unknown key action {other:?} (expected tap, down, or up)"
            ));
        }
    }
    Ok(events)
}

/// 解析 `desktop_type` 的最终输入方式（纯函数，便于跨平台单测）。
pub fn resolve_type_method(requested: &str, text: &str, is_windows: bool) -> Result<&'static str, String> {
    match requested.trim().to_ascii_lowercase().as_str() {
        "unicode" => Ok("unicode"),
        "clipboard" => Ok("clipboard"),
        "" | "auto" => {
            if is_windows {
                // Windows: 短中文本直走 SendInput(KEYEVENTF_UNICODE)（不碰剪贴板、完全绕过输入法）；
                // 超长多行文本切剪贴板粘贴提速。
                if text.chars().count() <= 256 {
                    Ok("unicode")
                } else {
                    Ok("clipboard")
                }
            } else if text.is_ascii() && text.len() <= 128 {
                Ok("unicode")
            } else {
                Ok("clipboard")
            }
        }
        other => Err(format!(
            "unknown type method {other:?} (expected auto, unicode, or clipboard)"
        )),
    }
}

fn monitor_to_json(index: usize, m: &MonitorInfo) -> Value {
    json!({
        "index": index,
        "name": m.name,
        "width": m.width,
        "height": m.height,
        "x": m.x,
        "y": m.y,
        "is_primary": m.is_primary,
        "dpi_scale": m.dpi_scale,
    })
}

fn ok_reply(data: Value) -> Value {
    json!({ "ok": true, "data": data })
}

fn err_reply(code: &str, message: impl Into<String>) -> Value {
    json!({ "ok": false, "code": code, "error": message.into() })
}

impl DesktopManager {
    /// 统一处理一条 `mcp:desktop` payload，返回 `mcp:desktop_result` payload（不含 `_mcp_request_id`，由调用方回填）。
    pub async fn handle_mcp_desktop(&self, payload: &Value) -> Value {
        if !self.config().enabled() {
            return err_reply(
                "DESKTOP_DISABLED",
                "Desktop control is disabled on this agent (--desktop-capture none or CLI-only binary; run `shell-remote-ui` for Computer Use).",
            );
        }
        let op = payload.get("op").and_then(|v| v.as_str()).unwrap_or("");
        match op {
            "monitors" => self.mcp_list_monitors().await,
            "screenshot" => self.mcp_screenshot(payload).await,
            "mouse" => self.mcp_mouse(payload).await,
            "key" => self.mcp_key(payload).await,
            "type" => self.mcp_type(payload).await,
            other => err_reply("INVALID_OP", format!("unknown desktop op: {other:?}")),
        }
    }

    async fn query_monitors(&self) -> Result<Vec<MonitorInfo>, String> {
        let capture_kind = self.config().capture.clone();
        let x_display = x_display_from_config(&self.config().display);
        tokio::task::spawn_blocking(move || {
            capture::list_monitors_static_for_config(&capture_kind, x_display.as_deref())
        })
        .await
        .map_err(|e| format!("monitor probe task failed: {e}"))?
    }

    pub async fn mcp_list_monitors(&self) -> Value {
        let monitors = match self.query_monitors().await {
            Ok(m) => m,
            Err(e) => return err_reply("CAPTURE_UNAVAILABLE", e),
        };
        let (primary_index, _) = match select_monitor(&monitors, None) {
            Ok(p) => p,
            Err(e) => return err_reply("CAPTURE_UNAVAILABLE", e),
        };
        let (vx, vy, vw, vh) = capture::virtual_desktop_bounds(&monitors);
        let mon_list: Vec<Value> = monitors
            .iter()
            .enumerate()
            .map(|(i, m)| monitor_to_json(i, m))
            .collect();
        ok_reply(json!({
            "monitors": mon_list,
            "primary_index": primary_index,
            "virtual_desktop": { "x": vx, "y": vy, "width": vw, "height": vh },
            "capture_backend": self.config().capture,
            "streaming": self.is_running(),
        }))
    }

    pub async fn mcp_screenshot(&self, payload: &Value) -> Value {
        let requested_mon = payload
            .get("monitor")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);
        let format = payload
            .get("format")
            .and_then(|v| v.as_str())
            .unwrap_or("jpeg")
            .to_string();
        let quality = payload
            .get("quality")
            .and_then(|v| v.as_u64())
            .unwrap_or(85)
            .clamp(1, 100) as u8;
        let max_width = payload
            .get("max_width")
            .and_then(|v| v.as_u64())
            .filter(|&v| v > 0)
            .map(|v| v.min(u32::MAX as u64) as u32);
        let max_height = payload
            .get("max_height")
            .and_then(|v| v.as_u64())
            .filter(|&v| v > 0)
            .map(|v| v.min(u32::MAX as u64) as u32);

        let monitors = match self.query_monitors().await {
            Ok(m) => m,
            Err(e) => return err_reply("CAPTURE_UNAVAILABLE", e),
        };
        let (mon_idx, mon_info) = match select_monitor(&monitors, requested_mon) {
            Ok((i, m)) => (i, m.clone()),
            Err(e) => return err_reply("INVALID_MONITOR", e),
        };

        // 优先尝试从正在运行的浏览器桌面流复用同一采集源（零额外 DXGI 句柄、零卡顿共存）。
        let live_handle = {
            let g = self.live_stream.lock().unwrap();
            g.as_ref()
                .filter(|h| h.monitor_index == mon_idx)
                .cloned()
        };

        let capture_result: Result<(Frame, String, bool, (i32, i32)), String> =
            if let Some(live) = live_handle {
                let backend = live.backend.clone();
                let origin = live
                    .monitor
                    .as_ref()
                    .map(|m| (m.x, m.y))
                    .unwrap_or((mon_info.x, mon_info.y));
                let hub = live.hub.clone();
                let res = tokio::task::spawn_blocking(move || hub.request(Duration::from_secs(3)))
                    .await
                    .map_err(|e| format!("live snapshot task failed: {e}"))
                    .and_then(|r| r);
                match res {
                    Ok(frame) => Ok((frame, backend, true, origin)),
                    Err(live_err) => {
                        tracing::debug!(
                            error = %live_err,
                            "live stream snapshot failed, falling back to on-demand capture"
                        );
                        self.capture_on_demand(mon_idx).await
                    }
                }
            } else {
                self.capture_on_demand(mon_idx).await
            };

        let (frame, backend, from_live_stream, (origin_x, origin_y)) = match capture_result {
            Ok(r) => r,
            Err(e) => return err_reply("CAPTURE_FAILED", e),
        };

        let phys_w = frame.width as u32;
        let phys_h = frame.height as u32;
        let encoded = match tokio::task::spawn_blocking(move || {
            encode_bgra_image(
                &frame.bgra,
                phys_w,
                phys_h,
                &format,
                quality,
                max_width,
                max_height,
            )
        })
        .await
        {
            Ok(Ok(enc)) => enc,
            Ok(Err(e)) => return err_reply("ENCODE_FAILED", e),
            Err(e) => return err_reply("ENCODE_FAILED", format!("encode task failed: {e}")),
        };

        let data_b64 = crate::agent::fs::encode_b64(&encoded.bytes);
        let scale_x = phys_w as f64 / encoded.image_width as f64;
        let scale_y = phys_h as f64 / encoded.image_height as f64;

        ok_reply(json!({
            "image_base64": data_b64,
            "mime_type": encoded.mime_type,
            "format": encoded.format,
            "bytes": encoded.bytes.len(),
            "monitor_index": mon_idx,
            "monitor_name": mon_info.name,
            "is_primary": mon_info.is_primary,
            "backend": backend,
            "from_live_stream": from_live_stream,
            "physical_width": phys_w,
            "physical_height": phys_h,
            "image_width": encoded.image_width,
            "image_height": encoded.image_height,
            "scale_x": scale_x,
            "scale_y": scale_y,
            "origin_x": origin_x,
            "origin_y": origin_y,
            "dpi_scale": mon_info.dpi_scale,
            "coordinate_space": "physical_monitor_pixels",
        }))
    }

    async fn capture_on_demand(
        &self,
        monitor_index: usize,
    ) -> Result<(Frame, String, bool, (i32, i32)), String> {
        let _guard = self.snapshot_lock.lock().await;
        let capture_kind = self.config().capture.clone();
        let x_display = x_display_from_config(&self.config().display);
        let selector = monitor_index.to_string();
        tokio::task::spawn_blocking(move || {
            capture::enable_dpi_awareness();
            let (mut src, backend) =
                capture::open_source(&capture_kind, Some(&selector), x_display.as_deref())?;
            let origin = src.origin();
            let frame = src.next_frame()?;
            Ok((frame, backend, false, origin))
        })
        .await
        .map_err(|e| format!("on-demand capture task failed: {e}"))?
    }

    pub async fn mcp_mouse(&self, payload: &Value) -> Value {
        let _guard = self.mcp_input_lock.lock().await;
        let action = payload
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let (mut button_id, mut button_name) =
            match parse_mouse_button(payload.get("button").and_then(|v| v.as_str())) {
                Ok(b) => b,
                Err(e) => return err_reply("INVALID_ARGS", e),
            };
        if action == "right_click" {
            button_id = 2;
            button_name = "right";
        }
        let requested_mon = payload
            .get("monitor")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);

        let coord_w = payload.get("coord_width").and_then(|v| v.as_u64());
        let coord_h = payload.get("coord_height").and_then(|v| v.as_u64());
        let coord_space = match (coord_w, coord_h) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some((
                w.min(u32::MAX as u64) as u32,
                h.min(u32::MAX as u64) as u32,
            )),
            (None, None) => None,
            _ => {
                return err_reply(
                    "INVALID_ARGS",
                    "coord_width and coord_height must both be provided as positive integers",
                );
            }
        };

        let raw_x = payload.get("x").and_then(|v| v.as_f64());
        let raw_y = payload.get("y").and_then(|v| v.as_f64());
        let raw_end_x = payload.get("end_x").and_then(|v| v.as_f64());
        let raw_end_y = payload.get("end_y").and_then(|v| v.as_f64());

        if raw_x.is_some() != raw_y.is_some() {
            return err_reply("INVALID_ARGS", "x and y must be provided together");
        }
        if raw_end_x.is_some() != raw_end_y.is_some() {
            return err_reply("INVALID_ARGS", "end_x and end_y must be provided together");
        }

        let need_monitor = raw_x.is_some() || raw_end_x.is_some();
        let (mon_idx, mon_info) = if need_monitor {
            let monitors = match self.query_monitors().await {
                Ok(m) => m,
                Err(e) => return err_reply("CAPTURE_UNAVAILABLE", e),
            };
            match select_monitor(&monitors, requested_mon) {
                Ok((i, m)) => (Some(i), Some(m.clone())),
                Err(e) => return err_reply("INVALID_MONITOR", e),
            }
        } else {
            (None, None)
        };

        let pos = match (raw_x, raw_y, &mon_info) {
            (Some(x), Some(y), Some(m)) => match map_monitor_coords(x, y, m, coord_space) {
                Ok(p) => Some(p),
                Err(e) => return err_reply("INVALID_ARGS", e),
            },
            _ => None,
        };
        let end_pos = match (raw_end_x, raw_end_y, &mon_info) {
            (Some(x), Some(y), Some(m)) => match map_monitor_coords(x, y, m, coord_space) {
                Ok(p) => Some(p),
                Err(e) => return err_reply("INVALID_ARGS", e),
            },
            _ => None,
        };

        let dx = payload
            .get("dx")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let dy = payload
            .get("dy")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let steps = payload
            .get("steps")
            .and_then(|v| v.as_u64())
            .unwrap_or(10)
            .clamp(1, MAX_DRAG_STEPS as u64) as u32;

        let events = match build_mouse_events(&action, pos, end_pos, button_id, dx, dy, steps) {
            Ok(ev) => ev,
            Err(e) => return err_reply("INVALID_ARGS", e),
        };

        if let Err(e) = self
            .execute_input_batch(events, Duration::from_secs(10))
            .await
        {
            return err_reply("INPUT_FAILED", e);
        }

        let mut data = json!({
            "action": action,
            "button": button_name,
        });
        if let (Some(idx), Some(m)) = (mon_idx, mon_info) {
            data["monitor_index"] = json!(idx);
            data["monitor_name"] = json!(m.name);
        }
        if let Some(p) = pos {
            data["monitor_x"] = json!(p.monitor_x);
            data["monitor_y"] = json!(p.monitor_y);
            data["desktop_x"] = json!(p.desktop_x);
            data["desktop_y"] = json!(p.desktop_y);
        }
        if let Some(ep) = end_pos {
            data["end_monitor_x"] = json!(ep.monitor_x);
            data["end_monitor_y"] = json!(ep.monitor_y);
            data["end_desktop_x"] = json!(ep.desktop_x);
            data["end_desktop_y"] = json!(ep.desktop_y);
        }
        if action == "scroll" {
            let (cdx, cdy) = clamp_scroll(dx, dy);
            data["dx"] = json!(cdx);
            data["dy"] = json!(cdy);
        }
        ok_reply(data)
    }

    pub async fn mcp_key(&self, payload: &Value) -> Value {
        let _guard = self.mcp_input_lock.lock().await;
        let keys_raw = payload.get("keys").and_then(|v| v.as_str()).unwrap_or("");
        let codes = match parse_key_combo(keys_raw) {
            Ok(c) => c,
            Err(e) => return err_reply("INVALID_ARGS", e),
        };
        let action = payload
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("tap")
            .trim()
            .to_ascii_lowercase();
        let repeat = payload
            .get("repeat")
            .and_then(|v| v.as_u64())
            .unwrap_or(1)
            .clamp(1, MAX_KEY_REPEAT as u64) as u32;

        let events = match build_key_events(&codes, &action, repeat) {
            Ok(ev) => ev,
            Err(e) => return err_reply("INVALID_ARGS", e),
        };

        if let Err(e) = self
            .execute_input_batch(events, Duration::from_secs(10))
            .await
        {
            return err_reply("INPUT_FAILED", e);
        }

        ok_reply(json!({
            "keys": codes,
            "action": if action.is_empty() { "tap" } else { &action },
            "repeat": repeat,
        }))
    }

    pub async fn mcp_type(&self, payload: &Value) -> Value {
        let _guard = self.mcp_input_lock.lock().await;
        let Some(text) = payload.get("text").and_then(|v| v.as_str()) else {
            return err_reply("INVALID_ARGS", "missing required string field \"text\"");
        };
        if text.len() > MAX_TYPE_BYTES {
            return err_reply(
                "INVALID_ARGS",
                format!(
                    "text too large ({} bytes > {MAX_TYPE_BYTES} byte limit)",
                    text.len()
                ),
            );
        }
        if text.contains('\0') {
            return err_reply("INVALID_ARGS", "text must not contain NUL bytes");
        }
        let requested_method = payload
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("auto");
        let method = match resolve_type_method(requested_method, text, cfg!(windows)) {
            Ok(m) => m,
            Err(e) => return err_reply("INVALID_ARGS", e),
        };
        let enter = payload
            .get("enter")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let restore_clipboard = payload
            .get("restore_clipboard")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let chars_count = text.chars().count();

        if !text.is_empty() {
            match method {
                "unicode" => {
                    let mut events = vec![InputEvent::Text {
                        text: text.to_string(),
                    }];
                    if enter {
                        events.push(InputEvent::Sleep { ms: 15 });
                        events.push(InputEvent::KeyDown {
                            code: "Enter".to_string(),
                        });
                        events.push(InputEvent::Sleep { ms: 15 });
                        events.push(InputEvent::KeyUp {
                            code: "Enter".to_string(),
                        });
                    }
                    if let Err(e) = self
                        .execute_input_batch(events, Duration::from_secs(15))
                        .await
                    {
                        return err_reply("INPUT_FAILED", e);
                    }
                    return ok_reply(json!({
                        "method_used": "unicode",
                        "chars": chars_count,
                        "enter": enter,
                    }));
                }
                "clipboard" => {
                    let prev_clip = if restore_clipboard {
                        self.clipboard_get_result().await.ok()
                    } else {
                        None
                    };
                    if let Err(e) = self.clipboard_set_sync(text.to_string()).await {
                        return err_reply("CLIPBOARD_FAILED", format!("clipboard set failed: {e}"));
                    }
                    // 等待系统剪贴板状态对目标窗口可见，再发 Ctrl+V（macOS 为 Meta+V）
                    let paste_mod = if cfg!(target_os = "macos") {
                        "MetaLeft"
                    } else {
                        "ControlLeft"
                    };
                    let mut events = vec![
                        InputEvent::Sleep { ms: 30 },
                        InputEvent::KeyDown {
                            code: paste_mod.to_string(),
                        },
                        InputEvent::Sleep { ms: 10 },
                        InputEvent::KeyDown {
                            code: "KeyV".to_string(),
                        },
                        InputEvent::Sleep { ms: 15 },
                        InputEvent::KeyUp {
                            code: "KeyV".to_string(),
                        },
                        InputEvent::Sleep { ms: 10 },
                        InputEvent::KeyUp {
                            code: paste_mod.to_string(),
                        },
                    ];
                    if enter {
                        events.push(InputEvent::Sleep { ms: 30 });
                        events.push(InputEvent::KeyDown {
                            code: "Enter".to_string(),
                        });
                        events.push(InputEvent::Sleep { ms: 15 });
                        events.push(InputEvent::KeyUp {
                            code: "Enter".to_string(),
                        });
                    }
                    let paste_res = self
                        .execute_input_batch(events, Duration::from_secs(10))
                        .await;
                    if let Some(prev) = prev_clip {
                        // 给目标窗口 150ms 读取剪贴板，再恢复原内容
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        let _ = self.clipboard_set_sync(prev).await;
                    }
                    if let Err(e) = paste_res {
                        return err_reply("INPUT_FAILED", e);
                    }
                    return ok_reply(json!({
                        "method_used": "clipboard",
                        "chars": chars_count,
                        "enter": enter,
                    }));
                }
                _ => unreachable!(),
            }
        } else if enter {
            let events = vec![
                InputEvent::KeyDown {
                    code: "Enter".to_string(),
                },
                InputEvent::Sleep { ms: 15 },
                InputEvent::KeyUp {
                    code: "Enter".to_string(),
                },
            ];
            if let Err(e) = self
                .execute_input_batch(events, Duration::from_secs(10))
                .await
            {
                return err_reply("INPUT_FAILED", e);
            }
        }

        ok_reply(json!({
            "method_used": method,
            "chars": chars_count,
            "enter": enter,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn mon_win10_125dpi() -> MonitorInfo {
        MonitorInfo {
            name: "\\\\.\\DISPLAY2".to_string(),
            width: 1920,
            height: 1080,
            x: 0,
            y: 0,
            is_primary: true,
            dpi_scale: 1.25,
        }
    }

    fn mon_left_secondary() -> MonitorInfo {
        MonitorInfo {
            name: "\\\\.\\DISPLAY1".to_string(),
            width: 1920,
            height: 1080,
            x: -1920,
            y: 0,
            is_primary: false,
            dpi_scale: 1.0,
        }
    }

    #[test]
    fn test_select_monitor_prefers_primary_when_omitted() {
        // 即使副屏排在 index 0、主屏排在 index 1，省略 monitor 也必须选主屏。
        let mons = vec![mon_left_secondary(), mon_win10_125dpi()];
        let (idx, m) = select_monitor(&mons, None).unwrap();
        assert_eq!(idx, 1);
        assert_eq!(m.name, "\\\\.\\DISPLAY2");
        assert!(m.is_primary);

        // 显式指定 index 0 则选中副屏。
        let (idx0, m0) = select_monitor(&mons, Some(0)).unwrap();
        assert_eq!(idx0, 0);
        assert_eq!(m0.x, -1920);

        // 越界报错。
        assert!(select_monitor(&mons, Some(2)).is_err());
        assert!(select_monitor(&[], None).is_err());
    }

    #[test]
    fn test_compute_scaled_dims_preserves_aspect_and_never_upscales() {
        assert_eq!(compute_scaled_dims(1920, 1080, None, None), (1920, 1080));
        assert_eq!(compute_scaled_dims(1920, 1080, Some(2560), None), (1920, 1080));
        assert_eq!(compute_scaled_dims(1920, 1080, Some(1280), None), (1280, 720));
        assert_eq!(compute_scaled_dims(1920, 1080, None, Some(540)), (960, 540));
        assert_eq!(compute_scaled_dims(1920, 1080, Some(1280), Some(540)), (960, 540));
        assert_eq!(compute_scaled_dims(1920, 1080, Some(0), Some(0)), (1920, 1080));
    }

    #[test]
    fn test_map_monitor_coords_native_and_scaled_and_negative_origin() {
        let primary = mon_win10_125dpi();
        // 原生分辨率 1:1 零偏移（125% DPI 下物理 960,540 直接落 960,540）
        let p = map_monitor_coords(960.0, 540.0, &primary, None).unwrap();
        assert_eq!(
            p,
            MappedPoint {
                monitor_x: 960,
                monitor_y: 540,
                desktop_x: 960,
                desktop_y: 540,
            }
        );

        // 缩放图 1280x720 坐标 (640, 360) 映射回 1920x1080 物理中心 (960, 540)
        let scaled = map_monitor_coords(640.0, 360.0, &primary, Some((1280, 720))).unwrap();
        assert_eq!(scaled.desktop_x, 960);
        assert_eq!(scaled.desktop_y, 540);

        // 负原点副屏 (-1920, 0)：画面内 (100, 200) → 全局虚拟桌面 (-1820, 200)
        let sec = mon_left_secondary();
        let sp = map_monitor_coords(100.0, 200.0, &sec, None).unwrap();
        assert_eq!(sp.monitor_x, 100);
        assert_eq!(sp.desktop_x, -1820);
        assert_eq!(sp.desktop_y, 200);

        // 越界坐标钳在显示器范围内，不溢出
        let clamped = map_monitor_coords(9999.0, -50.0, &primary, None).unwrap();
        assert_eq!((clamped.monitor_x, clamped.monitor_y), (1919, 0));

        // NaN / 0 尺寸报错
        assert!(map_monitor_coords(f64::NAN, 0.0, &primary, None).is_err());
        assert!(map_monitor_coords(10.0, 10.0, &primary, Some((0, 720))).is_err());
    }

    #[test]
    fn test_encode_bgra_image_png_and_jpeg_and_resize() {
        // 构造 64x32 BGRA 图（左红右蓝，校验 BGR→RGB 通道交换正确）
        let (w, h) = (64u32, 32u32);
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                if x < w / 2 {
                    // 纯红：BGRA = (0, 0, 255, 255)
                    bgra.extend_from_slice(&[0, 0, 255, 255]);
                } else {
                    // 纯蓝：BGRA = (255, 0, 0, 255)
                    bgra.extend_from_slice(&[255, 0, 0, 255]);
                }
            }
        }
        let png = encode_bgra_image(&bgra, w, h, "png", 85, None, None).unwrap();
        assert_eq!(png.mime_type, "image/png");
        assert_eq!((png.image_width, png.image_height), (64, 32));
        assert!(png.bytes.starts_with(&[0x89, b'P', b'N', b'G']));
        // 解码回验证实 BGRA→RGB 无红蓝反转！
        let decoded = image::load_from_memory(&png.bytes).unwrap().to_rgb8();
        assert_eq!(decoded.get_pixel(4, 4).0, [255, 0, 0], "left pixel must be red");
        assert_eq!(decoded.get_pixel(60, 4).0, [0, 0, 255], "right pixel must be blue");

        let jpg = encode_bgra_image(&bgra, w, h, "jpeg", 80, Some(32), None).unwrap();
        assert_eq!(jpg.mime_type, "image/jpeg");
        assert_eq!((jpg.image_width, jpg.image_height), (32, 16));
        assert!(jpg.bytes.starts_with(&[0xFF, 0xD8]));

        assert!(encode_bgra_image(&bgra, w, h, "gif", 80, None, None).is_err());
    }

    #[test]
    fn test_parse_key_combo_and_build_events() {
        assert_eq!(
            parse_key_combo("Ctrl+C").unwrap(),
            vec!["ControlLeft", "KeyC"]
        );
        assert_eq!(
            parse_key_combo("Alt+Tab").unwrap(),
            vec!["AltLeft", "Tab"]
        );
        assert_eq!(
            parse_key_combo("Win+R").unwrap(),
            vec!["MetaLeft", "KeyR"]
        );
        assert_eq!(
            parse_key_combo("Ctrl+Shift+Esc").unwrap(),
            vec!["ControlLeft", "ShiftLeft", "Escape"]
        );
        assert_eq!(
            parse_key_combo("Ctrl++").unwrap(),
            vec!["ControlLeft", "Equal"]
        );
        assert_eq!(parse_key_combo("F5").unwrap(), vec!["F5"]);
        assert_eq!(parse_key_combo("ArrowDown").unwrap(), vec!["ArrowDown"]);
        assert!(parse_key_combo("").is_err());
        assert!(parse_key_combo("Ctrl+NotARealKey").is_err());
        assert!(parse_key_combo("a+b+c+d+e+f+g").is_err());

        // tap 必须按顺序按下、逆序释放修饰键
        let evs = build_key_events(&["ControlLeft".into(), "KeyC".into()], "tap", 1).unwrap();
        let key_order: Vec<InputEvent> = evs
            .into_iter()
            .filter(|e| !matches!(e, InputEvent::Sleep { .. }))
            .collect();
        assert_eq!(
            key_order,
            vec![
                InputEvent::KeyDown { code: "ControlLeft".into() },
                InputEvent::KeyDown { code: "KeyC".into() },
                InputEvent::KeyUp { code: "KeyC".into() },
                InputEvent::KeyUp { code: "ControlLeft".into() },
            ]
        );
    }

    #[test]
    fn test_build_mouse_events_drag_and_scroll_and_double_click() {
        let s = MappedPoint {
            monitor_x: 0,
            monitor_y: 0,
            desktop_x: 100,
            desktop_y: 100,
        };
        let e = MappedPoint {
            monitor_x: 200,
            monitor_y: 100,
            desktop_x: 300,
            desktop_y: 200,
        };
        let drag = build_mouse_events("drag", Some(s), Some(e), 0, 0, 0, 4).unwrap();
        let moves: Vec<(i32, i32)> = drag
            .iter()
            .filter_map(|ev| match ev {
                InputEvent::MouseMove { x, y } => Some((*x, *y)),
                _ => None,
            })
            .collect();
        assert_eq!(moves.first(), Some(&(100, 100)));
        assert_eq!(moves.last(), Some(&(300, 200)));
        assert_eq!(moves.len(), 5, "start + 4 interpolated steps");
        assert!(drag.iter().any(|ev| matches!(ev, InputEvent::MouseDown { button: 0 })));
        assert!(drag.iter().any(|ev| matches!(ev, InputEvent::MouseUp { button: 0 })));

        // scroll 零增量报错，超大增量夹紧
        assert!(build_mouse_events("scroll", None, None, 0, 0, 0, 1).is_err());
        let sc = build_mouse_events("scroll", None, None, 0, 0, 999, 1).unwrap();
        assert_eq!(sc, vec![InputEvent::Scroll { dx: 0, dy: 32 }]);

        // right_click 忽略传入按钮，强制右键 (2)
        let rc = build_mouse_events("right_click", Some(s), None, 0, 0, 0, 1).unwrap();
        assert!(rc.iter().any(|ev| matches!(ev, InputEvent::MouseDown { button: 2 })));
        assert!(rc.iter().any(|ev| matches!(ev, InputEvent::MouseUp { button: 2 })));
    }

    #[test]
    fn test_resolve_type_method_auto_rules() {
        assert_eq!(resolve_type_method("auto", "你好世界", true).unwrap(), "unicode");
        assert_eq!(
            resolve_type_method("auto", &"中".repeat(300), true).unwrap(),
            "clipboard"
        );
        assert_eq!(resolve_type_method("clipboard", "hi", true).unwrap(), "clipboard");
        assert_eq!(resolve_type_method("unicode", "你好", false).unwrap(), "unicode");
        assert_eq!(resolve_type_method("auto", "你好", false).unwrap(), "clipboard");
        assert_eq!(resolve_type_method("auto", "hello", false).unwrap(), "unicode");
        assert!(resolve_type_method("invalid", "hi", true).is_err());
    }

    #[tokio::test]
    async fn test_desktop_manager_mcp_disabled_returns_clear_error() {
        let mut cfg = super::super::DesktopConfig::default();
        cfg.capture = "none".to_string();
        let dm = DesktopManager::new(cfg);
        let resp = dm.handle_mcp_desktop(&json!({"op": "monitors"})).await;
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["code"], "DESKTOP_DISABLED");
    }

    #[tokio::test]
    async fn test_desktop_manager_mcp_key_and_type_via_sink() {
        let dm = DesktopManager::new(super::super::DesktopConfig::default());
        let seen: Arc<Mutex<Vec<InputEvent>>> = Default::default();
        let seen2 = seen.clone();
        dm.set_input_sink(Arc::new(move |ev| {
            seen2.lock().unwrap().push(ev);
        }));

        let kr = dm
            .handle_mcp_desktop(&json!({"op": "key", "keys": "Win+R"}))
            .await;
        assert_eq!(kr["ok"], true, "{kr}");
        assert_eq!(kr["data"]["keys"], json!(["MetaLeft", "KeyR"]));

        let tr = dm
            .handle_mcp_desktop(&json!({
                "op": "type",
                "text": "你好世界 123",
                "method": "unicode",
                "enter": true
            }))
            .await;
        assert_eq!(tr["ok"], true, "{tr}");
        assert_eq!(tr["data"]["method_used"], "unicode");
        assert_eq!(tr["data"]["chars"], 8);
        assert_eq!(tr["data"]["enter"], true);

        let got: Vec<InputEvent> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|e| !matches!(e, InputEvent::Sleep { .. }))
            .cloned()
            .collect();
        assert_eq!(
            got,
            vec![
                InputEvent::KeyDown { code: "MetaLeft".into() },
                InputEvent::KeyDown { code: "KeyR".into() },
                InputEvent::KeyUp { code: "KeyR".into() },
                InputEvent::KeyUp { code: "MetaLeft".into() },
                InputEvent::Text { text: "你好世界 123".into() },
                InputEvent::KeyDown { code: "Enter".into() },
                InputEvent::KeyUp { code: "Enter".into() },
            ]
        );
    }
}
