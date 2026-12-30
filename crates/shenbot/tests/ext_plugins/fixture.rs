//! 同一个测试可执行文件在显式子进程模式下也是真实 SDK 插件。

use std::path::PathBuf;
use std::time::Duration;

use ica_ext_sdk::{
    DeleteMessage, HelloAck, HostClient, Image, JoinRequest, MessageCandidate, MessageUpdated,
    NewMessage, PluginHandler, PluginManifest, SendMessage, SharedAction, SharedCommand,
    SharedEntry, SharedReport, SharedResult, Shutdown, ShutdownReason, Subscribe, async_trait, run,
};
use serde_json::json;

pub const PLUGIN_ID: &str = "ext_fixture";
pub const ROOM_ID: i64 = -42;
pub const PIC_ID: &str = "fake-nt-image";
pub const PIC_URL: &str = "https://fixture.invalid/image";

pub async fn run_plugin(mode: String, directory: PathBuf) {
    let current = std::env::current_exe().expect("读取运行副本路径");
    let is_second_generation = current
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.ends_with("-gen2"));
    let bad = is_second_generation && matches!(mode.as_str(), "serial" | "overlap");
    if bad && mode == "serial" {
        // 新代已经从副本启动；破坏配置的源，确保自动回滚只能重用旧代副本。
        std::fs::write(directory.join("source.exe"), b"unavailable").expect("移除可用的源文件");
    }
    let manifest = PluginManifest {
        id: if bad { "wrong_id" } else { PLUGIN_ID }.into(),
        name: "外部插件测试程序".into(),
        version: "test".into(),
        subscribe: Subscribe {
            commands: vec!["/fixture ".into()],
            system_messages: mode == "shared",
            message_candidates: mode == "extended",
            join_requests: mode == "extended",
            delete_messages: mode == "extended",
            message_updates: mode == "extended",
            ..Default::default()
        },
    };
    let fixture = Fixture { mode, directory };
    let result = if fixture.mode == "shared" {
        run(manifest, SharedFixture(fixture)).await
    } else {
        run(manifest, fixture).await
    };
    result.expect("测试插件协议运行失败");
}

struct Fixture {
    mode: String,
    directory: PathBuf,
}

async fn report_child(host: &HostClient, enabled: bool, result: Option<SharedResult>) {
    host.shared_report(SharedReport {
        entries: vec![SharedEntry {
            id: "child".into(),
            name: "共享测试".into(),
            enabled,
            state: if enabled { "active" } else { "stopped" }.into(),
        }],
        result,
    })
    .await
    .expect("上报共享状态");
}

struct SharedFixture(Fixture);

#[async_trait]
impl ica_ext_sdk::Session for SharedFixture {
    fn shared_ids(&self) -> Vec<String> { vec!["child".into()] }
    async fn start(&self, host: HostClient, _: HelloAck) { report_child(&host, false, None).await; }
    async fn dispatch(&self, host: HostClient, event: ica_ext_sdk::Event) {
        match event {
            ica_ext_sdk::Event::SharedSystem(_) => emit(&host, "system").await,
            other => self.0.on_event(host, other).await,
        }
    }
    async fn stop(&self, host: HostClient, shutdown: Shutdown) {
        self.0.on_shutdown(host, shutdown).await;
    }
    async fn control(&self, host: HostClient, cmd: SharedCommand) {
        assert_eq!(cmd.id, "child");
        if cmd.action == SharedAction::Reload {
            // 不发回执，模拟管理操作在换代或关闭时仍未完成。
            emit(&host, "pending").await;
            return;
        }
        report_child(
            &host,
            cmd.action == SharedAction::Enable,
            Some(SharedResult {
                req_id: cmd.req_id,
                ok: true,
                changed: true,
                error: None,
            }),
        )
        .await;
    }
}

#[async_trait]
impl PluginHandler for Fixture {
    async fn on_ready(&self, host: HostClient, ack: HelloAck) {
        if self.mode == "extended" {
            assert!(!ack.host_version.is_empty());
            assert_eq!(ack.connection.generation, 1);
            assert!(ack.startup_time_ms > 0);
            assert!(ack.rooms[0].is_group());
        }
        if self.mode == "crash" {
            emit(&host, "boot").await;
            std::process::exit(9);
        }
        #[cfg(any(windows, target_os = "linux"))]
        if self.mode == "tree" {
            use std::process::Stdio;
            let mut descendant =
                tokio::process::Command::new(std::env::current_exe().expect("读取副本路径"))
                    .arg("--ext-descendant")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("启动测试插件的后代进程");
            emit(&host, &format!("descendant:{}", descendant.id().expect("获得后代进程号"))).await;
            tokio::spawn(async move {
                let _ = descendant.wait().await;
            });
        }
    }

