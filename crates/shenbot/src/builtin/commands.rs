//! 内置命令在两个聊天后端共享注册、鉴权和执行路径。
use std::{future::Future, sync::Arc, time::Duration};

use ica_ext_sdk::commands::{Command, CommandRegistry};
use rust_socketio::asynchronous::Client;
use serde_json::json;
use tracing::{Level, event, info};

use super::{BuiltinBackend, ExpectedAccount, permission::Source};
use crate::{
    VERSION,
    data_struct::{
        ica::{
            RoomId,
            messages::{MessageTrait, NewMessage},
        },
        tailchat::messages::ReceiveMessage,
    },
    host::{BotHost, PluginAction, PluginChange},
    ica::{client::bridge, connection::ConnectionState, event_state},
    version_for,
};

const HELP: &str = r#"/bot-rs
    展示 rust 侧信息
/bot-py
    展示 python 侧信息(如果python插件启用了的话)
/bot-ls
    显示所有插件信息
/bot-permission
    显示自己的权限组（ICA）
/bot-enable-<client-id> <plugin>
    启用某个插件(具体到客户端)
/bot-disable-<client-id> <plugin>
    禁用某个插件(具体到客户端)
/bot-reload-<client-id> <plugin>
    重载某个插件(具体到客户端，仅 ICA)
/bot-fetch
    更新当前房间消息（ICA，管理员）

builtin.info 和 builtin.fetch 可启停；管理入口和共享服务常驻。

by shenjackyuanjie"#;

