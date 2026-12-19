//! Desktop input injection — mouse + keyboard events from the browser.
//!
//! The web view captures pointer/keyboard events on the `<video>` element,
//! ships them as `desktop:mouse` / `desktop:key` JSON messages through the
//! relay, and the agent replays them on the real desktop:
//!
//! - Windows: `SendInput` (via enigo's win backend)
//! - Linux X11/XWayland: XTEST (via enigo's x11rb backend)
//! - Wayland native / macOS: not implemented yet (portal / CGEvent later)
//!
//! Injection runs on a dedicated thread with a single serial consumer,
//! mirroring RustDesk's `input_service` QUEUE pattern, so mouse moves and key
//! presses replay in order and never race each other.
//!
//! Queue policy (MYS-2765 #11): **释放事件（MouseUp/KeyUp）与按键、点击、
//! 滚轮一律不得丢弃**——丢一个 KeyUp 远端就永久卡住那个键（按 Ctrl 切走、
//! 远端 Ctrl 一直按着）。可丢的只有连续的 `MouseMove`，而且用"合并到最新
//! 坐标"代替丢弃：发送侧最多只有一个排队中的 move，消费时取最新坐标。
//! 因此队列实际只会被人有速率的事件填充，用无界 channel 是安全的。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

/// One injected input event, already normalized by [`parse_mouse`] /
/// [`parse_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    /// Absolute pointer position in desktop pixels **of the captured
    /// monitor**（原点偏移由 [`apply_origin`] 在入队前加上）。
    MouseMove { x: i32, y: i32 },
    MouseDown { button: u8 },
    MouseUp { button: u8 },
    /// Scroll delta in "clicks" (positive = away from user / up).
    Scroll { dx: i32, dy: i32 },
    KeyDown { code: String },
    KeyUp { code: String },
    /// Unicode 文本直输（Windows 走 `SendInput(KEYEVENTF_UNICODE)`，不受输入法/键位影响；
    /// Linux 走 `enigo.text`）。
    Text { text: String },
    /// 串行注入线程内的有界延时（ms，上限 1000ms），供拖拽插值/双击/快捷键释放节拍使用。
    Sleep { ms: u64 },
}

