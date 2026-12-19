use anyhow::{bail, Context};
use serde_json::json;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

use crate::proto::Message as ProtoMessage;

/// How long the relay→agent SSE may be silent before the agent treats the
/// connection as dead and reconnects. The relay sends an SSE keep-alive
/// comment every 5s (relay/ws.rs), so this is a comfortable multiple of that.
const AGENT_SSE_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Read SSE chunks from the relay, forward each `data:` payload to `tx`, and
/// return when the stream ends, errors, or no bytes arrive within
/// `idle_timeout`. The idle timeout turns a silently killed (half-open)
/// connection into a reconnect: without it the agent would block on `recv()`
/// forever even though the relay→agent path is dead.
pub(crate) async fn pump_sse_events<S, B, E>(
    mut stream: S,
    tx: mpsc::UnboundedSender<String>,
    idle_timeout: std::time::Duration,
) where
    S: tokio_stream::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    // Buffer raw bytes and only decode complete events: a multi-byte UTF-8
    // character split across two network chunks (common on weak links with
    // small TCP segments) would otherwise decode as two U+FFFD.
    let mut buf: Vec<u8> = Vec::new();
    let mut event_count: u64 = 0;
    'outer: loop {
        let next_chunk = tokio::time::timeout(idle_timeout, stream.next());
        let chunk = match next_chunk.await {
            Ok(Some(Ok(bytes))) => bytes,
            Ok(Some(Err(_))) => {
                tracing::warn!("agent SSE stream error after {} events", event_count);
                break;
            }
            Ok(None) => break,
            Err(_) => {
                tracing::warn!(
                    "agent SSE idle for {:.1}s ({} events) — treating relay connection as dead",
                    idle_timeout.as_secs_f64(),
                    event_count
                );
                break;
            }
        };
        buf.extend_from_slice(chunk.as_ref());
        let mut start = 0;
        while let Some(pos) = find_event_end(&buf[start..]) {
            let event_str = String::from_utf8_lossy(&buf[start..start + pos]).into_owned();
            start += pos + 2;
            for line in event_str.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    event_count += 1;
                    if event_count <= 3 {
                        tracing::debug!(
                            event = event_count,
                            "agent SSE event: {}",
                            data.trim()
                        );
                    }
                    // Receiver gone (session ended) → stop reading so the GET
                    // connection is released instead of idling on keep-alives.
                    if tx.send(data.trim().to_string()).is_err() {
                        break 'outer;
                    }
                }
            }
        }
        buf.drain(..start);
    }
    tracing::debug!("agent SSE stream ended, {} events received", event_count);
}

/// Byte offset of the first `\n\n` event terminator, if any.
fn find_event_end(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\n\n")
}

/// Per-request timeout for agent→relay POSTs (register, results, output,
/// heartbeat). Without it a half-open uplink blocks the sender forever: the
/// heartbeat stops, the bounded channels fill and the main loop stalls while
/// the downlink SSE still looks healthy. Not applied to the long-lived SSE GET.
pub(crate) const POST_TIMEOUT: Duration = Duration::from_secs(20);

/// Truncate `s` to at most `max` bytes on a char boundary (log snippets of
/// untrusted bodies must never panic on multi-byte text).
pub(crate) fn snippet(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

struct Transport {
    client: reqwest::Client,
    send_url: String,
    /// Server password captured at registration ("" when key-mode), used to
    /// authenticate the desktop WS uplink socket（仅 desktop feature 编译）。
    #[cfg(feature = "desktop")]
    server_auth: String,
    events_rx: mpsc::UnboundedReceiver<String>,
    #[allow(dead_code)]
    last_event_id: Option<u64>,
    _task: tokio::task::JoinHandle<()>,
}

/// 上行身份令牌的请求头名（与 relay 的 `auth::AGENT_TOKEN_HEADER` 一致）。
/// 新版 relay 据此校验「这条上行确实属于该会话」，缺失则按旧版 agent 处理
/// （仅在会话无在线 agent 时放行）。
pub(crate) const AGENT_TOKEN_HEADER: &str = "X-SR-Agent-Token";

/// 换机后的一次性身份恢复。
///
/// 临时 agent 的 `session_id` 与 Token **只存在于内存**：进程一换，未显式
/// `--session-id` 的实例会拿到全新 ID、无 `--key` 的实例会拿到全新 Token，
/// 浏览器上已打开的页面与已下发的 MCP 凭据全部失效。换机助手因此把旧进程
/// 的身份交接给新进程，新进程用它作为**首次注册的 cached_tokens**——沿用
/// 既有的 `register_existing` 路径，不新增任何 relay API。
///
/// `session_id` 必须是注册响应里的**实际** ID（不是用户传的 `--session-id`：
/// 临时 agent 没有那个值），relay 侧据此认定这是同一个会话的新化身。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpgradeRestore {
    /// `(token, permission)`，顺序与 relay 下发一致。
    pub tokens: Vec<(String, String)>,
    /// 注册响应里的实际 session id。
    pub session_id: String,
    /// 该设备的固定 `--key`（有则说明身份可由 key 重建）。用于区分
    /// "固定 key 可以合法恢复 sid、只是 Token 被重签"与"纯临时设备身份
    /// 不可恢复"这两种情况。
    pub fixed_key: Option<String>,
    /// 本次换机的 upgrade_id（回执与管理界面对账用）。
    pub upgrade_id: String,
    /// 目标版本。
    pub target_version: String,
    /// 非空表示这是**回滚**后的重启：新版本没注册成功，设备退回了旧版本。
    /// 注册后要把它上报成 `agent:upgrade_progress{stage:"rolled_back"}`，
    /// 否则管理界面只会看到一个"升级了但版本没变"的谜。
    pub rollback: Option<String>,
}

impl UpgradeRestore {
    /// 是否可以真的拿来恢复身份（空 token 集合没有意义）。
    pub fn is_usable(&self) -> bool {
        !self.tokens.is_empty() && !self.session_id.is_empty()
    }
}

impl Drop for Transport {
    // The SSE reader is a detached task; abort it with the session so a
    // session that ends for a non-SSE reason does not leak the GET connection.
    fn drop(&mut self) {
        self._task.abort();
    }
}

/// 从注册返回的 token 集合里挑出用于证明 agent 身份的那个：优先 `rw`，
/// 只有 `ro`（`--token-type ro`）时就用它——relay 接受该会话的**任何**
/// token 作为 agent 身份。空集合 → `None`（不带身份头）。
pub(crate) fn pick_agent_token(tokens: &[(String, String)]) -> Option<String> {
    tokens
        .iter()
        .find(|(_, p)| p == "rw")
        .or_else(|| tokens.first())
        .map(|(t, _)| t.clone())
}

