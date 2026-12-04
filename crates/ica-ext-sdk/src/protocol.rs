//! NDJSON v1 线协议类型；未知字段不会影响已有消息的解析。

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostToPlugin {
    HelloAck(HelloAck),
    NewMessage(NewMessage),
    ConnectionState(ConnectionState),
    RoomsUpdated { rooms: Vec<Room> },
    JoinRequest(JoinRequest),
    DeleteMessage(DeleteMessage),
    MessageUpdated(MessageUpdated),
    Response(Response),
    Shutdown(Shutdown),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginToHost {
    Hello(Hello),
    SendMessage {
        req_id: u64,
        #[serde(flatten)]
        message: SendMessage,
    },
    GetNtPicUrl {
        req_id: u64,
        file_id: String,
    },
    SetGroupBan {
        req_id: u64,
        room_id: i64,
        user_id: i64,
        duration: u64,
    },
    SendRoomSignIn {
        req_id: u64,
        room_id: i64,
    },
    DeleteMessage {
        req_id: u64,
        room_id: i64,
        msg_id: String,
    },
    SendPoke {
        req_id: u64,
        room_id: i64,
        user_id: i64,
    },
    FetchMessages {
        req_id: u64,
        room_id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<Value>,
    },
    SearchMessages {
        req_id: u64,
        room_id: i64,
        keyword: String,
        #[serde(default)]
        offset: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_time: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_time: Option<i64>,
    },
    RequestReload {
        req_id: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// 插件发往宿主的单向结构化日志，不分配 req_id、不等待回执。
    Log {
        level: LogLevel,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    pub subscribe: Subscribe,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Subscribe {
    pub commands: Vec<String>,
    pub all_messages: bool,
    pub system_messages: bool,
    pub connection_events: bool,
    pub rooms_events: bool,
    pub join_requests: bool,
    pub delete_messages: bool,
    pub message_updates: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloAck {
    pub client_id: String,
    pub self_id: Option<i64>,
    pub admin_list: Vec<i64>,
    pub connection: ConnectionState,
    pub rooms: Vec<Room>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConnectionState {
    pub ready: bool,
    pub online: bool,
    pub account: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Room {
    pub room_id: i64,
    pub room_name: String,
    #[serde(default)]
    pub utime: i64,
    #[serde(default)]
    pub unread_count: u64,
    #[serde(default)]
    pub priority: u8,
}

/// 好友申请、加群申请或群邀请事件，字段与宿主 `JoinRequestRoom` 对齐。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinRequest {
    #[serde(default)]
    pub comment: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<i64>,
    #[serde(default)]
    pub group_name: String,
    pub user_id: i64,
    #[serde(default)]
    pub nickname: String,
    pub request_type: String,
    pub post_type: String,
    pub sub_type: String,
    pub time: i64,
    #[serde(default)]
    pub tips: String,
    pub flag: String,
    #[serde(default)]
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sex: Option<String>,
}

/// 消息撤回事件。Bridge 仅推送 `deleteMessage` 时 `room_id` 可能缺省。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<i64>,
    pub msg_id: String,
}

/// 消息更新事件，保留 Bridge 的局部补丁结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageUpdated {
    pub room_id: i64,
    pub msg_id: String,
    pub patch: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewMessage {
    pub room_id: i64,
    pub msg_id: String,
    pub sender_id: i64,
    pub sender_name: String,
    pub role: String,
    pub content: String,
    pub time_ms: i64,
    pub is_from_self: bool,
    pub is_admin: bool,
    pub is_reply: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<ReplyMessage>,
    pub files: Vec<MessageFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplyMessage {
    pub msg_id: String,
    pub sender_id: Option<i64>,
    pub sender_name: String,
    pub content: String,
    pub files: Vec<MessageFile>,
}

/// 保留 oicq Bridge 附件字段，引用中的附件可通过 fid 向宿主换取下载地址。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageFile {
    #[serde(rename = "type")]
    pub file_type: String,
    #[serde(default)]
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u64>,
    #[serde(rename = "isFace", skip_serializing_if = "Option::is_none")]
    pub is_face: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SendMessage {
    pub room_id: i64,
    /// 被引用的消息 ID，限当前房间。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Image {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
    pub mime: String,
    #[serde(default)]
    pub as_sticker: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub req_id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Shutdown {
    pub reason: ShutdownReason,
    pub grace_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownReason {
    Reload,
    Disable,
    HostExit,
}
