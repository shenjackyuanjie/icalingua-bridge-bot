use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    thread,
    time::Duration,
};

use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::{
    io::{AsyncBufRead, AsyncRead, BufReader, ReadBuf},
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::sleep,
};

use crate::{
    ConnectionState, DeleteMessage, FrameReader, GroupMember, Hello, HelloAck, HostStatus,
    HostToPlugin, JoinRequest, LogLevel, MessageCandidate, MessageUpdated, NewMessage,
    PROTOCOL_VERSION, PluginToHost, Response, Room, SdkError, SendMessage, SharedCommand,
    SharedReport, SharedResult, Shutdown, Subscribe, encode_frame,
};

const OUTBOX_CAPACITY: usize = 64;
const MAX_EVENTS: usize = 32;

#[derive(Debug, Clone)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub subscribe: Subscribe,
}

/// 消息及状态回调可以并发。待派发或运行中的业务事件最多 32 个；超量时丢弃新业务事件。
/// 共享管理命令在 on_ready 后单独串行执行，最多另存一条待处理命令。
/// 声明了 shared_ids 的单元另按接收顺序处理连接、房间快照，不等待管理命令。
/// 退场时 on_shutdown 与已开始的回调同时运行；
/// 若插件自行派生后台任务，应在 on_shutdown 中等待它们，才能继续收到动作回执。
#[async_trait::async_trait]
pub trait PluginHandler: Send + Sync + 'static {
    /// 握手时声明共享单元配置的全部子插件 ID（包括已禁用的实例）。
    fn shared_ids(&self) -> Vec<String> {
        Vec::new()
    }

    async fn on_ready(&self, _host: HostClient, _ack: HelloAck) {}

    /// 共享单元在 on_ready 返回后查询启动失败原因。仅返回可公开的简短描述。
    fn startup_error(&self) -> Option<String> {
        None
    }

    async fn on_message(&self, _host: HostClient, _message: NewMessage) {}
    async fn on_shared_command(&self, _host: HostClient, _cmd: SharedCommand) {}
    async fn on_shared_system(&self, _host: HostClient, _message: NewMessage) {}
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
    scope: Option<Arc<Scope>>,
}