/// 将虚拟桌面物理像素坐标 `(px, py)` 归一化到 Windows `SendInput`
/// `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` 要求的 `[0, 65535]`。
///
/// 使用像素中心取整 `((rel * 65536 + 32768) / dim).clamp(0, 65535)`：
/// 在 Win32 内核 `(dx * vw) >> 16` 截断口径与 `round(dx * (vw - 1) / 65535)` 口径下，
/// 对任意常见分辨率（1080p/2K/4K/多屏含负原点）与任意 DPI 缩放均实现 **0 像素偏移**。
pub fn windows_virtual_desktop_abs(
    px: i32,
    py: i32,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> Option<(i32, i32)> {
    if vw <= 0 || vh <= 0 {
        return None;
    }
    let rx = (px as i64 - vx as i64).clamp(0, vw as i64 - 1);
    let ry = (py as i64 - vy as i64).clamp(0, vh as i64 - 1);
    let nx = ((rx * 65536 + 32768) / (vw as i64)).clamp(0, 65535) as i32;
    let ny = ((ry * 65536 + 32768) / (vh as i64)).clamp(0, 65535) as i32;
    Some((nx, ny))
}

/// 将标准 `KeyboardEvent.code` 映射为 Windows `(VIRTUAL_KEY, is_extended)`。
/// 独立纯函数，确保在 Linux 单测中也能完整校验快捷键（Ctrl+C/Alt+Tab/Win+R 等）映射。
pub fn win_vk_from_code(code: &str) -> Option<(u16, bool)> {
    Some(match code {
        c if c.len() == 4 && c.starts_with("Key") && c.as_bytes()[3].is_ascii_alphabetic() => {
            (c.as_bytes()[3].to_ascii_uppercase() as u16, false)
        }
        c if c.len() == 6 && c.starts_with("Digit") && c.as_bytes()[5].is_ascii_digit() => {
            (c.as_bytes()[5] as u16, false)
        }
        "Backspace" => (0x08, false),
        "Tab" => (0x09, false),
        "Enter" => (0x0D, false),
        "NumpadEnter" => (0x0D, true),
        "Pause" => (0x13, false),
        "CapsLock" => (0x14, false),
        "Escape" => (0x1B, false),
        "Space" => (0x20, false),
        "PageUp" => (0x21, true),
        "PageDown" => (0x22, true),
        "End" => (0x23, true),
        "Home" => (0x24, true),
        "ArrowLeft" => (0x25, true),
        "ArrowUp" => (0x26, true),
        "ArrowRight" => (0x27, true),
        "ArrowDown" => (0x28, true),
        "PrintScreen" => (0x2C, true),
        "Insert" => (0x2D, true),
        "Delete" => (0x2E, true),
        "MetaLeft" => (0x5B, true),
        "MetaRight" => (0x5C, true),
        "Numpad0" => (0x60, false),
        "Numpad1" => (0x61, false),
        "Numpad2" => (0x62, false),
        "Numpad3" => (0x63, false),
        "Numpad4" => (0x64, false),
        "Numpad5" => (0x65, false),
        "Numpad6" => (0x66, false),
        "Numpad7" => (0x67, false),
        "Numpad8" => (0x68, false),
        "Numpad9" => (0x69, false),
        "NumpadMultiply" => (0x6A, false),
        "NumpadAdd" => (0x6B, false),
        "NumpadSubtract" => (0x6D, false),
        "NumpadDecimal" => (0x6E, false),
        "NumpadDivide" => (0x6F, true),
        "F1" => (0x70, false),
        "F2" => (0x71, false),
        "F3" => (0x72, false),
        "F4" => (0x73, false),
        "F5" => (0x74, false),
        "F6" => (0x75, false),
        "F7" => (0x76, false),
        "F8" => (0x77, false),
        "F9" => (0x78, false),
        "F10" => (0x79, false),
        "F11" => (0x7A, false),
        "F12" => (0x7B, false),
        "ShiftLeft" => (0xA0, false),
        "ShiftRight" => (0xA1, true),
        "ControlLeft" => (0xA2, false),
        "ControlRight" => (0xA3, true),
        "AltLeft" => (0xA4, false),
        "AltRight" => (0xA5, true),
        "Semicolon" => (0xBA, false),
        "Equal" => (0xBB, false),
        "Comma" => (0xBC, false),
        "Minus" => (0xBD, false),
        "Period" => (0xBE, false),
        "Slash" => (0xBF, false),
        "Backquote" => (0xC0, false),
        "BracketLeft" => (0xDB, false),
        "Backslash" => (0xDC, false),
        "BracketRight" => (0xDD, false),
        "Quote" => (0xDE, false),
        _ => return None,
    })
}

impl InputEvent {
    /// 释放类事件（MouseUp/KeyUp）：绝不能因队列拥塞丢弃——丢一个 KeyUp
    /// 远端那个键就永久按住。
    pub fn is_release(&self) -> bool {
        matches!(self, InputEvent::MouseUp { .. } | InputEvent::KeyUp { .. })
    }

    /// 连续鼠标移动：唯一可以合并/丢弃的事件类型。
    pub fn is_move(&self) -> bool {
        matches!(self, InputEvent::MouseMove { .. })
    }
}

/// 单次滚轮事件的最大格数（防客户端异常值把注入线程卡在 `enigo.scroll`
/// 的逐格循环里——enigo 内部按 `0..length.abs()` 逐格发 X button click，
/// 而 `i32::MIN.abs()` 在 debug 下 panic、release 下得到负数）。
pub const SCROLL_MAX_CLICKS: i32 = 32;

/// 把 `Scroll` 的增量夹到 `[-SCROLL_MAX_CLICKS, SCROLL_MAX_CLICKS]`：
/// 既挡住 `i32::MIN` 的 `abs()` 溢出，也把异常大值（一次滚 10 万格会让
/// 注入线程卡几十秒）压成正常的滚轮格数。
pub fn clamp_scroll(dx: i32, dy: i32) -> (i32, i32) {
    fn one(v: i32) -> i32 {
        v.clamp(-SCROLL_MAX_CLICKS, SCROLL_MAX_CLICKS)
    }
    (one(dx), one(dy))
}

/// i64 → i32 饱和转换：browser 发来的坐标越界时钳到 i32 边界，而不是让
/// `as i32` 静默截断成任意（可能为负的）值。
fn clamp_i32(v: i64) -> i32 {
    v.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// 给鼠标移动加上所选显示器的原点偏移（MYS-2765 #10）。
///
/// 浏览器发来的是**采集画面内**的坐标（0..capture_w）；注入必须落在
/// 虚拟桌面坐标系里，非主屏（如 X11 第二块屏 CRTC `+1280+0`、Windows
/// `DISPLAY2`）要把该屏原点加上，否则点击会落到主屏左上角。
/// 非 move 事件原样返回（按钮/滚轮/按键不带坐标）。
pub fn apply_origin(ev: InputEvent, origin: (i32, i32)) -> InputEvent {
    match ev {
        InputEvent::MouseMove { x, y } => InputEvent::MouseMove {
            x: x.saturating_add(origin.0),
            y: y.saturating_add(origin.1),
        },
        other => other,
    }
}

/// Normalize a browser `mousedown`/`mouseup` `button` field (0=left,
/// 1=middle, 2=right) to the platform-agnostic button byte used here.
fn norm_button(b: u8) -> u8 {
    match b {
        1 => 1, // middle
        2 => 2, // right
        _ => 0, // left (and anything unexpected)
    }
}

/// Parse a `desktop:mouse` message payload into an injectable event.
/// `x`/`y` are desktop-pixel coordinates (the web side already scaled them).
pub fn parse_mouse(p: &serde_json::Value) -> Option<InputEvent> {
    let typ = p.get("type")?.as_str()?;
    match typ {
        "move" => Some(InputEvent::MouseMove {
            x: clamp_i32(p.get("x")?.as_i64()?),
            y: clamp_i32(p.get("y")?.as_i64()?),
        }),
        "down" => Some(InputEvent::MouseDown {
            button: norm_button(p.get("button")?.as_u64()? as u8),
        }),
        "up" => Some(InputEvent::MouseUp {
            button: norm_button(p.get("button")?.as_u64()? as u8),
        }),
        "wheel" => {
            // 滚轮增量在**解析**时就夹紧（不只是注入时）：后端是逐格发
            // X button click / WHEEL_DELTA，一次 10 万格能卡死注入线程几十秒，
            // `i32::MIN` 还会让 enigo 内部 `abs()` 溢出（MYS-2765 #11）。
            let (dx, dy) = clamp_scroll(
                clamp_i32(p.get("dx").and_then(|v| v.as_i64()).unwrap_or(0)),
                clamp_i32(p.get("dy")?.as_i64()?),
            );
            Some(InputEvent::Scroll { dx, dy })
        }
        _ => None,
    }
}

/// Parse a `desktop:key` message payload. `code` is a browser `KeyboardEvent.code`
/// value ("KeyA", "ShiftLeft", "ArrowUp", ...) mapped per-platform at injection.
pub fn parse_key(p: &serde_json::Value) -> Option<InputEvent> {
    let code = p.get("code")?.as_str()?.to_string();
    let down = p.get("down")?.as_bool()?;
    if down {
        Some(InputEvent::KeyDown { code })
    } else {
        Some(InputEvent::KeyUp { code })
    }
}

/// Map a browser `KeyboardEvent.code` to an enigo `Key`.
/// 字母/数字用 `Unicode(char)`（enigo 0.6 的 Layout 键以字符表达——
/// X11 侧转 keysym、Windows 侧已改用原生 `win_vk_from_code`）。
#[cfg(any(not(windows), test))]
fn key_from_code(code: &str) -> Option<enigo::Key> {
    use enigo::Key;
    Some(match code {
        // Letters & digits: KeyA..KeyZ / Digit0..Digit9 (browser naming)
        c if (c.len() == 4 && c.starts_with("Key") && c.as_bytes()[3].is_ascii_alphabetic()) => {
            Key::Unicode(c[3..].to_lowercase().chars().next()?)
        }
        c if (c.len() == 6 && c.starts_with("Digit") && c.as_bytes()[5].is_ascii_digit()) => {
            Key::Unicode(c[5..].chars().next()?)
        }
        "Space" => Key::Space,
        "Enter" | "NumpadEnter" => Key::Return,
        "Backspace" => Key::Backspace,
        "Tab" => Key::Tab,
        "Escape" => Key::Escape,
        "Delete" => Key::Delete,
        "Insert" => Key::Insert,
        "Home" => Key::Home,
        "End" => Key::End,
        "PageUp" => Key::PageUp,
        "PageDown" => Key::PageDown,
        "ArrowUp" => Key::UpArrow,
        "ArrowDown" => Key::DownArrow,
        "ArrowLeft" => Key::LeftArrow,
        "ArrowRight" => Key::RightArrow,
        "ShiftLeft" | "ShiftRight" => Key::Shift,
        "ControlLeft" | "ControlRight" => Key::Control,
        "AltLeft" | "AltRight" => Key::Alt,
        "MetaLeft" | "MetaRight" => Key::Meta,
        "CapsLock" => Key::CapsLock,
        "PrintScreen" => Key::PrintScr,
        // ScrollLock 在 enigo 是平台条件变体（win 叫 Scroll），跨平台直接
        // 用 Unicode 符号键会错位 —— 暂不映射（极少用于远程操作）。
        "Pause" => Key::Pause,
        "F1" => Key::F1, "F2" => Key::F2, "F3" => Key::F3, "F4" => Key::F4,
        "F5" => Key::F5, "F6" => Key::F6, "F7" => Key::F7, "F8" => Key::F8,
        "F9" => Key::F9, "F10" => Key::F10, "F11" => Key::F11, "F12" => Key::F12,
        // Punctuation (US layout codes)
        "Backquote" => Key::Unicode('`'),
        "Minus" => Key::Unicode('-'),
        "Equal" => Key::Unicode('='),
        "BracketLeft" => Key::Unicode('['),
        "BracketRight" => Key::Unicode(']'),
        "Backslash" => Key::Unicode('\\'),
        "Semicolon" => Key::Unicode(';'),
        "Quote" => Key::Unicode('\''),
        "Comma" => Key::Unicode(','),
        "Period" => Key::Unicode('.'),
        "Slash" => Key::Unicode('/'),
        "Numpad0" => Key::Unicode('0'), "Numpad1" => Key::Unicode('1'),
        "Numpad2" => Key::Unicode('2'), "Numpad3" => Key::Unicode('3'),
        "Numpad4" => Key::Unicode('4'), "Numpad5" => Key::Unicode('5'),
        "Numpad6" => Key::Unicode('6'), "Numpad7" => Key::Unicode('7'),
        "Numpad8" => Key::Unicode('8'), "Numpad9" => Key::Unicode('9'),
        "NumpadAdd" => Key::Add, "NumpadSubtract" => Key::Subtract,
        "NumpadMultiply" => Key::Multiply, "NumpadDivide" => Key::Divide,
        "NumpadDecimal" => Key::Decimal,
        _ => return None,
    })
}

/// 队列元素：单条异步浏览器事件，或需要原子串行执行并回传结果的 MCP 批次。
enum QueueItem {
    Single(InputEvent),
    Batch(Vec<InputEvent>, mpsc::Sender<Result<(), String>>),
}

/// 短期批处理发送句柄（从 [`InputInjector::batch_sender`] 克隆得到，供异步调用方在释放
/// 互斥锁后移入 `spawn_blocking` 等待结果；执行或超时返回即 drop，不延长 worker 生命周期）。
pub(crate) struct InputBatchSender {
    tx: mpsc::Sender<QueueItem>,
}

impl InputBatchSender {
    pub(crate) fn execute_batch(
        self,
        events: Vec<InputEvent>,
        timeout: std::time::Duration,
    ) -> Result<(), String> {
        execute_batch_on_tx(&self.tx, events, timeout)
    }
}

fn execute_batch_on_tx(
    tx: &mpsc::Sender<QueueItem>,
    events: Vec<InputEvent>,
    timeout: std::time::Duration,
) -> Result<(), String> {
    let (reply_tx, reply_rx) = mpsc::channel();
    tx.send(QueueItem::Batch(events, reply_tx))
        .map_err(|_| "desktop input backend unavailable (worker exited)".to_string())?;
    reply_rx
        .recv_timeout(timeout)
        .map_err(|_| "desktop input execution timed out".to_string())?
}

/// The serial injection worker handle. The platform backend (enigo / Win32) is
/// `!Send` on some platforms, so it only ever lives on the injection thread.
pub struct InputInjector {
    /// 事件通道。常规生命周期由本结构体持有发送端（drop 掉它即通知 worker 排空退出）；
    /// MCP 批处理仅在执行窗口内经 [`Self::batch_sender`] 短期克隆发送端，返回即 drop。
    tx: mpsc::Sender<QueueItem>,
    shared: Arc<QueueShared>,
}

impl InputInjector {
    /// Spawn the injection thread. Returns immediately; the platform backend is
    /// created lazily on the thread and failures surface as log lines (the
    /// stream keeps playing — losing input injection must not kill video).
    pub fn start() -> Self {
        let (inj, shared) = Self::with_queue();
        std::thread::Builder::new()
            .name("desktop-input".into())
            .spawn(move || {
                #[cfg(windows)]
                let backend: Result<Box<dyn InjectBackend>, String> = {
                    crate::agent::desktop::capture::enable_dpi_awareness();
                    Ok(Box::new(win_input::WinSendInputBackend))
                };
                #[cfg(not(windows))]
                let backend = enigo::Enigo::new(&enigo::Settings::default())
                    .map(|e| Box::new(EnigoBackend { enigo: e }) as Box<dyn InjectBackend>)
                    .map_err(|e| format!("desktop input backend unavailable: {e}"));
                drive_worker(backend, &shared);
            })
            .expect("spawn desktop-input thread");
        inj
    }

    /// 建队列 + 返回可发送的句柄（线程由 [`Self::start`] 或测试自行驱动）。
    fn with_queue() -> (Self, Arc<QueueShared>) {
        let (tx, rx) = mpsc::channel::<QueueItem>();
        let shared = Arc::new(QueueShared {
            rx: Mutex::new(Some(rx)),
            closed: AtomicBool::new(false),
        });
        (
            Self {
                tx,
                shared: shared.clone(),
            },
            shared,
        )
    }

    /// Queue one event.
    ///
    /// 所有事件都**按序入队、一个都不丢**（MYS-2765 #11——丢一个 KeyUp 远端
    /// 那个键就永久按住）。连续的鼠标移动在**消费侧**合并（见
    /// [`QueueShared::next`]）：发送侧不做任何重排，按下/抬起/滚轮的相对顺序
    /// 因此天然保持（拖拽不会被压成点击）。
    pub fn send(&self, ev: InputEvent) {
        if self.tx.send(QueueItem::Single(ev.clone())).is_err() {
            // 只有 worker 已退出才会走到这里（无界 channel 不会满）。释放
            // 事件丢了最致命（远端按键卡住），单独 warn 便于日志定位。
            if ev.is_release() {
                tracing::warn!("desktop input worker gone — release event {ev:?} was NOT injected");
            } else {
                tracing::debug!("desktop input worker gone — event dropped");
            }
        }
    }

    /// 克隆一个短期批处理发送句柄，供异步调用方在释放互斥锁后移入 `spawn_blocking`。
    pub(crate) fn batch_sender(&self) -> InputBatchSender {
        InputBatchSender {
            tx: self.tx.clone(),
        }
    }

    /// 原子串行执行一批输入事件并同步等待完成结果（MCP Computer Use 专用）。
    ///
    /// - 整批事件在注入线程内连续执行，不会被并发浏览器鼠标移动插队；
    /// - 若中间某步失败，仍会继续执行该批后续所有释放事件（KeyUp/MouseUp），
    ///   绝不遗留卡键/卡鼠标按键；
    /// - 返回首条失败错误（如 Windows UIPI 拦截）或 `Ok(())`。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn execute_batch(
        &self,
        events: Vec<InputEvent>,
        timeout: std::time::Duration,
    ) -> Result<(), String> {
        execute_batch_on_tx(&self.tx, events, timeout)
    }

    /// 注入线程是否还在跑。worker 退出（或后端创建失败）后为 false，调用方
    /// 据此重建 injector 而不是把后续输入交给一个死线程。
    pub fn is_alive(&self) -> bool {
        !self.shared.closed.load(Ordering::SeqCst)
    }
}

/// 队列的消费侧状态（发送侧只持有 [`InputInjector::tx`]）。
struct QueueShared {
    /// worker 端接收器（只被取出一次）。
    rx: Mutex<Option<mpsc::Receiver<QueueItem>>>,
    /// worker 已退出（后端不可用 / 线程结束）。
    closed: AtomicBool,
}

impl QueueShared {
    /// 取下一条要注入的项（`None` = 队列关闭，worker 退出）。
    ///
    /// 连续的 `Single(MouseMove)` 合并为最新坐标；任何非 move 单条事件或
    /// `Batch` 都是屏障，绝不越过它们重排。
    fn next(
        &self,
        rx: &mpsc::Receiver<QueueItem>,
        lookahead: &mut Option<QueueItem>,
    ) -> Option<QueueItem> {
        // 先取一件：既可能是上一拍留下的屏障事件，也可能是新到达的事件。
        let first = match lookahead.take() {
            Some(item) => item,
            None => rx.recv().ok()?,
        };
        let mut latest = match first {
            QueueItem::Single(ev) if ev.is_move() => ev,
            other => return Some(other),
        };
        // 连续的 move：只留最新坐标，直到撞上非 move（屏障）或队列暂时空。
        loop {
            match rx.try_recv() {
                Ok(QueueItem::Single(ev)) if ev.is_move() => latest = ev,
                Ok(other) => {
                    // 屏障：留到下一拍处理，绝不越过它。
                    *lookahead = Some(other);
                    return Some(QueueItem::Single(latest));
                }
                // 队列暂时空（或已关闭）：这段连续 move 到此为止。
                Err(_) => return Some(QueueItem::Single(latest)),
            }
        }
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

/// 注入后端抽象：真实实现是 Windows 原生 SendInput 或非 Windows enigo
/// （`!Send`，只能在注入线程里活着）；单测用记录型实现验证投递行为。
trait InjectBackend {
    fn inject(&mut self, ev: &InputEvent) -> Result<(), String>;
}

/// enigo 后端（Linux X11 XTEST / macOS）。
#[cfg(not(windows))]
struct EnigoBackend {
    enigo: enigo::Enigo,
}

#[cfg(not(windows))]
impl InjectBackend for EnigoBackend {
    fn inject(&mut self, ev: &InputEvent) -> Result<(), String> {
        use enigo::{Axis, Coordinate, Direction, Keyboard, Mouse};
        let r: Result<(), Box<dyn std::error::Error>> = (|| {
            match ev {
                InputEvent::MouseMove { x, y } => {
                    self.enigo.move_mouse(*x, *y, Coordinate::Abs)?
                }
                InputEvent::MouseDown { button } => {
                    self.enigo.button(btn(*button).ok_or("button")?, Direction::Press)?
                }
                InputEvent::MouseUp { button } => {
                    self.enigo.button(btn(*button).ok_or("button")?, Direction::Release)?
                }
                InputEvent::Scroll { dx, dy } => {
                    let (dx, dy) = clamp_scroll(*dx, *dy);
                    if dy != 0 {
                        self.enigo.scroll(dy, Axis::Vertical)?;
                    }
                    if dx != 0 {
                        self.enigo.scroll(dx, Axis::Horizontal)?;
                    }
                }
                InputEvent::KeyDown { code } => {
                    let k = key_from_code(code).ok_or_else(|| format!("unknown key code: {code}"))?;
                    self.enigo.key(k, Direction::Press)?;
                }
                InputEvent::KeyUp { code } => {
                    let k = key_from_code(code).ok_or_else(|| format!("unknown key code: {code}"))?;
                    self.enigo.key(k, Direction::Release)?;
                }
                InputEvent::Text { text } => {
                    self.enigo.text(text)?;
                }
                InputEvent::Sleep { ms } => {
                    std::thread::sleep(std::time::Duration::from_millis((*ms).min(1000)));
                }
            }
            Ok(())
        })();
        r.map_err(|e| e.to_string())
    }
}

/// Windows 原生 `SendInput` 后端（MYS-3622）：
/// - 鼠标绝对移动使用 `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` + 虚拟桌面物理尺寸
///   （修复 enigo 0.6 仅用主屏 `SM_CXSCREEN` 且缺 `VIRTUALDESK` 导致的高 DPI / 多屏偏移）；
/// - 键盘快捷键直接发 `VIRTUAL_KEY` + `MapVirtualKeyW` + `KEYEVENTF_EXTENDEDKEY`
///   （规避 enigo `VkKeyScanExW` shift 位未掩码的问题）；
/// - Unicode 文本直接发 `KEYEVENTF_UNICODE`（修复 enigo 对 `\n`/`\t` 双重发送与代理对抬起 bug）。
#[cfg(windows)]
mod win_input {
    use super::{clamp_scroll, win_vk_from_code, windows_virtual_desktop_abs, InjectBackend, InputEvent};
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
        MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
        MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WHEEL_DELTA,
    };

    pub(super) struct WinSendInputBackend;

    fn send_inputs(inputs: &[INPUT]) -> Result<(), String> {
        if inputs.is_empty() {
            return Ok(());
        }
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        if sent as usize == inputs.len() {
            Ok(())
        } else {
            let err = unsafe { GetLastError() };
            Err(format!(
                "SendInput injected {sent}/{} events (blocked by UIPI / elevated window or secure desktop, err={err})",
                inputs.len()
            ))
        }
    }

    fn mouse_input(flags: u32, mouse_data: i32, dx: i32, dy: i32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data as u32,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn key_input(flags: u32, vk: u16, scan: u16) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn send_vk(vk: u16, extended: bool, up: bool) -> Result<(), String> {
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
        let mut flags = 0u32;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if up {
            flags |= KEYEVENTF_KEYUP;
        }
        send_inputs(&[key_input(flags, vk, scan)])
    }

    fn send_unicode_text(text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        let mut batch: Vec<INPUT> = Vec::with_capacity(64);
        let mut buf = [0u16; 2];
        for ch in text.chars() {
            match ch {
                '\0' => return Err("text contains NUL byte".to_string()),
                '\r' => continue,
                '\n' => {
                    let scan = unsafe { MapVirtualKeyW(0x0D, MAPVK_VK_TO_VSC) } as u16;
                    batch.push(key_input(0, 0x0D, scan));
                    batch.push(key_input(KEYEVENTF_KEYUP, 0x0D, scan));
                }
                '\t' => {
                    let scan = unsafe { MapVirtualKeyW(0x09, MAPVK_VK_TO_VSC) } as u16;
                    batch.push(key_input(0, 0x09, scan));
                    batch.push(key_input(KEYEVENTF_KEYUP, 0x09, scan));
                }
                c => {
                    for &unit in c.encode_utf16(&mut buf).iter() {
                        batch.push(key_input(KEYEVENTF_UNICODE, 0, unit));
                        batch.push(key_input(KEYEVENTF_UNICODE | KEYEVENTF_KEYUP, 0, unit));
                    }
                }
            }
            if batch.len() >= 64 {
                send_inputs(&batch)?;
                batch.clear();
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
        if !batch.is_empty() {
            send_inputs(&batch)?;
        }
        Ok(())
    }

    impl InjectBackend for WinSendInputBackend {
        fn inject(&mut self, ev: &InputEvent) -> Result<(), String> {
            match ev {
                InputEvent::MouseMove { x, y } => {
                    crate::agent::desktop::capture::enable_dpi_awareness();
                    let (vx, vy, vw, vh) = unsafe {
                        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
                        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
                        if vw > 0 && vh > 0 {
                            (vx, vy, vw, vh)
                        } else {
                            (0, 0, GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
                        }
                    };
                    let (nx, ny) = windows_virtual_desktop_abs(*x, *y, vx, vy, vw, vh)
                        .ok_or_else(|| format!("invalid virtual desktop metrics ({vw}x{vh})"))?;
                    let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
                    send_inputs(&[mouse_input(flags, 0, nx, ny)])
                }
                InputEvent::MouseDown { button } => {
                    let flag = match *button {
                        0 => MOUSEEVENTF_LEFTDOWN,
                        1 => MOUSEEVENTF_MIDDLEDOWN,
                        2 => MOUSEEVENTF_RIGHTDOWN,
                        b => return Err(format!("invalid mouse button: {b}")),
                    };
                    send_inputs(&[mouse_input(flag, 0, 0, 0)])
                }
                InputEvent::MouseUp { button } => {
                    let flag = match *button {
                        0 => MOUSEEVENTF_LEFTUP,
                        1 => MOUSEEVENTF_MIDDLEUP,
                        2 => MOUSEEVENTF_RIGHTUP,
                        b => return Err(format!("invalid mouse button: {b}")),
                    };
                    send_inputs(&[mouse_input(flag, 0, 0, 0)])
                }
                InputEvent::Scroll { dx, dy } => {
                    let (dx, dy) = clamp_scroll(*dx, *dy);
                    let mut inputs = Vec::with_capacity(2);
                    if dy != 0 {
                        inputs.push(mouse_input(
                            MOUSEEVENTF_WHEEL,
                            -dy * (WHEEL_DELTA as i32),
                            0,
                            0,
                        ));
                    }
                    if dx != 0 {
                        inputs.push(mouse_input(
                            MOUSEEVENTF_HWHEEL,
                            dx * (WHEEL_DELTA as i32),
                            0,
                            0,
                        ));
                    }
                    send_inputs(&inputs)
                }
                InputEvent::KeyDown { code } => {
                    let (vk, ext) = win_vk_from_code(code)
                        .ok_or_else(|| format!("unknown Windows key code: {code}"))?;
                    send_vk(vk, ext, false)
                }
                InputEvent::KeyUp { code } => {
                    let (vk, ext) = win_vk_from_code(code)
                        .ok_or_else(|| format!("unknown Windows key code: {code}"))?;
                    send_vk(vk, ext, true)
                }
                InputEvent::Text { text } => send_unicode_text(text),
                InputEvent::Sleep { ms } => {
                    std::thread::sleep(std::time::Duration::from_millis((*ms).min(1000)));
                    Ok(())
                }
            }
        }
    }
}

/// 注入线程主体：逐事件/批次注入，**单事件失败/panic 互相隔离**——一次注入错误
/// 不能吞掉后续事件（尤其 KeyUp），否则远端照样会卡键。
fn drive_worker(backend: Result<Box<dyn InjectBackend>, String>, shared: &QueueShared) {
    let mut backend = match backend {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("{e}");
            // 后端不可用：标记关闭，让 `is_alive()` 为假，调用方可重建。
            // 顺便排空已入队的 Batch，避免调用方一直等到超时。
            if let Some(rx) = shared.rx.lock().unwrap().take() {
                while let Ok(item) = rx.try_recv() {
                    if let QueueItem::Batch(_, reply) = item {
                        let _ = reply.send(Err(e.clone()));
                    }
                }
            }
            shared.mark_closed();
            return;
        }
    };
    let rx = match shared.rx.lock().unwrap().take() {
        Some(rx) => rx,
        None => return,
    };
    let mut lookahead = None;
    while let Some(item) = shared.next(&rx, &mut lookahead) {
        match item {
            QueueItem::Single(ev) => {
                let r =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| backend.inject(&ev)));
                match r {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::debug!("input inject failed: {e}"),
                    Err(_) => {
                        tracing::warn!("input inject panicked (event skipped, worker continues)")
                    }
                }
            }
            QueueItem::Batch(events, reply) => {
                let mut first_err: Option<String> = None;
                for ev in &events {
                    // 一旦批次中途出错，跳过剩余按下/移动/延时，但仍执行所有释放事件，
                    // 防止远端按键或鼠标按钮被永久按住。
                    if first_err.is_some() && !ev.is_release() {
                        continue;
                    }
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        backend.inject(ev)
                    }));
                    match r {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                        Err(_) => {
                            if first_err.is_none() {
                                first_err = Some("input inject panicked".to_string());
                            }
                        }
                    }
                }
                let _ = reply.send(match first_err {
                    None => Ok(()),
                    Some(e) => Err(e),
                });
            }
        }
    }
    shared.mark_closed();
}

