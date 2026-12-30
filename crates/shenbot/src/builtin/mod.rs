//! 随每次 Bot 运行注册的内置插件。命令的开关与共享数据的生命周期相互独立。
pub(crate) mod cache;
mod commands;
mod message;
mod permission;
mod room;
mod services;

use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};

use ica_ext_sdk::{Services, commands::CommandRegistry};
use tokio::sync::Semaphore;

use crate::{
    context::BotContext,
    host::{
        PluginAction, PluginChange,
        plugin::{PluginBackend, PluginKind, PluginRegistry, PluginSummary},
    },
};
pub(crate) use commands::help;
pub use message::MessageService;
pub(crate) use permission::ExpectedAccount;
pub use permission::PermissionService;
pub use room::RoomService;
pub(crate) use services::message_snapshot;
pub use services::{MessageCacheService, StatusService};

struct Plugin {
    id: &'static str,
    name: &'static str,
    commands: CommandRegistry<commands::Action>,
    exports: Option<Arc<Services>>,
    // 常驻服务与恢复管理入口不可摘除。
    switch: Option<AtomicBool>,
}

impl Plugin {
    fn service<T: Send + Sync + 'static>(id: &'static str, name: &'static str, service: T) -> Self {
        let mut exports = Services::default();
        exports.provide(service).expect("新建的服务目录不含重复类型");
        Self {
            id,
            name,
            commands: CommandRegistry::new(&[]),
            exports: Some(Arc::new(exports)),
            switch: None,
        }
    }

    fn commands(
        id: &'static str,
        name: &'static str,
        commands: CommandRegistry<commands::Action>,
        switch: Option<AtomicBool>,
    ) -> Self {
        Self {
            id,
            name,
            commands,
            exports: None,
            switch,
        }
    }

    fn enabled(&self) -> bool {
        self.switch.as_ref().is_none_or(|enabled| enabled.load(Ordering::Acquire))
    }
}

pub(crate) struct BuiltinBackend {
    plugins: [Plugin; 8],
    pub(crate) permission: PermissionService,
    pub(crate) message: MessageService,
    pub(crate) room: RoomService,
    pub(crate) status: StatusService,
    pub(crate) cache: MessageCacheService,
    fetch_slot: Arc<Semaphore>,
    command_slots: Arc<Semaphore>,
}

impl BuiltinBackend {
    pub(crate) fn new(context: Weak<BotContext>) -> Self {
        let status = StatusService(context.clone());
        let permission = PermissionService::new(context.clone());
        let message = MessageService {
            permission: permission.clone(),
        };
        let room = RoomService {
            permission: permission.clone(),
        };
        let cache = MessageCacheService(context);
        Self {
            permission: permission.clone(),
            message: message.clone(),
            room: room.clone(),
            plugins: [
                Plugin::service("builtin.permission", "权限与账号服务", permission),
                Plugin::service("builtin.message", "消息发送服务", message),
                Plugin::service("builtin.room", "房间与成员服务", room),
                Plugin::service("builtin.status", "宿主状态服务", status.clone()),
                Plugin::service("builtin.cache", "已加载消息服务", cache.clone()),
                Plugin::commands("builtin.admin", "插件管理与帮助", commands::ADMIN, None),
                Plugin::commands(
                    "builtin.info",
                    "版本与权限查询",
                    commands::INFO,
                    Some(AtomicBool::new(true)),
                ),
                Plugin::commands(
                    "builtin.fetch",
                    "更新当前房间消息",
                    commands::FETCH,
                    Some(AtomicBool::new(true)),
                ),
            ],
            status,
            cache,
            fetch_slot: Arc::new(Semaphore::new(1)),
            command_slots: Arc::new(Semaphore::new(16)),
        }
    }

    pub(crate) fn register(&self, registry: &PluginRegistry) -> anyhow::Result<()> {
        for plugin in &self.plugins {
            registry
                .claim(plugin.id, self.kind())
                .map_err(|_| anyhow::anyhow!("内置插件 ID 重复：{}", plugin.id))?;
        }
        Ok(())
    }

    pub(crate) fn services(&self) -> Vec<(String, Arc<Services>)> {
        self.plugins
            .iter()
            .filter_map(|plugin| Some((plugin.id.to_owned(), plugin.exports.as_ref()?.clone())))
            .collect()
    }
}

#[ica_ext_sdk::async_trait]
impl PluginBackend for BuiltinBackend {
    fn kind(&self) -> PluginKind { PluginKind::Builtin }

    async fn append_plugins(&self, plugins: &mut Vec<PluginSummary>) {
        plugins.extend(self.plugins.iter().map(|plugin| PluginSummary {
            id: plugin.id.into(),
            name: plugin.name.into(),
            kind: self.kind(),
            enabled: plugin.enabled(),
            state: plugin.switch.is_none().then_some("常驻"),
        }));
    }

    async fn change(&self, id: &str, action: PluginAction) -> PluginChange {
        let Some(plugin) = self.plugins.iter().find(|plugin| plugin.id == id) else {
            return PluginChange::NotFound;
        };
        let enabled = match action {
            PluginAction::Enable => true,
            PluginAction::Disable => false,
            PluginAction::Reload => {
                return PluginChange::Failed(anyhow::anyhow!("内置插件随宿主编译，不支持热重载"));
            }
        };
        match &plugin.switch {
            None if !enabled => PluginChange::Failed(anyhow::anyhow!("常驻服务和管理入口不可停用")),
            Some(switch) if switch.swap(enabled, Ordering::AcqRel) != enabled => {
                PluginChange::Changed
            }
            _ => PluginChange::Unchanged,
        }
    }
}