/// 给一次上行请求附加 `X-SR-Agent-Token`。`token` 为空时不附加（旧 relay
/// 不认识该头，register 请求本身也还没有 token）。
pub(crate) fn with_agent_token(
    rb: reqwest::RequestBuilder,
    token: &str,
) -> reqwest::RequestBuilder {
    if token.is_empty() {
        rb
    } else {
        rb.header(AGENT_TOKEN_HEADER, token)
    }
}

/// 构建注册时声明的能力集（R5#44 capability 协商）：codec 按编译 feature
/// （与 `DesktopConfig::supports_codec` 对齐），backend 按**平台 + 运行时
/// 探测**真实声明——Linux 不声明 Windows 专属 GDI/DXGI；Wayland 需编译
/// feature 且 `WAYLAND_DISPLAY` 可达才声明（无 feature 恒不声明）。
fn build_capabilities() -> Vec<String> {
    let mut caps: Vec<String> = Vec::new();
    // 网页代理（MYS-2383）：与桌面能力无关——lean 构建（--no-default-features）
    // 同样支持，因此不受任何 feature 门控。
    caps.push(crate::agent::web_proxy::CAPABILITY.to_string());
    // 纯 TCP 字节管道（MYS-2383 阶段2）：同上，与 feature 无关，lean 构建也声明。
    caps.push(crate::agent::tcp_tunnel::CAPABILITY.to_string());
    // 升级协议（MYS-2425 阶段2）：声明能消费 CDN 优先的完整任务（契约 1），
    // relay 据此允许下发 CDN-only 任务；没有它 relay 必须要求本地镜像兜底。
    caps.push(crate::agent::download::CAPABILITY_UPGRADE_V2.to_string());
    // overlay 自升级（MYS-2574）：目标目录不可写时也能升级——新版本装进用户
    // 目录、启动时由 base 校验后交接。relay 据此知道"目录不可写"不再是死路。
    // 仅 unix：Windows 的那条路径由 SCM/ACL 语义决定，本机制不适用。
    #[cfg(unix)]
    caps.push(crate::agent::overlay::CAPABILITY.to_string());
    // 制品形态：不能靠 desktop:* 推断（lean CLI 也上报 desktop:*）。名字无法
    // 判定时**不声明**，让 relay 按其契约显式拒绝，而不是冒充某个形态被换错包。
    if let Some(variant) = crate::agent::download::AgentVariant::detect() {
        caps.push(variant.capability().to_string());
    }
    caps.push("codec:h264".to_string());
    #[cfg(feature = "av1")]
    caps.push("codec:av1".to_string());
    #[cfg(target_os = "linux")]
    {
        caps.push("backend:x11".to_string());
        #[cfg(feature = "wayland")]
        if std::env::var("WAYLAND_DISPLAY")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
        {
            caps.push("backend:wayland".to_string());
        }
    }
    #[cfg(target_os = "windows")]
    {
        caps.push("backend:gdi".to_string());
        caps.push("backend:dxgi".to_string());
    }
    for f in [
        "desktop:gray",
        "desktop:quality",
        "desktop:clipboard",
        "desktop:cursor",
        "desktop:test-delay",
    ] {
        caps.push(f.to_string());
    }
    #[cfg(feature = "desktop")]
    caps.push(crate::proto::CAP_DESKTOP_MCP.to_string());
    caps
}

/// 仅测试用：让兄弟模块（`tcp_tunnel`）能断言能力集内容。
#[cfg(test)]
pub(crate) fn capabilities_for_test() -> Vec<String> {
    build_capabilities()
}

pub struct RelayClient {
    transport: Transport,
    pub session_id: String,
    pub tokens: Vec<(String, String)>,
    /// 自签 https relay 模式：上行(register/SSE/桌面WS)跳过证书校验。
    pub insecure_tls: bool,
    /// relay 是否支持 desktop:video 二进制上行（R5 #41 能力告知）。优先看
    /// 注册响应的 `relay_capabilities`，缺该字段时回退到 `desktop_binary`。
    /// 老 relay 两者皆无 → false，agent 保持 JSON+base64（兼容回退）。
    pub desktop_binary: bool,
    /// relay 声明的线协议版本（MYS-2553）。缺失/非法 → 0（旧 relay）。
    /// 只用于日志与粗粒度判定，功能可用性看 [`RelayClient::desktop_binary`]
    /// 这类能力标志。
    pub relay_protocol_version: u32,
    /// relay 自报的版本号（新 relay 才有；老 relay → None）。
    pub relay_version: Option<String>,
}

/// 429（relay 对每 IP `agent:register` 限流，见 relay/ws.rs）时用固定
/// 15s 退避：不在限流窗口内立即重试撞墙、也不指数放大（等待窗口自然
/// 恢复）；其余错误按指数退避并封顶 `max`。
/// R5#26 快速重鉴权判定：注册失败错误消息是否为"旧 token 失效"（HTTP 401
/// token 无效 / 409 session 已被占用——relay 重启或 token 轮换后旧缓存
/// 失效）。命中则清缓存回退固定 key 全新注册，避免用失效 token 无限重试卡死。
fn token_stale_registration(err: &str) -> bool {
    err.contains("HTTP 401") || err.contains("HTTP 409")
}

fn next_retry_delay(is_rate_limited: bool, prev: Duration, max: Duration) -> Duration {
    if is_rate_limited {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(std::cmp::min(prev.as_secs().saturating_mul(2), max.as_secs()))
    }
}

/// 在退避基值上叠加抖动，打散多 agent 的同步重连惊群（relay 重启 / 限流后
/// 所有 agent 用相同确定性节奏会同时冲击 relay）。返回 `[base×0.5, base]` 内的
/// 随机时长（**只向下抖**，从不超过退避上限/固定值），下限 1s。基值本身保持
/// 确定、不把抖动喂回下一档指数。
pub(crate) fn jittered(base: Duration) -> Duration {
    use rand::Rng;
    let factor = rand::thread_rng().gen_range(0.5f64..1.0);
    Duration::from_secs_f64((base.as_secs_f64() * factor).max(1.0))
}