struct Scope {
    id: String,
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
        }
    }

    /// 从根客户端为一次挂载创建独立作用域。子客户端再次调用时保留原身份和撤销域。
    /// reload 只负责投递给当前实例的管理器，返回是否受理。
    pub fn scoped(&self, id: String, reload: Option<Arc<dyn Fn() -> bool + Send + Sync>>) -> Self {
        if self.is_scoped() {
            return self.clone();
        }
        Self {
            inner: self.inner.clone(),
            scope: Some(Arc::new(Scope {
                id,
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
    }

    fn check_open(&self, pending: &Pending) -> Result<(), SdkError> {
        if pending.closed
            || self
                .scope
                .as_ref()
                .is_some_and(|scope| *scope.revoked.borrow())
        {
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

    pub async fn send_message(&self, message: SendMessage) -> Result<(), SdkError> {
        self.request(|req_id| PluginToHost::SendMessage { req_id, message })
            .await?;
        Ok(())
    }

    pub async fn get_nt_pic_url(&self, file_id: impl Into<String>) -> Result<String, SdkError> {
        let file_id = file_id.into();
        let response = self
            .request(|req_id| PluginToHost::GetNtPicUrl { req_id, file_id })
            .await?;
        response
            .result
            .as_ref()
            .and_then(|result| result.get("url"))
            .and_then(|url| url.as_str())
            .map(str::to_owned)
            .ok_or(SdkError::InvalidResponse("get_nt_pic_url"))
    }

    pub async fn set_group_ban(
        &self,
        room_id: i64,
        user_id: i64,
        duration: u64,
    ) -> Result<(), SdkError> {
        self.request(|req_id| PluginToHost::SetGroupBan {
            req_id,
            room_id,
            user_id,
            duration,
        })
        .await?;
        Ok(())
    }

    pub async fn send_room_sign_in(&self, room_id: i64) -> Result<(), SdkError> {
        self.request(|req_id| PluginToHost::SendRoomSignIn { req_id, room_id })
            .await?;
        Ok(())
    }

    pub async fn delete_message(
        &self,
        room_id: i64,
        msg_id: impl Into<String>,
    ) -> Result<(), SdkError> {
        let msg_id = msg_id.into();
        self.request(|req_id| PluginToHost::DeleteMessage {
            req_id,
            room_id,
            msg_id,
        })
        .await?;
        Ok(())
    }

    pub async fn send_poke(&self, room_id: i64, user_id: i64) -> Result<(), SdkError> {
        self.request(|req_id| PluginToHost::SendPoke {
            req_id,
            room_id,
            user_id,
        })
        .await?;
        Ok(())
    }

    pub async fn fetch_messages(
        &self,
        room_id: i64,
        options: Option<Value>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::FetchMessages {
                req_id,
                room_id,
                options,
            })
            .await?;
        parse_messages_response(response, "fetch_messages")
    }

    pub async fn search_messages(
        &self,
        room_id: i64,
        keyword: impl Into<String>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.search_messages_with(room_id, keyword, 0, None, None, None)
            .await
    }

    pub async fn search_messages_with(
        &self,
        room_id: i64,
        keyword: impl Into<String>,
        offset: usize,
        sender_id: Option<i64>,
        start_time: Option<i64>,
        end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let keyword = keyword.into();
        let response = self
            .request(|req_id| PluginToHost::SearchMessages {
                req_id,
                room_id,
                keyword,
                offset,
                sender_id,
                start_time,
                end_time,
            })
            .await?;
        parse_messages_response(response, "search_messages")
    }

    pub async fn query_host_status(&self) -> Result<HostStatus, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::QueryHostStatus { req_id })
            .await?;
        parse_object_response(response, "query_host_status")
    }

    pub async fn get_group_members(&self, room_id: i64) -> Result<Vec<GroupMember>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::GetGroupMembers { req_id, room_id })
            .await?;
        parse_array_field(response, "members", "get_group_members")
    }

    pub async fn get_muted_group_members(
        &self,
        room_id: i64,
    ) -> Result<Vec<GroupMember>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::GetMutedGroupMembers { req_id, room_id })
            .await?;
        parse_array_field(response, "members", "get_muted_group_members")
    }

    pub async fn get_friends(&self) -> Result<Vec<Value>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::GetFriends { req_id })
            .await?;
        parse_array_field(response, "friends", "get_friends")
    }

    pub async fn get_groups(&self) -> Result<Vec<Value>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::GetGroups { req_id })
            .await?;
        parse_array_field(response, "groups", "get_groups")
    }

    pub async fn get_system_messages(&self) -> Result<Value, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::GetSystemMessages { req_id })
            .await?;
        response
            .result
            .filter(Value::is_object)
            .ok_or(SdkError::InvalidResponse("get_system_messages"))
    }

    pub async fn get_forward_messages(
        &self,
        res_id: impl Into<String>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.get_forward_messages_with(res_id, None).await
    }

    pub async fn get_forward_messages_with(
        &self,
        res_id: impl Into<String>,
        file_name: Option<String>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let res_id = res_id.into();
        let response = self
            .request(|req_id| PluginToHost::GetForwardMessages {
                req_id,
                res_id,
                file_name,
            })
            .await?;
        parse_messages_response(response, "get_forward_messages")
    }

    pub async fn fetch_messages_by_sender(
        &self,
        room_id: i64,
        sender_id: i64,
        offset: usize,
        snapshot_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::FetchMessagesBySender {
                req_id,
                room_id,
                sender_id,
                offset,
                snapshot_time,
            })
            .await?;
        parse_messages_response(response, "fetch_messages_by_sender")
    }

    pub async fn fetch_messages_around(
        &self,
        room_id: i64,
        msg_id: impl Into<String>,
        before: usize,
        after: usize,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let msg_id = msg_id.into();
        let response = self
            .request(|req_id| PluginToHost::FetchMessagesAround {
                req_id,
                room_id,
                msg_id,
                before,
                after,
            })
            .await?;
        parse_messages_response(response, "fetch_messages_around")
    }

    pub async fn fetch_image_messages(
        &self,
        room_id: i64,
        offset: usize,
        end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::FetchImageMessages {
                req_id,
                room_id,
                offset,
                end_time,
            })
            .await?;
        parse_messages_response(response, "fetch_image_messages")
    }

    pub async fn get_loaded_messages(
        &self,
        room_id: i64,
        limit: usize,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::GetLoadedMessages {
                req_id,
                room_id,
                limit,
            })
            .await?;
        parse_messages_response(response, "get_loaded_messages")
    }

    pub async fn handle_request(
        &self,
        request_type: impl Into<String>,
        flag: impl Into<String>,
        accept: bool,
    ) -> Result<(), SdkError> {
        let request_type = request_type.into();
        let flag = flag.into();
        self.request(|req_id| PluginToHost::HandleRequest {
            req_id,
            request_type,
            flag,
            accept,
        })
        .await?;
        Ok(())
    }

    pub async fn report_read(&self, message_id: impl Into<String>) -> Result<(), SdkError> {
        let message_id = message_id.into();
        self.request(|req_id| PluginToHost::ReportRead { req_id, message_id })
            .await?;
        Ok(())
    }

    pub async fn send_merged_forward(
        &self,
        room_id: i64,
        nodes: Value,
        dm: Option<bool>,
        origin: Option<i64>,
    ) -> Result<(), SdkError> {
        self.request(|req_id| PluginToHost::SendMergedForward {
            req_id,
            room_id,
            nodes,
            dm,
            origin,
        })
        .await?;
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
    }
}

