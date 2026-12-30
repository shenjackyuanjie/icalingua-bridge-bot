//! 端到端测试不连接真实 QQ；使用真实副本进程和 SDK，Bridge 动作由测试替身记录。

mod fixture;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ica_ext_sdk::{
    ConnectionState, DeleteMessage, GroupMember, HelloAck, HostStatus, HostToPlugin, JoinRequest,
    MessageCandidate, MessageUpdated, NewMessage, Room, SendMessage, async_trait,
};
use serde_json::{Value, json};
use shenbot::config::{ExtConfig, ExtPluginConfig, ReloadMode};
use shenbot::ext::{ExtHostServices, ExtPluginHost, ExtPluginState};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout};

use self::fixture::{PIC_ID, PIC_URL, PLUGIN_ID, ROOM_ID};

fn main() {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    if first.as_deref() == Some("--ext-descendant") {
        std::thread::sleep(Duration::from_secs(90));
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("创建测试运行时");
    if first.as_deref() == Some("--ext-fixture") {
        let mode = args.next().expect("测试夹具模式");
        let directory = args.next().expect("测试夹具目录").into();
        runtime.block_on(fixture::run_plugin(mode, directory));
        return;
    }
    let args: Vec<_> = first.into_iter().chain(args).collect();
    let names = [
        "prefix_action_and_self_reload",
        "shared_control",
        "serial_rollback_from_shadow",
        "overlap_routes_new_events_and_drains_old_actions",
        "crash_backoff_and_circuit_breaker",
        "extended_events_and_actions",
        #[cfg(any(windows, target_os = "linux"))]
        "shutdown_kills_process_tree",
    ];
    if args.iter().any(|arg| arg == "--list") {
        for name in names {
            println!("{name}: test");
        }
        return;
    }
    let filter = args.iter().find(|arg| !arg.starts_with('-'));
    runtime.block_on(async {
        for name in names.into_iter().filter(|name| filter.is_none_or(|arg| name.contains(arg))) {
            let started = Instant::now();
            timeout(Duration::from_secs(50), async {
                match name {
                    "prefix_action_and_self_reload" => prefix_action_and_self_reload().await,
                    "shared_control" => shared_control().await,
                    "serial_rollback_from_shadow" => serial_rollback_from_shadow().await,
                    "overlap_routes_new_events_and_drains_old_actions" => {
                        overlap_routes_new_events_and_drains_old_actions().await
                    }
                    "crash_backoff_and_circuit_breaker" => {
                        crash_backoff_and_circuit_breaker().await
                    }
                    "extended_events_and_actions" => extended_events_and_actions().await,
                    #[cfg(any(windows, target_os = "linux"))]
                    "shutdown_kills_process_tree" => shutdown_kills_process_tree().await,
                    _ => unreachable!(),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("端到端场景 {name} 超时"));
            println!("{name} 通过（{:.2?}）", started.elapsed());
        }
    });
}

enum Effect {
    Message(SendMessage),
    PicUrl(String),
    Ban(i64, i64, u64),
    SignIn(i64),
    Delete(i64, String),
    Poke(i64, i64),
    Fetch(i64),
    Search(i64, String),
    QueryHostStatus,
    GroupMembers(i64),
    MutedGroupMembers(i64),
    Friends,
    Groups,
    SystemMessages,
    ForwardMessages(String),
    FetchBySender(i64, i64),
    FetchAround(i64, String),
    FetchImages(i64),
    LoadedMessages(i64, usize),
    HandleRequest(String, String, bool),
    ReportRead(String),
    MergedForward(i64),
}

struct Services(mpsc::UnboundedSender<Effect>);

#[async_trait]
impl ExtHostServices for Services {
    async fn hello_ack(&self) -> HelloAck {
        HelloAck {
            client_id: "fixture-host".into(),
            self_id: None,
            admin_list: Vec::new(),
            connection: ConnectionState {
                ready: true,
                online: true,
                account: None,
                generation: 1,
            },
            rooms: vec![Room {
                room_id: ROOM_ID,
                room_name: "测试群".into(),
                utime: 1000,
                unread_count: 2,
                priority: 3,
            }],
            host_version: shenbot::VERSION.into(),
            version_str: "shenbot-fixture".into(),
            ica_version: shenbot::ICA_VERSION.into(),
            startup_time_ms: 1_700_000_000_000,
        }
    }

    async fn send_message(&self, message: SendMessage) -> Result<(), String> {
        self.0.send(Effect::Message(message)).map_err(|err| err.to_string())
    }

    async fn get_nt_pic_url(&self, file_id: String) -> Result<String, String> {
        self.0.send(Effect::PicUrl(file_id)).map_err(|err| err.to_string())?;
        Ok(PIC_URL.into())
    }

    async fn set_group_ban(&self, room_id: i64, user_id: i64, duration: u64) -> Result<(), String> {
        self.0
            .send(Effect::Ban(room_id, user_id, duration))
            .map_err(|err| err.to_string())
    }

    async fn send_room_sign_in(&self, room_id: i64) -> Result<(), String> {
        self.0.send(Effect::SignIn(room_id)).map_err(|err| err.to_string())
    }

    async fn delete_message(&self, room_id: i64, msg_id: String) -> Result<(), String> {
        self.0.send(Effect::Delete(room_id, msg_id)).map_err(|err| err.to_string())
    }

    async fn send_poke(&self, room_id: i64, user_id: i64) -> Result<(), String> {
        self.0.send(Effect::Poke(room_id, user_id)).map_err(|err| err.to_string())
    }

    async fn fetch_messages(
        &self,
        room_id: i64,
        _options: Option<Value>,
    ) -> Result<Vec<NewMessage>, String> {
        self.0.send(Effect::Fetch(room_id)).map_err(|err| err.to_string())?;
        Ok(vec![fixture_message("fetched-1", "hist")])
    }

    async fn search_messages(
        &self,
        room_id: i64,
        keyword: String,
        _offset: usize,
        _sender_id: Option<i64>,
        _start_time: Option<i64>,
        _end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String> {
        self.0.send(Effect::Search(room_id, keyword)).map_err(|err| err.to_string())?;
        Ok(vec![fixture_message("searched-1", "hit")])
    }

    async fn query_host_status(&self) -> Result<HostStatus, String> {
        self.0.send(Effect::QueryHostStatus).map_err(|err| err.to_string())?;
        Ok(HostStatus {
            qq_login: true,
            online: true,
            self_id: 10001,
            nick_name: "测试宿主".into(),
            bridge_ica_version: "2.26.10".into(),
            os_info: "test-os".into(),
            resident_set_size: "10M".into(),
            heap_used: "4M".into(),
            loaded_messages_count: 3,
            load: "0.0".into(),
            filtered: vec![99],
        })
    }

    async fn get_group_members(&self, room_id: i64) -> Result<Vec<GroupMember>, String> {
        self.0.send(Effect::GroupMembers(room_id)).map_err(|err| err.to_string())?;
        Ok(vec![GroupMember {
            user_id: 200,
            nickname: "成员".into(),
            card: "群名片".into(),
            ..Default::default()
        }])
    }

    async fn get_muted_group_members(&self, room_id: i64) -> Result<Vec<GroupMember>, String> {
        self.0.send(Effect::MutedGroupMembers(room_id)).map_err(|err| err.to_string())?;
        Ok(Vec::new())
    }

    async fn get_friends(&self) -> Result<Vec<Value>, String> {
        self.0.send(Effect::Friends).map_err(|err| err.to_string())?;
        Ok(vec![json!({"user_id": 200})])
    }

    async fn get_groups(&self) -> Result<Vec<Value>, String> {
        self.0.send(Effect::Groups).map_err(|err| err.to_string())?;
        Ok(vec![json!({"group_id": 42})])
    }

    async fn get_system_messages(&self) -> Result<Value, String> {
        self.0.send(Effect::SystemMessages).map_err(|err| err.to_string())?;
        Ok(json!({"group": [], "friend": []}))
    }

    async fn get_forward_messages(
        &self,
        res_id: String,
        _file_name: Option<String>,
    ) -> Result<Vec<NewMessage>, String> {
        self.0.send(Effect::ForwardMessages(res_id)).map_err(|err| err.to_string())?;
        Ok(vec![fixture_message("fwd-1", "fwd")])
    }

    async fn fetch_messages_by_sender(
        &self,
        room_id: i64,
        sender_id: i64,
        _offset: usize,
        _snapshot_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String> {
        self.0
            .send(Effect::FetchBySender(room_id, sender_id))
            .map_err(|err| err.to_string())?;
        Ok(vec![fixture_message("sender-1", "by-sender")])
    }

    async fn fetch_messages_around(
        &self,
        room_id: i64,
        msg_id: String,
        _before: usize,
        _after: usize,
    ) -> Result<Vec<NewMessage>, String> {
        self.0
            .send(Effect::FetchAround(room_id, msg_id))
            .map_err(|err| err.to_string())?;
        Ok(vec![fixture_message("around-1", "around")])
    }

    async fn fetch_image_messages(
        &self,
        room_id: i64,
        _offset: usize,
        _end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, String> {
        self.0.send(Effect::FetchImages(room_id)).map_err(|err| err.to_string())?;
        Ok(vec![fixture_message("img-1", "img")])
    }

    async fn get_loaded_messages(
        &self,
        room_id: i64,
        limit: usize,
    ) -> Result<Vec<NewMessage>, String> {
        self.0
            .send(Effect::LoadedMessages(room_id, limit))
            .map_err(|err| err.to_string())?;
        Ok(vec![fixture_message("loaded-1", "loaded")])
    }

    async fn handle_request(
        &self,
        request_type: String,
        flag: String,
        accept: bool,
    ) -> Result<(), String> {
        self.0
            .send(Effect::HandleRequest(request_type, flag, accept))
            .map_err(|err| err.to_string())
    }

    async fn report_read(&self, message_id: String) -> Result<(), String> {
        self.0.send(Effect::ReportRead(message_id)).map_err(|err| err.to_string())
    }

    async fn send_merged_forward(
        &self,
        room_id: i64,
        _nodes: Value,
        _dm: Option<bool>,
        _origin: Option<i64>,
    ) -> Result<(), String> {
        self.0.send(Effect::MergedForward(room_id)).map_err(|err| err.to_string())
    }
}

fn fixture_message(msg_id: &str, content: &str) -> NewMessage {
    NewMessage {
        room_id: ROOM_ID,
        msg_id: msg_id.into(),
        sender_id: 100,
        sender_name: "测试用户".into(),
        role: "member".into(),
        content: content.into(),
        time_ms: 0,
        is_from_self: false,
        is_admin: false,
        is_reply: false,
        reply_to: None,
        files: Vec::new(),
    }
}

struct FixtureHost {
    host: Arc<ExtPluginHost>,
    effects: mpsc::UnboundedReceiver<Effect>,
    directory: TestDirectory,
}

impl FixtureHost {
    async fn new(mode: &str, reload_mode: ReloadMode) -> Self {
        let directory = TestDirectory::new(mode);
        let source = directory.path().join("source.exe");
        fs::copy(std::env::current_exe().expect("获取测试程序路径"), &source)
            .expect("创建配置的插件源文件");
        let config = ExtConfig {
            shadow_dir: directory.path().join("shadow"),
            handshake_timeout_ms: 5_000,
            default_drain_timeout_ms: 5_000,
        };
        let units = vec![ExtPluginConfig {
            id: PLUGIN_ID.into(),
            shared_ids: if matches!(mode, "shared" | "shared-mismatch") {
                vec!["child".into()]
            } else {
                vec![]
            },
            enabled: mode != "self-reload",
            binary: source,
            args: vec![
                "--ext-fixture".into(),
                mode.into(),
                directory.path().to_string_lossy().into_owned(),
            ],
            working_dir: Some(directory.path().to_owned()),
            reload_mode,
            drain_timeout_ms: (mode == "tree").then_some(200),
            auto_restart: mode == "crash",
            allow_self_reload: mode == "self-reload",
        }];
        let (sender, effects) = mpsc::unbounded_channel();
        let host = Arc::new(
            ExtPluginHost::new(config, units, Arc::new(Services(sender)))
                .expect("创建外部插件宿主"),
        );
        host.start_enabled().await;
        Self {
            host,
            effects,
            directory,
        }
    }

    fn dispatch(&self, content: &str) {
        self.host.dispatch(HostToPlugin::NewMessage(NewMessage {
            room_id: ROOM_ID,
            msg_id: "fixture-message".into(),
            sender_id: 100,
            sender_name: "测试用户".into(),
            role: "member".into(),
            content: content.into(),
            time_ms: 0,
            is_from_self: false,
            is_admin: false,
            is_reply: false,
            reply_to: None,
            files: Vec::new(),
        }));
    }

    async fn observe(&mut self) -> Effect {
        timeout(Duration::from_secs(14), self.effects.recv())
            .await
            .expect("未收到外部插件动作")
            .expect("测试动作接收器意外关闭")
    }

    async fn message(&mut self) -> (u32, String) {
        let Effect::Message(message) = self.observe().await else {
            panic!("预期发送消息动作")
        };
        assert_eq!(message.room_id, ROOM_ID);
        assert_eq!(message.reply_to.as_deref(), Some("fixture-message"));
        let text = message.text.expect("测试插件回消息应包含文字");
        let (pid, tag) = text.split_once(':').expect("动作内容应包含进程号");
        (pid.parse().expect("有效的测试进程号"), tag.into())
    }

    async fn expect_message(&mut self, expected: &str) -> u32 {
        let (pid, tag) = self.message().await;
        assert_eq!(tag, expected);
        pid
    }

    fn assert_generation(&self, expected: u64) {
        let summary = &self.host.summaries()[0];
        assert_eq!(summary.state, ExtPluginState::Active, "{summary:?}");
        assert_eq!(summary.generation, Some(expected));
    }
}

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(mode: &str) -> Self {
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("当前系统时间有效")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("shenbot-ext-{mode}-{}-{epoch}", std::process::id()));
        fs::create_dir(&path).expect("创建独占的测试目录");
        Self(path)
    }

    fn path(&self) -> &Path { &self.0 }
}

impl Drop for TestDirectory {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

async fn prefix_action_and_self_reload() {
    let mut fixture = FixtureHost::new("self-reload", ReloadMode::Serial).await;
    assert!(fixture.host.contains(PLUGIN_ID), "禁用状态仍应保留插件 ID");
    let summary = &fixture.host.summaries()[0];
    assert!(!summary.enabled);
    assert_eq!(summary.state, ExtPluginState::Stopped);
    fixture.host.enable(PLUGIN_ID).await.expect("启用已配置插件");
    fixture.assert_generation(1);
    fixture.dispatch("聊天消息里出现了 /fixture picture");
    fixture.dispatch("/fixture-typo picture");
    fixture.dispatch("/fixture picture");
    let Effect::PicUrl(id) = fixture.observe().await else {
        panic!("只有符合前缀的消息才能发起图片动作")
    };
    assert_eq!(id, PIC_ID);
    let old_pid = fixture.expect_message(PIC_URL).await;
    assert!(
        timeout(Duration::from_millis(150), fixture.effects.recv()).await.is_err(),
        "不匹配前缀的消息未经筛选"
    );

    fixture.dispatch("/fixture reload");
    let (first_pid, first) = fixture.message().await;
    let (second_pid, second) = fixture.message().await;
    assert_eq!((first_pid, second_pid), (old_pid, old_pid));
    assert!(
        ["reload-accepted", "shutdown"]
            .into_iter()
            .all(|tag| first == tag || second == tag)
    );
    wait_for(|| fixture.host.summaries()[0].generation == Some(2)).await;
    fixture.dispatch("/fixture ping");
    let new_pid = fixture.expect_message("pong").await;
    assert_ne!(new_pid, old_pid);
    fixture.host.disable(PLUGIN_ID).await.expect("停用已配置插件");
    assert_eq!(fixture.expect_message("shutdown").await, new_pid);
    assert_eq!(fixture.host.summaries()[0].state, ExtPluginState::Stopped);
    assert!(fixture.host.contains(PLUGIN_ID));
    fixture.host.shutdown().await;
}

async fn shared_control() {
    let mismatch = FixtureHost::new("shared-mismatch", ReloadMode::Serial).await;
    assert_eq!(mismatch.host.summaries()[0].state, ExtPluginState::Failed);
    assert!(mismatch.host.contains("child"));
    assert!(mismatch.host.enable("child").await.is_err());
    mismatch.host.shutdown().await;

    let mut fixture = FixtureHost::new("shared", ReloadMode::Serial).await;
    let host = fixture.host.clone();
    let child = || host.summaries().into_iter().find(|entry| entry.id == "child").unwrap();
    assert!(host.contains("child"));
    host.dispatch_system_message(fixture_message("system", "/fixture ping"));
    let pid = fixture.expect_message("system").await;
    assert_eq!(child().state, ExtPluginState::Stopped);
    host.enable("child").await.unwrap();
    assert_eq!(child().state, ExtPluginState::Active);
    host.disable("child").await.unwrap();
    assert!(!child().enabled);
    fixture.dispatch("/fixture ping");
    assert_eq!(fixture.expect_message("pong").await, pid);

    let pending =
        |host: Arc<ExtPluginHost>| tokio::spawn(async move { host.reload("child").await });
    let old = pending(host.clone());
    assert_eq!(fixture.expect_message("pending").await, pid);
    assert!(host.enable("child").await.is_err(), "管理忙时不能排队");
    let root = host.clone();
    let reload = tokio::spawn(async move { root.reload(PLUGIN_ID).await });
    assert!(
        timeout(Duration::from_secs(2), old).await.unwrap().unwrap().is_err(),
        "旧代命令必须在切换路由时结束"
    );
    assert_eq!(child().state, ExtPluginState::Draining);
    assert!(child().generation.is_none(), "旧代释放资源前不得启动新代");
    fs::write(fixture.directory.path().join("release"), []).unwrap();
    reload.await.unwrap().unwrap();
    assert_eq!(fixture.expect_message("shutdown").await, pid);
    wait_for(|| child().generation == Some(2) && child().state == ExtPluginState::Stopped).await;
    assert!(!child().enabled, "旧代迟报不能覆盖新代状态");

    let current = pending(host.clone());
    assert_ne!(fixture.expect_message("pending").await, pid);
    host.stop_accepting();
    assert!(timeout(Duration::from_secs(2), current).await.unwrap().unwrap().is_err());
    assert!(host.enable("child").await.is_err());
    host.shutdown().await;
    assert!(host.contains("child"));
}

async fn serial_rollback_from_shadow() {
    let mut fixture = FixtureHost::new("serial", ReloadMode::Serial).await;
    fixture.assert_generation(1);
    fixture.dispatch("/fixture ping");
    let first_pid = fixture.expect_message("pong").await;

    let error = fixture.host.reload(PLUGIN_ID).await.expect_err("新代的 hello ID 与配置不符");
    assert!(error.to_string().contains("已回滚"), "{error}");
    assert_eq!(
        fs::read(fixture.directory.path().join("source.exe")).expect("读取已失效的源文件"),
        b"unavailable"
    );
    assert_eq!(fixture.expect_message("shutdown").await, first_pid);
    fixture.assert_generation(1);
    fixture.dispatch("/fixture ping");
    assert_ne!(fixture.expect_message("pong").await, first_pid);
    fixture.host.shutdown().await;
}

async fn overlap_routes_new_events_and_drains_old_actions() {
    let mut fixture = FixtureHost::new("overlap", ReloadMode::Overlap).await;
    fixture.dispatch("/fixture reload");
    let old_pid = fixture.expect_message("reload-denied").await;
    assert!(fixture.host.reload(PLUGIN_ID).await.is_err(), "坏代不能交换路由");
    fixture.assert_generation(1);
    fixture.dispatch("/fixture ping");
    assert_eq!(fixture.expect_message("pong").await, old_pid);

    fixture.dispatch("/fixture hold");
    assert_eq!(fixture.expect_message("holding").await, old_pid);
    let host = fixture.host.clone();
    let reloading = tokio::spawn(async move { host.reload(PLUGIN_ID).await });
    assert_eq!(fixture.expect_message("shutdown").await, old_pid);
    fixture.assert_generation(3);
    fixture.dispatch("/fixture ping");
    let new_pid = fixture.expect_message("pong").await;
    assert_ne!(new_pid, old_pid);

    fs::write(fixture.directory.path().join("release"), []).expect("让旧代的排队任务继续");
    assert_eq!(fixture.expect_message("old-work").await, old_pid);
    assert_eq!(fixture.expect_message("old-work-acked").await, old_pid);
    reloading.await.expect("等待重载任务").expect("热切应完成");
    fixture.host.shutdown().await;
    assert_eq!(fixture.expect_message("shutdown").await, new_pid);
}

async fn crash_backoff_and_circuit_breaker() {
    let mut fixture = FixtureHost::new("crash", ReloadMode::Serial).await;
    let mut previous_pid = fixture.expect_message("boot").await;
    for secs in [1, 2, 4, 8] {
        let start = Instant::now();
        let pid = fixture.expect_message("boot").await;
        assert_ne!(pid, previous_pid);
        // 观察方可能略迟于进程收到回执，留少量调度容差；退避的精确窗口另有单元验证。
        assert!(start.elapsed() >= Duration::from_millis(secs * 1_000 - 200));
        previous_pid = pid;
    }
    wait_for(|| fixture.host.summaries()[0].state == ExtPluginState::Failed).await;
    assert_eq!(fixture.host.summaries()[0].generation, None);
    fixture.host.shutdown().await;
}

async fn extended_events_and_actions() {
    let mut fixture = FixtureHost::new("extended", ReloadMode::Serial).await;
    fixture.assert_generation(1);
    fixture.host.dispatch(HostToPlugin::JoinRequest(JoinRequest {
        comment: String::new(),
        group_id: Some(42),
        group_name: "测试群".into(),
        user_id: 200,
        nickname: "用户".into(),
        request_type: "group".into(),
        post_type: "request".into(),
        sub_type: "add".into(),
        time: 1,
        tips: String::new(),
        flag: "req-1".into(),
        source: String::new(),
        self_id: None,
        age: None,
        sex: None,
    }));
    fixture.expect_message("join:req-1").await;

    fixture.host.dispatch(HostToPlugin::DeleteMessage(DeleteMessage {
        room_id: Some(ROOM_ID),
        msg_id: "del-1".into(),
    }));
    fixture.expect_message("delete:del-1").await;

    fixture.host.dispatch(HostToPlugin::MessageUpdated(MessageUpdated {
        room_id: ROOM_ID,
        msg_id: "upd-1".into(),
        patch: json!({"content": "new"}),
    }));
    fixture.expect_message("update:upd-1").await;

    fixture.host.dispatch(HostToPlugin::MessageCandidate(MessageCandidate {
        version: 1,
        connection_generation: 1,
        account: 10001,
        room_id: ROOM_ID,
        source_message_id: Some("cand-1".into()),
        sender_id: 200,
        is_self: false,
        body: "/answer yes".into(),
        quote_id: None,
        source_time: None,
        received_at: "2026-01-01T00:00:00Z".into(),
        unsupported: false,
    }));
    fixture.expect_message("candidate:cand-1").await;

    fixture.dispatch("/fixture extended");
    assert!(matches!(fixture.observe().await, Effect::Ban(ROOM_ID, 200, 30)));
    assert!(matches!(fixture.observe().await, Effect::SignIn(ROOM_ID)));
    assert!(matches!(fixture.observe().await, Effect::Delete(ROOM_ID, id) if id == "target-msg"));
    assert!(matches!(fixture.observe().await, Effect::Poke(ROOM_ID, 200)));
    assert!(matches!(fixture.observe().await, Effect::Fetch(ROOM_ID)));
    assert!(matches!(fixture.observe().await, Effect::Search(ROOM_ID, kw) if kw == "kw"));
    assert!(matches!(fixture.observe().await, Effect::QueryHostStatus));
    assert!(matches!(fixture.observe().await, Effect::GroupMembers(ROOM_ID)));
    assert!(matches!(fixture.observe().await, Effect::MutedGroupMembers(ROOM_ID)));
    assert!(matches!(fixture.observe().await, Effect::Friends));
    assert!(matches!(fixture.observe().await, Effect::Groups));
    assert!(matches!(fixture.observe().await, Effect::SystemMessages));
    assert!(matches!(fixture.observe().await, Effect::ForwardMessages(id) if id == "res-1"));
    assert!(matches!(fixture.observe().await, Effect::FetchBySender(ROOM_ID, 200)));
    assert!(matches!(fixture.observe().await, Effect::FetchAround(ROOM_ID, id) if id == "m1"));
    assert!(matches!(fixture.observe().await, Effect::FetchImages(ROOM_ID)));
    assert!(matches!(fixture.observe().await, Effect::LoadedMessages(ROOM_ID, 20)));
    assert!(
        matches!(fixture.observe().await, Effect::HandleRequest(t, f, true) if t == "group" && f == "req-1")
    );
    assert!(matches!(fixture.observe().await, Effect::ReportRead(id) if id == "m1"));
    assert!(matches!(fixture.observe().await, Effect::MergedForward(ROOM_ID)));
    fixture.expect_message("extended:1:1:3:1").await;
    fixture.host.shutdown().await;
    fixture.expect_message("shutdown").await;
}

async fn wait_for(mut condition: impl FnMut() -> bool) {
    timeout(Duration::from_secs(10), async {
        while !condition() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("外部插件状态未按期切换");
}

#[cfg(any(windows, target_os = "linux"))]
async fn shutdown_kills_process_tree() {
    #[cfg(windows)]
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    #[cfg(windows)]
    use windows_sys::Win32::Foundation::STILL_ACTIVE;
    #[cfg(windows)]
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    #[cfg(windows)]
    fn open(pid: u32) -> OwnedHandle {
        // pid 来自测试夹具。保留句柄直到断言完成，避免把 PID 复用误判成残留。
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        assert!(!handle.is_null(), "{}", std::io::Error::last_os_error());
        // OpenProcess 成功返回当前调用方独占所有权的进程句柄。
        unsafe { OwnedHandle::from_raw_handle(handle) }
    }

    #[cfg(target_os = "linux")]
    fn open(pid: u32) -> std::os::fd::OwnedFd {
        use std::os::fd::{FromRawFd as _, OwnedFd};

        // 在关停前固定进程身份；pidfd 可区分已退出但尚未被 PID 1 回收的后代。
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // pidfd_open 成功返回新的独占文件描述符。
        unsafe { OwnedFd::from_raw_fd(fd as _) }
    }

    let mut fixture = FixtureHost::new("tree", ReloadMode::Serial).await;
    let (parent_pid, data) = fixture.message().await;
    let child_pid = data
        .strip_prefix("descendant:")
        .expect("夹具必须启动一个后代")
        .parse()
        .expect("有效的后代进程号");
    let handles = [open(parent_pid), open(child_pid)];
    fixture.host.shutdown().await;
    #[cfg(target_os = "linux")]
    for handle in handles {
        use std::os::fd::AsRawFd as _;

        let mut fd = libc::pollfd {
            fd: handle.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SIGKILL 送达后，后代仍可能需要少量时间完成退出。
        wait_for(|| unsafe { libc::poll(&mut fd, 1, 0) } == 1 && fd.revents & libc::POLLIN != 0)
            .await;
    }
    #[cfg(windows)]
    for handle in handles {
        let mut status = 0;
        // 仍持有有效句柄，且 status 指向有效的本地变量。
        assert_ne!(unsafe { GetExitCodeProcess(handle.as_raw_handle(), &mut status) }, 0);
        assert_ne!(status, STILL_ACTIVE as u32, "宿主关闭后不应残留插件进程或其后代");
    }
}
