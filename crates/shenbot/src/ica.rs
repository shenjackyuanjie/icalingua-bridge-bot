//! Icalingua bridge 的 Socket.IO 客户端入口和事件注册。
use crate::host::BotHost;
use std::sync::Arc;

pub mod candidate;
pub mod client;
pub mod connection;
pub mod event_diagnostics;
pub mod event_state;
pub mod events;
pub mod message_cache;

use std::time::{Duration, Instant};

use colored::Colorize;
use futures_util::future::BoxFuture;
use rust_socketio::asynchronous::{Client, ClientBuilder};
use rust_socketio::{Event, Payload, TransportType, async_callback};
use serde_json::Value as JsonValue;
use tokio::sync::mpsc;
use tracing::{Level, event, span};

use crate::StopGetter;
use crate::config::IcaConfig;
use crate::error::{ClientResult, IcaError};

pub const ICA_PROTOCOL_VERSION: &str = "2.26.10";
const MAX_RECONNECT_ATTEMPTS: usize = 5;
const MAX_RECONNECT_BACKOFF_SECS: u64 = 30;

#[derive(Debug)]
enum ConnectionSignal {
    Disconnected,
    AuthFailed(String),
    Fatal(String),
}

impl ConnectionSignal {
    fn terminal_error(self) -> Option<IcaError> {
        match self {
            Self::Disconnected => None,
            Self::AuthFailed(message) => Some(IcaError::AuthFailed(message)),
            Self::Fatal(message) => Some(IcaError::Fatal(message)),
        }
    }
}

/// 返回第 `attempt` 次重连前的指数退避时间。
pub(crate) fn reconnect_delay(attempt: usize) -> Duration {
    let exponent = attempt.saturating_sub(1).min(5) as u32;
    Duration::from_secs((1_u64 << exponent).min(MAX_RECONNECT_BACKOFF_SECS))
}

#[derive(Debug, Default)]
struct ReconnectState {
    attempts: usize,
}

impl ReconnectState {
    fn connected(&mut self) { self.attempts = 0; }

    fn next_retry(&mut self) -> Option<(usize, Duration)> {
        if self.attempts >= MAX_RECONNECT_ATTEMPTS {
            return None;
        }
        self.attempts += 1;
        Some((self.attempts, reconnect_delay(self.attempts)))
    }
}

async fn wait_for_retry(delay: Duration, stop_receiver: &mut StopGetter) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => true,
        _ = stop_receiver => false,
    }
}

fn payload_summary(payload: &Payload) -> String {
    match payload {
        Payload::Text(values) => {
            format!("Bridge 错误通知（{} 个参数，原始内容不写日志）", values.len())
        }
        Payload::Binary(_) => "二进制错误详情".to_string(),
        _ => "无错误详情".to_string(),
    }
}

