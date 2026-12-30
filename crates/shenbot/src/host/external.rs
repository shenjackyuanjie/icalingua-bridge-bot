//! 原生插件动作与既有 ICA 连接的适配；不持有 BotHost，避免形成引用环。

use std::{
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};

use ica_ext_sdk::{
    ConnectionState, DeleteMessage, Event, GroupMember, HelloAck, HostClient, HostServices,
    HostStatus, JoinRequest, LogLevel, MessageCandidate, MessageUpdated, NewMessage, SendMessage,
    Shutdown, ShutdownReason, async_trait,
};
use rust_socketio::asynchronous::Client;
use serde_json::{Value, json};
use shen_runtime::Manager;

use crate::{
    context::BotContext,
    data_struct::ica::{all_rooms, messages},
    ica::{client, connection::Connection},
};

use super::{
    PluginAction, PluginChange,
    plugin::{PluginBackend, PluginKind, PluginRegistry, PluginSummary},
};

pub(super) struct ExternalBackend {
    core: Arc<Manager>,
    services: Arc<IcaServices>,
    watcher: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[async_trait]
impl PluginBackend for ExternalBackend {
    fn kind(&self) -> PluginKind { PluginKind::Ext }

    async fn append_plugins(&self, plugins: &mut Vec<PluginSummary>) {
        plugins.extend(self.core.summaries().into_iter().map(|entry| PluginSummary {
            name: entry.name,
            id: entry.id,
            kind: self.kind(),
            enabled: entry.enabled,
            state: Some(match entry.state.as_str() {
                "stopped" => "停止",
                "starting" => "启动中",
                "active" => "活动",
                "draining" => "排空中",
                _ => "失败",
            }),
        }));
    }

    async fn change(&self, id: &str, action: PluginAction) -> PluginChange {
        match self.core.command(id, action).await {
            Ok(true) => PluginChange::Changed,
            Ok(false) => PluginChange::Unchanged,
            Err(error) => PluginChange::Failed(anyhow::anyhow!(error)),
        }
    }
}

impl ExternalBackend {
    pub(super) fn new(
        context: &Arc<BotContext>,
        registry: &PluginRegistry,
        units: Vec<shen_runtime::Unit>,
    ) -> anyhow::Result<Self> {
        for id in units.iter().map(|unit| unit.id.as_str()) {
            registry
                .claim(id, PluginKind::Ext)
                .map_err(|_| anyhow::anyhow!("外部插件 ID 重复：{id}"))?;
        }
        let services = Arc::new(IcaServices::new(context.clone()));
        let core = Arc::new(Manager::with_services(units, context.builtin.services()));
        Ok(Self {
            core,
            services,
            watcher: Mutex::default(),
        })
    }

    pub(super) async fn start(&self) {
        self.core
            .start(HostClient::new(self.services.clone()), self.services.hello_ack().await)
            .await;
        let mut watcher = self.watcher.lock().expect("外部插件连接观察器锁被污染");
        if watcher.is_none() {
            *watcher = Some(self.services.watch(&self.core));
        }
    }

    pub(super) fn stop_accepting(&self) { self.core.stop_accepting(); }

    pub(super) async fn shutdown(&self) {
        let watcher = self.watcher.lock().expect("外部插件连接观察器锁被污染").take();
        if let Some(watcher) = watcher {
            watcher.abort();
            let _ = watcher.await;
        }
        self.core
            .stop(Shutdown {
                reason: ShutdownReason::HostExit,
                grace_ms: 30_000,
            })
            .await;
    }

    pub(super) fn dispatch_message(&self, generation: u64, message: &messages::NewMessage) {
        if let Some(snapshot) = self.services.message(generation, message) {
            self.core.dispatch(if message.msg.system {
                Event::SharedSystem(snapshot)
            } else {
                Event::NewMessage(snapshot)
            });
        }
    }

    pub(super) fn dispatch_message_candidate(&self, candidate: MessageCandidate) {
        let current = self.services.connection().current();
        if let Some(snapshot) = self.services.message_candidate(&current, candidate) {
            self.core.dispatch(Event::MessageCandidate(snapshot));
        }
    }

    pub(super) fn dispatch_rooms(&self, generation: u64) {
        if let Some(rooms) = self.services.context.builtin.room.snapshot(Some(generation)) {
            self.core.dispatch(Event::RoomsUpdated { rooms });
        }
    }

