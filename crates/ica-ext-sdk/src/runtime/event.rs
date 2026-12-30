//! 业务事件是插件内核的输入；握手、管理、动作回执和停机帧不参与业务分发。
use super::*;
use std::collections::VecDeque;

/// 每层独立的业务在途上限。共享会话单独排队控制命令和状态快照。
pub const MAX_EVENTS: usize = 32;

/// 在进程边界直接按 v1 标签写出；共享进程内不再组装和拆解协议帧。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    NewMessage(NewMessage),
    SharedSystem(NewMessage),
    MessageCandidate(MessageCandidate),
    ConnectionState(ConnectionState),
    RoomsUpdated { rooms: Vec<Room> },
    JoinRequest(JoinRequest),
    DeleteMessage(DeleteMessage),
    MessageUpdated(MessageUpdated),
}

impl Subscribe {
    pub fn accepts(&self, event: &Event) -> bool {
        match event {
            Event::SharedSystem(_) => self.system_messages,
            Event::NewMessage(msg) => {
                self.all_messages
                    || self
                        .commands
                        .iter()
                        .any(|p| !p.is_empty() && msg.content.starts_with(p))
            }
            Event::MessageCandidate(_) => self.message_candidates,
            Event::ConnectionState(_) => self.connection_events,
            Event::RoomsUpdated { .. } => self.rooms_events,
            Event::JoinRequest(_) => self.join_requests,
            Event::DeleteMessage(_) => self.delete_messages,
            Event::MessageUpdated(_) => self.message_updates,
        }
    }
}

impl Event {
    pub fn is_snapshot(&self) -> bool {
        matches!(self, Self::ConnectionState(_) | Self::RoomsUpdated { .. })
    }
}

/// 合并拥塞快照时保留最新房间、其所属连接和之后的新连接，避免跨代拼接。
#[derive(Default)]
pub struct Snapshots(VecDeque<Event>);
impl Snapshots {
    pub fn pop(&mut self) -> Option<Event> {
        self.0.pop_front()
    }
    pub fn push(&mut self, event: Event) {
        debug_assert!(event.is_snapshot());
        let queue = &mut self.0;
        if queue.len() == MAX_EVENTS {
            let rooms = queue
                .iter()
                .rposition(|e| matches!(e, Event::RoomsUpdated { .. }));
            let latest = queue
                .iter()
                .rposition(|e| matches!(e, Event::ConnectionState(_)));
            let owner = rooms.and_then(|end| {
                (0..end)
                    .rev()
                    .find(|&i| matches!(queue[i], Event::ConnectionState(_)))
            });
            let mut indices = 0..;
            queue.retain(|_| {
                let i = indices.next();
                i == rooms || i == owner || i == latest
            });
        }
        queue.push_back(event);
    }
}
