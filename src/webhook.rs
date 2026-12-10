use std::sync::Arc;

use anyhow::{Result, ensure};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Request, State};
use axum::http::header::{
    AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, RETRY_AFTER, WWW_AUTHENTICATE,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use subtle::ConstantTimeEq;

use crate::api::Api;
use crate::message::Target;

pub fn router(api: Arc<Api>, token: &str) -> Result<Router> {
    ensure!(
        !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()),
        "QQBOT_WEBHOOK_TOKEN 必须为不含空白的可见 ASCII 字符"
    );
    let user = |State(api), Path(id), headers, body| forward(api, Target::User(id), headers, body);
    let group =
        |State(api), Path(id), headers, body| forward(api, Target::Group(id), headers, body);
    Ok(Router::new()
        .route("/v2/users/{user_openid}/messages", post(user))
        .route("/v2/groups/{group_openid}/messages", post(group))
        .route_layer(middleware::from_fn_with_state(
            Arc::<str>::from(token),
            authenticate,
        ))
        .with_state(api))
}

async fn authenticate(State(token): State<Arc<str>>, mut request: Request, next: Next) -> Response {
    let authorization = request.headers_mut().remove(AUTHORIZATION);
    let supplied = authorization
        .as_ref()
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
        .map(|(_, value)| value.trim_start_matches(' ').as_bytes());
    if !supplied.is_some_and(|value| bool::from(token.as_bytes().ct_eq(value))) {
        return (StatusCode::UNAUTHORIZED, [(WWW_AUTHENTICATE, "Bearer")]).into_response();
    }
    next.run(request).await
}

async fn forward(
    api: Arc<Api>,
    target: Target,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    let content_type = headers
        .get(CONTENT_TYPE)
        .cloned()
        .unwrap_or(HeaderValue::from_static("application/json"));
    let mut request = api
        .message_request(&target)
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .header(CONTENT_TYPE, content_type)
        .body(body);
    if let Some(encoding) = headers.get(CONTENT_ENCODING) {
        request = request.header(CONTENT_ENCODING, encoding);
    }
    let upstream = api.authorized("转发消息", request).await.map_err(|err| {
        eprintln!("QQ 消息转发失败：{err:#}");
        StatusCode::BAD_GATEWAY
    })?;

    let (parts, body) = axum::http::Response::<reqwest::Body>::from(upstream).into_parts();
    let mut response = Response::new(Body::new(body));
    *response.status_mut() = parts.status;
    for header in [CONTENT_TYPE, CONTENT_ENCODING, RETRY_AFTER] {
        if let Some(value) = parts.headers.get(&header) {
            response.headers_mut().insert(header, value.clone());
        }
    }
    Ok(response)
}
