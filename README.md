# QQBot

用 Rust 连接 QQ 官方 WebSocket 网关。私聊发送 `/id`，机器人会回复发送者的用户 OpenID 和用户名。在普通 QQ 群里 **@机器人 `/id`**，机器人会在原群用一条消息回复四项信息：

```text
用户名：小明
用户 OpenID：A1B2C3D4E5F6A1B2C3D4E5F6A1B2C3D4
成员 OpenID：C3D4E5F6A1B2C3D4E5F6A1B2C3D4E5F6
群组 OpenID：B2C3D4E5F6A1B2C3D4E5F6A1B2C3D4E5
```

群聊中的群组 OpenID、成员 OpenID 和用户 OpenID 分别读取 `group_openid`、`author.member_openid` 和 `author.id`。成员和用户标识不互相代填；缺少其中一项时，该项显示 `平台未提供`。私聊仍优先读取 `author.user_openid`。用户名优先取 `author.username`，群内还可取 `author.member_nickname`；没有可用名字时显示 `用户名：平台未提供`。除 `/id` 和 `/id raw` 外，其他消息不触发回复。

## 查看原始消息

私聊发送 `/id raw`，或在群里 **@机器人 `/id raw`**，机器人会在原会话用一条文本消息回复这条命令的消息体（WebSocket 事件的 `d`）的 JSON。保留原始正文、嵌套数据和平台附带的扩展字段，不生成 `/id` 的身份摘要，也不包含外层网关帧或机器人的请求头。

群回复对群成员可见。元数据可能包含 OpenID、附件链接，以及平台随消息附带的临时鉴权信息；调试敏感消息时请使用私聊或受控测试群。

## 启动

