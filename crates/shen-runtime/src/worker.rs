use std::{future::Future, sync::Arc, time::Duration};

use ica_ext_sdk::{HostClient, Shutdown, ShutdownReason, UnitAction, UnitState};
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    time::{Instant, timeout},
};

use super::{
    Core, Factory, Loaded, Outcome, Request, Unit,
    generation::{Generation, isolated},
};

const START_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct Worker {
    core: Arc<Core>,
    index: usize,
    host: HostClient,
    // 无法确认旧监听器已释放时，不在本进程内再次绑定。
    quarantined: bool,
    deadline: Option<Instant>,
    loading: Arc<Semaphore>,
}

impl Worker {
    pub fn new(core: Arc<Core>, index: usize, host: HostClient) -> Self {
        Self {
            core,
            index,
            host,
            quarantined: false,
            deadline: None,
            loading: Arc::new(Semaphore::new(1)),
        }
    }

    fn unit(&self) -> &Unit {
        &self.core.units[self.index]
    }

    pub async fn run(mut self, ready: oneshot::Sender<()>) {
        let mut stop = self.core.stop.subscribe();
        let (tx, mut rx) = mpsc::channel(1);
        if self.unit().enabled {
            let _ = self.execute(UnitAction::Enable, &tx).await;
        } else {
            self.core.lock().slots[self.index].idle = Some(tx.clone());
        }
        let _ = ready.send(());
        loop {
            let request = tokio::select! {
                biased;
                _ = stop.wait_for(Option::is_some) => break,
                Some(request) = rx.recv() => request,
            };
            let outcome = self.execute(request.action, &tx).await;
            if let Some(reply) = request.reply {
                let _ = reply.send(outcome);
            }
        }
        let shutdown = (*stop.borrow()).expect("宿主已广播停机");
        if let Some(old) = self.detach()
            && let Err(error) = self.retire(old, shutdown.reason).await
        {
            tracing::warn!(id = %self.unit().id, %error, "插件关停失败");
        }
    }

    async fn execute(&mut self, action: UnitAction, tx: &mpsc::Sender<Request>) -> Outcome {
        // 一次操作共用排空和恢复预算，避免候选、旧版和回退代各自耗尽整个根宽限期。
        self.deadline = Some(
            Instant::now()
                + Duration::from_millis(self.unit().drain_timeout_ms)
                + Duration::from_secs(30),
        );
        let outcome = self.apply(action).await;
        self.deadline = None;
        if let Err(error) = &outcome {
            tracing::warn!(id = %self.unit().id, ?action, %error, "插件管理操作失败");
        }
        let mut registry = self.core.lock();
        let slot = &mut registry.slots[self.index];
        slot.entry.state = if slot.active.is_some() {
            UnitState::Active
        } else if slot.entry.enabled || self.quarantined {
            UnitState::Failed
        } else {
            UnitState::Stopped
        };
        slot.idle = Some(tx.clone());
        outcome
    }

    async fn apply(&mut self, action: UnitAction) -> Outcome {
        let enabled = {
            let mut registry = self.core.lock();
            if registry.closing {
                return Err("插件运行时正在关闭".into());
            }
            let slot = &mut registry.slots[self.index];
            let enabled = slot.entry.enabled;
            match action {
                UnitAction::Disable => slot.entry.enabled = false,
                _ if self.quarantined => return Err("上次退场未完成，请重启 Bot".into()),
                UnitAction::Enable if slot.active.is_some() => return Ok(false),
                UnitAction::Reload if !enabled => return Err("插件未启用".into()),
                _ => {
                    slot.entry.enabled = true;
                    if slot.active.is_none() {
                        slot.entry.state = UnitState::Starting;
                    }
                }
            }
            enabled
        };
        if action == UnitAction::Disable {
            if let Some(old) = self.detach() {
                self.retire(old, ShutdownReason::Disable).await?;
            }
            if self.quarantined {
                return Err("插件未能正常退场，请重启 Bot".into());
            }
            return Ok(enabled);
        }

        // DLL、清单与工厂验证均在摘除旧路由之前完成。
        let candidate = self.load(None).await?;
        let fallback = if self.unit().serial {
            self.suspend_active().await?
        } else {
            None
        };
        match self.activate(candidate).await {
            Ok(Some(old)) => self.retire(old, ShutdownReason::Reload).await?,
            Ok(None) => {}
            Err(error) => {
                return Err(match fallback {
                    Some(previous) => self.rollback(previous, error).await,
                    None => error,
                });
            }
        }
        Ok(true)
    }