fn build_client(
    config: &IcaConfig,
    signal_tx: mpsc::UnboundedSender<ConnectionSignal>,
    host: &Arc<BotHost>,
    connection_generation: u64,
) -> ClientBuilder {
    let disconnect_tx = signal_tx.clone();
    let auth_failed_tx = signal_tx.clone();
    let signing_failed_tx = signal_tx.clone();
    let fatal_tx = signal_tx.clone();
    let message_tx = signal_tx;
    let context = host.context.clone();
    let message_host = host.clone();
    let fatal_host = host.clone();
    let disconnect_host = host.clone();

    ClientBuilder::new(config.host.clone())
        .transport_type(TransportType::Websocket)
        // 重连只由 start_ica 监督并创建新连接代，不能让库在旧代内部替换 socket。
        .reconnect(false)
        .on_any(crate::async_any_callback_with_state!(events::any_event, host))
        .on(
            Event::Close,
            move |_payload: Payload, _client: Client| -> BoxFuture<'static, ()> {
                let signal_tx = disconnect_tx.clone();
                let host = disconnect_host.clone();
                Box::pin(async move {
                    host.ica_connection().disconnect(connection_generation);
                    let _ = signal_tx.send(ConnectionSignal::Disconnected);
                })
            },
        )
        .on(
            "requireAuth",
            move |payload: Payload, client: Client| -> BoxFuture<'static, ()> {
                let signal_tx = signing_failed_tx.clone();
                let context = context.clone();
                Box::pin(async move {
                    if let Err(error) = client::sign_callback(payload, client, &context).await {
                        event!(Level::ERROR, "Bridge 签名失败: {error}");
                        let _ = signal_tx.send(ConnectionSignal::AuthFailed(error.to_string()));
                    }
                })
            },
        )
        .on("message", move |payload: Payload, client: Client| -> BoxFuture<'static, ()> {
            let signal_tx = message_tx.clone();
            let host = message_host.clone();
            Box::pin(async move {
                let message_name = match &payload {
                    Payload::Text(values) => values.first().and_then(JsonValue::as_str),
                    _ => None,
                };
                let is_auth_failed = message_name == Some("authFailed");
                let is_handshake =
                    matches!(message_name, Some("authSucceed" | "authFailed" | "authRequired"));
                let summary = payload_summary(&payload);
                if !is_handshake {
                    events::bridge_event(&payload, &client, &host, "message").await;
                }
                events::connect_callback(payload, client).await;
                if is_auth_failed {
                    let _ = signal_tx.send(ConnectionSignal::AuthFailed(summary));
                }
            })
        })
        .on("authSucceed", async_callback!(events::connect_callback))
        .on(
            "authFailed",
            move |payload: Payload, client: Client| -> BoxFuture<'static, ()> {
                let signal_tx = auth_failed_tx.clone();
                Box::pin(async move {
                    let summary = payload_summary(&payload);
                    events::connect_callback(payload, client).await;
                    let _ = signal_tx.send(ConnectionSignal::AuthFailed(summary));
                })
            },
        )
        .on(
            "messageSuccess",
            crate::async_callback_with_state!(events::success_message, host),
        )
        .on("messageError", crate::async_callback_with_state!(events::failed_message, host))
        .on(
            "onlineData",
            crate::async_callback_with_state!(
                events::get_online_data,
                (host.clone(), connection_generation)
            ),
        )
        .on(
            "setOnline",
            crate::async_callback_with_state!(
                events::set_online,
                (host.clone(), connection_generation)
            ),
        )
        .on(
            "setOffline",
            crate::async_callback_with_state!(
                events::set_offline,
                (host.clone(), connection_generation)
            ),
        )
        .on("setShutUp", crate::async_callback_with_state!(events::set_shut_up, host))
        .on(
            "setAllRooms",
            crate::async_callback_with_state!(
                events::update_all_room,
                (host.clone(), connection_generation)
            ),
        )
        .on(
            "updateRoom",
            crate::async_callback_with_state!(
                events::update_room,
                (host.clone(), connection_generation)
            ),
        )
        .on(
            "setAllChatGroups",
            crate::async_callback_with_state!(events::update_chat_groups, host),
        )
        .on("syncRead", crate::async_callback_with_state!(events::sync_read, host))
        .on("setMessages", crate::async_callback_with_state!(events::set_messages, host))
        .on(
            "addMessage",
            crate::async_callback_with_state!(
                events::add_message,
                (host.clone(), connection_generation)
            ),
        )
        .on(
            "deleteMessage",
            crate::async_callback_with_state!(
                events::delete_message,
                (host.clone(), connection_generation)
            ),
        )
        .on(
            "renewMessage",
            crate::async_callback_with_state!(
                events::renew_message,
                (host.clone(), connection_generation)
            ),
        )
        .on(
            "renewMessageURL",
            crate::async_callback_with_state!(
                events::renew_message_url,
                (host.clone(), connection_generation)
            ),
        )
        .on(
            "sendAddRequest",
            crate::async_callback_with_state!(
                events::join_request,
                (host.clone(), connection_generation)
            ),
        )
        .on(
            "dbUpgradeProgress",
            crate::async_callback_with_state!(events::database_upgrade_progress, host),
        )
        .on("notifyError", crate::async_callback_with_state!(events::notify_error, host))
        .on("fatal", move |payload: Payload, client: Client| -> BoxFuture<'static, ()> {
            let signal_tx = fatal_tx.clone();
            let host = fatal_host.clone();
            Box::pin(async move {
                let summary = payload_summary(&payload);
                events::fatal_error(payload, client, host).await;
                let _ = signal_tx.send(ConnectionSignal::Fatal(summary));
            })
        })
        .on("requestSetup", crate::async_callback_with_state!(events::request_setup, host))
        .on("login-verify", crate::async_callback_with_state!(events::login_verify, host))
        .on(
            "login-qrcodeLogin",
            crate::async_callback_with_state!(events::login_qrcode, host),
        )
        .on(
            "login-smsCodeVerify",
            crate::async_callback_with_state!(events::login_sms_code, host),
        )
        .on("login-error", crate::async_callback_with_state!(events::login_error, host))
        .on("login-slider", crate::async_callback_with_state!(events::login_slider, host))
        .on("login", crate::async_callback_with_state!(events::bridge_login, host))
}

