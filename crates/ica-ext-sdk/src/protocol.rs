//! NDJSON v1 线协议类型；未知字段不会影响已有消息的解析。

use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostToPlugin {
    HelloAck(HelloAck),
    NewMessage(NewMessage),
    SharedCommand(SharedCommand),
    SharedSystem(NewMessage),
    MessageCandidate(MessageCandidate),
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
    SharedReport(SharedReport),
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
    QueryHostStatus {
        req_id: u64,
    },
    GetGroupMembers {
        req_id: u64,
        room_id: i64,
    },
    GetMutedGroupMembers {
        req_id: u64,
        room_id: i64,
    },
    GetFriends {
        req_id: u64,
    },
    GetGroups {
        req_id: u64,
    },
    GetSystemMessages {
        req_id: u64,
    },
    GetForwardMessages {
        req_id: u64,
        res_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_name: Option<String>,
    },
    FetchMessagesBySender {
        req_id: u64,
        room_id: i64,
        sender_id: i64,
        #[serde(default)]
        offset: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_time: Option<i64>,
    },
    FetchMessagesAround {
        req_id: u64,
        room_id: i64,
        msg_id: String,
        #[serde(default = "default_around_count")]
        before: usize,
        #[serde(default = "default_around_count")]
        after: usize,
    },
    FetchImageMessages {
        req_id: u64,
        room_id: i64,
        #[serde(default)]
        offset: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_time: Option<i64>,
    },
    GetLoadedMessages {
        req_id: u64,
        room_id: i64,
        #[serde(default = "default_loaded_limit")]
        limit: usize,
    },
    HandleRequest {
        req_id: u64,
        request_type: String,
        flag: String,
        accept: bool,
    },
    ReportRead {
        req_id: u64,
        message_id: String,
    },
    SendMergedForward {
        req_id: u64,
        room_id: i64,
        nodes: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dm: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<i64>,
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

/// 宿主向共享单元内的一个插件发出的管理命令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedCommand {
    pub req_id: u64,
    pub id: String,
    pub action: SharedAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedAction {
    Enable,
    Disable,
    Reload,
}

/// 共享单元的状态快照；响应命令时附带对应的执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedReport {
    pub entries: Vec<SharedEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<SharedResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedEntry {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedResult {
    pub req_id: u64,
    pub ok: bool,
    pub changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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
    /// 共享单元声明的完整子插件 ID，宿主在 hello_ack 前与 unit 核对。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_ids: Vec<String>,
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

fn default_around_count() -> usize {
    20
}

fn default_loaded_limit() -> usize {
    200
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
