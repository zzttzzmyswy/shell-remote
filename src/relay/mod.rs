#![allow(unused_imports)]

pub mod admin;
pub mod artifact_store;
pub mod auth;
pub mod bandwidth;
pub mod desktop;
pub mod file_transfer;
pub mod mcp;
pub mod recorder;
pub mod session;
pub mod tcp_tunnel;
pub mod web_map;
pub mod web_proxy;
pub mod ws;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, RwLock};

#[allow(dead_code)]
use crate::relay::session::SessionRegistry;

/// Capacity for the per-session (relay→agent) and per-browser (relay→browser)
/// SSE channels. Bounded so a slow/stuck consumer can't grow the queue without
/// limit and exhaust relay memory; senders use `try_send` and drop on overflow
/// (see `crate::relay::ws::deliver`). 256 × a ≤341KB file chunk ≈ 87MB worst
/// case for one stuck session — bounded, and isolated from other sessions.
pub const SSE_CHANNEL_CAPACITY: usize = 256;

/// Re-export of [`file_transfer::BULK_CHANNEL_CAPACITY`] so callers can use
/// `crate::relay::BULK_CHANNEL_CAPACITY` (canonical home: `file_transfer`).
pub use crate::relay::file_transfer::BULK_CHANNEL_CAPACITY;

#[allow(dead_code)]
pub struct ChannelMap {
    pub agent: Option<mpsc::Sender<String>>,
    pub agent_bulk: Option<mpsc::Sender<String>>,
    /// `user_id → sse_sid`（浏览器事件流）。
    pub browser_sessions: HashMap<String, String>,
    /// `user_id → (sse_sid, 建立该流所用的 token)`。token 用于凭证变更
    /// （revoke / regenerate / 降权）时精确断开受影响的浏览器流——没有它
    /// 只能踢掉整个会话的所有浏览器，或干脆不断开（旧行为：吊销后流仍在
    /// 收数据）。
    pub browser_tokens: HashMap<String, (String, String)>,
}

#[allow(dead_code)]
impl ChannelMap {
    pub fn new() -> Self {
        Self {
            agent: None,
            agent_bulk: None,
            browser_sessions: HashMap::new(),
            browser_tokens: HashMap::new(),
        }
    }
}

#[allow(dead_code)]
pub struct SharedState {
    pub sessions: SessionRegistry,
    pub agent_broadcast: RwLock<HashMap<String, ChannelMap>>,
    /// 注册生命周期互斥（MYS-2806 review 1/2）。
    ///
    /// 「一次注册」是**跨多个 await 的事务**：驱逐旧会话 → 清旧会话状态
    /// （多个 await）→ 写入新会话的 capabilities/device/last_activity/通道
    /// 映射。这些步骤分属不同的表，没有一把锁能覆盖全部；细分锁只能保证
    /// 单张表自身不撕裂，挡不住两个注册交错执行。
    ///
    /// 反例（review 实测）：A 注册完成驱逐、释放细锁后停在清理里的某个
    /// await；B 注册重新占用了同一个 sid 并写完自己的 last_activity/缓冲/
    /// 升级状态；A 继续执行，把这些**属于新 incarnation** 的条目清掉。
    /// 只在每个 await 前重新检查一次存在性挡不住——检查与清除之间仍有窗口，
    /// 且检查通过时新会话可能还没开始写。
    ///
    /// 因此注册事务整体串行化：只有**整个注册（含驱逐清理）**做完，才允许
    /// 下一个注册开始。这把锁只被注册路径持有，是低竞争路径（注册频率远低于
    /// 数据面），不会影响终端/文件/桌面转发。
    ///
    /// 加锁顺序：register_tx → (sessions / agent_broadcast / pending_mcp / …)。
    /// 反向没有任何调用点在持有上述细锁时会取 register_tx。
    pub register_tx: tokio::sync::Mutex<()>,
    pub pending_mcp: RwLock<HashMap<String, (String, oneshot::Sender<String>)>>,
    pub download_streams: RwLock<HashMap<String, crate::relay::file_transfer::DownloadSink>>,
    pub last_activity: RwLock<HashMap<String, Instant>>,
    /// Directory served at `/download/<filename>` (optional offline binary
    /// distribution; the install scripts try this relay before GitHub).
    ///
    /// MYS-2425：`--download-dir` 与 `--agent-upgrade-dir` 已合并为**同一个**
    /// [`artifact_store::ArtifactStore`]；两个 HTTP 入口共享这批字节，但保留各自
    /// 的权限边界（公开安装 / rw Token 升级）。字段名保持 `download_dir` 只是为了
    /// 少改调用点，语义见 [`Self::artifact_store`]。
    pub download_dir: Option<std::path::PathBuf>,
    /// Server access password (`--auth`). Wrapped in a RwLock so the admin
    /// panel can rotate it live; reads on the hot auth path take a read lock.
    pub server_auth: RwLock<String>,
    pub agent_event_buffers: RwLock<HashMap<String, EventBuffer>>,
    pub rate_limiter: RwLock<RateLimiter>,
    /// Per-IP `agent:register` 限流上限（次/分钟）。默认 120 —— 同一出口 IP
    /// 下多台 agent 同时注册/断线重连不至于被 429 拒掉（曾因 10/min 的
    /// 过紧默认让正常部署注册失败）。防 DoS 的最低保护仍保留。
    pub registration_rate_limit_per_min: std::sync::atomic::AtomicUsize,
    /// `--strict-agent-auth`：开启后拒绝所有未携带 `X-SR-Agent-Token` 的
    /// agent 上行（`/agent/events`、`/agent/ws/send`、`/agent/send`）。默认
    /// 关闭以兼容存量旧版 agent，升级完成后可开启。
    pub strict_agent_auth: std::sync::atomic::AtomicBool,
    pub max_upload_size: u64,
    pub sse_sessions: RwLock<HashMap<String, mpsc::Sender<String>>>,
    /// Admin panel config. `admin_path` is `None` when `--admin-path` is
    /// unset, in which case no admin routes are registered.
    pub admin_path: Option<String>,
    pub admin_user: String,
    pub admin_pass: String,
    /// Admin login session tokens -> expiry Instant.
    pub admin_sessions: RwLock<HashMap<String, Instant>>,
    /// Relay process start time, for the admin uptime display.
    pub started_at: Instant,
    /// asciinema cast recorder. `None` when `--record-dir` is unset, in which
    /// case recording is fully disabled and the capture guards are no-ops.
    pub recorder: Option<Arc<recorder::Recorder>>,
    /// Bounded audit trail of browser/MCP access events (bastion-style
    /// "who accessed which session, when, with what permission").
    pub conn_log: RwLock<std::collections::VecDeque<ConnLogEntry>>,
    /// Desktop video fan-out per session (lazily created on first
    /// `desktop:video` message).
    pub desktop_streams: RwLock<HashMap<String, crate::relay::desktop::DesktopStream>>,
    /// 每会话最近一次桌面运行状态（R5#12）：`desktop:started` → true、
    /// `desktop:stopped` → false。浏览器 SSE 建立/重建时 relay 据此立即补发
    /// `desktop:state` 快照，UI 无需依赖仍在事件缓冲中的历史事件即可恢复视图。
    pub desktop_states: RwLock<HashMap<String, bool>>,
    /// 每会话最近一次 `desktop:congested` 回传时刻（R5#16 回传拥塞信号限频
    /// 用）：relay→浏览器 fan-out 丢旧保新发生时向 agent 回传拥塞信号，
    /// ≥5s / 次避免高频消息。keyed by session id。
    pub last_congest_notify: RwLock<HashMap<String, std::time::Instant>>,
    /// 每会话最近一次 KPI 异常告警时刻（批次5 告警雏形）：active 且 fps<10
    /// （动态内容异常降帧，用户铁律动态不降帧）→ 告警日志，≥30s / 次避免
    /// 刷屏。keyed by session id。
    pub last_kpi_alert: RwLock<HashMap<String, std::time::Instant>>,
    /// 桌面流协议统计（R5#43 二进制直转观察 + #41 seq 丢帧检测）：每会话
    /// `(base64 编码字节, 解码后字节, 上次帧 seq, 检测到丢帧数)`——量化 JSON
    /// 协议膨胀（base64 ≈33%）供 binary 化 ROI 决策；消息级 seq 跳变检测
    /// agent→relay 段丢帧（与浏览器段 moof seqn 互补）。
    pub desktop_proto: RwLock<HashMap<String, (u64, u64, u64, u64)>>,
    /// Last `agent:upgrade_progress` payload per session (drives the admin
    /// device panel's upgrade status cell). Keyed by session id.
    pub agent_upgrades: RwLock<HashMap<String, serde_json::Value>>,
    /// Directory holding staged agent upgrade artifacts
    /// (`shell-remote-<arch>[.exe]`, plus an optional `shell-remote-<arch>.version`
    /// companion). `None` when `--agent-upgrade-dir` is unset (upgrades off).
    ///
    /// MYS-2425：默认与 [`Self::download_dir`] 指向同一目录。显式配置成两个
    /// 不同路径属于配置错误，`start` 会拒绝启动——一份制品库，两种读取入口。
    pub upgrade_dir: RwLock<Option<std::path::PathBuf>>,
    /// 统一制品库（MYS-2425）。`None` 表示未配置制品目录（`/download` 与
    /// agent 自升级都不可用）。与 `download_dir` / `upgrade_dir` 同源，方便
    /// 各 handler 直接用带校验的定位/枚举能力。
    pub artifact_store: Option<artifact_store::ArtifactStore>,
    /// 升级任务可用的外部 CDN 入口（`--upgrade-cdn`，缺省为
    /// [`artifact_store::DEFAULT_CDN_BASE_URLS`]）。这些域名同时构成
    /// `/agent/resolve` 的代解析白名单。
    pub upgrade_cdn_base_urls: Vec<String>,
    /// `--allow-custom-upgrade`：允许为没有官方 digest 来源的本地镜像生成升级
    /// 任务（标记 `source: custom`，只走 relay 镜像）。默认关闭。
    pub allow_custom_upgrade: bool,
    /// `--upgrade-variant`：当 agent 未声明 `variant:*` 能力时，按此形态选制品。
    /// `None` 表示按 CLI 处理（保守默认，见 `admin::variant_for_device`）。
    pub upgrade_variant_override: Option<artifact_store::Variant>,
    /// 官方 release 清单抓取的边界参数（测试注入本地 mock 地址）。
    pub manifest_fetch: artifact_store::ManifestFetchConfig,
    /// 每个版本最近一次取清单的结果，用于在 admin 概览里解释"为什么不能升级"。
    /// key 为版本串，value 为 `{"ok":bool,"detail":str,"cached":bool}`。
    pub manifest_status: RwLock<HashMap<String, serde_json::Value>>,
    /// `/agent/resolve` 的短期解析缓存：`host → (addresses, expires_at_unix)`。
    /// 带 TTL 上限与负缓存，且只对白名单主机生效。
    pub resolve_cache: RwLock<HashMap<String, ResolveCacheEntry>>,
    /// Agent 心跳 KPI 历史（R5 丙111/140：admin KPI 曲线数据源）。每 session
    /// 一个定长 VecDeque（agent 心跳 15s × [`KPI_HISTORY_CAP`] = 30min 窗口），
    /// 由 `route_agent_message` 拦截 `ping` 消息时采样心跳 payload 的 `kpi`
    /// 字段。容量到顶丢弃最旧（FIFO）。
    pub kpi_history: RwLock<HashMap<String, std::collections::VecDeque<AgentKpiSample>>>,
    /// relay 整体带宽限制（MYS-2287）：上下行两个令牌桶 + 实时吞吐统计 +
    /// settings 持久化。进程级单例，与 session 无关；`Arc` 让各接入点直接持有。
    pub bandwidth: Arc<bandwidth::BandwidthLimiter>,
    /// 网页流式代理状态（MYS-2383 阶段2）：ticket 表 + 在途请求表。与
    /// `download_streams` 同构但**完全独立**——网页流量不得混进终端/MCP
    /// 通道，因此不共享 sink、不共享清理路径。
    pub web_proxy: Arc<web_proxy::WebProxyStore>,
    /// 纯 TCP 管道表（MYS-2383 阶段6）：`web_map` 的 HTTP 反代与 WebSocket 透传
    /// 都建在它之上。与 `web_proxy` 完全独立：`tcp:*` 流量既不进广播，也不进
    /// v0.58 的网页 GET 通道。
    pub tcp_tunnels: Arc<tcp_tunnel::TunnelStore>,
    /// 同源网页映射表（MYS-2383 阶段6）：`/agent/web/m/<map_id>/…`。
    pub web_maps: Arc<web_map::MapStore>,
    /// 每映射的连接池与在途配额（与 `web_maps` 同生命周期）。
    pub web_map_runtimes: Arc<web_map::RuntimeStore>,
}

/// Agent 心跳采样的一帧桌面 KPI（`agent/mod.rs sender_loop` 心跳 payload 的
/// `kpi` 字段）。`at_unix_ms` 为 relay 收到心跳的墙钟时刻。
#[derive(Clone, Debug, serde::Serialize)]
pub struct AgentKpiSample {
    pub at_unix_ms: u64,
    pub running: bool,
    pub codec: String,
    pub fps: u32,
    pub quality_permille: u32,
    pub bitrate_kbps: u32,
    pub encode_ms: u32,
    /// 内容活跃（agent 心跳快照，R5#25）：admin KPI 可观测静止/活跃时间线。
    pub active: bool,
    /// relay→浏览器 fan-out 拥塞累计次数（agent 心跳快照，R5#16）：admin KPI
    /// 可观测传输段拥塞时间线。
    pub bp_count: u32,
    /// agent 进程 RSS（KB，`/proc/self/statm`）。admin KPI 可观测 agent 内存
    /// 画像时间线（R5#136-146 内存画像最小子集，长稳验收的 RSS 判据旁证）。
    pub rss_kb: u64,
    /// agent 进程累计 CPU 时间（ms，utime+stime）。两次采样差 = 区间 CPU
    /// 使用率——admin KPI 可见 agent 功耗画像（R5#136-146 功耗采样最小子集）。
    pub cpu_ms: u64,
    /// agent CPU/主板温度（℃，hwmon 传感器；无传感器 0）。功耗硬采样最小
    /// 子集——admin KPI 可观测 agent 温度趋势（过热告警的基础数据）。
    pub cpu_temp: f64,
}

/// KPI 历史窗口长度：agent 心跳 15s × 120 = 30min。
pub const KPI_HISTORY_CAP: usize = 120;

// ── /agent/resolve（代解析）──────────────────────────────────────────