1. 在 [QQ 开放平台](https://bot.q.qq.com/open) 创建机器人，确保机器人可使用 **WebSocket**、单聊和群聊 @ 消息事件，并有对应的发消息权限。开发测试时，在平台配置允许的测试账号和测试群，再将机器人添加到会话。接收 QQ 事件只用出站 WebSocket，无需在 QQ 开放平台配置回调地址。
2. 在本机 Bash 中设置 AppID 和 AppSecret（不要使用旧版 Bot Token）：

   ```bash
   export QQBOT_APP_ID='你的 AppID'
   read -rs -p 'QQBot AppSecret: ' QQBOT_APP_SECRET; printf '\n'
   export QQBOT_APP_SECRET
   ```

3. 在仓库根目录启动，二选一：

   ```bash
   # 本机运行（Rust 1.90+）
   cargo run --locked --release --manifest-path Cargo.toml

   # 或者使用 Docker
   docker compose up --build -d
   docker compose logs -f QQBot
   ```

   Compose 也可从本机仓库根目录的 `.env` 读取配置；直接用 Cargo 运行时请先 `export`。不要提交、分享或把含密钥的 `.env` 构建进镜像。

## 通过 Webhook 发消息

在启动前设置 `QQBOT_WEBHOOK_TOKEN` 即可启用发信接口；未设置或留空时，程序不监听 HTTP 端口。请为服务端和调用方配置同一份随机 token（可用 `openssl rand -hex 32` 生成一次并保存），不要复用 QQ 的 AppSecret。两个接口都要求 `Authorization: Bearer <QQBOT_WEBHOOK_TOKEN>`，这个请求头只用于本地鉴权，不会转发给 QQ。

本机默认监听 `127.0.0.1:8080`，可通过 `QQBOT_WEBHOOK_BIND` 修改。Compose 在容器内监听 `0.0.0.0:8080`，默认只将端口发布到宿主机 `127.0.0.1:8080`；要更换宿主机地址或端口，可设置 `QQBOT_WEBHOOK_PUBLISH`（例如 `127.0.0.1:9000`）。跨主机调用时请通过 HTTPS 反向代理，不要明文传输 token。

以下示例中，将 `USER_OPENID` 和 `GROUP_OPENID` 设为对应的用户和群组 OpenID（群组目标不是成员 OpenID）：

```bash
# 发给用户
curl -i -X POST "http://127.0.0.1:8080/v2/users/${USER_OPENID}/messages" \
  -H "Authorization: Bearer ${QQBOT_WEBHOOK_TOKEN}" \
  -H 'Content-Type: application/json' \
  --data-binary '{"msg_type":0,"content":"你好"}'

# 发给群组
curl -i -X POST "http://127.0.0.1:8080/v2/groups/${GROUP_OPENID}/messages" \
  -H "Authorization: Bearer ${QQBOT_WEBHOOK_TOKEN}" \
  -H 'Content-Type: application/json' \
  --data-binary '{"msg_type":0,"content":"大家好"}'
```

程序原样转发请求体，不检查 JSON，也不补写 `msg_id` 或 `msg_seq`。如需被动回复，请在正文中自行提供 QQ 要求的字段。请求体上限为 2 MiB，未指定 `Content-Type` 时默认按 `application/json` 发送。调用方会收到 QQ 的最终 HTTP 状态码、响应正文及其 `Content-Type`；是否允许主动发信由 QQ 决定。未通过本地鉴权返回 `401`，不会向 QQ 发请求；无法取得 QQ 凭据或连不上上游时返回 `502`。

## 收信日志

收到私聊消息或群 @ 消息时，程序会在控制台输出一行，即使消息不是 `/id`。时间取机器人收到消息时的本地时间，用户名与正文中的换行等控制字符会转义。例如：

```text
2026-12-10 14:30:05 收到 [小明] 消息 [你好]
```

日志包含聊天正文，请限制日志的访问权限。使用 Compose 运行时，可用 `docker compose logs -f QQBot` 查看。

## 如何验收

- 看到 `QQ 网关已就绪` 后，在 QQ 私聊发 `/id`，确认回复显示自己的 OpenID 和名字。
- 在测试群 **@该机器人** 后发 `/id`，确认群回复依次用四行列出用户名、用户 OpenID、成员 OpenID、群组 OpenID。群内其他成员也能看到回复；只想自己查看用户 OpenID 时请使用私聊。
- 发送 `/id123` 或普通文本，确认机器人不回复。若收不到事件，请核对开放平台授予的事件权限和测试范围；关闭码 `4014` 表示未获所订阅事件的权限。
- 无需 QQ 凭据即可运行本地测试（模拟 HTTP 和 WebSocket，不连接 QQ）：

  ```bash
  cargo test --locked --manifest-path Cargo.toml
  ```

## 协议参考

WebSocket 会话流程参考 `tencent-connect/bot-node-sdk`；鉴权、单聊与群聊消息使用 QQ 开放平台 v2 协议。

程序从 `https://api.bot.qq.com/app/getAppAccessToken` 换取短期凭据，经 `GET /gateway/bot` 发现网关，只订阅 `GROUP_AND_C2C_EVENT`（`1 << 25`）。连接后按 Hello 指定的间隔发送心跳；掉线时使用 `session_id` 和最近的 `s` 恢复，失效时重新鉴权。每个 `/id` 或 `/id raw` 回复携带原始消息 `msg_id` 和固定的 `msg_seq: 1`，不会因为事件重放而给同一条命令发送多条可见回复。

access_token 按需刷新：有效期为 7200 秒时，本地缓存从第 110 分钟起到期，下次请求或网关重连使用令牌时重新获取；空闲时不启动定时任务。QQ 在最后一分钟前可能仍返回同一令牌，此时保留原到期时间，在最后一分钟内再试，不会给旧令牌续期。取得剩余寿命不足十分钟的令牌时也按这个短期策略处理。并发请求共享一次刷新；HTTP 401 会清除被拒绝的令牌并最多重试一次。

- [QQ WebSocket 协议](https://bot.q.qq.com/wiki/develop/api-v2/dev-prepare/event-emit/websocket.html) · [获取访问凭证](https://bot.q.qq.com/wiki/develop/api-v2/dev-prepare/access-token.html)
- [单聊消息事件](https://bot.q.qq.com/wiki/develop/api-v2/autogen/event/c2c_message_create.html) · [群 @ 消息事件](https://bot.q.qq.com/wiki/develop/api-v2/autogen/event/group_at_message_create.html)
