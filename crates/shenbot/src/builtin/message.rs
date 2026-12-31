//! ICA 消息准备、发送、查询和回执。内置与 Python 动作绑定触发事件的连接代次。
use super::PermissionService;
use crate::{data_struct::ica::messages, ica::client};
use ica_ext_sdk::{Image, ImageSource, SendMessage};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::AsyncReadExt;

// 路径与内联附件共享一个独立的总量预算。
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct MessageService {
    pub(super) permission: PermissionService,
}

impl MessageService {
    pub async fn send_message(&self, action: SendMessage) -> Result<(), String> {
        validate_message(&action)?;
        let context = self.permission.ica_context()?;
        let (generation, _, _) = self.permission.current_client(None)?;
        self.permission.check_room(action.room_id)?;
        let reply = action
            .reply_to
            .map(|id| {
                context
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
        self.send(generation, &message).await
    }

    pub(crate) async fn send(
        &self,
        generation: u64,
        message: &messages::SendMessage,
    ) -> Result<(), String> {
        self.send_value(generation, message.as_value()).await
    }

    pub(crate) async fn send_value(&self, generation: u64, value: Value) -> Result<(), String> {
        let context = self.permission.ica_context()?;
        let room = value.get("roomId").and_then(Value::as_i64).ok_or("缺少发送房间")?;
        self.permission.check_room(room)?;
        let (_, _, socket) = self.permission.current_client(Some(generation))?;
        tokio::time::timeout(SEND_TIMEOUT, client::send_value(&socket, value, &context, generation))
            .await
            .map_err(|_| "发送消息超时，无法确认 Bridge 是否受理".to_owned())?
    }

    pub async fn get_nt_pic_url(
        &self,
        expected: Option<u64>,
        file_id: String,
        app_id: &str,
    ) -> Result<String, String> {
        if file_id.trim().is_empty() {
            return Err("文件 ID 不能为空".into());
        }
        let (generation, _, socket) = self.permission.current_client(expected)?;
        // oicq Bridge 的第二个位置参数保留，oicq 通过 file_id 本身解析资源。
        let url = client::get_nt_pic_url_by_file_id(&socket, &file_id, app_id).await?;
        self.permission.current_client(Some(generation))?;
        Ok(url)
    }

    pub async fn delete_message(
        &self,
        expected: Option<u64>,
        room_id: i64,
        msg_id: String,
    ) -> Result<(), String> {
        self.permission.check_room(room_id)?;
        if msg_id.trim().is_empty() {
            return Err("消息 ID 不能为空".into());
        }
        let (_, _, socket) = self.permission.current_client(expected)?;
        let message = messages::DeleteMessage::new(room_id, msg_id);
        if client::delete_message(&socket, &message).await {
            Ok(())
        } else {
            Err("Bridge 未受理撤回请求".into())
        }
    }

    pub(crate) async fn fetch_messages(
        &self,
        expected: Option<u64>,
        room_id: i64,
        options: Value,
        timeout: Duration,
    ) -> Result<(i64, Vec<messages::NewMessage>), String> {
        self.permission.check_room(room_id)?;
        let (generation, account, socket) = self.permission.current_client(expected)?;
        let values = client::bridge::fetch_messages(&socket, room_id, options, timeout).await?;
        let items = self.finish_query(generation, room_id, values, true)?;
        Ok((account, items))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn search_messages(
        &self,
        expected: Option<u64>,
        room_id: i64,
        keyword: &str,
        offset: usize,
        sender_id: Option<i64>,
        start_time: Option<i64>,
        end_time: Option<i64>,
        timeout: Duration,
        allow_cross_room: bool,
    ) -> Result<(i64, Vec<messages::NewMessage>), String> {
        if !allow_cross_room || room_id != 0 {
            self.permission.check_room(room_id)?;
        }
        if keyword.is_empty() {
            return Err("搜索关键词不能为空".into());
        }
        let (generation, account, socket) = self.permission.current_client(expected)?;
        let values = client::bridge::search_messages(
            &socket, room_id, keyword, offset, sender_id, start_time, end_time, timeout,
        )
        .await?;
        let items = self.finish_query(generation, room_id, values, true)?;
        Ok((account, items))
    }

    pub(crate) async fn get_forward_messages(
        &self,
        expected: Option<u64>,
        res_id: &str,
        file_name: Option<&str>,
        timeout: Duration,
    ) -> Result<(i64, Vec<messages::NewMessage>), String> {
        if res_id.trim().is_empty() {
            return Err("转发资源 ID 不能为空".into());
        }
        let (generation, account, socket) = self.permission.current_client(expected)?;
        let values =
            client::bridge::get_forward_messages(&socket, res_id, file_name, timeout).await?;
        // 合并转发资源 room_id 为 0，不混入真实会话缓存。
        let items = self.finish_query(generation, 0, values, false)?;
        Ok((account, items))
    }

    pub(crate) async fn fetch_messages_by_sender(
        &self,
        expected: Option<u64>,
        room_id: i64,
        sender_id: i64,
        offset: usize,
        snapshot_time: Option<i64>,
        timeout: Duration,
    ) -> Result<(i64, Vec<messages::NewMessage>), String> {
        self.permission.check_room(room_id)?;
        if sender_id <= 0 {
            return Err("目标发言人 ID 必须为正数".into());
        }
        let (generation, account, socket) = self.permission.current_client(expected)?;
        let values = client::bridge::fetch_messages_by_sender(
            &socket,
            room_id,
            sender_id,
            offset,
            snapshot_time,
            timeout,
        )
        .await?;
        let items = self.finish_query(generation, room_id, values, true)?;
        Ok((account, items))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fetch_messages_around(
        &self,
        expected: Option<u64>,
        room_id: i64,
        msg_id: &str,
        before: usize,
        after: usize,
        timeout: Duration,
    ) -> Result<(i64, Vec<messages::NewMessage>), String> {
        self.permission.check_room(room_id)?;
        if msg_id.trim().is_empty() {
            return Err("消息 ID 不能为空".into());
        }
        let (generation, account, socket) = self.permission.current_client(expected)?;
        let values =
            client::bridge::fetch_messages_around(&socket, room_id, msg_id, before, after, timeout)
                .await?;
        let items = self.finish_query(generation, room_id, values, true)?;
        Ok((account, items))
    }

    pub(crate) async fn fetch_image_messages(
        &self,
        expected: Option<u64>,
        room_id: i64,
        offset: usize,
        end_time: Option<i64>,
        timeout: Duration,
    ) -> Result<(i64, Vec<messages::NewMessage>), String> {
        self.permission.check_room(room_id)?;
        let (generation, account, socket) = self.permission.current_client(expected)?;
        let values =
            client::bridge::fetch_image_messages(&socket, room_id, offset, end_time, timeout)
                .await?;
        let items = self.finish_query(generation, room_id, values, true)?;
        Ok((account, items))
    }

    /// 返回结果与写入缓存共用同一次会话检查，跨房搜索不暴露未授权来源。
    pub(crate) fn finish_query(
        &self,
        generation: u64,
        room: i64,
        values: Vec<Value>,
        cache: bool,
    ) -> Result<Vec<messages::NewMessage>, String> {
        let context = self.permission.ica_context()?;
        let mut items = client::bridge::decode_query_messages(values, room, cache)?;
        let updates = context.ica_connection.subscribe();
        let current = updates.borrow();
        if current.generation != generation || context.expected_account.ready(&current).is_none() {
            return Err("ICA 连接或账号已切换，丢弃查询结果".into());
        }
        if cache {
            items.retain(|item| self.permission.check_room(item.room_id).is_ok());
            let mut rooms = std::collections::HashMap::<i64, Vec<messages::Message>>::new();
            for item in &items {
                rooms.entry(item.room_id).or_default().push(item.msg.clone());
            }
            context.update_ica(|state| {
                for (room, messages) in rooms {
                    state.store_loaded_messages(room, messages, false);
                }
            });
        }
        Ok(items)
    }

    pub async fn report_read(
        &self,
        expected: Option<u64>,
        message_id: String,
    ) -> Result<(), String> {
        if message_id.trim().is_empty() {
            return Err("已读消息 ID 不能为空".into());
        }
        let (_, _, socket) = self.permission.current_client(expected)?;
        client::report_read(&socket, &message_id).await
    }

    pub async fn send_merged_forward(
        &self,
        expected: Option<u64>,
        room_id: i64,
        nodes: Value,
        dm: Option<bool>,
        origin: Option<i64>,
    ) -> Result<(), String> {
        self.permission.check_room(room_id)?;
        client::bridge::validate_forward_nodes(&nodes, room_id)?;
        let (_, _, socket) = self.permission.current_client(expected)?;
        let args = vec![nodes, json!(dm.unwrap_or(room_id > 0)), json!(origin), json!(room_id)];
        client::bridge::emit_event(&socket, "makeForward", args).await.map(|_| ())
    }
}

fn validate_message(message: &SendMessage) -> Result<(), String> {
    if message.text.as_ref().is_none_or(String::is_empty) && message.images.is_empty() {
        return Err("发送的消息必须包含文字或图片".into());
    }
    for image in &message.images {
        let has_source = match &image.source {
            ImageSource::Bytes(data) => !data.is_empty(),
            ImageSource::Path(path) => !path.as_os_str().is_empty(),
        };
        if !has_source || image.mime.trim().is_empty() {
            return Err("图片必须包含 MIME 与非空的字节或路径来源".into());
        }
    }
    Ok(())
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
    let data = match image.source {
        ImageSource::Bytes(data) => data,
        ImageSource::Path(path) => {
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
    };
    if data.is_empty() || data.len() > remaining {
        return Err("图片不能为空，且图片总大小不能超过 32 MiB".into());
    }
    Ok((data, image.mime))
}
