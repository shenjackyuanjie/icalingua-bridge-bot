//! 外部插件动作与既有 ICA 连接的适配；不持有 BotHost，避免形成引用环。

use std::{
    sync::{Arc, Mutex, RwLock},
    time::{Duration, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ica_ext_sdk::{
    ConnectionState, DeleteMessage, GroupMember, HelloAck, HostStatus, HostToPlugin, Image,
    JoinRequest, MessageCandidate, MessageFile, MessageUpdated, NewMessage, ReplyMessage, Room,
    SendMessage, async_trait,
};
use rust_socketio::asynchronous::Client;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use crate::{
    config::ExtPluginConfig,
    context::BotContext,
    data_struct::ica::{all_rooms, files, group_members, messages},
    ext::{ExtHostServices, ExtPluginHost, ExtPluginState},
    ica::{client, connection::Connection},
};

use super::{
    ExpectedAccount, PluginAction, PluginChange,
    plugin::{PluginBackend, PluginKind, PluginRegistry, PluginSummary, already_applied},
};

pub(super) struct ExternalBackend {
    core: Arc<ExtPluginHost>,
    services: Arc<IcaServices>,
    watcher: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[async_trait]
impl PluginBackend for ExternalBackend {
    fn kind(&self) -> PluginKind { PluginKind::Ext }

    async fn append_plugins(&self, plugins: &mut Vec<PluginSummary>) {
        plugins.extend(self.core.summaries().into_iter().map(|entry| PluginSummary {
            name: entry.name.unwrap_or_else(|| entry.id.clone()),
            id: entry.id,
            kind: self.kind(),
            enabled: entry.enabled,
            state: Some(match entry.state {
                ExtPluginState::Stopped => "停止",
                ExtPluginState::Starting => "启动中",
                ExtPluginState::Active => "活动",
                ExtPluginState::Draining => "排空中",
                ExtPluginState::Backoff => "等待重启",
                ExtPluginState::Failed => "失败",
            }),
        }));
    }

    async fn change(&self, id: &str, action: PluginAction) -> PluginChange {
        if !self.core.contains(id) {
            return PluginChange::NotFound;
        }
        if self
            .core
            .unit_enabled(id)
            .is_some_and(|enabled| already_applied(action, enabled))
        {
            return PluginChange::Unchanged;
        }
        match self.core.change(id, action).await {
            Ok(true) => PluginChange::Changed,
            Ok(false) => PluginChange::Unchanged,
            Err(error) => PluginChange::Failed(error.into()),
        }
    }
}

impl ExternalBackend {
    pub(super) fn new(
        context: &Arc<BotContext>,
        registry: &PluginRegistry,
        expected_account: ExpectedAccount,
    ) -> anyhow::Result<Self> {
        // 与 Python 共用插件目录；即使禁用了 Python，也沿用显式设置的插件路径。
        let directory =
            context.config.py.as_ref().map_or("./plugins", |py| py.plugin_path.as_str());
        let units = crate::config::load_units(std::path::Path::new(directory))?;
        let config = context.config.ext.clone().unwrap_or_default();
        // 在 Python 首次扫描前保留 unit 以及子插件的 ID，含未启用的插件。
        for id in units.iter().flat_map(ExtPluginConfig::reserved_ids) {
            registry
                .claim(id, PluginKind::Ext)
                .map_err(|_| anyhow::anyhow!("外部插件 ID 重复：{id}"))?;
        }
        let services = Arc::new(IcaServices::new(context.clone(), expected_account));
        let core = Arc::new(ExtPluginHost::new(config, units, services.clone())?);
        Ok(Self {
            core,
            services,
            watcher: Mutex::default(),
        })
    }

    pub(super) async fn start(&self) {
        self.core.start_enabled().await;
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
        self.core.shutdown().await;
    }

    pub(super) fn dispatch_message(&self, generation: u64, message: &messages::NewMessage) {
        if let Some(snapshot) = self.services.message(generation, message) {
            if message.msg.system {
                self.core.dispatch_system_message(snapshot);
            } else {
                self.core.dispatch(HostToPlugin::NewMessage(snapshot));
            }
        }
    }

    pub(super) fn dispatch_message_candidate(&self, candidate: MessageCandidate) {
        let current = self.services.connection().current();
        if let Some(snapshot) = self.services.message_candidate(&current, candidate) {
            self.core.dispatch(HostToPlugin::MessageCandidate(snapshot));
        }
    }

    pub(super) fn dispatch_rooms(&self, generation: u64, rooms: &[all_rooms::Room], full: bool) {
        if let Some(rooms) = self.services.update_rooms(generation, rooms, full) {
            self.core.dispatch(HostToPlugin::RoomsUpdated { rooms });
        }
    }

    pub(super) fn dispatch_join_request(
        &self,
        generation: u64,
        request: &all_rooms::JoinRequestRoom,
    ) {
        if let Some(snapshot) = self.services.join_request(generation, request) {
            self.core.dispatch(HostToPlugin::JoinRequest(snapshot));
        }
    }

    pub(super) fn dispatch_delete(&self, generation: u64, room_id: Option<i64>, msg_id: &str) {
        if let Some(snapshot) = self.services.delete_message_event(generation, room_id, msg_id) {
            self.core.dispatch(HostToPlugin::DeleteMessage(snapshot));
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
            self.core.dispatch(HostToPlugin::MessageUpdated(snapshot));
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

// NDJSON 只传路径；路径与内联附件共享一个独立的解码后总量预算。
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const QUERY_TIMEOUT: Duration = Duration::from_secs(15);

struct IcaServices {
    context: Arc<BotContext>,
    expected_account: ExpectedAccount,
    // 不能在重连或换 QQ 后把上一连接的群名装入 hello_ack。
    rooms: RwLock<(u64, Vec<Room>)>,
}

impl IcaServices {
    fn new(context: Arc<BotContext>, expected_account: ExpectedAccount) -> Self {
        Self {
            context,
            expected_account,
            rooms: RwLock::default(),
        }
    }

    fn connection(&self) -> &Connection<Client> { &self.context.ica_connection }

    /// 复用不轮询的连接观察器。断线时推送离线及空房间，重连只发布新代快照。
    pub(super) fn watch(self: &Arc<Self>, ext: &Arc<ExtPluginHost>) -> tokio::task::JoinHandle<()> {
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
                        ext.dispatch(HostToPlugin::ConnectionState(state));
                        if rooms_changed {
                            ext.dispatch(HostToPlugin::RoomsUpdated {
                                rooms: services.rooms(&current),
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
        self.expected_account.ready(current)
    }

    pub(super) fn update_rooms(
        &self,
        generation: u64,
        rooms: &[all_rooms::Room],
        full: bool,
    ) -> Option<Vec<Room>> {
        let mut snapshot = self.rooms.write().expect("外部插件房间锁被污染");
        let current = self.connection().current();
        if !current.open || current.generation != generation || (!full && snapshot.0 != generation)
        {
            return None;
        }
        let updated = rooms
            .iter()
            .map(|room| Room {
                room_id: room.room_id,
                room_name: room.room_name.clone(),
                utime: room.utime,
                unread_count: room.unread_count,
                priority: room.priority,
            })
            .collect::<Vec<_>>();
        *snapshot = (generation, updated.clone());
        self.ready_account(&current).map(|_| updated)
    }

    pub(super) fn rooms(
        &self,
        current: &crate::ica::connection::ConnectionState<Client>,
    ) -> Vec<Room> {
        let snapshot = self.rooms.read().expect("外部插件房间锁被污染");
        if snapshot.0 == current.generation && self.ready_account(current).is_some() {
            snapshot.1.clone()
        } else {
            Vec::new()
        }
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
        let allowed = self
            .context
            .config
            .ica
            .as_ref()
            .is_none_or(|config| config.allows_room(candidate.room_id));
        if !allowed {
            return None;
        }
        // 候选来自过滤前的快照，不能用它抢先绑定尚未就绪的账号。
        (current.generation == candidate.connection_generation
            && self.expected_account.ready(current) == Some(candidate.account))
        .then_some(candidate)
    }

    fn message_snapshot(&self, account: i64, value: &messages::NewMessage) -> NewMessage {
        let message = &value.msg;
        NewMessage {
            room_id: value.room_id,
            msg_id: message.msg_id.clone(),
            sender_id: message.sender_id,
            sender_name: message.sender_name.clone(),
            role: message.role.clone(),
            content: message.content.clone(),
            time_ms: message.time.timestamp_millis(),
            is_from_self: account == message.sender_id,
            is_admin: self.admin_list().contains(&message.sender_id),
            is_reply: message.reply.is_some(),
            reply_to: message.reply.as_ref().map(reply_snapshot),
            files: message.files.iter().map(file_snapshot).collect(),
        }
    }

    pub(super) fn join_request(
        &self,
        generation: u64,
        request: &all_rooms::JoinRequestRoom,
    ) -> Option<JoinRequest> {
        self.ready_generation(generation)?;
        if let Some(group_id) = request.group_id {
            let room_id = if group_id > 0 { -group_id } else { group_id };
            if !self.context.config.ica().allows_room(room_id) {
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
            && !self.context.config.ica().allows_room(room_id)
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
        if !self.context.config.ica().allows_room(room_id) {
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

    fn check_room(&self, room_id: i64) -> Result<(), String> {
        if room_id == 0 {
            return Err("房间 ID 不能为 0".into());
        }
        if !self.context.config.ica().allows_room(room_id) {
            return Err("该房间不在宿主的 ICA 允许列表中".into());
        }
        Ok(())
    }

    fn current_client(&self, generation: Option<u64>) -> Result<(u64, i64, Client), String> {
        let current = self.connection().current();
        if generation.is_some_and(|generation| generation != current.generation) {
            return Err("ICA 连接已换代，动作未发送".into());
        }
        let account = self
            .ready_account(&current)
            .ok_or_else(|| "ICA 连接未就绪或 QQ 账号不匹配".to_string())?;
        current
            .client
            .map(|client| (current.generation, account, client))
            .ok_or_else(|| "ICA 连接未就绪".into())
    }

    fn decode_and_cache_query(
        &self,
        generation: u64,
        account: i64,
        room_id: i64,
        values: Vec<Value>,
    ) -> Result<Vec<NewMessage>, String> {
        let messages = client::bridge::decode_query_messages(values, room_id, true)?;
        {
            let updates = self.connection().subscribe();
            let current = updates.borrow();
            if current.generation != generation || self.ready_account(&current) != Some(account) {
                return Err("ICA 连接或账号已切换，丢弃查询结果".into());
            }
            self.context.update_ica(|status| {
                let mut rooms = std::collections::HashMap::<i64, Vec<messages::Message>>::new();
                for message in &messages {
                    if message.room_id != 0 {
                        rooms.entry(message.room_id).or_default().push(message.msg.clone());
                    }
                }
                for (room, items) in rooms {
                    status.store_loaded_messages(room, items, false);
                }
            });
        }
        Ok(messages.iter().map(|message| self.message_snapshot(account, message)).collect())
    }
}

#[async_trait]
impl ExtHostServices for IcaServices {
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
            self_id: self.expected_account.get(),
            admin_list: self.admin_list().to_vec(),
            rooms: self.rooms(&current),
            host_version: crate::VERSION.to_owned(),
            version_str: self.context.version_str(),
            ica_version: crate::ICA_VERSION.to_owned(),
            startup_time_ms,
        }
    }

    async fn send_message(&self, action: SendMessage) -> Result<(), String> {
        let (generation, _, _) = self.current_client(None)?;
        self.check_room(action.room_id)?;
        let reply = action
            .reply_to
            .map(|id| {
                self.context
                    .read_ica(|state| {
                        state
                            .loaded_messages
                            .get_by_id(action.room_id, &id)
                            .map(messages::Message::as_reply)
                    })
                    .ok_or_else(|| "引用消息不在目标房间的已加载缓存中".to_owned())
            })
            .transpose()?;
        let mut message =
            messages::SendMessage::new(action.text.unwrap_or_default(), action.room_id, reply);
        let mut remaining = MAX_IMAGE_BYTES;
        let sticker = action.images.first().is_some_and(|image| image.as_sticker);
        for image in action.images {
            if sticker != image.as_sticker {
                return Err("同一条 ICA 消息中的图片必须使用一致的贴纸选项".into());
            }
            let (bytes, mime) = read_image(image, remaining).await?;
            remaining -= bytes.len();
            message.add_img(&bytes, &mime);
        }
        message.sticker = sticker;
        let (_, _, socket) = self.current_client(Some(generation))?;
        // 复用现有 Socket.IO 文本 / HTTP 媒体发送，成功只表示 Bridge 受理。
        match tokio::time::timeout(
            SEND_TIMEOUT,
            client::send_message(&socket, &message, &self.context),
        )
        .await
        {
            Ok(true) => Ok(()),
            Ok(false) => Err("Bridge 未受理消息".into()),
            Err(_) => Err("发送消息超时，无法确认 Bridge 是否受理".into()),
        }
    }

    async fn get_nt_pic_url(&self, file_id: String) -> Result<String, String> {
        let (generation, _, socket) = self.current_client(None)?;
        // oicq Bridge 的第二个位置参数保留，oicq 通过 file_id 本身解析资源。
        let url = client::get_nt_pic_url_by_file_id(&socket, &file_id, "").await?;
        self.current_client(Some(generation))?;
        Ok(url)
    }

    async fn set_group_ban(&self, room_id: i64, user_id: i64, duration: u64) -> Result<(), String> {
        self.check_room(room_id)?;
        if room_id > 0 {
            return Err("不能在私聊中禁言用户".into());
        }
        if user_id <= 0 {
            return Err("目标用户 ID 必须为正数".into());
        }
        if duration > client::GROUP_BAN_MAX_DURATION {
            return Err(format!("禁言时长不能超过 {} 秒", client::GROUP_BAN_MAX_DURATION));
        }
        let (_, _, socket) = self.current_client(None)?;
        if client::set_group_ban(&socket, room_id, user_id, duration).await {
            Ok(())
        } else {
            Err("Bridge 未受理禁言请求".into())
        }
    }

    async fn send_room_sign_in(&self, room_id: i64) -> Result<(), String> {
        self.check_room(room_id)?;
        if room_id > 0 {
            return Err("不能向私聊发送签到信息".into());
        }
        if room_id == i64::MIN {
            return Err("房间 ID 无效".into());
        }
        let (_, _, socket) = self.current_client(None)?;
        if client::send_room_sign_in(&socket, room_id).await {
            Ok(())
        } else {
            Err("Bridge 未受理签到请求".into())
        }
    }

    async fn delete_message(&self, room_id: i64, msg_id: String) -> Result<(), String> {
        self.check_room(room_id)?;
        if msg_id.trim().is_empty() {
            return Err("消息 ID 不能为空".into());
        }
        let (_, _, socket) = self.current_client(None)?;
        let message = messages::DeleteMessage::new(room_id, msg_id);
        if client::delete_message(&socket, &message).await {
            Ok(())
        } else {
            Err("Bridge 未受理撤回请求".into())
        }
    }

    async fn send_poke(&self, room_id: i64, user_id: i64) -> Result<(), String> {
        self.check_room(room_id)?;
        if user_id <= 0 || room_id == i64::MIN {
            return Err("戳一戳目标无效".into());
        }
        let (_, _, socket) = self.current_client(None)?;
        if client::send_poke(&socket, room_id, user_id).await {
            Ok(())
        } else {
            Err("Bridge 未受理戳一戳请求".into())
        }
    }

    async fn fetch_messages(
        &self,
        room_id: i64,
        options: Option<Value>,
    ) -> Result<Vec<NewMessage>, String> {
        self.check_room(room_id)?;
        let (generation, account, socket) = self.current_client(None)?;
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
        self.check_room(room_id)?;
        if keyword.is_empty() {
            return Err("搜索关键词不能为空".into());
        }
        let (generation, account, socket) = self.current_client(None)?;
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
        let filtered = self
            .context
            .config
            .ica
            .as_ref()
            .map_or_else(Vec::new, |config| config.filter_list.clone());
        Ok(self.context.read_ica(|state| HostStatus {
            qq_login: state.qq_login,
            online: state.online_status.online,
            self_id: state.online_status.qqid,
            nick_name: state.online_status.nick.clone(),
            bridge_ica_version: state.online_status.icalingua_info.ica_version.clone(),
            os_info: state.online_status.icalingua_info.os_info.clone(),
            resident_set_size: state.online_status.icalingua_info.resident_set_size.clone(),
            heap_used: state.online_status.icalingua_info.heap_used.clone(),
            loaded_messages_count: state.loaded_messages_count(),
            load: state.online_status.icalingua_info.load.clone(),
            filtered,
        }))
    }

    async fn get_group_members(&self, room_id: i64) -> Result<Vec<GroupMember>, String> {
        self.check_room(room_id)?;
        if room_id >= 0 {
            return Err("群成员查询只支持群聊房间".into());
        }
        let (generation, _, socket) = self.current_client(None)?;
        let members = client::get_group_members(&socket, room_id)
            .await
            .map_err(|error| error.to_string())?;
        self.current_client(Some(generation))?;
        Ok(members.into_iter().map(group_member_snapshot).collect())
    }

    async fn get_muted_group_members(&self, room_id: i64) -> Result<Vec<GroupMember>, String> {
        self.check_room(room_id)?;
        if room_id >= 0 {
            return Err("群成员查询只支持群聊房间".into());
        }
        let (generation, _, socket) = self.current_client(None)?;
        let members = client::get_muted_group_members(&socket, room_id)
            .await
            .map_err(|error| error.to_string())?;
        self.current_client(Some(generation))?;
        Ok(members.into_iter().map(group_member_snapshot).collect())
    }

    async fn get_friends(&self) -> Result<Vec<Value>, String> {
        let (generation, _, socket) = self.current_client(None)?;
        let friends = client::bridge::get_friends(&socket, QUERY_TIMEOUT).await?;
        self.current_client(Some(generation))?;
        Ok(friends)
    }

    async fn get_groups(&self) -> Result<Vec<Value>, String> {
        let (generation, _, socket) = self.current_client(None)?;
        let groups = client::bridge::get_groups(&socket, QUERY_TIMEOUT).await?;
        self.current_client(Some(generation))?;
        Ok(groups)
    }

    async fn get_system_messages(&self) -> Result<Value, String> {
        let (generation, _, socket) = self.current_client(None)?;
        let messages = client::bridge::get_system_messages(&socket, QUERY_TIMEOUT).await?;
        self.current_client(Some(generation))?;
        Ok(messages)
    }

    async fn get_forward_messages(
        &self,
        res_id: String,
        file_name: Option<String>,
    ) -> Result<Vec<NewMessage>, String> {
        if res_id.trim().is_empty() {
            return Err("转发资源 ID 不能为空".into());
        }
        let (generation, account, socket) = self.current_client(None)?;
        let values = client::bridge::get_forward_messages(
            &socket,
            &res_id,
            file_name.as_deref(),
            QUERY_TIMEOUT,
        )
        .await?;
        // 合并转发资源 room_id 为 0，不混入真实会话缓存。
        let messages = client::bridge::decode_query_messages(values, 0, false)?;
        self.current_client(Some(generation))?;
        Ok(messages.iter().map(|message| self.message_snapshot(account, message)).collect())
    }

    async fn fetch_messages_by_sender(
        &self,
        room_id: i64,
        sender_id: i64,
        offset: usize,
        snapshot_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String> {
        self.check_room(room_id)?;
        if sender_id <= 0 {
            return Err("目标发言人 ID 必须为正数".into());
        }
        let (generation, account, socket) = self.current_client(None)?;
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
        self.check_room(room_id)?;
        if msg_id.trim().is_empty() {
            return Err("消息 ID 不能为空".into());
        }
        let (generation, account, socket) = self.current_client(None)?;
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
        self.check_room(room_id)?;
        let (generation, account, socket) = self.current_client(None)?;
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
        self.check_room(room_id)?;
        let (account, loaded) = self.context.read_ica(|state| {
            let account = self.expected_account.get().unwrap_or(state.online_status.qqid);
            (account, state.get_loaded_messages(room_id, limit))
        });
        Ok(loaded
            .into_iter()
            .map(|msg| self.message_snapshot(account, &messages::NewMessage::new(room_id, msg)))
            .collect())
    }

    async fn handle_request(
        &self,
        request_type: String,
        flag: String,
        accept: bool,
    ) -> Result<(), String> {
        if !matches!(request_type.as_str(), "friend" | "group") || flag.trim().is_empty() {
            return Err("申请类型必须为 friend/group，且 flag 不能为空".into());
        }
        let (_, _, socket) = self.current_client(None)?;
        client::handle_request(&socket, &request_type, &flag, accept).await
    }

    async fn report_read(&self, message_id: String) -> Result<(), String> {
        if message_id.trim().is_empty() {
            return Err("已读消息 ID 不能为空".into());
        }
        let (_, _, socket) = self.current_client(None)?;
        client::report_read(&socket, &message_id).await
    }

    async fn send_merged_forward(
        &self,
        room_id: i64,
        nodes: Value,
        dm: Option<bool>,
        origin: Option<i64>,
    ) -> Result<(), String> {
        self.check_room(room_id)?;
        client::bridge::validate_forward_nodes(&nodes, room_id)?;
        let (_, _, socket) = self.current_client(None)?;
        let args = vec![nodes, json!(dm.unwrap_or(room_id > 0)), json!(origin), json!(room_id)];
        client::bridge::emit_event(&socket, "makeForward", args).await.map(|_| ())
    }
}

fn group_member_snapshot(member: group_members::GroupMember) -> GroupMember {
    GroupMember {
        user_id: member.user_id,
        nickname: member.nickname,
        card: member.card,
        remark: member.remark,
        title: member.title,
        level: member.level,
        role: member.role,
        shutup_time: member.shutup_time,
    }
}

fn reply_snapshot(reply: &messages::ReplyMessage) -> ReplyMessage {
    let files = reply
        .files
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| serde_json::from_value::<files::MessageFile>(value.clone()).ok())
        .map(|file| file_snapshot(&file))
        .collect();
    ReplyMessage {
        msg_id: reply.msg_id.clone(),
        sender_id: reply.raw_data.get("senderId").and_then(serde_json::Value::as_i64),
        sender_name: reply.sender_name.clone(),
        content: reply.content.clone(),
        files,
    }
}

fn file_snapshot(file: &files::MessageFile) -> MessageFile {
    MessageFile {
        file_type: file.file_type.clone(),
        url: file.url.clone(),
        fid: file.fid.clone(),
        name: file.name.clone(),
        size: file.size,
        order: file.order,
        width: file.width,
        height: file.height,
        is_face: file.is_face,
        extra: file.extra.clone(),
    }
}

async fn read_image(image: Image, remaining: usize) -> Result<(Vec<u8>, String), String> {
    if !image.mime.strip_prefix("image/").is_some_and(|subtype| {
        !subtype.is_empty()
            && subtype
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".+-".contains(&byte))
    }) {
        return Err("图片 MIME 必须为 image/*".into());
    }
    let data = match (image.path, image.base64) {
        (Some(path), None) => {
            if !path.is_absolute() {
                return Err("图片 path 必须为本机绝对路径".into());
            }
            let metadata = tokio::fs::metadata(&path).await.map_err(|_| "无法访问图片文件")?;
            if !metadata.is_file() || metadata.len() > remaining as u64 {
                return Err("图片必须为普通文件，且图片总大小不能超过 32 MiB".into());
            }
            let file = tokio::fs::File::open(path).await.map_err(|_| "无法打开图片文件")?;
            let mut data = Vec::new();
            file.take(remaining as u64 + 1)
                .read_to_end(&mut data)
                .await
                .map_err(|_| "无法读取图片文件")?;
            data
        }
        (None, Some(encoded)) => STANDARD.decode(encoded).map_err(|_| "非法的 Base64 图片")?,
        _ => return Err("图片必须且只能指定 path 或 base64".into()),
    };
    if data.is_empty() || data.len() > remaining {
        return Err("图片不能为空，且图片总大小不能超过 32 MiB".into());
    }
    Ok((data, image.mime))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BotConfig, IcaConfig};

    fn test_services(allow_rooms: Option<Vec<i64>>) -> IcaServices {
        let config = BotConfig {
            enable_ica: true,
            ica: Some(IcaConfig {
                private_key: String::new(),
                host: "http://127.0.0.1:1".into(),
                self_id: 10001,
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
        IcaServices::new(context, ExpectedAccount::new(Some(10001)))
    }

    #[tokio::test]
    async fn allow_rooms_and_input_validation_guard_new_actions() {
        let services = test_services(Some(vec![-42]));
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
        let services = IcaServices::new(context, ExpectedAccount::new(Some(10001)));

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

        let unbound = IcaServices::new(services.context.clone(), ExpectedAccount::new(None));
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