fn parse_messages_response(
    response: Response,
    action: &'static str,
) -> Result<Vec<NewMessage>, SdkError> {
    parse_array_field(response, "messages", action)
}

fn parse_array_field<T: DeserializeOwned>(
    response: Response,
    field: &str,
    action: &'static str,
) -> Result<Vec<T>, SdkError> {
    let value = response
        .result
        .as_ref()
        .and_then(|result| result.get(field))
        .filter(|value| value.is_array())
        .ok_or(SdkError::InvalidResponse(action))?;
    Ok(serde_json::from_value(value.clone())?)
}

fn parse_object_response<T: DeserializeOwned>(
    response: Response,
    action: &'static str,
) -> Result<T, SdkError> {
    let value = response
        .result
        .filter(Value::is_object)
        .ok_or(SdkError::InvalidResponse(action))?;
    Ok(serde_json::from_value(value)?)
}

/// 运行插件。使用独立标准线程处理阻塞 stdio，退出时不等待宿主先关闭 stdin，
/// 也不把无法取消的系统管道读写挂在 Tokio 运行时的阻塞线程池上。
pub async fn run(manifest: PluginManifest, handler: impl PluginHandler) -> Result<(), SdkError> {
    let (input, chunks) = mpsc::channel(2);
    let stdin = StdinChunks {
        chunks,
        current: Vec::new(),
        offset: 0,
    };
    thread::Builder::new()
        .name("ica-plugin-stdin".into())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            loop {
                let mut bytes = [0; 8192];
                let chunk = match stdin.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(n) => Ok(bytes[..n].to_vec()),
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => Err(err),
                };
                let failed = chunk.is_err();
                if input.blocking_send(chunk).is_err() || failed {
                    break;
                }
            }
        })?;

    let (outgoing, mut outbox) = mpsc::channel::<Vec<u8>>(OUTBOX_CAPACITY);
    let (writer_result, writer_done) = oneshot::channel();
    thread::Builder::new()
        .name("ica-plugin-stdout".into())
        .spawn(move || {
            let result = (|| -> std::io::Result<()> {
                let mut stdout = std::io::stdout().lock();
                while let Some(frame) = outbox.blocking_recv() {
                    if writer_result.is_closed() {
                        break;
                    }
                    stdout.write_all(&frame)?;
                    stdout.flush()?;
                }
                Ok(())
            })();
            let _ = writer_result.send(result);
        })?;

    let host = HostClient::new(outgoing);
    let _close = CloseClient(&host);
    tokio::select! {
        result = drive(FrameReader::new(BufReader::new(stdin)), &host, manifest, handler) => result,
        result = writer_done => match result {
            Ok(Err(err)) => Err(err.into()),
            _ => Err(SdkError::Closed),
        },
    }
}

struct CloseClient<'a>(&'a HostClient);

impl Drop for CloseClient<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

struct StdinChunks {
    chunks: mpsc::Receiver<std::io::Result<Vec<u8>>>,
    current: Vec<u8>,
    offset: usize,
}

impl AsyncRead for StdinChunks {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        dest: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if dest.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.offset == self.current.len() {
            match std::task::ready!(self.chunks.poll_recv(cx)) {
                Some(Ok(bytes)) => {
                    self.current = bytes;
                    self.offset = 0;
                }
                Some(Err(err)) => return Poll::Ready(Err(err)),
                None => return Poll::Ready(Ok(())),
            }
        }
        let end = (self.offset + dest.remaining()).min(self.current.len());
        dest.put_slice(&self.current[self.offset..end]);
        self.offset = end;
        Poll::Ready(Ok(()))
    }
}