/// `/agent/resolve` 结果缓存上限（条数）。
pub const RESOLVE_CACHE_CAP: usize = 512;
/// `/agent/resolve` 返回的 IP 有效期上限（秒）。DNS 变更再快也不该被一次解析
/// 永久封死，因此 agent 侧必须遵守 `expires_at`。
pub const RESOLVE_TTL_SECS: u64 = 300;
/// 解析失败（无地址）的负缓存时长（秒）——避免把 CDN 短暂故障变成持续风暴。
pub const RESOLVE_NEGATIVE_TTL_SECS: u64 = 15;
/// 单次 `getaddrinfo` 的超时。
pub const RESOLVE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// 单主机返回的最大地址数（IPv4+IPv6）。
pub const RESOLVE_MAX_ADDRESSES: usize = 8;

/// `/agent/resolve` 的一条缓存。
#[derive(Debug, Clone)]
pub struct ResolveCacheEntry {
    pub addresses: Vec<String>,
    pub expires_at_unix: u64,
}

/// 缺省 CDN 入口列表（可在 `--upgrade-cdn` 覆盖）。
pub fn default_cdn_base_urls() -> Vec<String> {
    artifact_store::DEFAULT_CDN_BASE_URLS
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// 把 `--upgrade-cdn` 的原始字符串规范化成 base URL 列表，并校验形态。
///
/// 每项可以是裸 origin（`https://github.com`），也可以是带路径前缀的镜像
/// （`https://gh-proxy.com/https://github.com`）。gh-proxy 一类镜像要求把**完整
/// 的官方 URL** 接在镜像 origin 之后，只写 origin 会 404（MYS-2425 现场根因）。
/// 完整下载 URL 一律是 `base.trim_end_matches('/') + official_path`，见
/// [`artifact_store::join_cdn`]。
///
/// 任一条目不合法即报错——一个坏条目会让所有 agent 静默下载失败，宁可在启动时
/// 失败。校验规则与 agent 侧同一份实现：[`artifact_store::normalize_cdn_base`]。
pub fn normalize_cdn_base_urls(raw: &[String]) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    for item in raw {
        // 容忍用户写的收尾空白与结尾斜杠（`https://cdn.example/` 与不带斜杠等价）。
        let url = item.trim();
        if url.is_empty() {
            continue;
        }
        artifact_store::normalize_cdn_base(url)
            .map_err(|e| anyhow::anyhow!("--upgrade-cdn {url:?}: {e}"))?;
        out.push(url.trim_end_matches('/').to_string());
    }
    if out.is_empty() {
        anyhow::bail!("--upgrade-cdn: at least one CDN entry is required");
    }
    Ok(out)
}

/// [`artifact_store::cdn_host`] 的转发（relay 内外一贯的调用名）。
pub fn cdn_host(base_url: &str) -> Option<String> {
    artifact_store::cdn_host(base_url)
}

/// `/agent/resolve` 的白名单：升级任务可用 CDN 的主机名，外加官方下载 origin
/// 以及官方 release 资产的跳转目标主机。
///
/// 令牌大小写不敏感比较。**不包含**任意其它主机——这个接口不能成为内网 DNS
/// 代理。`host` 参数只接受裸主机名（无端口/路径/空白），杜绝 `host:port` 走私
/// 与非 HTTP 用途的解析请求。
///
/// 官方资产主机（`release-assets.githubusercontent.com` 等）必须放行：官方
/// `github.com/.../releases/download/...` 会 302 到那里，DNS 被污染的网络里
/// agent 连跳转目标都解析不出来。它们只提供 GitHub 官方 release 资产，且字节
/// 由任务里的 SHA-256 钉死，不构成可下载内容的扩张。
pub fn is_resolvable_host(host: &str, cdn_base_urls: &[String]) -> bool {
    // 不 trim：空白本身就该被判为非法主机名（`host=" gh-proxy.com"` 不是
    // `gh-proxy.com` 的别名，静默修剪只会让"看起来通过"的输入混进白名单）。
    let h = host.to_ascii_lowercase();
    if h.is_empty()
        || h.len() > 253
        || !h
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        || h.starts_with('.')
        || h.ends_with('.')
        || h.contains("..")
    {
        return false;
    }
    let official = cdn_host(artifact_store::OFFICIAL_DOWNLOAD_BASE).unwrap_or_default();
    let mut allowed: Vec<String> = cdn_base_urls.iter().filter_map(|u| cdn_host(u)).collect();
    if !official.is_empty() {
        allowed.push(official);
    }
    for host in artifact_store::OFFICIAL_ASSET_REDIRECT_HOSTS {
        allowed.push((*host).to_string());
    }
    allowed.iter().any(|a| a == &h)
}

/// 一次 `/agent/resolve` 的响应体（同时也是 agent 侧要遵守的契约）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ResolveResponse {
    pub host: String,
    pub addresses: Vec<String>,
    /// Unix 秒。agent 必须在此之后重新解析，不能长期缓存。
    pub expires_at: u64,
    /// 命中 relay 缓存时为 true（agent 可用于诊断，不影响正确性）。
    pub cached: bool,
}

/// One entry in the access audit trail. `conn` is the session id, `prefix` is
/// the first 8 chars of the token (never the full secret), `permission` is
/// rw/ro, `at` is epoch seconds, `kind` is "connect" / "disconnect".
#[derive(Debug, Clone, serde::Serialize)]
pub struct ConnLogEntry {
    pub session: String,
    pub prefix: String,
    pub permission: String,
    pub at: u64,
    pub kind: &'static str,
}

/// Max entries kept in the audit trail (oldest evicted).
const CONN_LOG_CAP: usize = 500;

pub struct RateLimiter {
    attempts: HashMap<String, Vec<Instant>>,
    prune_at: usize,
}

const RATE_LIMIT_PRUNE_MIN: usize = 10_000;

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            attempts: HashMap::new(),
            prune_at: RATE_LIMIT_PRUNE_MIN,
        }
    }

    /// Returns true if the request should be allowed (not rate limited)
    pub fn check(&mut self, key: &str, max_per_window: usize, window: Duration) -> bool {
        let now = Instant::now();
        let cutoff = now - window;
        // Keys are client-influenced (X-Forwarded-For, session id): drop
        // expired ones once the map grows so it cannot grow without bound.
        // The threshold doubles after each prune so a flood of live keys
        // costs amortized O(1), not an O(n) sweep on every call.
        if self.attempts.len() > self.prune_at {
            self.attempts.retain(|_, v| v.last().is_some_and(|t| *t > cutoff));
            self.prune_at = (self.attempts.len() * 2).max(RATE_LIMIT_PRUNE_MIN);
        }
        let entry = self.attempts.entry(key.to_string()).or_default();
        entry.retain(|t| *t > cutoff);
        if entry.len() >= max_per_window {
            return false;
        }
        entry.push(now);
        true
    }
}

const MAX_EVENT_BUFFER: usize = 1000;

/// Hard cap on the total bytes held in one session's EventBuffer. The count
/// cap (MAX_EVENT_BUFFER) bounds the number of replay entries; this bounds
/// their combined size so a few large messages (or a sustained log flood)
/// can't blow up relay memory and starve every other session. Oldest entries
/// are evicted once either cap is exceeded.
const MAX_EVENT_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Hard cap on the total number of concurrent sessions a relay will accept.
/// Guards against unauthenticated `agent:register` flooding the registry and
/// event buffers with unlimited sessions.
pub const MAX_SESSIONS: usize = 1000;

#[derive(Clone)]
pub struct EventBuffer {
    next_id: u64,
    events: VecDeque<(u64, String)>,
    total_bytes: usize,
}

impl EventBuffer {
    pub fn new() -> Self {
        Self {
            next_id: 0,
            events: VecDeque::new(),
            total_bytes: 0,
        }
    }

    pub fn push(&mut self, msg: String) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let len = msg.len();
        self.total_bytes += len;
        self.events.push_back((id, msg));
        // Evict oldest while either cap is exceeded. Evicting on bytes also
        // drops the count, so the byte cap is the effective bound for large
        // messages; the count cap handles many tiny ones.
        while self.total_bytes > MAX_EVENT_BUFFER_BYTES && self.events.len() > 1
            || self.events.len() > MAX_EVENT_BUFFER
        {
            if let Some((_, m)) = self.events.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(m.len());
            } else {
                break;
            }
        }
        id
    }

    pub fn replay_from(&self, last_id: u64) -> Vec<(u64, String)> {
        self.events
            .iter()
            .filter(|(id, _)| *id > last_id)
            .cloned()
            .collect()
    }
}

impl SharedState {
    pub fn new(
        server_auth: String,
        max_upload_size: u64,
        admin_path: Option<String>,
        admin_user: String,
        admin_pass: String,
        recorder: Option<Arc<recorder::Recorder>>,
    ) -> Self {
        Self {
            sessions: SessionRegistry::new(),
            register_tx: tokio::sync::Mutex::new(()),
            agent_broadcast: RwLock::new(HashMap::new()),
            pending_mcp: RwLock::new(HashMap::new()),
            download_streams: RwLock::new(HashMap::new()),
            download_dir: None,
            last_activity: RwLock::new(HashMap::new()),
            server_auth: RwLock::new(server_auth),
            agent_event_buffers: RwLock::new(HashMap::new()),
            rate_limiter: RwLock::new(RateLimiter::new()),
            registration_rate_limit_per_min: std::sync::atomic::AtomicUsize::new(120),
            strict_agent_auth: std::sync::atomic::AtomicBool::new(false),
            max_upload_size,
            sse_sessions: RwLock::new(HashMap::new()),
            admin_path,
            admin_user,
            admin_pass,
            admin_sessions: RwLock::new(HashMap::new()),
            started_at: Instant::now(),
            recorder,
            conn_log: RwLock::new(std::collections::VecDeque::new()),
            desktop_streams: RwLock::new(HashMap::new()),
            desktop_states: RwLock::new(HashMap::new()),
            last_congest_notify: RwLock::new(HashMap::new()),
            last_kpi_alert: RwLock::new(HashMap::new()),
            desktop_proto: RwLock::new(HashMap::new()),
            agent_upgrades: RwLock::new(HashMap::new()),
            upgrade_dir: RwLock::new(None),
            artifact_store: None,
            upgrade_cdn_base_urls: default_cdn_base_urls(),
            allow_custom_upgrade: false,
            upgrade_variant_override: None,
            manifest_fetch: artifact_store::ManifestFetchConfig::default(),
            manifest_status: RwLock::new(HashMap::new()),
            resolve_cache: RwLock::new(HashMap::new()),
            kpi_history: RwLock::new(HashMap::new()),
            bandwidth: Arc::new(bandwidth::BandwidthLimiter::new()),
            web_proxy: Arc::new(web_proxy::WebProxyStore::new()),
            tcp_tunnels: Arc::new(tcp_tunnel::TunnelStore::new()),
            web_maps: Arc::new(web_map::MapStore::new()),
            web_map_runtimes: Arc::new(web_map::RuntimeStore::default()),
        }
    }

    /// 设置每 IP 的 `agent:register` 限流（次/分钟）。CLI `--registration-rate-limit`
    /// 落在 startup 时调用；测试可借此设小值验证 429 路径。
    pub fn set_registration_rate_limit(&self, per_min: usize) {
        self.registration_rate_limit_per_min
            .store(per_min, std::sync::atomic::Ordering::Relaxed);
    }

    /// 开关 `--strict-agent-auth`（启动时由 CLI 写入；测试可直接调用）。
    pub fn set_strict_agent_auth(&self, strict: bool) {
        self.strict_agent_auth
            .store(strict, std::sync::atomic::Ordering::Relaxed);
    }

    /// Append an access-audit entry (bounded). Non-blocking; used on the
    /// browser connect/disconnect and MCP tool-call hot paths.
    pub async fn log_conn(&self, session: &str, prefix: &str, permission: &str, kind: &'static str) {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut q = self.conn_log.write().await;
        if q.len() >= CONN_LOG_CAP {
            q.pop_front();
        }
        q.push_back(ConnLogEntry {
            session: session.to_string(),
            prefix: prefix.to_string(),
            permission: permission.to_string(),
            at,
            kind,
        });
    }

    pub async fn buffer_agent_event(&self, session_id: &str, msg: &str) -> u64 {
        self.agent_event_buffers
            .write()
            .await
            .entry(session_id.to_string())
            .or_insert_with(EventBuffer::new)
            .push(msg.to_string())
    }
}

/// Recheck a candidate after waiting for registration or another cleanup.
async fn reap_idle_session(state: &SharedState, sid: &str, now: Instant) -> bool {
    let _register_guard = state.register_tx.lock().await;
    if !state.sessions.is_temporary(sid).await {
        return false;
    }
    let still_idle = state.last_activity.read().await.get(sid).is_some_and(|last| {
        now.saturating_duration_since(*last) > Duration::from_secs(1800)
    });
    if !still_idle {
        return false;
    }
    tracing::info!("Idle timeout: removing session {}", sid);
    state.pending_mcp.write().await.retain(|_, (owner, _)| owner != sid);
    state.sessions.remove(sid).await;
    state.agent_broadcast.write().await.remove(sid);
    remove_session_state(state, sid).await;
    if let Some(rec) = &state.recorder {
        rec.close(sid);
    }
    true
}

/// 统一清理某个 sid 在**所有** per-session map 中的条目。
///
/// 会话消失（空闲回收 / admin kick / 注册驱逐旧会话）时必须走这里：单个
/// 位置各清一部分，漏掉的那张表就会随会话数单调增长（曾出现
/// `kpi_history`、`desktop_proto` 等永久残留）。`sessions`、`agent_broadcast`
/// 和 `pending_mcp` 由调用方按各自语义处理（它们不是纯 per-session 表），
/// 这里只清按 sid 索引的遥测/状态缓存。
pub async fn remove_session_state(state: &SharedState, sid: &str) {
    state.kpi_history.write().await.remove(sid);
    state.desktop_proto.write().await.remove(sid);
    state.desktop_states.write().await.remove(sid);
    state.last_congest_notify.write().await.remove(sid);
    state.last_kpi_alert.write().await.remove(sid);
    state.agent_upgrades.write().await.remove(sid);
    state.desktop_streams.write().await.remove(sid);
    state.last_activity.write().await.remove(sid);
    state.agent_event_buffers.write().await.remove(sid);
    // 网页代理（MYS-2383）：撤销该会话的全部 ticket 并取消在途网页请求。
    // agent 已经不在（kick / 空闲回收 / 注册驱逐），这里只摘 sink，不发 cancel。
    state.web_proxy.revoke_session_tickets(sid).await;
    state.web_proxy.cancel_session(sid).await;
    // 网页映射 v2（MYS-2383 阶段6）：撤销该会话的全部映射、掐掉全部管道。
    // 映射被撤销后即使有浏览器还拿着 map_id，反代也会先撞 404。
    let revoked = state.web_maps.revoke_session(sid);
    if !revoked.is_empty() {
        state
            .web_map_runtimes
            .forget_many(revoked.iter().map(|s| s.as_str()));
        // 有意不打印 map_id：它就是访问凭据。
        tracing::info!(session = %sid, count = revoked.len(), "web map: mappings revoked");
    }
    let tunnels = state.tcp_tunnels.close_session(sid);
    if tunnels > 0 {
        tracing::info!(session = %sid, tunnels, "tcp tunnel: session connections closed");
    }
}

