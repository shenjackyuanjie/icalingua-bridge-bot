//! 插件和宿主共用的进程内业务类型。

use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitAction {
    Enable,
    Disable,
    Reload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitState {
    Stopped,
    Starting,
    Active,
    Draining,
    Failed,
}

impl UnitState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stopped => "停止",
            Self::Starting => "启动中",
            Self::Active => "活动",
            Self::Draining => "排空中",
            Self::Failed => "失败",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitSummary {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub state: UnitState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Default)]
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

/// 插件就绪时宿主交付的初始元数据与当前连接、房间快照。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HostSnapshot {
    pub client_id: String,
    pub self_id: Option<i64>,
    pub admin_list: Vec<i64>,
    pub connection: ConnectionState,
    pub rooms: Vec<Room>,
    pub host_version: String,
    pub version_str: String,
    pub ica_version: String,
    pub startup_time_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ConnectionState {
    pub ready: bool,
    pub online: bool,
    pub account: Option<i64>,
    pub generation: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Room {
    pub room_id: i64,
    pub room_name: String,
    pub utime: i64,
    pub unread_count: u64,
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
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct JoinRequest {
    pub comment: String,
    pub group_id: Option<i64>,
    pub group_name: String,
    pub user_id: i64,
    pub nickname: String,
    pub request_type: String,
    pub post_type: String,
    pub sub_type: String,
    pub time: i64,
    pub tips: String,
    pub flag: String,
    pub source: String,
    pub self_id: Option<i64>,
    pub age: Option<u32>,
    pub sex: Option<String>,
}

/// 消息撤回事件。Bridge 仅推送 `deleteMessage` 时 `room_id` 可能缺省。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DeleteMessage {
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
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
    pub reply_to: Option<ReplyMessage>,
    pub files: Vec<MessageFile>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplyMessage {
    pub msg_id: String,
    pub sender_id: Option<i64>,
    pub sender_name: String,
    pub content: String,
    pub files: Vec<MessageFile>,
}

/// 保留 oicq Bridge 附件字段，引用中的附件可通过 fid 向宿主换取下载地址。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MessageFile {
    #[serde(rename = "type")]
    pub file_type: String,
    pub url: String,
    pub fid: Option<String>,
    pub name: Option<String>,
    pub size: Option<u64>,
    pub order: Option<u64>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    #[serde(rename = "isFace")]
    pub is_face: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default)]
pub struct SendMessage {
    pub room_id: i64,
    /// 被引用的消息 ID，限当前房间。
    pub reply_to: Option<String>,
    pub text: Option<String>,
    pub images: Vec<Image>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSource {
    Bytes(Vec<u8>),
    Path(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub source: ImageSource,
    pub mime: String,
    pub as_sticker: bool,
}

impl Image {
    pub fn from_bytes(bytes: Vec<u8>, mime: impl Into<String>) -> Self {
        Self {
            source: ImageSource::Bytes(bytes),
            mime: mime.into(),
            as_sticker: false,
        }
    }

    pub fn from_path(path: PathBuf, mime: impl Into<String>) -> Self {
        Self {
            source: ImageSource::Path(path),
            mime: mime.into(),
            as_sticker: false,
        }
    }

    pub fn with_sticker(mut self, as_sticker: bool) -> Self {
        self.as_sticker = as_sticker;
        self
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Shutdown {
    pub reason: ShutdownReason,
    pub grace_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownReason {
    Reload,
    Disable,
    HostExit,
}
