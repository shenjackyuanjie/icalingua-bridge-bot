//! 对外只导出按宿主实例绑定的只读能力，不暴露配置、连接或可变缓存。
use std::sync::Weak;

use ica_ext_sdk::{HostStatus, MessageFile, NewMessage, ReplyMessage};

use crate::{
    context::BotContext,
    data_struct::ica::{files, messages},
};

/// `builtin.status`：读取同一时刻的 ICA 在线信息和已加载消息数。
#[derive(Clone)]
pub struct StatusService(pub(super) Weak<BotContext>);

impl StatusService {
    pub fn query_host_status(&self) -> Result<HostStatus, String> {
        let context = self.0.upgrade().ok_or("宿主已释放")?;
        let filtered = context
            .config
            .ica
            .as_ref()
            .map_or_else(Vec::new, |config| config.filter_list.clone());
        Ok(context.read_ica(|state| HostStatus {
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
}

/// `builtin.cache`：只读已加载消息；不会发起历史请求，也不会触发新消息 hook。
#[derive(Clone)]
pub struct MessageCacheService(pub(super) Weak<BotContext>);

impl MessageCacheService {
    /// 仅在接收消息的连接仍有效时提交，先于命令与普通 hook。
    pub(crate) fn record_live(&self, generation: u64, message: &messages::NewMessage) -> bool {
        let Some(context) = self.0.upgrade() else {
            return false;
        };
        let permission = &context.builtin.permission;
        if permission.check_room(message.room_id).is_err()
            || permission.is_filtered(message.msg.sender_id)
        {
            return false;
        }
        permission
            .update_incoming(generation, |state| {
                state.store_loaded_messages(message.room_id, vec![message.msg.clone()], false);
            })
            .is_some()
    }

    /// 持有连接读锁直到缓存读取完成，旧 Python 客户端不能读取下一代的缓存。
    pub(crate) fn read_loaded(
        &self,
        generation: Option<u64>,
        room_id: i64,
        limit: usize,
    ) -> Result<(i64, Vec<messages::Message>), String> {
        let context = self.0.upgrade().ok_or("宿主已释放")?;
        context.builtin.permission.check_room(room_id)?;
        let updates = context.ica_connection.subscribe();
        let session = updates.borrow();
        if generation.is_some_and(|g| {
            g != session.generation || context.expected_account.ready(&session).is_none()
        }) {
            return Err("ICA 连接已切换或未就绪，无法读取缓存".into());
        }
        context.read_ica(|state| {
            let current = state.online_status.qqid;
            let account = context.expected_account.get().unwrap_or(current);
            if current > 0 && account != current
                || session.account.is_some_and(|id| account > 0 && id != account)
            {
                return Err("ICA 账号不匹配，无法读取缓存".into());
            }
            Ok((account, state.get_loaded_messages(room_id, limit)))
        })
    }

    pub fn get_loaded_messages(
        &self,
        room_id: i64,
        limit: usize,
    ) -> Result<Vec<NewMessage>, String> {
        let context = self.0.upgrade().ok_or("宿主已释放")?;
        let (account, loaded) = self.read_loaded(None, room_id, limit)?;
        Ok(loaded
            .into_iter()
            .map(|msg| {
                message_snapshot(
                    &context.builtin.permission,
                    account,
                    &messages::NewMessage::new(room_id, msg),
                )
            })
            .collect())
    }
}

/// 历史与实时事件使用同一套身份、引用及附件转换。
pub(crate) fn message_snapshot(
    permission: &super::permission::PermissionService,
    account: i64,
    value: &messages::NewMessage,
) -> NewMessage {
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
        is_admin: permission.is_admin(message.sender_id),
        is_reply: message.reply.is_some(),
        reply_to: message.reply.as_ref().map(reply_snapshot),
        files: message.files.iter().map(file_snapshot).collect(),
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
