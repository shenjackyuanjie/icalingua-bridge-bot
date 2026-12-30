//! 内存通道模拟控制面；工厂只创建测试处理器，不加载 DLL 或访问外部服务。
use std::{collections::VecDeque, future::pending};

use ica_ext_sdk::{
    ConnectionState, NewMessage, PluginToHost, Room, SdkError, ShutdownReason, Subscribe,
};

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Build {
    Old,
    New,
    Failed,
    Panic,
    Stuck,
    Duplicate,
}

#[derive(Default)]
struct Trace {
    lifecycle: Vec<(Build, &'static str)>,
    ready: Vec<(HostClient, HelloAck)>,
    messages: Vec<String>,
    snapshots: Vec<Option<u64>>,
    accepted: bool,
}

struct Probe(Build, Arc<Mutex<Trace>>);

#[ica_ext_sdk::async_trait]
impl PluginHandler for Probe {
    async fn on_ready(&self, host: HostClient, ack: HelloAck) {
        {
            let mut trace = self.1.lock().unwrap();
            trace.lifecycle.push((self.0, "ready"));
            trace.ready.push((host, ack));
        }
        if self.0 == Build::Panic {
            panic!("模拟候选初始化异常");
        }
    }

    fn register_services(&self, services: &mut ica_ext_sdk::Services) -> Result<(), &'static str> {
        services.provide(self.0)?;
        if self.0 == Build::Duplicate {
            services.provide(self.0)?;
        }
        Ok(())
    }

    fn startup_error(&self) -> Option<String> {
        (self.0 == Build::Failed).then(|| "模拟监听器启动失败".into())
    }

    async fn on_connection_state(&self, _: HostClient, state: ConnectionState) {
        tokio::task::yield_now().await;
        self.1
            .lock()
            .unwrap()
            .snapshots
            .push(Some(state.generation));
    }

    async fn on_rooms_updated(&self, _: HostClient, _: Vec<Room>) {
        self.1.lock().unwrap().snapshots.push(None);
    }

    async fn on_shutdown(&self, _: HostClient, _: Shutdown) {
        self.1.lock().unwrap().lifecycle.push((self.0, "stop"));
        if self.0 == Build::Stuck {
            pending::<()>().await;
        }
    }

    async fn on_message(&self, host: HostClient, msg: NewMessage) {
        if msg.content == "/upgrade" {
            let accepted = host.request_reload(None).await.is_ok();
            self.1.lock().unwrap().accepted = accepted;
        }
        if msg.content == "/slow" {
            self.1.lock().unwrap().messages.push(msg.content);
            pending::<()>().await;
            return;
        }
        self.1.lock().unwrap().messages.push(msg.content);
    }
}

struct Fixture {
    manager: Manager,
    host: HostClient,
    frames: mpsc::Receiver<Vec<u8>>,
    trace: Arc<Mutex<Trace>>,
}

impl Fixture {
    async fn start(mode: &str, builds: impl Into<VecDeque<Build>>) -> Self {
        let trace = Arc::new(Mutex::new(Trace::default()));
        let log = trace.clone();
        let queue = Mutex::new(builds.into());
        let load = Box::new(move || {
            let build = queue.lock().unwrap().pop_front().expect("意外的重复加载");
            let log = log.clone();
            let factory: Factory = Arc::new(move || {
                Ok((
                    PluginManifest {
                        id: "probe".into(),
                        name: format!("{build:?}"),
                        version: "test".into(),
                        subscribe: Subscribe {
                            commands: vec![String::new(), "/".into()],
                            connection_events: true,
                            rooms_events: true,
                            ..Default::default()
                        },
                    },
                    Arc::new(Probe(build, log.clone())),
                ))
            });
            Ok(factory)
        });
        let manager = Manager::new(vec![Unit {
            id: "probe".into(),
            enabled: true,
            allow_self_reload: true,
            drain_timeout_ms: 500,
            serial: mode == "serial",
            load,
        }]);
        let (host, frames) = HostClient::channel(16);
        let ack = serde_json::from_value(serde_json::json!({
            "client_id":"test", "admin_list":[], "rooms":[], "connection":ConnectionState::default()
        }))
        .unwrap();
        manager.start(host.clone(), ack).await;
        let mut fixture = Self {
            manager,
            host,
            frames,
            trace,
        };
        assert_eq!(fixture.report().await.entries[0].state, "active");
        fixture
    }

