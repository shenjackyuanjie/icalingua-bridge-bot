//! 插件接口、每代客户端与回执所有权。
use crate::{
    ConnectionState, DeleteMessage, GroupMember, HelloAck, HostStatus, JoinRequest, LogLevel,
    MessageCandidate, MessageUpdated, NewMessage, PluginToHost, Response, Room, SdkError,
    SendMessage, SharedCommand, SharedReport, Shutdown, Subscribe, encode_frame,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
};

mod actions;
mod event;
mod services;
mod stdio;
mod tasks;
pub use event::{Event, MAX_EVENTS, Snapshots};
pub use services::Services;
pub use stdio::{Session, run};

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
    async fn on_ready(&self, _host: HostClient, _ack: HelloAck) {}

    /// 共享宿主在 on_ready 成功后调用，注册失败则不发布候选。独立进程无跨插件目录。
    fn register_services(&self, _services: &mut Services) -> Result<(), &'static str> {
        Ok(())
    }

    /// 共享单元在 on_ready 返回后查询启动失败原因。仅返回可公开的简短描述。
    fn startup_error(&self) -> Option<String> {
        None
    }

    /// 业务事件的统一入口。可整体接管，也可按类型实现回调。
    async fn on_event(&self, host: HostClient, event: Event) {
        match event {
            Event::NewMessage(msg) | Event::SharedSystem(msg) => self.on_message(host, msg).await,
            Event::MessageCandidate(msg) => self.on_message_candidate(host, msg).await,
            Event::ConnectionState(state) => self.on_connection_state(host, state).await,
            Event::RoomsUpdated { rooms } => self.on_rooms_updated(host, rooms).await,
            Event::JoinRequest(req) => self.on_join_request(host, req).await,
            Event::DeleteMessage(delete) => self.on_delete_message(host, delete).await,
            Event::MessageUpdated(update) => self.on_message_updated(host, update).await,
        }
    }

    async fn on_message(&self, _host: HostClient, _message: NewMessage) {}
    async fn on_message_candidate(&self, _host: HostClient, _candidate: MessageCandidate) {}
    async fn on_connection_state(&self, _host: HostClient, _state: ConnectionState) {}
    async fn on_rooms_updated(&self, _host: HostClient, _rooms: Vec<Room>) {}
    async fn on_join_request(&self, _host: HostClient, _request: JoinRequest) {}
    async fn on_delete_message(&self, _host: HostClient, _delete: DeleteMessage) {}
    async fn on_message_updated(&self, _host: HostClient, _update: MessageUpdated) {}
    async fn on_shutdown(&self, _host: HostClient, _shutdown: Shutdown) {}
}

/// 可跨回调共享的动作客户端。根客户端不自动超时；子客户端最多等待 30 秒入队、
/// 入队后最多等待 180 秒取得回执。超时返回 `SdkError::Closed`，已提交的动作结果未知。
/// 取消等待不撤销宿主动作，SDK 不自动重发。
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
    queue_timeout: Duration,
    response_timeout: Duration,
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

struct Waiter {
    scope: Option<watch::Sender<bool>>,
    tx: oneshot::Sender<Response>,
}

#[derive(Default)]
struct Pending {
    closed: bool,
    last_id: u64,
    requests: HashMap<u64, Waiter>,
}

struct ClientInner {
    outgoing: mpsc::Sender<Vec<u8>>,
    pending: Mutex<Pending>,
}

/// 取消动作 future 时清理本地等待者，不会撤回已写出的动作。
struct RequestGuard<'a> {
    id: u64,
    pending: &'a Mutex<Pending>,
}

impl Drop for RequestGuard<'_> {
    fn drop(&mut self) {
        self.pending.lock().unwrap().requests.remove(&self.id);
    }
}

