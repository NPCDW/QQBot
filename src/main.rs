use std::{env, sync::Arc};

use anyhow::{Context, Result, bail};
use qqbot::{api::Api, gateway, webhook};
use tokio::net::TcpListener;

fn setting(name: &str) -> Result<Option<String>> {
    let value = match env::var(name) {
        Ok(value) => value,
        Err(env::VarError::NotPresent) => return Ok(None),
        Err(_) => bail!("环境变量 {name} 不是有效的 UTF-8"),
    };
    let value = value.trim();
    Ok((!value.is_empty()).then(|| value.to_owned()))
}

fn required(name: &str) -> Result<String> {
    setting(name)?.with_context(|| format!("请设置环境变量 {name}"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let api = Arc::new(Api::new(
        required("QQBOT_APP_ID")?,
        required("QQBOT_APP_SECRET")?,
        "https://api.bot.qq.com",
        "https://api.bot.qq.com/app/getAppAccessToken",
    )?);
    let Some(token) = setting("QQBOT_WEBHOOK_TOKEN")? else {
        return gateway::run(api).await;
    };
    let app = webhook::router(Arc::clone(&api), &token)?;
    let addr = setting("QQBOT_WEBHOOK_BIND")?.unwrap_or_else(|| "127.0.0.1:8080".into());
    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("Webhook 无法监听 {addr}"))?;
    eprintln!("Webhook 正在监听 {}", listener.local_addr()?);
    tokio::select! {
        result = gateway::run(api) => result,
        result = axum::serve(listener, app) => result.context("Webhook 服务退出"),
    }
}
