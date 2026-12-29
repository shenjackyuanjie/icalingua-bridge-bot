//! 协议层和插件后端之间的中立宿主。
mod external;
pub mod plugin;
pub(crate) mod runtime;

use crate::{
    context::BotContext,
    data_struct::{
        ica::{MessageId, RoomId, all_rooms::JoinRequestRoom, messages::NewMessage},
        tailchat::messages::ReceiveMessage,
    },
    ica::connection::{Connection, ConnectionState},
    py::{self, host::PluginHost as PyPluginHost},
};
use external::ExternalBackend;
use plugin::{PluginKind, PluginRegistry, PluginSummary};
use rust_socketio::asynchronous::Client;
use serde_json::Value;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::Semaphore;

/// 指定 self_id 时只认该账号，否则按本宿主首次就绪的账号绑定，跨重连保持。
#[derive(Clone)]
pub(crate) struct ExpectedAccount(Arc<OnceLock<i64>>);

impl ExpectedAccount {
    pub(crate) fn new(configured: Option<i64>) -> Self {
        let account = OnceLock::new();
        if let Some(id) = configured.filter(|id| *id > 0) {
            let _ = account.set(id);
        }
        Self(Arc::new(account))
    }

    fn get(&self) -> Option<i64> { self.0.get().copied() }

    pub(crate) fn ready<T: Clone>(&self, state: &ConnectionState<T>) -> Option<i64> {
        let account = state.account.filter(|_| state.ready())?;
        (account == *self.0.get_or_init(|| account)).then_some(account)
    }
}

pub struct BotHost {
    pub context: Arc<BotContext>,
    pub(crate) expected_account: ExpectedAccount,
    pub registry: Arc<PluginRegistry>,
    py: Option<Arc<PyPluginHost>>,
    ext: Option<ExternalBackend>,
    accepting: AtomicBool,
    pub(crate) fetch_slot: Arc<Semaphore>,
    pub(crate) command_slots: Arc<Semaphore>,
}

pub(crate) use ica_ext_sdk::SharedAction as PluginAction;

#[derive(Debug)]
pub(crate) enum PluginChange {
    NotFound,
    Unchanged,
    Changed,
    Failed(anyhow::Error),
}

impl BotHost {
    pub fn new(context: Arc<BotContext>) -> anyhow::Result<Arc<Self>> {
        let registry = Arc::new(PluginRegistry::default());
        let expected_account =
            ExpectedAccount::new(context.config.ica.as_ref().map(|ica| ica.self_id));
        let ext = if context.config.check_ext() {
            // 与 Python 共用插件目录；即使禁用了 Python，也沿用显式设置的插件路径。
            let directory =
                context.config.py.as_ref().map_or("./plugins", |py| py.plugin_path.as_str());
            let units = crate::config::load_units(std::path::Path::new(directory))?;
            let config = context.config.ext.clone().unwrap_or_default();
            // 在 Python 首次扫描前保留 unit 以及子插件的 ID，含未启用的插件。
            for id in units.iter().flat_map(crate::config::ExtPluginConfig::reserved_ids) {
                registry
                    .claim(id, PluginKind::Ext)
                    .map_err(|_| anyhow::anyhow!("外部插件 ID 重复：{id}"))?;
            }
            Some(ExternalBackend::new(&context, config, units, expected_account.clone())?)
        } else {
            None
        };
        let py = context
            .config
            .check_py()
            .then(|| PyPluginHost::new(context.clone(), registry.clone()));
        Ok(Arc::new(Self {
            context,
            expected_account,
            registry,
            py,
            ext,
            accepting: AtomicBool::new(true),
            fetch_slot: Arc::new(Semaphore::new(1)),
            command_slots: Arc::new(Semaphore::new(16)),
        }))
    }

    pub async fn start(&self) -> anyhow::Result<()> {
        if let Some(py) = &self.py {
            py::init_py(py).await?;
        }
        if let Some(ext) = &self.ext {
            ext.start().await;
        }
        Ok(())
    }

    pub fn is_accepting(&self) -> bool { self.accepting.load(Ordering::Acquire) }

    /// 关闭新命令/事件的入口，但保留连接供已经接纳的插件动作使用。
    pub fn stop_accepting(&self) {
        self.accepting.store(false, Ordering::Release);
        if let Some(py) = &self.py {
            py.stop_accepting();
        }
        if let Some(ext) = &self.ext {
            ext.stop_accepting();
        }
    }

