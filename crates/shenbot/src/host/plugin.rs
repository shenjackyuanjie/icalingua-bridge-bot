//! 中立插件视图和当前宿主实例的全局 ID 所有权。
use std::{collections::HashMap, sync::Mutex};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginKind {
    Builtin,
    Py,
    Native,
}

impl PluginKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Py => "py",
            Self::Native => "native",
        }
    }
}

#[derive(Debug)]
pub struct PluginSummary {
    pub id: String,
    pub name: String,
    pub kind: PluginKind,
    pub enabled: bool,
    pub state: Option<&'static str>,
}

pub(crate) use ica_ext_sdk::UnitAction as PluginAction;

#[derive(Debug)]
pub(crate) enum PluginChange {
    NotFound,
    Unchanged,
    Changed,
    Failed(anyhow::Error),
}

/// 管理接口只处理逻辑插件；事件投递和宿主生命周期仍由具体后端负责。
#[ica_ext_sdk::async_trait]
pub(crate) trait PluginBackend: Sync {
    fn kind(&self) -> PluginKind;
    async fn append_plugins(&self, plugins: &mut Vec<PluginSummary>);
    async fn change(&self, id: &str, action: PluginAction) -> PluginChange;
}

/// 仅在后端掌握权威状态时短路；原生插件以运行时回执为准。
pub(crate) fn already_applied(action: PluginAction, enabled: bool) -> bool {
    matches!((action, enabled), (PluginAction::Enable, true) | (PluginAction::Disable, false))
}

#[derive(Debug, Default)]
pub struct PluginRegistry {
    owners: Mutex<HashMap<String, PluginKind>>,
}

impl PluginRegistry {
    /// 同类和跨类均不得重复注册；停用或重载不释放原占位。
    pub fn claim(&self, id: &str, kind: PluginKind) -> Result<(), PluginKind> {
        use std::collections::hash_map::Entry;
        match self.owners.lock().unwrap().entry(id.to_owned()) {
            Entry::Vacant(entry) => {
                entry.insert(kind);
                Ok(())
            }
            Entry::Occupied(entry) => Err(*entry.get()),
        }
    }

    pub fn owner(&self, id: &str) -> Option<PluginKind> {
        self.owners.lock().unwrap().get(id).copied()
    }

    /// 插件已经完成排空、从后端移除并退役后才可释放 ID。
    pub fn release(&self, id: &str, kind: PluginKind) {
        let mut owners = self.owners.lock().unwrap();
        if owners.get(id) == Some(&kind) {
            owners.remove(id);
        }
    }
}
