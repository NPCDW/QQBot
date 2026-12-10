## Context
目前机器人能向 QQ 发送 `/id` 回复，但外部服务不能调用它发消息。新增独立的 axum 入站接口，与 WebSocket 网关共用 QQ 客户端；不改变原有收信和回复行为。

## 实现
- 新增 `src/webhook.rs`，只接受 `POST /v2/users/{user_openid}/messages` 和 `POST /v2/groups/{group_openid}/messages`，分别转发到 QQ 的同名接口。调用方使用 `Authorization: Bearer <QQBOT_WEBHOOK_TOKEN>`。在读取正文前鉴权；缺少或错误的 token 返回 `401`，不请求 QQ。
- 按原始字节转发请求体，不解析 JSON，也不补写 `msg_id` 等字段。保留请求的 `Content-Type`，未提供时按 `application/json` 发送。复用 `src/api.rs` 的 OpenID 路径构造、`authorized` 鉴权与现有 401 刷新重试；发给 QQ 的只有机器人凭据，不透传外部 Authorization。将 QQ 最终的状态码、响应体和 `Content-Type` 返回给调用方；无法取得 QQ 响应时返回 `502`。
- 将 `Cargo.toml` 已有的 axum 提升为运行时依赖。在 `src/main.rs` 中让 HTTP 服务与 `src/gateway.rs` 共享同一个 `Api` 和 token 缓存。未配置或留空 `QQBOT_WEBHOOK_TOKEN` 时不启动监听；启用后本机默认监听 `127.0.0.1:8080`，可用 `QQBOT_WEBHOOK_BIND` 修改。
- 更新 `docker-compose.yml` 与 `README.md`：配置容器监听和端口映射，默认只发布到宿主机回环地址；给出私聊、群聊的 curl 示例和通过 HTTPS 反向代理提供外部访问的说明。

## 验证
新增本地集成测试，让请求经过真实 axum 路由和模拟 QQ 上游，覆盖两个目标路径、正文逐字节一致、内外鉴权隔离、拒绝未授权请求，以及 QQ 成功和错误响应回传。运行 `cargo fmt --check`、`cargo check --locked --bin QQBot` 和 `cargo test --locked`，不使用真实 QQ 凭据或发送实际消息。