    async fn on_message(&self, host: HostClient, message: NewMessage) {
        match message.content.as_str() {
            "/fixture ping" => emit(&host, "pong").await,
            "/fixture picture" => {
                let url = host.get_nt_pic_url(PIC_ID).await.expect("取得图片动作回执");
                emit(&host, &url).await;
            }
            "/fixture image" => {
                host.send_message(SendMessage {
                    room_id: ROOM_ID,
                    reply_to: Some("fixture-message".into()),
                    text: None,
                    images: vec![Image {
                        path: Some(self.directory.join("fixture-image.png")),
                        base64: None,
                        mime: "image/png".into(),
                        as_sticker: false,
                    }],
                })
                .await
                .expect("取得 HTTP 图片受理回执");
                emit(&host, "image-acked").await;
            }
            "/fixture reload" => {
                let tag = if host.request_reload(None).await.is_ok() {
                    "reload-accepted"
                } else {
                    "reload-denied"
                };
                emit(&host, tag).await;
            }
            "/fixture hold" => {
                emit(&host, "holding").await;
                while !self.directory.join("release").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                emit(&host, "old-work").await;
                emit(&host, "old-work-acked").await;
            }
            "/fixture extended" => {
                host.set_group_ban(ROOM_ID, 200, 30).await.expect("禁言动作回执");
                host.send_room_sign_in(ROOM_ID).await.expect("签到动作回执");
                host.delete_message(ROOM_ID, "target-msg").await.expect("撤回动作回执");
                host.send_poke(ROOM_ID, 200).await.expect("戳一戳动作回执");
                let fetched = host.fetch_messages(ROOM_ID, None).await.expect("拉取历史消息回执");
                let searched = host.search_messages(ROOM_ID, "kw").await.expect("搜索消息回执");
                let status = host.query_host_status().await.expect("查询宿主状态回执");
                let members = host.get_group_members(ROOM_ID).await.expect("群成员查询回执");
                let _ = host.get_muted_group_members(ROOM_ID).await.expect("禁言成员查询回执");
                let _ = host.get_friends().await.expect("好友列表回执");
                let _ = host.get_groups().await.expect("群列表回执");
                let _ = host.get_system_messages().await.expect("系统消息回执");
                let _ = host.get_forward_messages("res-1").await.expect("转发消息回执");
                let _ = host
                    .fetch_messages_by_sender(ROOM_ID, 200, 0, None)
                    .await
                    .expect("按发送者查询回执");
                let _ =
                    host.fetch_messages_around(ROOM_ID, "m1", 5, 5).await.expect("上下文查询回执");
                let _ = host.fetch_image_messages(ROOM_ID, 0, None).await.expect("图片消息回执");
                let _ = host.get_loaded_messages(ROOM_ID, 20).await.expect("已加载缓存回执");
                host.handle_request("group", "req-1", true).await.expect("申请处理回执");
                host.report_read("m1").await.expect("已读上报回执");
                host.send_merged_forward(
                    ROOM_ID,
                    json!([{"user_id": 200, "message": "hi"}]),
                    None,
                    None,
                )
                .await
                .expect("合并转发回执");
                emit(
                    &host,
                    &format!(
                        "extended:{}:{}:{}:{}",
                        fetched.len(),
                        searched.len(),
                        status.loaded_messages_count,
                        members.len()
                    ),
                )
                .await;
            }
            _ => emit(&host, "unexpected-routing").await,
        }
    }

    async fn on_message_candidate(&self, host: HostClient, candidate: MessageCandidate) {
        emit(
            &host,
            &format!("candidate:{}", candidate.source_message_id.as_deref().unwrap_or("")),
        )
        .await;
    }

    async fn on_join_request(&self, host: HostClient, request: JoinRequest) {
        emit(&host, &format!("join:{}", request.flag)).await;
    }

    async fn on_delete_message(&self, host: HostClient, delete: DeleteMessage) {
        emit(&host, &format!("delete:{}", delete.msg_id)).await;
    }

    async fn on_message_updated(&self, host: HostClient, update: MessageUpdated) {
        emit(&host, &format!("update:{}", update.msg_id)).await;
    }

    async fn on_shutdown(&self, host: HostClient, shutdown: Shutdown) {
        if self.mode == "shared" && shutdown.reason == ShutdownReason::Reload {
            while !self.directory.join("release").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            report_child(&host, true, None).await;
        }
        if self.mode == "tree" {
            std::future::pending::<()>().await;
        }
        emit(&host, "shutdown").await;
    }
}

async fn emit(host: &HostClient, tag: &str) {
    host.send_message(SendMessage {
        room_id: ROOM_ID,
        reply_to: Some("fixture-message".into()),
        text: Some(format!("{}:{tag}", std::process::id())),
        images: Vec::new(),
    })
    .await
    .expect("取得发送消息动作回执");
}
