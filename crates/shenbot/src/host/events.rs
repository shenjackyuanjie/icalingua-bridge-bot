//! 事件路由：同一连接代先通知原生单元，再调用 Python，等待期间不占连接锁。
use super::{BotHost, NativeBackend, PyPluginHost};
use crate::{
    data_struct::{
        ica::{MessageId, RoomId, all_rooms::JoinRequestRoom, messages::NewMessage},
        tailchat::messages::ReceiveMessage,
    },
    ica::connection::ConnectionState,
    py,
};
use rust_socketio::asynchronous::Client;
use serde_json::Value;
use std::sync::Arc;

impl BotHost {
    fn route_ica(
        &self,
        generation: u64,
        native_fn: impl FnOnce(&NativeBackend),
    ) -> Option<&Arc<PyPluginHost>> {
        if !self.is_accepting() {
            return None;
        }
        if !self
            .context
            .expected_account
            .accepts_event(&self.ica_connection().current(), generation)
        {
            return None;
        }
        if let Some(native) = &self.native {
            native_fn(native);
        }
        self.py.as_ref().filter(|_| self.is_accepting())
    }

    pub(crate) async fn dispatch_ica_candidate<T: Clone>(
        &self,
        connection: &ConnectionState<T>,
        generation: u64,
        message: &NewMessage,
    ) {
        if !self.is_accepting() || (self.native.is_none() && self.py.is_none()) {
            return;
        }
        let Some(candidate) =
            crate::ica::candidate::snapshot(connection, generation, message, chrono::Utc::now())
        else {
            return;
        };
        if let Some(native) = &self.native {
            native.dispatch_message_candidate(candidate.clone());
        }
        if let Some(py) = &self.py {
            py.dispatch_ica_candidate_snapshot(&candidate).await;
        }
    }

    /// 实时、经过 sender 过滤的消息入口；与候选、历史缓存和 wire hook 分离。
    pub(crate) async fn dispatch_ica_message(
        &self,
        message: &NewMessage,
        client: &Client,
        generation: u64,
    ) {
        if let Some(py) =
            self.route_ica(generation, |native| native.dispatch_message(generation, message))
        {
            py.dispatch_ica_message(message, client, generation).await;
        }
    }

    /// 广播由当前连接成功写入的房间快照。
    pub(crate) fn dispatch_ica_rooms(&self, generation: u64) {
        if self.is_accepting()
            && let Some(native) = &self.native
        {
            native.dispatch_rooms(generation);
        }
    }

    pub(crate) async fn dispatch_ica_bridge_event(
        &self,
        generation: u64,
        client: &Client,
        name: &str,
        args: impl FnOnce() -> Vec<Value>,
    ) {
        if let Some(py) = self.route_ica(generation, |_| {}) {
            py::call::ica_bridge_event_py(py, client, generation, name, args()).await;
        }
    }

    pub(crate) async fn dispatch_ica_delete(
        &self,
        generation: u64,
        room_id: Option<RoomId>,
        id: MessageId,
        client: &Client,
    ) {
        if let Some(py) =
            self.route_ica(generation, |native| native.dispatch_delete(generation, room_id, &id))
        {
            py::call::ica_delete_message_py(py, id, client, generation).await;
        }
    }

    pub(crate) async fn dispatch_ica_update(
        &self,
        generation: u64,
        client: &Client,
        room: RoomId,
        id: &str,
        patch: &Value,
    ) {
        if let Some(py) = self.route_ica(generation, |native| {
            native.dispatch_message_updated(generation, room, id, patch)
        }) {
            py::call::ica_message_updated_py(py, client, generation, room, id, patch).await;
        }
    }

    pub(crate) async fn dispatch_ica_join_request(
        &self,
        generation: u64,
        event: JoinRequestRoom,
        client: &Client,
    ) {
        if let Some(py) =
            self.route_ica(generation, |native| native.dispatch_join_request(generation, &event))
        {
            py::call::ica_join_request_py(py, event, client, generation).await;
        }
    }

    pub(crate) async fn dispatch_tailchat_message(
        &self,
        message: &ReceiveMessage,
        client: &Client,
    ) {
        if let Some(py) = self.py.as_ref().filter(|_| self.is_accepting()) {
            py::call::tailchat_new_message_py(py, message, client).await;
        }
    }
}
