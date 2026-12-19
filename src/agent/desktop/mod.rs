//! Desktop video sharing (capture → H.264 encode → fMP4 stream).
//!
//! Pipeline: `FrameSource` → `bgra_to_i420` → `H264Encoder` → fMP4 mux →
//! POST `desktop:video` messages to the relay, which fans them out to
//! browsers subscribed on `GET /agent/desktop/stream`.
//!
//! Control flow (browser ↔ agent over the interactive SSE/POST channel):
//! - `desktop:start`  → agent spawns the capture+encode loop
//! - `desktop:stop`   → agent stops it
//! - `desktop:started`/`desktop:stopped`/`desktop:capabilities` → broadcasts
//! - `session:join`   → agent replies `desktop:capabilities` so the UI knows
//!   whether the 桌面 button can be enabled.

pub mod capture;
pub mod color;
pub mod clipboard;
pub mod computer_use;
pub mod encoder;
pub mod input;
pub mod mp4;
pub mod openh264;
pub mod rate;
pub mod webrtc;
#[cfg(feature = "av1")]
pub mod aom;

#[cfg(windows)]
pub mod dxgi;
#[cfg(all(target_os = "linux", feature = "wayland"))]
pub mod wayland;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::agent::desktop::encoder::next_lower_codec;

/// R5#32 剪贴板大文本防护：超过该字节数截断（完整文本走文件传输为远期方向，
/// 先防超大控制消息阻塞上行 / 远端剪贴板写入卡顿）。512KB 覆盖正常剪贴板
/// 内容（代码/文档/日志），只有异常大复制才会触发。
pub const CLIPBOARD_MAX_CHARS: usize = 512 * 1024;

/// 安全截断到最近 UTF-8 字符边界（`floor_char_boundary`，Rust 1.73+）：避免
/// 在字节中间切出非法字符/半个码点。超过 `max` 时返回前缀，否则原样。
/// 纯函数（截断提示由调用方记日志）。
pub fn clipboard_truncate(text: &str, max: usize) -> &str {
    if text.len() <= max {
        text
    } else {
        &text[..text.floor_char_boundary(max)]
    }
}

/// 当前 unix 毫秒（i64，活跃度打点用；时钟异常回退 0）。
fn unix_ms_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 活跃度判定（R5#25 空闲回收可见性）：距最近真实新帧 ≤1500ms 视为活跃
/// （内容活动）；超过即静止/空闲（agent 已回收编码资源，仅 4s IDR 心跳）。
fn active_at(last_active_ms: i64, now_ms: i64) -> bool {
    now_ms.saturating_sub(last_active_ms) < 1500
}

/// Post a JSON message to the relay on the agent's own HTTP transport.
pub type PostFn = Arc<dyn Fn(serde_json::Value) + Send + Sync>;

/// Agent-side desktop configuration (wired from CLI flags).
#[derive(Clone, Debug)]
pub struct DesktopConfig {
    /// Capture backend: `auto`, `x11`, `wayland`, `gdi`/`windows` or `none`.
    pub capture: String,
    /// Encoder codec (`h264` / `av1`; MYS-954 VP8/VP9 已移除). Default AV1:
    /// 压缩率最高, 码率在固定分辨率下真实受控 —— 支撑"禁止自动降低分辨率"。
    pub codec: String,
    /// Nominal encode frame rate.
    pub fps: f64,
    /// 抓帧独立上限（fps，R3 乙83 / R5#135）。0 = 不限制（默认，动态时
    /// 全速抓帧由编码 min_gap 跳帧）。设值则动态桌面抓帧也按此节流。
    pub capture_fps: f64,
    /// Adaptive bitrate bounds in bps (user request: 800 / 200 → kbps).
    pub min_bps: u64,
    pub max_bps: u64,
    /// Optional X11 display override (`--desktop-display`).
    ///
    /// **启动配置的原始值**，运行时选屏（浏览器下拉的枚举序号）不改它——
    /// 序号选屏时 X 连接串从它派生（MYS-2765 #9：非数字的 `--desktop-display`
    /// 如 `:0` 不能被浏览器切屏覆盖，否则没有 `$DISPLAY` 的 systemd 服务里
    /// 一切屏就连不上）。见 [`x_display_from_config`]。
    pub display: Option<String>,
    /// 质量档倍率（speed=0.5 / balanced=0.67 / best=1.5，rustdesk 同款）。
    /// 决定目标码率（base_bitrate × quality）与 QP 区间。
    pub quality: f32,
    /// LAN 直连桌面流监听端口（agent 本地 HTTP server，阶段2 基础）。
    /// `0` = 不启动（默认，不开任何端口）；显式指定则同局域网浏览器可直连
    /// `http://<agent-lan-ip>:<port>/agent/desktop/stream` 拉桌面流（绕开 relay）。
    pub lan_port: u16,
    /// LAN 直连地址（"ip:port"）：`LanDesktop::spawn` 成功后由
    /// `agent::run_session` 注入（绑定端口/出口 IP 在 spawn 后才知道）。
    /// 随 `desktop:capabilities.lan_addrs` 下发给浏览器做同网段探测直连；
    /// `None` = 未开启（不广播，浏览器不探测）。
    pub lan_addr: Option<String>,
    /// 单色编码（MYS-954 灰度增强，仅 AV1 生效）：libaom cfg.monochrome=1，
    /// 码流不含色度平面，全部比特预算给亮度。比"UV 填 128 再压缩"省更多
    /// 码率；H264 无 monochrome，仍走编码前 UV 置 128 的像素级灰度。
    /// 灰度开关切换时 pipeline 按此 flag 重建编码器（与 codec 切换同机制）。
    pub monochrome: bool,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            capture: "auto".to_string(),
            codec: "av1".to_string(),
            // 30fps 起步（MYS-886 时延对标 rustdesk: 22fps/12ms）。60fps 软编
            // 在低配机器上单核打满（实测 115%），编码耗时直接加进 e2e；
            // 30fps 减一半编码负载，时延显著优于 60fps，流畅度损失小。
            // 需要更高帧率用 --desktop-fps 显式指定。
            fps: 30.0,
            capture_fps: 0.0, // 0 = 抓帧不限速（编码 min_gap 跳帧兜底）
            // 静态桌面 ~80k 足够 (openh264 实测 84k 满帧); 动态由 ABR 拉回
            min_bps: 80_000,
            // 0 = 自动按 rustdesk 模型（base_bitrate × quality，1080p balanced
            // ≈1388kbps）；显式设值作为硬顶。
            max_bps: 0,
            display: None,
            quality: crate::agent::desktop::encoder::QUALITY_BALANCED,
            monochrome: false,
            lan_port: 0,
            lan_addr: None,
        }
    }
}

impl DesktopConfig {
    /// Whether the desktop feature is compiled & configured to possibly work.
    /// The capture socket is only actually opened on `desktop:start`.
    pub fn enabled(&self) -> bool {
        self.capture != "none"
    }

    pub fn supports_codec(&self, codec: &str) -> bool {
        codec.eq_ignore_ascii_case("h264")
            || (cfg!(feature = "av1") && codec.eq_ignore_ascii_case("av1"))
    }
}

/// 解析 start 用的捕获显示器选择值：运行时选屏覆盖（web 下拉可改）优先，
/// 否则回落启动配置的 --desktop-display（再否则 None = 平台默认屏）。
///
/// 注意这只是**选屏值**（X11/Windows 都是枚举序号）。启动配置里的 X display
/// 串（`--desktop-display :0`）另由 [`x_display_from_config`] 从启动配置派生、
/// 经 [`RunShared::x_display`] 传下去，不被运行时选择覆盖（MYS-2765 #9）。
fn resolved_display(runtime: &Option<String>, config: &Option<String>) -> Option<String> {
    runtime.clone().or_else(|| config.clone())
}

/// 从启动配置的 `--desktop-display` 派生 X display 串：只有**非纯数字**的
/// 值才是 X display（`":0"`、`"host:0"`）。纯数字是选屏序号（MYS-2765 #9）。
fn x_display_from_config(display: &Option<String>) -> Option<String> {
    let d = display.as_deref()?.trim();
    if d.is_empty() || d.parse::<usize>().is_ok() {
        return None;
    }
    Some(d.to_string())
}

/// 帧 buffer 池（R5 #127 SIMD 内存池第一块）：预分配复用 `Vec<u8>`，
/// 避开高频路径（字节转换/合成帧）每帧堆分配——编码输入 buffer 借出
/// 复用、用后归还（cap 保留）。运行期统计复用/新分配计数，可观测
/// 池命中率。为后续 frame-ring（捕获侧预分配 + 引用计数）的组件基础。
#[derive(Debug)]
pub struct FramePool {
    /// 空闲 buffer（复用 Pooled 保持 cap）。
    free: std::sync::Mutex<Vec<Vec<u8>>>,
    /// 池上限（超过则新释放的 buffer 直接丢弃，防无限膨胀）。
    capacity: usize,
    /// 借出命中（复用）次数。
    reused: std::sync::atomic::AtomicU64,
    /// 借出新分配次数。
    allocated: std::sync::atomic::AtomicU64,
}

