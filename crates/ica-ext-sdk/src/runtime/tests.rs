use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf, duplex, split},
    task::JoinHandle,
    time::timeout,
};

use super::*;
use crate::{SharedAction, SharedEntry, ShutdownReason, write_frame};

struct Harness {
    stdin: WriteHalf<DuplexStream>,
    stdout: FrameReader<BufReader<ReadHalf<DuplexStream>>>,
    task: JoinHandle<Result<(), SdkError>>,
}

impl Harness {
    fn start(handler: impl PluginHandler) -> Self {
        let (plugin, host_io) = duplex(8192);
        let (input, mut output) = split(plugin);
        let (reader, stdin) = split(host_io);
        let (outgoing, mut queue) = mpsc::channel::<Vec<u8>>(OUTBOX_CAPACITY);
        let host = HostClient::new(outgoing);
        let manifest = PluginManifest {
            id: "fixture".into(),
            name: "测试插件".into(),
            version: "0.1.0".into(),
            subscribe: Subscribe {
                commands: vec!["/test".into()],
                ..Subscribe::default()
            },
        };
        let task = tokio::spawn(async move {
            let _close = CloseClient(&host);
            let write = async {
                while let Some(frame) = queue.recv().await {
                    output.write_all(&frame).await?;
                    output.flush().await?;
                }
                Err(SdkError::Closed)
            };
            tokio::select! {
                result = drive(FrameReader::new(BufReader::new(input)), &host, manifest, handler) => result,
                result = write => result,
            }
        });
        Self {
            stdin,
            stdout: FrameReader::new(BufReader::new(reader)),
            task,
        }
    }

    /// 用原始宿主 JSON 验证扁平 v1 布局及未知字段兼容，而非同一个 serde 模型回环。
    async fn send(&mut self, frame: Value) {
        timeout(Duration::from_secs(2), write_frame(&mut self.stdin, &frame))
            .await
            .unwrap()
            .unwrap();
    }

