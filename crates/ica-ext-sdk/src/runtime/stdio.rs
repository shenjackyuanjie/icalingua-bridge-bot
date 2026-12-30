//! stdin/stdout 与协议调度；后台读写线程不占用运行时阻塞池。
use super::*;
use crate::{FrameReader, Hello, HostToPlugin, PROTOCOL_VERSION, SharedResult};
use std::{
    io::{Read, Write},
    pin::Pin,
    task::{Context, Poll},
    thread,
};
use tokio::{
    io::{AsyncBufRead, AsyncRead, BufReader, ReadBuf},
    time::sleep,
};

/// 一个 stdio 会话只握手一次。共享端点负责管理和分发，不冒充业务插件。
/// 声明 shared_ids 后，管理命令单独串行，快照按接收顺序派发。
#[async_trait::async_trait]
pub trait Session: Send + Sync + 'static {
    fn shared_ids(&self) -> Vec<String> {
        Vec::new()
    }
    async fn start(&self, _host: HostClient, _ack: HelloAck) {}
    async fn dispatch(&self, host: HostClient, event: Event);
    async fn control(&self, _host: HostClient, _cmd: SharedCommand) {}
    async fn stop(&self, _host: HostClient, _shutdown: Shutdown) {}
}

#[async_trait::async_trait]
impl<H: PluginHandler> Session for H {
    async fn start(&self, host: HostClient, ack: HelloAck) {
        self.on_ready(host, ack).await;
    }
    async fn dispatch(&self, host: HostClient, event: Event) {
        self.on_event(host, event).await;
    }
    async fn stop(&self, host: HostClient, shutdown: Shutdown) {
        self.on_shutdown(host, shutdown).await;
    }
}

pub(super) const OUTBOX_CAPACITY: usize = 64;
/// 运行插件。使用独立标准线程处理阻塞 stdio，退出时不等待宿主先关闭 stdin，
/// 也不把无法取消的系统管道读写挂在 Tokio 运行时的阻塞线程池上。
pub async fn run(manifest: PluginManifest, handler: impl Session) -> Result<(), SdkError> {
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

pub(super) struct CloseClient<'a>(pub(super) &'a HostClient);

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

fn spawn_event(
    callbacks: &mut JoinSet<CallbackResult>,
    handler: &Arc<impl Session>,
    host: &HostClient,
    event: Event,
    result: CallbackResult,
) {
    let (handler, host) = (handler.clone(), host.clone());
    callbacks.spawn(async move {
        handler.dispatch(host, event).await;
        result
    });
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

pub(super) async fn drive(
    mut reader: FrameReader<impl AsyncBufRead + Unpin>,
    host: &HostClient,
    manifest: PluginManifest,
    handler: impl Session,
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
            handler.start(host, ack).await;
            CallbackResult::Ready
        });
    }
    let mut ready = false;
    let mut deferred = Vec::new();
    let mut queued_command = None;
    let mut command_running = false;
    let mut snapshots = Snapshots::default();
    let mut snapshot_running = false;
    let mut warned_overload = false;
    loop {
        if ready
            && !snapshot_running
            && let Some(event) = snapshots.pop()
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
                handler.control(host, command).await;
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
                    Some(HostToPlugin::NewMessage(message)) => Event::NewMessage(message),
                    Some(HostToPlugin::SharedSystem(message)) => Event::SharedSystem(message),
                    Some(HostToPlugin::SharedCommand(command)) => {
                        if queued_command.is_none() {
                            queued_command = Some(command);
                        } else {
                            reject_busy(host, command.req_id);
                        }
                        continue;
                    }
                    Some(HostToPlugin::MessageCandidate(candidate)) => {
                        Event::MessageCandidate(candidate)
                    }
                    Some(HostToPlugin::ConnectionState(state)) => Event::ConnectionState(state),
                    Some(HostToPlugin::RoomsUpdated { rooms }) => Event::RoomsUpdated { rooms },
                    Some(HostToPlugin::JoinRequest(request)) => {
                        Event::JoinRequest(request)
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
                if shared && event.is_snapshot() {
                    snapshots.push(event);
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
    handler: Arc<impl Session>,
    mut callbacks: JoinSet<CallbackResult>,
    shutdown: Shutdown,
) -> Result<(), SdkError> {
    let deadline = sleep(Duration::from_millis(shutdown.grace_ms));
    tokio::pin!(deadline);
    let context = host.clone();
    callbacks.spawn(async move {
        context.stop_tasks().await;
        handler.stop(context, shutdown).await;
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