    /// 排空插件；调用方在本阶段结束后再停止 Socket.IO。
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.stop_accepting();
        let python = async {
            if let Some(py) = &self.py {
                py.shutdown().await?;
            }
            Ok(())
        };
        let external = async {
            if let Some(ext) = &self.ext {
                ext.shutdown().await;
            }
        };
        let (python_result, ()) = tokio::join!(python, external);
        python_result
    }

    pub fn ica_connection(&self) -> &Connection<Client> { &self.context.ica_connection }

    #[cfg(test)]
    pub(crate) fn python(&self) -> Option<&Arc<PyPluginHost>> { self.py.as_ref() }

    pub(crate) fn python_version(&self) -> Option<&'static str> {
        self.py.as_ref().map(|_| py::runtime_version())
    }

    pub async fn plugins(&self) -> Vec<PluginSummary> {
        let mut plugins = if let Some(py) = &self.py {
            py.plugins().await
        } else {
            Vec::new()
        };
        if let Some(ext) = &self.ext {
            plugins.extend(ext.summaries());
        }
        plugins.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        plugins
    }

    pub(crate) async fn change_plugin(&self, id: &str, action: PluginAction) -> PluginChange {
        if !self.is_accepting() {
            return PluginChange::Failed(anyhow::anyhow!("插件服务正在关闭"));
        }
        match self.registry.owner(id) {
            Some(PluginKind::Py) => (),
            Some(PluginKind::Ext) => {
                return match &self.ext {
                    Some(ext) => ext.change(id, action).await,
                    None => PluginChange::NotFound,
                };
            }
            None => return PluginChange::NotFound,
        }
        let Some(py) = &self.py else {
            return PluginChange::NotFound;
        };
        let Some(enabled) = py.plugin_status(id).await else {
            return PluginChange::NotFound;
        };
        let result = match (action, enabled) {
            (PluginAction::Enable, true) | (PluginAction::Disable, false) => {
                return PluginChange::Unchanged;
            }
            (PluginAction::Enable, false) => py.set_plugin_enabled(id, true).await,
            (PluginAction::Disable, true) => py.set_plugin_enabled(id, false).await,
            (PluginAction::Reload, _) => py.reload_plugin(id).await,
        };
        match result {
            Ok(()) => PluginChange::Changed,
            Err(error) => PluginChange::Failed(error),
        }
    }

    fn accepting_python(&self) -> Option<&Arc<PyPluginHost>> {
        self.py.as_ref().filter(|_| self.is_accepting())
    }

    pub(crate) async fn dispatch_ica_candidate<T: Clone>(
        &self,
        connection: &ConnectionState<T>,
        generation: u64,
        message: &NewMessage,
    ) {
        let accepting_ext = self.is_accepting().then_some(self.ext.as_ref()).flatten();
        let accepting_py = self.accepting_python();
        if accepting_ext.is_none() && accepting_py.is_none() {
            return;
        }
        let Some(candidate) =
            crate::ica::candidate::snapshot(connection, generation, message, chrono::Utc::now())
        else {
            return;
        };
        if let Some(ext) = accepting_ext {
            ext.dispatch_message_candidate(candidate.clone());
        }
        if let Some(py) = accepting_py {
            py.dispatch_ica_candidate_snapshot(&candidate).await;
        }
    }

    /// 实时、经过 sender 过滤的消息入口；与候选、历史缓存和 wire hook 分离。
    pub(crate) async fn dispatch_ica_message(
        &self,
        message: &NewMessage,
        client: &Client,
        generation: u64,
    ) {
        if self.ica_connection().with_open_generation(generation, || ()).is_none() {
            return;
        }
        if self.is_accepting()
            && let Some(ext) = &self.ext
        {
            ext.dispatch_message(generation, message);
        }
        if let Some(py) = self.accepting_python() {
            py.dispatch_ica_message(message, client).await;
        }
    }

    /// 广播由当前连接成功写入的房间快照。
    pub(crate) fn dispatch_ica_rooms(&self, generation: u64, full: bool) {
        if self.is_accepting()
            && let Some(ext) = &self.ext
        {
            let rooms = self.context.read_ica(|status| status.rooms.clone());
            ext.dispatch_rooms(generation, &rooms, full);
        }
    }

    pub(crate) async fn dispatch_ica_bridge_event(
        &self,
        client: &Client,
        name: &str,
        args: impl FnOnce() -> Vec<Value>,
    ) {
        if let Some(py) = self.accepting_python() {
            py::call::ica_bridge_event_py(py, client, name, args()).await;
        }
    }

    pub(crate) async fn dispatch_ica_delete(
        &self,
        generation: u64,
        room_id: Option<RoomId>,
        id: MessageId,
        client: &Client,
    ) {
        if self.ica_connection().with_open_generation(generation, || ()).is_none() {
            return;
        }
        if self.is_accepting()
            && let Some(ext) = &self.ext
        {
            ext.dispatch_delete(generation, room_id, &id);
        }
        if let Some(py) = self.accepting_python() {
            py::call::ica_delete_message_py(py, id, client).await;
        }
    }

    pub(crate) async fn dispatch_ica_update(
        &self,
        generation: u64,
        client: &Client,
        room: RoomId,
        id: &str,
        patch: &Value,
    ) {
        if self.ica_connection().with_open_generation(generation, || ()).is_none() {
            return;
        }
        if self.is_accepting()
            && let Some(ext) = &self.ext
        {
            ext.dispatch_message_updated(generation, room, id, patch);
        }
        if let Some(py) = self.accepting_python() {
            py::call::ica_message_updated_py(py, client, room, id, patch).await;
        }
    }

    pub(crate) async fn dispatch_ica_join_request(
        &self,
        generation: u64,
        event: JoinRequestRoom,
        client: &Client,
    ) {
        if self.ica_connection().with_open_generation(generation, || ()).is_none() {
            return;
        }
        if self.is_accepting()
            && let Some(ext) = &self.ext
        {
            ext.dispatch_join_request(generation, &event);
        }
        if let Some(py) = self.accepting_python() {
            py::call::ica_join_request_py(py, event, client).await;
        }
    }

    pub(crate) async fn dispatch_tailchat_message(
        &self,
        message: &ReceiveMessage,
        client: &Client,
    ) {
        if let Some(py) = self.accepting_python() {
            py::call::tailchat_new_message_py(py, message, client).await;
        }
    }
}