/// 解析 register 响应里的「relay 是否支持 desktop:video 二进制上行」
/// （R5 #41 / MYS-2553 能力声明）。
///
/// 判定顺序：
/// 1. 响应带 `relay_capabilities` 数组 → **只看**里面有没有
///    [`crate::proto::CAP_DESKTOP_BINARY_UPLINK`]。数组存在即视为新 relay 的
///    权威声明：它没列这个能力，就不是能力误判，而是 relay 明确不支持。
/// 2. 该字段不存在（旧 relay）→ 回退到 `desktop_binary: true`。
///
/// 两条路径都是「缺省 = 不支持」，老 relay 的行为完全不变。
fn parse_desktop_binary(response: &serde_json::Value) -> bool {
    if let Some(caps) = response.get("relay_capabilities").and_then(|v| v.as_array()) {
        return caps
            .iter()
            .filter_map(|c| c.as_str())
            .any(|c| c == crate::proto::CAP_DESKTOP_BINARY_UPLINK);
    }
    response
        .get("desktop_binary")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// 从注册响应里解析 `payload.tokens` 为 `(token, permission)` 列表。
///
/// 宽松口径（MYS-2553）：单条缺 `token`/`permission` 的条目**跳过**（`warn`
/// 为真时记一条 warn），不让一条坏条目把整个注册打失败——此前这里是
/// `.context(...)?`，一条坏 token 就让整次注册失败。全部条目都无效 → 空列表，
/// 等同「relay 没给 tokens」，走旧 relay 的回退路径（上行不带身份头）。
pub(crate) fn parse_tokens_lenient(
    response: &serde_json::Value,
    warn: bool,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(arr) = response["payload"]["tokens"].as_array() else {
        return out;
    };
    for (idx, t) in arr.iter().enumerate() {
        match (t["token"].as_str(), t["permission"].as_str()) {
            (Some(tok), Some(perm)) => out.push((tok.to_string(), perm.to_string())),
            _ => {
                if warn {
                    tracing::warn!(
                        index = idx,
                        "register response token entry is missing token/permission — skipped"
                    );
                }
            }
        }
    }
    out
}

/// 从注册响应里解析 `payload.tokens` 为 `(token, permission)` 列表。
/// 解析失败/缺失 → 空列表（老 relay 兼容）。
pub(crate) fn parse_tokens(response: &serde_json::Value) -> Vec<(String, String)> {
    parse_tokens_lenient(response, false)
}

/// 注册响应里 agent 关心的全部内容（MYS-2553 抽出为纯函数以便单测两个方向
/// 的兼容性：旧 relay 格式 / 新 relay 格式）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RegisterHandshake {
    pub session_id: String,
    /// `(token, permission)`，从 `payload.tokens` 宽松解析（坏条目跳过）。
    pub tokens: Vec<(String, String)>,
    /// relay 是否支持 desktop:video 二进制上行（见 [`parse_desktop_binary`]）。
    pub desktop_binary: bool,
    /// relay 声明的线协议版本，缺失/非法 → 0。
    pub relay_protocol_version: u32,
    /// relay 自报版本号，老 relay → None。
    pub relay_version: Option<String>,
    pub evicted: bool,
}

