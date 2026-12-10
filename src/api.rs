use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url, redirect};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::message::{Reply, Target};

pub struct Api {
    http: Client,
    app_id: String,
    app_secret: String,
    api_base: Url,
    token_url: Url,
    token: Mutex<Option<CachedToken>>,
}

struct CachedToken {
    value: String,
    refresh_at: Instant,
    expires_at: Instant,
}

impl Api {
    pub fn new(
        app_id: String,
        app_secret: String,
        api_base: &str,
        token_url: &str,
    ) -> Result<Self> {
        ensure!(
            !app_id.is_empty() && app_id.bytes().all(|b| b.is_ascii_graphic()),
            "AppID 不能为空或包含无效字符"
        );
        ensure!(!app_secret.trim().is_empty(), "AppSecret 不能为空");
        let api_base = endpoint_url(api_base, &["https", "http"])
            .filter(|url| url.query().is_none())
            .context("无效的 API 基址")?;
        let token_url = endpoint_url(token_url, &["https", "http"]).context("无效的令牌端点")?;
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .redirect(redirect::Policy::none())
            .build()
            .map_err(|_| anyhow!("创建 HTTP 客户端失败"))?;
        Ok(Self {
            http,
            app_id,
            app_secret,
            api_base,
            token_url,
            token: Mutex::new(None),
        })
    }

    pub(crate) async fn access_token(&self) -> Result<String> {
        const OP: &str = "获取 access_token";
        // 持锁直到刷新完成；排队的调用者会重新检查同一份缓存。
        let mut cached = self.token.lock().await;
        let start = Instant::now();
        if let Some(token) = cached.as_ref().filter(|t| start < t.refresh_at) {
            return Ok(token.value.clone());
        }
        let request = self.http.post(self.token_url.clone()).json(&json!({
            "appId": self.app_id, "clientSecret": self.app_secret,
        }));
        let (status, body) = checked_json(OP, send(OP, request).await?).await?;
        let value = body["access_token"]
            .as_str()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()))
            .with_context(|| format!("{OP}: HTTP {status}, 无效的 access_token"))?;
        *cached = Some(
            CachedToken::from_response(start, value, &body["expires_in"], cached.as_ref())
                .with_context(|| format!("{OP}: HTTP {status}, 无效的 expires_in"))?,
        );
        Ok(value.to_owned())
    }

    pub(crate) async fn invalidate_token(&self, rejected: &str) {
        let mut cached = self.token.lock().await;
        if cached.as_ref().is_some_and(|t| t.value == rejected) {
            *cached = None;
        }
    }

    pub(crate) async fn gateway_url(&self) -> Result<String> {
        const OP: &str = "查询 gateway";
        let url = self.route(&["gateway", "bot"])?;
        let response = self.authorized(OP, self.http.get(url)).await?;
        let (status, body) = checked_json(OP, response).await?;
        let gateway = body["url"]
            .as_str()
            .and_then(|s| endpoint_url(s, &["wss", "ws"]))
            .with_context(|| format!("{OP}: HTTP {status}, 无效的 WebSocket 地址"))?;
        Ok(gateway.into())
    }

    pub(crate) async fn send_reply(&self, reply: &Reply) -> Result<()> {
        const OP: &str = "发送回复";
        let request = self.message_request(&reply.target)?.json(&json!({
            "msg_type": 0, "msg_id": reply.msg_id, "msg_seq": 1, "content": reply.content,
        }));
        let response = self.authorized(OP, request).await?;
        checked_json(OP, response).await?;
        Ok(())
    }

    pub(crate) fn message_request(&self, target: &Target) -> Result<RequestBuilder> {
        let (scope, id) = match target {
            Target::User(id) => ("users", id.as_str()),
            Target::Group(id) => ("groups", id.as_str()),
        };
        ensure!(
            !id.trim().is_empty() && !matches!(id, "." | "..") && !id.chars().any(char::is_control),
            "发送消息：无效的 OpenID"
        );
        Ok(self.http.post(self.route(&["v2", scope, id, "messages"])?))
    }

    fn route(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.api_base.clone();
        url.path_segments_mut()
            .map_err(|_| anyhow!("无效的 API 基址"))?
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }

    pub(crate) async fn authorized(&self, op: &str, request: RequestBuilder) -> Result<Response> {
        let mut retried = false;
        loop {
            let token = self.access_token().await?;
            let mut auth = HeaderValue::from_str(&format!("QQBot {token}"))
                .map_err(|_| anyhow!("{op}: 无效的鉴权头"))?;
            auth.set_sensitive(true);
            let req = request
                .try_clone()
                .with_context(|| format!("{op}: 无法重试请求体"))?
                .header(AUTHORIZATION, auth)
                .header("X-Union-Appid", self.app_id.as_str());
            let response = send(op, req).await?;
            if response.status() == StatusCode::UNAUTHORIZED {
                self.invalidate_token(&token).await;
                if !retried {
                    retried = true;
                    continue;
                }
            }
            return Ok(response);
        }
    }
}