    async fn suspend_active(&mut self) -> Result<Option<Factory>, String> {
        let Some(old) = self.detach() else {
            return Ok(None);
        };
        let factory = old.factory.clone();
        self.retire(old, ShutdownReason::Reload).await?;
        self.core.lock().slots[self.index].entry.state = UnitState::Starting;
        Ok(Some(factory))
    }

    async fn rollback(&mut self, factory: Factory, error: String) -> String {
        if self.quarantined || self.core.lock().closing {
            return error;
        }
        let Ok(old) = self.load(Some(factory)).await else {
            return format!("{error}（且旧版重新构造失败）");
        };
        match self.activate(old).await {
            Ok(_) => format!("{error}（已回退到旧版）"),
            Err(_) => format!("{error}（且旧版重新启动失败）"),
        }
    }

    fn detach(&self) -> Option<Generation> {
        let mut registry = self.core.lock();
        let slot = &mut registry.slots[self.index];
        let old = slot.active.take()?;
        slot.entry.state = UnitState::Draining;
        Some(old)
    }

    async fn retire(&mut self, old: Generation, reason: ShutdownReason) -> Result<(), String> {
        let mut shutdown = Shutdown {
            reason,
            grace_ms: self.unit().drain_timeout_ms,
        };
        if let Some(deadline) = self.deadline {
            shutdown.grace_ms = shutdown.grace_ms.min(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64,
            );
        }
        if let Some(stop) = *self.core.stop.borrow() {
            shutdown.reason = stop.reason;
            shutdown.grace_ms = shutdown.grace_ms.min(stop.grace_ms);
        }
        old.drain(shutdown)
            .await
            .inspect_err(|_| self.quarantined = true)
    }

    async fn starting<T>(
        &self,
        future: impl Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        let mut stop = self.core.stop.subscribe();
        let budget = self
            .deadline
            .expect("仅在管理操作内启动")
            .saturating_duration_since(Instant::now())
            .saturating_sub(Duration::from_secs(2))
            .min(START_TIMEOUT);
        if budget.is_zero() {
            return Err("插件启动超时".into());
        }
        tokio::select! {
            biased;
            _ = stop.wait_for(Option::is_some) => Err("插件运行时正在关闭".into()),
            result = timeout(budget, future) => result.map_err(|_| "插件启动超时".to_owned())?,
        }
    }

