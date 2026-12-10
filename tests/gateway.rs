use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, Uri},
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use qqbot::{api::Api, gateway};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::timeout,
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

const APP_ID: &str = "100000001";
const SECRET: &str = "test-only-secret";
const AUTH: &str = "QQBot test-only-token";
const TOKEN: &str = "/app/getAppAccessToken";
const GATEWAY: &str = "/gateway/bot";
const DM: &str = "/v2/users/dm-sender/messages";
const GROUP: &str = "/v2/groups/group-target/messages";
const OTHER_GROUP: &str = "/v2/groups/other-group/messages";
const RAW_GROUP: &str = "/v2/groups/raw-group/messages";

fn raw_group_message() -> Value {
    json!({
        "id": "raw-command", "content": format!("<@!{APP_ID}> /id raw"),
        "group_openid": "raw-group", "author": {"username": "小林"},
        "extra": {"nested": [true, null, "保留扩展字段"]}
    })
}

// Only matched POSTs with a JSON body reach this handler. Record them for
// assertions in the test itself, rather than panicking in an HTTP worker.
type Call = (Uri, HeaderMap, Value);
type Calls = mpsc::UnboundedSender<Call>;

async fn mock_post(
    State(calls): State<Calls>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    let reply = if uri.path() == TOKEN {
        json!({"access_token": "test-only-token", "expires_in": "7200"})
    } else {
        json!({"id": "outgoing-message", "timestamp": "2025-01-01T00:00:00Z"})
    };
    let _ = calls.send((uri, headers, body));
    Json(reply)
}

fn mock_api(ws_url: String, calls: Calls) -> Router {
    let discovery = get(
        move |State(tx): State<Calls>, uri: Uri, headers: HeaderMap| async move {
            let _ = tx.send((uri, headers, Value::Null));
            Json(json!({"url": ws_url, "shards": 1, "session_start_limit": {
                "total": 100, "remaining": 99, "reset_after": 60000, "max_concurrency": 1
            }}))
        },
    );
    Router::new()
        .route(TOKEN, post(mock_post))
        .route(GATEWAY, discovery)
        .route("/v2/users/{openid}/messages", post(mock_post))
        .route("/v2/groups/{openid}/messages", post(mock_post))
        .with_state(calls)
}

fn check_call((uri, headers, body): Call, missing: &mut HashSet<&str>) {
    let path = uri.path();
    let first = missing.remove(path);
    if path == TOKEN {
        assert_eq!(body["appId"], APP_ID);
        assert_eq!(body["clientSecret"], SECRET);
        return;
    }
    assert_eq!(headers["authorization"], AUTH, "{path}");
    assert_eq!(headers["x-union-appid"], APP_ID, "{path}");
    if path == GATEWAY {
        return;
    }
    assert!(first, "extra reply at {path}: {body}");
    assert_eq!(body["msg_type"], 0);
    assert_eq!(body["msg_seq"], 1);
    if path == RAW_GROUP {
        let original = raw_group_message();
        assert_eq!(body["msg_id"], original["id"]);
        let content: Value = serde_json::from_str(body["content"].as_str().unwrap()).unwrap();
        assert_eq!(content, original);
        return;
    }
    let (msg_id, content) = match path {
        DM => ("dm-original", "OpenID：dm-sender\n用户名：小满"),
        GROUP => (
            "group-original",
            "用户名：平台未提供\n用户 OpenID：平台未提供\n成员 OpenID：group-member\n群组 OpenID：group-target",
        ),
        OTHER_GROUP => (
            "another-command",
            "用户名：小林\n用户 OpenID：user-2\n成员 OpenID：member-2\n群组 OpenID：other-group",
        ),
        _ => panic!("unexpected reply target: {path}"),
    };
    assert_eq!(body["msg_id"], msg_id);
    assert_eq!(body["content"], content);
}

type Socket = WebSocketStream<TcpStream>;

async fn send(ws: &mut Socket, packet: Value) -> Result<()> {
    Ok(ws.send(Message::text(packet.to_string())).await?)
}

async fn receive(ws: &mut Socket) -> Result<Value> {
    loop {
        match ws.next().await.context("gateway socket ended")?? {
            Message::Text(text) => return Ok(serde_json::from_str(text.as_str())?),
            Message::Binary(bytes) => return Ok(serde_json::from_slice(&bytes)?),
            Message::Ping(_) => ws.flush().await?, // tungstenite queued the pong
            Message::Pong(_) => (),
            frame => bail!("expected gateway JSON, received {frame:?}"),
        }
    }
}

async fn ack(ws: &mut Socket, heartbeat: &Value) -> Result<()> {
    assert_eq!(heartbeat["op"], 1, "unexpected packet: {heartbeat}");
    send(ws, json!({"op": 11, "d": null})).await
}

async fn next_auth(ws: &mut Socket) -> Result<Value> {
    loop {
        let packet = receive(ws).await?;
        if packet["op"] != 1 {
            return Ok(packet);
        }
        ack(ws, &packet).await?;
    }
}

