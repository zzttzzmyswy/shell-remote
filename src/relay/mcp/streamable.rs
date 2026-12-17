//! Stateless MCP Streamable HTTP. No SSE session is allocated for a POST.
use super::{authorized, process_mcp_request, within_quota, SharedState, Transport};
use axum::{
    body::HttpBody,
    extract::{rejection::JsonRejection, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};

const VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

pub(super) fn negotiate(body: &Value) -> &str {
    body.pointer("/params/protocolVersion")
        .and_then(Value::as_str)
        .filter(|v| VERSIONS.contains(v))
        .unwrap_or(VERSIONS[0])
}

fn valid_origin(headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all("origin").iter();
    let Some(origin) = origins.next() else {
        return true;
    };
    let Some(host) = headers.get("host").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    // Matching Host alone would trust a DNS name rebound to a local HTTP relay.
    // Native clients omit Origin. Browser clients must match the authority and
    // use HTTPS (including TLS termination at a proxy) or a loopback HTTP URL.
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    let loopback = match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    origins.next().is_none()
        && (url.scheme() == "https" || (url.scheme() == "http" && loopback))
        && url.origin().ascii_serialization() == origin
        && origin
            .split_once("://")
            .is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host))
}

fn error(status: StatusCode, code: i32, message: &str) -> Response {
    (
        status,
        Json(json!({"jsonrpc":"2.0","id":null,"error":{"code":code,"message":message}})),
    )
        .into_response()
}

fn valid_message(body: &Value) -> bool {
    if body.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return false;
    }
    let id = body.get("id");
    if id.is_some_and(|v| !v.is_string() && !v.is_i64() && !v.is_u64()) {
        return false;
    }
    match body.get("method") {
        Some(Value::String(_)) => {
            body.get("result").is_none()
                && body.get("error").is_none()
                && body
                    .get("params")
                    .is_none_or(|p| p.is_object() || p.is_array())
        }
        None if id.is_some() => match (body.get("result"), body.get("error")) {
            (Some(_), None) => true,
            (None, Some(error)) => error["code"].is_i64() && error["message"].is_string(),
            _ => false,
        },
        _ => false,
    }
}

pub(crate) async fn streamable_handler(
    State(state): State<Arc<SharedState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    json: Result<Json<Value>, JsonRejection>,
) -> Response {
    if !valid_origin(&headers) {
        return error(StatusCode::FORBIDDEN, -32000, "Invalid origin");
    }
    let body = match json {
        Ok(Json(body)) => body,
        Err(e) => return error(e.status(), -32700, "Invalid JSON"),
    };
    let batch = body.is_array();
    let messages = match body {
        Value::Array(items) => items,
        single => vec![single],
    };
    if !within_quota(&state, &headers, messages.len().max(1)).await {
        return error(StatusCode::TOO_MANY_REQUESTS, -32000, "Too many requests");
    }
    // A batch has no top-level auth field. Never use one item's credentials for another.
    let auth_body = if batch { &Value::Null } else { &messages[0] };
    if !authorized(&state, &headers, &params, auth_body).await {
        return error(StatusCode::UNAUTHORIZED, -32001, "Invalid server password");
    }
    if let Some(v) = headers.get("mcp-protocol-version") {
        if !v
            .to_str()
            .is_ok_and(|v| VERSIONS.contains(&v) && (!batch || v == "2025-03-26"))
        {
            return error(
                StatusCode::BAD_REQUEST,
                -32600,
                "Unsupported protocol version",
            );
        }
    }
    if messages.is_empty() || !messages.iter().all(valid_message) {
        return error(StatusCode::BAD_REQUEST, -32600, "Invalid Request");
    }

    // No server-initiated requests: accept client responses and notifications
    // without dispatching commands or sending a JSON-RPC reply.
    let mut jobs = Vec::new();
    for message in messages {
        if message.get("method").is_none() || message.get("id").is_none() {
            continue;
        }
        let state = state.clone();
        let token = params.get("token").cloned();
        // Keep the timeout / pending_mcp cleanup alive if the HTTP peer disconnects.
        jobs.push(tokio::spawn(async move {
            process_mcp_request(&state, token, &message, Transport::Streamable).await
        }));
    }
    if jobs.is_empty() {
        return StatusCode::ACCEPTED.into_response();
    }
    let mut replies = Vec::new();
    for job in jobs {
        match job.await {
            Ok(Some(reply)) => replies.push(reply),
            _ => return error(StatusCode::INTERNAL_SERVER_ERROR, -32603, "Internal error"),
        }
    }
    let reply = if batch {
        Value::Array(replies)
    } else {
        replies.remove(0)
    };
    let response = Json(reply).into_response();
    if let Some(bytes) = response.body().size_hint().exact() {
        state.bandwidth.down.consume(bytes as usize);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_rebound_http_host_and_duplicate_origins() {
        let mut headers = HeaderMap::new();
        headers.insert("host", "untrusted.invalid".parse().unwrap());
        headers.insert("origin", "http://untrusted.invalid".parse().unwrap());
        assert!(!valid_origin(&headers));
        headers.insert("origin", "https://untrusted.invalid".parse().unwrap());
        assert!(valid_origin(&headers));
        headers.append("origin", "null".parse().unwrap());
        assert!(!valid_origin(&headers));
    }

    #[test]
    fn reject_malformed_responses_and_conflicting_fields() {
        for msg in [
            json!({"jsonrpc":"2.0","id":0,"method":"ping","result":{}}),
            json!({"jsonrpc":"2.0","id":0,"error":null}),
            json!({"jsonrpc":"2.0","id":0,"error":{"message":"missing code"}}),
            json!({"jsonrpc":"2.0","id":false,"method":"tools/call"}),
        ] {
            assert!(!valid_message(&msg), "{msg}");
        }
    }
}