#[cfg(not(windows))]
fn btn(b: u8) -> Option<enigo::Button> {
    match b {
        0 => Some(enigo::Button::Left),
        1 => Some(enigo::Button::Middle),
        2 => Some(enigo::Button::Right),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_parse_mouse_events() {
        assert!(matches!(
            parse_mouse(&json!({"type":"move","x":100,"y":200})),
            Some(InputEvent::MouseMove { x: 100, y: 200 })
        ));
        assert!(matches!(
            parse_mouse(&json!({"type":"down","button":2})),
            Some(InputEvent::MouseDown { button: 2 })
        ));
        // 浏览器 middle=1 right=2 须归一化保留
        assert!(matches!(
            parse_mouse(&json!({"type":"down","button":1})),
            Some(InputEvent::MouseDown { button: 1 })
        ));
        assert!(matches!(
            parse_mouse(&json!({"type":"wheel","dx":0,"dy":-3})),
            Some(InputEvent::Scroll { dx: 0, dy: -3 })
        ));
        assert!(parse_mouse(&json!({"type":"bogus"})).is_none());
        assert!(parse_mouse(&json!({"type":"move","x":"NaN"})).is_none());
    }

    /// #11 滚轮增量必须夹紧：`i32::MIN` 会让 enigo 内部 `abs()` 溢出，
    /// 异常大值会让逐格循环卡死注入线程。
    #[test]
    fn test_scroll_is_clamped() {
        assert_eq!(clamp_scroll(0, 3), (0, 3), "正常增量不改");
        assert_eq!(clamp_scroll(-3, 5), (-3, 5));
        assert_eq!(
            clamp_scroll(i32::MIN, i32::MAX),
            (-SCROLL_MAX_CLICKS, SCROLL_MAX_CLICKS),
            "极值必须夹紧（abs() 溢出隐患）"
        );
        assert_eq!(clamp_scroll(1_000_000, -1_000_000), (SCROLL_MAX_CLICKS, -SCROLL_MAX_CLICKS));
        // parse 路径同样夹紧（浏览器可以发任意大数）。
        match parse_mouse(&json!({"type":"wheel","dy":9_000_000_000i64})) {
            Some(InputEvent::Scroll { dy, .. }) => {
                assert_eq!(dy, SCROLL_MAX_CLICKS, "超大滚轮增量必须夹到上限")
            }
            other => panic!("expected scroll, got {other:?}"),
        }
        // 坐标同样不得因 `as i32` 静默回绕。
        match parse_mouse(&json!({"type":"move","x":i64::MAX,"y":i64::MIN})) {
            Some(InputEvent::MouseMove { x, y }) => {
                assert_eq!((x, y), (i32::MAX, i32::MIN));
            }
            other => panic!("expected move, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_key_events() {
        assert!(matches!(
            parse_key(&json!({"code":"KeyA","down":true})),
            Some(InputEvent::KeyDown { code }) if code == "KeyA"
        ));
        assert!(matches!(
            parse_key(&json!({"code":"Enter","down":false})),
            Some(InputEvent::KeyUp { code }) if code == "Enter"
        ));
        assert!(parse_key(&json!({"code":"KeyA"})).is_none()); // 缺 down
        assert!(parse_key(&json!({"down":true})).is_none()); // 缺 code
    }

    #[test]
    fn test_key_map_covers_common_codes() {
        for code in [
            "KeyA", "KeyZ", "Digit0", "Digit9", "Space", "Enter", "Backspace",
            "Tab", "Escape", "Delete", "ArrowUp", "ArrowLeft", "ShiftLeft",
            "ControlRight", "AltLeft", "MetaLeft", "F1", "F12", "Comma", "Slash",
            "Numpad5", "NumpadEnter",
        ] {
            assert!(key_from_code(code).is_some(), "{code} must map");
        }
        assert!(key_from_code("NotAKey").is_none());
    }

    /// 记录型后端：把收到的每个事件存起来，供断言"哪些事件真的被投递"。
    #[derive(Default)]
    struct RecordingBackend {
        seen: Arc<Mutex<Vec<InputEvent>>>,
    }

    impl InjectBackend for RecordingBackend {
        fn inject(&mut self, ev: &InputEvent) -> Result<(), String> {
            self.seen.lock().unwrap().push(ev.clone());
            Ok(())
        }
    }

    /// 在测试线程里同步驱动注入（避开真实 enigo 后端）。发送端已 drop 时
    /// `drive_worker` 处理完队列即返回。
    fn drain_sync(queue: &Arc<QueueShared>, backend: Box<dyn InjectBackend>) {
        drive_worker(Ok(backend), queue);
    }

    /// 在独立线程里驱动注入，`open_gate` 之前不开始消费——模拟"注入线程落后，
    /// 浏览器已经把一串事件排进队列"（正是需要合并 move 的场景）。
    ///
    /// 后端在**线程内**构造（`InjectBackend` 不要求 `Send`，与
    /// `InputInjector::start` 里 enigo 只在注入线程创建一致）。
    fn spawn_gated_worker<F>(
        queue: Arc<QueueShared>,
        make_backend: F,
    ) -> (
        Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        std::thread::JoinHandle<()>,
    )
    where
        F: FnOnce() -> Box<dyn InjectBackend> + Send + 'static,
    {
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let g2 = gate.clone();
        let handle = std::thread::spawn(move || {
            let backend = make_backend();
            {
                let (lock, cv) = &*g2;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cv.wait(released).unwrap();
                }
            }
            drive_worker(Ok(backend), &queue);
        });
        (gate, handle)
    }

    fn open_gate(gate: &Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>) {
        let (lock, cv) = &**gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }

    /// **MYS-2765 #11 review 退回项**：只合并**连续的** move，任何非 move 都是
    /// 屏障——`move(A) → down → move(B) → up` 必须注入成
    /// `move(A), down, move(B), up`，不能变成 `move(B), down, up`（那是在 B 点
    /// 单击而不是从 A 拖到 B，框选/拖窗口/拖文件全部坏掉）。
    ///
    /// worker 先被 gate 挡住不消费，此时浏览器把整串事件排进队列——这正是
    /// 旧实现（发送侧共享槽 + 单信号）出错的条件：信号未消费时后续 move 只
    /// 覆盖槽，`move(1,1)` 会被 `move(9,9)` 顶掉，且 down 被排到 move 之前。
    /// 修复前这条断言得到 `[move(9,9), down, up]`，必然失败。
    #[test]
    fn test_move_coalescing_preserves_order_around_buttons() {
        let (inj, queue) = InputInjector::with_queue();
        let seen: Arc<Mutex<Vec<InputEvent>>> = Default::default();
        let seen2 = seen.clone();
        let (gate, handle) =
            spawn_gated_worker(queue, move || Box::new(RecordingBackend { seen: seen2 }));

        inj.send(InputEvent::MouseMove { x: 1, y: 1 });
        inj.send(InputEvent::MouseDown { button: 0 });
        inj.send(InputEvent::MouseMove { x: 5, y: 5 });
        inj.send(InputEvent::MouseMove { x: 9, y: 9 });
        inj.send(InputEvent::MouseUp { button: 0 });
        drop(inj); // 关队列：worker 排空后退出
        open_gate(&gate);
        handle.join().unwrap();

        let got = seen.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![
                InputEvent::MouseMove { x: 1, y: 1 },
                InputEvent::MouseDown { button: 0 },
                InputEvent::MouseMove { x: 9, y: 9 },
                InputEvent::MouseUp { button: 0 },
            ],
            "move 只能与相邻的连续 move 合并，不得越过 down/up 屏障: {got:?}"
        );
    }

    /// 连按/连拖中段的多段 move 各自独立合并：`move,down,move,move,up,move,move`
    /// → `move,down,move,up,move`。
    #[test]
    fn test_move_coalescing_multiple_segments() {
        let (inj, queue) = InputInjector::with_queue();
        let seen: Arc<Mutex<Vec<InputEvent>>> = Default::default();
        let seen2 = seen.clone();
        let (gate, handle) =
            spawn_gated_worker(queue, move || Box::new(RecordingBackend { seen: seen2 }));
        for ev in [
            InputEvent::MouseMove { x: 1, y: 1 },
            InputEvent::MouseDown { button: 0 },
            InputEvent::MouseMove { x: 2, y: 2 },
            InputEvent::MouseMove { x: 3, y: 3 },
            InputEvent::MouseUp { button: 0 },
            InputEvent::MouseMove { x: 8, y: 8 },
            InputEvent::MouseMove { x: 9, y: 9 },
        ] {
            inj.send(ev);
        }
        drop(inj);
        open_gate(&gate);
        handle.join().unwrap();
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                InputEvent::MouseMove { x: 1, y: 1 },
                InputEvent::MouseDown { button: 0 },
                InputEvent::MouseMove { x: 3, y: 3 },
                InputEvent::MouseUp { button: 0 },
                InputEvent::MouseMove { x: 9, y: 9 },
            ]
        );
    }

    /// 队列里塞爆大量鼠标移动，随后的 KeyUp/MouseUp 仍然必须被投递
    /// （MYS-2765 #11：旧实现队满 `try_send` 丢**新**事件，释放事件会被丢，
    /// 远端按键/鼠标卡住）。
    ///
    /// 合并只发生在**连续的** move 之间（见
    /// [`test_move_coalescing_preserves_order_around_buttons`]），所以这里
    /// 10k 次连续 move 会塌成 1 条，其后的离散事件顺序不变。
    #[test]
    fn test_release_events_survive_backlog() {
        let (inj, queue) = InputInjector::with_queue();
        let seen: Arc<Mutex<Vec<InputEvent>>> = Default::default();
        // 先灌 10k 次移动：无界队列不丢，消费侧把这段连续 move 合并成 1 条。
        for i in 0..10_000 {
            inj.send(InputEvent::MouseMove { x: i, y: i });
        }
        inj.send(InputEvent::KeyDown { code: "ControlLeft".into() });
        inj.send(InputEvent::KeyUp { code: "ControlLeft".into() });
        inj.send(InputEvent::MouseUp { button: 0 });
        // 关掉发送端让 worker 在处理完后退出。
        drop(inj);
        drain_sync(&queue, Box::new(RecordingBackend { seen: seen.clone() }));

        let got = seen.lock().unwrap().clone();
        // 连续移动合并成一条（最新坐标），释放事件一个不少且保持顺序。
        assert_eq!(
            got,
            vec![
                InputEvent::MouseMove { x: 9_999, y: 9_999 },
                InputEvent::KeyDown { code: "ControlLeft".into() },
                InputEvent::KeyUp { code: "ControlLeft".into() },
                InputEvent::MouseUp { button: 0 },
            ],
            "连续 move 合并为最新一条；KeyDown/KeyUp/MouseUp 一个不丢且保序: {got:?}"
        );
    }

    /// 单事件错误/panic 隔离：后端对某个事件 panic 后，后续（尤其 KeyUp）
    /// 仍要被投递。
    #[test]
    fn test_worker_survives_panicking_event() {
        struct Flaky {
            seen: Arc<Mutex<Vec<InputEvent>>>,
        }
        impl InjectBackend for Flaky {
            fn inject(&mut self, ev: &InputEvent) -> Result<(), String> {
                if matches!(ev, InputEvent::MouseDown { .. }) {
                    panic!("backend exploded on mousedown");
                }
                if matches!(ev, InputEvent::Scroll { .. }) {
                    return Err("scroll rejected".into());
                }
                self.seen.lock().unwrap().push(ev.clone());
                Ok(())
            }
        }
        let (inj, queue) = InputInjector::with_queue();
        let seen: Arc<Mutex<Vec<InputEvent>>> = Default::default();
        inj.send(InputEvent::MouseDown { button: 0 });
        inj.send(InputEvent::Scroll { dx: 0, dy: 3 });
        inj.send(InputEvent::KeyDown { code: "KeyA".into() });
        inj.send(InputEvent::KeyUp { code: "KeyA".into() });
        drop(inj);
        drain_sync(
            &queue,
            Box::new(Flaky { seen: seen.clone() }),
        );
        let got = seen.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![
                InputEvent::KeyDown { code: "KeyA".into() },
                InputEvent::KeyUp { code: "KeyA".into() },
            ],
            "panic/错误事件被跳过，后续事件必须继续投递: {got:?}"
        );
    }

    /// worker 退出后发送侧能观察到（调用方可据此重建 injector）。
    #[test]
    fn test_injector_detects_dead_worker() {
        let (inj, queue) = InputInjector::with_queue();
        assert!(inj.is_alive());
        // 模拟后端不可用：worker 立即退出并标记关闭。
        drive_worker(Err("no backend".into()), &queue);
        assert!(!inj.is_alive(), "worker 退出后必须能检测到（重建 injector）");
        // 再发事件不得 panic（静默丢弃）。
        inj.send(InputEvent::KeyUp { code: "KeyA".into() });
    }

    /// 真实 enigo 后端的存活路径：不 panic、能接受大量事件。
    #[test]
    fn test_injector_start_accepts_burst() {
        let inj = InputInjector::start();
        for _ in 0..1000 {
            inj.send(InputEvent::MouseMove { x: 1, y: 1 });
        }
        inj.send(InputEvent::KeyUp { code: "KeyA".into() });
    }

    /// 穷举验证 Windows 虚拟桌面归一化公式在单屏（1920x1080/1536x864/3840x2160）
    /// 与多屏负原点（-1920..1920）下的逐像素零偏移。
    #[test]
    fn test_windows_virtual_desktop_abs_zero_offset_exhaustive() {
        for (vx, vy, vw, vh) in [
            (0, 0, 1920, 1080),
            (0, 0, 1536, 864),
            (0, 0, 2560, 1440),
            (0, 0, 3840, 2160),
            (-1920, 0, 3840, 1080),
            (0, -1080, 1920, 2160),
        ] {
            for px in vx..(vx + vw) {
                let (nx, _) = windows_virtual_desktop_abs(px, vy, vx, vy, vw, vh).unwrap();
                let back_shift = vx + ((nx as i64 * vw as i64) >> 16) as i32;
                let back_round =
                    vx + ((nx as f64) * ((vw - 1) as f64) / 65535.0).round() as i32;
                assert_eq!(back_shift, px, "shift mismatch at px={px} for vw={vw}");
                assert_eq!(back_round, px, "round mismatch at px={px} for vw={vw}");
            }
            for py in vy..(vy + vh) {
                let (_, ny) = windows_virtual_desktop_abs(vx, py, vx, vy, vw, vh).unwrap();
                let back_shift = vy + ((ny as i64 * vh as i64) >> 16) as i32;
                let back_round =
                    vy + ((ny as f64) * ((vh - 1) as f64) / 65535.0).round() as i32;
                assert_eq!(back_shift, py, "shift mismatch at py={py} for vh={vh}");
                assert_eq!(back_round, py, "round mismatch at py={py} for vh={vh}");
            }
        }
        assert!(windows_virtual_desktop_abs(0, 0, 0, 0, 0, 1080).is_none());
        assert!(windows_virtual_desktop_abs(0, 0, 0, 0, 1920, -1).is_none());
    }

    #[test]
    fn test_win_vk_from_code_covers_shortcuts_and_navigation() {
        assert_eq!(win_vk_from_code("KeyC"), Some((0x43, false)));
        assert_eq!(win_vk_from_code("KeyR"), Some((0x52, false)));
        assert_eq!(win_vk_from_code("Digit0"), Some((0x30, false)));
        assert_eq!(win_vk_from_code("ControlLeft"), Some((0xA2, false)));
        assert_eq!(win_vk_from_code("ControlRight"), Some((0xA3, true)));
        assert_eq!(win_vk_from_code("AltLeft"), Some((0xA4, false)));
        assert_eq!(win_vk_from_code("MetaLeft"), Some((0x5B, true)));
        assert_eq!(win_vk_from_code("Tab"), Some((0x09, false)));
        assert_eq!(win_vk_from_code("Enter"), Some((0x0D, false)));
        assert_eq!(win_vk_from_code("ArrowDown"), Some((0x28, true)));
        assert_eq!(win_vk_from_code("PrintScreen"), Some((0x2C, true)));
        assert_eq!(win_vk_from_code("F12"), Some((0x7B, false)));
        assert_eq!(win_vk_from_code("BogusKey"), None);
    }

    /// 批次失败时仍必须释放此前按下的修饰键/鼠标键，避免远端卡键。
    #[test]
    fn test_execute_batch_releases_keys_on_mid_batch_error() {
        struct FailOnKeyC {
            seen: Arc<Mutex<Vec<InputEvent>>>,
        }
        impl InjectBackend for FailOnKeyC {
            fn inject(&mut self, ev: &InputEvent) -> Result<(), String> {
                self.seen.lock().unwrap().push(ev.clone());
                if matches!(ev, InputEvent::KeyDown { code } if code == "KeyC") {
                    return Err("uipi blocked".into());
                }
                Ok(())
            }
        }
        let (inj, queue) = InputInjector::with_queue();
        let seen: Arc<Mutex<Vec<InputEvent>>> = Default::default();
        let seen2 = seen.clone();
        let (gate, handle) =
            spawn_gated_worker(queue, move || Box::new(FailOnKeyC { seen: seen2 }));
        open_gate(&gate);

        let res = inj.execute_batch(
            vec![
                InputEvent::KeyDown { code: "ControlLeft".into() },
                InputEvent::KeyDown { code: "KeyC".into() },
                InputEvent::Sleep { ms: 10 },
                InputEvent::KeyUp { code: "KeyC".into() },
                InputEvent::KeyUp { code: "ControlLeft".into() },
            ],
            std::time::Duration::from_secs(2),
        );
        drop(inj);
        handle.join().unwrap();

        assert_eq!(res.unwrap_err(), "uipi blocked");
        let got = seen.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![
                InputEvent::KeyDown { code: "ControlLeft".into() },
                InputEvent::KeyDown { code: "KeyC".into() },
                InputEvent::KeyUp { code: "KeyC".into() },
                InputEvent::KeyUp { code: "ControlLeft".into() },
            ],
            "失败后跳过 Sleep，但必须继续执行所有 KeyUp 防止卡键: {got:?}"
        );
    }
}