    async fn recv(&mut self) -> Value {
        timeout(Duration::from_secs(2), self.stdout.read())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    async fn handshake(&mut self) {
        self.handshake_with_ids(&[]).await;
    }

    async fn handshake_with_ids(&mut self, expected: &[&str]) {
        let hello = self.recv().await;
        assert_eq!(hello["type"], "hello");
        if expected.is_empty() {
            assert!(hello.get("shared_ids").is_none());
        } else {
            assert_eq!(hello["shared_ids"], json!(expected));
        }
        assert_eq!(hello["protocol_version"], 1);
        assert_eq!(hello["id"], "fixture");
        assert_eq!(hello["subscribe"]["commands"], json!(["/test"]));
        self.send(json!({
            "type": "hello_ack", "client_id": "fixture-host", "admin_list": [1],
            "self_id": 11, "connection": {"ready": true, "online": true, "account": 11},
            "rooms": [{"room_id": -1, "room_name": "测试群", "future_room_field": true}],
            "future_ack_field": 1
        }))
        .await;
    }

    async fn message(&mut self, id: &str) {
        self.message_frame("new_message", id).await;
    }

    async fn message_frame(&mut self, kind: &str, id: &str) {
        self.send(json!({
            "type": kind, "room_id": -1, "msg_id": id, "sender_id": 1,
            "sender_name": "测试用户", "role": "admin", "content": "/test",
            "time_ms": 10, "is_from_self": false, "is_admin": true, "is_reply": false,
            "files": [], "future_message_field": "ignored"
        }))
        .await;
    }

    async fn reply(&mut self, request: &Value, result: Value) {
        self.send(
            json!({"type": "response", "req_id": request["req_id"], "ok": true, "result": result}),
        )
        .await;
    }

    async fn finish(mut self) {
        timeout(Duration::from_secs(2), &mut self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // 等待插件主动退出；测试在整个 drain 内保留宿主 stdin 写端。
        assert!(self.stdout.read::<Value>().await.unwrap().is_none());
    }
}

async fn echo(host: &HostClient, to: Option<String>, text: String) {
    host.send_message(SendMessage {
        room_id: -1,
        reply_to: to,
        text: Some(text),
        images: vec![],
    })
    .await
    .unwrap();
}

struct SharedHandler;

#[async_trait::async_trait]
impl PluginHandler for SharedHandler {
    fn shared_ids(&self) -> Vec<String> {
        vec!["a".into()]
    }

    async fn on_shared_command(&self, host: HostClient, cmd: SharedCommand) {
        let enabled = cmd.action == SharedAction::Enable;
        // 命令的完成依赖宿主回执，不能在读取循环内等待。
        host.report_read(cmd.id.clone()).await.unwrap();
        host.shared_report(SharedReport {
            entries: vec![SharedEntry {
                id: cmd.id,
                name: "测试插件".into(),
                enabled,
                state: if enabled { "running" } else { "disabled" }.into(),
            }],
            result: Some(SharedResult {
                req_id: cmd.req_id,
                ok: true,
                changed: true,
                error: None,
            }),
        })
        .await
        .unwrap();
    }

    async fn on_shared_system(&self, host: HostClient, message: NewMessage) {
        echo(&host, Some(message.msg_id), "system".into()).await;
    }

    async fn on_connection_state(&self, host: HostClient, state: ConnectionState) {
        host.report_read(if state.online { "online" } else { "offline" })
            .await
            .unwrap();
    }

    async fn on_rooms_updated(&self, host: HostClient, rooms: Vec<Room>) {
        host.report_read(rooms[0].room_name.clone()).await.unwrap();
    }
}

#[tokio::test]
async fn shared_commands_are_ordered_without_blocking_responses_or_system_events() {
    let mut io = Harness::start(SharedHandler);
    io.handshake_with_ids(&["a"]).await;
    io.send(json!({"type":"shared_command", "id":"a", "action":"enable", "req_id":71}))
        .await;
    let first = io.recv().await;
    assert_eq!(first["message_id"], "a");
    io.send(json!({"type":"shared_command", "id":"a", "action":"disable", "req_id":72}))
        .await;
    // 正在执行和排队的命令各一条。第三条不能阻塞回执或在超时后误执行。
    io.send(json!({"type":"shared_command", "id":"a", "action":"reload", "req_id":73}))
        .await;
    let busy = io.recv().await;
    assert_eq!(busy["type"], "shared_report");
    assert_eq!(busy["result"]["req_id"], 73);
    assert_eq!(busy["result"]["ok"], false);
    assert_eq!(busy["result"]["changed"], false);
    io.message_frame("shared_system", "sys").await;
    let system = io.recv().await;
    assert_eq!(system["reply_to"], "sys");
    io.reply(&system, Value::Null).await;
    io.reply(&first, Value::Null).await;
    let report = io.recv().await;
    assert_eq!(report["type"], "shared_report");
    assert_eq!(report["result"]["req_id"], 71);
    assert_eq!(report["entries"][0]["enabled"], true);
    let second = io.recv().await;
    io.reply(&second, Value::Null).await;
    let report = io.recv().await;
    assert_eq!(report["result"]["req_id"], 72);
    assert_eq!(report["entries"][0]["enabled"], false);
    io.send(json!({"type":"shutdown", "reason":"host_exit", "grace_ms":1000}))
        .await;
    io.finish().await;
}

#[tokio::test]
async fn shared_snapshots_stay_ordered_while_management_is_waiting() {
    let mut io = Harness::start(SharedHandler);
    io.handshake_with_ids(&["a"]).await;
    io.send(json!({"type":"shared_command", "id":"a", "action":"reload", "req_id":1}))
        .await;
    let reload = io.recv().await;
    let connection = |online| {
        json!({
            "type":"connection_state", "ready":true, "online":online, "account":11, "generation":5
        })
    };
    io.send(connection(false)).await;
    let offline = io.recv().await;
    assert_eq!(offline["message_id"], "offline");
    io.send(json!({"type":"rooms_updated", "rooms":[{"room_id":-1,"room_name":"rooms"}]}))
        .await;
    io.send(connection(true)).await;
    // 业务帧作为读循环屏障。快照回调在等回执时，后续快照不能抢先运行。
    io.message_frame("shared_system", "barrier").await;
    let barrier = io.recv().await;
    assert_eq!(barrier["reply_to"], "barrier");
    io.reply(&barrier, Value::Null).await;
    io.reply(&offline, Value::Null).await;
    let rooms = io.recv().await;
    assert_eq!(rooms["message_id"], "rooms");
    io.reply(&rooms, Value::Null).await;
    let online = io.recv().await;
    assert_eq!(online["message_id"], "online");
    io.reply(&online, Value::Null).await;
    io.reply(&reload, Value::Null).await;
    assert_eq!(io.recv().await["result"]["req_id"], 1);
    io.send(json!({"type":"shutdown", "reason":"host_exit", "grace_ms":1000}))
        .await;
    io.finish().await;
}

#[tokio::test]
async fn revoke_stops_clones_and_queued_requests_without_affecting_replacement() {
    async fn start(mut request: Pin<&mut impl Future>) {
        std::future::poll_fn(|cx| {
            assert!(request.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    let (root, mut outbox) = HostClient::channel(1);
    let old = root.scoped("a".into(), None);
    let new = root.scoped("a".into(), None);
    let clone = old.clone();
    let mut waiting = std::pin::pin!(clone.report_read("sent"));
    let mut replacement = std::pin::pin!(new.report_read("new"));
    let mut queued = std::pin::pin!(old.report_read("queued"));
    // 先送出旧代动作，再用新代动作占满唯一槽位。
    start(waiting.as_mut()).await;
    let sent: Value = serde_json::from_slice(&outbox.try_recv().unwrap()).unwrap();
    start(replacement.as_mut()).await;
    start(queued.as_mut()).await;
    old.revoke();
    timeout(Duration::from_secs(1), async {
        assert!(matches!(waiting.await, Err(SdkError::Closed)));
        assert!(matches!(queued.await, Err(SdkError::Closed)));
        assert!(matches!(
            clone.report_read("again").await,
            Err(SdkError::Closed)
        ));
    })
    .await
    .unwrap();
    let current: Value = serde_json::from_slice(&outbox.try_recv().unwrap()).unwrap();
    assert_ne!(sent["req_id"], current["req_id"]);
    for frame in [sent, current] {
        root.respond(Response {
            req_id: frame["req_id"].as_u64().unwrap(),
            ok: true,
            result: None,
            error: None,
        });
    }
    replacement.await.unwrap();
    assert!(
        !clone
            .scoped("escape".into(), None)
            .try_log(LogLevel::Info, "late")
    );
    assert!(root.try_log(LogLevel::Info, "still open"));
}

#[tokio::test]
async fn scoped_timeouts_release_waiters_without_resending_or_closing_the_client() {
    let (root, mut outbox) = HostClient::channel(2);
    let mut child = root.scoped("a".into(), None);
    let scope = Arc::get_mut(child.scope.as_mut().unwrap()).unwrap();
    scope.queue_timeout = Duration::ZERO;
    scope.response_timeout = Duration::ZERO;

    // 堵住出站口：超时不能留下一个稍后仍会入队的动作。
    root.info("full");
    root.info("full");
    timeout(Duration::from_secs(1), async {
        assert!(matches!(
            child.report_read("queued").await,
            Err(SdkError::Closed)
        ));
        assert!(root.inner.pending.lock().unwrap().requests.is_empty());
        outbox.try_recv().unwrap();
        outbox.try_recv().unwrap();

        // 管道仍开放，但入队后的回执丢失。只能警告结果未知，不能重发。
        assert!(matches!(
            child.report_read("sent").await,
            Err(SdkError::Closed)
        ));
    })
    .await
    .unwrap();
    assert!(root.inner.pending.lock().unwrap().requests.is_empty());
    let sent: Value = serde_json::from_slice(&outbox.try_recv().unwrap()).unwrap();
    let warning: Value = serde_json::from_slice(&outbox.try_recv().unwrap()).unwrap();
    assert_eq!(sent["message_id"], "sent");
    assert_eq!(warning["type"], "log");
    assert_eq!(warning["level"], "warn");
    assert!(outbox.is_empty());
    assert!(child.try_log(LogLevel::Info, "still open"));
}

#[tokio::test]
async fn scoped_reload_and_reports_cannot_target_the_root() {
    let (root, mut outbox) = HostClient::channel(4);
    let accepted = Arc::new(AtomicBool::new(true));
    let state = accepted.clone();
    let child = root.scoped(
        "alpha".into(),
        Some(Arc::new(move || state.swap(false, Ordering::SeqCst))),
    );
    let denied = root.scoped("beta".into(), None);
    assert!(child.scoped_reload_allowed());
    assert!(!denied.scoped_reload_allowed());
    timeout(Duration::from_secs(1), async {
        child.clone().request_reload(None).await.unwrap();
        assert!(!accepted.load(Ordering::SeqCst));
        assert!(matches!(
            child.request_reload(None).await,
            Err(SdkError::Rejected(_))
        ));
        assert!(matches!(
            denied.request_reload(None).await,
            Err(SdkError::Rejected(_))
        ));
        let forged = SharedReport {
            entries: vec![],
            result: None,
        };
        assert!(matches!(
            child.shared_report(forged).await,
            Err(SdkError::Rejected(_))
        ));
    })
    .await
    .unwrap();
    child.info("ready");
    let log: Value = serde_json::from_slice(&outbox.try_recv().unwrap()).unwrap();
    assert_eq!(log["message"], "[alpha] ready");
    child.revoke();
    assert!(!child.scoped_reload_allowed());
    assert!(matches!(
        child.request_reload(None).await,
        Err(SdkError::Closed)
    ));
    assert!(outbox.is_empty());
}

struct UpgradeHandler;

#[async_trait::async_trait]
impl PluginHandler for UpgradeHandler {
    async fn on_message(&self, host: HostClient, msg: NewMessage) {
        let upgrade = crate::utils::CargoUpgrade {
            command: "/test",
            package: "fixture",
            workspace: "missing-upgrade-workspace",
        };
        if !upgrade.handle(&host, &msg).await {
            echo(&host, Some(msg.msg_id), "business".into()).await;
        }
    }
}

#[tokio::test]
async fn upgrade_requires_host_admin_and_rejects_extra_arguments_before_build() {
    let mut io = Harness::start(UpgradeHandler);
    io.handshake().await;
    // 即使是群主，也不能用群身份代替宿主授权。无效参数不得透传给 git。
    for (command, admin, expected) in [
        ("/test upgrade git", false, "宿主管理员"),
        ("/test upgrade git --force", true, "用法"),
        ("/test upgrade", true, "工作区"),
    ] {
        io.send(json!({
            "type":"new_message", "room_id":-1, "msg_id":"upgrade", "sender_id":2,
            "sender_name":"test", "role":"owner", "content":command, "time_ms":10,
            "is_from_self":false, "is_admin":admin, "is_reply":false, "files":[]
        }))
        .await;
        let reply = io.recv().await;
        assert_eq!(reply["type"], "send_message");
        assert_eq!(reply["reply_to"], "upgrade");
        assert!(reply["text"].as_str().unwrap().contains(expected));
        io.reply(&reply, Value::Null).await;
    }
    io.send(json!({"type":"shutdown", "reason":"host_exit", "grace_ms":1000}))
        .await;
    io.finish().await;
}

struct Concurrent {
    ready: AtomicBool,
}

#[async_trait::async_trait]
impl PluginHandler for Concurrent {
    async fn on_ready(&self, host: HostClient, ack: HelloAck) {
        assert_eq!(ack.client_id, "fixture-host");
        host.get_nt_pic_url("ready").await.unwrap();
        self.ready.store(true, Ordering::Release);
    }

    async fn on_message(&self, host: HostClient, msg: NewMessage) {
        assert!(self.ready.load(Ordering::Acquire));
        let text = match host.get_nt_pic_url(msg.msg_id.as_str()).await {
            Ok(url) => url,
            Err(SdkError::Rejected(reason)) => reason,
            Err(err) => panic!("动作回执意外失败：{err}"),
        };
        echo(&host, Some(msg.msg_id), text).await;
    }
}

#[tokio::test]
async fn handshake_and_concurrent_requests_match_out_of_order_responses() {
    let mut io = Harness::start(Concurrent {
        ready: AtomicBool::new(false),
    });
    io.handshake().await;
    let ready = io.recv().await;
    assert_eq!(ready["file_id"], "ready");
    io.message("one").await;
    io.message("two").await;
    io.reply(&ready, json!({"url": "ready"})).await;

    let request1 = io.recv().await;
    let request2 = io.recv().await;
    assert_eq!(request1["type"], "get_nt_pic_url");
    assert_eq!(request2["type"], "get_nt_pic_url");
    assert_ne!(request1["req_id"], request2["req_id"]);
    assert_ne!(request1["file_id"], request2["file_id"]);
    io.reply(&request2, json!({"url": "later request"})).await;
    let response2 = io.recv().await;
    assert_eq!(response2["type"], "send_message");
    assert_eq!(response2["room_id"], -1);
    assert_eq!(response2["reply_to"], request2["file_id"]);
    assert_eq!(response2["text"], "later request");
    io.reply(&response2, Value::Null).await;

    io.send(
        json!({"type": "response", "req_id": request1["req_id"], "ok": false, "error": "明确拒绝"}),
    )
    .await;
    let response1 = io.recv().await;
    assert_eq!(response1["reply_to"], request1["file_id"]);
    assert_eq!(response1["text"], "明确拒绝");
    io.reply(&response1, Value::Null).await;
    io.send(json!({"type": "shutdown", "reason": "host_exit", "grace_ms": 1000}))
        .await;
    io.finish().await;
}

struct Drain;

#[async_trait::async_trait]
impl PluginHandler for Drain {
    async fn on_message(&self, host: HostClient, msg: NewMessage) {
        assert_eq!(msg.msg_id, "existing");
        let result = host.get_nt_pic_url("existing").await.unwrap();
        echo(&host, Some(msg.msg_id), result).await;
    }

    async fn on_shutdown(&self, host: HostClient, shutdown: Shutdown) {
        assert_eq!(shutdown.reason, ShutdownReason::Reload);
        echo(&host, None, "closing".into()).await;
    }
}

#[tokio::test]
async fn shutdown_keeps_actions_and_responses_open_but_ignores_new_events() {
    let mut io = Harness::start(Drain);
    io.handshake().await;
    io.message("existing").await;
    let old_request = io.recv().await;
    io.send(json!({"type": "shutdown", "reason": "reload", "grace_ms": 1000}))
        .await;
    io.message("too-late").await;
    // shutdown 回调在旧动作还未返回时立即发新动作。
    let shutdown_action = io.recv().await;
    assert_eq!(shutdown_action["text"], "closing");
    io.reply(&shutdown_action, Value::Null).await;
    // 宿主在 grace 内继续回执；旧回调拿到回执后也能继续发动作。
    io.reply(&old_request, json!({"url": "finished during drain"}))
        .await;
    let final_action = io.recv().await;
    assert_eq!(final_action["reply_to"], "existing");
    assert_eq!(final_action["text"], "finished during drain");
    io.reply(&final_action, Value::Null).await;
    io.finish().await;
}

struct Stalled;

#[async_trait::async_trait]
impl PluginHandler for Stalled {
    async fn on_ready(&self, host: HostClient, _ack: HelloAck) {
        host.get_nt_pic_url("never answered").await.unwrap();
    }

    async fn on_shutdown(&self, host: HostClient, _shutdown: Shutdown) {
        echo(&host, None, "never answered either".into()).await;
    }
}

#[tokio::test]
async fn grace_expires_even_when_on_ready_and_shutdown_have_unanswered_actions() {
    let mut io = Harness::start(Stalled);
    io.handshake().await;
    assert_eq!(io.recv().await["file_id"], "never answered");
    io.send(json!({"type": "shutdown", "reason": "disable", "grace_ms": 200}))
        .await;
    assert_eq!(io.recv().await["text"], "never answered either");
    io.finish().await;
}

struct Overloaded;

#[async_trait::async_trait]
impl PluginHandler for Overloaded {
    async fn on_ready(&self, host: HostClient, _ack: HelloAck) {
        host.get_nt_pic_url("ready gate").await.unwrap();
    }

    async fn on_message(&self, host: HostClient, message: NewMessage) {
        assert!(!message.msg_id.starts_with("overflow"), "过载事件不应运行");
        host.get_nt_pic_url(message.msg_id).await.unwrap();
    }

    async fn on_shutdown(&self, host: HostClient, _shutdown: Shutdown) {
        echo(&host, None, "closing while overloaded".into()).await;
    }
}

#[tokio::test]
async fn overload_drops_events_without_blocking_responses_or_shutdown() {
    let mut io = Harness::start(Overloaded);
    io.handshake().await;
    let ready = io.recv().await;
    for id in 0..MAX_EVENTS {
        io.message(&id.to_string()).await;
    }
    io.message("overflow-before-ready").await;
    io.reply(&ready, json!({"url": "ready"})).await;

    let mut requests = Vec::new();
    for _ in 0..MAX_EVENTS {
        requests.push(io.recv().await);
    }
    io.message("overflow-while-running").await;
    io.send(json!({"type": "shutdown", "reason": "disable", "grace_ms": 1000}))
        .await;
    let shutdown_action = io.recv().await;
    assert_eq!(shutdown_action["text"], "closing while overloaded");
    io.reply(&shutdown_action, Value::Null).await;
    for request in requests {
        io.reply(&request, json!({"url": "finished"})).await;
    }
    io.finish().await;
}

struct Extended;

#[async_trait::async_trait]
impl PluginHandler for Extended {
    async fn on_ready(&self, host: HostClient, ack: HelloAck) {
        assert_eq!(ack.host_version, "");
        assert_eq!(ack.version_str, "");
        assert_eq!(ack.ica_version, "");
        assert_eq!(ack.startup_time_ms, 0);
        assert_eq!(ack.connection.generation, 0);
        assert!(ack.rooms[0].is_group());
        host.info("ready log");
    }

    async fn on_message_candidate(&self, host: HostClient, candidate: MessageCandidate) {
        assert_eq!(candidate.connection_generation, 3);
        assert_eq!(candidate.body, "/answer ok");
        let status = host.query_host_status().await.unwrap();
        assert!(status.qq_login);
        assert_eq!(status.loaded_messages_count, 5);
        assert_eq!(status.filtered, vec![99]);
        let members = host.get_group_members(-1).await.unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].display_name(), "群名片");
        let muted = host.get_muted_group_members(-1).await.unwrap();
        assert!(muted.is_empty());
        assert_eq!(host.get_friends().await.unwrap().len(), 1);
        assert_eq!(host.get_groups().await.unwrap().len(), 1);
        assert_eq!(
            host.get_system_messages().await.unwrap()["group"],
            json!([])
        );
        let fwd = host.get_forward_messages("res-1").await.unwrap();
        assert_eq!(fwd[0].msg_id, "f1");
        let by_sender = host
            .fetch_messages_by_sender(-1, 100, 0, Some(1000))
            .await
            .unwrap();
        assert_eq!(by_sender[0].msg_id, "bs1");
        let around = host.fetch_messages_around(-1, "m1", 5, 5).await.unwrap();
        assert_eq!(around[0].msg_id, "ar1");
        let imgs = host.fetch_image_messages(-1, 0, None).await.unwrap();
        assert_eq!(imgs[0].msg_id, "im1");
        let loaded = host.get_loaded_messages(-1, 10).await.unwrap();
        assert_eq!(loaded[0].msg_id, "ld1");
        host.handle_request("group", "req-flag", true)
            .await
            .unwrap();
        host.report_read("m1").await.unwrap();
        host.send_merged_forward(
            -1,
            json!([{"user_id": 100, "message": "hi"}]),
            Some(false),
            Some(-1),
        )
        .await
        .unwrap();
    }

    async fn on_join_request(&self, host: HostClient, request: JoinRequest) {
        assert_eq!(request.request_type, "group");
        assert_eq!(request.group_id, Some(42));
        host.set_group_ban(-1, request.user_id, 60).await.unwrap();
    }

    async fn on_delete_message(&self, host: HostClient, delete: DeleteMessage) {
        assert_eq!(delete.room_id, None);
        host.delete_message(-1, delete.msg_id).await.unwrap();
    }

    async fn on_message_updated(&self, host: HostClient, update: MessageUpdated) {
        assert_eq!(update.msg_id, "m2");
        assert_eq!(update.patch["content"], "edited");
        host.send_room_sign_in(update.room_id).await.unwrap();
        host.send_poke(update.room_id, 42).await.unwrap();
        let fetched = host.fetch_messages(update.room_id, None).await.unwrap();
        assert_eq!(fetched.len(), 1);
        assert_eq!(fetched[0].msg_id, "h1");
        let searched = host.search_messages(update.room_id, "hello").await.unwrap();
        assert_eq!(searched.len(), 1);
        assert_eq!(searched[0].msg_id, "s1");
        let err = host
            .fetch_messages(update.room_id, Some(json!({})))
            .await
            .unwrap_err();
        assert!(matches!(err, SdkError::InvalidResponse("fetch_messages")));
    }
}

#[tokio::test]
async fn extended_events_and_actions_preserve_v1_compatibility() {
    let old_subscribe: Subscribe = serde_json::from_value(json!({"all_messages": true})).unwrap();
    assert!(!old_subscribe.message_candidates);
    assert!(!old_subscribe.join_requests);
    assert!(!old_subscribe.delete_messages);
    assert!(!old_subscribe.message_updates);
    let old_room: Room =
        serde_json::from_value(json!({"room_id": -1, "room_name": "旧群"})).unwrap();
    assert_eq!(
        (old_room.utime, old_room.unread_count, old_room.priority),
        (0, 0, 0)
    );
    assert!(old_room.is_group());
    let dm_room: Room =
        serde_json::from_value(json!({"room_id": 100, "room_name": "私聊"})).unwrap();
    assert!(!dm_room.is_group());
    let old_conn: ConnectionState =
        serde_json::from_value(json!({"ready": true, "online": false, "account": null})).unwrap();
    assert_eq!(old_conn.generation, 0);

    let mut io = Harness::start(Extended);
    io.handshake().await;
    let log_frame = io.recv().await;
    assert_eq!(log_frame["type"], "log");
    assert_eq!(log_frame["level"], "info");
    assert_eq!(log_frame["message"], "ready log");

    let sample_msg = |id: &str| {
        json!({
            "room_id": -1, "msg_id": id, "sender_id": 1, "sender_name": "u",
            "role": "member", "content": "c", "time_ms": 1, "is_from_self": false,
            "is_admin": false, "is_reply": false, "files": []
        })
    };

    io.send(json!({
        "type": "message_candidate",
        "version": 1,
        "connection_generation": 3,
        "account": 11,
        "room_id": -1,
        "source_message_id": "src-1",
        "sender_id": 100,
        "is_self": false,
        "body": "/answer ok",
        "quote_id": null,
        "source_time": null,
        "received_at": "2026-01-01T00:00:00Z",
        "unsupported": false
    }))
    .await;

    let status_req = io.recv().await;
    assert_eq!(status_req["type"], "query_host_status");
    io.reply(
        &status_req,
        json!({
            "qq_login": true, "online": true, "self_id": 11, "nick_name": "bot",
            "bridge_ica_version": "2.26.10", "os_info": "win", "resident_set_size": "10M",
            "heap_used": "5M", "loaded_messages_count": 5, "load": "0.1", "filtered": [99]
        }),
    )
    .await;

    let members_req = io.recv().await;
    assert_eq!(members_req["type"], "get_group_members");
    assert_eq!(members_req["room_id"], -1);
    io.reply(
        &members_req,
        json!({"members": [{"user_id": 200, "nickname": "昵称", "card": "群名片"}]}),
    )
    .await;

    let muted_req = io.recv().await;
    assert_eq!(muted_req["type"], "get_muted_group_members");
    io.reply(&muted_req, json!({"members": []})).await;

    let friends_req = io.recv().await;
    assert_eq!(friends_req["type"], "get_friends");
    io.reply(&friends_req, json!({"friends": [{"user_id": 200}]}))
        .await;

    let groups_req = io.recv().await;
    assert_eq!(groups_req["type"], "get_groups");
    io.reply(&groups_req, json!({"groups": [{"group_id": 1}]}))
        .await;

    let sys_req = io.recv().await;
    assert_eq!(sys_req["type"], "get_system_messages");
    io.reply(&sys_req, json!({"group": [], "friend": []})).await;

    let fwd_req = io.recv().await;
    assert_eq!(fwd_req["type"], "get_forward_messages");
    assert_eq!(fwd_req["res_id"], "res-1");
    io.reply(&fwd_req, json!({"messages": [sample_msg("f1")]}))
        .await;

    let by_sender_req = io.recv().await;
    assert_eq!(by_sender_req["type"], "fetch_messages_by_sender");
    assert_eq!(by_sender_req["sender_id"], 100);
    assert_eq!(by_sender_req["snapshot_time"], 1000);
    io.reply(&by_sender_req, json!({"messages": [sample_msg("bs1")]}))
        .await;

    let around_req = io.recv().await;
    assert_eq!(around_req["type"], "fetch_messages_around");
    assert_eq!(around_req["msg_id"], "m1");
    assert_eq!(around_req["before"], 5);
    assert_eq!(around_req["after"], 5);
    io.reply(&around_req, json!({"messages": [sample_msg("ar1")]}))
        .await;

    let imgs_req = io.recv().await;
    assert_eq!(imgs_req["type"], "fetch_image_messages");
    io.reply(&imgs_req, json!({"messages": [sample_msg("im1")]}))
        .await;

    let loaded_req = io.recv().await;
    assert_eq!(loaded_req["type"], "get_loaded_messages");
    assert_eq!(loaded_req["limit"], 10);
    io.reply(&loaded_req, json!({"messages": [sample_msg("ld1")]}))
        .await;

    let handle_req = io.recv().await;
    assert_eq!(handle_req["type"], "handle_request");
    assert_eq!(handle_req["request_type"], "group");
    assert_eq!(handle_req["flag"], "req-flag");
    assert_eq!(handle_req["accept"], true);
    io.reply(&handle_req, Value::Null).await;

    let read_req = io.recv().await;
    assert_eq!(read_req["type"], "report_read");
    assert_eq!(read_req["message_id"], "m1");
    io.reply(&read_req, Value::Null).await;

    let merged_req = io.recv().await;
    assert_eq!(merged_req["type"], "send_merged_forward");
    assert_eq!(merged_req["room_id"], -1);
    assert_eq!(merged_req["dm"], false);
    assert_eq!(merged_req["origin"], -1);
    io.reply(&merged_req, Value::Null).await;

    io.send(json!({
        "type": "join_request",
        "comment": "hi",
        "group_id": 42,
        "group_name": "测试群",
        "user_id": 100,
        "nickname": "申请人",
        "request_type": "group",
        "post_type": "request",
        "sub_type": "add",
        "time": 123,
        "tips": "",
        "flag": "flag-1"
    }))
    .await;
    let ban = io.recv().await;
    assert_eq!(ban["type"], "set_group_ban");
    assert_eq!(ban["room_id"], -1);
    assert_eq!(ban["user_id"], 100);
    assert_eq!(ban["duration"], 60);
    io.reply(&ban, Value::Null).await;

    io.send(json!({"type": "delete_message", "msg_id": "m1"}))
        .await;
    let del = io.recv().await;
    assert_eq!(del["type"], "delete_message");
    assert_eq!(del["room_id"], -1);
    assert_eq!(del["msg_id"], "m1");
    io.reply(&del, Value::Null).await;

    io.send(json!({
        "type": "message_updated",
        "room_id": -1,
        "msg_id": "m2",
        "patch": {"content": "edited"}
    }))
    .await;
    let sign = io.recv().await;
    assert_eq!(sign["type"], "send_room_sign_in");
    assert_eq!(sign["room_id"], -1);
    io.reply(&sign, Value::Null).await;

    let poke = io.recv().await;
    assert_eq!(poke["type"], "send_poke");
    assert_eq!(poke["room_id"], -1);
    assert_eq!(poke["user_id"], 42);
    io.reply(&poke, Value::Null).await;

    let fetch = io.recv().await;
    assert_eq!(fetch["type"], "fetch_messages");
    assert_eq!(fetch["room_id"], -1);
    io.reply(
        &fetch,
        json!({"messages": [{
            "room_id": -1, "msg_id": "h1", "sender_id": 1, "sender_name": "u",
            "role": "member", "content": "hist", "time_ms": 1, "is_from_self": false,
            "is_admin": false, "is_reply": false, "files": []
        }]}),
    )
    .await;

    let search = io.recv().await;
    assert_eq!(search["type"], "search_messages");
    assert_eq!(search["room_id"], -1);
    assert_eq!(search["keyword"], "hello");
    io.reply(
        &search,
        json!({"messages": [{
            "room_id": -1, "msg_id": "s1", "sender_id": 1, "sender_name": "u",
            "role": "member", "content": "hello", "time_ms": 2, "is_from_self": false,
            "is_admin": false, "is_reply": false, "files": []
        }]}),
    )
    .await;

    let bad_fetch = io.recv().await;
    io.reply(&bad_fetch, json!({"wrong": []})).await;

    io.send(json!({"type": "shutdown", "reason": "host_exit", "grace_ms": 1000}))
        .await;
    io.finish().await;
}