    async fn report(&mut self) -> SharedReport {
        let frame = timeout(Duration::from_secs(3), self.frames.recv())
            .await
            .unwrap()
            .unwrap();
        match serde_json::from_slice(&frame).unwrap() {
            PluginToHost::SharedReport(report) => report,
            _ => panic!("子插件不应向根宿主发出升级请求"),
        }
    }

    async fn command(&mut self, action: SharedAction) -> SharedReport {
        self.manager
            .control(
                self.host.clone(),
                SharedCommand {
                    req_id: 9,
                    id: "probe".into(),
                    action,
                },
            )
            .await;
        let report = self.report().await;
        assert_eq!(report.result.as_ref().unwrap().req_id, 9);
        report
    }

    async fn stop(&self) {
        self.manager
            .stop(
                self.host.clone(),
                Shutdown {
                    reason: ShutdownReason::HostExit,
                    grace_ms: 1000,
                },
            )
            .await;
    }
}

fn message(content: &str) -> NewMessage {
    NewMessage {
        content: content.into(),
        room_id: -1,
        msg_id: "test".into(),
        sender_id: 2,
        sender_name: String::new(),
        role: String::new(),
        time_ms: 0,
        is_from_self: false,
        is_admin: true,
        is_reply: false,
        reply_to: None,
        files: vec![],
    }
}

#[tokio::test]
async fn serial_failure_reconstructs_the_previous_build_with_a_fresh_scope() {
    use Build::{Failed, Old};
    let mut f = Fixture::start("serial", [Old, Failed]).await;
    let report = f.command(SharedAction::Reload).await;
    assert!(!report.result.unwrap().ok);
    assert_eq!(report.entries[0].state, "active");
    let handles: Vec<_> = {
        let trace = f.trace.lock().unwrap();
        assert_eq!(
            trace.lifecycle,
            [
                (Old, "ready"),
                (Old, "stop"),
                (Failed, "ready"),
                (Failed, "stop"),
                (Old, "ready")
            ]
        );
        trace.ready.iter().map(|(host, _)| host.clone()).collect()
    };
    for old in &handles[..2] {
        assert!(matches!(
            old.request_reload(None).await,
            Err(SdkError::Closed)
        ));
    }
    assert!(handles[2].scoped_reload_allowed());
    assert_eq!(*handles[2].service::<Build>("probe").unwrap(), Old);
    f.stop().await;
    assert!(matches!(
        handles[2].request_reload(None).await,
        Err(SdkError::Closed)
    ));
}

#[tokio::test]
async fn overlap_panic_preserves_routing_and_candidate_sees_current_snapshot() {
    use Build::{Old, Panic};
    let mut f = Fixture::start("overlap", [Old, Panic]).await;
    // 同一轮投递超过单代容量的快照，最后一次连接仍需先于所属房间抵达。
    for generation in 1..=80 {
        f.manager
            .dispatch(
                f.host.clone(),
                Event::ConnectionState(ConnectionState {
                    account: Some(42),
                    ready: true,
                    generation,
                    ..Default::default()
                }),
            )
            .await;
    }
    f.manager
        .dispatch(
            f.host.clone(),
            Event::RoomsUpdated {
                rooms: vec![Room {
                    room_id: -1,
                    room_name: "test".into(),
                    utime: 0,
                    unread_count: 0,
                    priority: 0,
                }],
            },
        )
        .await;
    let report = f.command(SharedAction::Reload).await;
    assert!(!report.result.unwrap().ok);
    assert_eq!(report.entries[0].name, "Old");
    f.manager
        .dispatch(f.host.clone(), Event::SharedSystem(message("/system")))
        .await;
    f.manager
        .dispatch(f.host.clone(), Event::NewMessage(message("other")))
        .await;
    f.manager
        .dispatch(f.host.clone(), Event::NewMessage(message("/business")))
        .await;
    f.stop().await;
    let trace = f.trace.lock().unwrap();
    assert_eq!(trace.messages, ["/business"]);
    assert!(trace.snapshots.ends_with(&[Some(80), None]));
    assert_eq!(
        trace.lifecycle,
        [
            (Old, "ready"),
            (Panic, "ready"),
            (Panic, "stop"),
            (Old, "stop")
        ]
    );
    let ack = &trace.ready[1].1;
    assert_eq!(ack.self_id, Some(42));
    assert_eq!(ack.rooms[0].room_id, -1);
}