fn endpoint_url(raw: &str, schemes: &[&str]) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    let loopback = matches!(host, "localhost" | "localhost.")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    (schemes.contains(&url.scheme())
        && (matches!(url.scheme(), "https" | "wss") || loopback)
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

impl CachedToken {
    fn from_response(
        start: Instant,
        value: &str,
        expires_in: &Value,
        previous: Option<&Self>,
    ) -> Option<Self> {
        const REFRESH_AHEAD: Duration = Duration::from_secs(10 * 60);
        const ROTATION_WINDOW: Duration = Duration::from_secs(60);

        let secs = match expires_in {
            Value::String(s) if s.bytes().all(|b| b.is_ascii_digit()) => s.parse::<u64>().ok()?,
            other => other.as_u64()?,
        };
        if secs == 0 {
            return None;
        }
        let mut expires_at = start.checked_add(Duration::from_secs(secs))?;
        if let Some(old) = previous.filter(|t| t.value == value && t.expires_at > start) {
            expires_at = expires_at.min(old.expires_at);
        }
        let remaining = expires_at.duration_since(start);
        let lead = if remaining > REFRESH_AHEAD {
            REFRESH_AHEAD
        } else {
            // 已在十分钟窗口内成功取过令牌；QQ 可能直到最后一分钟才轮换。
            ROTATION_WINDOW.min(remaining / 2)
        };
        Some(Self {
            value: value.to_owned(),
            refresh_at: expires_at - lead,
            expires_at,
        })
    }
}

async fn send(op: &str, request: RequestBuilder) -> Result<Response> {
    // reqwest 错误可能含完整端点 URL；不把它或响应原文带入日志链。
    request.send().await.map_err(|e| {
        let reason = if e.is_timeout() {
            "请求超时"
        } else if e.is_connect() {
            "连接失败"
        } else {
            "请求失败"
        };
        anyhow!("{op}: {reason}")
    })
}

async fn checked_json(op: &str, mut response: Response) -> Result<(u16, Value)> {
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("{op}: HTTP {status}, 读取响应失败"))?
    {
        ensure!(
            bytes.len() + chunk.len() <= 256 * 1024,
            "{op}: HTTP {status}, 响应过大"
        );
        bytes.extend_from_slice(&chunk);
    }
    let body = if bytes.is_empty() {
        Value::Null // 发送消息也可能返回没有正文的成功响应。
    } else {
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("{op}: HTTP {status}, 无效的 JSON"))?
    };
    for field in ["err_code", "code"] {
        if let Some(value) = body.get(field) {
            let code = value
                .as_i64()
                .or_else(|| value.as_str()?.parse::<i64>().ok())
                .with_context(|| format!("{op}: HTTP {status}, 无效的 {field}"))?;
            ensure!(code == 0, "{op}: HTTP {status}, {field}={code}");
        }
    }
    ensure!(response.status().is_success(), "{op}: HTTP {status}");
    Ok((status, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleartext_endpoints_are_only_allowed_on_loopback() {
        for (raw, allowed) in [
            ("http://127.0.0.1:8080/token", true),
            ("http://localhost:8080/token", true),
            ("ws://[::1]/gateway", true),
            ("http://192.0.2.1/token", false),
            ("ws://localhost.example/gateway", false),
            ("https://bot.example/token", true),
            ("wss://bot.example/gateway", true),
        ] {
            assert_eq!(
                endpoint_url(raw, &["http", "https", "ws", "wss"]).is_some(),
                allowed
            );
        }
    }

    #[test]
    fn refreshes_ten_minutes_early_and_handles_short_lifetimes() {
        let now = Instant::now();
        for (ttl, refresh_after) in [
            (json!(7200), Duration::from_secs(6600)),
            (json!("3600"), Duration::from_secs(3000)),
            (json!(601), Duration::from_secs(1)),
            (json!(600), Duration::from_secs(540)),
            (json!("1"), Duration::from_millis(500)),
        ] {
            let token = CachedToken::from_response(now, "test", &ttl, None).unwrap();
            assert_eq!(token.refresh_at, now + refresh_after);
            assert!(token.refresh_at < token.expires_at);
        }
        for value in [
            Value::Null,
            json!(""),
            json!(" "),
            json!(0),
            json!(-1),
            json!(0.5),
            json!("1s"),
            json!("18446744073709551616"),
        ] {
            assert!(CachedToken::from_response(now, "test", &value, None).is_none());
        }
    }

    #[test]
    fn early_refresh_does_not_extend_an_unchanged_token() {
        let now = Instant::now();
        let ttl = json!(7200);
        let old = CachedToken::from_response(now, "old", &ttl, None).unwrap();
        let same = CachedToken::from_response(old.refresh_at, "old", &ttl, Some(&old)).unwrap();
        assert_eq!(same.expires_at, old.expires_at);
        assert_eq!(same.refresh_at, old.expires_at - Duration::from_secs(60));
        let new = CachedToken::from_response(same.refresh_at, "new", &ttl, Some(&same)).unwrap();
        assert_eq!(new.refresh_at, same.refresh_at + Duration::from_secs(6600));
    }

    #[tokio::test]
    async fn http_200_can_carry_a_redacted_business_error() {
        for (body, expected) in [
            (r#"{"code":11244,"message":"private"}"#, "code=11244"),
            (r#"{"err_code":"42","message":"private"}"#, "err_code=42"),
            (r#"{"code":"private"}"#, "无效的 code"),
        ] {
            let response = axum::http::Response::new(body).into();
            let error = checked_json("op", response).await.unwrap_err();
            assert_eq!(error.to_string(), format!("op: HTTP 200, {expected}"));
        }
    }

    #[tokio::test]
    async fn refresh_is_shared_and_unauthorized_is_retried_only_once() {
        use axum::extract::State;
        use axum::http::HeaderMap;
        use axum::routing::{get, post};
        use axum::{Json, Router};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        type Count = Arc<AtomicUsize>;
        let count = Count::default();
        let app = Router::new()
            .route(
                "/redirect",
                post(|| async { axum::response::Redirect::temporary("/token") }),
            )
            .route(
                "/token",
                post(
                    |State(n): State<Count>, Json(body): Json<Value>| async move {
                        assert_eq!(body, json!({"appId": "app", "clientSecret": "test-secret"}));
                        let n = n.fetch_add(1, SeqCst) + 1;
                        Json(json!({"access_token": format!("test-{n}"), "expires_in": "60"}))
                    },
                ),
            )
            .route(
                "/api/gateway/bot",
                get(|State(n): State<Count>, headers: HeaderMap| async move {
                    assert_eq!(headers["x-union-appid"], "app");
                    assert_eq!(
                        headers[AUTHORIZATION].to_str().unwrap(),
                        format!("QQBot test-{}", n.load(SeqCst))
                    );
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"err_code": 42, "message": "test-secret"})),
                    )
                }),
            )
            .with_state(count.clone());
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", tcp.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(tcp, app).await.unwrap() });
        let make_api = |token_path: &str| {
            Api::new(
                "app".into(),
                "test-secret".into(),
                &format!("{origin}/api/"),
                &format!("{origin}{token_path}"),
            )
            .unwrap()
        };
        let redirect_error = make_api("/redirect").access_token().await.unwrap_err();
        assert!(redirect_error.to_string().contains("HTTP 307"));
        assert_eq!(count.load(SeqCst), 0);

        let api = make_api("/token");
        *api.token.lock().await = Some(CachedToken {
            value: "expired".into(),
            refresh_at: Instant::now(),
            expires_at: Instant::now(),
        });
        let (a, b) = tokio::join!(api.access_token(), api.access_token());
        assert_eq!(a.unwrap(), "test-1");
        assert_eq!(b.unwrap(), "test-1");
        let error = api.gateway_url().await.unwrap_err().to_string();
        assert!(error.contains("HTTP 401") && error.contains("err_code=42"));
        assert!(!error.contains("test-secret"));
        assert_eq!(count.load(SeqCst), 2);
        assert_eq!(api.access_token().await.unwrap(), "test-3");
        api.invalidate_token("test-1").await;
        assert_eq!(api.access_token().await.unwrap(), "test-3");
        server.abort();
    }
}
