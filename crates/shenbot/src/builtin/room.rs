//! ICA 房间视图与成员操作。仅以当前连接的完整快照为准。
use super::PermissionService;
use crate::{
    data_struct::ica::{all_rooms, group_members},
    ica::client,
};
use ica_ext_sdk::{GroupMember, Room};
use serde_json::Value;
use std::time::Duration;

#[derive(Clone)]
pub struct RoomService {
    pub(super) permission: PermissionService,
}

impl RoomService {
    pub fn rooms(&self) -> Vec<Room> { self.snapshot(None).unwrap_or_default() }

    pub(crate) fn snapshot(&self, generation: Option<u64>) -> Option<Vec<Room>> {
        self.map_rooms(generation, |room| Room {
            room_id: room.room_id,
            room_name: room.room_name.clone(),
            utime: room.utime,
            unread_count: room.unread_count,
            priority: room.priority,
        })
    }

    pub(crate) fn map_rooms<T>(
        &self,
        generation: Option<u64>,
        map: impl Fn(&all_rooms::Room) -> T,
    ) -> Option<Vec<T>> {
        let context = self.permission.ica_context().ok()?;
        let updates = context.ica_connection.subscribe();
        let current = updates.borrow();
        if generation.is_some_and(|g| g != current.generation) {
            return None;
        }
        context.expected_account.ready(&current)?;
        context.read_ica(|state| {
            (state.rooms_generation == Some(current.generation)).then(|| {
                state
                    .rooms
                    .iter()
                    .filter(|room| self.permission.check_room(room.room_id).is_ok())
                    .map(map)
                    .collect()
            })
        })
    }

    pub async fn set_group_ban(
        &self,
        expected: Option<u64>,
        room_id: i64,
        user_id: i64,
        duration: u64,
    ) -> Result<(), String> {
        self.permission.check_room(room_id)?;
        if room_id > 0 {
            return Err("不能在私聊中禁言用户".into());
        }
        if user_id <= 0 {
            return Err("目标用户 ID 必须为正数".into());
        }
        if duration > client::GROUP_BAN_MAX_DURATION {
            return Err(format!("禁言时长不能超过 {} 秒", client::GROUP_BAN_MAX_DURATION));
        }
        let (_, _, socket) = self.permission.current_client(expected)?;
        if client::set_group_ban(&socket, room_id, user_id, duration).await {
            Ok(())
        } else {
            Err("Bridge 未受理禁言请求".into())
        }
    }

    pub async fn send_room_sign_in(
        &self,
        expected: Option<u64>,
        room_id: i64,
    ) -> Result<(), String> {
        self.permission.check_room(room_id)?;
        if room_id > 0 {
            return Err("不能向私聊发送签到信息".into());
        }
        let (_, _, socket) = self.permission.current_client(expected)?;
        if client::send_room_sign_in(&socket, room_id).await {
            Ok(())
        } else {
            Err("Bridge 未受理签到请求".into())
        }
    }

    pub async fn send_poke(
        &self,
        expected: Option<u64>,
        room_id: i64,
        user_id: i64,
    ) -> Result<(), String> {
        self.permission.check_room(room_id)?;
        if user_id <= 0 {
            return Err("戳一戳目标无效".into());
        }
        let (_, _, socket) = self.permission.current_client(expected)?;
        if client::send_poke(&socket, room_id, user_id).await {
            Ok(())
        } else {
            Err("Bridge 未受理戳一戳请求".into())
        }
    }

    pub async fn members(
        &self,
        expected: Option<u64>,
        room_id: i64,
        muted_only: bool,
    ) -> Result<Vec<GroupMember>, String> {
        Ok(self
            .group_members(expected, room_id, muted_only)
            .await?
            .into_iter()
            .map(group_member_snapshot)
            .collect())
    }

    pub(crate) async fn group_members(
        &self,
        expected: Option<u64>,
        room_id: i64,
        muted_only: bool,
    ) -> Result<Vec<group_members::GroupMember>, String> {
        let permission = &self.permission;
        permission.check_room(room_id)?;
        if room_id >= 0 {
            return Err("群成员查询只支持群聊房间".into());
        }
        let (generation, _, socket) = permission.current_client(expected)?;
        let members = if muted_only {
            client::get_muted_group_members(&socket, room_id).await
        } else {
            client::get_group_members(&socket, room_id).await
        }
        .map_err(|e| e.to_string())?;
        permission.current_client(Some(generation))?;
        Ok(members)
    }

    pub async fn get_friends(
        &self,
        expected: Option<u64>,
        timeout: Duration,
    ) -> Result<Vec<Value>, String> {
        let (generation, _, socket) = self.permission.current_client(expected)?;
        let mut friends = client::bridge::get_friends(&socket, timeout).await?;
        self.permission.current_client(Some(generation))?;
        friends.retain(|entry| {
            entry
                .get("user_id")
                .and_then(Value::as_i64)
                .is_some_and(|id| id > 0 && self.permission.check_room(id).is_ok())
        });
        Ok(friends)
    }

    pub async fn get_groups(
        &self,
        expected: Option<u64>,
        timeout: Duration,
    ) -> Result<Vec<Value>, String> {
        let (generation, _, socket) = self.permission.current_client(expected)?;
        let mut groups = client::bridge::get_groups(&socket, timeout).await?;
        self.permission.current_client(Some(generation))?;
        groups.retain(|entry| {
            entry
                .get("group_id")
                .and_then(Value::as_i64)
                .is_some_and(|id| id > 0 && self.permission.check_room(-id).is_ok())
        });
        Ok(groups)
    }

    pub async fn get_system_messages(
        &self,
        expected: Option<u64>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let (generation, _, socket) = self.permission.current_client(expected)?;
        let messages = client::bridge::get_system_messages(&socket, timeout).await?;
        self.permission.current_client(Some(generation))?;
        Ok(messages)
    }

    pub async fn handle_request(
        &self,
        expected: Option<u64>,
        request_type: String,
        flag: String,
        accept: bool,
    ) -> Result<(), String> {
        if !matches!(request_type.as_str(), "friend" | "group") || flag.trim().is_empty() {
            return Err("申请类型必须为 friend/group，且 flag 不能为空".into());
        }
        let (_, _, socket) = self.permission.current_client(expected)?;
        client::handle_request(&socket, &request_type, &flag, accept).await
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
