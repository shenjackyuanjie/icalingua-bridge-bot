use std::{
    future::Future,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::FutureExt;
use ica_ext_sdk::{
    Event, HostClient, MAX_EVENTS, PluginHandler, PluginManifest, Shutdown, Snapshots,
};
use tokio::{
    task::JoinSet,
    time::{Instant, timeout_at},
};

use super::{Factory, Loaded};

pub(super) struct Generation {
    pub manifest: PluginManifest,
    pub services: Arc<ica_ext_sdk::Services>,
    pub handler: Arc<dyn PluginHandler>,
    pub factory: Factory,
    pub(super) scope: Arc<HostClient>,
    pub token: Arc<()>,
    snapshots: Arc<Mutex<Option<Snapshots>>>,
    events: JoinSet<()>,
}

impl Drop for Generation {
    fn drop(&mut self) {
        // 也覆盖父任务被取消、失败的候选以及提前退出。
        self.scope.revoke();
        self.events.abort_all();
    }
}

impl Generation {
    pub fn new(
        (manifest, handler, factory): Loaded,
        scope: Arc<HostClient>,
        token: Arc<()>,
    ) -> Self {
        Self {
            services: Default::default(),
            manifest,
            handler,
            factory,
            scope,
            token,
            snapshots: Default::default(),
            events: JoinSet::new(),
        }
    }

    pub fn host(&self) -> HostClient {
        self.scope.as_ref().clone()
    }

    pub fn dispatch(&mut self, event: &Event) {
        if !self.manifest.subscribe.accepts(event) {
            return;
        }
        while self.events.try_join_next().is_some() {}
        if event.is_snapshot() {
            self.snapshot(event.clone());
            return;
        }
        if self.events.len() >= MAX_EVENTS {
            tracing::warn!(id = %self.manifest.id, "插件事件积压，丢弃新事件");
            return;
        }
        let handler = self.handler.clone();
        let host = self.host();
        let event = event.clone();
        self.events.spawn(async move {
            deliver(&*handler, &host, event).await;
        });
    }

    // 只在有待派发的状态时运行一个串行任务；None 表示当前无需接续旧任务。
    fn snapshot(&mut self, mut event: Event) {
        let mut pending = self.snapshots.lock().unwrap();
        if let Some(queue) = pending.as_mut() {
            queue.push(event);
            return;
        }
        *pending = Some(Snapshots::default());
        let snapshots = self.snapshots.clone();
        let handler = self.handler.clone();
        let host = self.host();
        self.events.spawn(async move {
            loop {
                deliver(&*handler, &host, event).await;
                let mut pending = snapshots.lock().unwrap();
                let Some(next) = pending.as_mut().and_then(Snapshots::pop) else {
                    *pending = None;
                    return;
                };
                event = next;
            }
        });
    }

    pub async fn drain(mut self, mut shutdown: Shutdown) -> Result<(), String> {
        // 先停止投递并排空已受理事件，再关闭监听器，避免在 shutdown 之后才进入旧回调。
        // 为插件自行派生的后台任务及端口释放预留一段独立时间。
        let grace = Duration::from_millis(shutdown.grace_ms);
        let deadline = Instant::now() + grace;
        let reserved = (grace / 2).min(Duration::from_secs(2));
        let drained = timeout_at(deadline - reserved, async {
            while self.events.join_next().await.is_some() {}
        })
        .await
        .is_ok();
        if !drained {
            self.events.abort_all();
        }
        shutdown.grace_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        timeout_at(
            deadline,
            isolated(async {
                if !drained {
                    self.events.shutdown().await;
                }
                self.scope.stop_tasks().await;
                self.handler.on_shutdown(self.host(), shutdown).await;
            }),
        )
        .await
        .map_err(|_| "插件退场超时".to_owned())?
        .map_err(|_| "插件退场异常".to_owned())?;
        // 取消后已成功 join，且 on_shutdown 在总期限内确认完成，可以重新挂载。
        if !drained {
            tracing::warn!(id = %self.manifest.id, "已在退场期限内取消并回收未完成的事件；不自动重放");
        }
        Ok(())
    }
}

pub(super) async fn isolated(future: impl Future<Output = ()>) -> Result<(), String> {
    AssertUnwindSafe(future)
        .catch_unwind()
        .await
        .map_err(|_| "插件回调异常".to_owned())
}

async fn deliver(handler: &dyn PluginHandler, scope: &HostClient, event: Event) {
    if isolated(async { handler.on_event(scope.clone(), event).await })
        .await
        .is_err()
    {
        scope.error("插件事件回调异常，已隔离");
    }
}