    pub(super) fn dispatch_join_request(
        &self,
        generation: u64,
        request: &all_rooms::JoinRequestRoom,
    ) {
        if let Some(snapshot) = self.services.join_request(generation, request) {
            self.core.dispatch(Event::JoinRequest(snapshot));
        }
    }

    pub(super) fn dispatch_delete(&self, generation: u64, room_id: Option<i64>, msg_id: &str) {
        if let Some(snapshot) = self.services.delete_message_event(generation, room_id, msg_id) {
            self.core.dispatch(Event::DeleteMessage(snapshot));
        }
    }

    pub(super) fn dispatch_message_updated(
        &self,
        generation: u64,
        room_id: i64,
        msg_id: &str,
        patch: &Value,
    ) {
        if let Some(snapshot) = self.services.message_updated(generation, room_id, msg_id, patch) {
            self.core.dispatch(Event::MessageUpdated(snapshot));
        }
    }
}

impl Drop for ExternalBackend {
    fn drop(&mut self) {
        if let Some(watcher) =
            self.watcher.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner).take()
        {
            watcher.abort();
        }
    }
}

const QUERY_TIMEOUT: Duration = Duration::from_secs(15);

struct IcaServices {
    logger: tokio::sync::mpsc::Sender<(String, LogLevel, String)>,
    context: Arc<BotContext>,
}

impl IcaServices {
    fn new(context: Arc<BotContext>) -> Self {
        // tracing 回调内不能再次设置线程分发器。日志不阻塞事件，最后一个发送端释放后退出。
        let (logger, mut logs) = tokio::sync::mpsc::channel::<(String, LogLevel, String)>(128);
        context.runtime.spawn(async move {
            while let Some((id, level, message)) = logs.recv().await {
                match level {
                    LogLevel::Debug => tracing::debug!(plugin = id, ?message),
                    LogLevel::Info => tracing::info!(plugin = id, ?message),
                    LogLevel::Warn => tracing::warn!(plugin = id, ?message),
                    LogLevel::Error => tracing::error!(plugin = id, ?message),
                }
            }
        });
        Self { logger, context }
    }

    fn connection(&self) -> &Connection<Client> { &self.context.ica_connection }

    /// 复用不轮询的连接观察器。断线时推送离线及空房间，重连只发布新代快照。
    pub(super) fn watch(self: &Arc<Self>, ext: &Arc<Manager>) -> tokio::task::JoinHandle<()> {
        let mut updates = self.connection().subscribe();
        let services = Arc::downgrade(self);
        let ext = Arc::downgrade(ext);
        tokio::spawn(async move {
            let mut last = None;
            loop {
                let current = updates.borrow_and_update().clone();
                {
                    let (Some(services), Some(ext)) = (services.upgrade(), ext.upgrade()) else {
                        break;
                    };
                    let state = services.state(&current);
                    let comparable = (current.generation, state.ready, state.online, state.account);
                    if last != Some(comparable) {
                        let rooms_changed =
                            last.map_or(state.ready, |(generation, ready, _, _)| {
                                generation != current.generation || ready != state.ready
                            });
                        ext.dispatch(Event::ConnectionState(state));
                        if rooms_changed {
                            ext.dispatch(Event::RoomsUpdated {
                                rooms: services
                                    .context
                                    .builtin
                                    .room
                                    .snapshot(Some(current.generation))
                                    .unwrap_or_default(),
                            });
                        }
                    }
                    last = Some(comparable);
                }
                if updates.changed().await.is_err() {
                    break;
                }
            }
        })
    }

    fn state(&self, current: &crate::ica::connection::ConnectionState<Client>) -> ConnectionState {
        ConnectionState {
            ready: self.ready_account(current).is_some(),
            online: current.online,
            account: current.account,
            generation: current.generation,
        }
    }

    fn ready_account(
        &self,
        current: &crate::ica::connection::ConnectionState<Client>,
    ) -> Option<i64> {
        self.context.expected_account.ready(current)
    }

    fn ready_generation(&self, generation: u64) -> Option<i64> {
        let current = self.connection().current();
        if current.generation != generation {
            return None;
        }
        self.ready_account(&current)
    }

    pub(super) fn message(
        &self,
        generation: u64,
        value: &messages::NewMessage,
    ) -> Option<NewMessage> {
        let account = self.ready_generation(generation)?;
        Some(self.message_snapshot(account, value))
    }

