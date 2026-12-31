//! 每个单元有一个独立的生命周期任务。路由、快照与受理资格在同一把短锁下切换，
//! 加载、插件回调、排空都在锁外执行。

use std::{
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};

use ica_ext_sdk::{
    Event, HostClient, HostSnapshot, PluginHandler, PluginManifest, Services, Shutdown, UnitAction,
    UnitState, UnitSummary,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::timeout,
};

/// 预检得到可重复构造同版实例的工厂。回退不能再次读取已经变化的发布目录。
pub type Factory =
    Arc<dyn Fn() -> anyhow::Result<(PluginManifest, Arc<dyn PluginHandler>)> + Send + Sync>;

/// 只包含生命周期策略和加载入口。库路径、参数解析及平台 ABI 由加载器持有。
pub struct Unit {
    pub id: String,
    pub enabled: bool,
    pub allow_self_reload: bool,
    pub drain_timeout_ms: u64,
    pub serial: bool,
    pub load: Box<dyn Fn() -> anyhow::Result<Factory> + Send + Sync>,
}

mod generation;
#[cfg(test)]
mod tests;
mod worker;

use generation::Generation;
use worker::Worker;

pub struct Manager {
    core: Arc<Core>,
    workers: Mutex<JoinSet<()>>,
}

// 工厂只在加载成功后随代保存。串行切换失败时从旧映射重新构造，绝不重启已关闭的实例。
type Loaded = (PluginManifest, Arc<dyn PluginHandler>, Factory);
pub type Outcome = Result<bool, String>;

struct Request {
    action: UnitAction,
    reply: Option<oneshot::Sender<Outcome>>,
}

struct Core {
    units: Vec<Unit>,
    registry: Mutex<Registry>,
    stop: watch::Sender<Option<Shutdown>>,
    builtin: Vec<(String, Arc<Services>)>,
}

#[derive(Default)]
struct Registry {
    snapshot: Option<HostSnapshot>,
    connection_revision: u64,
    rooms_revision: u64,
    slots: Vec<Slot>,
    // 退场中、正在初始化的代都可能不在 active 上；外层期限先到也要立即撤销。
    scopes: Vec<Weak<HostClient>>,
    closing: bool,
}

struct Slot {
    entry: UnitSummary,
    active: Option<Generation>,
    // 每次受理都取走入口，操作完成后才归还。自重载与外部命令不能交叉热切。
    idle: Option<mpsc::Sender<Request>>,
}

impl Manager {
    pub fn new(units: Vec<Unit>) -> Self {
        Self::with_services(units, Vec::new())
    }

    pub fn with_services(units: Vec<Unit>, builtin: Vec<(String, Arc<Services>)>) -> Self {
        let slots = units
            .iter()
            .map(|unit| Slot {
                entry: UnitSummary {
                    id: unit.id.clone(),
                    name: unit.id.clone(),
                    enabled: unit.enabled,
                    state: if unit.enabled {
                        UnitState::Starting
                    } else {
                        UnitState::Stopped
                    },
                },
                active: None,
                idle: None,
            })
            .collect();
        Self {
            core: Arc::new(Core {
                units,
                registry: Mutex::new(Registry {
                    slots,
                    ..Default::default()
                }),
                stop: watch::channel(None).0,
                builtin,
            }),
            workers: Mutex::new(JoinSet::new()),
        }
    }

    pub fn dispatch(&self, event: Event) {
        let mut registry = self.core.lock();
        if registry.closing {
            return;
        }
        let Some(snapshot) = registry.snapshot.as_mut() else {
            return;
        };
        match &event {
            Event::ConnectionState(connection) => {
                if connection.generation < snapshot.connection.generation {
                    return;
                }
                // self_id 是宿主确认的主账号，不跟随未通过身份校验的连接切换。
                if connection.ready {
                    snapshot.self_id = snapshot.self_id.or(connection.account);
                }
                let clear_rooms = !snapshot.rooms.is_empty()
                    && (!connection.ready
                        || connection.generation != snapshot.connection.generation);
                if clear_rooms {
                    snapshot.rooms.clear();
                }
                snapshot.connection = connection.clone();
                registry.connection_revision += 1;
                if clear_rooms {
                    registry.rooms_revision += 1;
                }
            }
            Event::RoomsUpdated { rooms } => {
                snapshot.rooms.clone_from(rooms);
                registry.rooms_revision += 1;
            }
            _ => {}
        }
        for slot in &mut registry.slots {
            if let Some(active) = &mut slot.active {
                active.dispatch(&event);
            }
        }
    }

