//! 插件和宿主共用的业务类型。

use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedAction {
    Enable,
    Disable,
    Reload,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedEntry {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub state: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Subscribe {
    pub commands: Vec<String>,
    pub all_messages: bool,
    pub system_messages: bool,
    pub message_candidates: bool,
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host_version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version_str: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ica_version: String,
    #[serde(default)]
    pub startup_time_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConnectionState {
    pub ready: bool,
    pub online: bool,
    pub account: Option<i64>,
    #[serde(default)]
    pub generation: u64,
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

impl Room {
    pub fn is_group(&self) -> bool {
        self.room_id < 0
    }
}

/// 宿主运行时 ICA 动态状态快照，字段与 Python `IcaStatus` 对齐。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HostStatus {
    pub qq_login: bool,
    pub online: bool,
    pub self_id: i64,
    pub nick_name: String,
    pub bridge_ica_version: String,
    pub os_info: String,
    pub resident_set_size: String,
    pub heap_used: String,
    pub loaded_messages_count: u64,
    pub load: String,
    pub filtered: Vec<i64>,
}

/// 实时候选消息的最小来源快照（在发送者过滤前分派）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageCandidate {
    #[serde(default)]
    pub version: u32,
    pub connection_generation: u64,
    pub account: i64,
    pub room_id: i64,
    #[serde(default)]
    pub source_message_id: Option<String>,
    pub sender_id: i64,
    pub is_self: bool,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub quote_id: Option<String>,
    #[serde(default)]
    pub source_time: Option<String>,
    pub received_at: String,
    #[serde(default)]
    pub unsupported: bool,
}

/// 群成员资料，字段与宿主 `GroupMember` 对齐。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GroupMember {
    pub user_id: i64,
    pub nickname: String,
    pub card: String,
    pub remark: String,
    pub title: String,
    pub level: String,
    pub role: String,
    pub shutup_time: i64,
}

impl GroupMember {
    /// 优先返回群名片，群名片为空时返回昵称。
    pub fn display_name(&self) -> &str {
        if self.card.trim().is_empty() {
            &self.nickname
        } else {
            &self.card
        }
    }

    /// 判断成员在给定 Unix 秒时间点是否仍处于禁言中。
    pub fn is_muted_at(&self, timestamp: i64) -> bool {
        self.shutup_time > timestamp
    }

    /// 判断成员当前是否仍处于禁言中。
    pub fn is_muted(&self) -> bool {
        self.is_muted_at(current_unix_timestamp())
    }

    /// 返回给定 Unix 秒时间点的剩余禁言秒数。
    pub fn remaining_mute_seconds_at(&self, timestamp: i64) -> u64 {
        u64::try_from(self.shutup_time.saturating_sub(timestamp)).unwrap_or(0)
    }

    /// 返回当前剩余禁言秒数。
    pub fn remaining_mute_seconds(&self) -> u64 {
        self.remaining_mute_seconds_at(current_unix_timestamp())
    }
}

fn current_unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .unwrap_or(0)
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