    fn message_candidate<T: Clone>(
        &self,
        current: &crate::ica::connection::ConnectionState<T>,
        candidate: MessageCandidate,
    ) -> Option<MessageCandidate> {
        self.context.builtin.permission.check_room(candidate.room_id).ok()?;
        // 候选来自过滤前的快照，不能用它抢先绑定尚未就绪的账号。
        (current.generation == candidate.connection_generation
            && self.context.expected_account.ready(current) == Some(candidate.account))
        .then_some(candidate)
    }

    fn message_snapshot(&self, account: i64, value: &messages::NewMessage) -> NewMessage {
        crate::builtin::message_snapshot(&self.context.builtin.permission, account, value)
    }

    pub(super) fn join_request(
        &self,
        generation: u64,
        request: &all_rooms::JoinRequestRoom,
    ) -> Option<JoinRequest> {
        self.ready_generation(generation)?;
        if let Some(group_id) = request.group_id {
            let room_id = if group_id > 0 { -group_id } else { group_id };
            if self.context.builtin.permission.check_room(room_id).is_err() {
                return None;
            }
        }
        Some(JoinRequest {
            comment: request.comment.clone(),
            group_id: request.group_id,
            group_name: request.group_name.clone(),
            user_id: request.user_id,
            nickname: request.nickname.clone(),
            request_type: request.request_type.clone(),
            post_type: request.post_type.clone(),
            sub_type: request.sub_type.clone(),
            time: request.time,
            tips: request.tips.clone(),
            flag: request.flag.clone(),
            source: request.source.clone(),
            self_id: request.self_id,
            age: request.age,
            sex: request.sex.clone(),
        })
    }

    pub(super) fn delete_message_event(
        &self,
        generation: u64,
        room_id: Option<i64>,
        msg_id: &str,
    ) -> Option<DeleteMessage> {
        self.ready_generation(generation)?;
        if let Some(room_id) = room_id
            && self.context.builtin.permission.check_room(room_id).is_err()
        {
            return None;
        }
        Some(DeleteMessage {
            room_id,
            msg_id: msg_id.to_owned(),
        })
    }

    pub(super) fn message_updated(
        &self,
        generation: u64,
        room_id: i64,
        msg_id: &str,
        patch: &Value,
    ) -> Option<MessageUpdated> {
        self.ready_generation(generation)?;
        if self.context.builtin.permission.check_room(room_id).is_err() {
            return None;
        }
        Some(MessageUpdated {
            room_id,
            msg_id: msg_id.to_owned(),
            patch: patch.clone(),
        })
    }

    fn admin_list(&self) -> &[i64] {
        self.context
            .config
            .ica
            .as_ref()
            .map_or(&[], |config| config.admin_list.as_slice())
    }

    fn decode_and_cache_query(
        &self,
        generation: u64,
        account: i64,
        room_id: i64,
        values: Vec<Value>,
    ) -> Result<Vec<NewMessage>, String> {
        let messages =
            self.context.builtin.message.finish_query(generation, room_id, values, true)?;
        Ok(messages.iter().map(|message| self.message_snapshot(account, message)).collect())
    }
}

impl IcaServices {
    async fn hello_ack(&self) -> HelloAck {
        let current = self.connection().current();
        let startup_time_ms = self
            .context
            .startup_time()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_millis()).ok())
            .unwrap_or(0);
        HelloAck {
            client_id: self.context.client_id().to_owned(),
            connection: self.state(&current),
            self_id: self.context.expected_account.get(),
            admin_list: self.admin_list().to_vec(),
            rooms: self.context.builtin.room.snapshot(Some(current.generation)).unwrap_or_default(),
            host_version: crate::VERSION.to_owned(),
            version_str: self.context.version_str(),
            ica_version: crate::ICA_VERSION.to_owned(),
            startup_time_ms,
        }
    }
}
#[async_trait]
impl HostServices for IcaServices {
    fn log(&self, id: &str, level: LogLevel, message: String) {
        let _ = self.logger.try_send((id.to_owned(), level, message));
    }
    async fn send_message(&self, action: SendMessage) -> Result<(), String> {
        self.context.builtin.message.send_message(action).await
    }

    async fn get_nt_pic_url(&self, file_id: String) -> Result<String, String> {
        self.context.builtin.message.get_nt_pic_url(None, file_id, "").await
    }

    async fn set_group_ban(&self, room_id: i64, user_id: i64, duration: u64) -> Result<(), String> {
        self.context.builtin.room.set_group_ban(None, room_id, user_id, duration).await
    }

