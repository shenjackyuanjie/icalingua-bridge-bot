//! 每代通过订阅表接收类型化事件。
use super::*;
use std::collections::VecDeque;

pub const MAX_EVENTS: usize = 32;
#[derive(Debug, Clone)]
pub enum Event {
    NewMessage(NewMessage),
    SystemMessage(NewMessage),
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
            Event::SystemMessage(_) => self.system_messages,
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
