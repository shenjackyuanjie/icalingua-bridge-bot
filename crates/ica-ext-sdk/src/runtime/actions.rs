use super::{HostClient, SdkError};
use crate::{GroupMember, HostStatus, LogLevel, NewMessage, SendMessage};
use serde_json::Value;

/// 由 Bot 实现，未提供的能力默认拒绝。
#[crate::async_trait]
pub trait HostServices: Send + Sync {
    fn log(&self, _id: &str, _level: LogLevel, _message: String) {}
    async fn send_message(&self, _message: SendMessage) -> Result<(), String> {
        Err("宿主不支持该动作".into())
    }
    async fn get_nt_pic_url(&self, _file_id: String) -> Result<String, String> {
        Err("宿主不支持该动作".into())
    }
    async fn set_group_ban(
        &self,
        _room_id: i64,
        _user_id: i64,
        _duration: u64,
    ) -> Result<(), String> {
        Err("宿主不支持该动作".into())
    }
    async fn send_room_sign_in(&self, _room_id: i64) -> Result<(), String> {
        Err("宿主不支持该动作".into())
    }
    async fn delete_message(&self, _room_id: i64, _msg_id: String) -> Result<(), String> {
        Err("宿主不支持该动作".into())
    }
    async fn send_poke(&self, _room_id: i64, _user_id: i64) -> Result<(), String> {
        Err("宿主不支持该动作".into())
    }
    async fn fetch_messages(
        &self,
        _room_id: i64,
        _options: Option<Value>,
    ) -> Result<Vec<NewMessage>, String> {
        Err("宿主不支持该动作".into())
    }
    async fn search_messages(
        &self,
        _room_id: i64,
        _keyword: String,
        _offset: usize,
        _sender_id: Option<i64>,
        _start_time: Option<i64>,
        _end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String> {
        Err("宿主不支持该动作".into())
    }
    async fn query_host_status(&self) -> Result<HostStatus, String> {
        Err("宿主不支持该动作".into())
    }
    async fn get_group_members(&self, _room_id: i64) -> Result<Vec<GroupMember>, String> {
        Err("宿主不支持该动作".into())
    }
    async fn get_muted_group_members(&self, _room_id: i64) -> Result<Vec<GroupMember>, String> {
        Err("宿主不支持该动作".into())
    }
    async fn get_friends(&self) -> Result<Vec<Value>, String> {
        Err("宿主不支持该动作".into())
    }
    async fn get_groups(&self) -> Result<Vec<Value>, String> {
        Err("宿主不支持该动作".into())
    }
    async fn get_system_messages(&self) -> Result<Value, String> {
        Err("宿主不支持该动作".into())
    }
    async fn get_forward_messages(
        &self,
        _res_id: String,
        _file_name: Option<String>,
    ) -> Result<Vec<NewMessage>, String> {
        Err("宿主不支持该动作".into())
    }
    async fn fetch_messages_by_sender(
        &self,
        _room_id: i64,
        _sender_id: i64,
        _offset: usize,
        _snapshot_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String> {
        Err("宿主不支持该动作".into())
    }
    async fn fetch_messages_around(
        &self,
        _room_id: i64,
        _msg_id: String,
        _before: usize,
        _after: usize,
    ) -> Result<Vec<NewMessage>, String> {
        Err("宿主不支持该动作".into())
    }
    async fn fetch_image_messages(
        &self,
        _room_id: i64,
        _offset: usize,
        _end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String> {
        Err("宿主不支持该动作".into())
    }
    async fn get_loaded_messages(
        &self,
        _room_id: i64,
        _limit: usize,
    ) -> Result<Vec<NewMessage>, String> {
        Err("宿主不支持该动作".into())
    }
    async fn handle_request(
        &self,
        _request_type: String,
        _flag: String,
        _accept: bool,
    ) -> Result<(), String> {
        Err("宿主不支持该动作".into())
    }
    async fn report_read(&self, _message_id: String) -> Result<(), String> {
        Err("宿主不支持该动作".into())
    }
    async fn send_merged_forward(
        &self,
        _room_id: i64,
        _nodes: Value,
        _dm: Option<bool>,
        _origin: Option<i64>,
    ) -> Result<(), String> {
        Err("宿主不支持该动作".into())
    }
}
impl HostClient {
    pub async fn send_message(&self, message: SendMessage) -> Result<(), SdkError> {
        self.call(self.inner.host.send_message(message)).await
    }
    pub async fn get_nt_pic_url(&self, file_id: impl Into<String>) -> Result<String, SdkError> {
        self.call(self.inner.host.get_nt_pic_url(file_id.into()))
            .await
    }
    pub async fn set_group_ban(
        &self,
        room_id: i64,
        user_id: i64,
        duration: u64,
    ) -> Result<(), SdkError> {
        self.call(self.inner.host.set_group_ban(room_id, user_id, duration))
            .await
    }
    pub async fn send_room_sign_in(&self, room_id: i64) -> Result<(), SdkError> {
        self.call(self.inner.host.send_room_sign_in(room_id)).await
    }
    pub async fn delete_message(
        &self,
        room_id: i64,
        msg_id: impl Into<String>,
    ) -> Result<(), SdkError> {
        self.call(self.inner.host.delete_message(room_id, msg_id.into()))
            .await
    }
    pub async fn send_poke(&self, room_id: i64, user_id: i64) -> Result<(), SdkError> {
        self.call(self.inner.host.send_poke(room_id, user_id)).await
    }
    pub async fn fetch_messages(
        &self,
        room_id: i64,
        options: Option<Value>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.call(self.inner.host.fetch_messages(room_id, options))
            .await
    }
    pub async fn search_messages_with(
        &self,
        room_id: i64,
        keyword: impl Into<String>,
        offset: usize,
        sender_id: Option<i64>,
        start_time: Option<i64>,
        end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.call(self.inner.host.search_messages(
            room_id,
            keyword.into(),
            offset,
            sender_id,
            start_time,
            end_time,
        ))
        .await
    }
    pub async fn query_host_status(&self) -> Result<HostStatus, SdkError> {
        self.call_local(self.inner.host.query_host_status()).await
    }
    pub async fn get_group_members(&self, room_id: i64) -> Result<Vec<GroupMember>, SdkError> {
        self.call(self.inner.host.get_group_members(room_id)).await
    }
    pub async fn get_muted_group_members(
        &self,
        room_id: i64,
    ) -> Result<Vec<GroupMember>, SdkError> {
        self.call(self.inner.host.get_muted_group_members(room_id))
            .await
    }
    pub async fn get_friends(&self) -> Result<Vec<Value>, SdkError> {
        self.call(self.inner.host.get_friends()).await
    }
    pub async fn get_groups(&self) -> Result<Vec<Value>, SdkError> {
        self.call(self.inner.host.get_groups()).await
    }
    pub async fn get_system_messages(&self) -> Result<Value, SdkError> {
        self.call(self.inner.host.get_system_messages()).await
    }
    pub async fn get_forward_messages_with(
        &self,
        res_id: impl Into<String>,
        file_name: Option<String>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.call(
            self.inner
                .host
                .get_forward_messages(res_id.into(), file_name),
        )
        .await
    }
    pub async fn fetch_messages_by_sender(
        &self,
        room_id: i64,
        sender_id: i64,
        offset: usize,
        snapshot_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.call(self.inner.host.fetch_messages_by_sender(
            room_id,
            sender_id,
            offset,
            snapshot_time,
        ))
        .await
    }
    pub async fn fetch_messages_around(
        &self,
        room_id: i64,
        msg_id: impl Into<String>,
        before: usize,
        after: usize,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.call(
            self.inner
                .host
                .fetch_messages_around(room_id, msg_id.into(), before, after),
        )
        .await
    }
    pub async fn fetch_image_messages(
        &self,
        room_id: i64,
        offset: usize,
        end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.call(
            self.inner
                .host
                .fetch_image_messages(room_id, offset, end_time),
        )
        .await
    }
    pub async fn get_loaded_messages(
        &self,
        room_id: i64,
        limit: usize,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.call_local(self.inner.host.get_loaded_messages(room_id, limit))
            .await
    }
    pub async fn handle_request(
        &self,
        request_type: impl Into<String>,
        flag: impl Into<String>,
        accept: bool,
    ) -> Result<(), SdkError> {
        self.call(
            self.inner
                .host
                .handle_request(request_type.into(), flag.into(), accept),
        )
        .await
    }
    pub async fn report_read(&self, message_id: impl Into<String>) -> Result<(), SdkError> {
        self.call(self.inner.host.report_read(message_id.into()))
            .await
    }
    pub async fn send_merged_forward(
        &self,
        room_id: i64,
        nodes: Value,
        dm: Option<bool>,
        origin: Option<i64>,
    ) -> Result<(), SdkError> {
        self.call(
            self.inner
                .host
                .send_merged_forward(room_id, nodes, dm, origin),
        )
        .await
    }
    pub async fn search_messages(
        &self,
        room_id: i64,
        keyword: impl Into<String>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.search_messages_with(room_id, keyword, 0, None, None, None)
            .await
    }

    pub async fn get_forward_messages(
        &self,
        res_id: impl Into<String>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.get_forward_messages_with(res_id, None).await
    }
}