use axum::body::Body;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use tokio_stream::StreamExt;

async fn static_handler(uri: Uri, headers: axum::http::HeaderMap) -> Response<Body> {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };

    let content = crate::web::WebAssets::get(path);
    let (resolved, data) = if content.is_some() {
        (path.to_string(), content)
    } else {
        let html = format!("{}.html", path);
        let c = crate::web::WebAssets::get(&html);
        (if c.is_some() { html } else { path.to_string() }, c)
    };

    let Some(content) = data else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("Not Found"))
            .unwrap();
    };
    let body = content.data.into_owned();
    let mime = mime_guess::from_path(&resolved).first_or_octet_stream();
    // 前端资源随版本演进（WebCodecs 播放器、指标面板等），但 URL 不变。
    // 无缓存头时浏览器按启发式缓存 JS，用户拿到旧版 desktop.js → 永远走
    // MSE 回退路径、旧追帧逻辑（MYS-886 实测踩坑："Chrome 最新版仍显示
    // MSE"）。ETag=内容哈希 + no-cache：每次带验证器协商，未变走 304，
    // 变了立刻拿新版本。
    let mut etag_hash: u64 = 1469598103934665603; // FNV-1a offset basis
    for b in &body {
        etag_hash ^= *b as u64;
        etag_hash = etag_hash.wrapping_mul(1099511628211);
    }
    let etag = format!("\"{:016x}\"", etag_hash);
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains(&etag))
        .unwrap_or(false)
    {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .body(Body::empty())
            .unwrap();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime.as_ref())
        .header(header::ETAG, etag.clone())
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(body))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, Request};
    use std::sync::Arc;

    #[tokio::test]
    async fn test_idle_reaper_preserves_refreshed_temporary_session() {
        let state = SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None);
        let registered = state.sessions.register(None, "rw", Some("reap01".into())).await.unwrap();
        let scan_time = Instant::now();
        state.last_activity.write().await.insert("reap01".into(), scan_time - Duration::from_secs(1900));
        // The scan picked this sid, but the cached-token reconnect completed first.
        state.sessions.register_existing(registered.tokens, Some("reap01".into())).await.unwrap();
        state.last_activity.write().await.insert("reap01".into(), Instant::now());
        assert!(state.sessions.is_temporary("reap01").await);
        assert!(!reap_idle_session(&state, "reap01", scan_time).await,
            "a stale idle candidate must not delete a freshly reconnected temporary session");
        assert!(state.sessions.get("reap01").await.is_some());
    }

    #[tokio::test]
    async fn test_idle_reaper_removes_only_expired_temporary_sessions() {
        let state = SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None);
        let now = Instant::now();
        state.sessions.register(None, "rw", Some("reap02".into())).await.unwrap();
        state.sessions.register(Some("fixed-key".into()), "rw", Some("reap03".into())).await.unwrap();
        for sid in ["reap02", "reap03"] {
            state.last_activity.write().await.insert(sid.into(), now - Duration::from_secs(1900));
        }
        assert!(reap_idle_session(&state, "reap02", now).await);
        assert!(state.sessions.get("reap02").await.is_none());
        assert!(!state.last_activity.read().await.contains_key("reap02"));
        assert!(!reap_idle_session(&state, "reap03", now).await);
        assert!(state.sessions.get("reap03").await.is_some());
    }

    #[test]
    fn test_rate_limiter_namespaced_keys_do_not_interfere() {
        // MYS-886 抖动回归守护：register/events/mcp/file_transfer 各用带
        // 前缀的 key（reg:/ev:/mcp:/ft:），同 IP 下 register 的高频消耗
        // 不得挤爆 events 的 30/min 配额。此测试验证不同 key 互不影响。
        let mut rl = RateLimiter::new();
        let window = Duration::from_secs(60);
        // 同一底层 IP，两个命名空间各自计满自己的 max
        for _ in 0..120 {
            assert!(rl.check("reg:1.2.3.4", 120, window), "reg 前 120 次应放行");
        }
        assert!(!rl.check("reg:1.2.3.4", 120, window), "reg 第 121 次应被拒");
        // events 命名空间独立计数，不受 reg 消耗影响
        for _ in 0..30 {
            assert!(rl.check("ev:1.2.3.4", 30, window), "ev 前 30 次应放行");
        }
        assert!(!rl.check("ev:1.2.3.4", 30, window), "ev 第 31 次应被拒");
    }

    #[tokio::test]
    async fn test_static_handler_root_serves_index() {
        let uri = "/".parse::<Uri>().unwrap();
        let resp = static_handler(uri, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert!(body.len() > 0);
        assert!(std::str::from_utf8(&body).unwrap().contains("shell-remote"));
    }

    #[tokio::test]
    async fn test_static_handler_session_without_extension() {
        let uri = "/session".parse::<Uri>().unwrap();
        let resp = static_handler(uri, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            content_type.starts_with("text/html"),
            "Expected text/html, got {}",
            content_type
        );
    }

    #[tokio::test]
    async fn test_static_handler_session_js() {
        let uri = "/session.js".parse::<Uri>().unwrap();
        let resp = static_handler(uri, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_static_handler_css() {
        let uri = "/style.css".parse::<Uri>().unwrap();
        let resp = static_handler(uri, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_static_handler_webview_js() {
        // MYS-2383-C：会话页「网页」视图脚本必须能经静态路由取到（显式路由
        // + fallback 两条路径都覆盖），否则页面会静默地没有 WebView。
        let uri = "/webview.js".parse::<Uri>().unwrap();
        let resp = static_handler(uri, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains("javascript")),
            "webview.js 必须以 JS MIME 返回"
        );
    }

    #[tokio::test]
    async fn test_static_handler_sr_web_sw_js() {
        // MYS-2383-G：Service Worker 与注入脚本同样必须可取到，且必须是
        // `application/javascript`——SW 的 MIME 不对时浏览器直接拒绝注册
        // （`Service-Worker-Allowed`/MIME 校验），页面会静默回退到静态模式。
        for name in ["/sr-web-sw.js", "/sr-web-shim.js"] {
            let uri = name.parse::<Uri>().unwrap();
            let resp = static_handler(uri, HeaderMap::new()).await;
            assert_eq!(resp.status(), StatusCode::OK, "{name} 必须可访问");
            let ctype = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(
                ctype.contains("javascript"),
                "{name} 必须以 JS MIME 返回，实际 {ctype}"
            );
        }
    }

    #[tokio::test]
    async fn test_static_handler_not_found() {
        let uri = "/nonexistent".parse::<Uri>().unwrap();
        let resp = static_handler(uri, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// 前端资源必须带 ETag + no-cache（MYS-886）：无缓存控制头时浏览器
    /// 启发式缓存旧 JS，用户拿到旧播放器（永远走 MSE 回退、旧追帧逻辑）。
    /// 未变资源带 If-None-Match 走 304。
    #[tokio::test]
    async fn test_static_handler_cache_headers_and_304() {
        let uri = "/desktop.js".parse::<Uri>().unwrap();
        let resp = static_handler(uri.clone(), HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        let etag = resp.headers().get(header::ETAG).unwrap().clone();
        let mut cond = HeaderMap::new();
        cond.insert(header::IF_NONE_MATCH, etag);
        let resp304 = static_handler(uri, cond).await;
        assert_eq!(resp304.status(), StatusCode::NOT_MODIFIED);
        // 内容变了（不同文件）→ 同一 ETag 不命中, 重新 200。
        let uri2 = "/desktop-mse.js".parse::<Uri>().unwrap();
        let mut cond2 = HeaderMap::new();
        cond2.insert(
            header::IF_NONE_MATCH,
            "\"0000000000000000\"".parse().unwrap(),
        );
        let resp2 = static_handler(uri2, cond2).await;
        assert_eq!(resp2.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_all_web_assets_accessible() {
        let assets = [
            "index.html",
            "session.html",
            "style.css",
            // MYS-2288：设计令牌与共享 UI 组件（rust-embed 按目录打包，新增
            // 文件自动包含；这里列出以便打包回归被单测捕获）。
            "theme.css",
            "ui.css",
            "ui.js",
            "term.js",
            "files.js",
            "desktop.js",
            "desktop-mse.js",
            "session.js",
            // MYS-2383-C：会话页「网页」视图（重写器 + WebView 控制器）。
            "webview.js",
            // MYS-2383-G：网页映射 v2 的 Service Worker 与注入脚本。
            "sr-web-sw.js",
            "sr-web-shim.js",
            "install.sh",
        ];
        for name in assets {
            let content = crate::web::WebAssets::get(name);
            assert!(content.is_some(), "Asset not found: {}", name);
        }
    }

    #[tokio::test]
    async fn test_static_handler_session_html_direct() {
        let uri = "/session.html".parse::<Uri>().unwrap();
        let resp = static_handler(uri, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_relay_router_builds_without_error() {
        use axum::routing::get;
        use axum::Router;
        use tower_http::cors::{Any, CorsLayer};

        let state = Arc::new(SharedState::new("test".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None));
        let cors = CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(Any)
            .allow_headers(Any);

        let app: Router = Router::new()
            .route("/agent/session/sse", get(super::ws::browser_sse_handler))
            .route(
                "/agent/session/send",
                axum::routing::post(super::ws::browser_send_handler),
            )
            .route("/mcp/sse", get(super::mcp::sse_handler))
            .route(
                "/mcp/messages",
                axum::routing::post(super::mcp::messages_handler),
            )
            .route("/", get(static_handler))
            .route("/session", get(static_handler))
            .route("/style.css", get(static_handler))
            .route("/sse.js", get(static_handler))
            .route("/term.js", get(static_handler))
            .route("/files.js", get(static_handler))
            .route("/session.js", get(static_handler))
            // MYS-2383-C：会话页「网页」视图（WebView 控制器 + 重写器）。
            .route("/webview.js", get(static_handler))
            // MYS-2383-G：网页映射 v2 的 SW 与注入脚本（scope `/`）。
            .route("/sr-web-sw.js", get(static_handler))
            .route("/sr-web-shim.js", get(static_handler))
            .route("/agent/install", get(install_script_handler))
            .route("/agent/install.ps1", get(install_script_ps1_handler))
            .fallback(get(static_handler))
            .layer(cors)
            .with_state(state);

        let _ = app;
    }

    #[tokio::test]
    async fn test_upload_handler_requires_server_password() {
        // Valid session token but no/wrong server password → 401 before any
        // upload work; correct password gets past the gate (then 404 path).
        let state = Arc::new(SharedState::new(
            "srv-pw".to_string(), 100 * 1024 * 1024, None, String::new(), String::new(), None,
        ));
        let reg = state.sessions.register(Some("up-key".into()), "both", None).await;
        let _ = reg;
        let mut params = HashMap::new();
        params.insert("path".to_string(), "/tmp/x".to_string());
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("authorization", "Bearer up-key".parse().unwrap());
        let r = upload_handler(State(state.clone()), headers.clone(), Query(params.clone()), axum::body::Body::empty()).await;
        assert_eq!(r.unwrap_err(), StatusCode::UNAUTHORIZED, "no server password");
        headers.insert("x-auth", "nope".parse().unwrap());
        let r = upload_handler(State(state.clone()), headers.clone(), Query(params.clone()), axum::body::Body::empty()).await;
        assert_eq!(r.unwrap_err(), StatusCode::UNAUTHORIZED, "wrong server password");
        headers.insert("x-auth", "srv-pw".parse().unwrap());
        let r = upload_handler(State(state), headers, Query(params), axum::body::Body::empty()).await;
        assert_ne!(r.err(), Some(StatusCode::UNAUTHORIZED), "correct password passes the gate");
    }

    #[tokio::test]
    async fn test_upload_handler_unauthorized_no_token() {
        let state = Arc::new(SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None));
        let headers = HeaderMap::new();
        let params = HashMap::new();
        let body = Body::from("test content");
        let result = upload_handler(State(state), headers, Query(params), body).await;
        assert_eq!(result, Err(StatusCode::UNAUTHORIZED));
    }

    #[tokio::test]
    async fn test_upload_handler_readonly_token_forbidden() {
        let state = Arc::new(SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None));
        let r = state.sessions.register(None, "ro", None).await.unwrap();
        let _sid = r.session_id;
        let tokens = r.tokens;
        let token = &tokens[0].0;
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", token).parse().unwrap(),
        );
        let mut params = HashMap::new();
        params.insert("path".to_string(), "/tmp/test".to_string());
        let body = Body::from("test content");
        let result = upload_handler(State(state), headers, Query(params), body).await;
        assert_eq!(result, Err(StatusCode::FORBIDDEN));
    }

    #[tokio::test]
    async fn test_install_script_handler_returns_script() {
        let state = Arc::new(SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("host", "example.com:3000".parse().unwrap());
        let resp = install_script_handler(State(state), headers)
            .await
            .into_response();
        assert_eq!(resp.status(), 200);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("RELAY_URL=\"http://example.com:3000\""));
        assert!(text.contains("agent --relay-url"));
        assert!(text.contains("#!/bin/sh"));
    }

    #[tokio::test]
    async fn test_install_script_handler_https_forwarded() {
        let state = Arc::new(SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("host", "example.com".parse().unwrap());
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        let resp = install_script_handler(State(state), headers)
            .await
            .into_response();
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("RELAY_URL=\"https://example.com\""));
    }

    #[tokio::test]
    async fn test_install_script_handler_default_host() {
        let state = Arc::new(SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None));
        let headers = axum::http::HeaderMap::new();
        let resp = install_script_handler(State(state), headers)
            .await
            .into_response();
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("RELAY_URL=\"http://localhost\""));
    }

    #[tokio::test]
    async fn test_install_script_ps1_handler_returns_script() {
        let state = Arc::new(SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("host", "example.com:3000".parse().unwrap());
        let resp = install_script_ps1_handler(State(state), headers)
            .await
            .into_response();
        assert_eq!(resp.status(), 200);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("$RELAY_URL = \"http://example.com:3000\""));
        assert!(text.contains("agent --relay-url"));
        assert!(text.contains("HttpWebRequest"));
        assert!(text.contains("--download-only"));
    }

    #[tokio::test]
    async fn test_install_scripts_prefer_github_over_cdn_over_relay() {
        // MYS-2553: 下载源顺序必须是 GitHub 直连 → CDN 镜像 → relay 自身 /download。
        // 大陆网络里 relay 未必配了 --download-dir，而 GitHub 直连通了就是最快的，
        // 所以 relay 退到最后一档。
        let state = Arc::new(SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("host", "relay.example".parse().unwrap());

        let body = install_script_handler(State(state.clone()), headers.clone())
            .await
            .into_response();
        let text = String::from_utf8(
            axum::body::to_bytes(body.into_body(), 1024 * 1024).await.unwrap().to_vec(),
        )
        .unwrap();
        // sh: `${RELAY_URL}` 是运行时变量（字面保留），以 "${RELAY_URL}/download"
        // 标记 relay 源；"URLS=" 已改名为 SOURCES，这里以 SOURCES= 取段。
        let u = text.find("SOURCES=").expect("sh SOURCES block");
        let seg = &text[u..];
        let gh = seg.find("GitHub|").expect("sh GitHub first source");
        let cdn = seg.find("CDN ").expect("sh CDN source");
        let relay = seg.find("${RELAY_URL}/download").expect("sh relay source");
        assert!(
            gh < cdn,
            "sh: GitHub direct must precede CDN mirrors:\n{seg}"
        );
        assert!(
            cdn < relay,
            "sh: CDN mirrors must precede relay download:\n{seg}"
        );

        let body2 = install_script_ps1_handler(State(state), headers)
            .await
            .into_response();
        let text2 = String::from_utf8(
            axum::body::to_bytes(body2.into_body(), 1024 * 1024).await.unwrap().to_vec(),
        )
        .unwrap();
        let u2 = text2.find("$URLS = @(").expect("ps1 $URLS block");
        let seg2 = &text2[u2..];
        let gh2 = seg2
            .find("Label = \"GitHub\"")
            .expect("ps1 GitHub first source");
        let cdn2 = seg2.find("Label = \"CDN ").expect("ps1 CDN source");
        let relay2 = seg2.find("$RELAY_URL/download/").expect("ps1 relay source");
        assert!(
            gh2 < cdn2,
            "ps1: GitHub direct must precede CDN mirrors:\n{seg2}"
        );
        assert!(
            cdn2 < relay2,
            "ps1: CDN mirrors must precede relay download:\n{seg2}"
        );
    }

    /// 构造一个配好统一制品库的 state（`--download-dir` / `--agent-upgrade-dir`
    /// 合并后的唯一入口）。
    fn state_with_artifacts(dir: std::path::PathBuf) -> Arc<SharedState> {
        let mut st = SharedState::new(
            "".into(),
            100 * 1024 * 1024,
            None,
            String::new(),
            String::new(),
            None,
        );
        st.download_dir = Some(dir.clone());
        st.artifact_store = Some(crate::relay::artifact_store::ArtifactStore::new(dir));
        Arc::new(st)
    }

    fn range_headers(range: Option<&str>) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        if let Some(r) = range {
            h.insert(axum::http::header::RANGE, r.parse().unwrap());
        }
        h
    }

    #[tokio::test]
    async fn test_download_handler_serves_and_protects() {
        let dir = std::env::temp_dir().join(format!("sr-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("shell-remote-x86_64"), b"\x7fELF-fake-bin").unwrap();
        std::fs::write(dir.join("shell-remote-x86_64.exe"), b"MZ-fake-exe").unwrap();

        let mk = || state_with_artifacts(dir.clone());

        // 正常下载
        let resp = download_handler(
            State(mk()),
            axum::extract::Path("shell-remote-x86_64".into()),
            axum::http::HeaderMap::new(),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), 200);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(&bytes[..], b"\x7fELF-fake-bin");

        // 路径穿越被拒
        let resp = download_handler(
            State(mk()),
            axum::extract::Path("../secret".into()),
            axum::http::HeaderMap::new(),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), 400);

        // 合法制品名但不存在
        let resp = download_handler(
            State(mk()),
            axum::extract::Path("shell-remote-riscv64".into()),
            axum::http::HeaderMap::new(),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), 404);

        // 非发布制品名 → 400（统一制品库只服务发布产物，不是任意文件读取口）
        let resp = download_handler(
            State(mk()),
            axum::extract::Path("nope.bin".into()),
            axum::http::HeaderMap::new(),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), 400);

        // 未配置制品库 → 404
        let state_no = Arc::new(SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None));
        let resp = download_handler(
            State(state_no),
            axum::extract::Path("shell-remote-x86_64".into()),
            axum::http::HeaderMap::new(),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), 404);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_download_handler_range_206_200_416() {
        let dir = std::env::temp_dir().join(format!("sr-dl-range-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let body: Vec<u8> = (0..=255u8).collect();
        std::fs::write(dir.join("shell-remote-aarch64"), &body).unwrap();
        let state = state_with_artifacts(dir.clone());

        // 无 Range → 200 + 全量长度 + Accept-Ranges
        let resp = download_handler(
            State(state.clone()),
            axum::extract::Path("shell-remote-aarch64".into()),
            range_headers(None),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()["accept-ranges"], "bytes");
        assert_eq!(resp.headers()["content-length"], "256");
        assert!(resp.headers().get("content-range").is_none());
        let got = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(got.len(), 256);

        // 区间 → 206 + 正确的 Content-Range / Content-Length + 正确字节
        let resp = download_handler(
            State(state.clone()),
            axum::extract::Path("shell-remote-aarch64".into()),
            range_headers(Some("bytes=10-19")),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), 206);
        assert_eq!(resp.headers()["content-range"], "bytes 10-19/256");
        assert_eq!(resp.headers()["content-length"], "10");
        let got = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(&got[..], &body[10..20]);

        // 开区间到末尾 → 206，Content-Range 截到 len-1
        let resp = download_handler(
            State(state.clone()),
            axum::extract::Path("shell-remote-aarch64".into()),
            range_headers(Some("bytes=250-")),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), 206);
        assert_eq!(resp.headers()["content-range"], "bytes 250-255/256");
        let got = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(&got[..], &body[250..=255]);

        // 后缀区间（断点续传常用）→ 206
        let resp = download_handler(
            State(state.clone()),
            axum::extract::Path("shell-remote-aarch64".into()),
            range_headers(Some("bytes=-4")),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), 206);
        assert_eq!(resp.headers()["content-range"], "bytes 252-255/256");
        let got = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(&got[..], &body[252..=255]);

        // 越界区间 → 416 + `bytes */len`
        let resp = download_handler(
            State(state.clone()),
            axum::extract::Path("shell-remote-aarch64".into()),
            range_headers(Some("bytes=999-")),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), 416);
        assert_eq!(resp.headers()["content-range"], "bytes */256");
        assert_eq!(resp.headers()["accept-ranges"], "bytes");

        // start > end → 416
        let resp = download_handler(
            State(state.clone()),
            axum::extract::Path("shell-remote-aarch64".into()),
            range_headers(Some("bytes=20-10")),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), 416);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_upgrade_blob_range_and_token_auth() {
        let dir = std::env::temp_dir().join(format!("sr-blob-range-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let body: Vec<u8> = (0..=99u8).collect();
        std::fs::write(dir.join("shell-remote-ui-x86_64"), &body).unwrap();
        let state = state_with_artifacts(dir.clone());
        *state.upgrade_dir.write().await = Some(dir.clone());

        let reg = state.sessions.register(None, "rw", None).await.unwrap();
        let rw_token = reg.tokens[0].0.clone();
        let mut auth = axum::http::HeaderMap::new();
        auth.insert("x-sr-token", rw_token.parse().unwrap());

        // rw Token + Range → 206
        let mut h = auth.clone();
        h.insert(axum::http::header::RANGE, "bytes=0-9".parse().unwrap());
        let resp = super::ws::upgrade_blob_handler(
            State(state.clone()),
            axum::extract::Path("shell-remote-ui-x86_64".into()),
            h,
        )
        .await;
        assert_eq!(resp.status(), 206);
        assert_eq!(resp.headers()["content-range"], "bytes 0-9/100");
        let got = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(&got[..], &body[0..10]);

        // rw Token 无 Range → 200
        let resp = super::ws::upgrade_blob_handler(
            State(state.clone()),
            axum::extract::Path("shell-remote-ui-x86_64".into()),
            auth.clone(),
        )
        .await;
        assert_eq!(resp.status(), 200);

        // 无 Token → 401
        let resp = super::ws::upgrade_blob_handler(
            State(state.clone()),
            axum::extract::Path("shell-remote-ui-x86_64".into()),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), 401);

        // ro Token → 403
        let ro = state.sessions.register(None, "ro", None).await.unwrap();
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-sr-token", ro.tokens[0].0.parse().unwrap());
        let resp = super::ws::upgrade_blob_handler(
            State(state.clone()),
            axum::extract::Path("shell-remote-ui-x86_64".into()),
            h,
        )
        .await;
        assert_eq!(resp.status(), 403);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_upload_handler_missing_path() {
        let state = Arc::new(SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None));
        let r = state.sessions.register(None, "rw", None).await.unwrap();
        let _sid = r.session_id;
        let tokens = r.tokens;
        let token = &tokens[0].0;
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", token).parse().unwrap(),
        );
        let params = HashMap::new();
        let body = Body::from("test content");
        let result = upload_handler(State(state), headers, Query(params), body).await;
        assert_eq!(result, Err(StatusCode::BAD_REQUEST));
    }

    #[tokio::test]
    async fn test_upload_handler_sends_base64_content_to_agent() {
        // The agent runs on a different host than the relay, so the relay must
        // ship uploaded bytes as base64 `content` (not a temp_path the agent
        // can't read). Verify the fs:upload message carries decodable content
        // and no temp_path.
        let state = Arc::new(SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None));
        let r = state.sessions.register(None, "rw", None).await.unwrap();
        let sid = r.session_id;
        let tokens = r.tokens;
        let token = &tokens[0].0;

        let (atx, mut arx) = mpsc::channel::<String>(crate::relay::SSE_CHANNEL_CAPACITY);
        let mut cm = ChannelMap::new();
        cm.agent = Some(atx);
        state.agent_broadcast.write().await.insert(sid.clone(), cm);

        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", token).parse().unwrap(),
        );
        let mut params = HashMap::new();
        params.insert("path".to_string(), "/tmp/uploaded.txt".to_string());
        let body = Body::from("hello world");
        let result = upload_handler(State(state.clone()), headers, Query(params), body).await;
        assert_eq!(result, Ok(StatusCode::OK));

        let msg = tokio::time::timeout(std::time::Duration::from_secs(2), arx.recv())
            .await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(v["type"], "fs:upload");
        assert_eq!(v["payload"]["final_path"], "/tmp/uploaded.txt");
        assert!(v["payload"].get("temp_path").is_none(), "must not send cross-machine temp_path");
        let content_b64 = v["payload"]["content"].as_str().unwrap();
        use base64::{engine::general_purpose::STANDARD as B64, Engine};
        let decoded = String::from_utf8(B64.decode(content_b64).unwrap()).unwrap();
        assert_eq!(decoded, "hello world");
    }

    #[tokio::test]
    async fn test_upload_handler_chunks_large_file() {
        // A body larger than one chunk (256 KiB) must arrive as multiple
        // ordered fs:upload chunks whose reassembled content matches, so no
        // single giant message is ever put on the relay→agent channel.
        let state = Arc::new(SharedState::new("".into(), 100 * 1024 * 1024, None, String::new(), String::new(), None));
        let r = state.sessions.register(None, "rw", None).await.unwrap();
        let sid = r.session_id;
        let tokens = r.tokens;
        let token = &tokens[0].0;

        let (atx, mut arx) = mpsc::channel::<String>(crate::relay::SSE_CHANNEL_CAPACITY);
        let mut cm = ChannelMap::new();
        cm.agent = Some(atx);
        state.agent_broadcast.write().await.insert(sid.clone(), cm);

        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {}", token).parse().unwrap());
        let mut params = HashMap::new();
        params.insert("path".to_string(), "/tmp/big.bin".to_string());

        // 300 KiB of patterned bytes (> 256 KiB chunk → 2 chunks).
        let original: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
        let body = Body::from(original.clone());
        let result = upload_handler(State(state.clone()), headers, Query(params), body).await;
        assert_eq!(result, Ok(StatusCode::OK));

        use base64::{engine::general_purpose::STANDARD as B64, Engine};
        let mut reassembled = Vec::new();
        let mut seen_total: u64 = 0;
        let mut last_index: i64 = -1;
        while let Ok(msg) = tokio::time::timeout(std::time::Duration::from_secs(10), arx.recv()).await {
            let msg = msg.unwrap();
            let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
            assert_eq!(v["type"], "fs:upload");
            let ci = v["payload"]["chunk_index"].as_u64().unwrap();
            let tc = v["payload"]["total_chunks"].as_u64().unwrap();
            seen_total = tc;
            assert_eq!(ci as i64, last_index + 1, "chunks must arrive in order");
            last_index = ci as i64;
            let chunk = B64.decode(v["payload"]["content"].as_str().unwrap()).unwrap();
            reassembled.extend_from_slice(&chunk);
            if ci + 1 == tc {
                break;
            }
        }
        assert_eq!(seen_total, 2);
        assert_eq!(reassembled, original);
    }

    // ── B3: upload temp-file guard + empty upload ───────────────────

    #[test]
    fn test_tmp_guard_removes_file_on_drop() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("upload-temp.bin");
        std::fs::write(&path, b"partial").unwrap();
        assert!(path.exists());
        {
            let _g = TmpGuard(path.clone());
            assert!(path.exists(), "guard must not delete before drop");
        }
        assert!(!path.exists(), "TmpGuard must remove the temp file on drop");
    }

    #[test]
    fn test_tmp_guard_drop_is_idempotent_when_missing() {
        // A path that never existed (or was already removed) must not panic —
        // Drop runs on error paths where the file may be gone already.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("never-created.bin");
        drop(TmpGuard(path.clone()));
        assert!(!path.exists());
    }

    /// Relay-side temp files whose name carries `tag`. The upload handler names
    /// them `<uuid>_<path with / → _>`, so a per-test tag in the destination
    /// path isolates this test from others sharing `/tmp/opencode/uploads`
    /// (tests run in parallel in one process).
    fn upload_temps_tagged(tag: &str) -> Vec<std::path::PathBuf> {
        std::fs::read_dir("/tmp/opencode/uploads")
            .map(|d| {
                d.flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.contains(tag))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn test_upload_empty_body_still_sends_one_chunk() {
        // A zero-length upload used to return 200 while emitting no `fs:upload`
        // at all, so the agent never created the file. It must send exactly one
        // empty chunk: index 0 of 1.
        let state = Arc::new(SharedState::new(
            "".into(),
            100 * 1024 * 1024,
            None,
            String::new(),
            String::new(),
            None,
        ));
        let r = state.sessions.register(None, "rw", None).await.unwrap();
        let sid = r.session_id;
        let token = r.tokens[0].0.clone();

        let (atx, mut arx) = mpsc::channel::<String>(crate::relay::SSE_CHANNEL_CAPACITY);
        let mut cm = ChannelMap::new();
        cm.agent = Some(atx);
        state.agent_broadcast.write().await.insert(sid.clone(), cm);

        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {}", token).parse().unwrap());
        let mut params = HashMap::new();
        params.insert("path".to_string(), "/tmp/mys2285empty/empty.txt".to_string());

        let result = upload_handler(
            State(state.clone()),
            headers,
            Query(params),
            Body::from(Vec::new()),
        )
        .await;
        assert_eq!(result, Ok(StatusCode::OK));

        let msg = tokio::time::timeout(std::time::Duration::from_secs(2), arx.recv())
            .await
            .expect("an empty upload must still emit one fs:upload")
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(v["type"], "fs:upload");
        assert_eq!(v["payload"]["final_path"], "/tmp/mys2285empty/empty.txt");
        assert_eq!(v["payload"]["chunk_index"], serde_json::json!(0));
        assert_eq!(v["payload"]["total_chunks"], serde_json::json!(1));
        assert_eq!(v["payload"]["content"], serde_json::json!(""));
        // Exactly one message — no trailing empty chunk.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(150), arx.recv())
                .await
                .is_err(),
            "empty upload must emit exactly one chunk"
        );
        assert!(
            upload_temps_tagged("mys2285empty").is_empty(),
            "empty upload must not leak a temp file"
        );
    }

    #[tokio::test]
    async fn test_upload_leaves_no_temp_file_behind() {
        // The temp file must be gone on the success path (and, via TmpGuard, on
        // every error path — see the capacity test below).
        let state = Arc::new(SharedState::new(
            "".into(),
            100 * 1024 * 1024,
            None,
            String::new(),
            String::new(),
            None,
        ));
        let r = state.sessions.register(None, "rw", None).await.unwrap();
        let sid = r.session_id;
        let token = r.tokens[0].0.clone();

        let (atx, mut arx) = mpsc::channel::<String>(crate::relay::SSE_CHANNEL_CAPACITY);
        let mut cm = ChannelMap::new();
        cm.agent = Some(atx);
        state.agent_broadcast.write().await.insert(sid.clone(), cm);

        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {}", token).parse().unwrap());
        let mut params = HashMap::new();
        params.insert(
            "path".to_string(),
            "/tmp/mys2285success/leftover-check.txt".to_string(),
        );
        let result = upload_handler(
            State(state.clone()),
            headers,
            Query(params),
            Body::from("payload bytes"),
        )
        .await;
        assert_eq!(result, Ok(StatusCode::OK));

        assert!(
            upload_temps_tagged("mys2285success").is_empty(),
            "success path must not leak a temp file"
        );
        let _ = arx.try_recv();
    }

    #[tokio::test]
    async fn test_upload_agent_unreachable_leaves_no_temp_file() {
        // The `None` agent branch returns 500; the guard, not an ad-hoc
        // remove_file, must have deleted the temp file.
        let state = Arc::new(SharedState::new(
            "".into(),
            100 * 1024 * 1024,
            None,
            String::new(),
            String::new(),
            None,
        ));
        let r = state.sessions.register(None, "rw", None).await.unwrap();
        let sid = r.session_id;
        let token = r.tokens[0].0.clone();
        state
            .agent_broadcast
            .write()
            .await
            .insert(sid, ChannelMap::new()); // no agent -> no sender

        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {}", token).parse().unwrap());
        let mut params = HashMap::new();
        params.insert("path".to_string(), "/tmp/mys2285noagent/no-agent.txt".to_string());
        let result = upload_handler(
            State(state.clone()),
            headers,
            Query(params),
            Body::from("some bytes"),
        )
        .await;
        assert_eq!(result, Err(StatusCode::INTERNAL_SERVER_ERROR));

        assert!(
            upload_temps_tagged("mys2285noagent").is_empty(),
            "agent-unreachable path must not leak a temp file"
        );
    }

    #[tokio::test]
    async fn test_upload_too_large_leaves_no_temp_file() {
        // PayloadTooLarge is an early `return Err` — the guard must cover it.
        let state = Arc::new(SharedState::new(
            "".into(),
            8, // 8-byte cap
            None,
            String::new(),
            String::new(),
            None,
        ));
        let r = state.sessions.register(None, "rw", None).await.unwrap();
        let sid = r.session_id;
        let token = r.tokens[0].0.clone();
        let (atx, _arx) = mpsc::channel::<String>(crate::relay::SSE_CHANNEL_CAPACITY);
        let mut cm = ChannelMap::new();
        cm.agent = Some(atx);
        state.agent_broadcast.write().await.insert(sid, cm);

        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {}", token).parse().unwrap());
        let mut params = HashMap::new();
        params.insert("path".to_string(), "/tmp/mys2285huge/huge.bin".to_string());
        let result = upload_handler(
            State(state.clone()),
            headers,
            Query(params),
            Body::from(vec![0u8; 64]),
        )
        .await;
        assert_eq!(result, Err(StatusCode::PAYLOAD_TOO_LARGE));

        assert!(
            upload_temps_tagged("mys2285huge").is_empty(),
            "payload-too-large path must not leak a temp file"
        );
    }

    // ── EventBuffer tests ───────────────────────────────────────────

    #[test]
    fn test_event_buffer_push_and_replay() {
        let mut buf = EventBuffer::new();
        let id1 = buf.push("msg1".into());
        let id2 = buf.push("msg2".into());
        let id3 = buf.push("msg3".into());
        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        assert_eq!(id3, 3);

        let replay = buf.replay_from(1);
        assert_eq!(replay.len(), 2);
        assert_eq!(replay[0].0, 2);
        assert_eq!(replay[1].0, 3);
    }

    #[test]
    fn test_event_buffer_replay_from_zero() {
        let mut buf = EventBuffer::new();
        buf.push("a".into());
        buf.push("b".into());
        let replay = buf.replay_from(0);
        assert_eq!(replay.len(), 2);
    }

    #[test]
    fn test_event_buffer_replay_none_found() {
        let mut buf = EventBuffer::new();
        buf.push("x".into());
        let replay = buf.replay_from(5);
        assert!(replay.is_empty());
    }

    #[test]
    fn test_event_buffer_max_capacity() {
        let mut buf = EventBuffer::new();
        for i in 0..1200 {
            buf.push(format!("msg{}", i));
        }
        // Should still only hold 1000
        let replay = buf.replay_from(0);
        assert_eq!(replay.len(), 1000);
        // Oldest should have been evicted
        assert_eq!(replay[0].0, 201);
    }

    #[test]
    fn test_event_buffer_byte_cap_evicts_oldest() {
        // A few large messages must not blow past the byte cap; oldest get
        // evicted so one session's flood can't exhaust relay memory.
        let mut buf = EventBuffer::new();
        let big = "x".repeat(MAX_EVENT_BUFFER_BYTES / 2 + 1024);
        buf.push(big.clone());
        buf.push(big.clone()); // now over the byte cap → first evicted
        let replay = buf.replay_from(0);
        assert_eq!(replay.len(), 1, "byte cap should have evicted the oldest");
        assert_eq!(replay[0].0, 2);
    }

    // ── 统一制品库 / CDN / 代解析配置（MYS-2425）────────────────────

    #[tokio::test]
    async fn test_upgrade_blob_works_with_only_download_dir_configured() {
        // 回归：合并存储后只配 `--download-dir` 时，升级下载端点必须可用。
        // 曾经的实现里 `upgrade_dir` 单独判断，导致配了统一目录却报
        // "upgrades disabled"（真实冒烟中 agent 收到 400）。
        let dir = std::env::temp_dir().join(format!("sr-blob-dlonly-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("shell-remote-x86_64"), b"payload").unwrap();

        // 模拟 start() 的落地结果：只给 download_dir，artifact_store 与
        // upgrade_dir 别名都指向同一目录。
        let state = {
            let mut st = SharedState::new(
                "".into(),
                100 * 1024 * 1024,
                None,
                String::new(),
                String::new(),
                None,
            );
            st.download_dir = Some(dir.clone());
            st.upgrade_dir = RwLock::new(Some(dir.clone()));
            st.artifact_store = Some(crate::relay::artifact_store::ArtifactStore::new(dir.clone()));
            Arc::new(st)
        };

        let reg = state.sessions.register(None, "rw", None).await.unwrap();
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-sr-token", reg.tokens[0].0.parse().unwrap());
        let resp = super::ws::upgrade_blob_handler(
            State(state.clone()),
            axum::extract::Path("shell-remote-x86_64".into()),
            h,
        )
        .await;
        assert_eq!(resp.status(), 200, "只配 download-dir 时升级下载必须可用");
        let got = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(&got[..], b"payload");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resolve_artifact_dir_alias_semantics() {
        // 只给一个 → 用它（两个参数互为别名）
        assert_eq!(
            resolve_artifact_dir(Some("/srv/art"), None).unwrap(),
            Some(std::path::PathBuf::from("/srv/art"))
        );
        assert_eq!(
            resolve_artifact_dir(None, Some("/srv/art")).unwrap(),
            Some(std::path::PathBuf::from("/srv/art"))
        );
        // 都给且相同 → 用它
        assert_eq!(
            resolve_artifact_dir(Some("/srv/art"), Some("/srv/art")).unwrap(),
            Some(std::path::PathBuf::from("/srv/art"))
        );
        // 空串按"未设置"处理
        assert_eq!(resolve_artifact_dir(Some(""), Some("  ")).unwrap(), None);
        assert_eq!(resolve_artifact_dir(None, None).unwrap(), None);
        assert_eq!(
            resolve_artifact_dir(Some("/srv/art"), Some("")).unwrap(),
            Some(std::path::PathBuf::from("/srv/art"))
        );
        // 不同路径 → 必须报错（合并存储的语义不能靠"哪个生效"来猜）
        let err = resolve_artifact_dir(Some("/srv/a"), Some("/srv/b")).unwrap_err();
        assert!(err.to_string().contains("different"), "{err}");
    }

    #[test]
    fn test_normalize_cdn_base_urls_accepts_and_normalizes() {
        let got = normalize_cdn_base_urls(&[
            "https://gh-proxy.com/".to_string(),
            "  http://mirror.example:8443  ".to_string(),
            "".to_string(),
        ])
        .unwrap();
        assert_eq!(
            got,
            vec![
                "https://gh-proxy.com".to_string(),
                "http://mirror.example:8443".to_string()
            ]
        );
    }

    /// 前缀镜像（`--upgrade-cdn https://gh-proxy.com/https://github.com`）：整段
    /// 路径原样保留，拼接后仍带完整的官方 URL。
    #[test]
    fn test_normalize_cdn_base_urls_accepts_prefix_mirrors() {
        let got = normalize_cdn_base_urls(&[
            "https://gh-proxy.com/https://github.com".to_string(),
            "https://ghproxy.net/https://github.com/".to_string(),
            "https://github.com".to_string(),
        ])
        .unwrap();
        assert_eq!(
            got,
            vec![
                "https://gh-proxy.com/https://github.com".to_string(),
                "https://ghproxy.net/https://github.com".to_string(),
                "https://github.com".to_string(),
            ],
            "前缀路径必须逐字保留，只去掉结尾多余的斜杠"
        );
        // 拼出来的完整 URL 与原契约一致。
        assert_eq!(
            artifact_store::join_cdn(&got[0], "/o/r/releases/download/v1/x"),
            "https://gh-proxy.com/https://github.com/o/r/releases/download/v1/x"
        );
        // 带路径的 base 取出的是镜像主机，不是前缀里的 github.com。
        assert_eq!(
            cdn_host(&got[0]).as_deref(),
            Some("gh-proxy.com"),
            "白名单要的是真正会被连接的主机"
        );
    }

    #[test]
    fn test_normalize_cdn_base_urls_rejects_malformed() {
        for bad in [
            "ftp://cdn.example",            // 非 http(s)
            "cdn.example",                  // 缺 scheme
            "https://cdn.example/?q=1",     // 带查询
            "https://cdn.example/#f",       // 带片段
            "https://user:pw@cdn.example",  // 带凭据
            "https:///x",                   // 空主机
            "https://cd n.example",         // 主机里有空白
            "https://cdn.example/a/../b",   // 前缀路径穿越
            "https://cdn.example/%2e%2e/x", // 前缀路径编码
            "https://cdn.example/a\\b",     // 反斜杠
        ] {
            assert!(
                normalize_cdn_base_urls(&[bad.to_string()]).is_err(),
                "{bad:?} must be rejected"
            );
        }
        // 超长前缀路径
        let long = format!("https://cdn.example/{}", "a".repeat(300));
        assert!(normalize_cdn_base_urls(&[long]).is_err(), "超长必须拒绝");
        // 全空 → 报错（不允许"零个 CDN"的静默配置）
        assert!(normalize_cdn_base_urls(&["".to_string()]).is_err());
    }

    #[test]
    fn test_default_cdn_urls_have_at_least_two_independent_origins() {
        let cdns = default_cdn_base_urls();
        assert!(cdns.len() >= 2, "首期至少两个独立入口: {cdns:?}");
        // 每项都是合法条目（裸 origin 或前缀镜像）
        assert_eq!(normalize_cdn_base_urls(&cdns).unwrap(), cdns);
        // 主机名去重后仍然 >= 2（不是同一个故障点）
        let mut hosts: Vec<String> = cdns.iter().filter_map(|u| cdn_host(u)).collect();
        hosts.sort();
        hosts.dedup();
        assert!(hosts.len() >= 2, "CDN 必须是不同主机: {cdns:?}");
        // 官方 origin 在列表里
        assert!(hosts.contains(&"github.com".to_string()));
        // 已下线的 gh.llkk.cc 不再内置（超时 / 522）
        assert!(
            !cdns.iter().any(|u| u.contains("gh.llkk.cc")),
            "gh.llkk.cc 已下线: {cdns:?}"
        );
    }

    #[test]
    fn test_cdn_host_extraction() {
        assert_eq!(
            cdn_host("https://gh-proxy.com").as_deref(),
            Some("gh-proxy.com")
        );
        assert_eq!(
            cdn_host("http://mirror.example:8443").as_deref(),
            Some("mirror.example")
        );
        // 带路径前缀的镜像：取镜像主机，不是前缀里的域名。
        assert_eq!(
            cdn_host("https://gh-proxy.com/https://github.com").as_deref(),
            Some("gh-proxy.com")
        );
        assert_eq!(
            cdn_host("https://ghproxy.net/a/b").as_deref(),
            Some("ghproxy.net")
        );
        assert_eq!(cdn_host("ftp://x"), None);
        assert_eq!(cdn_host("https://").as_deref(), None);
    }

    #[test]
    fn test_is_resolvable_host_allowlist() {
        let cdns = vec![
            "https://gh-proxy.com".to_string(),
            "https://edgeone.gh-proxy.com".to_string(),
        ];
        // 白名单内（大小写不敏感）
        assert!(is_resolvable_host("gh-proxy.com", &cdns));
        assert!(is_resolvable_host("GH-Proxy.COM", &cdns));
        assert!(is_resolvable_host("edgeone.gh-proxy.com", &cdns));
        // 官方 origin 无条件允许
        assert!(is_resolvable_host("github.com", &cdns));

        // 非白名单
        assert!(!is_resolvable_host("evil.example", &cdns));
        assert!(!is_resolvable_host("x.gh-proxy.com", &cdns), "子域不在白名单");
        assert!(!is_resolvable_host("gh-proxy.com.evil.example", &cdns));
        // 形态非法
        assert!(!is_resolvable_host("", &cdns));
        assert!(!is_resolvable_host("gh-proxy.com:443", &cdns));
        assert!(!is_resolvable_host("gh-proxy.com/path", &cdns));
        assert!(!is_resolvable_host("gh-proxy.com ", &cdns));
        assert!(!is_resolvable_host(".gh-proxy.com", &cdns));
        assert!(!is_resolvable_host("gh-proxy.com.", &cdns));
        assert!(!is_resolvable_host("a..b", &cdns));
        assert!(!is_resolvable_host(&"a".repeat(254), &cdns), "超长主机名");
        assert!(!is_resolvable_host("内网.example", &cdns), "非 ASCII");
    }

    /// 官方 release 资产的跳转目标必须能由 relay 代解析：DNS 被污染的网络里，
    /// `github.com/.../releases/download/...` 302 到
    /// `release-assets.githubusercontent.com`，agent 连这个主机都解析不出来就
    /// 永远升不了级。其它主机仍拒绝。
    #[test]
    fn test_is_resolvable_host_allows_official_asset_hosts_only() {
        let cdns = vec!["https://gh-proxy.com/https://github.com".to_string()];
        for host in artifact_store::OFFICIAL_ASSET_REDIRECT_HOSTS {
            assert!(
                is_resolvable_host(host, &cdns),
                "{host} 必须可由 relay 代解析"
            );
            assert!(
                is_resolvable_host(&host.to_ascii_uppercase(), &cdns),
                "{host} 大小写不敏感"
            );
        }
        // 带路径前缀的 base：镜像主机也在白名单里。
        assert!(is_resolvable_host("gh-proxy.com", &cdns));
        // 任意其它主机仍被拒绝——这个端点不是通用 DNS 代理。
        for host in [
            "evil.example",
            "x.release-assets.githubusercontent.com",
            "release-assets.githubusercontent.com.evil.example",
            "objects.githubusercontent.com.evil.example",
            "githubusercontent.com",
        ] {
            assert!(!is_resolvable_host(host, &cdns), "{host} 不该被放行");
        }
        // 空 CDN 列表也不影响官方 origin 与资产主机。
        assert!(is_resolvable_host("github.com", &[]));
        assert!(is_resolvable_host(
            "release-assets.githubusercontent.com",
            &[]
        ));
        assert!(!is_resolvable_host("evil.example", &[]));
    }

    // ── HTTPS / 自签证书（MYS-886）─────────────────────────────

    /// 自签证书生成：PEM 可被 rustls 加载（这是 HTTPS listener 实际
    /// 消费它们的路径），SAN 覆盖 localhost + 传入 IP。
    #[tokio::test]
    async fn test_self_signed_cert_loads_in_rustls() {
        let san = vec![
            "localhost".to_string(),
            "192.168.1.5".to_string(),
            "::1".to_string(),
        ];
        let ck = generate_self_signed(&san).expect("generate self-signed cert");
        let cert_pem = ck.cert.pem();
        let key_pem = ck.key_pair.serialize_pem();
        assert!(cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(key_pem.contains("BEGIN PRIVATE KEY"));
        // rustls 能解析 —— 即 RustlsConfig::from_pem 的前置条件。
        crate::tlsutil::install_rustls_provider();
        let config = axum_server::tls_rustls::RustlsConfig::from_pem(
            cert_pem.into_bytes(),
            key_pem.into_bytes(),
        )
        .await;
        assert!(config.is_ok(), "rustls must accept the generated PEM");
    }

    /// ensure_tls_config：显式证书必须成对提供。
    #[tokio::test]
    async fn test_ensure_tls_requires_paired_paths() {
        let err = ensure_tls_config(Some("/tmp/c.pem"), None).await;
        assert!(err.is_err());
        let err = ensure_tls_config(None, Some("/tmp/k.pem")).await;
        assert!(err.is_err());
    }

    /// ensure_tls_config：自签路径——生成、写盘，且第二次调用直接复用
    /// 磁盘上的证书（不再重新生成，证书指纹稳定）。
    #[tokio::test]
    async fn test_ensure_tls_self_signed_persists_and_reuses() {
        // HOME 指到临时目录，隔离测试对真实 ~/.shell-remote 的影响。
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var("HOME").ok();
        // SAFETY: 测试进程内串行修改 HOME；测试结束恢复。
        std::env::set_var("HOME", tmp.path());
        let (c1, k1, note1) = ensure_tls_config(None, None).await.unwrap();
        assert!(note1.contains("generated"));
        let (c2, k2, note2) = ensure_tls_config(None, None).await.unwrap();
        assert!(note2.contains("reusing"));
        assert_eq!(c1, c2, "cert must be reused from disk, not regenerated");
        assert_eq!(k1, k2);
        let cert_file = tmp.path().join(".shell-remote/self-signed/relay-cert.pem");
        assert!(cert_file.exists());
        match prev {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }
}

/// Deletes a relay-side temp file when dropped, on every exit path — `?`
/// early returns, client mid-body disconnect, agent unreachable, panic unwind.
/// Removal is synchronous (the `Drop` cannot await) and best-effort: a missing
/// file is fine, and a failure must not mask the status the handler returns.
struct TmpGuard(std::path::PathBuf);

impl Drop for TmpGuard {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.0) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("Failed to remove upload temp {}: {}", self.0.display(), e);
            }
        }
    }
}

pub async fn upload_handler(
    State(state): State<Arc<SharedState>>,
    headers: axum::http::HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    body: axum::body::Body,
) -> Result<axum::http::StatusCode, axum::http::StatusCode> {
    let client_ip = crate::relay::auth::client_ip(&headers);
    {
        let mut rl = state.rate_limiter.write().await;
        if !rl.check(&format!("up:{client_ip}"), 20, std::time::Duration::from_secs(60)) {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
    }

    if !crate::relay::auth::server_password_ok(&state, &headers, None).await {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let token =
        crate::relay::auth::extract_token_from_headers_or_query(&headers, params.get("token"))
            .ok_or(StatusCode::UNAUTHORIZED)?;
    let path = params.get("path").ok_or(StatusCode::BAD_REQUEST)?;

    let (session_id, permission) = state
        .sessions
        .authenticate(&token)
        .await
        .ok_or(StatusCode::UNAUTHORIZED)?;

    use crate::proto::Permission;
    if permission == Permission::ReadOnly {
        return Err(StatusCode::FORBIDDEN);
    }

    let tmp_dir = std::path::PathBuf::from("/tmp/opencode/uploads");
    let _ = tokio::fs::create_dir_all(&tmp_dir).await;
    let tmp_name = format!("{}_{}", uuid::Uuid::new_v4(), path.replace('/', "_"));
    let tmp_path = tmp_dir.join(&tmp_name);
    // Owns the temp file from here on: every `?`/early return below drops the
    // guard and deletes it. `create` failing leaves nothing to delete, so the
    // guard is only armed once the file exists.
    let mut file = tokio::fs::File::create(&tmp_path)
        .await
        .map_err(|e| {
            tracing::error!("Upload temp create failed for {}: {}", path, e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    let _tmp_guard = TmpGuard(tmp_path.clone());
    let mut total: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(result) = stream.next().await {
        // A client that aborts mid-body surfaces here; the guard removes the
        // partial temp file on this early return.
        let chunk = result.map_err(|e| {
            tracing::warn!("Upload body interrupted for {} after {} bytes: {}", path, total, e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
        total += chunk.len() as u64;
        if total > state.max_upload_size {
            drop(file);
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        // 上行带宽（MYS-2287）：等待式背压（可靠流，不丢数据）。
        state.bandwidth.up.acquire(chunk.len()).await;
        use tokio::io::AsyncWriteExt;
        file.write_all(&chunk).await.map_err(|e| {
            tracing::error!("Upload temp write failed for {}: {}", path, e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    }
    // Flush + sync before reopening for reading. tokio::fs writes are
    // dispatched to a blocking pool; without an explicit sync the file's
    // on-disk size can lag the bytes we already counted (observed as a
    // short-read race under load), which would make the chunker compute the
    // wrong total and silently truncate the upload.
    {
        use tokio::io::AsyncWriteExt;
        let _ = file.flush().await;
        let _ = file.sync_all().await;
    }
    drop(file);

    // The agent runs on a different machine than the relay, so it cannot read
    // a temp file on the relay's filesystem. Stream the temp file back to the
    // agent in bounded base64 chunks (default 256 KiB raw → ~341 KiB base64).
    // Chunking keeps each message small so a transfer can't monopolize a
    // worker thread with one giant synchronous encode, can't blow the event
    // buffer's byte cap, and can't head-of-line-block the session's terminal
    // I/O on the shared relay→agent SSE channel. Sends use backpressure
    // (send().await on the bounded agent_tx) so a slow agent stalls only this
    // upload, never other sessions; memory stays flat at one chunk.
    const CHUNK_SIZE: usize = 256 * 1024;

    let agent_tx = {
        let broadcast = state.agent_broadcast.read().await;
        broadcast
            .get(&session_id)
            .and_then(|cm| cm.agent.clone())
    };
    let agent_tx = match agent_tx {
        Some(tx) => tx,
        None => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    };

    // The stream already counted every byte received; use that as the
    // authoritative size rather than re-stat'ing the file (a stat can race
    // the sync above and under-report on some filesystems).
    let file_size = total as usize;
    // A zero-length body still has to reach the agent as one `fs:upload`, or
    // the destination file is never created/truncated and the 200 we return
    // would be a lie. One empty chunk (index 0 of 1) makes the agent open,
    // truncate, and close the path.
    let total_chunks = file_size.div_ceil(CHUNK_SIZE).max(1);
    let upload_id = uuid::Uuid::new_v4().to_string();

    use tokio::io::AsyncReadExt;
    let mut f = match tokio::fs::File::open(&tmp_path).await {
        Ok(f) => f,
        Err(e) => {
            tracing::error!("Upload temp open failed for {}: {}", path, e);
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut chunk_index: u32 = 0;
    let mut send_ok = true;
    loop {
        let n = match f.read(&mut buf).await {
            Ok(n) => n,
            Err(e) => {
                tracing::error!("Upload temp read failed for {}: {}", path, e);
                send_ok = false;
                break;
            }
        };
        // EOF. The first read of an empty file also yields 0, and that must
        // still be sent as its single empty chunk (see total_chunks above), so
        // only stop at EOF once at least one chunk has gone out.
        if n == 0 && chunk_index > 0 {
            break;
        }
        use base64::{engine::general_purpose::STANDARD as B64, Engine};
        let content_b64 = B64.encode(&buf[..n]);
        let msg = serde_json::json!({
            "type": "fs:upload",
            "session_id": session_id,
            "payload": {
                "upload_id": upload_id,
                "final_path": path,
                "content": content_b64,
                "chunk_index": chunk_index,
                "total_chunks": total_chunks,
            }
        })
        .to_string();
        // Backpressure: if the agent can't keep up, await rather than drop —
        // dropping a file chunk would silently corrupt the upload.
        // 下行记账（MYS-2287）：这条消息走交互通道，等待式限速会拖慢终端；
        // 真正的下行背压由 agent_events_handler 的 bulk 分支产生，这里只记账。
        state.bandwidth.down.consume(msg.len());
        if agent_tx.send(msg).await.is_err() {
            send_ok = false; // agent gone
            break;
        }
        chunk_index += 1;
    }
    drop(f);

    if !send_ok {
        tracing::warn!("Upload aborted (agent unreachable mid-transfer): {}", path);
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }

    tracing::info!(
        "Upload received: {} ({} bytes, {} chunks)",
        path,
        total,
        chunk_index
    );
    Ok(StatusCode::OK)
}

/// `GET /api/clock` — relay 墙钟（epoch ms）。agent 与浏览器各自向此端点
/// 做 NTP 式往返采样，把自己校准到 relay 时基；srtc 采集时间戳与端到端
/// 延时因此完全不受各机器系统时间差的影响（MYS-886 延时指标失真根因）。
pub async fn clock_handler() -> impl IntoResponse {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    axum::Json(serde_json::json!({ "epoch_ms": now }))
}

pub async fn install_script_handler(
    State(_state): State<Arc<SharedState>>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|v| *v == "https")
        .map(|_| "https")
        .unwrap_or("http");
    let relay_url = format!("{}://{}", proto, host);

    let script = include_str!("../../web/install.sh").replace("__RELAY_URL__", &relay_url);

    (
        axum::http::StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        script,
    )
}

pub async fn install_script_ps1_handler(
    State(_state): State<Arc<SharedState>>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|v| *v == "https")
        .map(|_| "https")
        .unwrap_or("http");
    let relay_url = format!("{}://{}", proto, host);

    let script = include_str!("../../web/install.ps1").replace("__RELAY_URL__", &relay_url);

    (
        axum::http::StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        script,
    )
}

/// 定位制品文件的统一入口。
///
/// MYS-2425：`--download-dir` 与 `--agent-upgrade-dir` 已合并为一份存储，因此
/// 这里不再直接拼 `dir.join(filename)`，而是走 [`artifact_store::ArtifactStore`]
/// 的带校验定位（扁平名兼容 + 版本目录优先）。未配置制品库时返回 `None`，
/// 由调用方决定 404 还是 400。
///
/// 文件名必须是合法发布制品名：`/download` 历史上放行任意扁平文件名，但统一
/// 制品库之后只服务发布产物，避免它被当成任意文件读取入口。
fn locate_artifact(
    state: &SharedState,
    filename: &str,
) -> Option<(std::path::PathBuf, artifact_store::ArtifactRef)> {
    let store = state.artifact_store.as_ref()?;
    let artifact = artifact_store::parse_artifact_ref(filename)?;
    // 版本目录查找需要目标版本；relay 自身版本即"当前版本"，扁平名兜底让
    // 未按版本归档的存量部署继续可用。
    let path = store.locate(env!("CARGO_PKG_VERSION"), filename)?;
    Some((path, artifact))
}

/// 用 `Content-Range` 语义打开一个文件并返回流式响应。
///
/// `Range` 支持是 agent 断点续传的前提：206 时必须给正确的 `Content-Range`
/// 与截断后的 `Content-Length`，非法/不可满足的区间必须 416 并带
/// `Content-Range: bytes */<len>`（RFC 7233 §4.4）。无 Range 头时行为与旧版一致
/// （200 + 全量 `Content-Length`）。
async fn serve_artifact_file(
    state: &Arc<SharedState>,
    path: std::path::PathBuf,
    range_header: Option<&str>,
) -> axum::response::Response {
    use artifact_store::RangeRequest;

    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => {
            return (axum::http::StatusCode::NOT_FOUND, "binary not found").into_response();
        }
    };
    let len = match file.metadata().await {
        Ok(m) => m.len(),
        Err(_) => {
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "cannot stat binary",
            )
                .into_response();
        }
    };

    let (status, start, end) = match artifact_store::parse_byte_range(range_header, len) {
        RangeRequest::Full => (axum::http::StatusCode::OK, 0, len.saturating_sub(1)),
        RangeRequest::Partial { start, end } => (axum::http::StatusCode::PARTIAL_CONTENT, start, end),
        RangeRequest::Unsatisfiable => {
            return axum::response::Response::builder()
                .status(axum::http::StatusCode::RANGE_NOT_SATISFIABLE)
                .header(
                    axum::http::header::CONTENT_RANGE,
                    artifact_store::unsatisfied_range_value(len),
                )
                .header(axum::http::header::ACCEPT_RANGES, "bytes")
                .header(axum::http::header::CONTENT_LENGTH, "0")
                .body(axum::body::Body::empty())
                .unwrap();
        }
    };
    let sending = if status == axum::http::StatusCode::PARTIAL_CONTENT {
        end - start + 1
    } else {
        len
    };

    let mut file = file;
    if start > 0 {
        use tokio::io::AsyncSeekExt;
        if let Err(_) = file.seek(std::io::SeekFrom::Start(start)).await {
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "cannot seek artifact",
            )
                .into_response();
        }
    }
    // 只发送 [start, end] 这一段：206 的 Content-Length 必须是区间长度，
    // 否则 agent 的 `.part` 续传会等不到预期字节数。
    let limited = tokio::io::AsyncReadExt::take(file, sending);
    // 带宽限速（MYS-2287）：每个 chunk 先过下行 `acquire`，形成稳定背压。
    let limiter = state.bandwidth.clone();
    let chunks = tokio_util::io::ReaderStream::new(limited);
    let stream = async_stream::stream! {
        let mut chunks = chunks;
        while let Some(chunk) = chunks.next().await {
            match chunk {
                Ok(bytes) => {
                    limiter.down.acquire(bytes.len()).await;
                    yield Ok::<_, std::io::Error>(bytes);
                }
                Err(e) => {
                    yield Err(e);
                    break;
                }
            }
        }
    };
    let mut builder = axum::response::Response::builder()
        .status(status)
        .header(
            axum::http::header::CONTENT_TYPE,
            "application/octet-stream",
        )
        .header(axum::http::header::CONTENT_LENGTH, sending.to_string())
        .header(axum::http::header::ACCEPT_RANGES, "bytes")
        .header(axum::http::header::CACHE_CONTROL, "no-cache");
    if status == axum::http::StatusCode::PARTIAL_CONTENT {
        builder = builder.header(
            axum::http::header::CONTENT_RANGE,
            artifact_store::content_range_value(start, end, len),
        );
    }
    builder
        .body(axum::body::Body::from_stream(stream))
        .unwrap()
}

/// Serve binaries staged in `--download-dir` at `/download/<filename>` — the
/// first place the install scripts try (they fall back to GitHub mirrors).
///
/// 公开入口：无鉴权（安装脚本尚未持有 Token）。只服务发布制品名，且与
/// `/agent/upgrade/blob/<filename>` 共享同一份存储。支持 `Range` 以便 agent
/// 走 relay 兜底时也能断点续传。
pub async fn download_handler(
    State(state): State<Arc<SharedState>>,
    axum::extract::Path(filename): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    if state.download_dir.is_none() || state.artifact_store.is_none() {
        return (axum::http::StatusCode::NOT_FOUND, "downloads not enabled").into_response();
    }
    let Some((path, _artifact)) = locate_artifact(&state, &filename) else {
        // 非法制品名 → 400；合法但不存在 → 404。保持旧行为对调用方的可读性。
        if artifact_store::parse_artifact_ref(&filename).is_none() {
            return (axum::http::StatusCode::BAD_REQUEST, "invalid filename").into_response();
        }
        return (axum::http::StatusCode::NOT_FOUND, "binary not found").into_response();
    };
    let range = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    serve_artifact_file(&state, path, range.as_deref()).await
}

/// 供 `/agent/upgrade/blob/<filename>` 复用：带 Range 的鉴权下载。
pub async fn serve_upgrade_blob(
    state: &Arc<SharedState>,
    filename: &str,
    range_header: Option<&str>,
) -> axum::response::Response {
    if !crate::relay::admin::valid_artifact_filename(filename) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"error": "invalid artifact name"})),
        )
            .into_response();
    }
    let Some((path, _artifact)) = locate_artifact(state, filename) else {
        return (
            axum::http::StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({"error": "artifact not staged"})),
        )
            .into_response();
    };
    serve_artifact_file(state, path, range_header).await
}

/// 制品库与升级任务相关的启动配置（MYS-2425）。
///
/// 单独打包而不是继续往 `start` 加位置参数：`start` 已经有十几个参数，且这些
/// 字段只在升级链路上使用，聚在一起更容易在运维文档里对齐。
#[derive(Debug, Clone, Default)]
pub struct UpgradeSettings {
    /// `--upgrade-cdn`（可重复或逗号分隔）。空 = 用
    /// [`artifact_store::DEFAULT_CDN_BASE_URLS`]。
    pub cdn_base_urls: Vec<String>,
    /// `--allow-custom-upgrade`：允许下发没有官方 digest 来源的本地镜像。
    pub allow_custom_upgrade: bool,
    /// `--upgrade-variant`：agent 未声明 `variant:*` 能力时的形态兜底。
    pub upgrade_variant_override: Option<artifact_store::Variant>,
    /// `--manifest-api-base`：官方 release API 根（运维内网镜像/测试用）。
    pub manifest_api_base: Option<String>,
}

/// 决定统一制品库的实际目录，并拒绝矛盾配置。
///
/// - 只给 `--download-dir` → 用它；
/// - 只给 `--agent-upgrade-dir` → 用它（迁移期的等价别名）；
/// - 两个都给且解析到同一路径（含相对/绝对混写指向同一处）→ 用它；
/// - 两个都给但不同 → 报错。合并存储的语义不能靠"哪个生效"来猜。
pub fn resolve_artifact_dir(
    download_dir: Option<&str>,
    agent_upgrade_dir: Option<&str>,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    let norm = |s: &str| -> Option<std::path::PathBuf> {
        let s = s.trim();
        (!s.is_empty()).then(|| std::path::PathBuf::from(s))
    };
    let dl = download_dir.and_then(norm);
    let up = agent_upgrade_dir.and_then(norm);
    match (dl, up) {
        (Some(a), Some(b)) => {
            // `PathBuf` 比较对 `foo` 与 `./foo` 不等价 → 先 canonicalize 已知存在
            // 的路径，不存在时退回词法比较（启动时目录可能还没建）。
            let ca = std::fs::canonicalize(&a).unwrap_or_else(|_| a.clone());
            let cb = std::fs::canonicalize(&b).unwrap_or_else(|_| b.clone());
            if ca == cb {
                Ok(Some(a))
            } else {
                Err(anyhow::anyhow!(
                    "--download-dir {:?} and --agent-upgrade-dir {:?} point to different \
                     directories; they are aliases of the same unified artifact store — \
                     set only one, or make them identical",
                    a,
                    b
                ))
            }
        }
        (Some(a), None) => Ok(Some(a)),
        (None, Some(b)) => Ok(Some(b)),
        (None, None) => Ok(None),
    }
}

pub async fn start(
    bind: String,
    server_auth: Option<String>,
    admin_path: Option<String>,
    admin_user: Option<String>,
    admin_pass: Option<String>,
    record_dir: Option<String>,
    agent_upgrade_dir: Option<String>,
    download_dir: Option<String>,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    tls_disabled: bool,
    registration_rate_limit: usize,
    strict_agent_auth: bool,
    bandwidth_down_mbps: Option<f64>,
    bandwidth_up_mbps: Option<f64>,
    settings_file: Option<String>,
    upgrade: UpgradeSettings,
) -> anyhow::Result<()> {
    let auth = match server_auth {
        Some(a) if !a.is_empty() => a,
        _ => {
            tracing::error!("--auth is required.");
            tracing::error!("  Usage: shell-remote relay --auth YOUR_PASSWORD ...");
            anyhow::bail!("Missing required --auth password");
        }
    };

    // Admin panel is opt-in via --admin-path. When set, --admin-pass is
    // required; --admin-user defaults to "admin". When unset, no admin routes
    // are registered and the panel is completely inaccessible.
    let admin_path_norm = admin_path.filter(|p| !p.is_empty());
    let (admin_path_v, admin_user_v, admin_pass_v) = match admin_path_norm {
        Some(p) => {
            let pass = admin_pass
                .filter(|p| !p.is_empty())
                .ok_or_else(|| anyhow::anyhow!("--admin-path requires --admin-pass"))?;
            let user = admin_user
                .filter(|u| !u.is_empty())
                .unwrap_or_else(|| "admin".to_string());
            (Some(p), Some(user), Some(pass))
        }
        None => (None, None, None),
    };

    use axum::routing::get;
    use axum::Router;
    use tower_http::cors::{Any, CorsLayer};

    // Build the recorder if --record-dir was supplied. Create the directory
    // up front so a bad path fails fast at startup.
    let recorder: Option<std::sync::Arc<recorder::Recorder>> = match &record_dir {
        Some(d) if !d.is_empty() => {
            let dir = std::path::PathBuf::from(d);
            tokio::fs::create_dir_all(&dir)
                .await
                .map_err(|e| anyhow::anyhow!("--record-dir {:?}: {}", d, e))?;
            tracing::info!(dir = %dir.display(), "session recording enabled");
            Some(std::sync::Arc::new(recorder::Recorder::new(dir)))
        }
        _ => None,
    };

    let mut st = SharedState::new(
        auth,
        100 * 1024 * 1024,
        admin_path_v.clone(),
        admin_user_v.clone().unwrap_or_default(),
        admin_pass_v.clone().unwrap_or_default(),
        recorder,
    );
    // ── 统一制品库（MYS-2425）────────────────────────────────────────
    // `--download-dir` 是唯一制品目录；`--agent-upgrade-dir` 作为迁移期别名。
    // 两者同时给出且路径不同 → 拒绝启动（否则运维会以为"新版本放另一个目录
    // 也会被看到"）。两者都没有 → 制品库关闭，`/download` 与 agent 自升级都
    // 不可用。
    let resolved_artifact_dir = resolve_artifact_dir(
        download_dir.as_deref(),
        agent_upgrade_dir.as_deref(),
    )?;
    if let Some(dir) = resolved_artifact_dir {
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| anyhow::anyhow!("artifact dir {:?}: {}", dir, e))?;
        let store = artifact_store::ArtifactStore::new(dir.clone());
        tracing::info!(
            dir = %dir.display(),
            "unified artifact store enabled (/download + /agent/upgrade/blob)"
        );
        st.download_dir = Some(dir.clone());
        // 兼容别名同步：老代码/外部脚本仍会读 `upgrade_dir`，让它与统一制品库
        // 指向同一目录，避免"配了 --download-dir 但升级端点报未启用"。
        st.upgrade_dir = RwLock::new(Some(dir.clone()));
        st.artifact_store = Some(store);
    }
    // 外部 CDN 入口（默认两项以上；relay 可覆盖）。这些域名同时是
    // `/agent/resolve` 的白名单。
    if !upgrade.cdn_base_urls.is_empty() {
        st.upgrade_cdn_base_urls = normalize_cdn_base_urls(&upgrade.cdn_base_urls)?;
    }
    st.allow_custom_upgrade = upgrade.allow_custom_upgrade;
    st.upgrade_variant_override = upgrade.upgrade_variant_override;
    if let Some(addr) = upgrade.manifest_api_base.filter(|s| !s.is_empty()) {
        st.manifest_fetch.api_base = addr;
    }
    st.set_registration_rate_limit(registration_rate_limit);
    st.set_strict_agent_auth(strict_agent_auth);
    if strict_agent_auth {
        tracing::info!("strict agent auth enabled — agents without X-SR-Agent-Token are rejected");
    }

    // 整体带宽限制（MYS-2287）：settings 文件字段 > CLI > 不限。
    // settings 路径默认 ~/.shell-remote/relay-settings.json。启动时读一次，
    // 之后 admin 的 POST 会即时改内存值并原子写回该文件。
    let settings_path = settings_file
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".to_string()))
                .join(".shell-remote")
                .join("relay-settings.json")
        });
    // 在 Arc 包起来之前初始化不了（limiter 自己就是 Arc），所以这里先建
    // state，再对 `state.bandwidth` 走同一条启动路径。
    let state = Arc::new(st);
    bandwidth::apply_startup_rates(
        &state.bandwidth,
        settings_path,
        bandwidth_down_mbps,
        bandwidth_up_mbps,
    )
    .await;
    // 1s ticker：维护 1s / 10s 平均吞吐（admin 实时曲线与概览卡片）。
    state.bandwidth.spawn_sampler();

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let app = Router::new()
        .route("/agent/session/sse", get(ws::browser_sse_handler))
        .route(
            "/agent/session/send",
            axum::routing::post(ws::browser_send_handler),
        )
        .route(
            "/agent/send",
            axum::routing::post(ws::agent_send_handler)
                // Computer Use 按需截屏（如 1080p/4K 无损 PNG base64）可能超过 axum 默认 2 MiB，
                // 放宽至 32 MiB 同时保持有界防 OOM DoS。
                .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/agent/ws/send", axum::routing::get(ws::agent_ws_send_handler))
        .route("/agent/events", get(ws::agent_events_handler))
        .route(
            "/agent/upload",
            axum::routing::post(upload_handler).layer(axum::extract::DefaultBodyLimit::disable()),
        )
        // Stateless JSON replies only. Axum returns 405 (Allow: POST) for GET/DELETE.
        .route("/agent/mcp", axum::routing::post(mcp::streamable_handler))
        .route("/agent/mcp/sse", get(mcp::sse_handler))
        .route(
            "/agent/mcp/messages",
            axum::routing::post(mcp::messages_handler),
        )
        .route(
            "/agent/mcp/put",
            axum::routing::put(file_transfer::put_handler),
        )
        .route("/agent/mcp/get", axum::routing::get(file_transfer::get_handler))
        .route(
            "/agent/web/ticket",
            axum::routing::post(web_proxy::ticket_handler),
        )
        .route("/agent/web/proxy", get(web_proxy::proxy_handler))
        // MYS-2383-F：同源网页映射 v2（TCP 管道上的 HTTP/1.1 反代 + WebSocket）。
        // 反代用 `any`：所有方法都要透传；请求体必须能流式（上传 ≠ 2MiB 上限），
        // 因此这条路由关掉 axum 的默认体积限制。
        .route(
            "/agent/web/map",
            axum::routing::post(web_map::create_map_handler),
        )
        .route(
            "/agent/web/m/:map_id",
            axum::routing::any(web_map::proxy_root_handler),
        )
        .route(
            "/agent/web/m/:map_id/",
            axum::routing::any(web_map::proxy_root_handler),
        )
        .route(
            "/agent/web/m/:map_id/*rest",
            axum::routing::any(web_map::proxy_handler)
                .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route(
            "/agent/desktop/stream",
            get(crate::relay::desktop::stream_handler),
        )
        .route(
            "/agent/desktop/ws",
            get(crate::relay::desktop::ws_downlink_handler),
        )
        .route(
            "/api/clock",
            get(clock_handler),
        )
        .route(
            "/agent/upgrade/blob/:filename",
            get(ws::upgrade_blob_handler),
        )
        // MYS-2425：relay 代解析（DNS 污染时的第三级兜底）。rw Token 鉴权 +
        // CDN 主机白名单，不是通用 DNS 代理。
        .route("/agent/resolve", get(ws::agent_resolve_handler))
        .route("/agent/install", get(install_script_handler))
        .route("/agent/install.ps1", get(install_script_ps1_handler))
        .route("/download/:filename", get(download_handler))
        .route("/", get(static_handler))
        .route("/session", get(static_handler))
        .route("/style.css", get(static_handler))
        .route("/sse.js", get(static_handler))
        .route("/term.js", get(static_handler))
        .route("/files.js", get(static_handler))
        .route("/session.js", get(static_handler))
        // MYS-2383-C：网页视图脚本（会话页 <script src="/webview.js">）。
        .route("/webview.js", get(static_handler))
        // MYS-2383-G：网页映射 v2 的 Service Worker（scope `/`）与注入脚本。
        // 两个路径必须在 SW 的保留列表里——它们是映射之外的文件。
        .route("/sr-web-sw.js", get(static_handler))
        .route("/sr-web-shim.js", get(static_handler));

    // Admin panel routes — registered only when --admin-path is set. Paths
    // are built at startup from the configured secret prefix; axum parses them
    // immediately so the temporary strings need not outlive this call.
    let app = if let Some(ref ap_raw) = admin_path_v {
        let ap = if ap_raw.starts_with('/') {
            ap_raw.clone()
        } else {
            format!("/{}", ap_raw)
        };
        app.route(&ap, get(admin::admin_page_handler))
            .route(&format!("{}/login", ap), axum::routing::post(admin::login_handler))
            .route(&format!("{}/logout", ap), axum::routing::post(admin::logout_handler))
            .route(&format!("{}/api/overview", ap), get(admin::overview_handler))
            .route(&format!("{}/api/session/kpi/:sid", ap), get(admin::session_kpi_handler))
            .route(&format!("{}/api/session/kick", ap), axum::routing::post(admin::kick_handler))
            .route(&format!("{}/api/token/revoke", ap), axum::routing::post(admin::revoke_handler))
            .route(&format!("{}/api/token/regenerate", ap), axum::routing::post(admin::regenerate_handler))
            .route(&format!("{}/api/token/permission", ap), axum::routing::post(admin::permission_handler))
            .route(&format!("{}/api/server-auth", ap), get(admin::get_server_auth_handler))
            .route(&format!("{}/api/server-auth", ap), axum::routing::post(admin::set_server_auth_handler))
            .route(&format!("{}/api/bandwidth", ap), get(admin::get_bandwidth_handler))
            .route(&format!("{}/api/bandwidth", ap), axum::routing::post(admin::set_bandwidth_handler))
            .route(&format!("{}/api/recordings", ap), get(admin::recordings_handler))
            .route(&format!("{}/api/recordings/content", ap), get(admin::recording_content_handler))
            .route(&format!("{}/api/recordings/delete", ap), axum::routing::delete(admin::recording_delete_handler))
            .route(&format!("{}/api/agent/upgrade", ap), axum::routing::post(admin::agent_upgrade_handler))
            .route(&format!("{}/api/agent/upgrade/fleet", ap), axum::routing::post(admin::agent_upgrade_fleet_handler))
            .route(&format!("{}/api/agent/upgrade/plan", ap), get(admin::agent_upgrade_plan_handler))
            .route(&format!("{}/api/agent/upgrade/artifacts", ap), get(admin::upgrade_artifacts_handler))
    } else {
        app
    };

    let app = app
        .fallback(get(static_handler))
        .layer(cors)
        .with_state(state.clone());

    // ── HTTPS（MYS-886）：自签名证书默认开启，单端口 ──────────────
    // WebCodecs (VideoDecoder) 等 Secure Context API 只在 https/localhost
    // 下暴露——http 访问时浏览器永远回退 MSE 播放路径。relay 在 bind 端口
    // 直接起 TLS（https/wss 同端口），不再额外开 http 端口。证书按
    // --tls-cert/--tls-key 指定，未指定则在数据目录自动生成自签证书
    // （CN=主机名 + IP SAN）并持久化复用。--no-tls 关闭 TLS 走纯 http。
    let tls_certs = if tls_disabled {
        None
    } else {
        match ensure_tls_config(tls_cert.as_deref(), tls_key.as_deref()).await {
            Ok((cert_pem, key_pem, note)) => {
                tracing::info!(%note, "HTTPS (self-signed) enabled on {}", bind);
                Some((cert_pem, key_pem))
            }
            Err(e) => {
                tracing::warn!("TLS setup failed ({e}) — 继续仅 HTTP");
                None
            }
        }
    };

    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!("Relay server listening on {}", bind);

    {
        let state_clone = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(tokio::time::Duration::from_secs(300)).await;
                let now = Instant::now();
                let mut to_remove = Vec::new();
                {
                    let activity = state_clone.last_activity.read().await;
                    for (session_id, last) in activity.iter() {
                        if now.duration_since(*last) > tokio::time::Duration::from_secs(1800) {
                            to_remove.push(session_id.clone());
                        }
                    }
                }
                for session_id in to_remove {
                    reap_idle_session(&state_clone, &session_id, now).await;
                }

                // Reap stale download sinks (>5min no activity).
                // Dropping the sender ends the agent's push / the get_handler
                // streaming task, so orphaned downloads can't leak forever.
                // Uses last_activity (refreshed per chunk) so a legitimately
                // slow-but-progressing transfer isn't reaped mid-stream.
                {
                    let mut ds = state_clone.download_streams.write().await;
                    let stale: Vec<String> = ds.iter()
                        .filter(|(_, s)| now.duration_since(s.last_activity) > std::time::Duration::from_secs(300))
                        .map(|(k, _)| k.clone())
                        .collect();
                    for k in stale {
                        ds.remove(&k);
                    }
                }

                // 升级状态周期收敛（MYS-2425 阶段3）：终结态留一个窗口供
                // 界面展示结论，非终结态过期即清（agent 崩在换机中途时不会
                // 再有结束帧）。agent 断线本身**不**清状态——换机的正常路径
                // 就是断开重连。
                let gone: Vec<String> = {
                    let sessions = state_clone.sessions.list_sessions().await;
                    let live: std::collections::HashSet<String> =
                        sessions.into_iter().map(|(sid, _)| sid).collect();
                    let upgrades = state_clone.agent_upgrades.read().await;
                    upgrades
                        .keys()
                        .filter(|sid| !live.contains(*sid))
                        .cloned()
                        .collect()
                };
                crate::relay::ws::sweep_stale_upgrades(&state_clone, &gone).await;

                // 网页代理周期清理（MYS-2383 阶段2）：过期 ticket + 已无消费者的
                // 在途网页请求。正常路径由请求守卫清理，这里是兜底（进程被
                // 拖慢 / 任务被 abort 时不会留下永久条目）。
                let (tickets, streams) = state_clone.web_proxy.sweep().await;
                if tickets > 0 || streams > 0 {
                    tracing::debug!(
                        tickets,
                        streams,
                        "web proxy: swept expired tickets / orphaned requests"
                    );
                }

                // 网页映射 v2 周期清理（MYS-2383 阶段6）：过期映射 + 已无对应
                // 映射的运行时（连接池/信号量）。正常路径由会话清理负责，这里是
                // 兜底。
                let maps = state_clone.web_maps.sweep();
                if maps > 0 {
                    tracing::debug!(maps, "web map: swept expired mappings");
                }
                state_clone
                    .web_map_runtimes
                    .retain_only(|id| state_clone.web_maps.contains(id));
            }
        });
    }

    // 单端口 serve：有 TLS 证书则 https，否则 http。
    if let Some((cert_pem, key_pem)) = tls_certs {
        crate::tlsutil::install_rustls_provider();
        let config = axum_server::tls_rustls::RustlsConfig::from_pem(
            cert_pem.into_bytes(),
            key_pem.into_bytes(),
        )
        .await?;
        let listener = listener.into_std()?;
        axum_server::from_tcp_rustls(listener, config)
            .serve(app.into_make_service())
            .await?;
    } else {
        axum::serve(listener, app).await?;
    }

    Ok(())
}

