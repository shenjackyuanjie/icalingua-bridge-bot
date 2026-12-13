//! Tailchat Socket.IO 客户端入口和事件注册。

/// 加载 `client` 子模块。
pub mod client;
/// 加载 `events` 子模块。
pub mod events;

use std::sync::Arc;

use colored::Colorize;
use md5::{Digest, Md5};
use reqwest::ClientBuilder as reqwest_ClientBuilder;
use rust_socketio::async_callback;
use rust_socketio::asynchronous::{Client, ClientBuilder};
use rust_socketio::{Event, Payload, TransportType};
use serde_json::{Value, json};
use tracing::{Level, event, span};

use crate::config::TailchatConfig;
use crate::data_struct::tailchat::status::{BotStatus, LoginData};
use crate::error::{ClientResult, TailchatError};
use crate::host::BotHost;
use crate::{StopGetter, async_any_callback_with_state, async_callback_with_state};

/// 启动 Tailchat Socket.IO 客户端。
pub async fn start_tailchat(
    config: TailchatConfig,
    stop_reciver: StopGetter,
    host: Arc<BotHost>,
) -> ClientResult<(), TailchatError> {
    let span = span!(Level::INFO, "Tailchat Client");
    let _enter = span.enter();

    event!(Level::INFO, "tailchat-async-rs v{} initing", crate::TAILCHAT_VERSION);

    let mut hasher = Md5::new();
    hasher.update(config.app_id.as_bytes());
    hasher.update(config.app_secret.as_bytes());

    let token = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();

    let mut header_map = reqwest::header::HeaderMap::new();
    header_map.append("Content-Type", "application/json".parse().unwrap());

    let client = reqwest_ClientBuilder::new().default_headers(header_map.clone()).build()?;
    let status = match client
        .post(format!("{}/api/openapi/bot/login", config.host))
        .body(json! {{"appId": config.app_id, "token": token}}.to_string())
        .send()
        .await
    {
        Ok(resp) => {
            if resp.status().is_success() {
                let raw_data = resp.text().await?;

                let json_data = serde_json::from_str::<Value>(&raw_data).unwrap();
                let login_data = serde_json::from_value::<LoginData>(json_data["data"].clone());
                match login_data {
                    Ok(data) => data,
                    Err(e) => {
                        event!(Level::ERROR, "login failed: {}|{}", e, raw_data);
                        return Err(TailchatError::LoginFailed(e.to_string()));
                    }
                }
            } else {
                return Err(TailchatError::LoginFailed(resp.text().await?));
            }
        }
        Err(e) => return Err(TailchatError::LoginFailed(e.to_string())),
    };

    status.update_status(&host.context);

    let sharded_status = BotStatus::new(status.user_id.clone(), host);
    let sharded_status = Arc::new(sharded_status);

    let socket = ClientBuilder::new(config.host)
        .auth(json!({"token": status.jwt.clone()}))
        .transport_type(TransportType::Websocket)
        .on_any(async_any_callback_with_state!(events::any_event, sharded_status.clone()))
        .on(
            "notify:chat.message.add",
            async_callback_with_state!(events::on_message, sharded_status.clone()),
        )
        .on("notify:chat.message.delete", async_callback!(events::on_msg_delete))
        .on(
            "notify:chat.converse.updateDMConverse",
            async_callback!(events::on_converse_update),
        )
        // .on("notify:chat.message.update", wrap_callback!(events::on_message))
        // .on("notify:chat.message.addReaction", wrap_callback!(events::on_msg_update))
        .connect()
        .await?;

    event!(Level::INFO, "{}", "已经连接到 tailchat!".green());

    // sleep for 500ms to wait for the connection to be established
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    if let Err(e) = socket.emit("chat.converse.findAndJoinRoom", json!([])).await {
        // 已经连上但入房失败：有界地断开，别让写阻塞拖住失败上报。
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), socket.disconnect()).await;
        return Err(e.into());
    }

    event!(Level::INFO, "{}", "tailchat 已经加入房间".green());

    if config.notice_start {
        event!(Level::INFO, "正在发送启动消息");
        for (group, con) in config.notice_room {
            event!(Level::INFO, "发送启动消息到: {}|{}", con, group);
            let startup_msg =
                crate::data_struct::tailchat::messages::SendingMessage::new_without_meta(
                    format!("{}\n启动成功", sharded_status.host.context.version_str()),
                    con.clone(),
                    Some(group.clone()),
                );
            // 反正是 tailchat, 不需要等, 直接发
            if let Err(e) = socket.emit("chat.message.sendMessage", startup_msg.as_value()).await {
                event!(Level::ERROR, "发送启动消息失败: {}", e);
            }
        }
    }

    stop_reciver.await.ok();
    event!(Level::INFO, "socketio client stopping");
    // rust-socketio 0.8.1 起异步 `disconnect` 是尽力而为：关闭报文发不出去（例如对端
    // 已经断开）也返回 Ok，所以这里不再需要专门识别 "AlreadyClosed"。
    let _ = socket.disconnect().await;
    event!(Level::INFO, "socketio client stopped");
    Ok(())
}