    pub async fn command(&self, id: &str, action: UnitAction) -> Outcome {
        let (tx, rx) = oneshot::channel();
        {
            let mut registry = self.core.lock();
            if registry.closing {
                return Err("插件运行时正在关闭".into());
            }
            let slot = registry
                .slots
                .iter_mut()
                .find(|s| s.entry.id == id)
                .ok_or_else(|| "未知插件单元".to_owned())?;
            slot.submit(Request {
                action,
                reply: Some(tx),
            })
            .map_err(str::to_owned)?;
        }
        rx.await
            .unwrap_or_else(|_| Err("插件管理任务已结束".into()))
    }
}

impl Slot {
    fn submit(&mut self, request: Request) -> Result<(), &'static str> {
        self.idle
            .take()
            .ok_or("插件正忙")?
            .try_send(request)
            .map_err(|_| "插件管理任务不可用")
    }
}

impl Core {
    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap()
    }

    // 仅复制活动代的导出表引用；类型匹配与插件回调均在释放路由锁后执行。
    fn service_snapshot(&self) -> Vec<(String, Arc<ica_ext_sdk::Services>)> {
        let registry = self.lock();
        if registry.closing {
            return Vec::new();
        }
        self.builtin
            .iter()
            .cloned()
            .chain(registry.slots.iter().filter_map(|slot| {
                let active = slot.active.as_ref()?;
                if active.scope.is_revoked() {
                    return None;
                }
                Some((slot.entry.id.clone(), active.services.clone()))
            }))
            .collect()
    }
}

impl Manager {
    pub fn summaries(&self) -> Vec<UnitSummary> {
        self.core
            .lock()
            .slots
            .iter()
            .map(|s| s.entry.clone())
            .collect()
    }

    pub async fn start(&self, host: HostClient, mut snapshot: HostSnapshot) {
        if snapshot.connection.ready {
            snapshot.self_id = snapshot.self_id.or(snapshot.connection.account);
        }
        let mut started = Vec::new();
        {
            let mut registry = self.core.lock();
            if registry.closing || registry.snapshot.is_some() {
                return;
            }
            registry.snapshot = Some(snapshot);
            let mut workers = self.workers.lock().unwrap();
            for index in 0..self.core.units.len() {
                let (tx, rx) = oneshot::channel();
                started.push(rx);
                let worker = Worker::new(self.core.clone(), index, host.clone());
                workers.spawn(worker.run(tx));
            }
        }
        for ready in started {
            if ready.await.is_err() {
                tracing::warn!("插件启动任务提前结束");
            }
        }
        let summaries = self.summaries();
        let enabled_count = summaries.iter().filter(|summary| summary.enabled).count();
        tracing::info!(
            total = summaries.len(),
            enabled = enabled_count,
            "原生插件初始化完成"
        );
        for summary in &summaries {
            tracing::info!(
                plugin_id = %summary.id,
                enabled = summary.enabled,
                state = summary.state.label(),
                "原生插件状态"
            );
        }
    }

    pub fn stop_accepting(&self) {
        self.core.lock().closing = true;
    }

    pub async fn stop(&self, shutdown: Shutdown) {
        self.stop_accepting();
        self.core.stop.send_replace(Some(shutdown));
        let mut workers = std::mem::take(&mut *self.workers.lock().unwrap());
        let budget = Duration::from_millis(shutdown.grace_ms);
        if timeout(budget, async {
            while let Some(result) = workers.join_next().await {
                if result.is_err() {
                    tracing::warn!("插件管理任务异常退出");
                }
            }
        })
        .await
        .is_err()
        {
            tracing::warn!("插件运行时排空超时，撤销剩余插件");
            workers.abort_all();
        }
        let (scopes, slots) = {
            let mut registry = self.core.lock();
            let remaining: Vec<_> = registry
                .slots
                .iter_mut()
                .filter_map(|s| s.active.take())
                .collect();
            (std::mem::take(&mut registry.scopes), remaining)
        };
        for scope in scopes.into_iter().filter_map(|scope| scope.upgrade()) {
            scope.revoke();
        }
        drop(slots);
    }
}
