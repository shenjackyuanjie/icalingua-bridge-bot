//! 插件接口与每代独立的客户端。
use crate::{
    ConnectionState, DeleteMessage, HostSnapshot, JoinRequest, LogLevel, MessageCandidate,
    MessageUpdated, NewMessage, Room, SdkError, Shutdown, Subscribe,
};
pub use actions::HostServices;
use std::{sync::Arc, time::Duration};
use tokio::sync::{Semaphore, watch};
mod actions;
mod event;
mod services;

mod tasks;
pub use event::{Event, MAX_EVENTS, Snapshots};
pub use services::Services;

const GLOBAL_ACTION_PERMITS: usize = 64;
const UNIT_ACTION_PERMITS: usize = 16;

#[derive(Debug, Clone)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub subscribe: Subscribe,
}

/// 消息及状态回调可以并发。待派发或运行中的业务事件最多 32 个；超量时丢弃新业务事件。
/// 退场时 on_shutdown 与已开始的回调同时运行；
/// 若插件自行派生后台任务，应在 on_shutdown 中等待它们，才能继续收到动作回执。
#[async_trait::async_trait]
pub trait PluginHandler: Send + Sync + 'static {
    async fn on_ready(&self, _host: HostClient, _snapshot: HostSnapshot) {}

    /// 运行时在 on_ready 成功后调用，注册失败则不发布候选。
    fn register_services(&self, _services: &mut Services) -> Result<(), &'static str> {
        Ok(())
    }

    /// 运行时在 on_ready 返回后查询启动失败原因。仅返回可公开的简短描述。
    fn startup_error(&self) -> Option<String> {
        None
    }

    /// 业务事件的统一入口。可整体接管，也可按类型实现回调。
    async fn on_event(&self, host: HostClient, event: Event) {
        match event {
            Event::NewMessage(msg) => self.on_message(host, msg).await,
            Event::SystemMessage(msg) => self.on_system_message(host, msg).await,
            Event::MessageCandidate(msg) => self.on_message_candidate(host, msg).await,
            Event::ConnectionState(state) => self.on_connection_state(host, state).await,
            Event::RoomsUpdated { rooms } => self.on_rooms_updated(host, rooms).await,
            Event::JoinRequest(req) => self.on_join_request(host, req).await,
            Event::DeleteMessage(delete) => self.on_delete_message(host, delete).await,
            Event::MessageUpdated(update) => self.on_message_updated(host, update).await,
        }
    }

    async fn on_message(&self, _host: HostClient, _message: NewMessage) {}
    async fn on_system_message(&self, _host: HostClient, _message: NewMessage) {}
    async fn on_message_candidate(&self, _host: HostClient, _candidate: MessageCandidate) {}
    async fn on_connection_state(&self, _host: HostClient, _state: ConnectionState) {}
    async fn on_rooms_updated(&self, _host: HostClient, _rooms: Vec<Room>) {}
    async fn on_join_request(&self, _host: HostClient, _request: JoinRequest) {}
    async fn on_delete_message(&self, _host: HostClient, _delete: DeleteMessage) {}
    async fn on_message_updated(&self, _host: HostClient, _update: MessageUpdated) {}
    async fn on_shutdown(&self, _host: HostClient, _shutdown: Shutdown) {}
}

/// 调用在当前任务中执行，撤销或超时后丢弃 Future，已经发出的请求不自动重试。
#[derive(Clone)]
pub struct HostClient {
    inner: Arc<ClientInner>,
    tasks: Arc<tasks::Tasks>,
    scope: Option<Arc<Scope>>,
}

struct Scope {
    id: String,
    lookup: Option<services::Lookup>,
    reload: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    // 单插件独立并发配额，避免某个慢插件占满配额导致其他插件饿死。
    permits: Semaphore,
    // 每次挂载使用独立通道，同 ID 的新旧实例互不影响。
    revoked: watch::Sender<bool>,
}