impl HostClient {
    /// 仅供离线测试截取出站帧；不连接宿主，不产生动作回执。
    #[doc(hidden)]
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<Vec<u8>>) {
        let (outgoing, receiver) = mpsc::channel(capacity);
        (Self::new(outgoing), receiver)
    }

    fn new(outgoing: mpsc::Sender<Vec<u8>>) -> Self {
        Self {
            inner: Arc::new(ClientInner {
                outgoing,
                pending: Mutex::new(Pending::default()),
            }),
            scope: None,
            tasks: Default::default(),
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
                queue_timeout: Duration::from_secs(30),
                // 宿主常规查询 15 秒、发送 30 秒；为长查询和回执传输单独留足余量。
                response_timeout: Duration::from_secs(180),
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

    /// 子客户端是否获准请求自身重载。根客户端仍按原宿主协议处理。
    pub fn scoped_reload_allowed(&self) -> bool {
        self.scope
            .as_ref()
            .is_some_and(|scope| scope.reload.is_some())
            && self.check_open(&self.inner.pending.lock().unwrap()).is_ok()
    }

    /// 永久关闭本次挂载及其所有克隆，唤醒排队和等待回执的动作。
    /// 不撤回已经提交的动作；对根客户端无效。
    pub fn revoke(&self) {
        let Some(scope) = &self.scope else { return };
        let mut pending = self.inner.pending.lock().unwrap();
        if !scope.revoked.send_replace(true) {
            pending.requests.retain(|_, waiter| {
                !waiter
                    .scope
                    .as_ref()
                    .is_some_and(|owner| owner.same_channel(&scope.revoked))
            });
        }
        drop(pending);
        drop(self.tasks.take());
    }

    fn check_open(&self, pending: &Pending) -> Result<(), SdkError> {
        if pending.closed || self.is_revoked() {
            Err(SdkError::Closed)
        } else {
            Ok(())
        }
    }

    /// 由共享单元的根客户端单向提交完整状态及可选的命令结果，不等待回执。
    pub async fn shared_report(&self, report: SharedReport) -> Result<(), SdkError> {
        self.check_open(&self.inner.pending.lock().unwrap())?;
        if self.is_scoped() {
            return Err(SdkError::Rejected("子插件不能提交共享单元状态".into()));
        }
        let slot = self
            .inner
            .outgoing
            .reserve()
            .await
            .map_err(|_| SdkError::Closed)?;
        let frame = encode_frame(&PluginToHost::SharedReport(report))?;
        let pending = self.inner.pending.lock().unwrap();
        self.check_open(&pending)?;
        slot.send(frame);
        Ok(())
    }

    /// 成功表示宿主已受理热切，不代表新代插件已经就绪。
    pub async fn request_reload(&self, reason: Option<String>) -> Result<(), SdkError> {
        if let Some(scope) = &self.scope {
            self.check_open(&self.inner.pending.lock().unwrap())?;
            let Some(reload) = scope.reload.clone() else {
                return Err(SdkError::Rejected("该子插件不允许自行重载".into()));
            };
            // 不持有动作锁执行用户代码，也不在协议读取任务上运行同步回调。
            let client = self.clone();
            let task = tokio::task::spawn_blocking(move || {
                client.check_open(&client.inner.pending.lock().unwrap())?;
                Ok::<_, SdkError>(reload())
            });
            let accepted = tokio::select! {
                biased;
                result = task => result.map_err(SdkError::Callback)??,
                _ = scope.cancelled() => return Err(SdkError::Closed),
            };
            return if accepted {
                Ok(())
            } else {
                Err(SdkError::Rejected("共享单元未受理子插件重载".into()))
            };
        }
        self.request(|req_id| PluginToHost::RequestReload { req_id, reason })
            .await?;
        Ok(())
    }

    /// 向宿主发送结构化日志；队列满或通道关闭时静默放弃，不阻塞业务或等待回执。
    pub fn try_log(&self, level: LogLevel, message: impl Into<String>) -> bool {
        let message = message.into();
        if message.is_empty() {
            return false;
        }
        let message = match &self.scope {
            Some(scope) => format!("[{}] {message}", scope.id),
            None => message,
        };
        let Ok(frame) = encode_frame(&PluginToHost::Log { level, message }) else {
            return false;
        };
        let pending = self.inner.pending.lock().unwrap();
        self.check_open(&pending).is_ok() && self.inner.outgoing.try_send(frame).is_ok()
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

    async fn request(&self, build: impl FnOnce(u64) -> PluginToHost) -> Result<Response, SdkError> {
        let id = {
            let mut pending = self.inner.pending.lock().unwrap();
            self.check_open(&pending)?;
            pending.last_id = pending
                .last_id
                .checked_add(1)
                .ok_or(SdkError::RequestIdsExhausted)?;
            pending.last_id
        };
        // 在编码前取得有界出站队列的槽位，避免无界积压编码后的大帧。
        let reserve = self.inner.outgoing.reserve();
        let slot = if let Some(scope) = &self.scope {
            tokio::select! {
                _ = scope.cancelled() => return Err(SdkError::Closed),
                slot = tokio::time::timeout(scope.queue_timeout, reserve) => slot.map_err(|_| SdkError::Closed)?,
            }
        } else {
            reserve.await
        }
        .map_err(|_| SdkError::Closed)?;
        let frame = encode_frame(&build(id))?;
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.inner.pending.lock().unwrap();
            self.check_open(&pending)?;
            let scope = self.scope.as_ref().map(|scope| scope.revoked.clone());
            pending.requests.insert(id, Waiter { scope, tx });
            slot.send(frame);
        }
        let _guard = RequestGuard {
            id,
            pending: &self.inner.pending,
        };
        let response = if let Some(scope) = &self.scope {
            tokio::time::timeout(scope.response_timeout, rx)
                .await
                .map_err(|_| {
                    // RequestGuard 会移除等待者，迟到的回执不能交给其他动作。
                    self.warn(format!(
                        "动作 {id} 等待回执超时，执行结果未知，请勿自动重发"
                    ));
                    SdkError::Closed
                })?
        } else {
            rx.await
        }
        .map_err(|_| SdkError::Closed)?;
        if response.ok {
            Ok(response)
        } else {
            Err(SdkError::Rejected(
                response.error.unwrap_or_else(|| "宿主未提供原因".into()),
            ))
        }
    }

    fn respond(&self, response: Response) {
        let waiter = self
            .inner
            .pending
            .lock()
            .unwrap()
            .requests
            .remove(&response.req_id);
        if let Some(waiter) = waiter {
            let _ = waiter.tx.send(response);
        }
    }

    fn close(&self) {
        let mut pending = self.inner.pending.lock().unwrap();
        pending.closed = true;
        pending.requests.clear();
        drop(pending);
        drop(self.tasks.take());
    }
}

#[cfg(test)]
mod tests;
