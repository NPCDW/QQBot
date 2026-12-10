use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{self, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::api::Api;
use crate::message::{Reply, id_reply, received_log_line};

const GROUP_AND_C2C_EVENT: u32 = 1 << 25;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Deserialize)]
struct Payload {
    op: u8,
    s: Option<u64>,
    t: Option<String>,
    #[serde(default)]
    d: Value,
}

#[derive(Default)]
struct Session {
    id: Option<String>,
    seq: Option<u64>,
    bot_id: Option<String>,
}

impl Session {
    fn login(&self, access_token: &str) -> Value {
        let token = format!("QQBot {access_token}");
        match (&self.id, self.seq) {
            (Some(id), Some(seq)) => json!({
                "op": 6, "d": {"token": token, "session_id": id, "seq": seq}
            }),
            _ => json!({
                "op": 2, "d": {
                    "token": token, "intents": GROUP_AND_C2C_EVENT, "shard": [0, 1],
                    "properties": {"$os": std::env::consts::OS, "$browser": "qqbot-rust", "$device": "qqbot-rust"}
                }
            }),
        }
    }

    fn dispatch(&mut self, frame: Payload, replies: &mpsc::Sender<Reply>) -> Result<()> {
        match frame.t.as_deref() {
            Some("READY") => {
                let id = frame.d["session_id"].as_str().filter(|id| !id.is_empty());
                self.id = Some(id.context("READY 缺少 session_id")?.to_owned());
                self.bot_id = frame.d["user"]["id"].as_str().map(str::to_owned);
                eprintln!("QQ 网关已就绪，等待 /id 消息");
            }
            Some("RESUMED") => eprintln!("QQ 网关会话已恢复"),
            Some(event) => {
                if let Some(line) = received_log_line(event, &frame.d) {
                    eprintln!("{line}");
                }
                if let Some(reply) = id_reply(event, &frame.d, self.bot_id.as_deref()) {
                    // 队列满时从上一个 seq 恢复，让网关重放未入队的消息。
                    replies
                        .try_send(reply)
                        .map_err(|_| anyhow::anyhow!("回复队列不可用，重新连接"))?;
                }
            }
            None => {}
        }
        if let Some(seq) = frame.s {
            self.seq = Some(seq);
        }
        Ok(())
    }
}

enum Incoming {
    Payload(Payload),
    Closed(Option<u16>),
}

async fn receive(socket: &mut Socket) -> Result<Incoming> {
    while let Some(frame) = socket.next().await {
        let data = match frame? {
            Message::Text(text) => serde_json::from_str(&text),
            Message::Binary(bytes) => serde_json::from_slice(&bytes),
            Message::Close(frame) => return Ok(Incoming::Closed(frame.map(|f| f.code.into()))),
            Message::Ping(_) => {
                socket.flush().await?; // tungstenite 已将 Pong 加入发送队列。
                continue;
            }
            _ => continue,
        };
        return Ok(Incoming::Payload(
            data.context("网关帧不是有效的 JSON payload")?,
        ));
    }
    Ok(Incoming::Closed(None))
}