enum CallbackResult {
    Ready,
    Command,
    Snapshot,
    Event,
}

enum Event {
    Message(Box<NewMessage>),
    SharedSystem(Box<NewMessage>),
    MessageCandidate(Box<MessageCandidate>),
    Connection(ConnectionState),
    Rooms(Vec<Room>),
    JoinRequest(Box<JoinRequest>),
    DeleteMessage(DeleteMessage),
    MessageUpdated(MessageUpdated),
}

fn spawn_event(
    callbacks: &mut JoinSet<CallbackResult>,
    handler: &Arc<impl PluginHandler>,
    host: &HostClient,
    event: Event,
    result: CallbackResult,
) {
    let (handler, host) = (handler.clone(), host.clone());
    callbacks.spawn(async move {
        match event {
            Event::Message(message) => handler.on_message(host, *message).await,
            Event::SharedSystem(message) => handler.on_shared_system(host, *message).await,
            Event::MessageCandidate(candidate) => {
                handler.on_message_candidate(host, *candidate).await
            }
            Event::Connection(state) => handler.on_connection_state(host, state).await,
            Event::Rooms(rooms) => handler.on_rooms_updated(host, rooms).await,
            Event::JoinRequest(request) => handler.on_join_request(host, *request).await,
            Event::DeleteMessage(delete) => handler.on_delete_message(host, delete).await,
            Event::MessageUpdated(update) => handler.on_message_updated(host, update).await,
        }
        result
    });
}

// 未消费的状态最多 32 条。过载时折叠旧状态，保留最新房间及其所属连接、最新连接。
fn queue_snapshot(queue: &mut VecDeque<Event>, event: Event) {
    if queue.len() == MAX_EVENTS {
        let rooms = queue.iter().rposition(|e| matches!(e, Event::Rooms(_)));
        let latest = queue
            .iter()
            .rposition(|e| matches!(e, Event::Connection(_)));
        let owner = rooms.and_then(|end| {
            (0..end)
                .rev()
                .find(|&i| matches!(queue[i], Event::Connection(_)))
        });
        let mut indices = 0..;
        queue.retain(|_| {
            let i = indices.next();
            i == rooms || i == owner || i == latest
        });
    }
    queue.push_back(event);
}

// 读循环不能等出站槽位，否则命令回调等待的动作回执也无法到达。
fn reject_busy(host: &HostClient, req_id: u64) {
    let report = SharedReport {
        entries: Vec::new(),
        result: Some(SharedResult {
            req_id,
            ok: false,
            changed: false,
            error: Some("共享管理命令队列繁忙".into()),
        }),
    };
    if let Ok(frame) = encode_frame(&PluginToHost::SharedReport(report)) {
        let _ = host.inner.outgoing.try_send(frame);
    }
}

