use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{
        HeaderMap, Method, StatusCode, Uri,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
};
use qqbot::{api::Api, webhook};
use serde_json::json;
use tokio::{net::TcpListener, time::timeout};

const APP_ID: &str = "100000001";
const WEBHOOK_TOKEN: &str = "webhook-test-only";
const TOKEN_PATH: &str = "/app/getAppAccessToken";

struct Exchange {
    path: &'static str,
    content_type: Option<&'static str>,
    body: &'static [u8],
    reply: (StatusCode, &'static str, &'static [u8]),
}

const DM: Exchange = Exchange {
    path: "/v2/users/user-openid/messages",
    content_type: Some("application/x-qq-input; version=2"),
    body: b"not JSON\0\xff\r\n",
    reply: (
        StatusCode::CREATED,
        "application/x-qq-receipt",
        b"sent\0\xfe",
    ),
};
const GROUP: Exchange = Exchange {
    path: "/v2/groups/group-openid/messages",
    content_type: None,
    body: b" { \"content\" : \"hello\" }\r\n",
    reply: (
        StatusCode::TOO_MANY_REQUESTS,
        "text/x-qq-error",
        b"retry later\r\n",
    ),
};

type Call = (Method, Uri, HeaderMap, Bytes);
type Calls = Arc<Mutex<Vec<Call>>>;

// A fallback records even wrong paths/methods, so an unexpected QQ request can't go unnoticed.
async fn mock_qq(
    State(calls): State<Calls>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut calls = calls.lock().unwrap();
    let response = if uri.path() == TOKEN_PATH {
        let token = if calls.is_empty() { "stale" } else { "fresh" };
        Json(json!({"access_token": token, "expires_in": 7200})).into_response()
    } else if headers
        .get(AUTHORIZATION)
        .is_some_and(|v| v == "QQBot stale")
    {
        StatusCode::UNAUTHORIZED.into_response()
    } else if let Some(case) = [&DM, &GROUP].into_iter().find(|c| c.path == uri.path()) {
        let (status, ty, bytes) = case.reply;
        (status, [(CONTENT_TYPE, ty)], bytes).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    };
    calls.push((method, uri, headers, body));
    response
}

async fn exercise(base: &str, calls: &Calls) -> Result<()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    // Missing auth must return 401 even for a body beyond axum's default 2 MiB limit.
    for (case, unsigned_body) in [
        (&DM, Bytes::from(vec![0u8; 2 * 1024 * 1024 + 1])),
        (&GROUP, Bytes::from_static(GROUP.body)),
    ] {
        let post = || client.post(format!("{base}{}", case.path));
        for req in [
            post().body(unsigned_body),
            post().bearer_auth("wrong-token").body(case.body),
        ] {
            assert_eq!(
                req.send().await?.status(),
                StatusCode::UNAUTHORIZED,
                "{}",
                case.path
            );
        }
    }
    assert!(
        calls.lock().unwrap().is_empty(),
        "unauthorized traffic reached QQ"
    );

    for case in [&DM, &GROUP] {
        let mut req = client
            .post(format!("{base}{}", case.path))
            .bearer_auth(WEBHOOK_TOKEN)
            .header("x-union-appid", "caller-supplied")
            .header("x-client-only", "private")
            .header("cookie", "session=caller")
            .body(case.body);
        if let Some(ty) = case.content_type {
            req = req.header(CONTENT_TYPE, ty);
        }
        let response = req.send().await?;
        let (status, ty, bytes) = case.reply;
        assert_eq!(response.status(), status, "{}", case.path);
        assert_eq!(response.headers()[CONTENT_TYPE], ty, "{}", case.path);
        assert_eq!(response.bytes().await?.as_ref(), bytes, "{}", case.path);
    }

    let calls = calls.lock().unwrap();
    let [token, first, refresh, replay, group] = calls.as_slice() else {
        bail!("unexpected QQ traffic: {calls:?}");
    };
    for (method, uri, headers, _) in calls.iter() {
        assert_eq!(*method, Method::POST, "{uri}");
        for name in ["x-client-only", "cookie"] {
            assert!(!headers.contains_key(name), "forwarded {name} to {uri}");
        }
    }
    for (_, uri, headers, _) in [token, refresh] {
        assert_eq!(uri.path(), TOKEN_PATH);
        assert!(!headers.contains_key(AUTHORIZATION));
    }
    for ((_, uri, headers, body), case, auth) in [
        (first, &DM, "QQBot stale"),
        (replay, &DM, "QQBot fresh"),
        (group, &GROUP, "QQBot fresh"),
    ] {
        assert_eq!(uri.path(), case.path);
        assert_eq!(body.as_ref(), case.body, "{uri}");
        for (name, expected) in [
            ("authorization", auth),
            ("x-union-appid", APP_ID),
            (
                "content-type",
                case.content_type.unwrap_or("application/json"),
            ),
        ] {
            assert_eq!(headers[name], expected, "{name} at {uri}");
            assert_eq!(
                headers.get_all(name).iter().count(),
                1,
                "duplicate {name} at {uri}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn webhook_auth_forwarding_and_token_replay() -> Result<()> {
    let qq = TcpListener::bind("127.0.0.1:0").await?;
    let inbound = TcpListener::bind("127.0.0.1:0").await?;
    let upstream = format!("http://{}", qq.local_addr()?);
    let local = format!("http://{}", inbound.local_addr()?);
    let api = Api::new(
        APP_ID.into(),
        "test-secret".into(),
        &upstream,
        &format!("{upstream}{TOKEN_PATH}"),
    )?;
    let app = webhook::router(Arc::new(api), WEBHOOK_TOKEN)?;
    let calls = Calls::default();
    let mock = Router::new().fallback(mock_qq).with_state(calls.clone());
    tokio::select! {
        r = async { axum::serve(qq, mock).await } => bail!("mock QQ exited: {r:?}"),
        r = async { axum::serve(inbound, app).await } => bail!("webhook exited: {r:?}"),
        r = timeout(Duration::from_secs(15), exercise(&local, &calls)) => r.context("webhook test timed out")?,
    }
}