async fn hello(listener: &TcpListener) -> Result<(Socket, Value)> {
    let (stream, _) = listener.accept().await?;
    let mut ws = accept_async(stream).await?;
    send(&mut ws, json!({"op": 10, "d": {"heartbeat_interval": 500}})).await?;
    let auth = next_auth(&mut ws).await?;
    Ok((ws, auth))
}

fn check_identify(packet: &Value) {
    assert_eq!(packet["op"], 2, "expected Identify: {packet}");
    assert_eq!(packet["d"]["token"], AUTH);
    assert_eq!(packet["d"]["intents"], 1 << 25);
    assert_eq!(packet["d"]["shard"], json!([0, 1]));
}

async fn dispatch(ws: &mut Socket, s: u64, t: &str, d: Value) -> Result<()> {
    send(
        ws,
        json!({"op": 0, "s": s, "t": t, "id": format!("event-{s}"), "d": d}),
    )
    .await
}

async fn exercise(listener: TcpListener, mut calls: mpsc::UnboundedReceiver<Call>) -> Result<()> {
    let (mut ws, identify) = hello(&listener).await?;
    check_identify(&identify);
    dispatch(
        &mut ws,
        40,
        "READY",
        json!({
            "version": 1, "session_id": "test-session", "shard": [0, 1],
            "user": {"id": APP_ID, "username": "测试机器人", "bot": true}
        }),
    )
    .await?;
    loop {
        let beat = receive(&mut ws).await?;
        ack(&mut ws, &beat).await?;
        if beat["d"] == 40 {
            break;
        }
    }

    for (seq, id, content) in [
        (41, "not-a-command", "/id-extra"),
        (42, "dm-original", " /id "),
    ] {
        dispatch(
            &mut ws,
            seq,
            "C2C_MESSAGE_CREATE",
            json!({
                "id": id, "content": content, "timestamp": "2025-01-01T00:00:00Z",
                "author": {"user_openid": "dm-sender", "username": "小满"}
            }),
        )
        .await?;
    }
    dispatch(
        &mut ws,
        43,
        "GROUP_AT_MESSAGE_CREATE",
        json!({
            "id": "group-original", "content": format!("<@!{APP_ID}> /id"),
            "group_openid": "group-target", "author": {"member_openid": "group-member"},
            "timestamp": "2025-01-01T00:00:01Z"
        }),
    )
    .await?;

    dispatch(
        &mut ws,
        44,
        "GROUP_AT_MESSAGE_CREATE",
        json!({
            "id": "another-command", "content": " /id", "group_openid": "other-group",
            "author": {"id": "user-2", "member_openid": "member-2", "username": "小林"}
        }),
    )
    .await?;

    dispatch(&mut ws, 45, "GROUP_AT_MESSAGE_CREATE", raw_group_message()).await?;

    // Requests and heartbeats may interleave; ACK even an earlier, in-flight seq.
    let mut missing = HashSet::from([TOKEN, GATEWAY, DM, GROUP, OTHER_GROUP, RAW_GROUP]);
    let mut latest_beat = false;
    while !missing.is_empty() || !latest_beat {
        tokio::select! {
            call = calls.recv() => check_call(call.context("mock HTTP stopped")?, &mut missing),
            packet = receive(&mut ws) => {
                let beat = packet?;
                ack(&mut ws, &beat).await?;
                latest_beat |= beat["d"] == 45;
            }
        }
    }

    send(&mut ws, json!({"op": 7, "d": null})).await?;
    drop(ws);
    let (mut ws, resume) = hello(&listener).await?;
    assert_eq!(resume["op"], 6, "expected Resume: {resume}");
    assert_eq!(resume["d"]["token"], AUTH);
    assert_eq!(resume["d"]["session_id"], "test-session");
    assert_eq!(resume["d"]["seq"], 45);

    send(&mut ws, json!({"op": 9, "d": false})).await?;
    // A fresh Identify is valid on this socket or after another HELLO.
    let fresh = tokio::select! {
        Ok(packet) = next_auth(&mut ws) => packet,
        connection = hello(&listener) => connection?.1,
    };
    check_identify(&fresh);
    while let Ok(call) = calls.try_recv() {
        check_call(call, &mut missing);
    }
    Ok(())
}

#[tokio::test]
async fn id_replies_and_gateway_recovery() -> Result<()> {
    let http = TcpListener::bind("127.0.0.1:0").await?;
    let ws = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", http.local_addr()?);
    let api = Api::new(
        APP_ID.into(),
        SECRET.into(),
        &base,
        &format!("{base}{TOKEN}"),
    )?;
    let (tx, rx) = mpsc::unbounded_channel();
    let router = mock_api(format!("ws://{}", ws.local_addr()?), tx);

    // Scope both long-lived futures to the test; success, failure and timeout
    // all drop the client and server without detaching a background task.
    tokio::select! {
        result = async { axum::serve(http, router).await } => bail!("mock HTTP exited: {result:?}"),
        result = gateway::run(api) => bail!("gateway exited: {result:?}"),
        result = timeout(Duration::from_secs(30), exercise(ws, rx)) => result.context("timed out waiting for gateway or HTTP traffic")?,
    }
}