impl Scope {
    async fn cancelled(&self) {
        // 即使在检查有效性与订阅之间撤销，也会立即观察到 true。
        let mut revoked = self.revoked.subscribe();
        let _ = revoked.wait_for(|closed| *closed).await;
    }
}

struct ClientInner {
    host: Arc<dyn HostServices>,
    permits: Semaphore,
}

impl HostClient {
    pub fn new(host: Arc<dyn HostServices>) -> Self {
        Self {
            inner: Arc::new(ClientInner {
                host,
                permits: Semaphore::new(GLOBAL_ACTION_PERMITS),
            }),
            tasks: Default::default(),
            scope: None,
        }
    }

    /// 从根客户端为一次挂载创建独立作用域。子客户端再次调用时保留原身份和撤销域。
    /// reload 只负责投递给当前实例的管理器，返回是否受理。
    pub fn scoped(&self, id: String, reload: Option<Arc<dyn Fn() -> bool + Send + Sync>>) -> Self {
        if self.is_scoped() {
            return self.clone();
        }
        self.new_scope(id, reload, None)
    }

    fn new_scope(
        &self,
        id: String,
        reload: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
        lookup: Option<services::Lookup>,
    ) -> Self {
        Self {
            inner: self.inner.clone(),
            tasks: Default::default(),
            scope: Some(Arc::new(Scope {
                id,
                lookup,
                reload,
                permits: Semaphore::new(UNIT_ACTION_PERMITS),
                revoked: watch::Sender::new(false),
            })),
        }
    }

    pub fn is_scoped(&self) -> bool {
        self.scope.is_some()
    }

    /// 作用域撤销后，旧克隆不再提供或发现服务。
    pub fn is_revoked(&self) -> bool {
        self.scope
            .as_ref()
            .is_some_and(|scope| *scope.revoked.borrow())
    }

    /// 子客户端是否获准请求自身重载。
    pub fn scoped_reload_allowed(&self) -> bool {
        self.scope
            .as_ref()
            .is_some_and(|scope| scope.reload.is_some())
            && !self.is_revoked()
    }

    /// 永久关闭本次挂载及其所有克隆，唤醒排队和等待回执的动作。
    /// 不撤回已经提交的动作；对根客户端无效。
    pub fn revoke(&self) {
        let Some(scope) = &self.scope else { return };
        scope.revoked.send_replace(true);
        drop(self.tasks.take());
    }

    fn check_open(&self) -> Result<(), SdkError> {
        if self.is_revoked() {
            Err(SdkError::Closed)
        } else {
            Ok(())
        }
    }

    async fn call<T>(
        &self,
        action: impl Future<Output = Result<T, String>>,
    ) -> Result<T, SdkError> {
        let execute = async {
            let _unit_permit = if let Some(scope) = &self.scope {
                Some(
                    tokio::time::timeout(Duration::from_secs(30), scope.permits.acquire())
                        .await
                        .map_err(|_| SdkError::Closed)?
                        .map_err(|_| SdkError::Closed)?,
                )
            } else {
                None
            };
            let _global_permit =
                tokio::time::timeout(Duration::from_secs(30), self.inner.permits.acquire())
                    .await
                    .map_err(|_| SdkError::Closed)?
                    .map_err(|_| SdkError::Closed)?;
            self.check_open()?;
            tokio::time::timeout(Duration::from_secs(180), action)
                .await
                .map_err(|_| SdkError::Closed)?
                .map_err(SdkError::Rejected)
        };
        if let Some(scope) = &self.scope {
            tokio::select! {
                biased;
                _ = scope.cancelled() => Err(SdkError::Closed),
                result = execute => result,
            }
        } else {
            execute.await
        }
    }

    /// 本地只读查询不占用网络动作并发配额，也不受慢请求排队阻塞。
    async fn call_local<T>(
        &self,
        action: impl Future<Output = Result<T, String>>,
    ) -> Result<T, SdkError> {
        let execute = async {
            self.check_open()?;
            tokio::time::timeout(Duration::from_secs(5), action)
                .await
                .map_err(|_| SdkError::Closed)?
                .map_err(SdkError::Rejected)
        };
        if let Some(scope) = &self.scope {
            tokio::select! {
                biased;
                _ = scope.cancelled() => Err(SdkError::Closed),
                result = execute => result,
            }
        } else {
            execute.await
        }
    }