#[tokio::test]
async fn self_reload_finishes_the_triggering_callback_without_reloading_the_root() {
    let mut f = Fixture::start("serial", [Build::Old, Build::New]).await;
    f.manager
        .dispatch(f.host.clone(), Event::NewMessage(message("/upgrade")))
        .await;
    let report = f.report().await;
    assert_eq!(report.entries[0].name, "New");
    assert!(report.result.is_none());
    assert!(f.trace.lock().unwrap().accepted);
    f.stop().await;
}

#[tokio::test]
async fn cancelled_event_does_not_quarantine_a_clean_shutdown() {
    let mut f = Fixture::start("serial", [Build::Old, Build::New]).await;
    f.manager
        .dispatch(f.host.clone(), Event::NewMessage(message("/slow")))
        .await;
    timeout(Duration::from_secs(2), async {
        while f.trace.lock().unwrap().messages.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let result = f.command(SharedAction::Reload).await;
    assert!(result.result.unwrap().ok);
    assert_eq!(result.entries[0].name, "New");
    f.stop().await;
}

#[tokio::test]
async fn timed_out_serial_listener_cannot_be_started_again() {
    let mut f = Fixture::start("serial", [Build::Stuck, Build::New]).await;
    let report = f.command(SharedAction::Reload).await;
    assert_eq!(report.entries[0].state, "failed");
    assert!(!report.result.unwrap().ok);
    assert!(!f.command(SharedAction::Enable).await.result.unwrap().ok);
    let stale = f.trace.lock().unwrap().ready[0].0.clone();
    assert!(matches!(
        stale.request_reload(None).await,
        Err(SdkError::Closed)
    ));
    f.stop().await;
    assert_eq!(f.trace.lock().unwrap().ready.len(), 1);
}

#[tokio::test]
async fn host_deadline_revokes_scope_even_when_worker_is_already_draining() {
    let f = Fixture::start("serial", [Build::Stuck]).await;
    let stale = f.trace.lock().unwrap().ready[0].0.clone();
    let stop = async {
        while f.trace.lock().unwrap().lifecycle.len() < 2 {
            tokio::task::yield_now().await;
        }
        f.manager
            .stop(
                f.host.clone(),
                Shutdown {
                    reason: ShutdownReason::HostExit,
                    grace_ms: 1,
                },
            )
            .await;
        assert!(!stale.scoped_reload_allowed());
    };
    let disable = f.manager.command(SharedCommand {
        id: "probe".into(),
        req_id: 11,
        action: SharedAction::Disable,
    });
    let (outcome, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(disable, stop)
    })
    .await
    .unwrap();
    assert!(outcome.is_err());
}

#[tokio::test]
async fn services_replace_with_route_and_failed_candidate_cannot_shadow_current_provider() {
    use Build::{Duplicate, New, Old};
    let mut f = Fixture::start("overlap", [Old, Duplicate, New]).await;
    let old = f.trace.lock().unwrap().ready[0].0.clone();
    let borrowed = old.service::<Build>("probe").unwrap();
    assert_eq!(*borrowed, Old);
    assert!(old.service::<Build>("other").is_none());
    assert!(!f.command(SharedAction::Reload).await.result.unwrap().ok);
    assert!(Arc::ptr_eq(
        &borrowed,
        &old.service::<Build>("probe").unwrap()
    ));
    assert!(f.command(SharedAction::Reload).await.result.unwrap().ok);
    let new = f.trace.lock().unwrap().ready.last().unwrap().0.clone();
    assert_eq!(*new.service::<Build>("probe").unwrap(), New);
    assert!(old.service::<Build>("probe").is_none());
    assert_eq!(*borrowed, Old);
    new.revoke();
    assert!(f.manager.core.service_snapshot().is_empty());
    assert!(f.command(SharedAction::Disable).await.result.unwrap().ok);
    assert!(new.service::<Build>("probe").is_none());
    f.stop().await;
}