pub(crate) fn help(client_id: &str) -> String {
    format!(
        "{}
{}",
        version_for(client_id),
        HELP.replace("<client-id>", client_id)
    )
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum Action {
    RustVersion,
    PythonVersion,
    List,
    Help,
    Permission,
    Manage(PluginAction),
    FetchRoom,
}

pub(super) const INFO: CommandRegistry<Action> = CommandRegistry::new(&[
    Command::new("/bot-rs", Action::RustVersion),
    Command::new("/bot-py", Action::PythonVersion),
    Command::new("/bot-permission", Action::Permission),
]);
pub(super) const FETCH: CommandRegistry<Action> =
    CommandRegistry::new(&[Command::new("/bot-fetch", Action::FetchRoom)]);
pub(super) const ADMIN: CommandRegistry<Action> = CommandRegistry::new(&[
    Command::new("/bot-ls", Action::List),
    Command::new("/bot-help", Action::Help),
    Command::new("/bot-enable", Action::Manage(PluginAction::Enable)),
    Command::new("/bot-disable", Action::Manage(PluginAction::Disable)),
    Command::new("/bot-reload", Action::Manage(PluginAction::Reload)),
]);

#[derive(Debug)]
struct Invocation {
    action: Action,
    target: String,
    admin: bool,
}

impl BuiltinBackend {
    fn resolve(&self, content: &str, client_id: &str, source: Source) -> Option<Invocation> {
        if source.reply || source.from_self {
            return None;
        }
        // 动态后缀不属于静态命令词，仅管理命令可以带后缀和插件 ID。
        let (verb, target) = match content.split_once(' ') {
            Some((head, id)) => {
                let (verb, client) = head.rsplit_once('-')?;
                if !source.admin || client != client_id || id.is_empty() {
                    return None;
                }
                (verb, Some(id))
            }
            None => (content, None),
        };
        let hit = self
            .plugins
            .iter()
            .filter(|plugin| plugin.enabled())
            .find_map(|plugin| plugin.commands.resolve(verb))?;
        if !hit.rest.is_empty() || matches!(hit.action, Action::Manage(_)) != target.is_some() {
            return None;
        }
        match hit.action {
            Action::Permission | Action::Manage(PluginAction::Reload) if !source.ica => {
                return None;
            }
            Action::FetchRoom if !source.ica || !source.admin => return None,
            _ => {}
        }
        Some(Invocation {
            action: hit.action,
            target: target.unwrap_or_default().to_owned(),
            admin: source.admin,
        })
    }
}

/// 管理命令只绑定收到消息时已就绪、且与宿主预期一致的 ICA 会话。
#[derive(Clone, Copy)]
struct IcaAdmin {
    generation: u64,
    account: i64,
}

impl IcaAdmin {
    fn authorize<T: Clone>(
        command: Option<Invocation>,
        source: &ConnectionState<T>,
        expected: &ExpectedAccount,
        sender: i64,
    ) -> (Option<Invocation>, Option<Self>) {
        if !matches!(
            command.as_ref().map(|c| c.action),
            Some(Action::Manage(_) | Action::FetchRoom)
        ) {
            return (command, None);
        }
        let Some(account) = expected.ready(source).filter(|id| *id != sender) else {
            return (None, None);
        };
        (
            command,
            Some(Self {
                generation: source.generation,
                account,
            }),
        )
    }

    fn matches<T: Clone>(&self, current: &ConnectionState<T>) -> bool {
        current.ready()
            && current.generation == self.generation
            && current.account == Some(self.account)
    }
}

impl BuiltinBackend {
    /// 候选与 sender 过滤已经结束；命令完成后才把原消息交给普通 hook。
    pub(crate) async fn receive_ica_message(
        host: &Arc<BotHost>,
        message: NewMessage,
        client: Client,
        connection: &ConnectionState<Client>,
    ) {
        let generation = connection.generation;
        let context = &host.context;
        if !context.builtin.cache.record_live(generation, &message) {
            return;
        }
        let command = context.builtin.permission.ica_source(connection.account, &message).and_then(
            |source| context.builtin.resolve(message.content(), context.client_id(), source),
        );
        let (command, binding) = IcaAdmin::authorize(
            command,
            connection,
            &context.expected_account,
            message.sender_id(),
        );
        let worker = host.clone();
        dispatch(host, command, binding, move |reply| async move {
            let host = worker;
            let current = host.ica_connection().current();
            if !host.context.expected_account.accepts_event(&current, generation) {
                return;
            }
            let reply = reply.filter(|_| binding.is_none_or(|session| session.matches(&current)));
            let sender = &host.context.builtin.message;
            match reply {
                Some(Reply::Text(text)) => {
                    let _ = sender.send(generation, &message.reply_with(&text)).await;
                }
                Some(Reply::FetchRoom) => {
                    let session = binding.expect("ICA 拉取命令已经绑定管理会话");
                    if let Ok(permit) = host.context.builtin.fetch_slot.clone().try_acquire_owned()
                    {
                        let notice = message.reply_with("正在更新当前群消息");
                        if sender.send(generation, &notice).await.is_ok() {
                            let host = host.clone();
                            let room = message.room_id;
                            tokio::spawn(async move {
                                let _permit = permit;
                                fetch_messages(room, &host, session).await;
                            });
                        }
                    } else {
                        let notice = message.reply_with("消息更新正在进行，请稍后再试");
                        let _ = sender.send(generation, &notice).await;
                    }
                }
                None => {}
            }
            host.dispatch_ica_message(&message, &client, generation).await;
        })
        .await;
    }

    pub(crate) async fn receive_tailchat_message(
        host: &Arc<BotHost>,
        message: ReceiveMessage,
        client: Client,
    ) {
        let context = &host.context;
        let command = context.builtin.permission.tailchat_source(&message).and_then(|source| {
            context.builtin.resolve(&message.content, context.client_id(), source)
        });
        let worker = host.clone();
        dispatch(host, command, None, move |reply| async move {
            if let Some(Reply::Text(text)) = reply {
                crate::tailchat::client::send_message(
                    &client,
                    &message.reply_with(&text),
                    &worker.context,
                )
                .await;
            }
            worker.dispatch_tailchat_message(&message, &client).await;
        })
        .await;
    }
}

enum Reply {
    Text(String),
    FetchRoom,
}

/// 慢生命周期事务不能在 Socket.IO 回调中等待：读循环还要消费在途动作的回执。
/// complete 同时投递该消息的普通 hook，保留本条命令在其 hook 之前完成的语义。
async fn dispatch<F, Fut>(
    host: &Arc<BotHost>,
    command: Option<Invocation>,
    binding: Option<IcaAdmin>,
    complete: F,
) where
    F: FnOnce(Option<Reply>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let active = move |host: &BotHost| {
        host.is_accepting()
            && binding.is_none_or(|session| session.matches(&host.ica_connection().current()))
    };
    let Some(command) = command.filter(|_| active(host)) else {
        complete(None).await;
        return;
    };
    if let Action::Manage(action) = command.action {
        let Ok(permit) = host.context.builtin.command_slots.clone().try_acquire_owned() else {
            complete(Some(Reply::Text("管理命令繁忙，请稍后再试".into()))).await;
            return;
        };
        let host = host.clone();
        host.context.runtime.clone().spawn(async move {
            let _permit = permit;
            if !active(&host) {
                complete(None).await;
                return;
            }
            let text = manage_reply(action, host.change_plugin(&command.target, action).await);
            complete(Some(Reply::Text(text))).await;
        });
        return;
    }
    let reply = match command.action {
        Action::RustVersion => Some(Reply::Text(host.context.version_str())),
        Action::PythonVersion => {
            host.python_version().map(|version| Reply::Text(format!("Python {version}")))
        }
        Action::List => Some(Reply::Text(plugin_list(host).await)),
        Action::Help => Some(Reply::Text(help(host.context.client_id()))),
        Action::Permission => Some(Reply::Text(format!(
            "您的权限: {}",
            if command.admin { "管理员" } else { "没啥" }
        ))),
        Action::FetchRoom => Some(Reply::FetchRoom),
        Action::Manage(..) => unreachable!("管理命令已移交后台任务"),
    };
    complete(reply).await;
}

/// 必须在 Socket.IO 回调外等待真实 ACK，否则读循环无法消费回包。
async fn fetch_messages(room: RoomId, host: &BotHost, session: IcaAdmin) {
    let permission = &host.context.builtin.permission;
    if !host.is_accepting() || permission.check_room(room).is_err() {
        return;
    }
    let Ok((_, account, client)) = permission.current_client(Some(session.generation)) else {
        return;
    };
    if account != session.account {
        return;
    }
    match bridge::fetch_messages(&client, room, json!({}), Duration::from_secs(10)).await {
        Ok(values) => {
            let updates = host.ica_connection().subscribe();
            let current = updates.borrow();
            if session.matches(&current) {
                let batch = host
                    .context
                    .update_ica(|status| event_state::store_messages(status, room, &values));
                info!(
                    accepted = batch.accepted,
                    rejected = batch.rejected,
                    cached = batch.cached,
                    "当前房间消息查询已消费至有界缓存"
                );
            }
        }
        Err(_) => event!(Level::WARN, "当前房间消息查询失败或超时；缓存保持不变"),
    }
}

async fn plugin_list(host: &BotHost) -> String {
    let plugins = host.plugins().await;
    let enabled = plugins.iter().filter(|entry| entry.enabled).count();
    let mut list = format!(
        "shenbot v{VERSION}-{}
插件列表 ({enabled} / {}):",
        host.context.client_id(),
        plugins.len()
    );
    for entry in plugins {
        use std::fmt::Write;
        let disabled = if entry.enabled { "" } else { " [禁用]" };
        let _ = write!(
            list,
            "
[{}] {}({}){disabled}",
            entry.kind.label(),
            entry.id,
            entry.name
        );
        if let Some(state) = entry.state {
            let _ = write!(list, " [{state}]");
        }
    }
    list
}

fn manage_reply(action: PluginAction, result: PluginChange) -> String {
    use PluginAction::{Disable, Enable, Reload};
    use PluginChange::{Changed, Failed, NotFound, Unchanged};
    match (action, result) {
        (_, NotFound) => "未找到插件".into(),
        (Enable, Unchanged) => "无变化, 插件已经启用".into(),
        (Disable, Unchanged) => "无变化, 插件已经禁用".into(),
        (Enable, Changed) => "启用插件完成".into(),
        (Disable, Changed) => "禁用插件完成".into(),
        (Reload, Changed | Unchanged) => "重载成功".into(),
        (Enable, Failed(error)) => format!("启用插件失败, 错误: \n{error}"),
        (Disable, Failed(error)) => format!("禁用插件失败, 错误: \n{error}"),
        (Reload, Failed(error)) => format!("重载失败, 错误: \n{error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::BotConfig, context::BotContext};

    const ADMIN: Source = Source {
        ica: true,
        from_self: false,
        reply: false,
        admin: true,
    };

    #[tokio::test]
    async fn registered_management_switches_business_routes_but_cannot_lock_itself_out() {
        let context =
            BotContext::new(BotConfig::default(), tokio::runtime::Handle::current()).unwrap();
        let host = BotHost::new(context).unwrap();
        let routes = &host.context.builtin;
        let id = host.context.client_id();
        let tailchat = Source {
            ica: false,
            ..ADMIN
        };
        let disable = format!("/bot-disable-{id} builtin.info");
        let accepts = |source| routes.resolve(&disable, id, source).is_some();
        assert!(!accepts(Source {
            admin: false,
            ..tailchat
        }));
        assert!(!accepts(Source {
            reply: true,
            ..tailchat
        }));
        assert!(!accepts(Source {
            from_self: true,
            ..ADMIN
        }));
        assert!(routes.resolve(&disable, "other", ADMIN).is_none());
        assert!(
            routes
                .resolve(&format!("/bot-disable-extra-{id} builtin.info"), id, ADMIN)
                .is_none()
        );
        assert!(
            routes
                .resolve(&format!("/bot-reload-{id} builtin.info"), id, tailchat)
                .is_none()
        );
        assert!(routes.resolve("/bot-fetch", id, tailchat).is_none());
        assert!(routes.resolve("/bot-rs", id, ADMIN).is_some());

        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatch(&host, routes.resolve(&disable, id, tailchat), None, move |reply| async move {
            let _ = tx.send(reply);
        })
        .await;
        assert!(matches!(rx.await.unwrap(), Some(Reply::Text(_))));
        assert!(routes.resolve("/bot-rs", id, ADMIN).is_none());
        assert!(host.plugins().await.iter().any(|p| p.id == "builtin.info" && !p.enabled));
        assert!(matches!(
            host.change_plugin("builtin.admin", PluginAction::Disable).await,
            PluginChange::Failed(_)
        ));
        assert!(routes.resolve("/bot-ls", id, tailchat).is_some());
        assert!(matches!(
            host.change_plugin("builtin.info", PluginAction::Enable).await,
            PluginChange::Changed
        ));
        assert!(routes.resolve("/bot-rs", id, ADMIN).is_some());
    }

    #[test]
    fn ica_management_stays_bound_to_the_authorized_account_and_generation() {
        let backend = BuiltinBackend::new(std::sync::Weak::new());
        let connection = crate::ica::connection::Connection::default();
        let guard = connection.begin();
        let expected = ExpectedAccount::new(None);
        let authorize = |text| {
            let command = backend.resolve(text, "test", ADMIN);
            IcaAdmin::authorize(command, &connection.current(), &expected, 77)
        };
        let reload = "/bot-reload-test child";
        connection.online_data(guard.generation, (), Some(20002), false);
        assert!(authorize(reload).0.is_none(), "未就绪的账号不能抢先绑定");
        connection.online_data(guard.generation, (), Some(10001), true);
        let (_, session) = authorize(reload);
        let session = session.unwrap();
        assert!(session.matches(&connection.current()));
        connection.online_data(guard.generation, (), Some(20002), true);
        assert!(!session.matches(&connection.current()), "同代换号后不得执行或回复");
        assert!(authorize(reload).0.is_none());
        assert!(authorize("/bot-fetch").0.is_none());
        assert!(!expected.accepts_event(&connection.current(), guard.generation));
        let next = connection.begin();
        connection.online_data(next.generation, (), Some(10001), true);
        assert!(!session.matches(&connection.current()), "重连后不得回复旧命令");
        assert!(!expected.accepts_event(&connection.current(), guard.generation));
        assert!(authorize("/bot-fetch").1.is_some());
    }
}