impl FramePool {
    pub fn new(capacity: usize) -> Self {
        Self {
            free: std::sync::Mutex::new(Vec::new()),
            capacity: capacity.max(1),
            reused: std::sync::atomic::AtomicU64::new(0),
            allocated: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// 预分配 `n` 个容量 `size` 的 buffer（启动时摊分初始化成本）。
    pub fn prealloc(&self, n: usize, size: usize) {
        let mut free = self.free.lock().unwrap();
        for _ in 0..n {
            free.push(vec![0u8; size]);
        }
    }

    /// 借出一个容量 ≥ `size` 的 buffer：池中有则复用（不重置长度，
    /// 调用方按需使用前 `size` 字节），否则新分配。
    pub fn acquire(&self, size: usize) -> Vec<u8> {
        let mut free = self.free.lock().unwrap();
        for i in (0..free.len()).rev() {
            if free[i].capacity() >= size {
                let mut buf = free.swap_remove(i);
                buf.clear();
                self.reused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return buf;
            }
        }
        drop(free);
        self.allocated.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Vec::with_capacity(size)
    }

    /// 归还用后 buffer（cap 保留供复用）；池满则丢弃。
    pub fn release(&self, mut buf: Vec<u8>) {
        buf.clear();
        let mut free = self.free.lock().unwrap();
        if free.len() < self.capacity {
            free.push(buf);
        }
    }

    /// (复用次数, 新分配次数)——可观测池命中率。
    pub fn stats(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering as O;
        (self.reused.load(O::Relaxed), self.allocated.load(O::Relaxed))
    }
}

/// 从池借 buffer 构建捕获帧（R5 #127 第二块）：合成帧（静态 IDR/reqkey
/// 重编）的 bgra 从 `FramePool` 借出并拷贝，主循环处理完 `release` 归还
/// ——避免每次合成帧 clone 都在堆上新分配一个大 buffer。
fn pooled_frame(pool: &FramePool, w: usize, h: usize, bgra: &[u8]) -> capture::Frame {
    let mut buf = pool.acquire(bgra.len());
    buf.extend_from_slice(bgra);
    capture::Frame {
        bgra: buf,
        width: w,
        height: h,
    }
}

/// 转换完成后处置帧 buffer：真实帧（`synthetic=false`）move 进 `last`，作为
/// 静态心跳 IDR / reqkey 重编的"最近画面"，被替换的旧 buffer 归还池；合成帧
/// （本身就是 `last` 的拷贝）直接归还池。保证静态重编的永远是最近一次真正
/// 编码出去的内容，而不是更早的采样（MYS-2765 验收复核）。
fn retain_last_encoded(
    last: &mut Option<(usize, usize, Vec<u8>)>,
    fr: &mut capture::Frame,
    synthetic: bool,
    pool: &FramePool,
) {
    let bgra = std::mem::take(&mut fr.bgra);
    if synthetic {
        pool.release(bgra);
        return;
    }
    if let Some((_, _, old)) = last.replace((fr.width, fr.height, bgra)) {
        pool.release(old);
    }
}

/// Controls the desktop capture+encode task.
/// 心跳扩展 KPI 快照（R5#150）：agent 心跳携带的最小桌面运行态。
/// 供 relay/admin 侧可观测（不依赖浏览器面板），字段无锁原子读。
pub struct DesktopKpi {
    /// 桌面流是否在跑（agent 心跳时刻）。
    pub running: bool,
    /// 当前编码方案（`av1` / `h264`）。
    pub codec: String,
    /// 当前目标帧率（内容驱动：静态 1 / 动态满帧 / 背压降档）。
    pub fps: u32,
    /// QoS 码率缩放（千分比，1000 = 100%）。
    pub quality_permille: u32,
    /// 编码器当前目标码率（kbps）。
    pub bitrate_kbps: u32,
    /// 最近单帧编码耗时（ms）。暂缺（未做跨线程累计），0 = 不可得。
    pub encode_ms: u32,
    /// 内容活跃（最近真实新帧 ≤1.5s，R5#25）——admin KPI 曲线可观测
    /// 静止/活跃时间线。
    pub active: bool,
    /// relay→浏览器 fan-out 拥塞累计次数（R5#16）——admin KPI 曲线可观测
    /// 传输段拥塞时间线。
    pub bp_count: u32,
}

/// 单测输入替身的闭包类型（`handle_mouse`/`handle_key` 把算好的事件交给它）。
#[cfg(test)]
type InputSink = Arc<dyn Fn(input::InputEvent) + Send + Sync>;

pub struct DesktopManager {
    config: DesktopConfig,
    running: Arc<AtomicBool>,
    /// 代际号（MYS-2765 #1）：每次 `start()` 自增，并连同 running 一起交给
    /// 本次运行的任务。循环退出时只有「自己仍是当前代」才允许清 `running`
    /// ——旧代任务（stop 超时/新代已启动）退出不会误清新代状态。
    generation: Arc<AtomicU64>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// 最近一次浏览器实测的可用带宽(bps), 用于弱网下把码率天花板压回
    /// 网络可承受的范围; 从未上报时保持配置上限。
    bandwidth: Arc<std::sync::atomic::AtomicU64>,
    /// 键鼠注入器。惰性创建：首个输入事件到达时才 spawn 注入线程
    /// （纯观看会话不付这个代价）。
    injector: tokio::sync::Mutex<Option<input::InputInjector>>,
    /// 单测用的输入替身（生产恒为 `None`）：真机注入要 X/Windows 后端，
    /// 单测只能验证"算出来的事件是什么"，替身把事件收进 Vec 供断言
    /// （MYS-2765 #10 `handle_mouse` 原点偏移回归）。
    #[cfg(test)]
    input_sink: std::sync::Mutex<Option<InputSink>>,
    /// 剪贴板同步器。同样惰性创建：首个剪贴板命令才 spawn 线程。
    clipboard: tokio::sync::Mutex<Option<clipboard::ClipboardSync>>,
    /// 与 relay 的时钟偏移（relay_epoch - 本地_epoch，ms）。srtc 打点加上
    /// 此偏移后落在 relay 时基，端到端延时不再依赖 agent/浏览器两机时钟同步
    /// （MYS-886 指标失真根因）。由 DesktopManager::set_clock_offset 注入，
    /// 默认 0 ＝ 未校准（行为与旧版一致）。
    clock_offset: std::sync::atomic::AtomicI64,
    /// 运行时编码方案（av1/h264）。初始 = config.codec，前端可通过
    /// desktop:codec 热切换（**原地**重建编码器，见 [`Self::set_codec`]）。
    codec: std::sync::RwLock<String>,
    /// 目标编码方案（与 [`Self::codec`] 同值；`Arc` 以便 move 进编码循环）。
    ///
    /// MYS-2837：编码循环每拍比对它与 `cfg.codec`（当前编码器的真实状态），
    /// 不同就原地重建编码器 + 重发 init，而不是让管理面 stop→start 整条流
    /// ——后者会让 relay 删掉 DesktopStream，新流的首个 init 被上行背压丢掉，
    /// 浏览器永久卡在"正在通过中继（Relay）拉流…"。
    codec_target: Arc<std::sync::RwLock<String>>,
    /// 运行时目标编码帧率（内容驱动：静态 1fps / 动态满帧 / 解码背压才降帧，
/// 见 QosAdaptive）。
    fps: Arc<std::sync::atomic::AtomicU32>,
    /// 运行时质量档倍率（web 码率下拉可改：speed/balanced/best）。初始 =
    /// config.quality；改动后重建桌面流应用（set_codec 同机制）。
    quality: std::sync::RwLock<f32>,
    /// 运行时选屏覆盖（web 显示器下拉可改）：None = 用启动配置的
    /// --desktop-display（未指定则 X11 默认屏）；Some(name) = 切换捕获源。
    /// 初始 = config.display；改动后重建桌面流应用（set_codec 同机制）。
    display: std::sync::RwLock<Option<String>>,
    /// 运行时用户码率硬顶（web 自定义码率）。0 = auto（base×quality）。
    max_bps: std::sync::RwLock<u64>,
    /// QoS 码率缩放（千分比，1000 = 100%）。弱网（高端到端延时）时下调
    /// 目标码率预算，让 ABR/编码器在紧张链路下自动收敛（rustdesk QoS 的
    /// quality 维度，MYS-886 需求7-3）；网络恢复自动回升到 1000。
    qos_scale: Arc<std::sync::atomic::AtomicU32>,
    /// rustdesk 渐进式 QoS 状态（fps/ratio 平滑调整，非硬档跳变）。
    qos: tokio::sync::Mutex<QosAdaptive>,
    /// 已编码帧计数（供 QoS DYNAMIC_SCREEN 判定：每秒编码帧数）。
    qos_frames: Arc<std::sync::atomic::AtomicU64>,
    /// QoS 上次采样墙钟（微秒，供 on_qos_delay 算 elapsed_s）。
    qos_last_sample: std::sync::atomic::AtomicU64,
    /// QoS 上次采样时的 relay 拥塞累计（供差分出采样间增量）。
    qos_last_bp: std::sync::atomic::AtomicU32,
    /// 编码器当前目标码率（bps，由 pipeline 每次建/重建编码器时同步）。
    /// QoS ratio 的 150kbps 限幅与 1Mbps 基线用它（rustdesk store_bitrate）。
    qos_bitrate: Arc<std::sync::atomic::AtomicU64>,
    /// 当前**实际编码分辨率**打包成 `w << 32 | h`（pipeline 建/重建编码器时
    /// 同步）。QoS 的码率基准必须按真实编码尺寸算——用配置或硬编码 1920x1080
    /// 会在 720p 屏/降级分辨率下把 `base_bitrate` 算高 2-3 倍，qos-ack 回传的
    /// 码率与浏览器看到的实际画质对不上，ratio 的 1Mbps 保底也失真。
    qos_encode_dims: Arc<std::sync::atomic::AtomicU64>,
    /// 灰度模式（web 端可切）：编码前把 UV 平面置中性 128，色度≈0。
    /// 弱网下带宽占用显著下降（亮度是主观关键），画质降为灰度可接受。
    /// 运行时即时生效，不重建编码器/不重启流。
    gray: Arc<std::sync::atomic::AtomicBool>,
    /// 目标单色编码状态（`gray && codec=="av1"` 的派生值，只由管理面写入）。
    ///
    /// MYS-2837：编码循环每拍比对它与 `cfg.monochrome`，不同就**原地**重建
    /// 编码器并重发 init（与"分辨率变更重配"同一条路径），不再 stop→start
    /// 整条桌面流。旧实现在这里停流重建：relay 侧 `desktop:stopped` 会删掉
    /// DesktopStream、`desktop:started` 再建新的，而新流的 init 排在积压队列
    /// 末尾被上行"丢旧保新"当陈旧媒体帧丢掉——relay 永远等不到 init，浏览器
    /// 就永久停在"正在通过中继（Relay）拉流…"（实测 AV1 720p/1080p 均可复现）。
    /// 原地重建不换 DesktopStream 实例，init 由 `set_init` 覆盖缓存并广播给
    /// 现有 viewer，不存在"新流第一个 init 被丢"的窗口。
    mono_target: Arc<std::sync::atomic::AtomicBool>,
    /// 浏览器请求重发 init（`desktop:reqkey {reinit:true}`，MYS-2765 #6）：
    /// token 吊销 / 流被重建后浏览器手里的 init 已失效，下一次编码必带新的
    /// 参数集 init 段。与 [`Self::idr_request`] 分开：reqkey 只要 IDR，reinit
    /// 还要重发 `desktop:video{kind:init}`。
    reinit_request: Arc<std::sync::atomic::AtomicBool>,
    /// 浏览器关键帧请求（desktop:reqkey → 本 flag → 编码循环 force_idr）。
    /// 接入/参考链断裂/解码错误时即时重同步，不再等周期 IDR（对齐 rustdesk
    /// 控制端 refresh_video 语义，MYS-886）。
    idr_request: Arc<std::sync::atomic::AtomicBool>,
    /// 最近一次真实新帧的墙钟毫秒。编码循环每收到真实新帧（内容活动，
    /// 非静态 IDR 心跳）即刷新；qos-ack 回传 `active = elapsed < 1500ms`
    /// 供浏览器面板显示"静止/活跃"（R5#25 空闲回收可见性——静止时 4s IDR、
    /// 不空转编码回收资源，用户在面板上能看到状态而非误以为卡死）。
    last_active_at: Arc<std::sync::atomic::AtomicI64>,
    /// relay→浏览器 fan-out 拥塞回传累计次数（R5#16 背压可观测闭环）：
    /// agent 每收到 `desktop:congested` 递增；qos-ack 回传 `bp_count` 供
    /// 浏览器面板显示"relay 拥塞"计数——传输段拥塞对用户/调试可见。
    backpressure: Arc<std::sync::atomic::AtomicU32>,
    /// 最近一次因 relay 拥塞请求 IDR 的时刻（毫秒墙钟），用于
    /// [`CONGEST_IDR_MIN_GAP_MS`] 限频。
    last_congest_idr_at: Arc<std::sync::atomic::AtomicI64>,
    /// 所选显示器在虚拟桌面坐标系中的原点（打包 `x << 32 | y`，见
    /// [`capture::pack_origin`]）。采集循环在打开捕获源（及重建）后写入，
    /// [`Self::handle_mouse`] 给鼠标移动加上它——否则采集副屏时点击落到主屏
    /// （MYS-2765 #10）。默认 (0,0) = 整屏/单屏采集。
    capture_origin: Arc<std::sync::atomic::AtomicI64>,
    /// 正在运行的浏览器桌面流的按需单帧抓拍句柄（MCP `desktop_screenshot`
    /// 并发存在时直接复用该采集源，避免重复打开 DXGI duplication）。
    live_stream: Arc<std::sync::Mutex<Option<computer_use::LiveStreamSnapshot>>>,
    /// 串行化无视频流时的按需截屏打开/释放，避免并发截屏互相抢占 DXGI 句柄。
    snapshot_lock: tokio::sync::Mutex<()>,
    /// 串行化多步 MCP 输入操作（拖拽 / 剪贴板粘贴输入），防止并发互相覆盖剪贴板。
    mcp_input_lock: tokio::sync::Mutex<()>,
}

impl DesktopManager {
    pub fn new(config: DesktopConfig) -> Self {
        let bps = config.max_bps;
        let codec = config.codec.clone();
        let fps0 = config.fps.clamp(1.0, 60.0) as u32;
        let quality0 = config.quality;
        let max_bps0 = config.max_bps;
        let display0 = config.display.clone();
        Self {
            config,
            running: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            task: tokio::sync::Mutex::new(None),
            bandwidth: Arc::new(std::sync::atomic::AtomicU64::new(bps)),
            injector: tokio::sync::Mutex::new(None),
            #[cfg(test)]
            input_sink: std::sync::Mutex::new(None),
            clipboard: tokio::sync::Mutex::new(None),
            clock_offset: std::sync::atomic::AtomicI64::new(0),
            codec: std::sync::RwLock::new(codec.clone()),
            codec_target: Arc::new(std::sync::RwLock::new(codec)),
            fps: Arc::new(std::sync::atomic::AtomicU32::new(fps0)),
            quality: std::sync::RwLock::new(quality0),
            display: std::sync::RwLock::new(display0),
            max_bps: std::sync::RwLock::new(max_bps0),
            qos_scale: Arc::new(std::sync::atomic::AtomicU32::new(1000)),
            qos: tokio::sync::Mutex::new(QosAdaptive::new(quality0)),
            qos_frames: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            qos_last_sample: std::sync::atomic::AtomicU64::new(0),
            qos_last_bp: std::sync::atomic::AtomicU32::new(0),
            qos_bitrate: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            qos_encode_dims: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            gray: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            mono_target: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            reinit_request: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            idr_request: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_active_at: Arc::new(std::sync::atomic::AtomicI64::new(unix_ms_now())),
            backpressure: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            last_congest_idr_at: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            capture_origin: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            live_stream: Arc::new(std::sync::Mutex::new(None)),
            snapshot_lock: tokio::sync::Mutex::new(()),
            mcp_input_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 运行时切换码率档位（rustdesk 同款三档 + 自定义 kbps）。
    /// `quality` ∈ speed/balanced/best；`custom_kbps` >0 时为自定义硬顶。
    /// 重建桌面流使新档生效（低频操作，可接受瞬间重建）。
    pub async fn set_quality(&self, quality: &str, custom_kbps: u64, post: PostFn) -> Result<(), String> {
        let q = match quality {
            "speed" => crate::agent::desktop::encoder::QUALITY_SPEED,
            "best" => crate::agent::desktop::encoder::QUALITY_BEST,
            _ => crate::agent::desktop::encoder::QUALITY_BALANCED,
        };
        {
            let mut cur = self.quality.write().map_err(|_| "quality lock poisoned".to_string())?;
            *cur = q;
        }
        {
            let mut cur = self.max_bps.write().map_err(|_| "bitrate lock poisoned".to_string())?;
            *cur = if custom_kbps > 0 { custom_kbps * 1000 } else { 0 };
        }
        if self.is_running() {
            self.stop(post.clone()).await;
            self.start(post).await;
        }
        Ok(())
    }

    /// 灰度模式开关（web 端 `desktop:gray`）。两层实现（MYS-954 增强）：
    /// - AV1：切换单色编码（libaom 原生 monochrome 码流不含色度平面，全部
    ///   比特给亮度——比"UV 填 128 再压缩"省更多码率；且 AV1 是默认 codec，
    ///   弱网省带宽主要走这条）。
    /// - H264：无 monochrome 能力，翻转编码前 UV 置 128 的像素级灰度
    ///   flag（下一帧即时生效，不重建）。
    ///
    /// MYS-2765 #4：单色不再是独立状态，而是 `gray && codec == av1` 的派生值
    /// （见 [`Self::monochrome_now`]）。此前独立字段在"AV1 开灰度 → 切 H264 →
    /// 关灰度"后残留 true，切回 AV1 就输出单色而灰度显示为关——派生后该状态
    /// 组合不可表达。
    ///
    /// MYS-2837：派生值变化时**不再 stop→start 整条桌面流**，只写
    /// [`Self::mono_target`]；编码循环下一拍发现它与当前编码器状态不同，就地
    /// 重建编码器 + 重发 init（与分辨率变更重配同一条路径）。见
    /// [`Self::mono_target`] 的注释——旧实现在 AV1 上切灰度会把 relay 侧的
    /// DesktopStream 删掉重建，新流的 init 又被上行背压丢掉，浏览器永久卡在
    /// "正在通过中继（Relay）拉流…"。状态不变时仍是纯 no-op（不打断流）。
    pub async fn set_gray(&self, enabled: bool, post: PostFn) -> Result<(), String> {
        use std::sync::atomic::Ordering as O;
        // post 参数保留：签名是既有桌面控制接口的一部分（调用方按统一形状
        // 传），只是现在不需要借它广播 stopped/started。
        let _ = post;
        self.gray.store(enabled, O::Relaxed);
        let now = self.monochrome_now();
        self.mono_target.store(now, O::Relaxed);
        tracing::info!(
            enabled,
            monochrome = now,
            "desktop gray mode {}",
            if enabled { "ON" } else { "OFF" }
        );
        Ok(())
    }

    /// 当前单色编码派生值：**只有** 灰度开启且 codec 为 AV1 时为真。
    /// H264 没有 monochrome 码流能力（走像素级 UV 置 128），此时恒 false。
    fn monochrome_now(&self) -> bool {
        use std::sync::atomic::Ordering as O;
        self.gray.load(O::Relaxed)
            && self
                .codec
                .read()
                .map(|c| c.eq_ignore_ascii_case("av1"))
                .unwrap_or(false)
    }

    pub fn gray_enabled(&self) -> bool {
        use std::sync::atomic::Ordering as O;
        self.gray.load(O::Relaxed)
    }

    /// R5#25 空闲回收可见性：最近 1500ms 内是否有真实新帧（内容活动）。
    /// 静止时 agent 已回收编码资源（仅 KF_QUIET_MS 静态 IDR），面板据此
    /// 显示"静止"而非让用户误以为画面卡死。
    pub fn is_active(&self) -> bool {
        let now = unix_ms_now();
        let last = self.last_active_at.load(std::sync::atomic::Ordering::Relaxed);
        active_at(last, now)
    }

    /// R5#16 relay→浏览器 fan-out 拥塞回传计数：agent 每收到
    /// `desktop:congested` 递增，qos-ack 回传供面板显示（传输段拥塞可观测）。
    pub fn bump_backpressure(&self) {
        use std::sync::atomic::Ordering as O;
        self.backpressure.fetch_add(1, O::Relaxed);
    }

    /// relay 回传 `desktop:congested`：**丢帧即断链**，必须补一颗关键帧。
    ///
    /// relay 的 fan-out 在 viewer 缓冲满时丢帧并把该 viewer 置回"等关键帧"
    /// （`DesktopStream::push_frag` 的 `key_ok=false`）。在下一颗关键帧到达之前
    /// 这个 viewer 一条 delta 都收不到——只等周期 IDR（静止 [`KF_QUIET_MS`]
    /// 4s / 活跃 [`KF_ACTIVE_MS`] 6s）就是用户看到的"画面卡住几秒"。
    ///
    /// 因此计数与 IDR 请求绑在一起：调用方只需调这一个方法，不存在"记了
    /// 拥塞却忘了补关键帧"的漏网路径。
    ///
    /// **限频**：软编一颗关键帧本身要 250–500ms（AV1 720p），拥塞期间每拍都
    /// 要关键帧等于把编码器钉死在出 IDR 上，反而拖长恢复时间。这里按
    /// [`CONGEST_IDR_MIN_GAP_MS`] 抑制重复请求——真正的关键帧节拍由编码循环
    /// 的 `last_kf_wall` 推进，本方法只负责"别等到 4~6s 的周期 IDR"。
    pub fn on_relay_congested(&self) {
        self.bump_backpressure();
        self.request_congestion_keyframe();
    }

    /// 上行裁剪和 relay 背压共用限频；普通接入请求仍可立即请求 IDR。
    pub fn request_congestion_keyframe(&self) {
        use std::sync::atomic::Ordering as O;
        let now = unix_ms_now();
        let accepted = self.last_congest_idr_at.fetch_update(O::Relaxed, O::Relaxed, |last| {
            (now.saturating_sub(last) >= CONGEST_IDR_MIN_GAP_MS).then_some(now)
        });
        if accepted.is_ok() {
            self.request_idr();
        }
    }

    /// 累计 relay 段拥塞次数（面板"relay 拥塞"计数）。
    pub fn backpressure_count(&self) -> u32 {
        use std::sync::atomic::Ordering as O;
        self.backpressure.load(O::Relaxed)
    }

    /// 是否已挂起"下一拍强制 IDR"（测试与诊断用）。
    pub fn idr_pending(&self) -> bool {
        use std::sync::atomic::Ordering as O;
        self.idr_request.load(O::Relaxed)
    }

    /// 请求下一个编码帧立即出关键帧（浏览器接入/解码错误/参考链断裂时调用，
    /// 对齐 rustdesk 控制端 refresh_video）。编码循环每拍检查该 flag。
    pub fn request_idr(&self) {
        use std::sync::atomic::Ordering as O;
        self.idr_request.store(true, O::Relaxed);
        tracing::info!("desktop IDR requested (reqkey)");
    }

    /// 请求重发 init 段（`desktop:reqkey {reinit:true}`，MYS-2765 #6）。
    ///
    /// token 吊销 / 流被 relay 重建后，浏览器手里的 init（codec 参数集）已
    /// 失效，但流本身还在跑：只补 IDR 不够，必须让下一个关键帧重新携带
    /// 参数集并重发 `desktop:video{kind:init}`。置标志后编码循环下一拍把
    /// `mp4_cfg` 清空 + force IDR，走与"分辨率变更重配"完全相同的重发路径。
    /// 同时置 IDR 请求，保证即使本拍没到关键帧节拍也立即出关键帧。
    pub fn request_reinit(&self) {
        use std::sync::atomic::Ordering as O;
        self.reinit_request.store(true, O::Relaxed);
        self.idr_request.store(true, O::Relaxed);
        tracing::info!("desktop init requested (reqkey reinit)");
    }

    /// 编码循环每帧调用：为 QoS DYNAMIC_SCREEN 统计编码帧数。
    pub fn bump_qos_frame(&self) {
        use std::sync::atomic::Ordering as O;
        self.qos_frames.fetch_add(1, O::Relaxed);
    }

    /// QoS 动态调整目标帧率/码率：每次浏览器上报端到端延时 + 解码背压，
    /// fps 由内容活动驱动（见 QosAdaptive::on_delay：静态 1fps/动态满帧、
    /// 解码背压才降帧），码率由拥塞增量（avg−基线）平滑缩放。
    pub async fn on_qos_delay(
        &self,
        delay_ms: u32,
        probe_ms: u32,
        decode_fps: u32,
        decode_queue: u32,
        ack_seq: u64,
    ) -> (u32, u32, u64, QosQualityState) {
        use std::sync::atomic::Ordering as O;
        let cap = (self.config.fps as u32).clamp(1, 60);
        // 距上次采样的墙钟与帧数差
        let now_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or(0);
        let last = self.qos_last_sample.swap(now_us, O::Relaxed);
        let elapsed_s = if last > 0 {
            (((now_us - last) as f64 / 1e6).min(5.0)) as f32
        } else {
            0.0
        };
        let frames = self.qos_frames.swap(0, O::Relaxed) as u32;
        // 传输段拥塞增量：距上次采样 relay fan-out 丢帧次数。fan-out 每 5s
        // 才向 agent 发一次 congested 通知，这里用累计值差分（采样间累计）。
        let bp_total = self.backpressure.load(O::Relaxed);
        let last_bp = self.qos_last_bp.swap(bp_total, O::Relaxed);
        let relay_congest_delta = bp_total.saturating_sub(last_bp);
        let bitrate_bps = self.qos_bitrate.load(O::Relaxed);
        // 运行时档位与真实编码分辨率（MYS-2765 #7）：web 码率/质量下拉可改，
        // 编码器也可能在降级/换屏后换尺寸——QoS 的 quality_ratio 与码率基准
        // 必须取运行时值，不能用启动 config + 硬编码 1920x1080。
        let runtime_quality = self
            .quality
            .read()
            .map(|q| *q)
            .unwrap_or(self.config.quality)
            .clamp(QOS_BR_SPEED, QOS_BR_BEST);
        let (run_w, run_h) = self.encode_dims();
        let ctx = QosSampleCtx {
            quality_ratio: runtime_quality,
            highest_fps: cap,
            bitrate_kbps: (bitrate_bps / 1000).max(1) as u32,
            decode_fps_hint: decode_fps,
            decode_queue_hint: decode_queue,
            relay_congest_delta,
            now_us,
        };
        let (fps, permille) = {
            let mut q = self.qos.lock().await;
            q.on_delay(delay_ms, probe_ms, frames, elapsed_s, &ctx)
        };
        let fps = fps.clamp(1, cap);
        let permille = permille.clamp(100, 1000);
        self.fps.store(fps, O::Relaxed);
        self.qos_scale.store(permille, O::Relaxed);
        // 当前生效目标码率（对齐 rustdesk TestDelay 携带 target_bitrate 回传，
        // MYS-886 #153）：用户硬顶 >0 用其值×缩放；否则按 abr ceiling×缩放。
        // 基准分辨率取**实际编码尺寸**（未启动时回落到 1080p 基准）。
        let base_bps = self.qos_base_bps(run_w, run_h, runtime_quality);
        let bitrate_kbps = base_bps * (permille as u64) / 1000 / 1000;
        // QoS 五态质量状态（R4 甲A0/A2）：on_delay 已更新，读取供日志与
        // qos-ack 回传浏览器（面板"QoS 状态"行）。
        let state = {
            let q = self.qos.lock().await;
            q.quality_state()
        };
        // QoS 快照（R5#149）：结构化单行，含状态、目标 fps、质量缩放、
        // 码率、解码背压（dfps/dq）与 ack 进度。admin/复盘按行解析即可
        // 还原每 1s 的 QoS 决策轨迹（对齐 rustdesk QoS 可观测性）。
        tracing::info!(
            delay_ms,
            probe_ms,
            fps,
            qos_scale = permille,
            qos_state = ?state,
            bitrate_kbps,
            cap,
            decode_fps = decode_fps,
            decode_queue = decode_queue,
            ack_seq,
            "desktop QoS: adaptive adjusted"
        );
        (fps, permille, bitrate_kbps, state)
    }

    /// QoS 动态调整目标帧率（内容驱动：静态 1fps/动态满帧/解码背压才降帧，下限
    /// 15）。编码循环按此值动态改 tick 周期。
    ///
    /// 上限不是 60：软编（AV1 1080p）单帧编码 30-60ms，16.7ms 的 60fps
    /// 预算编不出来只会让编码队列越积越深、端到端延时飙升（实测 200-600ms，
    /// MYS-886 卡顿回归根因之一）。上限取 `--desktop-fps`（默认 30），用户
    /// 显式要求更高帧率才提升。
    pub fn set_fps(&self, fps: u32) {
        use std::sync::atomic::Ordering as O;
        let cap = (self.config.fps as u32).clamp(1, 60);
        let fps = fps.clamp(1, cap);
        self.fps.store(fps, O::Relaxed);
        tracing::info!(fps, cap, "desktop QoS: target fps adjusted");
    }

    /// QoS 码率缩放（千分比）：弱网时下调目标码率预算，恢复后置回 1000。
    /// 只影响 ABR ceiling，不重建流（rustdesk QoS 的 quality 维度，MYS-886
    /// 需求7-3）。范围 100-1000。
    pub fn set_qos_scale(&self, permille: u32) {
        let permille = permille.clamp(100, 1000);
        use std::sync::atomic::Ordering as O;
        self.qos_scale.store(permille, O::Relaxed);
        tracing::info!(qos_scale = permille, "desktop QoS: bitrate scale adjusted");
    }

    /// 运行时热切换编码方案（av1/h264）。codec 不变时是 no-op。
    ///
    /// MYS-2837：与灰度切换同一个病理——旧实现 stop→start 整条流，relay 会
    /// 删掉 DesktopStream 再建，而新流的首个 init 排在上行积压队列末尾被
    /// "丢旧保新"丢掉，relay 永远等不到 init → 浏览器卡在"正在通过中继
    /// （Relay）拉流…"。现在只写目标 codec（[`Self::codec_target`]），编码
    /// 循环下一拍就地重建编码器并重发 init，DesktopStream 实例不变。
    pub async fn set_codec(&self, codec: &str, post: PostFn) -> Result<(), String> {
        let codec = codec.to_string();
        if !self.config.supports_codec(&codec) {
            return Err(format!("unsupported codec {codec}"));
        }
        let _ = post;
        {
            let mut cur = self.codec.write().map_err(|_| "codec lock poisoned".to_string())?;
            if *cur == codec {
                return Ok(());
            }
            *cur = codec;
        }
        // 单色是 `gray && codec == av1` 的派生值：切 codec 会改变它，两者一起
        // 交给编码循环比对（一次重建同时满足 codec 与单色变化）。
        self.publish_codec_targets();
        Ok(())
    }

    /// 把当前 codec/单色派生值发布给编码循环（MYS-2837）。
    fn publish_codec_targets(&self) {
        use std::sync::atomic::Ordering as O;
        let mono = self.monochrome_now();
        self.mono_target.store(mono, O::Relaxed);
        let codec = self.codec();
        if let Ok(mut c) = self.codec_target.write() {
            *c = codec;
        }
    }

    /// 当前编码方案（供日志/指标）。
    pub fn codec(&self) -> String {
        self.codec.read().map(|c| c.clone()).unwrap_or_default()
    }

    /// 运行时选屏值：None = 启动默认（--desktop-display 或 X11 默认屏）。
    pub fn display(&self) -> Option<String> {
        self.display.read().map(|d| d.clone()).unwrap_or(None)
    }

    /// 运行时热切换捕获显示器（rustdesk 对齐的选屏能力）。`""` / 缺失 →
    /// 恢复启动默认显示器；否则切到 `desktop:started.displays` 中该**枚举
    /// 序号**对应的显示器（MYS-2765 #9：与前端下发的 `"0"`/`"1"` 协议一致）。
    /// 仅当桌面正在运行时重建桌面流（stop 旧流 → start 新流，start 用新
    /// display 打开捕获源）。display 不变时是 no-op。
    pub async fn select_display(&self, display: &str, post: PostFn) -> Result<(), String> {
        let next: Option<String> = if display.trim().is_empty() {
            None
        } else {
            Some(display.trim().to_string())
        };
        {
            let mut cur = self.display.write().map_err(|_| "display lock poisoned".to_string())?;
            if *cur == next {
                return Ok(());
            }
            *cur = next;
        }
        if self.is_running() {
            self.stop(post.clone()).await;
            self.start(post).await;
        }
        Ok(())
    }

    /// 注入 relay 时钟偏移（relay_epoch - 本地_epoch，ms）。agent 在会话
    /// 建立后对 relay /api/clock 采样得到；srtc 打点会加上这个偏移，
    /// 把采集时刻换算到 relay 时基（不依赖 agent 系统时间）。
    pub fn set_clock_offset(&self, offset_ms: i64) {
        use std::sync::atomic::Ordering as O;
        self.clock_offset.store(offset_ms, O::Relaxed);
    }

    /// Browser-reported available bandwidth (bps) feedback (weak networks).
    pub fn set_bandwidth_bps(&self, bps: u64) {
        use std::sync::atomic::Ordering as O;
        self.bandwidth.store(bps.max(1), O::Relaxed);
    }

    /// 当前编码分辨率（pipeline 每次建/重建编码器时同步）。未启动过 → None。
    pub fn encode_dims(&self) -> (Option<u32>, Option<u32>) {
        use std::sync::atomic::Ordering as O;
        let packed = self.qos_encode_dims.load(O::Relaxed);
        if packed == 0 {
            (None, None)
        } else {
            (Some((packed >> 32) as u32), Some((packed & 0xffff_ffff) as u32))
        }
    }

    /// QoS 码率基准（bps）：用户硬顶优先，否则按**实际编码分辨率** × 运行时
    /// 质量档（rustdesk base_bitrate 模型）。编码尺寸未知（尚未启动过）时回落
    /// 1080p 基准——那只是面板数值，不参与编码决策。
    fn qos_base_bps(&self, w: Option<u32>, h: Option<u32>, quality: f32) -> u64 {
        let hard = self.max_bps.read().map(|b| *b).unwrap_or(0);
        if hard > 0 {
            return hard.max(self.config.min_bps);
        }
        let (w, h) = match (w, h) {
            (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
            _ => (1920, 1080),
        };
        encoder::target_bitrate(w, h, 0, quality).max(self.config.min_bps)
    }

    /// 心跳扩展 KPI 快照（R3 丙140 / R5#150）：agent 心跳里附带当前桌面
    /// 运行态，relay/admin 侧可观测不依赖浏览器面板。字段全部读自原子，
    /// 无锁；`encode_ms` 暂缺（编码耗时未做跨线程累计，见 #84 预算降级），
    /// 为 0 表示不可得——admin 曲线只画有值的行。
    pub fn kpi_snapshot(&self) -> DesktopKpi {
        use std::sync::atomic::Ordering as O;
        DesktopKpi {
            running: self.running.load(O::Relaxed),
            codec: self.codec(),
            fps: self.fps.load(O::Relaxed),
            quality_permille: self.qos_scale.load(O::Relaxed),
            bitrate_kbps: (self.qos_bitrate.load(O::Relaxed) / 1000) as u32,
            encode_ms: 0,
            active: self.is_active(),
            bp_count: self.backpressure_count(),
        }
    }

    /// Handle one `desktop:mouse` payload from a browser (inject locally).
    ///
    /// MYS-2765 #10：浏览器发的是**采集画面内**的坐标，注入前要加上所选
    /// 显示器在虚拟桌面中的原点（采集副屏时 `+1280+0`），否则点击落到主屏。
    /// 原点由采集循环在打开/重建捕获源后写入 [`Self::capture_origin`]。
    pub async fn handle_mouse(&self, payload: &serde_json::Value) {
        let Some(ev) = input::parse_mouse(payload) else { return };
        let origin = self.capture_origin();
        let ev = input::apply_origin(ev, origin);
        self.deliver_input(ev).await;
    }

    /// 把已归一化的事件真正送进注入器。单测里若有替身则交给替身（真机注入
    /// 需要 X/Windows 后端，单测只验证算出来的事件）。
    async fn deliver_input(&self, ev: input::InputEvent) {
        #[cfg(test)]
        {
            let sink = self.input_sink.lock().unwrap().clone();
            if let Some(sink) = sink {
                sink(ev);
                return;
            }
        }
        let mut g = self.injector.lock().await;
        // 注入线程可能已经退出（后端不可用/panic）：重建，而不是把后续输入
        // 交给一个死线程（MYS-2765 #11）。
        if let Some(inj) = g.as_ref() {
            if !inj.is_alive() {
                tracing::warn!("desktop input worker exited — respawning injector");
                *g = None;
            }
        }
        let inj = g.get_or_insert_with(input::InputInjector::start);
        inj.send(ev);
    }

    /// 原子执行一批输入事件并同步等待完成结果（MCP Computer Use 使用）。
    pub(crate) async fn execute_input_batch(
        &self,
        events: Vec<input::InputEvent>,
        timeout: Duration,
    ) -> Result<(), String> {
        #[cfg(test)]
        {
            let sink = self.input_sink.lock().unwrap().clone();
            if let Some(sink) = sink {
                for ev in events {
                    sink(ev);
                }
                return Ok(());
            }
        }
        let sender = {
            let mut g = self.injector.lock().await;
            if let Some(inj) = g.as_ref() {
                if !inj.is_alive() {
                    tracing::warn!("desktop input worker exited — respawning injector");
                    *g = None;
                }
            }
            let inj = g.get_or_insert_with(input::InputInjector::start);
            inj.batch_sender()
        };
        tokio::task::spawn_blocking(move || sender.execute_batch(events, timeout))
            .await
            .map_err(|e| format!("desktop input task failed: {e}"))?
    }

    /// 同步设置远端剪贴板并等待结果（MCP `desktop_type(method="clipboard")` 使用）。
    pub(crate) async fn clipboard_set_sync(&self, text: String) -> Result<(), String> {
        let text = clipboard_truncate(&text, CLIPBOARD_MAX_CHARS).to_string();
        let clip = {
            let mut g = self.clipboard.lock().await;
            g.get_or_insert_with(clipboard::ClipboardSync::start).clone()
        };
        tokio::task::spawn_blocking(move || clip.set_sync(text))
            .await
            .map_err(|e| format!("clipboard set task failed: {e}"))?
    }

    /// 同步读取远端剪贴板（MCP `desktop_type` 恢复原剪贴板用）。
    pub(crate) async fn clipboard_get_result(&self) -> Result<String, String> {
        let clip = {
            let mut g = self.clipboard.lock().await;
            g.get_or_insert_with(clipboard::ClipboardSync::start).clone()
        };
        tokio::task::spawn_blocking(move || clip.get_result())
            .await
            .map_err(|e| format!("clipboard get task failed: {e}"))?
    }

    /// 单测用：安装输入替身，之后 `handle_mouse`/`handle_key` 的事件都交给它。
    #[cfg(test)]
    fn set_input_sink(&self, sink: InputSink) {
        *self.input_sink.lock().unwrap() = Some(sink);
    }

    /// 当前捕获源原点（`(0,0)` = 整屏/单屏/尚未打开）。
    pub fn capture_origin(&self) -> (i32, i32) {
        capture::unpack_origin(
            self.capture_origin
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Handle one `desktop:key` payload from a browser (inject locally).
    pub async fn handle_key(&self, payload: &serde_json::Value) {
        let Some(ev) = input::parse_key(payload) else { return };
        self.deliver_input(ev).await;
    }

    /// Handle `desktop:clipboard:set` — browser pushed its local clipboard
    /// text to the remote machine.
    pub async fn handle_clipboard_set(&self, payload: &serde_json::Value) {
        let Some(text) = payload.get("text").and_then(|v| v.as_str()) else { return };
        let text = clipboard_truncate(text, CLIPBOARD_MAX_CHARS);
        let mut g = self.clipboard.lock().await;
        let clip = g.get_or_insert_with(clipboard::ClipboardSync::start);
        clip.set(text.to_string());
    }

    /// Handle `desktop:clipboard:get` — read the remote clipboard and return
    /// it as a `desktop:clipboard` message (posted through `post`).
    pub async fn handle_clipboard_get(&self, post: &PostFn) {
        let text = {
            let mut g = self.clipboard.lock().await;
            let clip = g.get_or_insert_with(clipboard::ClipboardSync::start);
            clip.get().unwrap_or_default()
        };
        let text = clipboard_truncate(&text, CLIPBOARD_MAX_CHARS);
        post(serde_json::json!({
            "type": "desktop:clipboard",
            "payload": { "text": text }
        }));
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn config(&self) -> &DesktopConfig {
        &self.config
    }

    /// Start the capture+encode loop if not already running.
    pub async fn start(&self, post: PostFn) {
        if self.is_running() {
            return;
        }
        if !self.config.enabled() {
            self.post_started_error(&post, "desktop capture is disabled (--desktop-capture none)");
            return;
        }
        // 用运行时 codec（热切换后的值），不是启动时的 config.codec。
        let codec = self.codec.read().map(|c| c.clone()).unwrap_or_default();
        if !self.config.supports_codec(&codec) {
            self.post_started_error(&post, &format!("unsupported codec {codec}"));
            return;
        }
        // 代际号：本次运行的身份证。循环退出（含 panic）用它判断自己是否
        // 仍是当前代，只有当前代退出才允许清 `running`。
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.running.store(true, Ordering::SeqCst);
        let running = self.running.clone();
        let mut cfg = self.config.clone();
        cfg.codec = codec;
        // 运行时档位（web 码率/质量下拉可改）覆盖启动默认值。
        cfg.quality = self.quality.read().map(|q| *q).unwrap_or(cfg.quality);
        // 单色是 `gray && codec == av1` 的派生值（MYS-2765 #4），不再独立存储
        // ——否则灰度关而 AV1 仍输出单色的状态可被构造出来。
        cfg.monochrome = self.monochrome_now();
        // 编码循环以 `cfg.monochrome` 为"当前编码器状态"基线，跟
        // [`Self::mono_target`] 比对决定是否原地重建（MYS-2837）。每次
        // start（含 codec/quality/display 重建）都从派生值重新对齐。
        self.mono_target
            .store(cfg.monochrome, std::sync::atomic::Ordering::Relaxed);
        // 目标 codec 同理：本次运行的编码器就是 cfg.codec，目标与之一致。
        if let Ok(mut c) = self.codec_target.write() {
            *c = cfg.codec.clone();
        }
        // 运行时选屏（web 显示器下拉可改）覆盖启动 --desktop-display 的**选屏
        // 值**；X display 串仍取启动配置（MYS-2765 #9：`--desktop-display :0`
        // 不能被浏览器切屏覆盖，否则无 `$DISPLAY` 的服务里切屏连不上）。
        let disp = self.display.read().map(|d| d.clone()).unwrap_or(None);
        let x_display = x_display_from_config(&cfg.display);
        cfg.display = resolved_display(&disp, &cfg.display);
        let mb = self.max_bps.read().map(|b| *b).unwrap_or(0);
        if mb > 0 {
            cfg.max_bps = mb;
        }
        let exit_state = Arc::new(AtomicU8::new(EXIT_NONE));
        let shared = RunShared {
            post: post.clone(),
            bandwidth: self.bandwidth.clone(),
            clock_offset_ms: self.clock_offset.load(std::sync::atomic::Ordering::Relaxed),
            fps_ctl: self.fps.clone(),
            qos_scale: self.qos_scale.clone(),
            qos_frames: self.qos_frames.clone(),
            qos_bitrate: self.qos_bitrate.clone(),
            qos_encode_dims: self.qos_encode_dims.clone(),
            gray: self.gray.clone(),
            mono_target: self.mono_target.clone(),
            codec_target: self.codec_target.clone(),
            idr_request: self.idr_request.clone(),
            reinit_request: self.reinit_request.clone(),
            last_active_at: self.last_active_at.clone(),
            exit_state: exit_state.clone(),
            capture_origin: self.capture_origin.clone(),
            x_display,
            live_stream: self.live_stream.clone(),
        };
        let generation = self.generation.clone();
        let guard_post = post.clone();
        let task = tokio::task::spawn(async move {
            // 生命周期 guard（MYS-2765 #1）：无论循环是正常退出、早退（捕获源
            // 打不开/奇数分辨率/编码器初始化失败/连续采集错误）还是 task panic
            // 展开，都经 Drop 收尾——旧实现在这些路径上把 `running` 永久留在
            // true，`start()` 从此直接 return，桌面再也开不起来。
            let _guard = RunGuard {
                generation,
                mine: gen,
                running: running.clone(),
                post: guard_post,
                exit_state,
            };
            run_desktop_loop(cfg, running, shared).await;
        });
        *self.task.lock().await = Some(task);
    }

    /// Ask the loop to stop, then wait briefly for it to notice.
    ///
    /// MYS-2765 #1：2s 超时后必须 `abort()` 掉任务——只把 timeout 的 Err 丢掉
    /// 会让那个任务继续跑下去（继续抓屏/编码/向 relay 发帧），成为游离任务。
    /// abort 后清 `running` 由 guard 在代际号匹配时完成；这里不无条件清，
    /// 避免把"刚启动的新代"标记误清（stop→start 重建路径）。
    pub async fn stop(&self, post: PostFn) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(task) = self.task.lock().await.take() {
            let mut task = task;
            if tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
            {
                tracing::warn!("desktop loop did not stop within 2s — aborting task");
                task.abort();
                let _ = task.await;
            }
        }
        // 停用广播（若循环因其它原因结束则跳过）
        self.broadcast_stopped(&post);
    }

    fn post_started_error(&self, post: &PostFn, error: &str) {
        post(serde_json::json!({
            "type": "desktop:started",
            "payload": { "codec": self.config.codec, "error": error }
        }));
    }

    fn broadcast_stopped(&self, post: &PostFn) {
        post(serde_json::json!({
            "type": "desktop:stopped",
            "payload": {}
        }));
    }

    /// Present the current capability snapshot (sent on `session:join`).
    pub fn capabilities_json(&self) -> serde_json::Value {
        let cfg = &self.config;
        serde_json::json!({
            "available": cfg.enabled(),
            "running": self.is_running(),
            "codecs": if cfg.enabled() {
                let mut v = vec!["h264"];
                if cfg!(feature = "av1") {
                    v.push("av1");
                }
                v
            } else {
                Vec::new()
            },
            "capture": cfg.capture,
            // 阶段2 LAN 直连地址（"ip:port"）：浏览器同网段探测 → 优先
            // http://<addr>/agent/desktop/stream 直连拉流。未开启 → []。
            "lan_addrs": cfg.lan_addr.clone().into_iter().collect::<Vec<_>>(),
        })
    }
}

/// The manager owns the capture+encode loop lifecycle. When the session that
/// created it is torn down (agent reconnect / run_session exit), dropping the
/// manager must stop any still-running loop — otherwise a reconnect leaves the
/// old loop encoding and POSTing forever (observed as multiple parallel full
/// desktop encode loops after a relay restart).
impl Drop for DesktopManager {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        // tokio::sync::Mutex::get_mut is available because `&mut self` proves
        // exclusive ownership (no other holder can be in a scope).
        if let Some(task) = self.task.get_mut().take() {
            task.abort();
        }
    }
}

/// 退出路径已广播给浏览器的消息种类（[`RunGuard`] 据此决定是否补发
/// `desktop:stopped`）。浏览器侧：`desktop:started{error}` 与
/// `desktop:stopped` 都会把桌面视图退回终端（`web/session.js`），
/// 二者择一即可，不能都发（会多一次"桌面已关闭"toast）。
const EXIT_NONE: u8 = 0;
/// 循环已自行广播 `desktop:stopped`（正常退出路径）。
const EXIT_STOPPED: u8 = 1;
/// 循环已广播 `desktop:started{error}`（捕获源打不开/编码器初始化失败等早退）。
const EXIT_STARTED_ERROR: u8 = 2;

/// 一次桌面运行的收尾 guard（MYS-2765 #1）：Drop 里保证 `running` 归零并把
/// 停用状态广播给浏览器，任务 `panic` 展开时同样执行（Drop 在 unwind 中运行）。
///
/// 两个关键约束：
/// 1. **只有当前代**才能清 `running`。stop 超时 abort / 旧任务慢退出时新代
///    已经在跑，旧代退出若也清 `running`，会把新流标记成未运行，下一次
///    `start()` 就会重复拉起第二个编码循环。
/// 2. 循环已自行广播过 `desktop:stopped`（正常退出）或 `desktop:started{error}`
///    （早退）时不再补发，避免浏览器收到重复的"桌面已关闭"。
struct RunGuard {
    generation: Arc<AtomicU64>,
    mine: u64,
    running: Arc<AtomicBool>,
    post: PostFn,
    /// 与循环共享的退出状态（[`EXIT_NONE`]/[`EXIT_STOPPED`]/[`EXIT_STARTED_ERROR`]）。
    exit_state: Arc<AtomicU8>,
}

impl RunGuard {
    /// 仍在当前代（`running` 归零不应由本代负责的情况返回 false）。
    fn is_current(&self) -> bool {
        self.generation.load(Ordering::SeqCst) == self.mine
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if !self.is_current() {
            // 旧代任务退出：新代已接管 running 语义，什么都不要动。
            tracing::debug!(
                generation = self.mine,
                current = self.generation.load(Ordering::SeqCst),
                "desktop loop of superseded generation exited"
            );
            return;
        }
        let was_running = self.running.load(Ordering::SeqCst);
        // 循环早退/panic：`running` 还是 true 说明浏览器那侧仍认为流在跑，
        // 必须补一条 `desktop:stopped` 让面板状态一致。已广播过 stopped 或
        // started-error 的路径跳过（浏览器已拿到终态）。
        //
        // 先广播再清 `running`：`running=false` 是"可以再次 start"的信号，
        // 若先清再发，并发的 `start()` 可能已经拉起新流，这条 stopped 就会
        // 把新流误关掉。
        if was_running && self.exit_state.load(Ordering::SeqCst) == EXIT_NONE {
            (self.post)(serde_json::json!({ "type": "desktop:stopped", "payload": {} }));
        }
        self.running.store(false, Ordering::SeqCst);
        tracing::debug!(
            generation = self.mine,
            was_running,
            "desktop loop exited — running cleared"
        );
    }
}

/// Encode-resolution scale steps (fraction of the capture size). Length 1
/// disables the adaptive resolution entirely — MYS-886: 用户明确"禁止自动
/// 降低分辨率"(对比 rustdesk 太糊)。码率完全交给 AV1 CBR 在固定分辨率
/// 下控制(两者实测 60/60 帧码率受控在预算 ~10-60% 内)。
/// 若将来要恢复自适应分辨率, 改回 &[1.0, 0.75, 0.5, 0.375] 即可。
const SCALES: &[f64] = &[1.0];

/// Frame-stride steps for our own frame skipping (1 = encode every capture
/// frame). Effective encode fps = `cfg.fps / STRIDES[i]` → 15/7/5/3 fps.
/// Skipping frames is how we hold the *average* bitrate under the ceiling
/// without OpenH264's RC jumping in and black-screening the stream.
const STRIDES: &[u32] = &[1, 2, 3, 5];

/// 连续捕获失败次数上限：超过则终止循环并回传 `desktop:error`。
///
/// 设 150 而不是 30：Windows 上屏幕 DC 句柄会在锁屏/安全桌面/显示模式
/// 切换后失效（BitBlt err=6），GDI 捕获自愈需要重建上下文，得给足重试
/// 窗口（约 10s @ 15fps）才能跨过瞬时失效而非误杀整个桌面流。
const MAX_CAPTURE_ERRORS: u32 = 150;

/// 编码器内部 AUTO 关键帧兜底间隔（秒）。关键帧实际节奏由外部动态控制
/// （MYS-886 需求7-1：静止 4.5s / 活跃 1.5s 心跳 IDR）；kf_max_dist 只是
/// 编码器最晚自动插关键帧的兜底，保证外部 force_idr 失效时仍可 seek。
pub const KF_AUTO_MAX_SECS: f64 = 5.0;

/// 静止/活跃关键帧间隔（毫秒）。MYS-886 需求7-1：静止画面 P 帧近 0 字节，
/// 关键帧是唯一带宽开销 → 心跳 IDR 从 500ms 拉长到 4s（带宽降至 1/8×）；
/// 活跃（帧均字节超阈值）时 1.5s 一个 IDR 保持 seek 与参考链健康。
/// 判定用 [`avg_frame_bytes`]：> [`KF_ACTIVE_BYTES_FRAME`] 视为活跃。
/// 静止间隔取 4s：浏览器端已不因静止无新帧而把 e2e 累加虚高（见
/// desktop.js 静止判定），渲染停住只是"画面本来就静止"，交互首帧由
/// pipeline 的"有新帧立即编码"保证即时恢复——长间隔同时压低静态带宽
/// （对齐 rustdesk 静止低带宽，MYS-886）。
pub const KF_QUIET_MS: u64 = 4000;
/// 活跃期 IDR 6s（原 1.5s）：IDR≈5×P 帧，1.5s 间隔吃掉 ~12% 动态带宽且在
/// WebCodecs 端是解码队列尖峰来源。接入/参考链断裂由浏览器 reqkey 即时兜底
/// （对齐 rustdesk 直播无周期 IDR 的语义，active sanity 点保留 6s 一个）。
pub const KF_ACTIVE_MS: u64 = 6000;
/// 帧均字节阈值：超过则视为活跃内容（需要高频关键帧）。
pub const KF_ACTIVE_BYTES_FRAME: f64 = 2048.0;

/// relay 拥塞触发的 IDR 请求最小间隔（MYS-2837）。
///
/// 软编一颗关键帧要 250–500ms（AV1 720p）；拥塞持续期间每一拍都请求 IDR，
/// 编码器就一直出关键帧、delta 反而更少，恢复被拖长。1s 既保证"远快于
/// 4–6s 的周期 IDR"，又不至于把编码器钉死在 IDR 上。
pub const CONGEST_IDR_MIN_GAP_MS: i64 = 1000;

/// 动态关键帧间隔由 [`KF_QUIET_MS`]/[`KF_ACTIVE_MS`] 取代旧的 500ms 固定
/// 静止心跳（MYS-886 需求7-1：静止 4s 一个 IDR，带宽显著低于 relay 观看者
/// 30s 空闲超时，不会误判断流）。

/// 帧级码率守卫（MYS-886 用户方案：拖动复杂窗口时 AV1 CBR 瞬时
/// overshoot 3-4×目标（实测 4000kbps 顶满上行 → fps 塌到 1）。ABR 每 10 帧
/// 才评估、QoS 每 3s 才调 ratio——都太慢。guard 每帧统计 1s 滑窗实际字节率，
/// 超预算立即收紧编码器 overshoot QP 档（帧级快环），低于预算 60% 且稳住
/// 再逐档恢复。fps 全程不动（用户铁律），画质换流畅。
pub struct BitrateGuard {
    /// 码率预算（bps）：= ABR eff_max（含 EMA 带宽上限与 QoS 缩放）。
    budget_bps: u64,
    /// 1s 滑窗 (时刻秒, 字节)。
    window: std::collections::VecDeque<(f64, usize)>,
    /// 当前收紧档位 0..=MAX_LEVEL。每档收紧一次 QP 上限。
    level: u32,
    /// 收紧后剩余保持帧数（防抖：QP 需要若干帧才反映到字节率）。
    hold_frames: u32,
}

impl BitrateGuard {
    /// 最大收紧档位。每档把 overshoot QP 上限收紧一档；实测档位映射见
    /// 各编码器 `set_overshoot_qp`。
    pub const MAX_LEVEL: u32 = 6;
    /// 收紧后最少保持帧数（~10 帧 ≈ 330ms@30fps）。
    const HOLD_FRAMES: u32 = 10;
    /// 滑窗时长（秒）。
    const WINDOW_SECS: f64 = 1.0;
    /// 超预算即收紧的触发线（预算 ×1.0）。
    const TIGHTEN_RATIO: f64 = 1.0;
    /// 低于预算 ×0.6 才允许恢复（滞后带防震荡）。
    const RELEASE_RATIO: f64 = 0.6;

    pub fn new(budget_bps: u64) -> Self {
        Self {
            budget_bps: budget_bps.max(1),
            window: std::collections::VecDeque::new(),
            level: 0,
            hold_frames: 0,
        }
    }

    /// 当前收紧档位。
    pub fn level(&self) -> u32 {
        self.level
    }

    /// 每个编码帧后调用：`bytes` = 本帧编码字节，`interval_ms` = 距上帧间隔。
    /// 返回 true 表示本帧发生了档位变化（调用方应把新档位下发编码器）。
    pub fn on_frame(&mut self, bytes: usize, interval_ms: f64) -> bool {
        // 时刻用帧间隔累计（相对时间即可，窗口只看差值）。
        let last_t = self.window.back().map(|&(t, _)| t).unwrap_or(0.0);
        let t = last_t + (interval_ms.max(1.0) / 1000.0);
        self.window.push_back((t, bytes));
        while self
            .window
            .front()
            .map_or(false, |&(ot, _)| t - ot > Self::WINDOW_SECS)
        {
            self.window.pop_front();
        }
        let bytes_1s: usize = self.window.iter().map(|&(_, b)| b).sum();
        let actual_bps = bytes_1s as f64 * 8.0;
        let budget = self.budget_bps as f64;

        if self.hold_frames > 0 {
            self.hold_frames -= 1;
            return false;
        }

        if actual_bps > budget * Self::TIGHTEN_RATIO && self.level < Self::MAX_LEVEL {
            self.level += 1;
            self.hold_frames = Self::HOLD_FRAMES;
            return true;
        }
        if actual_bps < budget * Self::RELEASE_RATIO && self.level > 0 {
            self.level -= 1;
            self.hold_frames = Self::HOLD_FRAMES;
            return true;
        }
        false
    }

    /// 预算变化（EMA 带宽/QoS 缩放更新）时同步；预算下调时立即按新预算
    /// 判断（下一帧生效），不清窗口。
    pub fn set_budget(&mut self, budget_bps: u64) {
        self.budget_bps = budget_bps.max(1);
    }
}

/// The capture → convert → encode → mux → post loop.
/// Handles OpenH264's penalty frame-skipping (observed on high-motion
/// 编码器降级决策（R5#84 慢帧 / R5#85 故障热备统一出口）：返回应降级到的
/// 下一档 codec（av1→h264，MYS-954 VP8/VP9 已移除），None = 不降。触发条件二选一：
/// 连续 [`SLOW_ENCODE_TRIGGER`] 帧单帧编码 > [`SLOW_ENCODE_MS`]（CPU 跑
/// 不动，慢），或连续 [`ENCODE_ERR_TRIGGER`] 帧 encode 返回 Err（编码器
/// 实际故障/崩溃，坏）。已降级过（`already_degraded`，一次性防重建风暴）
/// 或已是末档（h264，`next_lower_codec` 返回 None）都不再降。
const SLOW_ENCODE_TRIGGER: u32 = 10;
/// 编码器故障热备阈值（R5#85）：encode 连续返回 Err 达此数即判定编码器
/// 故障，降级到更低 codec（区别于 #84 的"慢"——这是"坏"）。
const ENCODE_ERR_TRIGGER: u32 = 5;

fn next_degrade_codec(codec: &str, slow_streak: u32, err_streak: u32, already_degraded: bool) -> Option<String> {
    if already_degraded {
        return None;
    }
    let hit = slow_streak >= SLOW_ENCODE_TRIGGER || err_streak >= ENCODE_ERR_TRIGGER;
    if !hit {
        return None;
    }
    next_lower_codec(codec)
}

/// 编码器降级重建（R5#84 / R5#85 共用）：重建为 `lower` codec 并回写实际
/// 生效档。参数集变化 → `mp4_cfg` 置 None + `seq` 重置（下个 IDR 携带新
/// 参数集重发 init，广播给所有 viewer）；`force_idr` 让重建后首帧即关键帧。
/// 成功返回实际生效 codec，失败 Err（调用方置 `encode_degraded` 防重建风暴）。
async fn rebuild_encoder_degrade(
    enc: &mut Box<dyn encoder::VideoEncoder>,
    cfg: &mut DesktopConfig,
    lower: &str,
    enc_w: usize,
    enc_h: usize,
    mp4_cfg: &mut Option<mp4::Mp4Config>,
    seq: &mut u32,
) -> Result<String, String> {
    let (new_enc, actual) = encoder::create_encoder_fallback(
        lower,
        enc_w as u32,
        enc_h as u32,
        cfg.max_bps,
        cfg.fps,
        cfg.quality,
        cfg.monochrome,
    )?;
    *enc = new_enc;
    cfg.codec = actual.clone();
    if mp4_cfg.is_some() {
        *mp4_cfg = None;
        *seq = 1;
    }
    enc.force_idr();
    Ok(actual)
}

/// 一次桌面运行的共享句柄：`DesktopManager` 克隆出的原子量 + 回传函数。
///
/// 这些句柄在抓帧/编码循环里被反复读写（QoS 缩放、目标 fps、灰度开关、
/// 浏览器 reqkey），全部无锁原子，循环内不持有任何 manager 借用——stop 与
/// 编码可以真正并发。收成一个结构避免十几个位置参数（顺序错了编译器不会
/// 报错，之前正是这样埋过 bug）。
struct RunShared {
    /// 回传 relay/浏览器（`desktop:*` 消息）。
    post: PostFn,
    /// 浏览器实测可用带宽（bps，0 = 未上报）。
    bandwidth: Arc<AtomicU64>,
    /// relay 时钟偏移（relay_epoch − 本地_epoch，ms）。
    clock_offset_ms: i64,
    /// 运行时目标帧率（由 QoS 写入，循环按它定编码最小间隔）。
    fps_ctl: Arc<std::sync::atomic::AtomicU32>,
    /// QoS 码率缩放（千分比）。
    qos_scale: Arc<std::sync::atomic::AtomicU32>,
    /// 距上次 QoS 采样的编码帧数（供 DYNAMIC_SCREEN 判定）。
    qos_frames: Arc<AtomicU64>,
    /// 编码器当前目标码率（bps，供 QoS ratio 限幅）。
    qos_bitrate: Arc<AtomicU64>,
    /// 实际编码分辨率（打包 `w << 32 | h`），供 QoS 码率基准与面板数值。
    qos_encode_dims: Arc<AtomicU64>,
    /// 灰度像素级开关（H264 走 UV 置 128）。
    gray: Arc<AtomicBool>,
    /// 目标单色编码状态（`gray && codec=="av1"` 的派生值）。
    ///
    /// MYS-2837：循环每拍把它与 `cfg.monochrome`（当前编码器的真实状态）
    /// 比对，不同就**原地**重建编码器并重发 init，而不是让管理面 stop→start
    /// 整条流。原地重建复用"分辨率变更重配"路径：`mp4_cfg=None` + `seq=1`
    /// 让下一个 IDR 携带新参数集并广播 init，relay 的 DesktopStream 实例
    /// 不变，现有 viewer 直接收到新 init。
    mono_target: Arc<AtomicBool>,
    /// 目标编码方案（av1/h264）。与 [`Self::mono_target`] 同一个理由：
    /// 热切换 codec 也走原地重建，不再 stop→start 整条桌面流。
    codec_target: Arc<std::sync::RwLock<String>>,
    /// 浏览器 reqkey：下一个编码帧强制 IDR。
    idr_request: Arc<AtomicBool>,
    /// 浏览器 reqkey {reinit:true}：下一个关键帧重发 init 段。
    reinit_request: Arc<AtomicBool>,
    /// 最近一次真实新帧墙钟（ms）。
    last_active_at: Arc<std::sync::atomic::AtomicI64>,
    /// 退出状态（[`EXIT_NONE`]/[`EXIT_STOPPED`]/[`EXIT_STARTED_ERROR`]），
    /// 供 [`RunGuard`] 决定是否补发 `desktop:stopped`。
    exit_state: Arc<AtomicU8>,
    /// 所选显示器原点（打包 `x << 32 | y`）：循环在打开/重建捕获源后写入，
    /// `handle_mouse` 读它做坐标补偿（MYS-2765 #10）。
    capture_origin: Arc<AtomicI64>,
    /// 启动配置里的 **X display 串**（`--desktop-display` 非纯数字时才有值，
    /// 如 `:0`）。序号选屏时用它做 X 连接，避免浏览器切屏把启动配置丢掉
    /// （MYS-2765 #9：没有 `$DISPLAY` 的 systemd 服务里切屏会连不上）。
    x_display: Option<String>,
    /// 正在运行的桌面流按需抓帧注册槽（pipeline 退出时通过 guard 自动清理）。
    live_stream: Arc<std::sync::Mutex<Option<computer_use::LiveStreamSnapshot>>>,
}

/// 把捕获源原点写进共享原子（MYS-2765 #10）。
fn store_origin(dst: &Arc<AtomicI64>, origin: (i32, i32)) {
    dst.store(capture::pack_origin(origin.0, origin.1), Ordering::Relaxed);
}

/// desktops at 200-800 kbps: RC drops nearly every P frame): skipped frames
/// are never POSTed, the bitrate is pinned to the ceiling while skipping, and
/// a persistently high skip ratio degrades the encode resolution until the
/// encoder can actually produce frames again (a fresh init segment is then
/// replayed to every viewer). Quiet scenes restore the resolution step by step.
async fn run_desktop_loop(
    cfg: DesktopConfig,
    running: Arc<AtomicBool>,
    shared: RunShared,
) {
    // 序号选屏时 X 连接串取启动配置的 `--desktop-display`（非数字），
    // 不能让浏览器切屏把它丢掉（MYS-2765 #9）。
    let x_display = shared.x_display.clone();
    let src = match capture::open_source(
        &cfg.capture,
        cfg.display.as_deref(),
        x_display.as_deref(),
    ) {
        Ok((src, backend)) => (src, backend),
        Err(e) => {
            tracing::error!("desktop capture open failed: {}", e);
            (shared.post)(serde_json::json!({
                "type": "desktop:started",
                "payload": { "codec": cfg.codec, "error": format!("capture unavailable: {e}") }
            }));
            // 已广播终态（started{error}）：guard 不再补 stopped。
            shared.exit_state.store(EXIT_STARTED_ERROR, Ordering::SeqCst);
            return;
        }
    };
    let (src, backend) = src;
    run_desktop_pipeline(cfg, running, shared, src, backend).await;
}

/// The capture → convert → encode → mux → post pipeline. Split from
/// [`run_desktop_loop`] so tests can inject a synthetic [`capture::FrameSource`].
async fn run_desktop_pipeline(
    cfg: DesktopConfig,
    running: Arc<AtomicBool>,
    shared: RunShared,
    mut src: Box<dyn capture::FrameSource>,
    backend: String,
) {
    let RunShared {
        post,
        bandwidth,
        clock_offset_ms,
        fps_ctl,
        qos_scale,
        qos_frames,
        qos_bitrate,
        qos_encode_dims,
        gray,
        mono_target,
        codec_target,
        idr_request,
        reinit_request,
        last_active_at,
        exit_state,
        capture_origin,
        // 只在 run_desktop_loop（打开捕获源）用到，pipeline 不用。
        x_display: _,
        live_stream,
    } = shared;
    // cfg 需可变：编码器 fallback 后回写实际 codec。
    let mut cfg = cfg;
    // 光标独立通道（R5#64）：X11 GetImage 不含光标层，远程用户看不到鼠标
    // 指针。注入位置回调 → `desktop:cursor {x,y,shown}` 轻量消息（100ms 节流，
    // 光标移动不触发整帧重编码）。须在 src move 进抓帧线程前设置。
    let cursor_post = post.clone();
    src.set_cursor_cb(Box::new(move |x, y, shown| {
        (cursor_post)(serde_json::json!({
            "type": "desktop:cursor",
            "payload": { "x": x, "y": y, "shown": shown }
        }));
    }));
    // 多显示器最小子集（R5#136-146）：move 前枚举远端显示器拓扑，随
    // desktop:started 上报（浏览器/运维可见远端多屏；X11 实现返回 RANDR
    // 输出，其它后端空）。
    let monitors = src.list_monitors();
    // 鼠标注入原点（MYS-2765 #10）：序号选屏时捕获画面只是虚拟桌面的一块，
    // 浏览器发来的坐标是画面内的，注入前必须加上该屏原点。源在被 move 进
    // 抓帧线程之前先写一次（首帧到达前浏览器就可能发点击），之后由抓帧线程
    // 每拍同步（显示器被挪动 / DXGI 重建都会改它）。
    let src_origin = src.origin();
    let src_res = src.resolution();
    store_origin(&capture_origin, src_origin);
    // R5 #127 内存池：编码循环帧 buffer 池（capture 借出 + 主循环归还环形）。
    let frame_pool = std::sync::Arc::new(FramePool::new(4));
    // 截图线程化（rustdesk capture 线程对齐）：capture 挪到独立线程持续
    // 抓帧，编码循环 try_latest 非阻塞取最新帧——抓帧（X11/DXGI）不再拖慢
    // 编码，慢抓帧时跳帧追最新。src 被 move 进抓帧线程。
    // R5 #127 第三块：池注入 capture 线程（next_frame 借出 bgra，主循环归还，
    // 帧 buffer 环形复用）。
    //
    // `spawn_full` 额外把捕获源原点每拍同步进 `capture_origin`（鼠标注入用，
    // MYS-2765 #10）：源 move 进线程后外部再取 `origin()` 就已不可得。
    let threaded = match capture::ThreadedFrameSource::spawn_full(
        src,
        cfg.capture_fps,
        Some(frame_pool.clone()),
        Some(capture_origin.clone()),
    ) {
        Ok(t) => t,
        Err(e) => {
            (post)(serde_json::json!({
                "type": "desktop:started",
                "payload": { "codec": cfg.codec, "error": format!("capture thread failed: {e}") }
            }));
            exit_state.store(EXIT_STARTED_ERROR, Ordering::SeqCst);
            return;
        }
    };
    // 将正在运行的抓帧线程暴露给 MCP `desktop_screenshot`（同屏直接复用，
    // 避免与 DXGI 视频流并发重复 DuplicateOutput）；退出/panic 时由 guard 清理。
    let active_mon_idx = cfg
        .display
        .as_deref()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .or_else(|| {
            monitors.iter().position(|m| {
                (m.x, m.y) == src_origin
                    && m.width as usize == src_res.0
                    && m.height as usize == src_res.1
            })
        })
        .or_else(|| monitors.iter().position(|m| m.is_primary))
        .unwrap_or(0);
    struct LiveStreamGuard(Arc<std::sync::Mutex<Option<computer_use::LiveStreamSnapshot>>>);
    impl Drop for LiveStreamGuard {
        fn drop(&mut self) {
            if let Ok(mut g) = self.0.lock() {
                *g = None;
            }
        }
    }
    if let Ok(mut g) = live_stream.lock() {
        *g = Some(computer_use::LiveStreamSnapshot {
            monitor_index: active_mon_idx,
            backend: backend.clone(),
            hub: threaded.snapshot_hub(),
            monitor: monitors.get(active_mon_idx).cloned(),
        });
    }
    let _live_stream_guard = LiveStreamGuard(live_stream.clone());
    let (w0_raw, h0_raw) = threaded.resolution();
    // MYS-2765 #5：奇数分辨率不再拒绝启动（真实存在 1366x767 / 1919x1079
    // 这类屏），统一裁剪到偶数后进入转换/编码。奇数行/列本身就无法进 4:2:0，
    // 裁掉最后一行一列是唯一无损选择（不是缩放、不改变其余像素）。
    let (mut w0, mut h0) = (w0_raw & !1, h0_raw & !1);
    // R5 #127 启动摊分：预分配 cfg 尺寸 buffer（后续借出复用）。
    frame_pool.prealloc(2, w0_raw * h0_raw * 4);
    if w0 < 2 || h0 < 2 {
        (post)(serde_json::json!({
            "type": "desktop:started",
            "payload": { "codec": cfg.codec, "error": format!("resolution {w0_raw}x{h0_raw} too small") }
        }));
        exit_state.store(EXIT_STARTED_ERROR, Ordering::SeqCst);
        return;
    }
    if (w0, h0) != (w0_raw, h0_raw) {
        tracing::info!(
            captured = %format!("{w0_raw}x{h0_raw}"),
            encode = %format!("{w0}x{h0}"),
            "desktop: odd capture resolution trimmed to even for 4:2:0"
        );
    }

    let (mut enc, actual_codec) = match encoder::create_encoder_fallback(
        &cfg.codec,
        w0 as u32,
        h0 as u32,
        cfg.max_bps,
        cfg.fps,
        cfg.quality,
        cfg.monochrome,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            (post)(serde_json::json!({
                "type": "desktop:started",
                "payload": { "codec": cfg.codec, "error": format!("encoder init failed: {e}") }
            }));
            exit_state.store(EXIT_STARTED_ERROR, Ordering::SeqCst);
            return;
        }
    };
    if actual_codec != cfg.codec {
        tracing::warn!(requested = %cfg.codec, actual = %actual_codec, "desktop codec fell back");
    }
    cfg.codec = actual_codec;
    // ABR 上限：用户 max_bps>0 用其值，否则用 rustdesk 模型（base×quality）。
    // 小分辨率（如 320x180 测试/低端屏）`base×quality` 可能低于 min_bps，
    // 必须顶到 min_bps——否则 Abr::new 断言 min<=max 直接 panic 冲掉整个
    // 桌面流（rate.rs:27 实测崩溃路径）。
    let abr_ceiling = if cfg.max_bps > 0 {
        cfg.max_bps.max(cfg.min_bps)
    } else {
        encoder::target_bitrate(w0 as u32, h0 as u32, 0, cfg.quality).max(cfg.min_bps)
    };
    let mut abr = rate::Abr::new(cfg.min_bps, abr_ceiling);
    // QoS ratio 的 current_bitrate 基准：同步编码器当前目标码率（bps）。
    qos_bitrate.store(abr_ceiling, std::sync::atomic::Ordering::Relaxed);
    // 实际编码分辨率同步给 QoS（码率基准 / 面板数值必须按真实尺寸算）。
    store_encode_dims(&qos_encode_dims, w0 as u32, h0 as u32);

    // fMP4 config is final once the first IDR carries SPS/PPS at the *current*
    // encode resolution; a resolution change rebuilds both.
    let mut mp4_cfg: Option<mp4::Mp4Config> = None;
    let mut seq: u32 = 1;
    // fMP4 时间线只按"实际 POST 的帧"推进：跳帧/空帧不推 pts。否则
    // moof 之间出现时间空洞 → 浏览器 SourceBuffer range 断裂成 N 段,
    // 播放头掉进空洞尾部 stall（实测 readyState=1 + 22s lag、11 个
    // range）。连续时间线是 MSE 实时流的硬要求。
    let mut pts_ms: u64 = 0;
    let frame_ms = (1000.0 / cfg.fps).round() as u64;
    // 墙上时间跟踪（心跳与"多久没 POST"的判断用真实时间, 不用 pts）。
    let mut wall_ms: u64 = 0;

    // Adaptive encode resolution.
    let mut scale_idx: usize = 0;
    let mut enc_w: usize = w0;
    let mut enc_h: usize = h0;
    let mut byte_win: VecDeque<u32> = VecDeque::new();
    const OBS: usize = 48;
    let mut since_change: u32 = 0;

    // 码率预算（字节/帧）取自编码上限: max_bps / 8 / fps, 与 ABR 一致
    // 用弱网上限（带宽 clamp）。高熵时帧平均超预算 → 分辨率阶梯降级
    // （模糊但不丢帧）; 预算富余 → 逐档恢复。
    let mut stride_idx: usize = 0;

    tracing::info!(
        width = %w0, height = %h0, fps = %cfg.fps, backend = %backend,
        "desktop capture started"
    );
    (post)(serde_json::json!({
        "type": "desktop:started",
        "payload": {
            "codec": cfg.codec, "width": w0, "height": h0, "fps": cfg.fps,
            "min_kbps": cfg.min_bps / 1000, "max_kbps": cfg.max_bps / 1000,
            "backend": backend,
            "display": cfg.display,
            "displays": monitors.iter().map(|m| {
                serde_json::json!({
                    "name": m.name, "width": m.width, "height": m.height,
                    "x": m.x, "y": m.y,
                })
            }).collect::<Vec<_>>(),
        }
    }));

    // QoS 动态帧率：fps 是"两次编码的最小间隔"（上限节奏），不是硬节拍。
    // 反馈来自浏览器端到端延时（见 on_qos_delay），由 fps_ctl 读入。
    let start = std::time::Instant::now();
    let mut frame_idx: u64 = 0;
    // 上次强制 IDR 的虚拟墙钟（wall_ms 时基）。动态关键帧节拍用它判断
    // 是否到间隔（静止 KF_QUIET_MS / 活跃 KF_ACTIVE_MS，MYS-886 需求7-1）。
    let mut last_kf_wall: u64 = 0;
    // 上次编码/上次墙钟采样点（真实时间，见下方循环内说明）。
    let mut last_encode = std::time::Instant::now();
    let mut last_wall = std::time::Instant::now();
    // 最近一次**真实编码**的原始像素（静态 IDR / reqkey 重编用）。转换完成后
    // 把帧 buffer 直接 move 进来（零拷贝，旧 buffer 归还池），见
    // [`retain_last_encoded`]。旧实现每 ≥500ms 才 clone 采样一次：一串变化
    // 的最后几帧落在采样窗口内时，静态心跳 IDR 会重编更早的画面，浏览器
    // 每 4s 被"倒回"旧画面（MYS-2765 验收复核）。
    let mut last_static: Option<(usize, usize, Vec<u8>)> = None;
    // 编码耗时预算（R2 甲19/20 / R5#84）：连续 ≥10 帧单帧编码 >66ms 判定
    // 当前 codec 在软编上不堪重负，降级到更低复杂度的 codec（av1→h264，
    // 复用 fallback 链）。避免"持续超帧预算 → e2e 堆积 → QoS 误判拥塞"的
    // 假阳性路径；降级一次性，成功后重置计数。
    let mut slow_encode_streak: u32 = 0;
    // 编码器故障热备（R2 乙77 / R5#85）：encode 返回 Err 连续计数——编码器
    // 实际故障/崩溃（区别于 #84 的慢帧），达 ENCODE_ERR_TRIGGER 即降级。
    let mut encode_err_streak: u32 = 0;
    let mut encode_degraded = false;
    // 灰度（单色）原地重建的退避时刻（虚拟墙钟 ms）。重建失败时置为
    // `wall_ms + 1000`，避免每帧重试把编码循环拖死；成功后不再参与判断
    // （`mono_target == cfg.monochrome` 即为稳态）。
    let mut mono_retry_at: u64 = 0;
    // 灰度重建后"立刻重发 init"的标记（MYS-2837）。重建时已清 `mp4_cfg`，
    // 但只有下一颗关键帧才会落 init；静止桌面要等到 4s 静默 IDR——用户看到
    // 的就是"切了灰度，画面几秒不变"。这里置位让本轮立即产一颗关键帧。
    let mut mono_resend_idr = false;
    const SLOW_ENCODE_MS: f64 = 66.0;
    // moof 复用 muxer（R5#45）：tfhd 模板缓存，每帧只重建变化部分，
    // 减少高频路径的 moof 构建分配。
    let muxer = mp4::Mp4Muxer::new();
    // 帧级码率守卫（MYS-886）：预算每帧同步自 ABR eff_max（EMA 带宽 × QoS 缩放）。
    let mut br_guard = BitrateGuard::new(1_000_000);

    while running.load(Ordering::SeqCst) {
        // 慢编码时 gap 已超过 min_gap，下面的节拍 sleep 不会执行；持续变化的
        // 捕获源也不会走无帧 sleep。每拍显式让出执行权，避免同步软编码连续
        // 占住 Tokio worker，让同线程的上行任务积压数秒后才一次性发帧。
        tokio::task::yield_now().await;
        // 灰度（AV1 单色）原地重建（MYS-2837）：`desktop:gray` 只更新目标值
        // [`RunShared::mono_target`]，真正的编码器重建在这里做——放在取帧之前，
        // 静止桌面（capture 线程不出新帧）也能立刻生效，不必等下一帧内容。
        //
        // 旧实现让管理面 stop→start 整条流：relay 侧 `desktop:stopped` 会删掉
        // DesktopStream、`desktop:started` 再建新的，而新流的首个 init 排在
        // 上行积压队列末尾被"丢旧保新"当陈旧媒体帧丢掉——relay 永远等不到
        // init，浏览器就永久停在"正在通过中继（Relay）拉流…"（实测 AV1
        // 720p/1080p 均可复现）。原地重建不换 DesktopStream 实例：`mp4_cfg`
        // 清空 + `seq` 归 1 让下一个 IDR 带新参数集，`set_init` 覆盖缓存并
        // 广播给现有 viewer，不存在"新流第一个 init 被丢"的窗口。
        //
        // 判据是"目标 codec/单色"与"当前编码器状态"的差：切 codec 与切灰度
        // 走同一处重建，不会各写一套。
        let want_codec = codec_target
            .read()
            .map(|c| c.clone())
            .unwrap_or_else(|_| cfg.codec.clone());
        let want_mono = mono_target.load(Ordering::Relaxed);
        if (want_codec != cfg.codec || want_mono != cfg.monochrome) && wall_ms >= mono_retry_at {
            match encoder::create_encoder_fallback(
                &want_codec,
                enc_w as u32,
                enc_h as u32,
                cfg.max_bps,
                cfg.fps,
                cfg.quality,
                want_mono,
            ) {
                Ok((new_enc, actual)) => {
                    enc = new_enc;
                    cfg.monochrome = want_mono;
                    cfg.codec = actual.clone();
                    // MYS-2837（返修）：回退成功后必须把**目标**收敛到实际
                    // 生效的 codec。判据是 `want_codec != cfg.codec`；若只改
                    // cfg.codec 而把目标留在 `want_codec`，下一帧又判定"目标
                    // 与现状不符"→ 每帧重建编码器、每帧把 seq 归 1、每帧重发
                    // init（relay 侧 viewer 被反复重置，流等于不可用）。
                    // 语义上也该收敛：用户要的 codec 不可用时已经降级成功，
                    // 每帧重试既救不回来、也在空转；用户再次显式切换会重写
                    // 目标（`set_codec`），届时再试。
                    if actual != want_codec {
                        tracing::warn!(
                            requested = %want_codec,
                            actual = %actual,
                            "desktop codec fell back during runtime rebuild — target converged to actual"
                        );
                        if let Ok(mut c) = codec_target.write() {
                            *c = actual;
                        }
                    }
                    // 参数集变了：下个关键帧必须重新携带并广播 init 给所有
                    // viewer（与"分辨率变更重配"同一条路径）。
                    mp4_cfg = None;
                    seq = 1;
                    enc.force_idr();
                    last_kf_wall = wall_ms;
                    // 下一拍即使没有新帧也要用最近一帧重编一颗关键帧，把新
                    // init 立刻送给 viewer（等价于 reqkey，但不走浏览器往返）。
                    mono_resend_idr = true;
                    tracing::info!(
                        monochrome = want_mono,
                        codec = %cfg.codec,
                        "desktop encoder rebuilt in place (codec/monochrome change)"
                    );
                }
                Err(e) => {
                    // 保持旧编码器继续出流，1s 后再试——不因一次失败把整条
                    // 桌面流打掉。
                    mono_retry_at = wall_ms + 1000;
                    tracing::error!("encoder runtime rebuild failed: {e} — keeping current encoder");
                }
            }
        }
        let cur_fps = fps_ctl.load(Ordering::SeqCst).clamp(1, 60);
        enc.set_frame_rate(cur_fps as f32);
        let min_gap = Duration::from_secs_f64(1.0 / cur_fps as f64);
        // 墙钟按真实时间推进——静止无帧时也要走，否则 IDR 节拍被推没
        // （IDR 是解码端 seek/清空后的重同步点，必须周期性刷新）。
        let now_wall = std::time::Instant::now();
        wall_ms += now_wall.duration_since(last_wall).as_millis() as u64;
        last_wall = now_wall;

        // 动态关键帧节拍（MYS-886 需求7-1）：由内容活跃度决定 IDR 间隔。
        // 静止（帧均字节 ≤ 阈值）时 P 帧近 0 字节，关键帧是唯一带宽开销
        // → 静止 KF_QUIET_MS / 活跃 KF_ACTIVE_MS 一 IDR。首帧强制 IDR
        // （同时就是 init 段的参数集）。IDR 决策只在"确有帧可编"时做：
        // 动态走新帧路径；静态用最近一帧按周期/reqkey 重编（viewer 可加入、
        // 参考链可刷新），静止其余时刻不空转编码（rustdesk would-block 语义）。
        let kf_ms = kf_interval_ms_for(avg_frame_bytes(&byte_win));

        // 取帧；无新帧时若 reqkey 或静态 IDR 到期 → 用最近一帧重编 IDR。
        // synthetic=true 标记静态心跳帧：它必须照常 POST（viewer 可加入/
        // 参考链可刷新），但**不计入 QoS 内容活动**（否则每 4s 一次的心跳
        // IDR 会被当成"内容在变"，fps 保持 30，静态永不闲置）。
        let mut synthetic = false;
        let fr = match threaded.try_latest() {
            Some(f) => {
                // R5#25 空闲回收可见性：真实新帧 = 内容活动。静止（无新帧/
                // 静态 IDR 心跳）时保持 ||last_active_at|| 旧值，qos-ack 据此
                // 上报 active=false，浏览器面板显示"静止"。
                last_active_at.store(unix_ms_now(), std::sync::atomic::Ordering::Relaxed);
                Some(f)
            }
            None => {
                // 无新帧（capture 线程慢于编码，追最新帧跳帧）或线程在报错。
                let ec = threaded.err_count();
                if ec > 0 {
                    // 持续性捕获失败（例如 XWayland 下 root GetImage 抛 BadMatch、
                    // Windows 屏幕 DC 失效）。无限重试只会刷屏且永远黑屏。
                    //
                    // #130 对齐 rustdesk"黑屏 ≤2s 即报错"语义：
                    // - 首帧前失败（frame_idx==0）：没有可回退的画面，重试无意义，
                    //   立即终止并回传（浏览器秒级看到原因，而不是黑屏 150 次）；
                    // - 首帧后失败：首次失败即发 desktop:error 通知（浏览器即时
                    //   看到"捕获异常重试中"），但保留重试窗口（150 次 ≈ 10s，
                    //   Windows GDI 锁屏/安全桌面 DC 失效需重建上下文自愈）——
                    //   这是瞬时失效与持续失效的区分：通知即时、终止延后。
                    if frame_idx == 0 {
                        tracing::error!("desktop capture failed before first frame — giving up immediately");
                        let e = threaded.last_err().unwrap_or_else(|| "capture failed".to_string());
                        (post)(serde_json::json!({
                            "type": "desktop:error",
                            "payload": { "error": format!("capture failed before first frame: {e}") }
                        }));
                        break;
                    }
                    if ec == 1 {
                        // 首帧已出：首次失败立即通知浏览器（黑屏可见化），
                        // 不干等 150 次重试才报错。
                        let e = threaded.last_err().unwrap_or_else(|| "capture failed".to_string());
                        tracing::warn!("desktop capture error (retrying): {e}");
                        (post)(serde_json::json!({
                            "type": "desktop:error",
                            "payload": { "error": format!("capture error, retrying: {e}") }
                        }));
                    } else if ec >= MAX_CAPTURE_ERRORS {
                        tracing::error!("desktop capture failed {ec} frames in a row — giving up");
                        let e = threaded.last_err().unwrap_or_else(|| "capture failed".to_string());
                        (post)(serde_json::json!({
                            "type": "desktop:error",
                            "payload": { "error": format!("capture failed: {e}") }
                        }));
                        break;
                    }
                    tracing::warn!(
                        "capture frame error (thread): {} — retrying ({ec}/{MAX_CAPTURE_ERRORS})",
                        threaded.last_err().unwrap_or_default()
                    );
                }
                // 静态 IDR / reqkey：最近一帧重编一个关键帧（viewer 可加入、
                // 参考链可刷新），否则短轮询等帧，不整拍空转。
                let due = last_static.as_ref().is_some()
                    && (frame_idx == 0
                        || last_kf_wall + kf_ms <= wall_ms
                        || idr_request.load(Ordering::SeqCst)
                        || mono_resend_idr);
                if due {
                    // 决策只读 flag；消费与 force_idr 由下方"有帧即决策"块统一处理。
                    synthetic = true;
                    let (w, h, bgra) = last_static.as_ref().unwrap();
                    // R5 #127：合成帧 bgra 从池借出（复用），处理完归还。
                    Some(pooled_frame(&frame_pool, *w, *h, bgra))
                } else {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    continue;
                }
            }
        };
        let mut fr = match fr {
            Some(f) => f,
            None => continue,
        };
        // 浏览器 reqkey {reinit:true}（MYS-2765 #6）：token 吊销 / 流被 relay
        // 重建后浏览器手里的 init 段已失效。清 `mp4_cfg` 让下一个关键帧重新
        // 携带参数集并发 `desktop:video{kind:init}`（与分辨率变更重配同路径），
        // force IDR 保证不用等到关键帧节拍。
        if reinit_request.swap(false, Ordering::SeqCst) {
            tracing::info!("desktop reinit requested (reqkey) — next key frame resends init");
            mp4_cfg = None;
            seq = 1;
            enc.force_idr();
            last_kf_wall = wall_ms;
        }
        // IDR 决策（仅在确有帧可编时）：首帧 / 周期到期 / reqkey 请求。
        if frame_idx == 0
            || last_kf_wall + kf_ms <= wall_ms
            || idr_request.swap(false, Ordering::SeqCst)
            || mono_resend_idr
        {
            enc.force_idr();
            last_kf_wall = wall_ms;
            mono_resend_idr = false;
        }
        // 有新帧：fps 是两次编码的最小间隔（上限节奏）。间隔已满足 → 立即
        // 编码；未满足 → 等余量再编。
        //
        // MYS-2765 #2：等余量时**不能**直接 `continue`——`try_latest()` 是 take
        // 语义，已经取出的 `fr` 一旦 continue 就永久丢失（没人会再取回来），
        // 表现为每拍白丢一帧：低 fps（QoS 静态 1fps / 背压 15fps）时丢帧比例
        // 极高，交互首帧被推迟一整拍。正确做法：等够余量后先看有没有更新的
        // 帧，有则替换（追最新，缓冲归还池），否则就编码手上这一帧。
        let gap = last_encode.elapsed();
        if gap < min_gap {
            tokio::time::sleep(min_gap - gap).await;
            match pace_next_frame(threaded.try_latest(), fr) {
                Paced::Keep(f) => fr = f,
                Paced::Replace { dropped, keep } => {
                    frame_pool.release(dropped);
                    fr = keep;
                    // 替换进来的是真实内容帧：不再算"静态心跳重编"。
                    synthetic = false;
                    last_active_at.store(unix_ms_now(), std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        last_encode = std::time::Instant::now();
        // 原始行跨度（含奇数宽度时的最后一列）：裁剪只改尺寸，不改 stride。
        let stride = fr.width * 4;
        // MYS-2765 #5：4:2:0 要求宽高为偶数，把捕获尺寸裁剪到偶数进入
        // 转换/编码（裁掉最后一列/行，其余像素不动——不缩放、不重采样）。
        // 运行中尺寸变为奇数时也同样走这条路径并重建编码器。
        let (w, h) = (fr.width & !1, fr.height & !1);
        if w < 2 || h < 2 {
            tracing::warn!(width = fr.width, height = fr.height, "desktop frame too small to encode — skipping");
            frame_pool.release(std::mem::take(&mut fr.bgra));
            continue;
        }
        // display 变更检测（rustdesk 对齐）：捕获源尺寸变了（X11/GDI 轮询、
        // DXGI mode-change）→ 重建编码器到新尺寸 + 重置分辨率阶梯 + 强制
        // IDR 重发 init（mp4_cfg=None 让下个 IDR 携带新参数集广播给所有
        // viewer）。重建失败则保持旧编码器（缩放到新尺寸）不中断流。
        if w != w0 || h != h0 {
            tracing::warn!(old = %format!("{w0}x{h0}"), new = %format!("{w}x{h}"), "display resolution changed — rebuilding encoder");
            w0 = w;
            h0 = h;
            match encoder::create_encoder_fallback(
                &cfg.codec,
                w0 as u32,
                h0 as u32,
                cfg.max_bps,
                cfg.fps,
                cfg.quality,
                cfg.monochrome,
            ) {
                Ok((new_enc, actual)) => {
                    enc = new_enc;
                    if actual != cfg.codec {
                        cfg.codec = actual;
                    }
                    scale_idx = 0;
                    stride_idx = 0;
                    enc_w = w0;
                    enc_h = h0;
                    // ABR ceiling 随新分辨率重算（rustdesk update_bitrate 路径）。
                    let ceiling = if cfg.max_bps > 0 {
                        cfg.max_bps.max(cfg.min_bps)
                    } else {
                        encoder::target_bitrate(w0 as u32, h0 as u32, 0, cfg.quality).max(cfg.min_bps)
                    };
                    abr = rate::Abr::new(cfg.min_bps, ceiling);
                    qos_bitrate.store(ceiling, std::sync::atomic::Ordering::Relaxed);
                    store_encode_dims(&qos_encode_dims, w0 as u32, h0 as u32);
                    mp4_cfg = None;
                    seq = 1;
                    byte_win.clear();
                    since_change = 0;
                    enc.force_idr();
                }
                Err(e) => {
                    // 重建失败：w0/h0 恢复旧值，本帧/后续走缩放路径（旧编码器
                    // 期望旧尺寸，改 enc_w/enc_h 会让 encode 长度断言 panic）。
                    // 下帧仍会触发检测重试。
                    tracing::error!("encoder rebuild after display change failed: {e} — keeping old encoder");
                    w0 = enc_w;
                    h0 = enc_h;
                }
            }
        }
        // srtc 取点在**捕获完成、编码开始前**（用户口径：端到端延时须含
        // 编码全程——编码开始→浏览器解码/渲染完毕）。之前取在 POST 前,
        // 编码耗时（软编 1080p 单帧可达 20-40ms）被漏掉。
        // 校准到 relay 时基：本地墙钟 + 偏移（relay_epoch - 本地_epoch）。
        // 偏移默认 0（未校准, 行为与旧版一致）；校准后 srtc 落在 relay
        // 时间轴上, 浏览器 e2e 不再受 agent/浏览器两机时钟差影响。
        let cap_local = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let capture_ms = (cap_local + clock_offset_ms).max(0) as u64;
        // 编码尺寸守卫（MYS-2765 #5，热路径不得 panic）：编码器重建失败或新帧
        // 比当前编码尺寸小时，转换侧的 `upscale unsupported` 断言会直接冲掉
        // 整个桌面流。此时跳过本帧并留日志，下一拍的尺寸变更检测会重试重建。
        if frame_below_encode_size(w, h, enc_w, enc_h) {
            tracing::warn!(
                frame = %format!("{w}x{h}"),
                encode = %format!("{enc_w}x{enc_h}"),
                "desktop frame smaller than encode size — skipping (encoder rebuild pending)"
            );
            frame_pool.release(std::mem::take(&mut fr.bgra));
            continue;
        }
        let mut i420 = if w == enc_w && h == enc_h {
            color::bgra_to_i420(&fr.bgra, w, h, stride)
        } else {
            color::bgra_to_i420_scaled(&fr.bgra, w, h, stride, enc_w, enc_h)
        };
        // R5 #127：帧 bgra 已消耗（转换完成）。真实帧留作静态心跳/reqkey 重编
        // 的"最近画面"（move，零拷贝），被替换的旧 buffer 与合成帧 buffer 归还池。
        retain_last_encoded(&mut last_static, &mut fr, synthetic, &frame_pool);
        // 灰度模式（web 端可选，弱网省带宽）：编码前把 UV 平面置中性 128，
        // 色度信息≈0，码率显著下降（亮度是弱网下的主观关键）。切换即时生效
        // （下帧起），不重建编码器。
        if gray.load(std::sync::atomic::Ordering::Relaxed) {
            apply_gray(&mut i420);
        }
        let encode_t0 = std::time::Instant::now();
        let encoded = match enc.encode(&i420) {
            Ok(e) => {
                encode_err_streak = 0;
                e
            }
            Err(e) => {
                // 编码器故障热备（R5#85）：连续 encode 报错（区别于 #84 慢帧）
                // 说明编码器实际故障/崩溃。不用 continue 直接丢弃——用空帧
                // 哨兵走统一降级出口（下方 next_degrade_codec 检查 err_streak），
                // 触发则重建为更低 codec；未触发则被下方空帧分支自然跳过。
                encode_err_streak += 1;
                tracing::warn!(streak = encode_err_streak, "encode error: {e}");
                crate::agent::desktop::encoder::EncodedFrame {
                    nalu: Vec::new(),
                    is_idr: false,
                    sps: None,
                    pps: None,
                }
            }
        };
        let encode_ms = encode_t0.elapsed().as_secs_f64() * 1000.0;
        // 编码耗时预算（R5#84）+ 编码器故障热备（R5#85）统一降级出口：
        // 慢帧（连续 >66ms）或故障（连续 Err）任一触发 → 重建为 fallback 链
        // 下一档 codec。一次性（encode_degraded）防重建风暴；h264 末档不再降。
        if !encode_degraded {
            if encode_ms > SLOW_ENCODE_MS {
                slow_encode_streak += 1;
            } else {
                slow_encode_streak = 0;
            }
            if let Some(lower) = next_degrade_codec(
                &cfg.codec,
                slow_encode_streak,
                encode_err_streak,
                encode_degraded,
            ) {
                match rebuild_encoder_degrade(
                    &mut enc,
                    &mut cfg,
                    &lower,
                    enc_w,
                    enc_h,
                    &mut mp4_cfg,
                    &mut seq,
                )
                .await
                {
                    Ok(actual) => {
                        tracing::warn!(
                            codec = %cfg.codec,
                            next = %actual,
                            ms = format!("{encode_ms:.0}"),
                            err_streak = encode_err_streak,
                            "encode degraded to {actual} (soft-encode budget / fault)"
                        );
                        encode_degraded = true;
                    }
                    Err(e) => {
                        tracing::warn!("encode degrade to {lower} failed: {e}");
                        encode_degraded = true;
                    }
                }
                if encoded.nalu.is_empty() {
                    // #85 Err 空哨兵触发降级：本帧无内容可 POST，重建完成后
                    // 下轮再编（#84 慢帧有真实帧，继续走原流程不丢帧）。
                    continue;
                }
            } else if slow_encode_streak >= SLOW_ENCODE_TRIGGER
                || encode_err_streak >= ENCODE_ERR_TRIGGER
            {
                // 达阈值但无档可降（已是 h264 末档）：一次性记录并停止，防刷屏。
                tracing::warn!(
                    ms = format!("{encode_ms:.0}"),
                    err_streak = encode_err_streak,
                    "encode degrade triggered but no lower codec ({}) — keeping",
                    cfg.codec
                );
                encode_degraded = true;
            }
        }
        frame_idx += 1;

        // 防御：RC 仍可能输出空帧（极少数情况）——空帧不 POST，记录为跳帧。
        // （pts 不动：空帧不产生 moof, 推 pts 会造成时间线空洞。）
        if encoded.nalu.is_empty() {
            // 空帧 = 桌面静止。记录为 0 字节（瞬时码率 0）, 让字节窗口在
            // 静默期自然回落、触发分辨率恢复; 不 push 则窗口残留动态期
            // 的大帧会误判"仍超预算"。
            byte_win.push_back(0);
            while byte_win.len() > OBS {
                byte_win.pop_front();
            }
            // 空帧不计入 QoS DYNAMIC_SCREEN 帧数：静止屏持续空转（内容不变
            // 也每拍编码）不能伪装成"动态屏"——否则高延迟会误当作差网
            // 证据，把 fps/码率打压（MYS-886 卡顿死锁的另一半根因）。
            continue;
        }
        // QoS DYNAMIC_SCREEN 统计：只计**实际内容变化**的帧（动态判定）。
        // synthetic（静态心跳 IDR/reqkey 重编）不算——它只是周期重同步，
        // 不表示内容在变（否则静态永不闲置）。
        use std::sync::atomic::Ordering as O;
        if !synthetic {
            qos_frames.fetch_add(1, O::Relaxed);
        }
        // 按实际编码字节入窗: 决策依据 = avg(bytes/frame) vs 预算。
        byte_win.push_back(encoded.nalu.len() as u32);
        while byte_win.len() > OBS {
            byte_win.pop_front();
        }
        since_change += 1;

        // 帧级码率守卫（BitrateGuard，MYS-886 用户方案）：1s 滑窗实测字节率
        // 超 ABR 预算 → 立即收紧 overshoot QP 档（帧级快环，不降 fps）；
        // 低于预算 60% 稳住 → 逐档恢复。ABR（10 帧评估）与 QoS（3s ratio）
        // 是慢环，压不住 CBR 瞬时 overshoot——拖动复杂窗口实测码率冲
        // 4000kbps 顶满上行带宽 → 积压 → fps 塌 1。守卫在每个编码帧后评估。
        // 帧间隔 = 两次编码开始之间的 wall 时钟差（`gap`，见上方 min_gap 节拍）。
        // **不能**用 now-last_encode——那是本帧 encode+mux 耗时（远小于真实
        // 帧距），会把约 2× 帧数塞进 1s 滑窗、把 actual_bps 高估到预算之上，
        // 从而在码率其实达标时也无谓收紧 QP（MYS-969 review 修复）。
        let frame_interval_ms = gap.as_secs_f64() * 1000.0;
        let guard_budget = {
            use std::sync::atomic::Ordering as O;
            let ceiling = if cfg.max_bps > 0 {
                cfg.max_bps
            } else {
                encoder::target_bitrate(w0 as u32, h0 as u32, 0, cfg.quality)
            };
            let scale = qos_scale.load(O::Relaxed).clamp(100, 1000) as u64;
            effective_base_bps(bandwidth.load(O::Relaxed), ceiling, cfg.min_bps)
                .saturating_mul(scale)
                / 1000
        };
        br_guard.set_budget(guard_budget);
        if br_guard.on_frame(encoded.nalu.len(), frame_interval_ms) {
            let lvl = br_guard.level();
            enc.set_overshoot_qp(lvl);
            tracing::info!(level = lvl, bytes = encoded.nalu.len(), interval_ms = format!("{frame_interval_ms:.0}"), "bitrate guard: overshoot QP level changed");
        }

        if encoded.is_idr && mp4_cfg.is_none() {
            // 首个关键帧（或分辨率重配后）携带 codec 参数集（H.264: SPS/PPS；
            // AV1: profile/level），构建 mux config 并下发 init。
            if let Some(sample) = enc.mux_sample(&encoded) {
                let c = mp4::Mp4Config {
                    width: enc_w as u32,
                    height: enc_h as u32,
                    fps: cfg.fps,
                    sample,
                };
                let init = mp4::mp4_init_segment(&c);
                post(serde_json::json!({
                    "type": "desktop:video",
                    "payload": { "kind": "init", "codec": cfg.codec, "data": base64(&init) }
                }));
                mp4_cfg = Some(c);
            }
        }

        let Some(cfg_mp4) = &mp4_cfg else {
            // No parameter sets yet — drop this frame.
            continue;
        };
        // H.264 sample = AVCC（长度前缀）；VP9 sample = 原始压缩帧。
        let sample = if cfg.codec.eq_ignore_ascii_case("h264") {
            mp4::annexb_to_avcc(&encoded.nalu)
        } else {
            encoded.nalu.clone()
        };
        // capture_ms 已在捕获后、编码前取（见上方赋值处）——srtc 携带的是
        // 含编码全程的起点。
        let frag = muxer.fragment(cfg_mp4, &sample, pts_ms, encoded.is_idr, seq, capture_ms);
        seq += 1;
        pts_ms += frame_ms; // 只有真实 POST 的帧推进 fMP4 时间线
        post(serde_json::json!({
            "type": "desktop:video",
            "payload": {
                "kind": "frag", "key": encoded.is_idr, "data": base64(&frag),
                // R5#41 帧头字段显式化（JSON 阶段子集）：消息级 seq（递增帧
                // 号，与 fMP4 moof 内 seqn 同步）+ flags（key/delta）——协议
                // 层帧序号/标记，未来 binary 化时同构迁移；浏览器按需解析，
                // 向后兼容。
                "seq": seq,
                "flags": if encoded.is_idr { "key" } else { "delta" },
            }
        }));

        // Adaptive bitrate + 降级决策: 每 10 个编码帧评估一次。
        // 决策依据 = 平均帧字节 vs 码率预算(bps / 8 / fps)。统计的是帧
        // 实际大小, 不依赖 RC 丢帧事件(skip=0 下 RC 完全不控码率)。
        if frame_idx % 10 == 0 {
            let now = start.elapsed().as_secs_f64();
            // 弱网：以浏览器实测带宽为动态天花板(clamp 到 [min, 配置峰值])。
            // 峰值上限：用户 --desktop-max-bitrate>0 用其值，否则按 rustdesk
            // 模型 base_bitrate(分辨率)×质量档（1080p balanced ≈1388kbps）。
            use std::sync::atomic::Ordering as O;
            let ceiling = if cfg.max_bps > 0 {
                cfg.max_bps
            } else {
                encoder::target_bitrate(w0 as u32, h0 as u32, 0, cfg.quality)
            };
            // QoS 码率缩放（rustdesk QoS 的 quality 维度，MYS-886 需求7-3）：
            // 弱网时把码率天花板压回网络可承受范围（1000‰ = 不缩放）。
            let scale = qos_scale.load(O::Relaxed).clamp(100, 1000) as u64;
            let eff_base = effective_base_bps(bandwidth.load(O::Relaxed), ceiling, cfg.min_bps);
            let eff_max = eff_base.saturating_mul(scale) / 1000;
            abr.set_ceiling(eff_max);
            let budget = (eff_max as f64 / 8.0 / cfg.fps).max(1.0);
            let byte_ratio = avg_frame_bytes(&byte_win) / budget;
            if byte_ratio >= 1.5 {
                abr.set_target(eff_max);
                if enc.bitrate_bps() != eff_max {
                    enc.set_bitrate(eff_max);
                }
            } else {
                let target = abr.note_frame(now, encoded.nalu.len());
                enc.set_bitrate(target);
            }
            tune_once(
                &cfg, &mut enc, &mut stride_idx, &mut scale_idx,
                &mut enc_w, &mut enc_h, w0, h0, &mut mp4_cfg, &mut seq,
                &mut byte_win, &mut since_change, &mut frame_idx, byte_ratio,
            );
        }
    }

    tracing::info!("desktop capture stopped");
    (post)(serde_json::json!({ "type": "desktop:stopped", "payload": {} }));
    exit_state.store(EXIT_STOPPED, Ordering::SeqCst);
}

fn avg_frame_bytes(byte_win: &VecDeque<u32>) -> f64 {
    if byte_win.is_empty() {
        return 0.0;
    }
    byte_win.iter().map(|&b| b as f64).sum::<f64>() / byte_win.len() as f64
}

/// 编码节拍（min_gap）未满足时，等够余量之后该编码哪一帧。
///
/// MYS-2765 #2：`ThreadedFrameSource::try_latest()` 是 **take 语义**——取出来的
/// 帧一 `continue` 就再也没人取回来，等于白丢一帧。旧实现「等余量 → continue」
/// 在低 fps 节拍下（QoS 静态 1fps / 解码背压 15fps）丢帧比例极高：每一拍都把
/// 已经拿到的内容帧扔掉，只有"不用等"的那一拍才真正编码，用户操作后的首帧
/// 被推迟一整拍。
///
/// 正确语义：等够余量后重新看一眼抓帧线程，**有更新的帧就换成更新的**（追最新，
/// 手上那帧归还 buffer 池），没有就编码手上这一帧——无论如何不能丢。
fn pace_next_frame(
    newer: Option<capture::Frame>,
    current: capture::Frame,
) -> Paced {
    match newer {
        Some(keep) => Paced::Replace {
            dropped: current.bgra,
            keep,
        },
        None => Paced::Keep(current),
    }
}

/// [`pace_next_frame`] 的结果。
enum Paced {
    /// 没有更新的帧：编码手上这一帧。
    Keep(capture::Frame),
    /// 有更新的帧：编码新帧，`dropped` 是手上旧帧的 buffer（归还池）。
    Replace {
        dropped: Vec<u8>,
        keep: capture::Frame,
    },
}

/// ABR 天花板的基准码率（bps）：结合浏览器实测可用带宽 `bw`、编码器天花板
/// `ceiling` 与配置下限 `min_bps`。
///
/// `bw == 0` 表示浏览器**尚未上报**可用带宽——这是 auto 模式（`max_bps=0`）下
/// `bandwidth` 原子的初值（`set_bandwidth_bps` 一旦上报即保证 ≥1）。此前该
/// 初值会让 `bw.min(ceiling).max(min_bps)` 落到 `min_bps`（≈80kbps），使桌面
/// 流在**首个 `desktop:bitrate` 上报之前被压到地板码率**、白白糊几秒。这里
/// 把"暂无估计"按 `ceiling` 处理（乐观起步，与 master 的内容优先/画质优先
/// 取向一致；真弱网会在 1-3s 内被 RTT-QoS + 带宽 EMA 拉回）。有上报后按
/// `min(bw, ceiling)` 收紧并 clamp 到 `[min_bps, ceiling]`（行为不变）。
fn effective_base_bps(bw: u64, ceiling: u64, min_bps: u64) -> u64 {
    if bw == 0 {
        ceiling.max(min_bps)
    } else {
        bw.min(ceiling).max(min_bps)
    }
}

/// 灰度模式：把 I420 的 UV 平面（色度）置中性 128，Y（亮度）保留。
/// 编码前调用，色度≈0 后码率显著下降——弱网下以"灰度"换取更低带宽占用
/// 与更稳帧率（亮度是主观关键）。I420 中 Y = 前 2/3，UV 各 1/6。
fn apply_gray(i420: &mut [u8]) {
    let y_len = i420.len() * 2 / 3;
    i420[y_len..].fill(128);
}

/// 动态关键帧间隔（MYS-886 需求7-1）：帧均字节（反映内容活跃度）高于
/// [`KF_ACTIVE_BYTES_FRAME`] 视为活跃 → 高频 IDR；否则静止 → 低频 IDR。
/// 静止画面 P 帧近 0 字节、关键帧是唯一带宽开销，拉长间隔直接省带宽。
fn kf_interval_ms_for(avg_bytes: f64) -> u64 {
    if avg_bytes > KF_ACTIVE_BYTES_FRAME {
        KF_ACTIVE_MS
    } else {
        KF_QUIET_MS
    }
}

/// QoS 码率/帧率控制器 —— rustdesk `src/server/video_qos.rs` 单用户版移植
/// （MYS-886 五轮对齐后的收敛版）。核心语义：
/// - **fps 由内容活动驱动（用户铁律）**：静态/无内容 → 1fps 省带宽；有内容
///   （字节帧出现）→ 立即拉满到 `--desktop-fps`。动态画面**永不**因网络降帧；
///   唯一例外是浏览器解码背压（解码 fps 低且队列深）→ 允许降到 24/15，
///   下限 `QOS_DYNAMIC_MIN_FPS=15`。网络/延时只作用于 quality。
/// - **quality（码率缩放）**：每 3s 按拥塞增量（avg−基线）平滑缩放（×1.05~×0.8）；
///   动态屏好网才升、拥塞**无条件**降；每次最多 +150kbps 限幅防陡升；
///   上下限按质量档与 1Mbps 基线计算。
/// - ratio 降级采用 rustdesk 同思路的"减基线"判定（基线 = 漏桶式近端最低
///   avg，等价 `delay−RTT`），固定 RTT 不触发降码率糊屏。
pub struct QosAdaptive {
    /// 全局当前 fps（对外生效值）。
    fps: u32,
    /// 码率缩放 ratio（rustdesk 语义：0.5/0.67/1.5 × 缩放倍数）。
    ratio: f32,
    /// 当前质量档 ratio（bound 到 0.5..=1.5）。
    quality_ratio: f32,
    /// QoS 质量状态（R4 甲 A0 五态 / A2 质量反馈状态机）：由网络层 probe
    /// 中值与拥塞增量 over 推导的显式状态，供日志/面板/复盘观测。**不影响
    /// 决策**——fps/ratio 仍由内容驱动 + over 判据决定，本状态只是可观测
    /// 快照（rustdesk QualityStatus 同构）。
    quality_state: QosQualityState,
    /// 最近一次浏览器上报的端到端延时（ms）。
    last_delay: u32,
    /// 延期历史（HISTORY_DELAY_LEN=2）。
    delay_history: std::collections::VecDeque<u32>,
    /// RTT 尖峰中值窗口（R2 甲25 / R5#113）：9 样本，取中值替代 2 窗口均值
    /// ——单次尖峰（TCP 重传/GC 停顿）不会瞬时触发降码率。
    median_window: std::collections::VecDeque<u32>,
    /// TestDelay 探针窗口（R4 甲 A1 / 对齐 rustdesk `cm::TestDelay`）：浏览器
    /// 单调时钟往返、纯网络层 RTT（不含编码/解码/渲染管线、不依赖时钟校准）。
    /// 5 样本中值抗尖峰。空 = 未上报（probe_ms=0，老浏览器/测试），
    /// [`probe_median_delay`] 返回 0 → 沿用原 e2e 判据。
    probe_window: std::collections::VecDeque<u32>,
    /// 首个 delay 样本后的用户 fps（None = 未收过样本）。
    delay_fps: Option<u32>,
    /// 距上次 ratio 调整的秒数累计（ADJUST_RATIO_INTERVAL=3s）。
    ///
    /// MYS-2765 #3：必须是 **f32**。以前是 `u32` 且按
    /// `elapsed_s.max(0.0) as u32` 累加——`elapsed_s` 是浏览器 250ms 采样间
    /// 隔（0.25），`as u32` 每次都截断成 0，`ratio_elapsed_s` 永远到不了 3，
    /// `adjust_ratio` 只在首样本那次跑过一次，整条比例环等于失效。
    ratio_elapsed_s: f32,
    /// 本窗口编码帧数累计（DYNAMIC_SCREEN 判定，3s 一清）。
    frame_count_s: u32,
    /// 最近一次采样的动态屏判定（字节帧率 ≥ 2 帧/秒）。fps 决策用——动态
    /// 屏永不降到 `QOS_DYNAMIC_MIN_FPS` 以下。
    dynamic: bool,
    /// 最近一次观测到内容帧的采样时刻（unix us）。活动迟滞用：其后
    /// `QOS_DYNAMIC_GRACE_US` 内的空采样不判静止（1fps 编码节拍下内容帧
    /// 1s 才一颗，无迟滞时 250ms 窗大多抓空 → dynamic 抖回 false → fps
    /// 钉死 1 —— 用户"操作时一直 1fps"的自锁环）。
    last_content_us: Option<u64>,
    /// 健康基线延时（ms，漏桶式近端最低 avg，等价 rustdesk 的 RTT 估计）。
    /// 从首个样本即开始学习；quality 只对"avg 显著高于基线"的增量（拥塞
    /// 证据）做降档，固定传播延迟即使 800ms 也不降级。
    baseline_delay: u32,
    /// 编码器当前目标码率（kbps，由 abr ceiling 同步进来）。
    bitrate_kbps: u32,
    /// 首个 delay 样本时刻（unix us），代理 rustdesk new_user_instant
    /// （1s 内 cap INIT_FPS）。
    first_sample_us: Option<u64>,
    /// 距上次采样的传输段拥塞证据（relay fan-out 丢帧计数增量）。>0 时
    /// `pipeline_bloated` 豁免失效（媒体链路确在丢帧，probe 探不出来）。
    relay_congest_delta: u32,
}

/// rustdesk `video_qos.rs` / `scrap/codec.rs` 同款常量。
pub const QOS_FPS: u32 = 30;
pub const QOS_MIN_FPS: u32 = 1;
pub const QOS_MAX_FPS: u32 = 120;
pub const QOS_INIT_FPS: u32 = 15;
pub const QOS_DELAY_THRESHOLD_150MS: u32 = 150;
pub const QOS_BR_SPEED: f32 = 0.5;
pub const QOS_BR_BALANCED: f32 = 0.67;
pub const QOS_BR_BEST: f32 = 1.5;

/// QoS 质量状态（R4 甲 A0 五态 / A2 质量反馈状态机）。由网络层 probe 中值
/// 与拥塞增量 over 推导，供日志/面板/复盘观测；fps/ratio 决策不受其影响。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum QosQualityState {
    /// 首样本前（未建立基线）。
    Unknown,
    /// 网络健康（probe<100 且 over 低于阈值）。
    Good,
    /// 轻度劣化（probe 100-300 或 over 达阈值）。
    Medium,
    /// 明显劣化（probe 300-800 或 over 较大）。
    Degraded,
    /// 严重劣化（probe≥800 或 over 极大）。
    Critical,
}
/// BR_MIN（scrap）：ratio 绝对下限。
pub const QOS_BR_MIN: f32 = 0.2;
/// BR_MIN_HIGH_RESOLUTION（scrap）：高分屏 ratio 下限。
pub const QOS_BR_MIN_HIGH_RESOLUTION: f32 = 0.1;
/// MAX_BR_MULTIPLE=1.0：ratio 上限 = 当前质量档。
pub const QOS_MAX_BR_MULTIPLE: f32 = 1.0;
const QOS_ADJUST_RATIO_INTERVAL: f32 = 3.0; // 秒（f32：与 ratio_elapsed_s 同类型累加）
/// 同一窗口的整数秒数，用于 DYNAMIC_SCREEN 的整窗帧数下限（见
/// [`QosAdaptive::on_delay`]）。
const QOS_ADJUST_RATIO_INTERVAL_SECS: u32 = 3; // 秒
const QOS_DYNAMIC_SCREEN_THRESHOLD: u32 = 2; // 帧/秒
const QOS_HISTORY_DELAY_LEN: usize = 2;
/// 动态屏 fps 下限（用户铁律：动态画面永不因网络降帧；唯一允许降帧的信号
/// 是浏览器解码背压，且下限为 15——低于此的动态内容毫无流畅可言）。静态屏
/// 保持 MIN_FPS=1 省带宽（静态无内容，掉帧不可见）。
const QOS_DYNAMIC_MIN_FPS: u32 = 15;
/// 活动迟滞窗（微秒）：观测到内容帧后，此窗内的空采样仍判动态。
/// 1.5s > 1fps 编码节拍的 1s 间隔 → 内容帧之间不会误判静止；
/// 真静止 1.5s 后自然落回 1fps（带宽开销可控）。
const QOS_DYNAMIC_GRACE_US: u64 = 1_500_000;
/// 解码背压触发 fps 降档的解码帧率阈值（浏览器每秒实际解码帧数）。
const QOS_DECODE_BACK_PRESSURE_FPS: u32 = 20;
/// 解码背压触发 fps 降档的解码队列深度阈值。
const QOS_DECODE_BACK_PRESSURE_QUEUE: u32 = 12;
/// 基线延时（健康 RTT）学习速率：每次样本把基线向当前 avg 收敛的比例。
/// 基线 = 近端观察到的"不拥塞"端到端延时；ratio 只对显著高于基线的
/// 增量（拥塞证据）做降档，固定 RTT 不会导致永久降码率糊屏。
const QOS_BASELINE_LEAK: f32 = 0.05;

/// `on_delay` 一次采样所需的会话资源（rustdesk video_qos 的输入）。
#[derive(Clone, Copy)]
pub struct QosSampleCtx {
    /// 当前质量档 ratio（= cfg.quality，0.5/0.67/1.5）。
    pub quality_ratio: f32,
    /// 帧率上限（--desktop-fps，对应 rustdesk highest_fps）。
    pub highest_fps: u32,
    /// 编码器当前目标码率 kbps（对应 store_bitrate 的 current_bitrate）。
    pub bitrate_kbps: u32,
    /// 浏览器最近 1s 实际解码帧率（0 = 未上报，不启用解码背压降帧）。
    pub decode_fps_hint: u32,
    /// 浏览器解码队列深度（WebCodecs decodeQueueSize）。
    pub decode_queue_hint: u32,
    /// 传输段拥塞证据（relay fan-out 丢帧计数增量）。probe RTT 只探测控制
    /// 通道小包，测不出媒体流把链路压满的拥塞——该证据补上这一盲区。
    pub relay_congest_delta: u32,
    /// 采样时刻（unix 微秒），用于 new_user 1s 窗口。
    pub now_us: u64,
}

impl QosAdaptive {
    pub fn new(quality: f32) -> Self {
        let quality_ratio = quality.clamp(QOS_BR_SPEED, QOS_BR_BEST);
        Self {
            fps: QOS_FPS,
            ratio: quality_ratio,
            quality_ratio,
            quality_state: QosQualityState::Unknown,
            last_delay: 0,
            delay_history: std::collections::VecDeque::new(),
            median_window: std::collections::VecDeque::new(),
            probe_window: std::collections::VecDeque::new(),
            delay_fps: None,
            ratio_elapsed_s: 0.0,
            frame_count_s: 0,
            dynamic: false,
            last_content_us: None,
            baseline_delay: 0,
            bitrate_kbps: 0,
            first_sample_us: None,
            relay_congest_delta: 0,
        }
    }

    /// 平均延时（rustdesk `avg_delay`：近 HISTORY_DELAY_LEN 样本均值）。
    fn avg_delay(&self) -> u32 {
        let len = self.delay_history.len();
        if len > 0 {
            self.delay_history.iter().sum::<u32>() / len as u32
        } else {
            QOS_DELAY_THRESHOLD_150MS
        }
    }

    /// RTT 中值（R2 甲25 / R5#113）：9 窗口排序取中位，单次尖峰不触发降档。
    fn median_delay(&self) -> u32 {
        let mut v: Vec<u32> = self.median_window.iter().copied().collect();
        if v.is_empty() {
            return QOS_DELAY_THRESHOLD_150MS;
        }
        v.sort_unstable();
        v[v.len() / 2]
    }

    /// TestDelay 网络层中值（R4 甲 A1 / 对齐 rustdesk `cm::TestDelay`）：
    /// 5 窗口排序取中位。0 = 未上报（probe_ms=0，老浏览器/测试）——
    /// 调用方沿用原 e2e 判据，不做网络层加固。
    fn probe_median_delay(&self) -> u32 {
        if self.probe_window.is_empty() {
            return 0;
        }
        let mut v: Vec<u32> = self.probe_window.iter().copied().collect();
        v.sort_unstable();
        v[v.len() / 2]
    }

    /// QoS 质量状态更新（R4 甲 A0 五态 / A2 质量反馈状态机）：由网络层
    /// probe 中值与拥塞增量 over 推导显式状态。状态**只作可观测快照**，
    /// 不驱动决策（fps/ratio 仍由内容活动 + over 判据决定）。迁移记日志，
    /// 供面板/复盘还原每 1s 的 QoS 走势。
    pub fn update_quality_state(&mut self) {
        let probe = self.probe_median_delay();
        let med = self.median_delay();
        let over = med.saturating_sub(self.baseline_delay.max(10));
        let band = self.rtt_band();
        let threshold = if band >= 2 { 60 } else { 100 };
        let next = if probe >= 800 || over >= threshold + 300 {
            QosQualityState::Critical
        } else if probe >= 300 || over >= threshold + 150 {
            QosQualityState::Degraded
        } else if probe >= 100 || over >= threshold {
            QosQualityState::Medium
        } else {
            QosQualityState::Good
        };
        if next != self.quality_state {
            tracing::info!(
                from = ?self.quality_state,
                to = ?next,
                probe_ms = probe,
                over,
                "desktop QoS state transition"
            );
            self.quality_state = next;
        }
    }

    /// 当前 QoS 质量状态（日志/面板观测用）。
    pub fn quality_state(&self) -> QosQualityState {
        self.quality_state
    }

    /// RTT 分带（R4 丁142 / R5#111）：按中值延时返回弱网档位，
    /// 供 adjust_ratio 参考——<100 正常 / 100-300 微调 / 300-800 低档 /
    /// >800 预警。返回 0=正常, 1=微调, 2=低档, 3=预警。
    fn rtt_band(&self) -> u8 {
        let m = self.median_delay();
        if m < 100 {
            0
        } else if m < 300 {
            1
        } else if m < 800 {
            2
        } else {
            3
        }
    }

    /// 处理一次新延时样本，返回 (目标 fps, 码率缩放‰ 相对满档)。`probe_ms` =
    /// TestDelay 网络层 RTT（0 = 未上报）；`frame_count` = 距上次采样编码帧数；
    /// `elapsed_s` = 距上次采样秒数；`ctx` = 会话资源。
    pub fn on_delay(
        &mut self,
        delay_ms: u32,
        probe_ms: u32,
        frame_count: u32,
        elapsed_s: f32,
        ctx: &QosSampleCtx,
    ) -> (u32, u32) {
        // 质量档/码率基准变化 → 按 rustdesk user_image_quality 重置 ratio。
        let quality_ratio = ctx.quality_ratio.clamp(QOS_BR_SPEED, QOS_BR_BEST);
        if self.quality_ratio != quality_ratio {
            self.quality_ratio = quality_ratio;
            self.ratio = quality_ratio;
        }
        if self.bitrate_kbps != ctx.bitrate_kbps {
            self.bitrate_kbps = ctx.bitrate_kbps;
        }
        self.relay_congest_delta = ctx.relay_congest_delta;

        let highest_fps = ctx.highest_fps.max(QOS_MIN_FPS);

        // ── delay 历史与均值（rustdesk add_delay/avg_delay）──
        let delay = delay_ms.max(10);
        self.last_delay = delay;
        if self.delay_history.len() > QOS_HISTORY_DELAY_LEN {
            self.delay_history.pop_front();
        }
        self.delay_history.push_back(delay);
        let avg = self.avg_delay().max(10);
        // RTT 尖峰中值滤波（R5#113）：9 窗口，单次尖峰不改变判定。
        if self.median_window.len() > 8 {
            self.median_window.pop_front();
        }
        self.median_window.push_back(delay);
        // 中值不在这里取：本函数只负责喂样本，中值读取统一走
        // `median_delay()`（`rtt_band`/`adjust_ratio`/`update_quality_state`
        // 各自按需调），此处再算一遍没人读。
        // TestDelay 探针窗口（R5#148 对齐 rustdesk cm::TestDelay）：
        // probe_ms=0 表示未上报（老浏览器/测试），跳过——probe_median_delay()
        // 返回 0 = 无探针，沿用原 e2e 判据。
        if probe_ms > 0 {
            if self.probe_window.len() > 4 {
                self.probe_window.pop_front();
            }
            self.probe_window.push_back(probe_ms.max(1));
        }
        // 基线延时更新（rustdesk RttCalculator 的简化版）：avg ≤ 基线立降，
        // 否则每次样本按 QOS_BASELINE_LEAK 缓慢上抬——固定 RTT（传播延迟）
        // 会慢慢被学成"新基线"，只有真正显著高于基线才判拥塞。
        if self.baseline_delay == 0 || avg <= self.baseline_delay {
            self.baseline_delay = avg;
        } else {
            self.baseline_delay = self.baseline_delay
                + (((avg - self.baseline_delay) as f32) * QOS_BASELINE_LEAK) as u32;
        }
        // 动态屏判定（无自锁版）：只要有实际字节帧出现即算动态。静止屏的帧
        // 是"空帧"（nalu 为空，不计入 frame_count），因此 frame_count>=1 就
        // 证明内容在变。**不再按"帧率/秒"判定**——那会被 fps 自锁：fps=1 时
        // 每秒只有 1 个字节帧，永远判不出动态，也就永远回不到高帧率（正是
        // 用户"动态页面被调到 1 帧"的机制根因）。首样本（elapsed<0.1，计时
        // 基准刚建立）沿用上一次判定。
        //
        // 活动迟滞（MYS-886 v0.45 用户复测"操作时一直 1fps"）：fps=1 节拍下
        // 内容帧 1s 一颗，250ms 采样窗大多抓空（frame_count=0）→ 无迟滞时
        // dynamic 抖回 false → fps 钉死 1。现在观测到内容帧后记 last_content_us，
        // 其后 GRACE 窗内的空采样仍视为动态（编码节拍升到 30fps 后帧密集，
        // 窗口会持续命中；真静止 GRACE 过后自然落回 1fps）。
        if elapsed_s >= 0.1 {
            if frame_count >= 1 {
                self.last_content_us = Some(ctx.now_us);
            }
            let since_content_us = self
                .last_content_us
                .map_or(u64::MAX, |t| ctx.now_us.saturating_sub(t));
            self.dynamic = frame_count >= 1 || since_content_us <= QOS_DYNAMIC_GRACE_US;
        }
        let dynamic = self.dynamic;

        // ── fps：内容驱动（用户铁律：动态画面永不因网络降帧）──
        // 静态 → 1fps（无内容，开销归零）；有内容 → 立即拉满到配置上限。
        // 网络/延时只作用于 quality（见 adjust_ratio）。唯一允许降帧的信号
        // = 浏览器解码背压（decode_fps 低且队列深 → 24；继续低 → 15 下限）。
        let mut fps = if elapsed_s < 0.1 {
            self.fps // 首样本：不因冷启动（帧还没出来/计时刚建）误判而改帧率
        } else if dynamic {
            let cap = highest_fps;
            let bp = ctx.decode_fps_hint > 0
                && ctx.decode_fps_hint < QOS_DECODE_BACK_PRESSURE_FPS
                && ctx.decode_queue_hint > QOS_DECODE_BACK_PRESSURE_QUEUE;
            if bp && ctx.decode_fps_hint < 12 {
                cap.min(QOS_DYNAMIC_MIN_FPS)
            } else if bp {
                cap.min(24)
            } else {
                cap
            }
        } else {
            QOS_MIN_FPS
        };
        // 下限 = min(状态下限, 上限)：防止 --desktop-fps 低于状态下限时
        // clamp(min>max) 越界 panic。
        let floor = (if dynamic { QOS_DYNAMIC_MIN_FPS } else { QOS_MIN_FPS }).min(highest_fps);
        fps = fps.clamp(floor, highest_fps);

        let first = self.delay_fps.is_none();
        self.delay_fps = Some(fps);
        // new_user_instant：首个样本起 1s 内 cap INIT_FPS（启动稳定，随后立即满帧）。
        match self.first_sample_us {
            None => {
                self.first_sample_us = Some(ctx.now_us);
            }
            Some(t) => {
                if ctx.now_us >= t && ctx.now_us - t < 1_000_000 && fps > QOS_INIT_FPS {
                    fps = QOS_INIT_FPS;
                }
            }
        }
        self.fps = fps;

        // ── ratio（rustdesk update_display_data：send_counter 每秒累计，
        //    每 3s 调 adjust_ratio；首次样本也调一次）──
        // MYS-2765 #3：秒数按 f32 累加。浏览器 250ms 上报一次，旧实现用
        // `as u32` 累加每次都截断成 0，比例环 3s 阈值永远不达——只有首样本
        // 那次 adjust_ratio 生效过。阈值比较也必须是 f32，否则同样被截断。
        self.frame_count_s += frame_count;
        self.ratio_elapsed_s += elapsed_s.max(0.0);
        if self.ratio_elapsed_s >= QOS_ADJUST_RATIO_INTERVAL {
            self.ratio_elapsed_s = 0.0;
            // DYNAMIC_SCREEN：3s 内编码 ≥ ADJUST_RATIO_INTERVAL×阈值 帧
            // （=每秒 ≥2 帧）才视为动态屏。
            let dynamic =
                self.frame_count_s >= QOS_ADJUST_RATIO_INTERVAL_SECS * QOS_DYNAMIC_SCREEN_THRESHOLD;
            self.frame_count_s = 0;
            self.adjust_ratio(dynamic);
        } else if first {
            self.adjust_ratio(false);
        }

        // QoS 质量状态（A0 五态 / A2）：每次采样后更新可观测快照 + 迁移日志。
        self.update_quality_state();

        (self.fps, self.ratio_permille())
    }

    /// ratio 调整（对齐 rustdesk adjust_ratio 语义，判据改为基线相对）：
    /// 动态屏好网（over 小）才升；`avg − 基线`（拥塞增量）大则无条件降；
    /// +150kbps/3s 限幅防陡升；min 按质量档与 1Mbps 基线。
    fn adjust_ratio(&mut self, dynamic: bool) {
        // 用 9 窗口中值替代 2 窗口均值（R5#113 抗尖峰）：单次 RTT 尖峰
        // （TCP 重传/GC 停顿）不会瞬时把码率砍下去。
        let max_delay = self.median_delay();
        let target_ratio = self.quality_ratio;
        let current_ratio = self.ratio;
        let current_bitrate = self.bitrate_kbps as f32;

        // 高分屏 1Mbps 等效保底（rustdesk ratio_1mbps）。
        let ratio_1mbps = if current_bitrate > 0.0 {
            Some((current_ratio * 1000.0 / current_bitrate).max(QOS_BR_MIN_HIGH_RESOLUTION))
        } else {
            None
        };
        // 每 3s 码率增量上限 +150kbps（rustdesk ratio_add_150kbps）。
        let ratio_add_150kbps = if current_bitrate > 0.0 {
            Some((current_bitrate + 150.0) * current_ratio / current_bitrate)
        } else {
            None
        };

        let min = if target_ratio >= QOS_BR_BEST {
            let mut m = QOS_BR_BEST / 2.5;
            if let Some(r1) = ratio_1mbps {
                if m > r1 {
                    m = r1;
                }
            }
            m.max(QOS_BR_MIN)
        } else if target_ratio >= QOS_BR_BALANCED {
            let mut m = (QOS_BR_BALANCED / 2.0).min(0.4);
            if let Some(r1) = ratio_1mbps {
                if m > r1 {
                    m = r1;
                }
            }
            m.max(QOS_BR_MIN_HIGH_RESOLUTION)
        } else {
            QOS_BR_MIN_HIGH_RESOLUTION
        };
        let max = target_ratio * QOS_MAX_BR_MULTIPLE;

        let mut v = current_ratio;
        // 拥塞增量 = 当前 avg − 健康基线（等价 rustdesk 的 `delay−RTT`）：
        // **固定传播 RTT 不触发降码率**。上一版按绝对延时降档，公网 relay
        // 路径 200-400ms 固定 RTT 会把 ratio 一路压到下限（实测 321kbps、
        // 动态画面永久糊屏）——那才是与 rustdesk 表现走向两极端的一环。
        // 恢复路径（over 小）保留 rustdesk 的"动态屏才升"门。
        let over = max_delay.saturating_sub(self.baseline_delay.max(10));
        // TestDelay 网络层探针（R4 甲 A1 / 对齐 rustdesk cm::TestDelay）：
        // probe 是纯网络往返（不含编码/解码/渲染管线）。probe 健康而 e2e
        // 中值显著更高 → over 来自管线/解码积压而非网络拥塞——降码率只更糊
        // 无改善（动态画面保清晰铁律；解码积压已由 fps 背压降帧处理），
        // 跳过降档。probe 未上报（0）或 probe 同样高 → 维持原判据。
        let probe_med = self.probe_median_delay();
        // MYS-886 修复：probe 只测控制通道小包往返，媒体流把链路压满时 probe
        // 依然健康——旧判据（probe 健康 → 一律视为管线积压、永不降码率）在
        // 带宽不足场景下把码率顶在 ceiling，relay/浏览器积压数秒、帧全部
        // 超龄丢弃。传输段拥塞证据（relay fan-out 丢帧）存在时，媒体链路
        // 确实在丢——按拥塞降档，不再被 probe 的"健康"假象豁免。
        let pipeline_bloated =
            probe_med >= 1 && probe_med + 100 <= max_delay && self.relay_congest_delta == 0;
        // RTT 分带（R4 丁142 / R5#111）：中值延时档位修正阈值——绝对 RTT 已
        // 很高的会话（band>=2），相对增量更小的拥塞也要降（弱网韧性）。
        // **不绕过 over 主判据**：恒定高 RTT（baseline 学成后 over≈0）是
        // 传播延迟而非拥塞，绝不该降码率（固定 RTT 降码率只更糊无改善）。
        // band 3（>800ms 预警）只是把降档步长加大，仍要求 over 证实拥塞。
        let band = self.rtt_band();
        let threshold = if band >= 2 { 60 } else { 100 }; // 低档带阈值收紧
        if pipeline_bloated {
            // 网络层健康、e2e 高来自管线积压：不降 ratio；动态屏保持升档。
            if dynamic {
                v = current_ratio * 1.05;
            }
        } else if over < threshold {
            if dynamic {
                v = current_ratio * 1.05;
            }
        } else if over < threshold + 50 {
            v = current_ratio * if band >= 3 { 0.9 } else { 0.95 };
        } else if over < threshold + 150 {
            v = current_ratio * 0.9;
        } else if over < threshold + 300 {
            v = current_ratio * 0.85;
        } else {
            v = current_ratio * 0.8;
        }

        if let Some(r150) = ratio_add_150kbps {
            if v > r150 && r150 > current_ratio && current_ratio >= QOS_BR_SPEED {
                v = r150;
            }
        }
        self.ratio = v.clamp(min, max);
    }

    /// 相对满档的千分比（=1000 表示满档，<1000 表示弱网已压码率）。
    pub fn ratio_permille(&self) -> u32 {
        if self.quality_ratio > 0.0 {
            (self.ratio / self.quality_ratio * 1000.0).round().clamp(100.0, 1000.0) as u32
        } else {
            1000
        }
    }

    pub fn current_ratio_permille(&self) -> u32 {
        self.ratio_permille()
    }
}

/// 兼容旧入口：按延时直接映射（供测试/回退）。新逻辑用 [`QosAdaptive`]。
pub fn qos_bitrate_scale_for_delay(delay_ms: u64) -> u32 {
    if delay_ms < 150 {
        1000
    } else if delay_ms < 300 {
        750
    } else {
        500
    }
}

/// One step of the high-entropy degradation ladder (called every ~10 encoded
/// frames, cooldown 30 frames ≈ 2 s):
/// - 平均帧字节 > 预算(码率上限/8/fps) → 降级。**优先降分辨率**(SCALES,
///   模糊但**不丢帧**——用户明确接受模糊、不接受掉帧); 分辨率到底仍超
///   预算才降有效帧率(STRIDES)。
/// - 平均帧字节 ≤ 预算一半 → 恢复(先分辨率后帧率)。
/// 帧率变化只重设编码器输入帧率模型——不重建、不重发, 直播流不中断;
/// 分辨率变化才重建编码器(maybe_rescale, 重新 init 广播给所有 viewer)。
#[allow(clippy::too_many_arguments)]
fn tune_once(
    cfg: &DesktopConfig,
    enc: &mut Box<dyn encoder::VideoEncoder>,
    stride_idx: &mut usize,
    scale_idx: &mut usize,
    enc_w: &mut usize,
    enc_h: &mut usize,
    w0: usize,
    h0: usize,
    mp4_cfg: &mut Option<mp4::Mp4Config>,
    seq: &mut u32,
    byte_win: &mut VecDeque<u32>,
    since_change: &mut u32,
    frame_idx: &mut u64,
    byte_ratio: f64,
) {
    if *since_change < 30 {
        return;
    }
    if byte_ratio <= 0.5 {
        // 预算富余: 先恢复分辨率, 再恢复帧率
        if *scale_idx > 0 {
            maybe_rescale(
                cfg, enc, scale_idx, enc_w, enc_h, w0, h0, mp4_cfg, seq,
                byte_win, since_change, frame_idx, byte_ratio, *stride_idx,
            );
        } else if *stride_idx > 0 {
            *stride_idx -= 1;
            enc.set_frame_rate(cfg.fps as f32 / STRIDES[*stride_idx] as f32);
            byte_win.clear();
            *since_change = 0;
            tracing::info!(
                "desktop: restore encode fps to {:.0} (stride={})",
                cfg.fps as f64 / STRIDES[*stride_idx] as f64,
                STRIDES[*stride_idx]
            );
        }
        return;
    }
    // 超预算: 只降分辨率(模糊但不丢帧)。分辨率到最低档后**不再降帧率**
    // ——用户明确接受模糊、不接受掉帧; OpenH264 RC 在 skip=0 下不工作,
    // 低预算高熵帧天然超支, 若走到降帧率会一路塌到 6fps(实测), 反而
    // 破坏流畅。留 STRIDES 作恢复路径(上支), 不参与降级。
    if byte_ratio >= 1.5 && *scale_idx < SCALES.len() - 1 {
        maybe_rescale(
            cfg, enc, scale_idx, enc_w, enc_h, w0, h0, mp4_cfg, seq,
            byte_win, since_change, frame_idx, byte_ratio, *stride_idx,
        );
    }
}

/// Rebuild the encoder at a smaller/larger resolution when the average frame
/// size is persistently over/under the bitrate budget. Cooldown of 30 frames
/// (2 s) between changes so the window can refill; degrade at ≥1.15× budget,
/// restore at ≤0.5× budget.
#[allow(clippy::too_many_arguments)]
fn maybe_rescale(
    cfg: &DesktopConfig,
    enc: &mut Box<dyn encoder::VideoEncoder>,
    scale_idx: &mut usize,
    enc_w: &mut usize,
    enc_h: &mut usize,
    w0: usize,
    h0: usize,
    mp4_cfg: &mut Option<mp4::Mp4Config>,
    seq: &mut u32,
    byte_win: &mut VecDeque<u32>,
    since_change: &mut u32,
    frame_idx: &mut u64,
    byte_ratio: f64,
    stride_idx: usize,
) {
    if *since_change < 30 {
        return;
    }
    let degrading = byte_ratio >= 1.5 && *scale_idx < SCALES.len() - 1;
    let restoring = byte_ratio <= 0.5 && *scale_idx > 0;
    if !degrading && !restoring {
        return;
    }
    let next = if degrading { *scale_idx + 1 } else { *scale_idx - 1 };
    let nw = (((w0 as f64) * SCALES[next]) as usize) & !1;
    let nh = (((h0 as f64) * SCALES[next]) as usize) & !1;
    if nw < 2 || nh < 2 {
        return;
    }
    match encoder::new_encoder(&cfg.codec, nw as u32, nh as u32, cfg.max_bps, cfg.fps, cfg.quality, cfg.monochrome) {
        Ok(mut new_enc) => {
            tracing::warn!(
                "desktop: {} encode resolution {enc_w}x{enc_h} -> {nw}x{nh} (bytes={:.0}% budget)",
                if degrading { "degrade" } else { "restore" },
                byte_ratio * 100.0
            );
            // 重建后恢复当前 stride 对应的有效帧率模型。
            new_enc.set_frame_rate(cfg.fps as f32 / STRIDES[stride_idx] as f32);
            *enc = new_enc;
            *scale_idx = next;
            *enc_w = nw;
            *enc_h = nh;
            *mp4_cfg = None; // 等下一个 IDR 重新 init(relay 会向所有 viewer 广播新 init)
            *seq = 1;
            *frame_idx = 0;
            byte_win.clear();
            *since_change = 0;
        }
        Err(e) => tracing::error!("desktop: re-init encoder at {nw}x{nh} failed: {e}"),
    }
}

/// 新帧是否小于当前编码尺寸（MYS-2765 #5 热路径守卫的判定）。
///
/// 转换侧 [`color::bgra_to_i420_scaled`] 有 `upscale unsupported` 断言：编码器
/// 重建失败（或换屏后新尺寸更小、重建还在重试）时，拿更小的帧进去会直接
/// panic，把整个桌面流冲掉。这种情况必须跳过该帧并留日志，等下一拍的尺寸
/// 变更检测重建编码器——丢一帧远好过整条流产。
fn frame_below_encode_size(w: usize, h: usize, enc_w: usize, enc_h: usize) -> bool {
    enc_w > w || enc_h > h
}

/// 实际编码分辨率打包写入共享原子（`w << 32 | h`，0 = 未知）。
fn store_encode_dims(slot: &AtomicU64, w: u32, h: u32) {
    slot.store(((w as u64) << 32) | (h as u64 & 0xffff_ffff), Ordering::Relaxed);
}

fn base64(data: &[u8]) -> String {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    B64.encode(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试里 pipeline 的"目标 codec"：默认 av1（DesktopConfig::default）。
    fn codec_for_test() -> String {
        DesktopConfig::default().codec
    }

    /// 测试用运行句柄：默认值等价旧版的直接参数（带宽=cfg.max_bps、fps=30、
    /// QoS 1000‰、灰度/reqkey 关闭）。
    fn test_shared(post: PostFn, bw: u64) -> RunShared {
        RunShared {
            post,
            bandwidth: Arc::new(AtomicU64::new(bw)),
            clock_offset_ms: 0,
            fps_ctl: Arc::new(std::sync::atomic::AtomicU32::new(30)),
            qos_scale: Arc::new(std::sync::atomic::AtomicU32::new(1000)),
            qos_frames: Arc::new(AtomicU64::new(0)),
            qos_bitrate: Arc::new(AtomicU64::new(0)),
            qos_encode_dims: Arc::new(AtomicU64::new(0)),
            gray: Arc::new(AtomicBool::new(false)),
            mono_target: Arc::new(AtomicBool::new(false)),
            codec_target: Arc::new(std::sync::RwLock::new(codec_for_test())),
            idr_request: Arc::new(AtomicBool::new(false)),
            reinit_request: Arc::new(AtomicBool::new(false)),
            last_active_at: Arc::new(std::sync::atomic::AtomicI64::new(unix_ms_now())),
            exit_state: Arc::new(AtomicU8::new(EXIT_NONE)),
            capture_origin: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            x_display: None,
            live_stream: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// BitrateGuard 状态机（MYS-886 瞬时码率爆发修复）：1s 滑窗实测字节率
    /// 超预算 → 收紧 QP 档（帧级快环）；低于预算 60% 且稳住 → 逐档恢复。
    #[test]
    fn test_bitrate_guard_tightens_on_overshoot_and_recovers() {
        // ceiling 1.5Mbps：1s 窗口预算 = 1500_000/8 字节。
        let mut g = BitrateGuard::new(1_500_000);
        assert_eq!(g.level(), 0, "初始不收紧");

        // 超限：每帧 60KB@30fps ≈ 14.4Mbps（9.6×）→ 多档收紧。
        let mut steps = 0;
        for _ in 0..40 {
            if g.on_frame(60_000, 33.0) { steps += 1; }
        }
        assert!(g.level() > 0, "持续超限必须收紧 QP（level>0），实际 {}", g.level());
        assert!(steps >= 2);

        // 回落：每帧 2KB@30fps ≈ 0.48Mbps（< 60% 预算）→ 窗口排空后逐档恢复。
        let mut recovered = 0;
        for _ in 0..80 {
            if g.on_frame(2_000, 33.0) { recovered += 1; }
        }
        assert!(g.level() < steps || g.level() == 0, "低字节率应恢复 QP 档位，当前 {}", g.level());
        let _ = recovered;
    }

    #[test]
    fn test_bitrate_guard_no_tighten_under_budget() {
        let mut g = BitrateGuard::new(1_500_000);
        for _ in 0..60 {
            g.on_frame(4_000, 33.0); // ≈0.97Mbps < 1.5Mbps
        }
        assert_eq!(g.level(), 0, "预算内不得收紧");
    }

    #[test]
    fn test_bitrate_guard_hold_prevents_flapping() {
        // 收紧后有最短保持帧数：单帧低码率不得立即逐档回落（防 QP 抖动）。
        let mut g = BitrateGuard::new(1_500_000);
        for _ in 0..40 {
            g.on_frame(60_000, 33.0);
        }
        let lvl = g.level();
        assert!(lvl > 0);
        g.on_frame(0, 33.0);
        assert!(
            g.level() >= lvl.saturating_sub(1),
            "hold 期内一帧低码率不应跳档，{} → {}",
            lvl,
            g.level()
        );
    }

    #[test]
    fn test_bitrate_guard_tighten_is_bounded() {
        let mut g = BitrateGuard::new(200_000);
        for _ in 0..200 {
            g.on_frame(90_000, 33.0); // 持续 21Mbps 极限超限
        }
        assert!(g.level() <= BitrateGuard::MAX_LEVEL, "收紧档位必须有上限");
        assert_eq!(g.level(), BitrateGuard::MAX_LEVEL);
    }

    #[test]
    fn test_frame_pool_reuses_buffers() {
        // R5 #127 内存池第一块：acquire/release 循环复用——同尺寸 buffer
        // 借出 N 次只有首轮新分配，后续全部命中池（零堆分配）。
        let pool = FramePool::new(4);
        let b1 = pool.acquire(100);
        assert_eq!(pool.stats(), (0, 1), "首次借必需新分配");
        pool.release(b1);
        let b2 = pool.acquire(100);
        assert_eq!(pool.stats(), (1, 1), "第二次借应复用池中 buffer");
        pool.release(b2);
        // 归还后借出仍命中，不新增分配。
        let _b3 = pool.acquire(100);
        assert_eq!(pool.stats(), (2, 1));
    }

    #[test]
    fn test_frame_pool_capacity_capped() {
        // 池上限 2：释放 3 个后只保留 2 个（防无限膨胀）。
        let pool = FramePool::new(2);
        for _ in 0..3 {
            pool.release(vec![0u8; 64]);
        }
        for _ in 0..3 {
            // 复用保留 cap 的 buffer，但内容已 clear 为空 Vec。
            let b = pool.acquire(64);
            assert!(b.is_empty(), "acquire 返回的空 Vec（cap 保留）");
        }
        // 第三次借因池中只有 2 个 → 新分配 1 次。
        assert_eq!(pool.stats().1, 1, "第三个借出超出池容量 → 新分配");
    }

    #[test]
    fn test_frame_pool_grows_for_larger_size() {
        // 池中只有小 buffer 时借大尺寸 → 新分配（不硬塞）。
        let pool = FramePool::new(2);
        pool.release(vec![0u8; 10]);
        let big = pool.acquire(1000);
        assert!(big.capacity() >= 1000);
        let (reused, allocated) = pool.stats();
        assert_eq!((reused, allocated), (0, 1), "不匹配尺寸 → 新分配");
    }

    #[test]
    fn test_pooled_frame_allocates_from_pool() {
        // R5 #127 第二块：合成帧从预分配池借 buffer（复用命中、无新分配），
        // bgra 内容与尺寸正确。
        let pool = FramePool::new(4);
        pool.prealloc(1, 100);
        let f1 = pooled_frame(&pool, 5, 5, &[7u8; 100]);
        assert_eq!(f1.bgra, vec![7u8; 100]);
        assert_eq!(f1.width, 5);
        assert_eq!(f1.height, 5);
        let (reused, allocated) = pool.stats();
        assert_eq!(reused, 1, "预分配 buffer 命中复用");
        assert_eq!(allocated, 0, "未触发新分配");
    }

    #[test]
    fn test_active_at_threshold() {
        // R5#25 空闲回收可见性阈值：≤1500ms 间隔判定活跃，超过即静止。
        assert!(active_at(1_000_000, 1_000_800), "800ms 内应活跃");
        assert!(active_at(1_000_000, 1_001_499), "1499ms 边界仍活跃");
        assert!(!active_at(1_000_000, 1_001_500), "1500ms 边界起静止");
        assert!(!active_at(1_000_000, 1_005_000), "5s 静止");
        // 时钟异常（now < last）不应 panic，视为活跃（饱和为 0）。
        assert!(active_at(1_000_000, 999_000));
    }

    #[test]
    fn test_backpressure_counter_accumulates() {
        // R5#16 可观测闭环：relay 拥塞计数从 0 起、bump 递增、qos-ack 读值。
        let dm = DesktopManager::new(DesktopConfig::default());
        assert_eq!(dm.backpressure_count(), 0);
        dm.bump_backpressure();
        dm.bump_backpressure();
        assert_eq!(dm.backpressure_count(), 2);
    }

    /// **MYS-2837 回归**：relay 回传 congested 必须同时请求关键帧。
    ///
    /// relay 的 fan-out 丢帧后会把该 viewer 置回"等关键帧"（`key_ok=false`），
    /// 在下一颗关键帧到达前它**一帧都收不到**。旧实现只累计拥塞计数、不置
    /// IDR 请求，viewer 要干等到周期 IDR（静止 4s / 活跃 6s）才恢复——实测
    /// `noop.gray.frames` 与 `codec.av1-gray-off.*` 就卡在这个窗口里。
    /// 修复后拥塞通知自带"立刻补关键帧"，两条语义不可拆开。
    #[test]
    fn test_relay_congested_requests_idr() {
        let dm = DesktopManager::new(DesktopConfig::default());
        assert!(!dm.idr_pending(), "初始不应有待处理的 IDR 请求");

        dm.on_relay_congested();

        assert_eq!(dm.backpressure_count(), 1, "拥塞计数仍要累计（面板/归因用）");
        assert!(
            dm.idr_pending(),
            "relay 丢帧后必须立刻请求关键帧，否则 viewer 要等最多 6s 才恢复"
        );
    }

    #[test]
    fn test_uplink_and_relay_congestion_share_keyframe_limit() {
        use std::sync::atomic::Ordering as O;
        let dm = DesktopManager::new(DesktopConfig::default());
        dm.request_congestion_keyframe();
        assert!(dm.idr_pending());
        dm.idr_request.store(false, O::Relaxed);
        dm.on_relay_congested();
        assert!(!dm.idr_pending());
        assert_eq!(dm.backpressure_count(), 1, "上行裁剪不冒充 relay 拥塞计数");
    }

    /// 编码循环消费掉 IDR 请求后，再来一次拥塞仍能重新置位
    /// （限频窗口过去后必须能再次请求，否则第二次拥塞又会卡住）。
    #[test]
    fn test_relay_congested_requests_idr_each_time() {
        use std::sync::atomic::Ordering as O;
        let dm = DesktopManager::new(DesktopConfig::default());

        dm.on_relay_congested();
        assert!(dm.idr_pending());
        // 模拟编码循环取走请求（`force_idr` 后清 flag）。
        dm.idr_request.store(false, O::Relaxed);
        // 模拟限频窗口已过。
        dm.last_congest_idr_at.store(0, O::Relaxed);

        dm.on_relay_congested();
        assert!(dm.idr_pending(), "限频窗口过后必须重新请求关键帧");
        assert_eq!(dm.backpressure_count(), 2, "计数两次都要记");
    }

    /// 拥塞期连续通知必须被限频：软编一颗 IDR 要 250–500ms，每拍都请求
    /// 等于把编码器钉死在出关键帧上（实测 IDR 请求数会比正常高 2–3 倍）。
    #[test]
    fn test_relay_congested_idr_is_rate_limited() {
        use std::sync::atomic::Ordering as O;
        let dm = DesktopManager::new(DesktopConfig::default());

        dm.on_relay_congested();
        assert!(dm.idr_pending());
        dm.idr_request.store(false, O::Relaxed); // 编码循环已消费

        // 限频窗口内再来 3 次拥塞：计数照记，但不得再打断编码。
        for _ in 0..3 {
            dm.on_relay_congested();
        }
        assert!(
            !dm.idr_pending(),
            "限频窗口内不得重复请求 IDR（会把编码器钉死在关键帧上）"
        );
        assert_eq!(
            dm.backpressure_count(),
            4,
            "拥塞计数不受限频影响（归因/面板要看到真实次数）"
        );
    }

    #[test]
    fn test_resolved_display_precedence() {
        // 批次7 选屏：运行时覆盖（web 下拉）优先于启动配置 --desktop-display。
        assert_eq!(resolved_display(&Some(":1".into()), &None), Some(":1".into()));
        assert_eq!(resolved_display(&Some(":2".into()), &Some(":0".into())), Some(":2".into()));
        // 无运行时覆盖 → 回落启动配置。
        assert_eq!(resolved_display(&None, &Some(":0".into())), Some(":0".into()));
        // 均无 → None（平台默认屏）。
        assert_eq!(resolved_display(&None, &None), None);
    }

    #[test]
    fn test_select_display_updates_runtime_override() {
        // 未运行时 select_display 只更新覆盖值（不重建），后续 start 生效。
        let dm = DesktopManager::new(DesktopConfig::default());
        assert_eq!(dm.display(), None, "默认无运行时覆盖");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let post: PostFn = Arc::new(|_| {});
            dm.select_display(":1", post).await.unwrap();
            // 空字符串 → 恢复默认（None）。
            let post2: PostFn = Arc::new(|_| {});
            dm.select_display("", post2).await.unwrap();
            // 同值 no-op（不报错、不重建——running=false 时本就不重建）。
            let post3: PostFn = Arc::new(|_| {});
            dm.select_display("", post3).await.unwrap();
        });
        assert_eq!(dm.display(), None);
    }

    #[test]
    fn test_select_display_trim() {
        // 带空白/前后空格的名字会被 trim；纯空白等价空（恢复默认）。
        let dm = DesktopManager::new(DesktopConfig::default());
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let post: PostFn = Arc::new(|_| {});
            dm.select_display("  :3  ", post).await.unwrap();
        });
        assert_eq!(dm.display(), Some(":3".into()));
    }

    #[test]
    fn test_kf_interval_adapts_to_activity() {
        // 高熵（帧均 > 2KB）→ 活跃 1.5s
        assert_eq!(kf_interval_ms_for(10_000.0), KF_ACTIVE_MS);
        // 刚过阈值仍是活跃
        assert_eq!(kf_interval_ms_for(KF_ACTIVE_BYTES_FRAME + 0.1), KF_ACTIVE_MS);
        // 静止（帧均 ≤ 2KB）→ 长间隔（KF_QUIET_MS）
        assert_eq!(kf_interval_ms_for(KF_ACTIVE_BYTES_FRAME), KF_QUIET_MS);
        assert_eq!(kf_interval_ms_for(0.0), KF_QUIET_MS);
    }

    #[test]
    fn test_effective_base_bps_cold_start_uses_ceiling() {
        // bw==0（浏览器尚未上报，auto 模式初值）→ 用 ceiling，而非被 min_bps
        // 地板卡住（冷启动不再糊几秒）。
        assert_eq!(effective_base_bps(0, 2_000_000, 80_000), 2_000_000);
        // 有上报后：min(bw, ceiling) 并 clamp 到 [min_bps, ceiling]（行为不变）。
        assert_eq!(effective_base_bps(500_000, 2_000_000, 80_000), 500_000, "弱网估计收紧");
        assert_eq!(effective_base_bps(9_000_000, 2_000_000, 80_000), 2_000_000, "不超天花板");
        assert_eq!(effective_base_bps(10_000, 2_000_000, 80_000), 80_000, "不低于下限");
        // 极端：ceiling < min_bps（超小分辨率）时 bw==0 仍不低于 min_bps。
        assert_eq!(effective_base_bps(0, 50_000, 80_000), 80_000);
    }

    #[test]
    fn test_qos_bitrate_scale_mapping() {
        // <150ms 满额；150-300ms 压到 75%；≥300ms 压到 50%（弱网应急）
        assert_eq!(qos_bitrate_scale_for_delay(0), 1000);
        assert_eq!(qos_bitrate_scale_for_delay(149), 1000);
        assert_eq!(qos_bitrate_scale_for_delay(150), 750);
        assert_eq!(qos_bitrate_scale_for_delay(299), 750);
        assert_eq!(qos_bitrate_scale_for_delay(300), 500);
        assert_eq!(qos_bitrate_scale_for_delay(900), 500);
    }

    fn qos_ctx(quality: f32, bitrate_kbps: u32, now_us: u64) -> QosSampleCtx {
        QosSampleCtx {
            quality_ratio: quality,
            highest_fps: 30,
            bitrate_kbps,
            decode_fps_hint: 0,
            decode_queue_hint: 0,
            relay_congest_delta: 0,
            now_us,
        }
    }

    /// MYS-886 动态帧率"不敏感/1fps 自锁"回归：静止起步（fps=1），用户开始
    /// 操作后每秒只产 1 帧 → 250ms 采样窗大多 frame_count=0、偶尔 1 →
    /// dynamic 抖动把 fps 钉在 1（旧代码）。修复后：只要观测窗内**出现过**
    /// 内容帧，fps 就升档并保持（迟滞），不能因后续空采样立即摔回 1。
    #[test]
    fn test_qos_stale_to_active_recovers_full_fps() {
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        // 静止期：每 250ms 采样、0 帧 → fps=1。
        let mut now = 1_000_000u64;
        for _ in 0..12 {
            let (fps, _) = q.on_delay(40, 20, 0, 0.25, &qos_ctx(QOS_BR_BALANCED, 600, now));
            now += 250_000;
            assert_eq!(fps, QOS_MIN_FPS, "静止期应为 1fps");
        }
        // 用户开始操作：fps=1 时编码 1s 一帧 → 4 个采样中恰 1 个 frame_count=1。
        let (fps1, _) = q.on_delay(40, 20, 1, 0.25, &qos_ctx(QOS_BR_BALANCED, 600, now));
        now += 250_000;
        assert!(fps1 > QOS_MIN_FPS, "出现内容帧必须升帧率，got {fps1}");
        // 关键断言：随后 3 个空采样（新帧还没到 1s 节拍）不得摔回 1——
        // 旧代码这里直接 dynamic=false → fps=1，表现为"操作时一直 1fps"。
        for i in 0..3 {
            let (fps, _) = q.on_delay(40, 20, 0, 0.25, &qos_ctx(QOS_BR_BALANCED, 600, now));
            now += 250_000;
            assert!(
                fps >= QOS_DYNAMIC_MIN_FPS,
                "活动后空采样窗口（{i}）不得跌回 1fps，got {fps}"
            );
        }
    }

    fn qos_ctx_bp(quality: f32, bitrate_kbps: u32, now_us: u64, dfps: u32, dq: u32) -> QosSampleCtx {
        QosSampleCtx {
            quality_ratio: quality,
            highest_fps: 30,
            bitrate_kbps,
            decode_fps_hint: dfps,
            decode_queue_hint: dq,
            relay_congest_delta: 0,
            now_us,
        }
    }

    /// #113 中值滤波抗尖峰：9 窗口填满后再塞一个极端尖峰，median_delay
    /// 应保持在中值附近（不跟尖峰走），而 2 窗口均值会瞬间被拉高。
    #[test]
    fn test_qos_median_filters_spike() {
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        // 9 个正常样本 40ms。
        let mut now = 2_000_000u64;
        for _ in 0..9 {
            q.on_delay(40, 0, 1, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
            now += 1_000_000;
        }
        let before = q.median_delay();
        assert_eq!(before, 40, "9x40ms 中值 = 40");
        // 一个 2000ms 尖峰。
        q.on_delay(2000, 0, 1, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        let after = q.median_delay();
        assert!(
            after <= 40 || after == 40 || after < 1000,
            "median must resist a single 2000ms spike, got {after}"
        );
        assert!(after < 1000, "single spike must not move median to its value, got {after}");
    }

    /// #111 RTT 分带：<100 正常(0) / 100-300 微调(1) / 300-800 低档(2) /
    /// >800 预警(3)。中值窗口需填满才反映。
    #[test]
    fn test_qos_rtt_band_classification() {
        let cases: &[(u32, u8)] = &[
            (40, 0),
            (80, 0),
            (150, 1),
            (250, 1),
            (500, 2),
            (750, 2),
            (900, 3),
            (1200, 3),
        ];
        for &(delay, want) in cases {
            let mut q = QosAdaptive::new(QOS_BR_BALANCED);
            let mut now = 2_000_000u64;
            for _ in 0..9 {
                q.on_delay(delay, 0, 1, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
                now += 1_000_000;
            }
            assert_eq!(q.rtt_band(), want, "rtt {delay}ms -> band {want}");
        }
    }

    #[test]
    fn test_qos_adaptive_gradual_increase_on_good_net() {
        // 好网动态屏：内容驱动 fps → 满档 30；ratio 动态屏回升/保持满档。
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        let mut now = 2_000_000u64; // 越过 new_user 1s 窗口
        let (fps1, _) = q.on_delay(40, 0, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        now += 1_000_000;
        // 中间那次采样只为推进 QoS 内部计时（结果不参与断言）。
        let _ = q.on_delay(40, 0, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        now += 1_000_000;
        let (fps3, _) = q.on_delay(40, 0, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        assert!(fps3 >= fps1 && fps3 >= QOS_FPS, "good net must keep full fps");
        assert!(q.current_ratio_permille() >= 1000, "good net ratio >= 1000‰");
    }

    #[test]
    fn test_qos_constant_delay_never_touches_fps_or_ratio() {
        // 对齐 rustdesk `delay−RTT`：恒定延时不等于拥塞。800ms 固定传播延迟
        // 基线学成后：fps 满档（内容驱动，与网络无关）、码率满档。这正是
        // 此前 811ms→1fps/321kbps 自锁糊死的根因（固定 RTT 降 fps/降码率
        // 都毫无改善，只会更糊更卡）。
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        let mut now = 2_000_000u64;
        for _ in 0..8 {
            let (fps, _) = q.on_delay(800, 0, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
            now += 1_000_000;
            assert_eq!(fps, QOS_FPS, "constant 800ms must keep full fps, got {fps}");
        }
        assert!(
            q.current_ratio_permille() >= 1000,
            "constant 800ms != congestion: ratio stays full, got {}‰",
            q.current_ratio_permille()
        );
    }

    #[test]
    fn test_qos_network_never_drops_dynamic_fps_congestion_only_cuts_quality() {
        // 用户铁律：动态画面永不因网络降帧。拥塞（净延时超基线）只降 ratio
        //（模糊），fps 保持满档。
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        let mut now = 2_000_000u64;
        for _ in 0..3 {
            q.on_delay(800, 0, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
            now += 1_000_000;
        }
        let samples: Vec<u32> = (0..6)
            .map(|_| {
                let (f, _) = q.on_delay(1800, 0, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
                now += 1_000_000;
                f
            })
            .collect();
        assert!(
            samples.iter().all(|f| *f == QOS_FPS),
            "congestion must NOT drop dynamic fps, got {samples:?}"
        );
        assert!(
            q.current_ratio_permille() < 1000,
            "congestion cuts bitrate ratio, got {}‰",
            q.current_ratio_permille()
        );
    }

    #[test]
    fn test_qos_dynamic_fps_never_network_driven_even_4s() {
        // 极端弱网（4s e2e）动态屏：fps 仍满档 30——网络不再驱动 fps
        //（radically 反转旧的"延时→降fps"逻辑，用户投诉的 1 帧状态从机制上
        // 出局）；慢网络的影响全部落在 ratio/质量上。
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        let (fps, _) = q.on_delay(4000, 0, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, 700_000));
        assert_eq!(fps, QOS_FPS, "4s dynamic net must keep full fps, got {fps}");
        let mut sink = fps;
        let mut now = 1_700_000u64;
        for _ in 0..8 {
            let (nf, _) = q.on_delay(4000, 0, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
            sink = nf;
            now += 1_000_000;
        }
        assert_eq!(sink, QOS_FPS, "sustained 4s net keeps full fps, got {sink}");
    }

    #[test]
    fn test_qos_dynamic_fps_decode_backpressure_steps_and_floor() {
        // 唯一允许降帧的信号 = 浏览器解码背压：decode_fps 低且队列深 →
        // 24 → 15（下限）；背压消失立即回 30。
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        let mut now = 2_000_000u64;
        let (fps1, _) = q.on_delay(40, 0, 30, 1.0, &qos_ctx_bp(QOS_BR_BALANCED, 600, now, 18, 20));
        assert_eq!(fps1, 24, "mild backpressure steps to 24, got {fps1}");
        now += 1_000_000;
        let (fps2, _) = q.on_delay(40, 0, 30, 1.0, &qos_ctx_bp(QOS_BR_BALANCED, 600, now, 9, 30));
        assert_eq!(fps2, QOS_DYNAMIC_MIN_FPS, "severe backpressure floors at 15, got {fps2}");
        now += 1_000_000;
        let (fps3, _) = q.on_delay(40, 0, 30, 1.0, &qos_ctx_bp(QOS_BR_BALANCED, 600, now, 30, 0));
        assert_eq!(fps3, QOS_FPS, "backpressure gone -> full fps back, got {fps3}");
    }

    #[test]
    fn test_qos_bad_net_drops_fps_regardless_of_static_screen() {
        // 静止屏（无字节帧）不受动态下限保护：4s e2e fps 直接压到 MIN_FPS=1
        // ——静止无内容，掉帧不可见，省带宽。网络对静止屏不影响行为。
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        let (fps, _) = q.on_delay(4000, 0, 0, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, 1_000_000));
        assert_eq!(fps, 1, "static screen at 1fps, got {fps}");
    }

    #[test]
    fn test_qos_adaptive_static_screen_no_ratio_increase() {
        // 动态屏判定（rustdesk DYNAMIC_SCREEN = 每秒≥2 帧编码）：3s 只有
        // 1 帧 → 非动态屏 → 好网也不升码率。
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        let _ = q.on_delay(40, 0, 1, 3.0, &qos_ctx(QOS_BR_BALANCED, 600, 3_000_000));
        assert_eq!(q.current_ratio_permille(), 1000, "static screen stays at 1000‰");
    }

    /// TestDelay 探针（R4 甲 A1 / 对齐 rustdesk cm::TestDelay）：probe 是纯
    /// 网络层往返（不含解码/渲染管线）。probe 健康而 e2e 高 → 拥塞证据不成立
    /// （管线/解码积压）→ 不降码率（动态画面保清晰铁律）；probe 也高（真
    /// 拥塞）或未上报（0）→ 维持原 e2e 判据降档。
    #[test]
    fn test_qos_probe_confirms_network_congestion() {
        // 健康期：baseline 学到 40ms。
        let mut now = 3_000_000u64;
        let mut warm = QosAdaptive::new(QOS_BR_BALANCED);
        for _ in 0..9 {
            now += 300_000;
            warm.on_delay(40, 20, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        // 场景 1：probe 恒 20ms（网络健康），e2e 跳到 800ms 并持续（管线积压）
        // → 即使 over 大也不降码率（pipeline_bloated 分支）。
        let mut q1 = warm;
        for _ in 0..24 {
            now += 300_000;
            q1.on_delay(800, 20, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        let p1 = q1.ratio_permille();
        assert!(p1 >= 900, "网络健康+管线积压不应降码率，实际 {p1}‰");
        // 场景 2：probe 与 e2e 同步高（真网络拥塞）→ 降码率。
        now = 3_000_000u64;
        let mut q2 = QosAdaptive::new(QOS_BR_BALANCED);
        for _ in 0..9 {
            now += 300_000;
            q2.on_delay(40, 40, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        for _ in 0..24 {
            now += 300_000;
            q2.on_delay(800, 800, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        let p2 = q2.ratio_permille();
        assert!(p2 < 900, "真拥塞应降码率，实际 {p2}‰");
        // 场景 3：probe 未上报（0，老浏览器/测试）→ 原 e2e 判据降档。
        now = 3_000_000u64;
        let mut q3 = QosAdaptive::new(QOS_BR_BALANCED);
        for _ in 0..9 {
            now += 300_000;
            q3.on_delay(40, 0, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        for _ in 0..24 {
            now += 300_000;
            q3.on_delay(800, 0, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        let p3 = q3.ratio_permille();
        assert!(p3 < 900, "无探针沿用原判据应降码率，实际 {p3}‰");
    }

    /// MYS-886 回归：probe 健康但 relay fan-out 在丢帧（媒体链路拥塞的直接
    /// 证据）→ pipeline_bloated 豁免必须失效，码率要降。旧代码在带宽不足
    /// 场景把码率顶在 ceiling，积压数秒、帧全部超龄丢弃（渲染 0 帧卡死）。
    #[test]
    fn test_qos_relay_congestion_overrides_pipeline_bloated() {
        let mut now = 3_000_000u64;
        let mut warm = QosAdaptive::new(QOS_BR_BALANCED);
        for _ in 0..9 {
            now += 300_000;
            warm.on_delay(40, 20, 30, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        // probe 恒 20ms（"网络健康"假象），e2e 800ms，但 relay 在丢帧
        // （relay_congest_delta>0）→ 必须按拥塞降档。
        let mut ctx = qos_ctx(QOS_BR_BALANCED, 600, now);
        ctx.relay_congest_delta = 1;
        // ctx 在进循环前就固定，循环内推进 now 不会影响任何输入（原来那两句
        // `now += 300_000` 从来没被读过），故只喂固定 ctx。
        for _ in 0..24 {
            warm.on_delay(800, 20, 30, 1.0, &ctx);
        }
        let p = warm.ratio_permille();
        assert!(p < 900, "relay 丢帧证据应解除豁免并降码率，实际 {p}‰");
    }

    /// probe 中值抗尖峰：单次 probe 尖峰不移动网络层中值（降档证据稳定）。
    #[test]
    fn test_qos_probe_median_filters_spike() {
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        let mut now = 3_000_000u64;
        // 5 个健康 probe 样本后塞一个 2000ms 尖峰：5 窗口中值应保持健康。
        for _ in 0..5 {
            now += 300_000;
            q.on_delay(40, 20, 1, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        now += 300_000;
        q.on_delay(40, 2000, 1, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        assert_eq!(q.probe_median_delay(), 20, "单次 probe 尖峰不应移动中值");
    }

    /// probe 未上报（0）：probe_median_delay() 返回 0 = 无探针。
    #[test]
    fn test_qos_probe_absent_returns_zero() {
        let q = QosAdaptive::new(QOS_BR_BALANCED);
        assert_eq!(q.probe_median_delay(), 0, "未上报时 probe 中值应为 0（兼容）");
    }

    /// R4 甲A0 五态 / A2 质量反馈状态机：网络层 probe 健康 → Good；probe
    /// 抬升 → Medium/Degraded/Critical；状态是纯观测快照，不影响 fps/ratio
    /// 决策（决策测试仍全绿）。
    #[test]
    fn test_qos_quality_state_transitions() {
        // 初始 Unknown（首样本前）。
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        assert_eq!(q.quality_state(), QosQualityState::Unknown);

        // 健康：probe 20ms 恒定 → Good。
        let mut now = 3_000_000u64;
        for _ in 0..9 {
            now += 300_000;
            q.on_delay(40, 20, 1, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        assert_eq!(q.quality_state(), QosQualityState::Good, "网络健康应 Good");

        // probe 抬到 500ms（e2e 保持低 → over≈0，状态由网络层单独驱动）
        // → Degraded（300-800 带）。
        for _ in 0..6 {
            now += 300_000;
            q.on_delay(40, 500, 1, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        assert_eq!(q.quality_state(), QosQualityState::Degraded, "probe 500 → Degraded");

        // probe 抬到 900ms → Critical（≥800 带）。
        for _ in 0..6 {
            now += 300_000;
            q.on_delay(40, 900, 1, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        assert_eq!(q.quality_state(), QosQualityState::Critical, "probe 900 → Critical");

        // probe 回落 30ms → 恢复 Good（中值窗口排出尖峰后）。
        for _ in 0..8 {
            now += 300_000;
            q.on_delay(40, 30, 1, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        assert_eq!(q.quality_state(), QosQualityState::Good, "网络恢复 → Good");
    }

    /// 无探针（probe=0）时状态由 e2e 拥塞增量 over 驱动（保持兼容）。
    #[test]
    fn test_qos_quality_state_without_probe() {
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        let mut now = 3_000_000u64;
        // 健康期 e2e 40ms，baseline 学到 40。
        for _ in 0..9 {
            now += 300_000;
            q.on_delay(40, 0, 1, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        // 持续高 e2e（无探针）→ over 大 → 至少 Medium。
        for _ in 0..12 {
            now += 300_000;
            q.on_delay(800, 0, 1, 1.0, &qos_ctx(QOS_BR_BALANCED, 600, now));
        }
        assert!(
            matches!(q.quality_state(), QosQualityState::Medium | QosQualityState::Degraded | QosQualityState::Critical),
            "无探针持续高 e2e → 状态劣化，实际 {:?}",
            q.quality_state()
        );
    }

    #[test]
    fn test_avg_frame_bytes() {
        let w: VecDeque<u32> = (0..48).map(|i| if i < 20 { 5000 } else { 2000 }).collect();
        let avg = avg_frame_bytes(&w);
        assert!((avg - 3250.0).abs() < 1.0);
        assert_eq!(avg_frame_bytes(&VecDeque::new()), 0.0);
    }

    /// #85 编码器故障热备 + #84 慢帧：统一降级决策纯函数。
    #[test]
    fn test_next_degrade_codec_trigger() {
        // 未达阈值：不降。
        assert_eq!(next_degrade_codec("av1", 9, 0, false), None, "slow <10 不降");
        assert_eq!(next_degrade_codec("av1", 0, 4, false), None, "err <5 不降");
        // #84 慢帧：连续 10 帧 >66ms → 降一档（av1→h264，MYS-954 VP8/VP9 已移除）。
        assert_eq!(next_degrade_codec("av1", 10, 0, false).as_deref(), Some("h264"));
        // #85 故障热备：连续 5 帧 encode Err → 降一档。
        assert_eq!(next_degrade_codec("av1", 0, 5, false).as_deref(), Some("h264"));
        // 两路径都达：仍只降一档（复用 fallback 链）。
        assert_eq!(next_degrade_codec("av1", 10, 5, false).as_deref(), Some("h264"));
        // 已降级过：不再降（一次性防重建风暴）。
        assert_eq!(next_degrade_codec("av1", 10, 5, true), None);
        // h264 末档：无更低 codec，不降（丢帧追新兜底）。
        assert_eq!(next_degrade_codec("h264", 10, 5, false), None);
    }

    #[test]
    fn test_apply_gray_neutralizes_chroma_keeps_luma() {
        // 8x8 I420: Y=64, U=16, V=16 字节。apply_gray 后 UV 全 128，Y 不动。
        let w = 8usize;
        let h = 8usize;
        let mut i420 = vec![0u8; w * h * 3 / 2];
        i420[..w * h].fill(90); // Y
        i420[w * h..].fill(200); // UV
        apply_gray(&mut i420);
        assert_eq!(i420[..w * h].iter().min().copied().unwrap(), 90, "Y untouched");
        assert_eq!(i420[w * h..].iter().max().copied().unwrap(), 128, "UV neutralized");
        assert_eq!(i420[w * h..].iter().min().copied().unwrap(), 128, "UV neutralized");
    }

    /// R5#32 剪贴板大文本截断：未超限原样；超限截断到最近 UTF-8 字符边界
    /// （中英文混排不切出非法字符/半个码点）。
    #[test]
    fn test_clipboard_truncate_boundary() {
        // 未超限：原样返回。
        assert_eq!(clipboard_truncate("hello", 100), "hello");
        // 英文超限：截断长度恰为 max。
        let long = "a".repeat(600_000);
        assert_eq!(clipboard_truncate(&long, 1000).len(), 1000);
        // 中文（UTF-8 每字 3 字节）+ floor_char_boundary：max 落在字符中间
        // 时前移到完整字符边界，绝不切半个字。
        let cjk: String = "中".repeat(1_000); // 3000 字节
        let t = clipboard_truncate(&cjk, 1_001);
        let n = t.len();
        assert!(n <= 1_001, "截断不得超过 max：{n}");
        assert!(n % 3 == 0, "不得切半个中文字符：{n}");
        // 混排尾部尽量贴近 max。
        let mixed = format!("{}abc{}", "中".repeat(333), "x".repeat(700));
        let tm = clipboard_truncate(&mixed, 1_400);
        assert!(std::str::from_utf8(tm.as_bytes()).is_ok(), "截断必须合法 UTF-8");
        assert!(tm.len() <= 1_400);
    }

    #[tokio::test]
    async fn test_set_gray_flag_roundtrip() {
        let dm = DesktopManager::new(DesktopConfig::default());
        let post: PostFn = std::sync::Arc::new(|_| {});
        assert!(!dm.gray_enabled(), "gray defaults off");
        assert!(!dm.monochrome_now(), "monochrome defaults off (gray off)");
        dm.set_gray(true, post.clone()).await.unwrap();
        assert!(dm.gray_enabled());
        // AV1 默认 codec：灰度开启 → 派生 monochrome 为真（重建流在 start 后）。
        assert!(dm.monochrome_now());
        dm.set_gray(false, post).await.unwrap();
        assert!(!dm.gray_enabled());
        assert!(!dm.monochrome_now());
    }

    fn budget(fps: f64) -> f64 {
        let cfg = DesktopConfig::default();
        cfg.max_bps as f64 / 8.0 / fps
    }

    // ── MYS-2765 修复回归 ─────────────────────────────────────────

    /// #1 早退后 running 必须归零，且能再次 start 拉起（旧实现把 running
    /// 永久留在 true，`start()` 直接 return，桌面再也开不起来）。
    ///
    /// 用 `capture=x11` 指向不存在的 DISPLAY 让 `capture::open_source` 失败
    /// ——这就是旧实现里最典型的一条早退路径。
    #[test]
    fn test_start_after_early_exit_restarts() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let dm = DesktopManager::new(DesktopConfig {
                capture: "x11".to_string(),
                // 大概率不存在的 display：open_source 必然返回 Err。
                display: Some(":4899".to_string()),
                ..DesktopConfig::default()
            });
            let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
            let p2 = posted.clone();
            let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));

            // 早退在另一 worker 线程上几乎立即发生（X11 连接失败是同步的），
            // `start()` 返回后再断言 `is_running()==true` 与之竞态（全量并行
            // 跑测试时偶发失败）。改为以「循环真的跑了一次」为证据：每次
            // start 都必须产出一条新的 `desktop:started{error}`，且随后
            // running 归零。旧实现第二次 start 被 running 卡住直接 return，
            // 不会产生第二条 error —— 断言仍然能抓住原缺陷。
            let errors = |posted: &Arc<std::sync::Mutex<Vec<serde_json::Value>>>| {
                posted
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|v| {
                        v["type"] == "desktop:started" && v["payload"]["error"].as_str().is_some()
                    })
                    .count()
            };
            for round in 1..=2usize {
                dm.start(post.clone()).await;
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while (errors(&posted) < round || dm.is_running())
                    && std::time::Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                assert_eq!(
                    errors(&posted),
                    round,
                    "第 {round} 次 start 必须真的拉起循环并报告 started{{error}}（旧实现第二次被 running 卡住直接 return）"
                );
                assert!(
                    !dm.is_running(),
                    "第 {round} 次早退后 running 必须归零，否则 start() 永远直接 return"
                );
            }
            dm.stop(post).await;
            assert!(!dm.is_running(), "stop 后 running 归零");
        });
    }

    /// 静态心跳 / reqkey 重编的必须是**最近一次真实编码**的画面：真实帧 move
    /// 进 last（旧 buffer 归还池），合成帧不覆盖 last（MYS-2765 验收复核：
    /// 旧实现 ≥500ms 才采样一次，心跳 IDR 会把画面倒回更早的内容）。
    #[test]
    fn test_retain_last_encoded_keeps_latest_real_frame() {
        let pool = FramePool::new(4);
        let mut last: Option<(usize, usize, Vec<u8>)> = None;
        let frame = |v: u8| capture::Frame { bgra: vec![v; 2 * 2 * 4], width: 2, height: 2 };

        // 连续两帧真实内容（间隔远小于 500ms）：last 必须是第二帧。
        let mut a = frame(1);
        retain_last_encoded(&mut last, &mut a, false, &pool);
        let mut b = frame(2);
        retain_last_encoded(&mut last, &mut b, false, &pool);
        assert_eq!(last.as_ref().unwrap().2[0], 2, "last 必须是最近一次真实编码的帧");
        assert!(a.bgra.is_empty() && b.bgra.is_empty(), "buffer 已 move 走");

        // 合成帧（last 的拷贝）编码后不得覆盖 last，buffer 归还池。
        let mut syn = pooled_frame(&pool, 2, 2, &last.as_ref().unwrap().2);
        syn.bgra[0] = 9; // 若被误存，last 会变成 9
        retain_last_encoded(&mut last, &mut syn, true, &pool);
        assert_eq!(last.as_ref().unwrap().2[0], 2, "合成帧不得覆盖 last");
        assert_eq!(last.as_ref().unwrap().0, 2);
    }

    /// #1 旧代任务退出不得清除新代的 running（否则新流被误标未运行，
    /// 下一次 start 会拉起第二个编码循环）。
    #[test]
    fn test_superseded_generation_does_not_clear_running() {
        let running = Arc::new(AtomicBool::new(true));
        let generation = Arc::new(AtomicU64::new(2)); // 当前是第 2 代
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        {
            // 第 1 代（已被取代）的任务收尾。
            let _old = RunGuard {
                generation: generation.clone(),
                mine: 1,
                running: running.clone(),
                post: post.clone(),
                exit_state: Arc::new(AtomicU8::new(EXIT_NONE)),
            };
        }
        assert!(
            running.load(Ordering::SeqCst),
            "旧代退出必须保留新代的 running"
        );
        assert!(
            posted.lock().unwrap().is_empty(),
            "旧代退出不得广播 desktop:stopped（会误关新流）"
        );
        // 当前代退出才清 running，并补发 stopped。
        {
            let _cur = RunGuard {
                generation: generation.clone(),
                mine: 2,
                running: running.clone(),
                post: post.clone(),
                exit_state: Arc::new(AtomicU8::new(EXIT_NONE)),
            };
        }
        assert!(!running.load(Ordering::SeqCst), "当前代退出清 running");
        let list = posted.lock().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["type"], "desktop:stopped");
    }

    /// #1 早退已广播 `desktop:started{error}` 时，guard 不再补一条
    /// `desktop:stopped`（浏览器会对两者都退回终端，重复会多一次 toast）。
    #[test]
    fn test_guard_does_not_double_broadcast_after_started_error() {
        let running = Arc::new(AtomicBool::new(true));
        let generation = Arc::new(AtomicU64::new(1));
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        let exit_state = Arc::new(AtomicU8::new(EXIT_STARTED_ERROR));
        {
            let _g = RunGuard {
                generation,
                mine: 1,
                running: running.clone(),
                post,
                exit_state,
            };
        }
        assert!(!running.load(Ordering::SeqCst), "running 仍必须归零");
        assert!(posted.lock().unwrap().is_empty(), "已报过错就不再补 stopped");
    }

    /// 编码尺寸未知（尚未启动过）时 encode_dims 返回 None，QoS 基准回落
    /// 1080p——那是面板数值，不参与编码决策。
    #[test]
    fn test_encode_dims_unknown_before_start() {
        let dm = DesktopManager::new(DesktopConfig::default());
        assert_eq!(dm.encode_dims(), (None, None));
    }

    /// #7 QoS 用运行时档位与**实际编码分辨率**：`on_qos_delay` 回传的
    /// `bitrate_kbps` 必须按真实编码尺寸 × 运行时质量档算，而不是启动 config
    /// 与硬编码 1920x1080。720p 屏下按 1080p 算会把码率报高 2-3 倍。
    #[test]
    fn test_qos_uses_runtime_quality_and_encode_dims() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let dm = DesktopManager::new(DesktopConfig::default()); // balanced
            let post: PostFn = Arc::new(|_| {});
            // 编码器在实际 1280x720 上跑起来（pipeline 会写这个值）。
            store_encode_dims(&dm.qos_encode_dims, 1280, 720);
            assert_eq!(dm.encode_dims(), (Some(1280), Some(720)));
            let balanced = dm.qos_base_bps(Some(1280), Some(720), encoder::QUALITY_BALANCED);
            let expected = encoder::target_bitrate(1280, 720, 0, encoder::QUALITY_BALANCED);
            assert_eq!(balanced, expected.max(dm.config.min_bps), "基准按实际 720p 尺寸算");
            let wrong_1080p = encoder::target_bitrate(1920, 1080, 0, encoder::QUALITY_BALANCED);
            assert!(balanced < wrong_1080p, "不能按 1080p 报码率");

            // 运行时切到 best 档：qos-ack 回传的码率必须恰好按
            // 实际 720p × best 档算出。旧实现用启动 config(balanced) +
            // 硬编码 1080p → 回传 ≈1389kbps，与这里期望的 1500 对不上。
            dm.set_quality("best", 0, post.clone()).await.unwrap();
            let (fps, scale, kbps, _) = dm.on_qos_delay(40, 40, 30, 0, 1).await;
            assert!(fps >= 1 && scale >= 100);
            let best = dm.qos_base_bps(Some(1280), Some(720), encoder::QUALITY_BEST);
            assert!(best > balanced, "best 档基准高于 balanced");
            // on_qos_delay 的回传值 = base_bps × 生效缩放‰ / 1000 / 1000。
            let expected_kbps = best * (scale as u64) / 1000 / 1000;
            assert!(
                kbps.abs_diff(expected_kbps) <= 1,
                "qos-ack 码率必须按运行时 best 档 × 实际 1280x720 算出：\
                 got {kbps}, expected {expected_kbps}"
            );
            let stale_1080p_balanced =
                encoder::target_bitrate(1920, 1080, 0, encoder::QUALITY_BALANCED) / 1000;
            assert_ne!(
                expected_kbps, stale_1080p_balanced,
                "该用例必须能区分新旧基准（否则断言无意义）"
            );

            // 用户自定义硬顶优先于分辨率模型。
            dm.set_quality("balanced", 2000, post).await.unwrap();
            assert_eq!(
                dm.qos_base_bps(Some(1280), Some(720), encoder::QUALITY_BALANCED),
                2_000_000,
                "自定义 kbps 硬顶优先"
            );
        });
    }

    /// #3 QoS 比例环：250ms 采样下 3s（12 次样本）内必须至少触发一次
    /// `adjust_ratio`。旧实现用 `elapsed_s as u32` 累加，每次都截断成 0，
    /// 阈值永远不达——比例环等于失效。用"拥塞后 ratio 是否真的下降"观测。
    #[test]
    fn test_qos_ratio_loop_triggers_on_250ms_samples() {
        let mut q = QosAdaptive::new(QOS_BR_BALANCED);
        let mut now = 5_000_000u64;
        // 先建立健康基线并走满一个 3s 窗口（12 × 0.25s），让累加器归零。
        for _ in 0..12 {
            q.on_delay(40, 40, 30, 0.25, &qos_ctx(QOS_BR_BALANCED, 600, now));
            now += 250_000;
        }
        let healthy = q.current_ratio_permille();
        assert_eq!(healthy, 1000, "健康期满档");
        // 拥塞：e2e 与 probe 同步抬到 800ms，再喂 12 次 0.25s 样本（=3s）。
        // 旧实现累加 `elapsed_s as u32` 每次截断成 0，这个窗口永不触发
        // adjust_ratio，ratio 会一直停在 1000‰。
        for _ in 0..12 {
            q.on_delay(800, 800, 30, 0.25, &qos_ctx(QOS_BR_BALANCED, 600, now));
            now += 250_000;
        }
        assert!(
            q.current_ratio_permille() < healthy,
            "250ms 采样 3s 内必须触发 adjust_ratio 并降码率，got {}‰",
            q.current_ratio_permille()
        );
    }

    // ── MYS-2765 #10：鼠标注入原点偏移 ────────────────────────────

    /// 原点 (1280,0)（第二块屏）时，浏览器坐标 (x,y) 必须注入到 (x+1280, y)。
    ///
    /// 注入用可测替身接收事件（真机注入需要 X/Windows 后端）：验证
    /// `handle_mouse` 算出来的**最终注入坐标**，这是点击落错屏的直接原因。
    #[tokio::test]
    async fn test_handle_mouse_applies_monitor_origin() {
        let dm = DesktopManager::new(DesktopConfig::default());
        let got: Arc<std::sync::Mutex<Vec<input::InputEvent>>> = Default::default();
        let g2 = got.clone();
        dm.set_input_sink(Arc::new(move |ev| g2.lock().unwrap().push(ev)));

        // 默认原点 (0,0)：坐标原样注入。
        dm.handle_mouse(&serde_json::json!({"type":"move","x":10,"y":20}))
            .await;
        assert_eq!(
            got.lock().unwrap().pop(),
            Some(input::InputEvent::MouseMove { x: 10, y: 20 }),
            "未选屏时坐标原样注入"
        );

        // 采集源选定第二块屏（原点 +1280+0）。
        dm.capture_origin
            .store(capture::pack_origin(1280, 0), Ordering::Relaxed);
        assert_eq!(dm.capture_origin(), (1280, 0));

        dm.handle_mouse(&serde_json::json!({"type":"move","x":10,"y":20}))
            .await;
        assert_eq!(
            got.lock().unwrap().pop(),
            Some(input::InputEvent::MouseMove { x: 1290, y: 20 }),
            "第二屏：注入坐标必须加上原点偏移（否则点击落到主屏）"
        );

        // 按下/抬起不带坐标，不能被加上偏移。
        dm.handle_mouse(&serde_json::json!({"type":"down","button":0}))
            .await;
        assert_eq!(
            got.lock().unwrap().pop(),
            Some(input::InputEvent::MouseDown { button: 0 }),
            "按钮事件不得被改写"
        );

        // 负原点（主屏左侧副屏 -1920+0）也要正确偏移。
        dm.capture_origin
            .store(capture::pack_origin(-1920, 0), Ordering::Relaxed);
        dm.handle_mouse(&serde_json::json!({"type":"move","x":5,"y":5}))
            .await;
        assert_eq!(
            got.lock().unwrap().pop(),
            Some(input::InputEvent::MouseMove { x: -1915, y: 5 }),
            "负原点同样要加上"
        );
    }

    /// #11 队列拥塞时释放事件（KeyUp/MouseUp）仍被投递——由 input 模块的
    /// 合并队列保证，这里从 manager 侧确认按键路径走的是同一个队列入口。
    #[tokio::test]
    async fn test_handle_key_does_not_drop_release() {
        let dm = DesktopManager::new(DesktopConfig::default());
        let got: Arc<std::sync::Mutex<Vec<input::InputEvent>>> = Default::default();
        let g2 = got.clone();
        dm.set_input_sink(Arc::new(move |ev| g2.lock().unwrap().push(ev)));
        for _ in 0..500 {
            dm.handle_mouse(&serde_json::json!({"type":"move","x":1,"y":1}))
                .await;
        }
        dm.handle_key(&serde_json::json!({"code":"ControlLeft","down":true}))
            .await;
        dm.handle_key(&serde_json::json!({"code":"ControlLeft","down":false}))
            .await;
        let events = got.lock().unwrap().clone();
        assert!(
            events.contains(&input::InputEvent::KeyUp { code: "ControlLeft".into() }),
            "KeyUp 必须在大量输入后仍被投递: {} 条事件",
            events.len()
        );
    }

    /// #4 灰度/单色不得失步：AV1 开灰度 → 切 h264 → 关灰度 → 切回 av1，
    /// 派生出的 monochrome 必须是 false。旧实现把 monochrome 存成独立字段，
    /// 这条路径会残留 true——切回 AV1 后输出单色而 UI 显示灰度已关。
    #[tokio::test]
    async fn test_monochrome_derived_never_desyncs_from_gray() {
        let dm = DesktopManager::new(DesktopConfig::default()); // codec=av1
        let post: PostFn = Arc::new(|_| {});
        dm.set_gray(true, post.clone()).await.unwrap();
        assert!(dm.monochrome_now(), "AV1 + 灰度 → 单色");
        dm.set_codec("h264", post.clone()).await.unwrap();
        assert!(!dm.monochrome_now(), "H264 无 monochrome 能力 → 恒 false");
        dm.set_gray(false, post.clone()).await.unwrap();
        assert!(!dm.monochrome_now());
        dm.set_codec("av1", post.clone()).await.unwrap();
        assert!(
            !dm.monochrome_now(),
            "灰度已关，切回 AV1 不得输出单色（旧实现在这里失步）"
        );
        // 反向再验一次：AV1 + 灰度开启 → 派生为真。
        dm.set_gray(true, post).await.unwrap();
        assert!(dm.monochrome_now());
    }

    /// #5 奇数分辨率不再拒绝启动/不得 panic：1919x1079 的 BGRA 帧按偶数裁剪
    /// （1918x1078）后必须能转换 + 编码出帧。裁剪只丢最后一列/行，其余像素
    /// 不动——不是缩放。
    #[test]
    fn test_odd_resolution_frame_encodes_without_panic() {
        let cfg = DesktopConfig {
            fps: 15.0,
            ..DesktopConfig::default()
        };
        let running = Arc::new(AtomicBool::new(true));
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        let r2 = running.clone();
        let src: Box<dyn capture::FrameSource> = Box::new(ModerateSource {
            w: 1919,
            h: 1079,
            t: 0,
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let bw = cfg.max_bps;
            let handle = tokio::spawn(run_desktop_pipeline(
                cfg, r2, test_shared(post, bw), src, "test".to_string(),
            ));
            tokio::time::sleep(Duration::from_secs(2)).await;
            running.store(false, Ordering::SeqCst);
            let _ = handle.await;
        });
        let list = posted.lock().unwrap();
        let started = list
            .iter()
            .find(|v| v["type"] == "desktop:started")
            .expect("奇数分辨率必须能启动（旧实现直接报 must be even 退出）");
        assert!(
            started["payload"]["error"].is_null(),
            "奇数分辨率不应报错，got {started:?}"
        );
        assert_eq!(started["payload"]["width"], 1918, "宽度裁剪到偶数");
        assert_eq!(started["payload"]["height"], 1078, "高度裁剪到偶数");
        let frags = list
            .iter()
            .filter(|v| v["type"] == "desktop:video" && v["payload"]["kind"] == "frag")
            .count();
        assert!(frags > 0, "裁剪后必须正常出帧，got {frags}");
    }

    /// #5 热路径守卫：新帧比当前编码尺寸小时必须跳过该帧，而不是撞上转换侧的
    /// `upscale unsupported` 断言把整条流冲掉（`bgra_to_i420_scaled` 对
    /// `w1 > w0` 直接 panic，panic 会终结整个编码任务）。
    #[test]
    fn test_frame_smaller_than_encode_size_is_skipped_not_panicked() {
        // 编码器在 1920x1080（换屏前/重建前），新帧 1280x720 → 必须判定为跳过。
        assert!(frame_below_encode_size(1280, 720, 1920, 1080), "更小的帧必须跳过");
        assert!(frame_below_encode_size(1920, 1079, 1920, 1080), "单边更小也必须跳过");
        // 同尺寸 / 更大尺寸 → 正常编码（更大尺寸由尺寸变更检测重建，不进这条守卫）。
        assert!(!frame_below_encode_size(1920, 1080, 1920, 1080));
        assert!(!frame_below_encode_size(2560, 1440, 1920, 1080));
        // 断言本身确实会 panic（说明这个守卫不是多余的防御）。
        let src = vec![0u8; 4 * 4 * 4];
        let caught = std::panic::catch_unwind(|| {
            color::bgra_to_i420_scaled(&src, 4, 4, 16, 8, 8)
        });
        assert!(caught.is_err(), "转换侧的 upscale 断言确实会 panic —— 守卫必须挡在前面");
    }

    /// #6 reqkey {reinit:true}：置标志后下一个编码帧必须重新携带 init 段
    /// （`desktop:video{kind:init}`）。只补 IDR 不够——浏览器手里的参数集
    /// 在流重建/token 吊销后已失效。
    #[test]
    fn test_reinit_request_resends_init_segment() {
        let cfg = DesktopConfig {
            fps: 15.0,
            capture: "x11".to_string(), // 仅用于 config，下面直接注入 src
            ..DesktopConfig::default()
        };
        let running = Arc::new(AtomicBool::new(true));
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        let r2 = running.clone();
        let shared = test_shared(post, cfg.max_bps);
        let reinit = shared.reinit_request.clone();
        let src: Box<dyn capture::FrameSource> = Box::new(ModerateSource {
            w: 320,
            h: 180,
            t: 0,
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let handle = tokio::spawn(run_desktop_pipeline(
                cfg, r2, shared, src, "test".to_string(),
            ));
            // 等首个 init + 若干帧。
            tokio::time::sleep(Duration::from_millis(600)).await;
            let inits_before = count_inits(&posted);
            assert_eq!(inits_before, 1, "启动只应有一个 init");
            // 浏览器 reqkey {reinit:true}
            reinit.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(800)).await;
            let inits_after = count_inits(&posted);
            running.store(false, Ordering::SeqCst);
            let _ = handle.await;
            assert!(
                inits_after > inits_before,
                "reinit 后必须重发 init 段，before={inits_before} after={inits_after}"
            );
        });
    }

    /// MYS-2837 回归：AV1 灰度切换必须是**原地**编码器重建 + 重发 init，
    /// 不能 stop→start 整条桌面流。
    ///
    /// 未修复基线（`set_gray` 里 `stop()` + `start()`）在真环境上会把 relay
    /// 的 DesktopStream 删掉重建，新流的首个 init 排在上行积压队列末尾被
    /// "丢旧保新"丢弃 → relay 永远等不到 init → 浏览器永久停在"正在通过
    /// 中继（Relay）拉流…"（AV1 720p/1080p 均复现）。
    ///
    /// 断言点（对基线**必然失败**，因为基线根本没有原地重建路径）：
    ///   1. 灰度开关不产生 `desktop:stopped`（流不重建）；
    ///   2. 切换后必须出现**新的** init 段（新参数集要送给 viewer）；
    ///   3. 切换后关键帧必须继续产出（不是卡死）。
    #[test]
    fn test_gray_toggle_rebuilds_encoder_in_place_and_resends_init() {
        let cfg = DesktopConfig {
            fps: 15.0,
            codec: "av1".to_string(),
            capture: "x11".to_string(), // 仅用于 config，下面直接注入 src
            ..DesktopConfig::default()
        };
        let running = Arc::new(AtomicBool::new(true));
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        let r2 = running.clone();
        let shared = test_shared(post, cfg.max_bps);
        let mono = shared.mono_target.clone();
        let src: Box<dyn capture::FrameSource> = Box::new(ModerateSource {
            w: 320,
            h: 180,
            t: 0,
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let handle = tokio::spawn(run_desktop_pipeline(
                cfg, r2, shared, src, "test".to_string(),
            ));
            // 等首个 init + 若干帧稳定下来。
            tokio::time::sleep(Duration::from_millis(700)).await;
            let inits_before = count_inits(&posted);
            assert_eq!(inits_before, 1, "启动只应有一个 init");
            let stopped_before = count_type(&posted, "desktop:stopped");
            let keys_before = count_key_frags(&posted);

            // 等价于 desktop:gray {enabled:true}：只改目标值，不碰流生命周期。
            mono.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(900)).await;

            let inits_after = count_inits(&posted);
            let stopped_after = count_type(&posted, "desktop:stopped");
            let keys_after = count_key_frags(&posted);
            running.store(false, Ordering::SeqCst);
            let _ = handle.await;

            assert_eq!(
                stopped_after, stopped_before,
                "灰度切换不得停流（旧实现 stop→start 会让 relay 删掉 DesktopStream，\
                 新流 init 被上行背压丢弃 → 浏览器永久卡在 Relay 拉流）"
            );
            assert!(
                inits_after > inits_before,
                "灰度切换必须重发 init 段（新参数集要送给 viewer），\
                 before={inits_before} after={inits_after}"
            );
            assert!(
                keys_after > keys_before,
                "灰度切换后必须继续产关键帧（不是卡死），before={keys_before} after={keys_after}"
            );
        });
    }

    /// 灰度原地重建后的**状态一致性**：关掉灰度必须再重发一次 init，并且
    /// 编码器回到彩色（`cfg.monochrome=false`）。正反两次切换都不得停流。
    #[test]
    fn test_gray_toggle_off_restores_color_and_resends_init_again() {
        let cfg = DesktopConfig {
            fps: 15.0,
            codec: "av1".to_string(),
            capture: "x11".to_string(),
            ..DesktopConfig::default()
        };
        let running = Arc::new(AtomicBool::new(true));
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        let r2 = running.clone();
        let shared = test_shared(post, cfg.max_bps);
        let mono = shared.mono_target.clone();
        let src: Box<dyn capture::FrameSource> = Box::new(ModerateSource {
            w: 320,
            h: 180,
            t: 0,
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let handle = tokio::spawn(run_desktop_pipeline(
                cfg, r2, shared, src, "test".to_string(),
            ));
            tokio::time::sleep(Duration::from_millis(700)).await;
            let inits_0 = count_inits(&posted);

            mono.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(700)).await;
            let inits_1 = count_inits(&posted);

            mono.store(false, Ordering::SeqCst);
            mono.store(false, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(700)).await;
            let inits_2 = count_inits(&posted);

            let stopped = count_type(&posted, "desktop:stopped");
            running.store(false, Ordering::SeqCst);
            let _ = handle.await;

            assert!(inits_1 > inits_0, "开灰度要重发 init：{inits_0} → {inits_1}");
            assert!(inits_2 > inits_1, "关灰度要再重发一次 init：{inits_1} → {inits_2}");
            assert_eq!(stopped, 0, "两次灰度切换都不得停流（不得出现 desktop:stopped）");
        });
    }

    /// 重复设置相同 gray 必须是纯 no-op（不重建编码器、不重发 init）。
    ///
    /// 旧实现靠 `monochrome_now()` 的 was/now 比较做 no-op，但那条判断在
    /// stop→start 之后才成立；MYS-2837 改成目标值驱动后，这条语义必须用
    /// 编码循环的 `mono_target != cfg.monochrome` 判断继续成立。
    #[test]
    fn test_setting_same_gray_twice_is_noop() {
        let cfg = DesktopConfig {
            fps: 15.0,
            codec: "av1".to_string(),
            capture: "x11".to_string(),
            ..DesktopConfig::default()
        };
        let running = Arc::new(AtomicBool::new(true));
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        let r2 = running.clone();
        let shared = test_shared(post, cfg.max_bps);
        let mono = shared.mono_target.clone();
        let src: Box<dyn capture::FrameSource> = Box::new(ModerateSource { w: 320, h: 180, t: 0 });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let handle = tokio::spawn(run_desktop_pipeline(
                cfg, r2, shared, src, "test".to_string(),
            ));
            tokio::time::sleep(Duration::from_millis(700)).await;
            mono.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(700)).await;
            let inits_after_first = count_inits(&posted);

            // 重复设置同一值（浏览器重复点/重发命令）。
            for _ in 0..5 {
                mono.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            let inits_after_repeat = count_inits(&posted);

            running.store(false, Ordering::SeqCst);
            let _ = handle.await;
            assert_eq!(
                inits_after_repeat, inits_after_first,
                "重复设置相同 gray 必须是 no-op（不得重建编码器/重发 init），\
                 before={inits_after_first} after={inits_after_repeat}"
            );
        });
    }

    /// MYS-2837 返修回归：**目标 codec 不可用、回退成功** 之后目标必须收敛
    /// 到实际生效的 codec，不能每帧重建编码器/重置 seq/重发 init。
    ///
    /// 缺陷点（修复前 `mod.rs:1657-1696` 的成功分支）：只写 `cfg.codec`，
    /// 目标 `codec_target` 仍停在用户请求的不可用值。判据是
    /// `want_codec != cfg.codec`，于是**每一帧**都重新 `create_encoder_fallback`
    /// → 每帧 `mp4_cfg=None` / `seq=1` / `force_idr`，relay 侧 viewer 被反复
    /// 重置，桌面流等于不可用。
    ///
    /// 复现方式：先把目标 codec 设成一个 `DesktopConfig::supports_codec`
    /// 认可、但编码器工厂不认识的别名（`h264` 的大小写/空白变体走同一条
    /// 归一化路径，这里直接用未知串以命中 fallback 链），回退链会落到 h264
    /// 成功；断言后续帧不再产生新的 init。
    #[test]
    fn test_codec_fallback_converges_target_and_stops_rebuilding() {
        let cfg = DesktopConfig {
            fps: 15.0,
            codec: "av1".to_string(),
            capture: "x11".to_string(),
            ..DesktopConfig::default()
        };
        let running = Arc::new(AtomicBool::new(true));
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        let r2 = running.clone();
        let shared = test_shared(post, cfg.max_bps);
        let codec_target = shared.codec_target.clone();
        let src: Box<dyn capture::FrameSource> = Box::new(ModerateSource { w: 320, h: 180, t: 0 });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let handle = tokio::spawn(run_desktop_pipeline(
                cfg, r2, shared, src, "test".to_string(),
            ));
            tokio::time::sleep(Duration::from_millis(600)).await;
            let inits_before = count_inits(&posted);

            // 目标设成一个编码器工厂不认识、但 fallback 链能降到 h264 的值。
            // `create_encoder_fallback` 对未知 codec 的链是 [other, "h264"]，
            // 所以 other 失败后会成功建出 h264 —— 正是"成功回退"分支。
            *codec_target.write().unwrap() = "av1-mono-unsupported".to_string();
            tokio::time::sleep(Duration::from_millis(700)).await;

            // 回退成功：目标应已收敛到 h264。
            let converged = codec_target.read().unwrap().clone();
            let inits_after_fallback = count_inits(&posted);

            // 再等一段时间：若每帧重建，init 会继续增长。
            tokio::time::sleep(Duration::from_millis(900)).await;
            let inits_settled = count_inits(&posted);

            running.store(false, Ordering::SeqCst);
            let _ = handle.await;

            assert_eq!(
                converged, "h264",
                "回退成功后目标必须收敛到实际 codec，否则每帧重建"
            );
            assert!(
                inits_after_fallback > inits_before,
                "回退重建必须重发一次 init：{inits_before} → {inits_after_fallback}"
            );
            assert_eq!(
                inits_settled, inits_after_fallback,
                "目标收敛后不得再产生新的 init（每帧重建会让它持续增长）：\
                 after_fallback={inits_after_fallback} settled={inits_settled}"
            );
        });
    }

    /// MYS-2837 回归（同一根因的另一条入口）：运行时切 codec 也必须原地
    /// 重建编码器 + 重发 init，不得 stop→start 整条流。
    ///
    /// 未修复基线在这里 stop→start：relay 删掉 DesktopStream 再建新的，新流
    /// 首个 init 被上行背压丢掉 → 浏览器卡在"正在通过中继（Relay）拉流…"。
    #[test]
    fn test_codec_switch_rebuilds_encoder_in_place_and_resends_init() {
        let cfg = DesktopConfig {
            fps: 15.0,
            codec: "av1".to_string(),
            capture: "x11".to_string(),
            ..DesktopConfig::default()
        };
        let running = Arc::new(AtomicBool::new(true));
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        let r2 = running.clone();
        let shared = test_shared(post, cfg.max_bps);
        let codec_target = shared.codec_target.clone();
        let src: Box<dyn capture::FrameSource> = Box::new(ModerateSource { w: 320, h: 180, t: 0 });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let handle = tokio::spawn(run_desktop_pipeline(
                cfg, r2, shared, src, "test".to_string(),
            ));
            tokio::time::sleep(Duration::from_millis(700)).await;
            let inits_before = count_inits(&posted);
            let stopped_before = count_type(&posted, "desktop:stopped");

            // 等价于 desktop:codec {codec:"h264"}。
            *codec_target.write().unwrap() = "h264".to_string();
            tokio::time::sleep(Duration::from_millis(900)).await;

            let inits_after = count_inits(&posted);
            let stopped_after = count_type(&posted, "desktop:stopped");
            let keys_after = count_key_frags(&posted);
            running.store(false, Ordering::SeqCst);
            let _ = handle.await;

            assert_eq!(
                stopped_after, stopped_before,
                "切 codec 不得停流（旧实现 stop→start 会让新流 init 被上行背压丢弃）"
            );
            assert!(
                inits_after > inits_before,
                "切 codec 必须重发 init，before={inits_before} after={inits_after}"
            );
            assert!(keys_after > 0, "切 codec 后必须继续产关键帧");
        });
    }

    fn count_type(posted: &Arc<std::sync::Mutex<Vec<serde_json::Value>>>, ty: &str) -> usize {
        posted
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["type"] == ty)
            .count()
    }

    fn count_key_frags(posted: &Arc<std::sync::Mutex<Vec<serde_json::Value>>>) -> usize {
        posted
            .lock()
            .unwrap()
            .iter()
            .filter(|v| {
                v["type"] == "desktop:video"
                    && v["payload"]["kind"] == "frag"
                    && v["payload"]["key"].as_bool() == Some(true)
            })
            .count()
    }

    fn count_inits(posted: &Arc<std::sync::Mutex<Vec<serde_json::Value>>>) -> usize {
        posted
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["type"] == "desktop:video" && v["payload"]["kind"] == "init")
            .count()
    }

    /// #2 min_gap 不丢帧：等编码余量时已经 `try_latest()` 取出的帧不能被丢弃
    /// ——`try_latest` 是 take 语义，丢掉就再也没人取回来。旧实现在这里
    /// `continue`，低 fps 节拍（QoS 静态 1fps / 背压 15fps）下每拍白丢一帧。
    ///
    /// 决策点已抽成 [`pace_next_frame`]，这里直接核对两种结果：无更新帧时
    /// 必须**保留**手上帧（旧实现丢弃），有更新帧时换成新帧并归还旧 buffer。
    #[test]
    fn test_min_gap_does_not_drop_fetched_frame() {
        let frame = |w: usize, tag: u8| capture::Frame {
            bgra: vec![tag; w * 2 * 4],
            width: w,
            height: 2,
        };
        // 没有更新的帧：手上这帧必须被保留（旧实现在这一支直接丢弃）。
        match pace_next_frame(None, frame(4, 1)) {
            Paced::Keep(f) => assert_eq!(f.bgra[0], 1, "必须保留已取出的帧"),
            Paced::Replace { .. } => panic!("没有新帧时不得丢弃手上这一帧"),
        }
        // 有更新的帧：换成新帧，旧帧 buffer 交回池（不泄漏、不误用旧内容）。
        match pace_next_frame(Some(frame(4, 9)), frame(4, 1)) {
            Paced::Keep(_) => panic!("有更新帧时应追最新"),
            Paced::Replace { dropped, keep } => {
                assert_eq!(keep.bgra[0], 9, "编码的是更新的那一帧");
                assert_eq!(dropped[0], 1, "旧帧 buffer 归还池");
            }
        }
    }

    #[test]
    fn test_maybe_rescale_degrades_on_overbudget() {
        // MYS-886: 分辨率阶梯已禁用 (SCALES = [1.0])。超预算时 maybe_rescale
        // **不再降分辨率** —— 码率交给 AV1/VP9 CBR 在固定分辨率下控制。
        let cfg = DesktopConfig::default();
        let mut enc = encoder::new_encoder("h264", 1920, 1080, cfg.max_bps, cfg.fps, cfg.quality, false).unwrap();
        let (w0, h0) = (1920usize, 1080usize);
        let mut scale_idx = 0usize;
        let (mut enc_w, mut enc_h) = (w0, h0);
        let mut mp4_cfg = Some(mp4::Mp4Config {
            width: 1920,
            height: 1080,
            fps: cfg.fps,
            sample: mp4::VisualSample::H264 { sps: vec![1], pps: vec![1] },
        });
        let mut seq = 5u32;
        let mut byte_win: VecDeque<u32> = (0..48).map(|_| (budget(cfg.fps) * 1.5) as u32).collect();
        let mut since_change = 30u32;
        let mut frame_idx = 40u64;
        maybe_rescale(
            &cfg, &mut enc, &mut scale_idx, &mut enc_w, &mut enc_h, w0, h0,
            &mut mp4_cfg, &mut seq, &mut byte_win, &mut since_change, &mut frame_idx, 1.5, 0,
        );
        assert_eq!(scale_idx, 0, "resolution ladder disabled — no degrade");
        assert_eq!(enc_w, 1920, "stays at native resolution");
        assert_eq!(enc_h, 1080, "stays at native resolution");
        assert!(mp4_cfg.is_some(), "mux config untouched");
    }

    #[test]
    fn test_maybe_rescale_restores_on_lightly_budgeted_content() {
        let cfg = DesktopConfig::default();
        let mut enc = encoder::new_encoder("h264", 1440, 810, cfg.max_bps, cfg.fps, cfg.quality, false).unwrap();
        let (w0, h0) = (1920usize, 1080usize);
        let mut scale_idx = 1usize;
        let (mut enc_w, mut enc_h) = (1440usize, 810usize);
        let mut mp4_cfg: Option<mp4::Mp4Config> = None;
        let mut seq = 3u32;
        let mut byte_win: VecDeque<u32> = (0..48).map(|_| (budget(cfg.fps) * 0.3) as u32).collect();
        let mut since_change = 30u32;
        let mut frame_idx = 7u64;
        maybe_rescale(
            &cfg, &mut enc, &mut scale_idx, &mut enc_w, &mut enc_h, w0, h0,
            &mut mp4_cfg, &mut seq, &mut byte_win, &mut since_change, &mut frame_idx, 0.3, 0,
        );
        assert_eq!(scale_idx, 0, "under-budget content must restore to full resolution");
        assert_eq!(enc_w, 1920);
        assert_eq!(enc_h, 1080);
    }

    #[test]
    fn test_tune_once_prefers_resolution_before_stride() {
        // 新策略: 超预算先降分辨率(模糊不掉帧), 分辨率到底才降帧率。
        let cfg = DesktopConfig::default();
        let mut enc = encoder::new_encoder("h264", 1920, 1080, cfg.max_bps, cfg.fps, cfg.quality, false).unwrap();
        let (w0, h0) = (1920usize, 1080usize);
        let mut stride_idx = 0usize;
        let mut scale_idx = 0usize;
        let (mut enc_w, mut enc_h) = (w0, h0);
        let mut mp4_cfg: Option<mp4::Mp4Config> = None;
        let mut seq = 1u32;
        let mut byte_win: VecDeque<u32> = (0..48).map(|_| (budget(cfg.fps) * 1.5) as u32).collect();
        let mut since_change = 30u32;
        let mut frame_idx = 1u64;
        tune_once(
            &cfg, &mut enc, &mut stride_idx, &mut scale_idx, &mut enc_w, &mut enc_h,
            w0, h0, &mut mp4_cfg, &mut seq, &mut byte_win, &mut since_change,
            &mut frame_idx, 1.5,
        );
        assert_eq!(scale_idx, 0, "resolution ladder disabled — resolution unchanged");
        assert_eq!(stride_idx, 0, "no frame-rate degradation either");
        assert_eq!(enc_w, w0, "must stay at native resolution under over-budget");
        assert_eq!(enc_h, h0, "must stay at native resolution under over-budget");
        assert_eq!(since_change, 30, "cooldown untouched (no change happened)");

        // 分辨率已到顶仍超预算 → 降帧率
        let mut byte_win2: VecDeque<u32> = (0..48).map(|_| (budget(cfg.fps) * 1.5) as u32).collect();
        let mut since_change2 = 30u32;
        let mut enc2 = encoder::new_encoder("h264", 480, 270, cfg.max_bps, cfg.fps, cfg.quality, false).unwrap();
        let mut stride2 = 0usize;
        let mut scale2 = SCALES.len() - 1;
        let (mut ew2, mut eh2) = (480usize, 270usize);
        tune_once(
            &cfg, &mut enc2, &mut stride2, &mut scale2, &mut ew2, &mut eh2,
            w0, h0, &mut mp4_cfg, &mut seq, &mut byte_win2, &mut since_change2,
            &mut frame_idx, 1.5,
        );
        assert_eq!(scale2, SCALES.len() - 1, "resolution stays at minimum");
        assert_eq!(stride2, 0, "stride never degrades (no frame rate loss)");
    }

    #[test]
    fn test_tune_once_restores_slowly() {
        let cfg = DesktopConfig::default();
        let mut enc = encoder::new_encoder("h264", 1440, 810, cfg.max_bps, cfg.fps, cfg.quality, false).unwrap();
        let (w0, h0) = (1920usize, 1080usize);
        let mut stride_idx = 2usize;
        let mut scale_idx = 1usize; // 分辨率与帧率都降过
        let (mut enc_w, mut enc_h) = (1440usize, 810usize);
        let mut mp4_cfg: Option<mp4::Mp4Config> = None;
        let mut seq = 1u32;
        let mut byte_win: VecDeque<u32> = (0..48).map(|_| (budget(cfg.fps) * 0.3) as u32).collect();
        let mut since_change = 30u32;
        let mut frame_idx = 1u64;
        // 稳定低字节: 先恢复分辨率, stride 保持
        tune_once(
            &cfg, &mut enc, &mut stride_idx, &mut scale_idx, &mut enc_w, &mut enc_h,
            w0, h0, &mut mp4_cfg, &mut seq, &mut byte_win, &mut since_change,
            &mut frame_idx, 0.3,
        );
        assert_eq!(scale_idx, 0, "resolution restores first");
        assert_eq!(stride_idx, 2, "stride unchanged until resolution is back");
        // 分辨率已恢复, 再恢复 stride
        let mut since_change2 = 30u32;
        tune_once(
            &cfg, &mut enc, &mut stride_idx, &mut scale_idx, &mut enc_w, &mut enc_h,
            w0, h0, &mut mp4_cfg, &mut seq, &mut byte_win, &mut since_change2,
            &mut frame_idx, 0.3,
        );
        assert_eq!(stride_idx, 1, "stride restores after resolution");
        assert!((enc.fps() - cfg.fps / 2.0).abs() < 1e-9, "encoder fps = {:.1}", enc.fps());
    }

    #[test]
    fn test_maybe_rescale_respects_cooldown_and_bounds() {
        let cfg = DesktopConfig::default();
        let mut enc = encoder::new_encoder("h264", 1920, 1080, cfg.max_bps, cfg.fps, cfg.quality, false).unwrap();
        let (w0, h0) = (1920usize, 1080usize);
        let mut scale_idx = 0usize;
        let (mut enc_w, mut enc_h) = (w0, h0);
        let mut mp4_cfg: Option<mp4::Mp4Config> = None;
        let mut seq = 1u32;
        let mut byte_win: VecDeque<u32> = (0..48).map(|_| (budget(cfg.fps) * 1.5) as u32).collect();
        let mut since_change = 5u32; // 冷却期内不允许变化
        let mut frame_idx = 3u64;
        maybe_rescale(
            &cfg, &mut enc, &mut scale_idx, &mut enc_w, &mut enc_h, w0, h0,
            &mut mp4_cfg, &mut seq, &mut byte_win, &mut since_change, &mut frame_idx, 1.5, 0,
        );
        assert_eq!(scale_idx, 0, "cooldown must block change");
        // 已经是最小档: 极端超预算也不能再降
        let mut enc2 = encoder::new_encoder("h264", 480, 270, cfg.max_bps, cfg.fps, cfg.quality, false).unwrap();
        let mut scale_idx = SCALES.len() - 1;
        let (mut ew, mut eh) = (480usize, 270usize);
        let mut byte_win2: VecDeque<u32> = (0..48).map(|_| (budget(cfg.fps) * 1.5) as u32).collect();
        let mut since_change2 = 30u32;
        let mut frame_idx2 = 0u64;
        maybe_rescale(
            &cfg, &mut enc2, &mut scale_idx, &mut ew, &mut eh, w0, h0,
            &mut mp4_cfg, &mut seq, &mut byte_win2, &mut since_change2, &mut frame_idx2, 1.5, 0,
        );
        assert_eq!(scale_idx, SCALES.len() - 1, "must stay at the minimum scale");
    }

    #[test]
    fn test_capabilities_when_disabled() {
        let mut cfg = DesktopConfig::default();
        cfg.capture = "none".to_string();
        let dm = DesktopManager::new(cfg);
        let caps = dm.capabilities_json();
        assert_eq!(caps["available"], false);
        assert_eq!(caps["running"], false);
    }

    #[test]
    fn test_capabilities_when_enabled() {
        let dm = DesktopManager::new(DesktopConfig::default());
        let caps = dm.capabilities_json();
        assert_eq!(caps["available"], true);
        assert!(caps["codecs"].as_array().unwrap().contains(&serde_json::json!("h264")));
        assert!(caps["codecs"].as_array().unwrap().contains(&serde_json::json!("av1")));
    }

    /// 阶段2 LAN 直连：capabilities_json 的 `lan_addrs` 默认 []，注入后含
    /// "ip:port"，浏览器据此同网段探测直连。
    #[test]
    fn test_capabilities_lan_addrs_from_config() {
        let dm = DesktopManager::new(DesktopConfig::default());
        let caps = dm.capabilities_json();
        assert_eq!(
            caps["lan_addrs"].as_array().map(|a| a.len()).unwrap_or(1),
            0,
            "未注入 lan_addr 时 lan_addrs 应为 []"
        );

        let mut cfg = DesktopConfig::default();
        cfg.lan_addr = Some("192.168.1.5:43210".to_string());
        let dm = DesktopManager::new(cfg);
        let caps = dm.capabilities_json();
        let addrs = caps["lan_addrs"].as_array().unwrap();
        assert_eq!(addrs.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>(), vec!["192.168.1.5:43210"]);
    }

    #[test]
    fn test_supports_codec_known() {
        let cfg = DesktopConfig::default();
        assert!(cfg.supports_codec("h264"));
        assert!(cfg.supports_codec("av1"));
        assert!(!cfg.supports_codec("vp9"));
        assert!(!cfg.supports_codec("vp8"));
        assert!(!cfg.supports_codec("hevc"));
    }

    #[test]
    fn test_drop_stops_running_loop() {
        // Dropping the manager (session teardown / reconnect) must clear the
        // running flag so any spawned loop exits and no new captures start.
        let dm = DesktopManager::new(DesktopConfig::default());
        let running = dm.running.clone();
        running.store(true, Ordering::SeqCst);
        assert!(running.load(Ordering::SeqCst));
        drop(dm);
        assert!(!running.load(Ordering::SeqCst), "drop must clear running");
    }

    #[test]
    fn test_drop_after_start_on_disabled_capture_is_safe() {
        let mut cfg = DesktopConfig::default();
        cfg.capture = "none".to_string();
        let dm = DesktopManager::new(cfg);
        let post: PostFn = Arc::new(|_| {});
        // 在真实编码环境中，start 会 spawn 循环；disabled 路径不 spawn——
        // 确保两种情况下的 drop 都不 panic。
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async { dm.start(post).await; });
        drop(dm);
    }

    #[tokio::test]
    async fn test_start_with_disabled_capture_posts_error() {
        let mut cfg = DesktopConfig::default();
        cfg.capture = "none".to_string();
        let dm = DesktopManager::new(cfg);
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        dm.start(post).await;
        let list = posted.lock().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["type"], "desktop:started");
        assert!(list[0]["payload"]["error"].as_str().is_some());
    }

    /// 高熵源：逼真“复杂桌面”场景（旧实现在 800kbps 下几乎全部跳帧）。
    struct NoiseSource {
        w: usize,
        h: usize,
        t: usize,
    }

    impl capture::FrameSource for NoiseSource {
        fn next_frame(&mut self) -> Result<capture::Frame, String> {
            let w = self.w;
            let h = self.h;
            let mut bgra = vec![0u8; w * h * 4];
            for i in 0..w * h {
                let v = ((i * 31 + self.t * 37) % 251) as u8;
                bgra[i * 4] = v;
                bgra[i * 4 + 1] = v;
                bgra[i * 4 + 2] = v;
                bgra[i * 4 + 3] = 255;
            }
            self.t += 1;
            Ok(capture::Frame { bgra, width: w, height: h })
        }
        fn resolution(&self) -> (usize, usize) {
            (self.w, self.h)
        }
    }

    /// 真实桌面模式：大面积静态 + 小块移动区域（时钟/滚动/窗口动画）。
    struct ModerateSource {
        w: usize,
        h: usize,
        t: usize,
    }

    impl capture::FrameSource for ModerateSource {
        fn next_frame(&mut self) -> Result<capture::Frame, String> {
            let w = self.w;
            let h = self.h;
            let t = self.t;
            let mut bgra = vec![0u8; w * h * 4];
            for row in 0..h {
                for col in 0..w {
                    let i = (row * w + col) * 4;
                    let (mut r, mut g, mut b) = (110i32, 110i32, 110i32);
                    if row < h / 18 {
                        (r, g, b) = (200, 200, 200);
                    }
                    if col < w / 6 {
                        (r, g, b) = (150, 150, 150);
                    }
                    bgra[i] = b as u8;
                    bgra[i + 1] = g as u8;
                    bgra[i + 2] = r as u8;
                    bgra[i + 3] = 255;
                }
            }
            let bs = 90usize;
            let ox = ((t * 7) % (w + bs)) as isize - (bs as isize / 2);
            let oy = ((t * 3) % (h + bs)) as isize - (bs as isize / 2);
            for dy in 0..bs {
                for dx in 0..bs {
                    let px = ox + dx as isize;
                    let py = oy + dy as isize;
                    if (0..w as isize).contains(&px) && (0..h as isize).contains(&py) {
                        let i = (py as usize * w + px as usize) * 4;
                        let v = 60 + ((dx + dy + t) % 40) as u8;
                        bgra[i] = v;
                        bgra[i + 1] = v;
                        bgra[i + 2] = v;
                        bgra[i + 3] = 255;
                    }
                }
            }
            self.t += 1;
            Ok(capture::Frame { bgra, width: w, height: h })
        }
        fn resolution(&self) -> (usize, usize) {
            (self.w, self.h)
        }
    }

    /// 完全静止源：所有帧完全一致（模拟"桌面无人操作"），用于验证静止
    /// 桌面关键帧节奏被拉长（MYS-886 需求7-1：4.5s 一 IDR，而非旧 500ms）。
    struct StaticSource {
        w: usize,
        h: usize,
    }

    impl capture::FrameSource for StaticSource {
        fn next_frame(&mut self) -> Result<capture::Frame, String> {
            let w = self.w;
            let h = self.h;
            let mut bgra = vec![0u8; w * h * 4];
            for row in 0..h {
                for col in 0..w {
                    let i = (row * w + col) * 4;
                    let v = (130u8).wrapping_add(((row / 4 + col / 4) % 16) as u8);
                    bgra[i] = v;
                    bgra[i + 1] = v;
                    bgra[i + 2] = v;
                    bgra[i + 3] = 255;
                }
            }
            Ok(capture::Frame { bgra, width: w, height: h })
        }
        fn resolution(&self) -> (usize, usize) {
            (self.w, self.h)
        }
    }

    /// 每拍的同步工作超过帧间隔时，上行消费者仍必须逐帧获得执行机会。
    /// 用 post 中的固定同步耗时模拟慢编码，避免依赖宿主 CPU 负载。
    #[tokio::test(flavor = "current_thread")]
    async fn pipeline_slow_frames_do_not_starve_uplink() {
        struct ChangingSource(u8);
        impl capture::FrameSource for ChangingSource {
            fn next_frame(&mut self) -> Result<capture::Frame, String> {
                self.0 = self.0.wrapping_add(31);
                Ok(capture::Frame { width: 160, height: 90, bgra: vec![self.0; 160 * 90 * 4] })
            }
            fn resolution(&self) -> (usize, usize) { (160, 90) }
        }
        let cfg = DesktopConfig { fps: 60.0, codec: codec_for_test(), ..DesktopConfig::default() };
        let running = Arc::new(AtomicBool::new(true));
        let produced = Arc::new(AtomicU64::new(0));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let stop = running.clone();
        let count = produced.clone();
        let post: PostFn = Arc::new(move |v| {
            if v["type"] != "desktop:video" || v["payload"]["kind"] != "frag" { return; }
            let n = count.fetch_add(1, Ordering::SeqCst) + 1;
            tx.send(n).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            if n >= 8 { stop.store(false, Ordering::SeqCst); }
        });
        let mut shared = test_shared(post, cfg.max_bps);
        shared.fps_ctl.store(60, Ordering::SeqCst);
        shared.codec_target = Arc::new(std::sync::RwLock::new(cfg.codec.clone()));
        let observed = produced.clone();
        let consumer = tokio::spawn(async move {
            let mut backlog = 0;
            while let Some(n) = rx.recv().await {
                backlog = backlog.max(observed.load(Ordering::SeqCst) - n + 1);
            }
            backlog
        });
        let producer = tokio::spawn(run_desktop_pipeline(
            cfg, running, shared,
            Box::new(ChangingSource(0)), "test".into(),
        ));
        producer.await.unwrap();
        assert_eq!(produced.load(Ordering::SeqCst), 8);
        let backlog = consumer.await.unwrap();
        assert!(backlog <= 2, "uplink stalled while {backlog} frames accumulated");
    }

    /// 始终失败的捕获源：模拟 XWayland 下 root GetImage 抛 BadMatch。
    struct FailingSource;

    impl capture::FrameSource for FailingSource {
        fn next_frame(&mut self) -> Result<capture::Frame, String> {
            Err("get_image reply: X11 error Match".to_string())
        }
        fn resolution(&self) -> (usize, usize) {
            (1920, 1080)
        }
    }

    /// 连续捕获失败（≥MAX_CAPTURE_ERRORS 次）必须终止循环并回传 desktop:error，
    /// 而不是无限重试刷屏 + 浏览器永久黑屏。
    #[test]
    fn pipeline_failing_source_posts_error_and_stops() {
        let mut cfg = DesktopConfig::default();
        cfg.fps = 60.0; // 加速 MAX_CAPTURE_ERRORS 次失败收敛（150 帧 ≈ 2.5s）
        let running = Arc::new(AtomicBool::new(true));
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        let src: Box<dyn capture::FrameSource> = Box::new(FailingSource);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let bw = cfg.max_bps;
            let handle = tokio::spawn(run_desktop_pipeline(
                cfg,
                running,
                test_shared(post, bw),
                src,
                "test".to_string(),
            ));
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), handle)
                .await
                .expect("pipeline must terminate on its own");
        });
        let list = posted.lock().unwrap();
        let errs: Vec<_> = list
            .iter()
            .filter(|v| v["type"] == "desktop:error")
            .collect();
        assert!(!errs.is_empty(), "must post desktop:error, got: {list:?}");
        assert!(errs[0]["payload"]["error"].as_str().is_some());
        // 终止循环后仍需广播 stopped
        assert!(
            list.iter().any(|v| v["type"] == "desktop:stopped"),
            "must also broadcast desktop:stopped after giving up"
        );
    }

    /// 修复回归：真实桌面模式（中等动态）在 200-800kbps 下必须持续出帧，
    /// 不能出现旧实现那种静默跳帧黑屏。手动验证用（真实编码耗时）。
    #[test]
    #[ignore]
    fn pipeline_moderate_1080p_steady_frames() {
        let mut cfg = DesktopConfig::default();
        cfg.fps = 15.0;
        let running = Arc::new(AtomicBool::new(true));
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        let r2 = running.clone();
        let src: Box<dyn capture::FrameSource> = Box::new(ModerateSource {
            w: 1920,
            h: 1080,
            t: 0,
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let bw = cfg.max_bps;
            let handle = tokio::spawn(run_desktop_pipeline(cfg, r2, test_shared(post, bw), src, "test".to_string()));
            tokio::time::sleep(std::time::Duration::from_secs(4)).await;
            running.store(false, Ordering::SeqCst);
            let _ = handle.await;
        });
        let list = posted.lock().unwrap();
        let frags: Vec<_> = list
            .iter()
            .filter(|v| v["type"] == "desktop:video" && v["payload"]["kind"] == "frag")
            .collect();
        let keys: Vec<_> = frags.iter().filter(|v| v["payload"]["key"] == true).collect();
        eprintln!("pipeline moderate 1080p: frags={} keys={}", frags.len(), keys.len());
        assert!(
            frags.len() >= 30,
            "moderate desktop must keep producing frames (got {})",
            frags.len()
        );
        assert!(!keys.is_empty(), "must produce key frames for viewers to join");
    }

    /// 需求7-1 回归：静止桌面关键帧节奏必须被拉长（4.5s 一个 IDR，而非旧
    /// 500ms 心跳）。静止 8s 应只有首帧 + ~2 个心跳 IDR（≤4），旧实现会
    /// 产出 ~16 个。静止 P 帧近 0 字节，关键帧是唯一带宽开销——拉长间隔
    /// 是"不降画质省带宽"的核心。
    #[test]
    fn pipeline_static_desktop_spaces_out_keyframes() {
        let mut cfg = DesktopConfig::default();
        cfg.fps = 15.0; // 8s = 120 tick
        let running = Arc::new(AtomicBool::new(true));
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        let r2 = running.clone();
        let src: Box<dyn capture::FrameSource> = Box::new(StaticSource { w: 320, h: 180 });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let bw = cfg.max_bps;
            let handle = tokio::spawn(run_desktop_pipeline(cfg, r2, test_shared(post, bw), src, "test".to_string()));
            tokio::time::sleep(std::time::Duration::from_secs(8)).await;
            running.store(false, Ordering::SeqCst);
            let _ = handle.await;
        });
        let list = posted.lock().unwrap();
        let keys: Vec<_> = list
            .iter()
            .filter(|v| v["type"] == "desktop:video" && v["payload"]["kind"] == "frag" && v["payload"]["key"] == true)
            .collect();
        eprintln!("pipeline static: keys={} (expect ≤4 spaced by 4.5s)", keys.len());
        assert!(
            keys.len() >= 1 && keys.len() <= 4,
            "static desktop must space out keyframes, got {} (old 500ms heartbeat would be ~16)",
            keys.len()
        );
        // R5#41 帧头字段显式化：frag 必须带消息级 seq（递增帧号）与 flags。
        let f0 = keys[0];
        assert!(
            f0["payload"]["seq"].is_u64() || f0["payload"]["seq"].is_number(),
            "frag must carry message-level seq, got {f0:?}"
        );
        assert_eq!(f0["payload"]["flags"], "key", "keyframe frag flags must be 'key'");
    }

    /// 最坏情况回归：纯噪声内容即便无法流畅编码，也必须持续产出关键帧
    /// （viewer 可加入并看到画面），而不是永久黑屏。
    #[test]
    #[ignore]
    fn pipeline_noise_still_emits_idr() {
        let mut cfg = DesktopConfig::default();
        cfg.fps = 15.0;
        let running = Arc::new(AtomicBool::new(true));
        let posted: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let p2 = posted.clone();
        let post: PostFn = Arc::new(move |v| p2.lock().unwrap().push(v));
        let r2 = running.clone();
        let src: Box<dyn capture::FrameSource> = Box::new(NoiseSource {
            w: 1920,
            h: 1080,
            t: 0,
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let bw = cfg.max_bps;
            let handle = tokio::spawn(run_desktop_pipeline(cfg, r2, test_shared(post, bw), src, "test".to_string()));
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            running.store(false, Ordering::SeqCst);
            let _ = handle.await;
        });
        let list = posted.lock().unwrap();
        let frags: Vec<_> = list
            .iter()
            .filter(|v| v["type"] == "desktop:video" && v["payload"]["kind"] == "frag")
            .collect();
        let keys: Vec<_> = frags.iter().filter(|v| v["payload"]["key"] == true).collect();
        eprintln!("pipeline noise 1080p: frags={} keys={}", frags.len(), keys.len());
        assert!(
            keys.len() >= 2,
            "noise desktop must keep emitting key frames (got {})",
            keys.len()
        );
    }

    /// 回归测试（MYS-3622 PR #92 审校）：`execute_input_batch` / `clipboard_set_sync` /
    /// `clipboard_get_result` 必须在 `current_thread` tokio runtime 下也能安全执行
    /// （释放 `MutexGuard` 后走 `spawn_blocking`，不得因 `block_in_place` panic）。
    #[tokio::test(flavor = "current_thread")]
    async fn mcp_input_and_clipboard_sync_do_not_panic_on_current_thread_runtime() {
        let mgr = DesktopManager::new(DesktopConfig::default());
        let _ = mgr
            .execute_input_batch(Vec::new(), Duration::from_secs(2))
            .await;
        let _ = mgr.clipboard_set_sync("probe".to_string()).await;
        let _ = mgr.clipboard_get_result().await;
    }
}