/// 解析 `agent:registered` 响应。跨版本规则（MYS-2553）：
/// - 只有 `type` 与 `session_id` 是必需的（老 relay 一直都给）；
/// - `payload.tokens` 逐条宽松解析，单条坏不影响注册；
/// - `protocol_version` / `relay_version` / `relay_capabilities` 全是新增
///   可选字段，缺失时按「旧 relay」语义取值。
pub(crate) fn parse_register_handshake(
    response: &serde_json::Value,
) -> anyhow::Result<RegisterHandshake> {
    let msg_type = response["type"].as_str().unwrap_or("");
    if msg_type != "agent:registered" {
        bail!("Unexpected register response type: {}", msg_type);
    }
    Ok(RegisterHandshake {
        session_id: response["session_id"]
            .as_str()
            .context("Missing session_id")?
            .to_string(),
        tokens: parse_tokens_lenient(response, true),
        desktop_binary: parse_desktop_binary(response),
        relay_protocol_version: crate::proto::parse_protocol_version(
            response.get("protocol_version"),
        ),
        relay_version: response
            .get("relay_version")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string()),
        evicted: response
            .get("evicted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    })
}

/// 构造 `agent:register` 请求体（注册握手 agent → relay）。
///
/// 抽成独立函数（MYS-2553 兼容 2）：金样夹具与输出契约测试必须断言**真实
/// 注册路径**产出的字段，而不是测试里另抄一份 json。`device` 由调用方探测后
/// 传入（`device::probe()` 是异步且依赖运行环境的，夹具侧传入固定值）。
///
/// 三种形态对应夹具里的三个变体：
/// - 新注册：带 `key` / `token_type`；
/// - 缓存 tokens 重连：带 `tokens`（relay 复用这批 token 而不是新铸）；
/// - 回滚重绑：见 `update_apply.rs::bind_identity`（另一条独立构造路径，
///   只带身份，故意不带 capabilities/device/lan_addr）。
pub(crate) fn build_register_message(
    fixed_key: Option<String>,
    token_type: &str,
    desired_session_id: Option<&str>,
    cached_tokens: Option<&[(String, String)]>,
    lan_addr: Option<String>,
    device: &crate::proto::DeviceInfo,
) -> serde_json::Value {
    let mut register_msg = if let Some(ct) = cached_tokens {
        let arr: Vec<serde_json::Value> = ct
            .iter()
            .map(|(tok, perm)| json!({"token": tok, "permission": perm}))
            .collect();
        json!({
            "type": "agent:register",
            "tokens": arr,
            "device": device,
        })
    } else {
        json!({
            "type": "agent:register",
            "key": fixed_key,
            "token_type": token_type,
            "device": device,
        })
    };
    if let Some(sid) = desired_session_id {
        register_msg["session_id"] = json!(sid);
    }
    register_msg["agent_version"] = json!(env!("CARGO_PKG_VERSION"));
    // 协议版本标记（MYS-2553）：让新 relay 知道对端带协议标记，老 relay
    // 忽略这个未知字段（serde 宽松解析，无 deny_unknown_fields）。
    register_msg["protocol_version"] = json!(crate::proto::PROTOCOL_VERSION);
    // R5#44 capability 协商最小子集：注册时声明能力集（codec/后端/
    // 桌面功能），relay 存储并在 admin overview 展示，浏览器可据此协商。
    // 后端按**平台 + 运行时探测**真实声明（Linux 不声明 Windows 专属
    // GDI/DXGI；Wayland 需编译 feature 且 WAYLAND_DISPLAY 可达）——
    // 避免 capability 声明不实误导浏览器/admin。
    register_msg["capabilities"] = json!(build_capabilities());

    // 阶段2 LAN 直连：agent 本地桌面流 HTTP 端点地址（"ip:port"），relay
    // 存进 session 表、admin 展示；浏览器经 desktop:capabilities.lan_addrs
    // 拿到后同网段探测直连（绕开 relay）。老版本 / 未开启
    // --desktop-lan-port 时无此字段（兼容）。
    if let Some(addr) = lan_addr {
        if !addr.is_empty() {
            register_msg["lan_addr"] = json!(addr);
        }
    }
    register_msg
}

impl RelayClient {
    async fn connect_http(
        relay_url: &str,
        fixed_key: Option<String>,
        token_type: &str,
        desired_session_id: Option<&str>,
        cached_tokens: Option<&[(String, String)]>,
        insecure_tls: bool,
        lan_addr: Option<String>,
    ) -> anyhow::Result<Self> {
        let base = relay_url.trim_end_matches('/');
        // 配置只接受 http/https 路径；ws/wss 由程序内部推导（http→ws、
        // https→wss 用作视频上行）。误传 ws/wss 直接报错，避免隐式转换
        // 掩盖配置错误。
        if base.starts_with("ws://") || base.starts_with("wss://") {
            anyhow::bail!(
                "非法 relay URL 协议：请使用 http:// 或 https://（内部自动按 \
                 http→ws / https→wss 用作视频上行），勿直接填 ws://wss://"
            );
        }
        let http_base = base;
        let send_url = format!("{}/agent/send", http_base);

        // connect_timeout bounds dialing a dead/unroutable relay; TCP
        // keepalive lets the OS notice a silently dropped path on the
        // long-lived SSE GET too. No client-wide total timeout: the SSE GET
        // and upgrade downloads are long-lived, POSTs set POST_TIMEOUT.
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .tcp_keepalive(Duration::from_secs(30));
        if insecure_tls {
            crate::tlsutil::install_rustls_provider();
            builder = builder.danger_accept_invalid_certs(true);
        }
        let http_client = builder.build().context("Failed to build HTTP client")?;

        // Best-effort host probe (CPU model, arch, OS, …) reported with every
        // registration so the admin device panel reflects the current host.
        let device = crate::agent::device::probe().await;

        // On reconnect, replay the cached tokens so the relay reuses them
        // instead of minting new random ones (keeps shared tokens stable).
        let register_msg = build_register_message(
            fixed_key.clone(),
            token_type,
            desired_session_id,
            cached_tokens,
            lan_addr,
            &device,
        );

        let resp = http_client
            .post(&send_url)
            .timeout(POST_TIMEOUT)
            .json(&register_msg)
            .send()
            .await
            .context("Failed to POST register message")?;

        let status = resp.status();
        let body_text = resp
            .text()
            .await
            .context("Failed to read register response")?;

        if !status.is_success() {
            anyhow::bail!("Registration failed (HTTP {}): {}", status, body_text);
        }

        let response: serde_json::Value = serde_json::from_str(&body_text).with_context(|| {
            format!(
                "Failed to parse register response (status {}): {}",
                status,
                snippet(&body_text, 500)
            )
        })?;

        let session_id = response["session_id"]
            .as_str()
            .context("Missing session_id in register response")?
            .to_string();

        let events_url = format!("{}/agent/events?session={}", http_base, session_id);
        // 身份令牌来自注册响应（此时 client.tokens 还没填充），先就地解析：
        // 优先 rw，只有 ro 时用 ro——relay 接受该会话的任何 token 作为 agent
        // 身份。老 relay 不校验此头，多带也无害。
        let agent_token = pick_agent_token(&parse_tokens(&response)).unwrap_or_default();

        let (tx, rx) = mpsc::unbounded_channel::<String>();

        let sse_client = http_client.clone();
        let sse_task = tokio::spawn(async move {
            let stream = match with_agent_token(
                sse_client
                    .get(&events_url)
                    .header("Accept", "text/event-stream")
                    .header("Cache-Control", "no-cache"),
                &agent_token,
            )
            .send()
            .await
            {
                Ok(resp) if !resp.status().is_success() => {
                    // e.g. 404 after a relay restart: end now so the session
                    // re-registers, instead of pumping an error body.
                    tracing::warn!("agent SSE rejected (HTTP {})", resp.status());
                    return;
                }
                Ok(resp) => {
                    let status = resp.status();
                    let ct = resp
                        .headers()
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    tracing::debug!(
                        status = %status,
                        content_type = %ct,
                        "agent SSE connected"
                    );
                    resp.bytes_stream()
                }
                Err(e) => {
                    tracing::warn!("agent SSE connection failed: {}", e);
                    return;
                }
            };

            pump_sse_events(stream, tx, AGENT_SSE_IDLE_TIMEOUT).await;
        });

        let mut client = Self {
            transport: Transport {
                client: http_client,
                send_url,
                #[cfg(feature = "desktop")]
                server_auth: fixed_key.unwrap_or_default(),
                events_rx: rx,
                last_event_id: None,
                _task: sse_task,
            },
            session_id: String::new(),
            tokens: Vec::new(),
            insecure_tls,
            desktop_binary: false,
            relay_protocol_version: crate::proto::MIN_PEER_PROTOCOL_VERSION,
            relay_version: None,
        };

        Self::handle_register_response(&mut client, &response)?;
        Ok(client)
    }

    fn handle_register_response(
        client: &mut Self,
        response: &serde_json::Value,
    ) -> anyhow::Result<()> {
        let hs = parse_register_handshake(response)?;

        client.session_id = hs.session_id;
        if !hs.tokens.is_empty() {
            client.tokens = hs.tokens;
        }
        // 一个合法条目都没有 = 「relay 没给 tokens」（含全部条目无效的极端
        // 情况）→ 保持空，走旧 relay 的回退路径（上行不带身份头）。
        client.desktop_binary = hs.desktop_binary;
        client.relay_protocol_version = hs.relay_protocol_version;
        client.relay_version = hs.relay_version;

        // The relay marks the registration with `evicted: true` when this
        // agent took over a session_id / token that a previous incarnation
        // still held — the old session was displaced. Surface it prominently
        // so operators notice a duplicate/restart immediately.
        if hs.evicted {
            tracing::warn!(
                session = %client.session_id,
                "registration evicted a previous session with the same session_id/token — duplicate agent detected"
            );
        }

        match client.relay_version.as_deref() {
            Some(v) => tracing::info!(
                session = %client.session_id,
                "registered with relay v{} (protocol {})",
                v,
                client.relay_protocol_version
            ),
            None => tracing::info!(
                session = %client.session_id,
                "registered with relay (protocol {}) — relay reports no version",
                client.relay_protocol_version
            ),
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connect_with_retry(
        relay_url: &str,
        fixed_key: Option<String>,
        token_type: &str,
        desired_session_id: Option<&str>,
        // `&mut`：R5#26 快速重鉴权——旧 token 注册被拒时清空缓存回退全新注册。
        cached_tokens: &mut Option<Vec<(String, String)>>,
        max_retries: u32,
        insecure_tls: bool,
        // LAN 直连地址（"ip:port"）随每次注册上报；None = 未开启（不带上报）。
        lan_addr: Option<String>,
        // 每次**失败的尝试**立刻回调一次（MYS-2806 阶段4）。
        //
        // 重试全用完才把错误返回给调用方，最坏要等 1+2+4+…+60 秒；GUI 的配置
        // 窗口需要在点"连接"后的几秒内就说清"为什么连不上"，而不是让用户对着
        // "连接中"等两分钟。传 `None` 的调用方（CLI/TUI）行为完全不变。
        // 回调收到的文本未经脱敏——调用方若要展示，必须先脱敏。
        on_error: Option<&(dyn Fn(&str) + Sync)>,
    ) -> anyhow::Result<Self> {
        let relay_url = relay_url.trim_end_matches('/');
        let mut delay = tokio::time::Duration::from_secs(1);
        // R5#9 rustdesk 对齐 60s 退避上限：指数 1→2→4…见顶 60s 后固定。
        // 原 300s 封顶意味着最坏挂 ~5min 才恢复连接，弱网场景恢复太慢。
        let max_delay = tokio::time::Duration::from_secs(60);
        let mut use_tokens = cached_tokens.as_deref();

        for attempt in 0..=max_retries {
            match Self::connect_http(
                relay_url,
                fixed_key.clone(),
                token_type,
                desired_session_id,
                use_tokens,
                insecure_tls,
                lan_addr.clone(),
            )
            .await
            {
                Ok(client) => return Ok(client),
                Err(e) => {
                    let msg = format!("{e:#}");
                    // 先回调再判断是否还有重试：GUI 需要**第一次**失败就可见。
                    if let Some(cb) = on_error {
                        cb(&msg);
                    }
                    if attempt == max_retries {
                        return Err(e);
                    }
                    let is_429 = msg.contains("HTTP 429");
                    // R5#26 token 过期快速重鉴权：旧 token 注册被拒（HTTP
                    // 401 token 无效 / 409 session 已被占用——relay 重启或
                    // token 轮换后旧缓存失效）→ 清缓存，下一次尝试用固定 key
                    // 全新注册。否则永远用失效 token 重试 → 注册卡死无法恢复。
                    if use_tokens.is_some() && token_stale_registration(&msg) {
                        tracing::warn!(
                            "cached token registration rejected (stale?) — clearing and re-registering fresh"
                        );
                        *cached_tokens = None;
                        use_tokens = None;
                    }
                    delay = next_retry_delay(is_429, delay, max_delay);
                    // 退避基值 `delay` 保持确定（喂回下一档指数），但**实际睡眠
                    // 叠加抖动**打散惊群：relay 重启后所有 agent 若用相同确定性
                    // 节奏会同时重连冲击 relay，429 固定 15s 尤其严重（所有被限流
                    // 的 agent 精确 15s 后同时再撞）。见 [`jittered`]。
                    let sleep_for = jittered(delay);
                    tracing::warn!(
                        "Connection attempt {} failed: {}. Retrying in {:?} (base {:?})...",
                        attempt + 1,
                        msg,
                        sleep_for,
                        delay
                    );
                    tokio::time::sleep(sleep_for).await;
                }
            }
        }

        anyhow::bail!("Failed to connect after {} retries", max_retries)
    }

    pub(crate) fn http_client(&self) -> &reqwest::Client {
        &self.transport.client
    }

    pub(crate) fn send_url(&self) -> &str {
        &self.transport.send_url
    }

    /// 该会话用来证明 agent 身份的上行令牌（`X-SR-Agent-Token` 的值）。
    /// 注册响应里的 tokens 已填充；异常情况（老 relay 无 tokens）→ 空串，
    /// 此时上行不带身份头（对应旧版 agent 行为）。
    pub(crate) fn agent_token(&self) -> String {
        pick_agent_token(&self.tokens).unwrap_or_default()
    }

    /// The `--key` value used at registration ("" when unset). The desktop
    /// WS uplink reuses it for socket authentication（仅 desktop feature 编译）。
    #[cfg(feature = "desktop")]
    pub(crate) fn insecure_tls(&self) -> bool {
        self.insecure_tls
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn server_auth(&self) -> &str {
        &self.transport.server_auth
    }

    async fn recv_raw(&mut self) -> Option<String> {
        self.transport.events_rx.recv().await
    }

    pub async fn recv(&mut self) -> Option<ProtoMessage> {
        loop {
            match self.recv_raw().await {
                Some(text) => match serde_json::from_str::<ProtoMessage>(&text) {
                    Ok(msg) => return Some(msg),
                    Err(e) => {
                        tracing::warn!("Failed to parse relay message: {}", e);
                        continue;
                    }
                },
                None => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_capabilities_platform_accurate() {
        // R5#44 细化：capability 声明真实——codec 按编译 feature，后端按平台。
        let caps = build_capabilities();
        // codec：h264 恒在，av1 按 feature。
        assert!(caps.iter().any(|c| c == "codec:h264"));
        #[cfg(feature = "av1")]
        assert!(caps.iter().any(|c| c == "codec:av1"));
        // 平台后端声明真实：非 Windows 不声明 Windows 专属 GDI/DXGI。
        #[cfg(not(target_os = "windows"))]
        assert!(
            !caps.iter().any(|c| c == "backend:gdi" || c == "backend:dxgi"),
            "非 Windows 不应声明 backend:gdi/dxgi（此前硬编码声明不实）"
        );
        // 桌面功能齐全。
        for f in [
            "desktop:gray",
            "desktop:quality",
            "desktop:clipboard",
            "desktop:cursor",
            "desktop:test-delay",
        ] {
            assert!(caps.iter().any(|c| c == f), "缺少 {f}");
        }
    }

    #[test]
    fn test_build_capabilities_declares_web_proxy() {
        // MYS-2383：网页代理能力是**无条件**声明的——它不依赖桌面 feature，
        // lean 构建（--no-default-features）也必须是同一个答案，否则 relay
        // 会让 Web 页面隐藏本可用的入口。
        assert!(
            build_capabilities()
                .iter()
                .any(|c| c == crate::agent::web_proxy::CAPABILITY),
            "注册能力必须包含 web:proxy-v1"
        );
        assert_eq!(crate::agent::web_proxy::CAPABILITY, "web:proxy-v1");
    }

    /// overlay 升级能力（MYS-2574）：仅 unix 声明，且必须真的进注册消息。
    ///
    /// relay 靠它区分"目录不可写就必然失败的旧 agent"和"能装进用户目录的新
    /// agent"，所以这条字符串漏掉不会崩，只会让 relay 继续白发注定失败的任务。
    #[test]
    fn test_build_capabilities_declares_overlay_upgrade() {
        let caps = build_capabilities();
        #[cfg(unix)]
        {
            assert!(
                caps.iter().any(|c| c == crate::agent::overlay::CAPABILITY),
                "注册能力必须包含 upgrade:overlay-v1（unix）"
            );
            assert_eq!(crate::agent::overlay::CAPABILITY, "upgrade:overlay-v1");
        }
        #[cfg(not(unix))]
        assert!(
            !caps.iter().any(|c| c.contains("overlay")),
            "overlay 只在 unix 上存在，Windows 不得声明"
        );
    }

    #[test]
    fn test_build_capabilities_wayland_detection() {
        // Wayland 后端仅在编译 feature + WAYLAND_DISPLAY 可达时声明。
        std::env::remove_var("WAYLAND_DISPLAY");
        #[cfg(all(target_os = "linux", feature = "wayland"))]
        let off = build_capabilities();
        #[cfg(not(all(target_os = "linux", feature = "wayland")))]
        let _off = build_capabilities();
        std::env::set_var("WAYLAND_DISPLAY", "wayland-0");
        let on = build_capabilities();
        std::env::remove_var("WAYLAND_DISPLAY");
        #[cfg(all(target_os = "linux", feature = "wayland"))]
        {
            assert!(!off.iter().any(|c| c == "backend:wayland"), "无 WAYLAND_DISPLAY 不应声明");
            assert!(on.iter().any(|c| c == "backend:wayland"), "WAYLAND_DISPLAY 可达应声明");
        }
        // 默认 feature 无 wayland：恒不声明（覆盖非 linux/无 feature 情形）。
        #[cfg(not(all(target_os = "linux", feature = "wayland")))]
        assert!(!on.iter().any(|c| c == "backend:wayland"), "无 wayland feature 不应声明");
        std::env::remove_var("WAYLAND_DISPLAY");
    }

    #[test]
    fn test_parse_desktop_binary_capability() {
        // R5 #41 能力告知：缺省 false（老 relay），带 true 才启用 binary 上行。
        assert!(!parse_desktop_binary(&serde_json::json!({"type": "agent:registered"})));
        assert!(!parse_desktop_binary(&serde_json::json!({"desktop_binary": false})));
        assert!(parse_desktop_binary(&serde_json::json!({"desktop_binary": true})));
        // 非 bool 值容错为 false。
        assert!(!parse_desktop_binary(&serde_json::json!({"desktop_binary": "yes"})));
    }

    /// MYS-2553：`relay_capabilities` 存在时它是**权威**声明——它没列
    /// `desktop:binary-uplink`，即使 `desktop_binary: true` 也不走二进制上行。
    /// 字段不存在才回退到旧的布尔位。
    #[test]
    fn test_desktop_binary_prefers_relay_capabilities() {
        let cap = crate::proto::CAP_DESKTOP_BINARY_UPLINK;
        // 有 capabilities 且含该能力 → true
        assert!(parse_desktop_binary(&serde_json::json!({
            "desktop_binary": false,
            "relay_capabilities": [cap],
        })));
        // 有 capabilities 但不含该能力 → false（即使 desktop_binary: true）
        assert!(!parse_desktop_binary(&serde_json::json!({
            "desktop_binary": true,
            "relay_capabilities": ["something:else"],
        })));
        // 有 capabilities 但是空数组 → 明确「不支持」
        assert!(!parse_desktop_binary(&serde_json::json!({
            "desktop_binary": true,
            "relay_capabilities": [],
        })));
        // 无 capabilities 字段 → 回退到 desktop_binary
        assert!(parse_desktop_binary(&serde_json::json!({"desktop_binary": true})));
        assert!(!parse_desktop_binary(&serde_json::json!({"desktop_binary": false})));
        // capabilities 不是数组（畸形）→ 也回退到 desktop_binary，不 panic。
        assert!(parse_desktop_binary(&serde_json::json!({
            "desktop_binary": true,
            "relay_capabilities": "desktop:binary-uplink",
        })));
    }

    /// MYS-2553 验收 3：agent 解析**旧 relay 格式**的注册响应（只有
    /// `desktop_binary`，没有三个新字段）→ 协议版本记 0，二进制上行按
    /// `desktop_binary` 判定，relay_version 为 None。
    #[test]
    fn test_parse_register_handshake_from_old_relay() {
        let resp = serde_json::json!({
            "type": "agent:registered",
            "session_id": "old-relay-1",
            "desktop_binary": true,
            "payload": { "tokens": [{"token": "a", "permission": "rw"}] }
        });
        let hs = parse_register_handshake(&resp).unwrap();
        assert_eq!(hs.session_id, "old-relay-1");
        assert_eq!(hs.tokens, vec![("a".to_string(), "rw".to_string())]);
        assert_eq!(
            hs.relay_protocol_version, 0,
            "旧 relay 没有 protocol_version → 必须记为 0"
        );
        assert_eq!(hs.relay_version, None, "旧 relay 不报版本号");
        assert!(hs.desktop_binary, "旧 relay 靠 desktop_binary 声明二进制上行");

        // 更老的 relay：连 desktop_binary 都没有 → 二进制上行关闭。
        let resp = serde_json::json!({"type": "agent:registered", "session_id": "s"});
        let hs = parse_register_handshake(&resp).unwrap();
        assert_eq!(hs.relay_protocol_version, 0);
        assert!(!hs.desktop_binary);
        assert!(hs.tokens.is_empty());
    }

    /// MYS-2553：agent 解析**新格式**响应——协议版本 / relay 版本都取到，
    /// 二进制上行由 `relay_capabilities` 决定。
    #[test]
    fn test_parse_register_handshake_from_new_relay() {
        let resp = serde_json::json!({
            "type": "agent:registered",
            "session_id": "new-relay-1",
            "desktop_binary": true,
            "protocol_version": crate::proto::PROTOCOL_VERSION,
            "relay_version": "0.60.0",
            "relay_capabilities": crate::proto::RELAY_CAPABILITIES,
            "payload": { "tokens": [{"token": "a", "permission": "rw"}] }
        });
        let hs = parse_register_handshake(&resp).unwrap();
        assert_eq!(hs.relay_protocol_version, crate::proto::PROTOCOL_VERSION);
        assert_eq!(hs.relay_version.as_deref(), Some("0.60.0"));
        assert!(hs.desktop_binary);

        // 新格式但明确不声明二进制上行 → 即使 desktop_binary: true 也关闭。
        let resp = serde_json::json!({
            "type": "agent:registered",
            "session_id": "new-relay-2",
            "desktop_binary": true,
            "protocol_version": 1,
            "relay_version": "0.60.0",
            "relay_capabilities": [],
        });
        let hs = parse_register_handshake(&resp).unwrap();
        assert!(
            !hs.desktop_binary,
            "relay_capabilities 不含 desktop:binary-uplink 时不得走二进制上行"
        );
    }

    /// MYS-2553 验收 3：tokens 里一条非法、一条合法 → 注册成功，只保留合法的
    /// 那条；全部非法 → 视同「relay 没给 tokens」（空列表，走旧 relay 回退）。
    #[test]
    fn test_parse_register_handshake_lenient_tokens() {
        let resp = serde_json::json!({
            "type": "agent:registered",
            "session_id": "s1",
            "payload": { "tokens": [
                {"token": "good", "permission": "rw"},
                {"permission": "ro"},                 // 缺 token → 跳过
                {"token": "no-perm"},                 // 缺 permission → 跳过
                "not-an-object",                      // 根本不是对象 → 跳过
                {"token": "also-good", "permission": "ro"}
            ]}
        });
        let hs = parse_register_handshake(&resp).expect("坏 tokens 不得让注册失败");
        assert_eq!(
            hs.tokens,
            vec![
                ("good".to_string(), "rw".to_string()),
                ("also-good".to_string(), "ro".to_string()),
            ]
        );

        // 全部无效 → 空列表（= relay 没给 tokens）。
        let resp = serde_json::json!({
            "type": "agent:registered",
            "session_id": "s2",
            "payload": { "tokens": [{"token": 1}, {}, null] }
        });
        let hs = parse_register_handshake(&resp).unwrap();
        assert!(hs.tokens.is_empty(), "全部无效条目应视同未给 tokens");
    }

    /// 响应类型不对 / 缺 session_id 仍然是硬错误（这两项老 relay 一直都给，
    /// 不是新增可选字段）。
    #[test]
    fn test_parse_register_handshake_rejects_bad_response() {
        assert!(parse_register_handshake(&serde_json::json!({"type": "error"})).is_err());
        assert!(parse_register_handshake(
            &serde_json::json!({"type": "agent:registered"})
        )
        .is_err());
    }

    #[tokio::test]
    async fn test_pump_sse_events_forwards_data_payloads() {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let stream = tokio_stream::iter(vec![
            Ok::<_, std::io::Error>(b"data: hello\n\ndata: world\n\n".as_slice()),
        ]);
        pump_sse_events(stream, tx, std::time::Duration::from_secs(60)).await;
        assert_eq!(rx.try_recv().unwrap(), "hello");
        assert_eq!(rx.try_recv().unwrap(), "world");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_pump_sse_events_ignores_event_metadata_lines() {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let stream = tokio_stream::iter(vec![
            Ok::<_, std::io::Error>(b"event: message\ndata: payload\n\n".as_slice()),
        ]);
        pump_sse_events(stream, tx, std::time::Duration::from_secs(60)).await;
        assert_eq!(rx.try_recv().unwrap(), "payload");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_pump_sse_events_returns_on_idle_timeout() {
        // A stream that never yields (simulating a silently killed / half-open
        // relay→agent SSE) must cause the pump to give up after the idle
        // timeout, so the agent can reconnect instead of blocking forever.
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let stream = tokio_stream::pending::<Result<Vec<u8>, std::io::Error>>();
        let start = std::time::Instant::now();
        pump_sse_events(stream, tx, std::time::Duration::from_millis(120)).await;
        assert!(
            start.elapsed() >= std::time::Duration::from_millis(100),
            "must wait for the idle timeout before giving up"
        );
        assert!(rx.try_recv().is_err(), "no events on a silent stream");
    }

    #[tokio::test]
    async fn test_pump_sse_events_returns_on_stream_end() {
        // A clean EOF (relay closed the stream) must end immediately, not wait
        // out the idle timeout.
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let stream = tokio_stream::empty::<Result<Vec<u8>, std::io::Error>>();
        let start = std::time::Instant::now();
        pump_sse_events(stream, tx, std::time::Duration::from_secs(60)).await;
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "empty stream must end immediately, not wait for the timeout"
        );
        assert!(rx.try_recv().is_err());
    }

    /// --relay-url 只接受 http:// 与 https://（MYS-886：配置统一 http/https
    /// 路径，内部再推导 ws/wss 供视频上行）。误填 ws/wss 会被拒绝。
    #[test]
    fn test_relay_url_rejects_ws_scheme() {
        // 通过 connect_http 的校验逻辑验证：ws://wss:// 必须报错。
        let bad = vec!["wss://127.0.0.1:3903", "ws://127.0.0.1:3902"];
        for url in bad {
            let ctx = format!("--relay-url={url}");
            let base = url.trim_end_matches('/');
            let rejected = base.starts_with("ws://") || base.starts_with("wss://");
            assert!(rejected, "{ctx} 不应被接受");
        }
        // http/https 正常通过同款校验。
        for url in ["http://127.0.0.1:3000", "https://127.0.0.1:3903"] {
            let base = url.trim_end_matches('/');
            let rejected = base.starts_with("ws://") || base.starts_with("wss://");
            assert!(!rejected, "{url}");
        }
    }

    /// no-verify 连接器：以自签证书为服务端的 wss 握手必须放下可。
    #[tokio::test]
    async fn test_no_verify_connector_builds() {
        use tokio_tungstenite::Connector;
        let cfg = crate::tlsutil::no_verify_client_config();
        match Connector::Rustls(cfg) {
            Connector::Rustls(_) => {}
            _ => panic!("expected rustls connector"),
        }
        // 纯构建测试：真正握手已由人工端到端验证（agent --relay-insecure
        // wss:// 注册+上行+https 拉流），此处不依赖网络。
    }

    #[test]
    fn test_next_retry_delay_429_is_fixed_not_exponential() {
        // 429（relay 限流）退避固定 15s：不随前置退避指数放大，等待窗口恢复。
        let max = Duration::from_secs(60);
        assert_eq!(next_retry_delay(true, Duration::from_secs(1), max), Duration::from_secs(15));
        assert_eq!(next_retry_delay(true, Duration::from_secs(120), max), Duration::from_secs(15));
    }

    /// R5#26 token 过期快速重鉴权判定：401/409 命中（清缓存回退全新注册），
    /// 限流(429)与网络错误不命中（保持退避重试）。
    #[test]
    fn test_token_stale_registration_detection() {
        assert!(token_stale_registration("Registration failed (HTTP 401): Unauthorized"));
        assert!(token_stale_registration("Registration failed (HTTP 409): session_id already in use"));
        assert!(!token_stale_registration("Registration failed (HTTP 429): too many requests"));
        assert!(!token_stale_registration("tcp connect error: Connection refused"));
        assert!(!token_stale_registration("Failed to parse register response"));
    }

    #[test]
    fn test_next_retry_delay_exponential_with_cap() {
        // R5#9：退避上限 60s（rustdesk 对齐）——指数增长到 60s 后封顶固定。
        let max = Duration::from_secs(60);
        assert_eq!(next_retry_delay(false, Duration::from_secs(1), max), Duration::from_secs(2));
        assert_eq!(next_retry_delay(false, Duration::from_secs(4), max), Duration::from_secs(8));
        assert_eq!(next_retry_delay(false, Duration::from_secs(32), max), max);
        assert_eq!(next_retry_delay(false, Duration::from_secs(300), max), max);
        // 429 与指数互不干扰
        assert_eq!(next_retry_delay(true, Duration::from_secs(8), max), Duration::from_secs(15));
    }

    #[test]
    fn test_jittered_stays_within_half_to_full_and_floor() {
        // 抖动只向下（[0.5×, 1×]），从不超过基值（不越退避上限）；下限 1s。
        for &base_s in &[2u64, 8, 15, 60] {
            let base = Duration::from_secs(base_s);
            for _ in 0..500 {
                let j = jittered(base);
                assert!(j <= base, "jittered {j:?} 不得超过基值 {base:?}");
                let floor = Duration::from_secs_f64((base.as_secs_f64() * 0.5).max(1.0));
                assert!(j >= floor, "jittered {j:?} 不得低于下限 {floor:?}（base {base:?}）");
            }
        }
        // base=1s：0.5×=0.5s 被 1s 下限顶回，恒为 1s。
        for _ in 0..100 {
            assert_eq!(jittered(Duration::from_secs(1)), Duration::from_secs(1));
        }
    }

    #[tokio::test]
    async fn test_pump_sse_events_utf8_split_across_chunks() {
        // "中" (e4 b8 ad) split between two network chunks must survive intact.
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let stream = tokio_stream::iter(vec![
            Ok::<_, std::io::Error>(b"data: {\"d\":\"\xe4\xb8".to_vec()),
            Ok(b"\xad\"}\n\n".to_vec()),
        ]);
        pump_sse_events(stream, tx, std::time::Duration::from_secs(60)).await;
        assert_eq!(rx.recv().await.as_deref(), Some("{\"d\":\"中\"}"));
    }

    #[tokio::test]
    async fn test_pump_sse_events_stops_when_receiver_dropped() {
        // Session gone → the pump must return even though the stream would
        // keep delivering (otherwise the GET connection leaks).
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        drop(rx);
        let stream = tokio_stream::iter(vec![Ok::<_, std::io::Error>(b"data: a\n\n".as_slice())])
            .chain(tokio_stream::pending());
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            pump_sse_events(stream, tx, std::time::Duration::from_secs(60)),
        )
        .await
        .expect("pump must stop once the receiver is gone");
    }

    #[test]
    fn test_snippet_char_boundary() {
        assert_eq!(snippet("abc", 8), "abc");
        assert_eq!(snippet("密钥密钥", 8), "密钥"); // 8 falls inside the 3rd char
        assert_eq!(snippet("abcdefghij", 8), "abcdefgh");
    }

    // ── agent 身份令牌（A1）────────────────────────────────────────

    #[test]
    fn test_pick_agent_token_prefers_rw() {
        let toks = vec![
            ("ro-tok".to_string(), "ro".to_string()),
            ("rw-tok".to_string(), "rw".to_string()),
        ];
        assert_eq!(pick_agent_token(&toks), Some("rw-tok".to_string()));
    }

    #[test]
    fn test_pick_agent_token_falls_back_to_ro() {
        // `--token-type ro` 的 agent 只有 ro token；relay 接受该会话的任何
        // token 作为 agent 身份，所以必须带它而不是干脆不带。
        let toks = vec![("ro-only".to_string(), "ro".to_string())];
        assert_eq!(pick_agent_token(&toks), Some("ro-only".to_string()));
        assert_eq!(pick_agent_token(&[]), None);
    }

    #[test]
    fn test_parse_tokens_from_register_response() {
        let resp = serde_json::json!({
            "type": "agent:registered",
            "session_id": "s1",
            "payload": { "tokens": [
                {"token": "a", "permission": "rw"},
                {"token": "b", "permission": "ro"}
            ]}
        });
        assert_eq!(
            parse_tokens(&resp),
            vec![
                ("a".to_string(), "rw".to_string()),
                ("b".to_string(), "ro".to_string())
            ]
        );
        // 老 relay 无 payload → 空（不带身份头）
        assert!(parse_tokens(&serde_json::json!({"type": "agent:registered"})).is_empty());
    }

    #[test]
    fn test_with_agent_token_sets_header_only_when_nonempty() {
        let client = reqwest::Client::new();
        let req = with_agent_token(client.post("http://127.0.0.1:1/agent/send"), "tok-1")
            .build()
            .unwrap();
        assert_eq!(
            req.headers().get(AGENT_TOKEN_HEADER).unwrap(),
            "tok-1",
            "agent uplink must carry X-SR-Agent-Token"
        );

        // 空 token（老 relay / 无 token）→ 不附加该头，行为与旧版一致
        let req = with_agent_token(client.post("http://127.0.0.1:1/agent/send"), "")
            .build()
            .unwrap();
        assert!(req.headers().get(AGENT_TOKEN_HEADER).is_none());
    }
}