async fn drive(
    mut reader: FrameReader<impl AsyncBufRead + Unpin>,
    host: &HostClient,
    manifest: PluginManifest,
    handler: impl PluginHandler,
) -> Result<(), SdkError> {
    let shared_ids = handler.shared_ids();
    let shared = !shared_ids.is_empty();
    let hello = PluginToHost::Hello(Hello {
        protocol_version: PROTOCOL_VERSION,
        shared_ids,
        id: manifest.id,
        name: manifest.name,
        version: manifest.version,
        subscribe: manifest.subscribe,
    });
    host.inner
        .outgoing
        .send(encode_frame(&hello)?)
        .await
        .map_err(|_| SdkError::Closed)?;
    let Some(HostToPlugin::HelloAck(ack)) = reader.read().await? else {
        return Err(SdkError::ExpectedHelloAck);
    };

    let handler = Arc::new(handler);
    let mut callbacks = JoinSet::new();
    {
        let (handler, host) = (handler.clone(), host.clone());
        callbacks.spawn(async move {
            handler.on_ready(host, ack).await;
            CallbackResult::Ready
        });
    }
    let mut ready = false;
    let mut deferred = Vec::new();
    let mut queued_command = None;
    let mut command_running = false;
    let mut snapshots = VecDeque::new();
    let mut snapshot_running = false;
    let mut warned_overload = false;
    loop {
        if ready
            && !snapshot_running
            && let Some(event) = snapshots.pop_front()
        {
            snapshot_running = true;
            spawn_event(
                &mut callbacks,
                &handler,
                host,
                event,
                CallbackResult::Snapshot,
            );
        }
        if ready
            && !command_running
            && let Some(command) = queued_command.take()
        {
            command_running = true;
            let (handler, host) = (handler.clone(), host.clone());
            callbacks.spawn(async move {
                handler.on_shared_command(host, command).await;
                CallbackResult::Command
            });
        }
        tokio::select! {
            biased;
            Some(result) = callbacks.join_next(), if !callbacks.is_empty() => {
                match result.map_err(SdkError::Callback)? {
                    CallbackResult::Ready => {
                        ready = true;
                        for event in deferred.drain(..) {
                            spawn_event(&mut callbacks, &handler, host, event, CallbackResult::Event);
                        }
                    }
                    CallbackResult::Command => command_running = false,
                    CallbackResult::Snapshot => snapshot_running = false,
                    CallbackResult::Event => {}
                }
            }
            message = reader.read::<HostToPlugin>() => {
                let event = match message? {
                    Some(HostToPlugin::NewMessage(message)) => Event::Message(Box::new(message)),
                    Some(HostToPlugin::SharedSystem(message)) => Event::SharedSystem(Box::new(message)),
                    Some(HostToPlugin::SharedCommand(command)) => {
                        if queued_command.is_none() {
                            queued_command = Some(command);
                        } else {
                            reject_busy(host, command.req_id);
                        }
                        continue;
                    }
                    Some(HostToPlugin::MessageCandidate(candidate)) => {
                        Event::MessageCandidate(Box::new(candidate))
                    }
                    Some(HostToPlugin::ConnectionState(state)) => Event::Connection(state),
                    Some(HostToPlugin::RoomsUpdated { rooms }) => Event::Rooms(rooms),
                    Some(HostToPlugin::JoinRequest(request)) => {
                        Event::JoinRequest(Box::new(request))
                    }
                    Some(HostToPlugin::DeleteMessage(delete)) => Event::DeleteMessage(delete),
                    Some(HostToPlugin::MessageUpdated(update)) => Event::MessageUpdated(update),
                    Some(HostToPlugin::Response(response)) => {
                        host.respond(response);
                        continue;
                    }
                    Some(HostToPlugin::Shutdown(shutdown)) => {
                        drop(deferred);
                        return drain(&mut reader, host, handler, callbacks, shutdown).await;
                    }
                    Some(HostToPlugin::HelloAck(_)) => continue,
                    None => return Err(SdkError::Closed),
                };
                if shared && matches!(event, Event::Connection(_) | Event::Rooms(_)) {
                    queue_snapshot(&mut snapshots, event);
                    continue;
                }
                let occupied = if ready {
                    callbacks.len() - usize::from(command_running) - usize::from(snapshot_running)
                } else {
                    deferred.len()
                };
                if occupied >= MAX_EVENTS {
                    if !warned_overload {
                        warned_overload = true;
                        let _ = writeln!(std::io::stderr(), "ica-ext-sdk：业务事件积压达到 {MAX_EVENTS}，丢弃新事件；动作回执和停机指令仍会处理");
                    }
                } else if ready {
                    spawn_event(&mut callbacks, &handler, host, event, CallbackResult::Event);
                } else {
                    deferred.push(event);
                }
            }
        }
    }
}

async fn drain(
    reader: &mut FrameReader<impl AsyncBufRead + Unpin>,
    host: &HostClient,
    handler: Arc<impl PluginHandler>,
    mut callbacks: JoinSet<CallbackResult>,
    shutdown: Shutdown,
) -> Result<(), SdkError> {
    let deadline = sleep(Duration::from_millis(shutdown.grace_ms));
    tokio::pin!(deadline);
    let context = host.clone();
    callbacks.spawn(async move {
        handler.on_shutdown(context, shutdown).await;
        CallbackResult::Event
    });
    let mut input_open = true;
    while !callbacks.is_empty() {
        tokio::select! {
            biased;
            _ = &mut deadline => break,
            Some(result) = callbacks.join_next() => { result.map_err(SdkError::Callback)?; }
            message = reader.read::<HostToPlugin>(), if input_open => match message? {
                Some(HostToPlugin::Response(response)) => host.respond(response),
                Some(_) => {},
                None => {
                    host.close();
                    input_open = false;
                }
            }
        }
    }
    // JoinSet 的 Drop 会取消尚未结束的回调。
    Ok(())
}

#[cfg(test)]
mod tests;