    async fn load(&self, fallback: Option<Factory>) -> Result<Loaded, String> {
        let core = self.core.clone();
        let index = self.index;
        self.starting(async {
            // spawn_blocking 开始后不能取消；超时后不允许同一单元的工厂无限堆积。
            let permit = self
                .loading
                .clone()
                .try_acquire_owned()
                .map_err(|_| "上次插件构造仍未结束".to_owned())?;
            let loaded = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let factory = match fallback {
                    Some(f) => f,
                    None => (core.units[index].load)()?,
                };
                let (manifest, handler) = factory()?;
                anyhow::Ok((manifest, handler, factory))
            })
            .await
            .map_err(|_| "插件构造任务异常".to_owned())?
            .map_err(|error| {
                tracing::warn!(id = %self.unit().id, error = %error, "插件加载失败");
                format!("插件加载失败：{error}")
            })?;
            if loaded.0.id != self.unit().id {
                return Err("插件清单 ID 不匹配".into());
            }
            Ok(loaded)
        })
        .await
    }

    fn generation(&self, loaded: Loaded) -> Generation {
        let token = Arc::new(());
        let reload = self.unit().allow_self_reload.then(|| {
            let core = Arc::downgrade(&self.core);
            let index = self.index;
            let token = token.clone();
            Arc::new(move || {
                let Some(core) = core.upgrade() else {
                    return false;
                };
                let mut registry = core.lock();
                if registry.closing {
                    return false;
                }
                let slot = &mut registry.slots[index];
                if !slot
                    .active
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(&active.token, &token))
                {
                    return false;
                }
                // 仅投递：发起升级的事件本身也在这代的排空集合内。
                slot.submit(Request {
                    action: UnitAction::Reload,
                    reply: None,
                })
                .is_ok()
            }) as Arc<dyn Fn() -> bool + Send + Sync>
        });
        // 直接读取当前路由；服务与业务实例共享一个发布点，不另建全局注册表。
        let directory = Arc::downgrade(&self.core);
        let scope = Arc::new(self.host.scoped_with_services(
            self.unit().id.clone(),
            reload,
            move || {
                directory
                    .upgrade()
                    .map(|core| core.service_snapshot())
                    .unwrap_or_default()
            },
        ));
        let mut registry = self.core.lock();
        registry.scopes.retain(|s| s.strong_count() > 0);
        registry.scopes.push(Arc::downgrade(&scope));
        Generation::new(loaded, scope, token)
    }

    async fn activate(&mut self, loaded: Loaded) -> Result<Option<Generation>, String> {
        let mut candidate = Some(self.generation(loaded));
        let result = self.starting(self.initialize(&mut candidate)).await;
        if let Some(failed) = candidate {
            // on_ready 可能在启动后台服务之后才报错，即使从未接流量也要完整清理。
            self.retire(failed, ShutdownReason::Disable).await?;
        }
        result
    }

    async fn initialize(
        &self,
        candidate: &mut Option<Generation>,
    ) -> Result<Option<Generation>, String> {
        let (snapshot, mut connection, mut rooms) = {
            let registry = self.core.lock();
            (
                registry.snapshot.clone().unwrap(),
                registry.connection_revision,
                registry.rooms_revision,
            )
        };
        let next = candidate.as_mut().unwrap();
        let mut services = ica_ext_sdk::Services::default();
        let mut result: Result<(), String> = Ok(());
        isolated(async {
            next.handler.on_ready(next.host(), snapshot).await;
            result = if let Some(reason) = next.handler.startup_error() {
                let reason = reason.trim();
                Err(if reason.is_empty() {
                    "插件报告启动失败".to_owned()
                } else {
                    reason.to_owned()
                })
            } else {
                next.handler
                    .register_services(&mut services)
                    .map_err(str::to_owned)
            };
        })
        .await?;
        result?;
        next.services = Arc::new(services);
        let next = candidate.as_ref().unwrap();
        // on_ready 期间仍可能有快照抵达。只补发变化过且订阅的状态，并在同一临界区
        // 完成最终版本核验和路由切换，不会把未就绪的候选暴露给业务事件。
        loop {
            let (state, updated) = {
                let mut registry = self.core.lock();
                if registry.closing {
                    return Err("插件运行时正在关闭".into());
                }
                let snapshot = registry.snapshot.as_ref().unwrap();
                let subscribe = &next.manifest.subscribe;
                let state = (subscribe.connection_events
                    && connection != registry.connection_revision)
                    .then(|| snapshot.connection.clone());
                let updated = (subscribe.rooms_events && rooms != registry.rooms_revision)
                    .then(|| snapshot.rooms.clone());
                if state.is_none() && updated.is_none() {
                    let slot = &mut registry.slots[self.index];
                    slot.entry.name.clone_from(&next.manifest.name);
                    slot.entry.state = UnitState::Active;
                    return Ok(slot.active.replace(candidate.take().unwrap()));
                }
                connection = registry.connection_revision;
                rooms = registry.rooms_revision;
                (state, updated)
            };
            isolated(async {
                if let Some(state) = state {
                    next.handler
                        .on_event(next.host(), ica_ext_sdk::Event::ConnectionState(state))
                        .await;
                }
                if let Some(updated) = updated {
                    next.handler
                        .on_event(
                            next.host(),
                            ica_ext_sdk::Event::RoomsUpdated { rooms: updated },
                        )
                        .await;
                }
            })
            .await?;
        }
    }
}
