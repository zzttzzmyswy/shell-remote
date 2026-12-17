//! Exercise the production router (including CORS and the static-file fallback).
use reqwest::{Client, Method, Response};
use serde_json::{json, Value};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Relay {
    child: Child,
    _home: tempfile::TempDir,
    client: Client,
    url: String,
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Relay {
    async fn start() -> Self {
        let home = tempfile::tempdir().unwrap();
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_shell-remote"))
            .args([
                "relay",
                "--bind",
                &addr.to_string(),
                "--no-tls",
                "--auth",
                "test-password",
            ])
            .current_dir(home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let relay = Self {
            child,
            _home: home,
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            url: format!("http://{addr}/agent/mcp"),
        };
        for _ in 0..100 {
            if relay.client.get(&relay.url).send().await.is_ok() {
                return relay;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("relay did not start");
    }

    async fn post(&self, body: Value) -> Response {
        self.client
            .post(&self.url)
            .header("x-auth", "test-password")
            .json(&body)
            .send()
            .await
            .unwrap()
    }
}

async fn rpc(response: Response) -> Value {
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/json");
    response.json().await.unwrap()
}

#[tokio::test]
async fn streamable_lifecycle() {
    let r = Relay::start().await;
    for (offered, expected) in [
        ("2025-03-26", "2025-03-26"),
        ("2025-06-18", "2025-06-18"),
        ("2025-11-25", "2025-11-25"),
        ("unknown", "2025-11-25"),
    ] {
        let request = json!({
            "jsonrpc":"2.0", "id":0, "method":"initialize",
            "params":{"protocolVersion":offered}
        });
        let init = rpc(r.post(request).await).await;
        assert_eq!(init["result"]["protocolVersion"], expected);
        assert_eq!(init["result"]["capabilities"]["tools"], json!({}));
    }
    for body in [
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":5,"result":{}}),
    ] {
        let res = r.post(body).await;
        assert_eq!(res.status(), 202);
        assert!(res.bytes().await.unwrap().is_empty());
    }
    let list = rpc(r
        .post(json!({"jsonrpc":"2.0","id":"list","method":"tools/list"}))
        .await)
    .await;
    assert_eq!(list["result"]["tools"][0]["name"], "shell_remote");
    let request = json!({
        "jsonrpc":"2.0", "id":1, "method":"tools/call",
        "params":{"name":"shell_remote","arguments":{"token":"invalid-token","cmd":"pwd"}}
    });
    let call = rpc(r.post(request).await).await;
    assert_eq!(call["error"]["code"], -32001);
    assert!(!call.to_string().contains("invalid-token"));
    let mut jobs = tokio::task::JoinSet::new();
    let relay = std::sync::Arc::new(r);
    for id in 0..16 {
        let r = relay.clone();
        jobs.spawn(async move {
            let res = rpc(r
                .post(json!({"jsonrpc":"2.0","id":id,"method":"ping"}))
                .await)
            .await;
            assert_eq!(res, json!({"jsonrpc":"2.0","id":id,"result":{}}));
        });
    }
    while let Some(job) = jobs.join_next().await {
        job.unwrap();
    }
}

#[tokio::test]
async fn auth_origin_and_preflight() {
    let r = Relay::start().await;
    for method in [Method::GET, Method::DELETE] {
        let res = r.client.request(method, &r.url).send().await.unwrap();
        assert_eq!(res.status(), 405);
        assert_eq!(res.headers()["allow"], "POST");
    }
    let origin = r.url.strip_suffix("/agent/mcp").unwrap();
    let res = r
        .client
        .request(Method::OPTIONS, &r.url)
        .header("origin", origin)
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "x-auth,content-type,accept,mcp-session-id,mcp-protocol-version",
        )
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());
    assert_eq!(res.headers()["access-control-allow-methods"], "*");
    assert_eq!(res.headers()["access-control-allow-headers"], "*");
    let body = json!({"jsonrpc":"2.0","method":"ping","id":7,"auth":"test-password"});
    let post = || r.client.post(&r.url).json(&body);
    let denied = post()
        .header("x-auth", "wrong-password")
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 401);
    let err: Value = denied.json().await.unwrap();
    assert_eq!(err["error"]["code"], -32001);
    assert!(!err.to_string().contains("-password"));
    assert_eq!(
        post()
            .header("origin", "https://other.invalid")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        post()
            .header("origin", origin)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        post()
            .header("mcp-protocol-version", "unsupported")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let ping = json!({"jsonrpc":"2.0","method":"ping","id":8});
    assert_eq!(
        r.client
            .post(&r.url)
            .json(&ping)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        r.client
            .post(&r.url)
            .query(&[("auth", "test-password")])
            .json(&ping)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(r.post(json!({})).await.status(), 400);
}

// A single SSE event may span multiple HTTP chunks.
async fn next_event(sse: &mut Response) -> String {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\n\n") {
        bytes.extend_from_slice(&sse.chunk().await.unwrap().unwrap());
    }
    String::from_utf8(bytes).unwrap()
}

#[tokio::test]
async fn legacy_sse_and_shared_quota() {
    let r = Relay::start().await;
    let mut sse = r
        .client
        .get(format!("{}/sse", r.url))
        .header("x-auth", "test-password")
        .send()
        .await
        .unwrap();
    assert_eq!(sse.status(), 200);
    let endpoint = next_event(&mut sse).await;
    let path = endpoint
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap();
    assert!(path.starts_with("/agent/mcp/messages?sessionId="));
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}});
    let url = sse.url().join(path).unwrap();
    let res = r
        .client
        .post(url)
        .header("x-auth", "test-password")
        .json(&init)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 202);
    let reply = next_event(&mut sse).await;
    assert!(reply.contains("2024-11-05"));
    let ping = json!({"jsonrpc":"2.0","method":"ping","id":8});
    let batch = rpc(r
        .post(json!([ping,{"jsonrpc":"2.0","method":"notifications/initialized"}]))
        .await)
    .await;
    assert_eq!(batch, json!([{"jsonrpc":"2.0","id":8,"result":{}}]));
    // One legacy initialization + two batch items leave 57 of 60 slots.
    for _ in 0..57 {
        assert_eq!(r.post(ping.clone()).await.status(), 200);
    }
    assert_eq!(r.post(ping).await.status(), 429);
}
