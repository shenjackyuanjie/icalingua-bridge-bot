//! 协议层和插件后端之间的中立宿主。
mod events;
mod external;
pub mod plugin;
pub(crate) mod runtime;

use crate::{
    context::BotContext,
    ica::connection::Connection,
    py::{self, host::PluginHost as PyPluginHost},
};
use external::ExternalBackend;
pub(crate) use plugin::{PluginAction, PluginChange};
use plugin::{PluginBackend, PluginRegistry, PluginSummary};
use rust_socketio::asynchronous::Client;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub struct BotHost {
    pub context: Arc<BotContext>,
    pub registry: Arc<PluginRegistry>,
    py: Option<Arc<PyPluginHost>>,
    ext: Option<ExternalBackend>,
    accepting: AtomicBool,
}

impl BotHost {
    pub fn new(context: Arc<BotContext>) -> anyhow::Result<Arc<Self>> {
        Self::with_units(context, Vec::new())
    }

    /// 内置插件总是先占用 ID；进程内 Rust 单元可选，Python 使用同一目录。
    pub fn with_units(
        context: Arc<BotContext>,
        units: Vec<shen_runtime::Unit>,
    ) -> anyhow::Result<Arc<Self>> {
        let registry = Arc::new(PluginRegistry::default());
        context.builtin.register(&registry)?;
        let ext = if units.is_empty() {
            None
        } else {
            Some(ExternalBackend::new(&context, &registry, units)?)
        };
        let py = context
            .config
            .check_py()
            .then(|| PyPluginHost::new(context.clone(), registry.clone()));
        Ok(Arc::new(Self {
            context,
            registry,
            py,
            ext,
            accepting: AtomicBool::new(true),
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

    fn backends(&self) -> impl Iterator<Item = &dyn PluginBackend> {
        [
            Some(&self.context.builtin as &dyn PluginBackend),
            self.py.as_ref().map(|py| py as &dyn PluginBackend),
            self.ext.as_ref().map(|ext| ext as &dyn PluginBackend),
        ]
        .into_iter()
        .flatten()
    }

    pub async fn plugins(&self) -> Vec<PluginSummary> {
        let mut plugins = Vec::new();
        for backend in self.backends() {
            backend.append_plugins(&mut plugins).await;
        }
        plugins.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        plugins
    }

    pub(crate) async fn change_plugin(&self, id: &str, action: PluginAction) -> PluginChange {
        if !self.is_accepting() {
            return PluginChange::Failed(anyhow::anyhow!("插件服务正在关闭"));
        }
        let Some(owner) = self.registry.owner(id) else {
            return PluginChange::NotFound;
        };
        match self.backends().find(|backend| backend.kind() == owner) {
            Some(backend) => backend.change(id, action).await,
            None => PluginChange::NotFound,
        }
    }
}