    async fn send_room_sign_in(&self, room_id: i64) -> Result<(), String> {
        self.context.builtin.room.send_room_sign_in(None, room_id).await
    }

    async fn delete_message(&self, room_id: i64, msg_id: String) -> Result<(), String> {
        self.context.builtin.message.delete_message(None, room_id, msg_id).await
    }

    async fn send_poke(&self, room_id: i64, user_id: i64) -> Result<(), String> {
        self.context.builtin.room.send_poke(None, room_id, user_id).await
    }

    async fn fetch_messages(
        &self,
        room_id: i64,
        options: Option<Value>,
    ) -> Result<Vec<NewMessage>, String> {
        self.context.builtin.permission.check_room(room_id)?;
        let (generation, account, socket) = self.context.builtin.permission.current_client(None)?;
        let values = client::bridge::fetch_messages(
            &socket,
            room_id,
            options.unwrap_or_else(|| json!({})),
            QUERY_TIMEOUT,
        )
        .await?;
        self.decode_and_cache_query(generation, account, room_id, values)
    }

    async fn search_messages(
        &self,
        room_id: i64,
        keyword: String,
        offset: usize,
        sender_id: Option<i64>,
        start_time: Option<i64>,
        end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String> {
        self.context.builtin.permission.check_room(room_id)?;
        if keyword.is_empty() {
            return Err("搜索关键词不能为空".into());
        }
        let (generation, account, socket) = self.context.builtin.permission.current_client(None)?;
        let values = client::bridge::search_messages(
            &socket,
            room_id,
            &keyword,
            offset,
            sender_id,
            start_time,
            end_time,
            QUERY_TIMEOUT,
        )
        .await?;
        self.decode_and_cache_query(generation, account, room_id, values)
    }

    async fn query_host_status(&self) -> Result<HostStatus, String> {
        self.context.builtin.status.query_host_status()
    }

    async fn get_group_members(&self, room_id: i64) -> Result<Vec<GroupMember>, String> {
        self.context.builtin.room.members(None, room_id, false).await
    }

    async fn get_muted_group_members(&self, room_id: i64) -> Result<Vec<GroupMember>, String> {
        self.context.builtin.room.members(None, room_id, true).await
    }

    async fn get_friends(&self) -> Result<Vec<Value>, String> {
        self.context.builtin.room.get_friends(None, QUERY_TIMEOUT).await
    }

    async fn get_groups(&self) -> Result<Vec<Value>, String> {
        self.context.builtin.room.get_groups(None, QUERY_TIMEOUT).await
    }

    async fn get_system_messages(&self) -> Result<Value, String> {
        self.context.builtin.room.get_system_messages(None, QUERY_TIMEOUT).await
    }

    async fn get_forward_messages(
        &self,
        res_id: String,
        file_name: Option<String>,
    ) -> Result<Vec<NewMessage>, String> {
        if res_id.trim().is_empty() {
            return Err("转发资源 ID 不能为空".into());
        }
        let (generation, account, socket) = self.context.builtin.permission.current_client(None)?;
        let values = client::bridge::get_forward_messages(
            &socket,
            &res_id,
            file_name.as_deref(),
            QUERY_TIMEOUT,
        )
        .await?;
        // 合并转发资源 room_id 为 0，不混入真实会话缓存。
        let messages = self.context.builtin.message.finish_query(generation, 0, values, false)?;
        Ok(messages.iter().map(|message| self.message_snapshot(account, message)).collect())
    }

    async fn fetch_messages_by_sender(
        &self,
        room_id: i64,
        sender_id: i64,
        offset: usize,
        snapshot_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String> {
        self.context.builtin.permission.check_room(room_id)?;
        if sender_id <= 0 {
            return Err("目标发言人 ID 必须为正数".into());
        }
        let (generation, account, socket) = self.context.builtin.permission.current_client(None)?;
        let values = client::bridge::fetch_messages_by_sender(
            &socket,
            room_id,
            sender_id,
            offset,
            snapshot_time,
            QUERY_TIMEOUT,
        )
        .await?;
        self.decode_and_cache_query(generation, account, room_id, values)
    }

    async fn fetch_messages_around(
        &self,
        room_id: i64,
        msg_id: String,
        before: usize,
        after: usize,
    ) -> Result<Vec<NewMessage>, String> {
        self.context.builtin.permission.check_room(room_id)?;
        if msg_id.trim().is_empty() {
            return Err("消息 ID 不能为空".into());
        }
        let (generation, account, socket) = self.context.builtin.permission.current_client(None)?;
        let values = client::bridge::fetch_messages_around(
            &socket,
            room_id,
            &msg_id,
            before,
            after,
            QUERY_TIMEOUT,
        )
        .await?;
        self.decode_and_cache_query(generation, account, room_id, values)
    }

    async fn fetch_image_messages(
        &self,
        room_id: i64,
        offset: usize,
        end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String> {
        self.context.builtin.permission.check_room(room_id)?;
        let (generation, account, socket) = self.context.builtin.permission.current_client(None)?;
        let values =
            client::bridge::fetch_image_messages(&socket, room_id, offset, end_time, QUERY_TIMEOUT)
                .await?;
        self.decode_and_cache_query(generation, account, room_id, values)
    }

    async fn get_loaded_messages(
        &self,
        room_id: i64,
        limit: usize,
    ) -> Result<Vec<NewMessage>, String> {
        self.context.builtin.cache.get_loaded_messages(room_id, limit)
    }

    async fn handle_request(
        &self,
        request_type: String,
        flag: String,
        accept: bool,
    ) -> Result<(), String> {
        self.context.builtin.room.handle_request(None, request_type, flag, accept).await
    }

    async fn report_read(&self, message_id: String) -> Result<(), String> {
        self.context.builtin.message.report_read(None, message_id).await
    }

    async fn send_merged_forward(
        &self,
        room_id: i64,
        nodes: Value,
        dm: Option<bool>,
        origin: Option<i64>,
    ) -> Result<(), String> {
        self.context
            .builtin
            .message
            .send_merged_forward(None, room_id, nodes, dm, origin)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BotConfig, IcaConfig};

    fn test_services(allow_rooms: Option<Vec<i64>>, self_id: i64) -> IcaServices {
        let config = BotConfig {
            enable_ica: true,
            ica: Some(IcaConfig {
                private_key: String::new(),
                host: "http://127.0.0.1:1".into(),
                self_id,
                notice_room: Vec::new(),
                notice_start: false,
                admin_list: Vec::new(),
                filter_list: Vec::new(),
                allow_rooms,
            }),
            ..BotConfig::default()
        };
        let context = BotContext::new_with_http_client(
            config,
            tokio::runtime::Handle::current(),
            reqwest::Client::new(),
        )
        .unwrap();
        IcaServices::new(context)
    }

    #[tokio::test]
    async fn allow_rooms_and_input_validation_guard_new_actions() {
        let services = test_services(Some(vec![-42]), 10001);
        for room_id in [0, -43] {
            assert!(services.set_group_ban(room_id, 20, 60).await.is_err());
            assert!(services.send_room_sign_in(room_id).await.is_err());
            assert!(services.delete_message(room_id, "m1".into()).await.is_err());
            assert!(services.send_poke(room_id, 20).await.is_err());
            assert!(services.fetch_messages(room_id, None).await.is_err());
            assert!(
                services
                    .search_messages(room_id, "hi".into(), 0, None, None, None)
                    .await
                    .is_err()
            );
            assert!(services.get_group_members(room_id).await.is_err());
            assert!(services.get_muted_group_members(room_id).await.is_err());
            assert!(services.fetch_messages_by_sender(room_id, 20, 0, None).await.is_err());
            assert!(services.fetch_messages_around(room_id, "m1".into(), 5, 5).await.is_err());
            assert!(services.fetch_image_messages(room_id, 0, None).await.is_err());
            assert!(services.get_loaded_messages(room_id, 10).await.is_err());
            assert!(
                services
                    .send_merged_forward(
                        room_id,
                        json!([{"user_id": 20, "message": "hi"}]),
                        None,
                        None,
                    )
                    .await
                    .is_err()
            );
        }
        assert!(
            services
                .search_messages(-42, String::new(), 0, None, None, None)
                .await
                .unwrap_err()
                .contains("关键词")
        );
        assert!(
            services
                .set_group_ban(-42, 20, client::GROUP_BAN_MAX_DURATION + 1)
                .await
                .unwrap_err()
                .contains("禁言时长")
        );
        assert!(services.get_group_members(42).await.is_err());
        assert!(services.get_forward_messages("  ".into(), None).await.is_err());
        assert!(services.fetch_messages_by_sender(-42, 0, 0, None).await.is_err());
        assert!(services.fetch_messages_around(-42, " ".into(), 5, 5).await.is_err());
        assert!(services.handle_request("invalid".into(), "f".into(), true).await.is_err());
        assert!(services.handle_request("group".into(), " ".into(), true).await.is_err());
        assert!(services.report_read(" ".into()).await.is_err());
        assert!(services.send_merged_forward(-42, json!([]), None, None).await.is_err());
    }

    #[tokio::test]
    async fn hello_ack_host_status_loaded_cache_and_candidate_guards_align_with_context() {
        let config = BotConfig {
            enable_ica: true,
            ica: Some(IcaConfig {
                private_key: String::new(),
                host: "http://127.0.0.1:1".into(),
                self_id: 10001,
                notice_room: Vec::new(),
                notice_start: false,
                admin_list: vec![99],
                filter_list: vec![77],
                allow_rooms: Some(vec![-42]),
            }),
            ..BotConfig::default()
        };
        let context = BotContext::new_with_http_client(
            config,
            tokio::runtime::Handle::current(),
            reqwest::Client::new(),
        )
        .unwrap();
        context.update_ica(|state| {
            state.qq_login = true;
            state.online_status.online = true;
            state.online_status.qqid = 10001;
            state.online_status.nick = "测试机器人".into();
            state.online_status.icalingua_info.ica_version = "2.26.10".into();
            state.online_status.icalingua_info.os_info = "Windows".into();
            state.online_status.icalingua_info.resident_set_size = "12M".into();
            state.online_status.icalingua_info.heap_used = "8M".into();
            state.online_status.icalingua_info.load = "0.1".into();
            let cached = messages::Message::new_from_json(&json!({
                "_id": "cached-1",
                "senderId": 10001,
                "username": "测试机器人",
                "content": "hello",
                "time": 1700000000000_i64
            }))
            .unwrap();
            state.store_loaded_messages(-42, vec![cached], false);
        });
        let services = IcaServices::new(context);

        let ack = services.hello_ack().await;
        assert_eq!(ack.host_version, crate::VERSION);
        assert_eq!(ack.ica_version, crate::ICA_VERSION);
        assert!(ack.version_str.contains(crate::VERSION));
        assert!(ack.startup_time_ms > 0);
        assert_eq!(ack.connection.generation, 0);

        let status = services.query_host_status().await.unwrap();
        assert!(status.qq_login);
        assert!(status.online);
        assert_eq!(status.self_id, 10001);
        assert_eq!(status.nick_name, "测试机器人");
        assert_eq!(status.bridge_ica_version, "2.26.10");
        assert_eq!(status.os_info, "Windows");
        assert_eq!(status.resident_set_size, "12M");
        assert_eq!(status.heap_used, "8M");
        assert_eq!(status.loaded_messages_count, 1);
        assert_eq!(status.load, "0.1");
        assert_eq!(status.filtered, vec![77]);

        let loaded = services.get_loaded_messages(-42, 10).await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].msg_id, "cached-1");
        assert!(loaded[0].is_from_self);

        let valid_candidate = MessageCandidate {
            version: 1,
            connection_generation: 2,
            account: 10001,
            room_id: -42,
            source_message_id: Some("c1".into()),
            sender_id: 77,
            is_self: false,
            body: "/answer 1".into(),
            quote_id: None,
            source_time: None,
            received_at: "2026-01-01T00:00:00Z".into(),
            unsupported: false,
        };
        let mut current = crate::ica::connection::ConnectionState {
            open: true,
            generation: 2,
            client: Some(()),
            account: Some(10001),
            online: true,
        };
        assert!(services.message_candidate(&current, valid_candidate.clone()).is_some());
        let wrong_room = MessageCandidate {
            room_id: -43,
            ..valid_candidate.clone()
        };
        assert!(services.message_candidate(&current, wrong_room).is_none());
        let wrong_account = MessageCandidate {
            account: 20002,
            ..valid_candidate.clone()
        };
        assert!(services.message_candidate(&current, wrong_account.clone()).is_none());

        let unbound = test_services(None, 0);
        current.online = false;
        current.account = Some(wrong_account.account);
        assert!(unbound.message_candidate(&current, wrong_account).is_none());
        assert_eq!(unbound.hello_ack().await.self_id, None);
        current.online = true;
        current.account = Some(valid_candidate.account);
        assert!(unbound.message_candidate(&current, valid_candidate).is_some());
        assert_eq!(unbound.hello_ack().await.self_id, Some(10001));
    }
}