/// 解析 TLS 证书材料：显式路径优先；否则生成/复用自签证书。
/// 返回 (cert_pem, key_pem, 说明)。
async fn ensure_tls_config(
    cert_path: Option<&str>,
    key_path: Option<&str>,
) -> anyhow::Result<(String, String, String)> {
    // 用户显式提供证书：两个都要有且可读。
    if cert_path.is_some() || key_path.is_some() {
        let (c, k) = match (cert_path, key_path) {
            (Some(c), Some(k)) => (c, k),
            _ => anyhow::bail!("--tls-cert 与 --tls-key 需成对提供"),
        };
        let cert = tokio::fs::read_to_string(c).await?;
        let key = tokio::fs::read_to_string(k).await?;
        return Ok((cert, key, format!("using certs at {c} / {k}")));
    }

    // 自签证书：持久化在 ~/.shell-remote/self-signed/，存在即复用。
    let dir = std::path::PathBuf::from(
        std::env::var("HOME").unwrap_or_else(|_| ".".to_string()),
    )
    .join(".shell-remote")
    .join("self-signed");
    tokio::fs::create_dir_all(&dir).await?;
    let cert_file = dir.join("relay-cert.pem");
    let key_file = dir.join("relay-key.pem");
    if let (Ok(c), Ok(k)) = (
        tokio::fs::read_to_string(&cert_file).await,
        tokio::fs::read_to_string(&key_file).await,
    ) {
        if !c.is_empty() && !k.is_empty() && c.contains("BEGIN CERTIFICATE") {
            return Ok((c, k, format!("reusing {}", cert_file.display())));
        }
    }

    // 生成新证书：SAN 覆盖 本机主机名 + 全部本机 IP（v4/v6）,
    // 浏览器对自签证书的告警与 SAN 匹配与否无关（仍需手动信任）,
    // 但 IP SAN 能让某些客户端（curl --cacert 等）校验通过。
    let mut san_hosts: Vec<String> = vec!["localhost".to_string()];
    if let Ok(h) = hostname_or_empty() {
        if !h.is_empty() {
            san_hosts.push(h);
        }
    }
    if let Ok(ips) = local_ip_addrs() {
        for ip in ips {
            san_hosts.push(ip);
        }
    }
    let signed = generate_self_signed(&san_hosts)?;
    let cert_pem = signed.cert.pem();
    let key_pem = signed.key_pair.serialize_pem();
    tokio::fs::write(&cert_file, &cert_pem).await?;
    tokio::fs::write(&key_file, &key_pem).await?;
    Ok((cert_pem, key_pem, format!("generated {}", cert_file.display())))
}

