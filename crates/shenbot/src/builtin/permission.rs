//! 各宿主独立的账号绑定、房间许可和消息来源判定。
use std::sync::{Arc, OnceLock, Weak};

use rust_socketio::asynchronous::Client;

use crate::{
    context::BotContext,
    data_struct::{
        ica::messages::{MessageTrait, NewMessage},
        tailchat::messages::ReceiveMessage,
    },
    ica::connection::ConnectionState,
};

#[derive(Clone, Copy)]
pub(super) struct Source {
    pub(super) ica: bool,
    pub(super) from_self: bool,
    pub(super) reply: bool,
    pub(super) admin: bool,
}

/// 指定 self_id 时只认该账号，否则按本宿主首次就绪的账号绑定，跨重连保持。
pub(crate) struct ExpectedAccount(OnceLock<i64>);

impl ExpectedAccount {
    pub(crate) fn new(configured: Option<i64>) -> Self {
        let account = OnceLock::new();
        if let Some(id) = configured.filter(|id| *id > 0) {
            let _ = account.set(id);
        }
        Self(account)
    }

    pub(crate) fn get(&self) -> Option<i64> { self.0.get().copied() }

    /// 允许早到的普通事件，但不据此绑定账号；明确换号或旧代事件不能入站。
    pub(crate) fn accepts_event<T: Clone>(
        &self,
        state: &ConnectionState<T>,
        generation: u64,
    ) -> bool {
        state.open
            && state.generation == generation
            && state.account.is_none_or(|id| self.get().is_none_or(|expected| id == expected))
    }

    pub(crate) fn ready<T: Clone>(&self, state: &ConnectionState<T>) -> Option<i64> {
        let account = state.account.filter(|_| state.ready())?;
        (account == *self.0.get_or_init(|| account)).then_some(account)
    }
}

/// `builtin.permission` 只对插件开放权限判断，不交出连接和完整配置。
#[derive(Clone)]
pub struct PermissionService(Weak<BotContext>);

impl PermissionService {
    pub(crate) fn new(context: Weak<BotContext>) -> Self { Self(context) }

    pub(super) fn ica_context(&self) -> Result<Arc<BotContext>, String> {
        let context = self.0.upgrade().ok_or("宿主已释放")?;
        if !context.config.check_ica() || context.config.ica.is_none() {
            return Err("未启用 ICA".into());
        }
        Ok(context)
    }

    pub fn check_room(&self, room_id: i64) -> Result<(), String> {
        if room_id == 0 || room_id == i64::MIN {
            return Err("房间 ID 无效".into());
        }
        let ctx = self.ica_context()?;
        if !ctx.config.ica.as_ref().is_some_and(|ica| ica.allows_room(room_id)) {
            return Err("该房间不在宿主的 ICA 允许列表中".into());
        }
        Ok(())
    }

    pub fn is_admin(&self, sender: i64) -> bool {
        sender > 0
            && self.ica_context().is_ok_and(|ctx| {
                ctx.config.ica.as_ref().is_some_and(|ica| ica.admin_list.contains(&sender))
            })
    }

    pub fn is_filtered(&self, sender: i64) -> bool {
        self.0.upgrade().is_some_and(|ctx| {
            ctx.config.ica.as_ref().is_some_and(|ica| ica.filter_list.contains(&sender))
        })
    }

    pub(crate) fn is_self(&self, sender: i64) -> bool {
        self.0.upgrade().is_some_and(|context| {
            context.expected_account.get() == Some(sender)
                || context.read_ica(|state| state.online_status.qqid == sender)
        })
    }

    pub(super) fn ica_source(&self, account: Option<i64>, message: &NewMessage) -> Option<Source> {
        self.ica_context().ok()?;
        let sender = message.sender_id();
        Some(Source {
            ica: true,
            from_self: account == Some(sender) || self.is_self(sender),
            reply: message.is_reply(),
            admin: self.is_admin(sender),
        })
    }

    pub(super) fn tailchat_source(&self, message: &ReceiveMessage) -> Option<Source> {
        let context = self.0.upgrade()?;
        let config =
            context.config.tailchat.as_ref().filter(|_| context.config.check_tailchat())?;
        Some(Source {
            ica: false,
            from_self: context.read_tailchat(|state| message.is_from_self(&state.user_id)),
            reply: message.is_reply(),
            admin: config.admin_list.contains(&message.sender_id),
        })
    }

    /// 在同一份连接读锁下核对来源并提交业务状态；闭包不得等待网络或重入连接。
    pub(crate) fn update_incoming<T>(
        &self,
        generation: u64,
        update: impl FnOnce(&mut crate::status::ica::MainStatus) -> T,
    ) -> Option<T> {
        let context = self.ica_context().ok()?;
        let updates = context.ica_connection.subscribe();
        let current = updates.borrow();
        if !context.expected_account.accepts_event(&current, generation) {
            return None;
        }
        Some(context.update_ica(update))
    }

    /// 只在同一份连接快照中核验代次、就绪状态和期望账号。
    pub(crate) fn current_client(
        &self,
        generation: Option<u64>,
    ) -> Result<(u64, i64, Client), String> {
        let context = self.ica_context()?;
        let current = context.ica_connection.current();
        if generation.is_some_and(|generation| generation != current.generation) {
            return Err("ICA 连接已换代，动作未发送".into());
        }
        let account = context
            .expected_account
            .ready(&current)
            .ok_or_else(|| "ICA 连接未就绪或 QQ 账号不匹配".to_string())?;
        current
            .client
            .map(|client| (current.generation, account, client))
            .ok_or_else(|| "ICA 连接未就绪".into())
    }
}