/// 监督 ICA 连接，处理停止、断线重连和不可恢复的 bridge 错误。
pub async fn start_ica(
    config: &IcaConfig,
    mut stop_receiver: StopGetter,
    host: Arc<BotHost>,
) -> ClientResult<(), IcaError> {
    let span = span!(Level::INFO, "Icalingua Client");
    let _enter = span.enter();
    event!(Level::INFO, "ica-async-rs v{} initing", crate::ICA_VERSION);

    let mut reconnect = ReconnectState::default();
    let mut startup_notice_sent = false;

    'connect: loop {
        let (signal_tx, mut signal_rx) = mpsc::unbounded_channel();
        let started = Instant::now();
        // RAII 同时覆盖正常断线、连接失败、停止和监督任务被取消。
        let connection = host.ica_connection().begin();
        let socket =
            match build_client(config, signal_tx, &host, connection.generation).connect().await {
                Ok(client) => {
                    event!(
                        Level::INFO,
                        "{}",
                        format!("socketio connected time: {:?}", started.elapsed()).on_cyan()
                    );
                    reconnect.connected();
                    client
                }
                Err(error) => {
                    host.ica_connection().disconnect(connection.generation);
                    event!(Level::ERROR, "socketio connect failed: {error}");
                    let Some((attempt, delay)) = reconnect.next_retry() else {
                        return Err(IcaError::ReconnectExhausted {
                            attempts: MAX_RECONNECT_ATTEMPTS,
                            last_error: error.to_string(),
                        });
                    };
                    event!(
                        Level::WARN,
                        "{} 秒后进行第 {}/{} 次 ICA 重连",
                        delay.as_secs(),
                        attempt,
                        MAX_RECONNECT_ATTEMPTS
                    );
                    if wait_for_retry(delay, &mut stop_receiver).await {
                        continue 'connect;
                    }
                    return Ok(());
                }
            };

        if config.notice_start && !startup_notice_sent {
            startup_notice_sent = true;
            for room in config.notice_room.iter().filter(|id| config.allows_room(**id)) {
                let startup_msg = crate::data_struct::ica::messages::SendMessage::new(
                    format!("{}\n启动成功", host.context.version_str()),
                    *room,
                    None,
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
                event!(Level::INFO, "发送启动消息到房间: {room}");
                if let Err(error) =
                    socket.emit("sendMessage", serde_json::to_value(startup_msg).unwrap()).await
                {
                    event!(Level::INFO, "启动信息发送失败 房间:{room}|e:{error}");
                }
            }
        }

        event!(Level::INFO, "{}", "ica client waiting for stop signal".purple());
        let signal = tokio::select! {
            _ = &mut stop_receiver => {
                event!(Level::INFO, "{}", "socketio client stopping".yellow());
                host.ica_connection().disconnect(connection.generation);
                let _ = socket.disconnect().await;
                return Ok(());
            }
            signal = signal_rx.recv() => signal,
        };

        host.ica_connection().disconnect(connection.generation);
        host.context.update_ica(|status| status.clear_loaded_message_counts());
        let _ = socket.disconnect().await;
        if let Some(error) = signal.and_then(ConnectionSignal::terminal_error) {
            return Err(error);
        }
        let (_, delay) = reconnect.next_retry().expect("成功连接后第一次断线必须允许重连");
        event!(Level::WARN, "{} 秒后重连 ICA", delay.as_secs());
        if wait_for_retry(delay, &mut stop_receiver).await {
            continue 'connect;
        }
        return Ok(());
    }
}

#[cfg(test)]
mod reconnect_tests {
    use std::time::Duration;

    use super::{ConnectionSignal, ReconnectState, reconnect_delay, wait_for_retry};
    use crate::error::IcaError;

    #[test]
    fn reconnect_delay_is_exponential_and_capped() {
        let seconds: Vec<u64> = (1..=5).map(|attempt| reconnect_delay(attempt).as_secs()).collect();
        assert_eq!(seconds, [1, 2, 4, 8, 16]);
        assert_eq!(reconnect_delay(10).as_secs(), 30);
    }

    #[test]
    fn successful_connection_resets_attempts_and_fifth_retry_exhausts() {
        let mut state = ReconnectState::default();
        for expected in 1..=5 {
            assert_eq!(state.next_retry().unwrap().0, expected);
        }
        assert!(state.next_retry().is_none());
        state.connected();
        assert_eq!(state.next_retry().unwrap().0, 1);
    }

    #[tokio::test]
    async fn stop_interrupts_retry_wait() {
        let (stop_sender, mut stop_receiver) = tokio::sync::oneshot::channel();
        stop_sender.send(()).unwrap();
        assert!(!wait_for_retry(Duration::from_secs(60), &mut stop_receiver).await);
    }

    #[test]
    fn auth_and_fatal_are_terminal_but_disconnect_is_not() {
        assert!(ConnectionSignal::Disconnected.terminal_error().is_none());
        assert!(matches!(
            ConnectionSignal::AuthFailed("bad key".into()).terminal_error(),
            Some(IcaError::AuthFailed(_))
        ));
        assert!(matches!(
            ConnectionSignal::Fatal("bridge stopped".into()).terminal_error(),
            Some(IcaError::Fatal(_))
        ));
    }
}