/// 主机名：优先 /etc/hostname（Linux），失败退回 `hostname` 命令
/// （macOS/Windows）。拿不到返回 Err——SAN 只少一项，不影响证书生成。
fn hostname_or_empty() -> Result<String, ()> {
    if let Ok(s) = std::fs::read_to_string("/etc/hostname") {
        let t = s.trim().to_string();
        if !t.is_empty() {
            return Ok(t);
        }
    }
    let out = std::process::Command::new("hostname")
        .output()
        .map_err(|_| ())?;
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if t.is_empty() { Err(()) } else { Ok(t) }
}

/// 本机非回环 IPv4 地址（best-effort；失败返回空表）。
/// 本机 IPv4 列表（Linux ip / hostname -I；macOS ifconfig；Windows ipconfig）。
/// 拿不到返回空——SAN 只少几项 IP，不影响证书生成。
fn local_ip_addrs() -> Result<Vec<String>, ()> {
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg("ip -4 addr show scope global 2>/dev/null | grep -oE 'inet[[:space:]]+[0-9]+(\\.[0-9]+){3}' | awk '{print $2}' || hostname -I 2>/dev/null")
        .output()
        .map_err(|_| ())?;
    let s = String::from_utf8_lossy(&out.stdout);
    let ips: Vec<String> = s
        .split_whitespace()
        .filter(|t| t.parse::<std::net::Ipv4Addr>().is_ok())
        .map(|t| t.to_string())
        .collect();
    if !ips.is_empty() {
        return Ok(ips);
    }
    // 兜底：hostname -I / ipconfig 解析（Windows 无 sh 时上面已失败）。
    if let Ok(out) = std::process::Command::new("ipconfig").output() {
        let s = String::from_utf8_lossy(&out.stdout);
        let re_ips: Vec<String> = s
            .split_whitespace()
            .filter(|t| {
                let t = t.trim_end_matches(',');
                t.parse::<std::net::Ipv4Addr>().is_ok()
            })
            .map(|t| t.trim_end_matches(',').to_string())
            .collect();
        if !re_ips.is_empty() {
            return Ok(re_ips);
        }
    }
    Ok(Vec::new())
}

fn generate_self_signed(san_hosts: &[String]) -> anyhow::Result<rcgen::CertifiedKey> {
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, san_hosts.first().cloned().unwrap_or_else(|| "shell-remote".into()));
    params.distinguished_name = dn;
    // 长有效期：自签证书仅服务本机浏览器“高级→继续访问”的场景。
    params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(3650);
    params.subject_alt_names = san_hosts.iter().map(|h| {
        if let Ok(ip) = h.parse::<std::net::IpAddr>() {
            SanType::IpAddress(ip)
        } else {
            SanType::DnsName(h.clone().try_into().unwrap_or_else(|_| "localhost".try_into().unwrap()))
        }
    }).collect();
    let key_pair = KeyPair::generate()?;
    Ok(rcgen::CertifiedKey {
        cert: params.self_signed(&key_pair)?,
        key_pair,
    })
}

// Windows 下 std::process::Command "sh" 不存在——rcgen 本身跨平台,
// 只有 local_ip_addrs 的 shell 探测需要分支。