async fn send(socket: &mut Socket, payload: Value) -> Result<()> {
    time::timeout(
        CONNECT_TIMEOUT,
        socket.send(Message::text(payload.to_string())),
    )
    .await
    .context("写入网关超时")??;
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Disconnect {
    Resume,
    Identify,
    RefreshToken,
    Stop(u16),
}

fn on_close(code: Option<u16>) -> Disconnect {
    match code {
        Some(code @ (4001 | 4002 | 4010..=4014 | 4914 | 4915)) => Disconnect::Stop(code),
        Some(4004) => Disconnect::RefreshToken,
        Some(4006 | 4007 | 4900..=4913) => Disconnect::Identify,
        _ => Disconnect::Resume,
    }
}

async fn closed(code: Option<u16>, api: &Api, token: &str) -> Disconnect {
    let next = on_close(code);
    if next == Disconnect::RefreshToken {
        api.invalidate_token(token).await;
    }
    next
}

async fn connect(
    api: &Api,
    session: &mut Session,
    replies: &mpsc::Sender<Reply>,
) -> Result<Disconnect> {
    let url = api.gateway_url().await?;
    let token = api.access_token().await?;
    let (mut socket, _) = time::timeout(CONNECT_TIMEOUT, connect_async(url.as_str()))
        .await
        .context("连接网关超时")??;
    let first = time::timeout(CONNECT_TIMEOUT, receive(&mut socket))
        .await
        .context("等待 HELLO 超时")??;
    let hello = match first {
        Incoming::Payload(p) if p.op == 10 => p,
        Incoming::Payload(_) => bail!("网关首帧不是 HELLO"),
        Incoming::Closed(code) => return Ok(closed(code, api, &token).await),
    };
    let ms = hello.d["heartbeat_interval"]
        .as_u64()
        .filter(|ms| *ms > 0)
        .context("HELLO 缺少有效心跳周期")?;
    let period = Duration::from_millis(ms);
    let mut heartbeat = time::interval_at(Instant::now() + period, period);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut awaiting_ack = false;
    send(&mut socket, session.login(&token)).await?;

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                ensure!(!awaiting_ack, "网关心跳未确认");
                send(&mut socket, json!({"op": 1, "d": session.seq})).await?;
                awaiting_ack = true;
            }
            incoming = receive(&mut socket) => match incoming? {
                Incoming::Closed(code) => return Ok(closed(code, api, &token).await),
                Incoming::Payload(frame) => match frame.op {
                    0 => session.dispatch(frame, replies)?,
                    1 => {
                        send(&mut socket, json!({"op": 1, "d": session.seq})).await?;
                        awaiting_ack = true;
                        heartbeat.reset();
                    }
                    7 => return Ok(Disconnect::Resume),
                    9 if frame.d == true => return Ok(Disconnect::Resume),
                    9 => return Ok(Disconnect::Identify),
                    11 => awaiting_ack = false,
                    _ => {}
                }
            }
        }
    }
}

pub async fn run(api: impl Into<Arc<Api>>) -> Result<()> {
    let api = api.into();
    let (replies, mut queue) = mpsc::channel(64);
    let sender = Arc::clone(&api);
    tokio::spawn(async move {
        while let Some(reply) = queue.recv().await {
            if let Err(err) = sender.send_reply(&reply).await {
                eprintln!("QQ 回复失败：{err:#}");
            }
        }
    });

    let mut session = Session::default();
    let mut delay = 1;
    let mut refreshed = false;
    loop {
        let start = Instant::now();
        let result = connect(&api, &mut session, &replies).await;
        if start.elapsed() >= Duration::from_secs(60) {
            delay = 1;
            refreshed = false;
        }
        match result {
            Ok(Disconnect::Stop(code)) => {
                bail!("网关拒绝连接（{code}），请检查机器人状态、分片和事件订阅权限")
            }
            Ok(Disconnect::RefreshToken) => {
                ensure!(
                    !refreshed,
                    "网关拒绝使用刷新后的令牌（4004），请检查机器人凭据"
                );
                refreshed = true;
                session = Session::default();
            }
            Ok(Disconnect::Identify) => session = Session::default(),
            Ok(Disconnect::Resume) => {}
            Err(err) => eprintln!("QQ 网关连接中断：{err:#}"),
        }
        eprintln!("{delay} 秒后重新连接 QQ 网关");
        time::sleep(Duration::from_secs(delay)).await;
        delay = (delay * 2).min(60);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unqueued_command_does_not_advance_resume_sequence() {
        let (queue, _receiver) = mpsc::channel(1);
        let mut session = Session::default();
        let event = |seq, kind, data| Payload {
            op: 0,
            t: Some(String::from(kind)),
            s: Some(seq),
            d: data,
        };
        session
            .dispatch(event(0, "READY", json!({"session_id": "test"})), &queue)
            .unwrap();
        assert_eq!(session.login("test-token")["d"]["seq"], 0);

        let command = |seq| {
            event(
                seq,
                "C2C_MESSAGE_CREATE",
                json!({
                    "id": seq.to_string(), "content": "/id", "author": {"user_openid": "sender"}
                }),
            )
        };
        session.dispatch(command(1), &queue).unwrap();
        assert!(session.dispatch(command(2), &queue).is_err());
        assert_eq!(session.seq, Some(1));
    }

    #[test]
    fn close_codes_select_the_documented_reconnect_strategy() {
        assert_eq!(on_close(Some(4007)), Disconnect::Identify);
        assert_eq!(on_close(Some(4900)), Disconnect::Identify);
        assert_eq!(on_close(Some(4009)), Disconnect::Resume);
        assert_eq!(on_close(None), Disconnect::Resume);
        assert_eq!(on_close(Some(4014)), Disconnect::Stop(4014));
        assert_eq!(on_close(Some(4915)), Disconnect::Stop(4915));
    }
}