    pub async fn request_reload(&self, reason: Option<String>) -> Result<(), SdkError> {
        self.check_open()?;
        let reload = self
            .scope
            .as_ref()
            .and_then(|s| s.reload.as_ref())
            .ok_or_else(|| SdkError::Rejected("该插件不允许自行重载".into()))?;
        if let Some(reason) = reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            self.info(format!("请求热重载：{reason}"));
        }
        if reload() {
            Ok(())
        } else {
            Err(SdkError::Rejected("未受理插件重载".into()))
        }
    }

    pub fn try_log(&self, level: LogLevel, message: impl Into<String>) -> bool {
        if self.is_revoked() {
            return false;
        }
        self.inner.host.log(
            self.scope.as_ref().map_or("host", |s| s.id.as_str()),
            level,
            message.into(),
        );
        true
    }
    pub fn debug(&self, message: impl Into<String>) {
        let _ = self.try_log(LogLevel::Debug, message);
    }
    pub fn info(&self, message: impl Into<String>) {
        let _ = self.try_log(LogLevel::Info, message);
    }
    pub fn warn(&self, message: impl Into<String>) {
        let _ = self.try_log(LogLevel::Warn, message);
    }
    pub fn error(&self, message: impl Into<String>) {
        let _ = self.try_log(LogLevel::Error, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostStatus;
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Pending(Notify);
    #[crate::async_trait]
    impl HostServices for Pending {
        async fn query_host_status(&self) -> Result<HostStatus, String> {
            self.0.notify_one();
            std::future::pending().await
        }
        async fn send_room_sign_in(&self, _room_id: i64) -> Result<(), String> {
            self.0.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn retiring_a_generation_cancels_its_calls_and_background_tasks() {
        let services = Arc::new(Pending::default());
        let host = HostClient::new(services.clone()).scoped("demo".into(), None);
        let (guard, stopped) = tokio::sync::oneshot::channel::<()>();
        host.spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await
        })
        .unwrap();
        let caller = host.clone();
        let call = tokio::spawn(async move { caller.query_host_status().await });
        services.0.notified().await;
        host.revoke();
        tokio::time::timeout(Duration::from_secs(2), async {
            assert!(matches!(call.await.unwrap(), Err(SdkError::Closed)));
            assert!(stopped.await.is_err());
            assert!(matches!(host.spawn(async {}), Err(SdkError::Closed)));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unit_action_permits_isolate_slow_plugins_and_local_queries() {
        struct Mixed {
            status_ready: Notify,
        }
        #[crate::async_trait]
        impl HostServices for Mixed {
            async fn send_room_sign_in(&self, _room_id: i64) -> Result<(), String> {
                self.status_ready.notify_one();
                std::future::pending().await
            }
            async fn query_host_status(&self) -> Result<HostStatus, String> {
                Ok(HostStatus::default())
            }
            async fn send_poke(&self, _room_id: i64, _user_id: i64) -> Result<(), String> {
                Ok(())
            }
        }
        let services = Arc::new(Mixed {
            status_ready: Notify::new(),
        });
        let root = HostClient::new(services.clone());
        let slow = root.scoped("slow".into(), None);
        let fast = root.scoped("fast".into(), None);
        let mut holders = Vec::new();
        for _ in 0..UNIT_ACTION_PERMITS {
            let c = slow.clone();
            holders.push(tokio::spawn(async move { c.send_room_sign_in(-1).await }));
            services.status_ready.notified().await;
        }
        // slow 占满自身 16 个配额后，既不影响自身本地只读查询，也不阻塞 fast 插件动作。
        assert!(slow.query_host_status().await.is_ok());
        assert!(fast.send_poke(-1, 1).await.is_ok());
        slow.revoke();
        for handle in holders {
            let _ = handle.await;
        }
    }
}
