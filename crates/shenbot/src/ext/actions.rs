//! 外部插件的动作与回执。实际 Bridge 调用由中立宿主注入。

use std::sync::{Arc, Weak};
use std::time::Duration;

use ica_ext_sdk::{
    GroupMember, HelloAck, HostStatus, HostToPlugin, NewMessage, PluginToHost, Response,
    SendMessage, async_trait,
};
use serde_json::{Value, json};
use tokio::time::timeout;

use super::lifecycle::Instance;
use super::process::PluginStdin;

#[async_trait]
pub trait ExtHostServices: Send + Sync {
    /// 返回当前 ICA 连接状态与群列表快照。
    async fn hello_ack(&self) -> HelloAck;
    async fn send_message(&self, message: SendMessage) -> Result<(), String>;
    async fn get_nt_pic_url(&self, file_id: String) -> Result<String, String>;
    async fn set_group_ban(&self, room_id: i64, user_id: i64, duration: u64) -> Result<(), String>;
    async fn send_room_sign_in(&self, room_id: i64) -> Result<(), String>;
    async fn delete_message(&self, room_id: i64, msg_id: String) -> Result<(), String>;
    async fn send_poke(&self, room_id: i64, user_id: i64) -> Result<(), String>;
    async fn fetch_messages(
        &self,
        room_id: i64,
        options: Option<Value>,
    ) -> Result<Vec<NewMessage>, String>;
    async fn search_messages(
        &self,
        room_id: i64,
        keyword: String,
        offset: usize,
        sender_id: Option<i64>,
        start_time: Option<i64>,
        end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String>;
    async fn query_host_status(&self) -> Result<HostStatus, String>;
    async fn get_group_members(&self, room_id: i64) -> Result<Vec<GroupMember>, String>;
    async fn get_muted_group_members(&self, room_id: i64) -> Result<Vec<GroupMember>, String>;
    async fn get_friends(&self) -> Result<Vec<Value>, String>;
    async fn get_groups(&self) -> Result<Vec<Value>, String>;
    async fn get_system_messages(&self) -> Result<Value, String>;
    async fn get_forward_messages(
        &self,
        res_id: String,
        file_name: Option<String>,
    ) -> Result<Vec<NewMessage>, String>;
    async fn fetch_messages_by_sender(
        &self,
        room_id: i64,
        sender_id: i64,
        offset: usize,
        snapshot_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String>;
    async fn fetch_messages_around(
        &self,
        room_id: i64,
        msg_id: String,
        before: usize,
        after: usize,
    ) -> Result<Vec<NewMessage>, String>;
    async fn fetch_image_messages(
        &self,
        room_id: i64,
        offset: usize,
        end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String>;
    async fn get_loaded_messages(
        &self,
        room_id: i64,
        limit: usize,
    ) -> Result<Vec<NewMessage>, String>;
    async fn handle_request(
        &self,
        request_type: String,
        flag: String,
        accept: bool,
    ) -> Result<(), String>;
    async fn report_read(&self, message_id: String) -> Result<(), String>;
    async fn send_merged_forward(
        &self,
        room_id: i64,
        nodes: Value,
        dm: Option<bool>,
        origin: Option<i64>,
    ) -> Result<(), String>;
}

pub(super) struct ActionContext {
    pub(super) plugin_id: String,
    pub(super) instance: Weak<Instance>,
    pub(super) run: Arc<()>,
    pub(super) stdin: PluginStdin,
    pub(super) services: Arc<dyn ExtHostServices>,
    pub(super) write_timeout: Duration,
}

impl ActionContext {
    pub(super) async fn execute(&self, action: PluginToHost) {
        match action {
            PluginToHost::SendMessage { req_id, message } => {
                let result = match validate_message(&message) {
                    Ok(()) => self.services.send_message(message).await,
                    Err(error) => Err(error),
                };
                self.respond(req_id, result.map(|()| None)).await;
            }
            PluginToHost::GetNtPicUrl { req_id, file_id } => {
                let result = if file_id.trim().is_empty() {
                    Err("图片文件 ID 不能为空".into())
                } else {
                    self.services
                        .get_nt_pic_url(file_id)
                        .await
                        .map(|url| Some(json!({ "url": url })))
                };
                self.respond(req_id, result).await;
            }
            PluginToHost::SetGroupBan {
                req_id,
                room_id,
                user_id,
                duration,
            } => {
                let result = self.services.set_group_ban(room_id, user_id, duration).await;
                self.respond(req_id, result.map(|()| None)).await;
            }
            PluginToHost::SendRoomSignIn { req_id, room_id } => {
                let result = self.services.send_room_sign_in(room_id).await;
                self.respond(req_id, result.map(|()| None)).await;
            }
            PluginToHost::DeleteMessage {
                req_id,
                room_id,
                msg_id,
            } => {
                let result = if msg_id.trim().is_empty() {
                    Err("消息 ID 不能为空".into())
                } else {
                    self.services.delete_message(room_id, msg_id).await
                };
                self.respond(req_id, result.map(|()| None)).await;
            }
            PluginToHost::SendPoke {
                req_id,
                room_id,
                user_id,
            } => {
                let result = self.services.send_poke(room_id, user_id).await;
                self.respond(req_id, result.map(|()| None)).await;
            }
            PluginToHost::FetchMessages {
                req_id,
                room_id,
                options,
            } => {
                let result =
                    encode_messages_result(self.services.fetch_messages(room_id, options).await);
                self.respond(req_id, result).await;
            }
            PluginToHost::SearchMessages {
                req_id,
                room_id,
                keyword,
                offset,
                sender_id,
                start_time,
                end_time,
            } => {
                let result = if keyword.is_empty() {
                    Err("搜索关键词不能为空".into())
                } else {
                    encode_messages_result(
                        self.services
                            .search_messages(
                                room_id, keyword, offset, sender_id, start_time, end_time,
                            )
                            .await,
                    )
                };
                self.respond(req_id, result).await;
            }
            PluginToHost::QueryHostStatus { req_id } => {
                let result = self.services.query_host_status().await.and_then(|status| {
                    serde_json::to_value(status)
                        .map(Some)
                        .map_err(|error| format!("序列化宿主状态失败：{error}"))
                });
                self.respond(req_id, result).await;
            }
            PluginToHost::GetGroupMembers { req_id, room_id } => {
                let result = encode_list_result(
                    self.services.get_group_members(room_id).await,
                    "members",
                    "群成员列表",
                );
                self.respond(req_id, result).await;
            }
            PluginToHost::GetMutedGroupMembers { req_id, room_id } => {
                let result = encode_list_result(
                    self.services.get_muted_group_members(room_id).await,
                    "members",
                    "禁言群成员列表",
                );
                self.respond(req_id, result).await;
            }
            PluginToHost::GetFriends { req_id } => {
                let result = self
                    .services
                    .get_friends()
                    .await
                    .map(|friends| Some(json!({ "friends": friends })));
                self.respond(req_id, result).await;
            }
            PluginToHost::GetGroups { req_id } => {
                let result = self
                    .services
                    .get_groups()
                    .await
                    .map(|groups| Some(json!({ "groups": groups })));
                self.respond(req_id, result).await;
            }
            PluginToHost::GetSystemMessages { req_id } => {
                let result = self.services.get_system_messages().await.map(Some);
                self.respond(req_id, result).await;
            }
            PluginToHost::GetForwardMessages {
                req_id,
                res_id,
                file_name,
            } => {
                let result = if res_id.trim().is_empty() {
                    Err("转发资源 ID 不能为空".into())
                } else {
                    encode_messages_result(
                        self.services.get_forward_messages(res_id, file_name).await,
                    )
                };
                self.respond(req_id, result).await;
            }
            PluginToHost::FetchMessagesBySender {
                req_id,
                room_id,
                sender_id,
                offset,
                snapshot_time,
            } => {
                let result = encode_messages_result(
                    self.services
                        .fetch_messages_by_sender(room_id, sender_id, offset, snapshot_time)
                        .await,
                );
                self.respond(req_id, result).await;
            }
            PluginToHost::FetchMessagesAround {
                req_id,
                room_id,
                msg_id,
                before,
                after,
            } => {
                let result = if msg_id.trim().is_empty() {
                    Err("消息 ID 不能为空".into())
                } else {
                    encode_messages_result(
                        self.services.fetch_messages_around(room_id, msg_id, before, after).await,
                    )
                };
                self.respond(req_id, result).await;
            }
            PluginToHost::FetchImageMessages {
                req_id,
                room_id,
                offset,
                end_time,
            } => {
                let result = encode_messages_result(
                    self.services.fetch_image_messages(room_id, offset, end_time).await,
                );
                self.respond(req_id, result).await;
            }
            PluginToHost::GetLoadedMessages {
                req_id,
                room_id,
                limit,
            } => {
                let result =
                    encode_messages_result(self.services.get_loaded_messages(room_id, limit).await);
                self.respond(req_id, result).await;
            }
            PluginToHost::HandleRequest {
                req_id,
                request_type,
                flag,
                accept,
            } => {
                let result = if !matches!(request_type.as_str(), "friend" | "group")
                    || flag.trim().is_empty()
                {
                    Err("申请类型必须为 friend/group，且 flag 不能为空".into())
                } else {
                    self.services.handle_request(request_type, flag, accept).await
                };
                self.respond(req_id, result.map(|()| None)).await;
            }
            PluginToHost::ReportRead { req_id, message_id } => {
                let result = if message_id.trim().is_empty() {
                    Err("已读消息 ID 不能为空".into())
                } else {
                    self.services.report_read(message_id).await
                };
                self.respond(req_id, result.map(|()| None)).await;
            }
            PluginToHost::SendMergedForward {
                req_id,
                room_id,
                nodes,
                dm,
                origin,
            } => {
                let result = self.services.send_merged_forward(room_id, nodes, dm, origin).await;
                self.respond(req_id, result.map(|()| None)).await;
            }
            PluginToHost::RequestReload { req_id, .. } => {
                let reservation = match self.instance.upgrade() {
                    Some(instance) => instance
                        .reserve_self_reload(&self.run)
                        .map(|guard| (instance, guard))
                        .map_err(|error| error.to_string()),
                    None => Err("外部插件宿主已退出".into()),
                };
                match reservation {
                    Ok((instance, guard)) => {
                        // 插件回调可能正等待这个回执；先实际写入，再让新任务开始排空旧代。
                        if self.respond(req_id, Ok(None)).await {
                            instance.self_reload(guard);
                        }
                    }
                    Err(error) => {
                        self.respond(req_id, Err(error)).await;
                    }
                }
            }
            PluginToHost::Hello(_) | PluginToHost::Log { .. } | PluginToHost::SharedReport(_) => {
                unreachable!("hello、单向日志与共享状态由监管器直接处理")
            }
        }
    }

    async fn respond(
        &self,
        req_id: u64,
        result: Result<Option<serde_json::Value>, String>,
    ) -> bool {
        let response = match result {
            Ok(result) => Response {
                req_id,
                ok: true,
                result,
                error: None,
            },
            Err(error) => Response {
                req_id,
                ok: false,
                result: None,
                error: Some(error),
            },
        };
        let frame = HostToPlugin::Response(response);
        match timeout(self.write_timeout, self.stdin.send(&frame)).await {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                tracing::debug!(plugin_id = %self.plugin_id, req_id, %error, "外部插件动作回执写入失败");
                false
            }
            Err(_) => {
                tracing::warn!(plugin_id = %self.plugin_id, req_id, "写入外部插件动作回执超时");
                false
            }
        }
    }
}

fn encode_messages_result(
    result: Result<Vec<NewMessage>, String>,
) -> Result<Option<Value>, String> {
    encode_list_result(result, "messages", "消息列表")
}

fn encode_list_result<T: serde::Serialize>(
    result: Result<Vec<T>, String>,
    field: &'static str,
    label: &'static str,
) -> Result<Option<Value>, String> {
    result.and_then(|items| {
        serde_json::to_value(items)
            .map(|items| Some(json!({ field: items })))
            .map_err(|error| format!("序列化{label}失败：{error}"))
    })
}

fn validate_message(message: &SendMessage) -> Result<(), String> {
    if message.text.as_ref().is_none_or(String::is_empty) && message.images.is_empty() {
        return Err("发送的消息必须包含文字或图片".into());
    }
    for image in &message.images {
        let has_source = match (&image.path, &image.base64) {
            (Some(path), None) => !path.as_os_str().is_empty(),
            (None, Some(data)) => !data.is_empty(),
            _ => false,
        };
        if !has_source || image.mime.trim().is_empty() {
            return Err("图片必须包含 MIME，并且只能提供一个非空的 path 或 base64".into());
        }
    }
    Ok(())
}
