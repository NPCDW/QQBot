use std::env;

use anyhow::{Context, Result, ensure};
use qqbot::{api::Api, gateway};

fn required(name: &str) -> Result<String> {
    let value = env::var(name).with_context(|| format!("请设置环境变量 {name}"))?;
    let value = value.trim();
    ensure!(!value.is_empty(), "环境变量 {name} 不能为空");
    Ok(value.to_owned())
}

#[tokio::main]
async fn main() -> Result<()> {
    let app_id = required("QQBOT_APP_ID")?;
    let app_secret = required("QQBOT_APP_SECRET")?;
    let api = Api::new(
        app_id,
        app_secret,
        "https://api.bot.qq.com",
        "https://api.bot.qq.com/app/getAppAccessToken",
    )?;
    gateway::run(api).await
}
