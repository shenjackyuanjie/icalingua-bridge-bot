//! 单次 Bot 运行实例拥有的配置、状态及网络资源。
use crate::{
    builtin::{BuiltinBackend, ExpectedAccount},
    config::BotConfig,
    ica::connection::Connection,
    status,
};
use rust_socketio::asynchronous::Client;
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, OnceLock, RwLock},
    time::SystemTime,
};

#[derive(Clone)]
pub(crate) struct StartupIdentity {
    time: SystemTime,
    client_id: String,
}

impl StartupIdentity {
    fn new(time: SystemTime) -> Self {
        let mut hasher = DefaultHasher::new();
        time.hash(&mut hasher);
        Self {
            time,
            client_id: format!("{:06}", hasher.finish() % 1_000_000),
        }
    }

    pub(crate) fn time(&self) -> SystemTime { self.time }
    pub(crate) fn client_id(&self) -> &str { &self.client_id }
}

/// 供 CLI 帮助和旧读取入口使用；由 CLI 显式传给它创建的运行实例。
pub(crate) fn process_startup() -> &'static StartupIdentity {
    static STARTUP: OnceLock<StartupIdentity> = OnceLock::new();
    STARTUP.get_or_init(|| StartupIdentity::new(SystemTime::now()))
}

pub struct BotContext {
    pub config: BotConfig,
    pub runtime: tokio::runtime::Handle,
    pub http: reqwest::Client,
    startup: StartupIdentity,
    pub(crate) ica_connection: Connection<Client>,
    pub(crate) expected_account: ExpectedAccount,
    pub(crate) builtin: BuiltinBackend,
    ica: RwLock<status::ica::MainStatus>,
    tailchat: RwLock<status::tailchat::MainStatus>,
}

impl BotContext {
    pub fn new(config: BotConfig, runtime: tokio::runtime::Handle) -> anyhow::Result<Arc<Self>> {
        Self::with_startup(config, runtime, StartupIdentity::new(SystemTime::now()))
    }

    pub(crate) fn with_startup(
        config: BotConfig,
        runtime: tokio::runtime::Handle,
        startup: StartupIdentity,
    ) -> anyhow::Result<Arc<Self>> {
        anyhow::ensure!(!config.enable_ica || config.ica.is_some(), "启用 ICA 时必须配置 ica");
        anyhow::ensure!(
            !config.enable_tailchat || config.tailchat.is_some(),
            "启用 Tailchat 时必须配置 tailchat"
        );
        anyhow::ensure!(!config.enable_py || config.py.is_some(), "启用 Python 时必须配置 py");
        if let Some(py) = &config.py {
            py.validate()?;
        }
        let ica = status::ica::MainStatus {
            enable: config.enable_ica,
            ..Default::default()
        };
        let tailchat = status::tailchat::MainStatus {
            enable: config.enable_tailchat,
            ..Default::default()
        };
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        Ok(Self::from_parts(config, runtime, http, startup, ica, tailchat))
    }

    fn from_parts(
        config: BotConfig,
        runtime: tokio::runtime::Handle,
        http: reqwest::Client,
        startup: StartupIdentity,
        ica: status::ica::MainStatus,
        tailchat: status::tailchat::MainStatus,
    ) -> Arc<Self> {
        Arc::new_cyclic(|context| Self {
            builtin: BuiltinBackend::new(context.clone()),
            expected_account: ExpectedAccount::new(config.ica.as_ref().map(|ica| ica.self_id)),
            config,
            runtime,
            http,
            startup,
            ica_connection: Connection::default(),
            ica: RwLock::new(ica),
            tailchat: RwLock::new(tailchat),
        })
    }

    #[cfg(test)]
    pub fn new_with_http_client(
        config: BotConfig,
        runtime: tokio::runtime::Handle,
        http: reqwest::Client,
    ) -> anyhow::Result<Arc<Self>> {
        let context = Self::new(config, runtime)?;
        Ok(Self::from_parts(
            context.config.clone(),
            context.runtime.clone(),
            http,
            context.startup.clone(),
            context.read_ica(Clone::clone),
            context.read_tailchat(Clone::clone),
        ))
    }
    pub fn startup_time(&self) -> SystemTime { self.startup.time() }
    pub fn client_id(&self) -> &str { self.startup.client_id() }
    pub fn version_str(&self) -> String { crate::version_for(self.client_id()) }

    pub fn read_ica<T>(&self, read: impl FnOnce(&status::ica::MainStatus) -> T) -> T {
        read(&self.ica.read().expect("ICA 状态锁被污染"))
    }
    pub fn update_ica<T>(&self, update: impl FnOnce(&mut status::ica::MainStatus) -> T) -> T {
        update(&mut self.ica.write().expect("ICA 状态锁被污染"))
    }
    pub fn read_tailchat<T>(&self, read: impl FnOnce(&status::tailchat::MainStatus) -> T) -> T {
        read(&self.tailchat.read().expect("Tailchat 状态锁被污染"))
    }
    pub fn update_tailchat(&self, status: status::tailchat::MainStatus) {
        *self.tailchat.write().expect("Tailchat 状态锁被污染") = status;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_services_isolate_concurrent_cache_updates_by_run_room_and_account() {
        use crate::{
            builtin::{
                MessageCacheService, MessageService, PermissionService, RoomService, StatusService,
            },
            config::IcaConfig,
        };
        use ica_ext_sdk::{HostClient, HostServices};

        struct NoNetwork;
        impl HostServices for NoNetwork {}
        let config = BotConfig {
            enable_ica: true,
            ica: Some(IcaConfig {
                private_key: String::new(),
                host: String::new(),
                self_id: 10001,
                notice_room: vec![],
                notice_start: false,
                admin_list: vec![77],
                filter_list: vec![78],
                allow_rooms: Some(vec![1, i64::MIN]),
            }),
            ..Default::default()
        };
        let first = BotContext::new(config, tokio::runtime::Handle::current()).unwrap();
        let second =
            BotContext::new(BotConfig::default(), tokio::runtime::Handle::current()).unwrap();
        let session = first.ica_connection.begin();
        let generation = session.generation;
        let mut workers = Vec::new();
        for id in 0..16 {
            let context = first.clone();
            workers.push(tokio::spawn(async move {
                let msg = crate::ica::event_state::decode_add_message(
                    &serde_json::json!({"roomId":1,"message":{"_id":id.to_string(),"senderId":77}}),
                )
                .unwrap();
                assert!(context.builtin.cache.record_live(generation, &msg));
            }));
        }
        for worker in workers {
            worker.await.unwrap();
        }
        let exports = first.builtin.services();
        let client = HostClient::new(Arc::new(NoNetwork)).scoped_with_services(
            "consumer".into(),
            None,
            move || exports.clone(),
        );
        let permission = client.service::<PermissionService>("builtin.permission").unwrap();
        let message = client.service::<MessageService>("builtin.message").unwrap();
        let rooms = client.service::<RoomService>("builtin.room").unwrap();
        let status = client.service::<StatusService>("builtin.status").unwrap();
        let cache = client.service::<MessageCacheService>("builtin.cache").unwrap();
        assert!(permission.check_room(1).is_ok());
        assert!(permission.check_room(i64::MIN).is_err());
        assert!(second.builtin.permission.check_room(1).is_err());
        assert!(second.builtin.permission.current_client(None).is_err());
        let filtered = crate::ica::event_state::decode_add_message(
            &serde_json::json!({"roomId":1,"message":{"_id":"filtered","senderId":78}}),
        )
        .unwrap();
        assert!(!cache.record_live(generation, &filtered));
        let count = status.query_host_status().unwrap().loaded_messages_count;
        assert_eq!(count, 16);
        let loaded = cache.get_loaded_messages(1, 20).unwrap();
        assert_eq!(loaded.len() as u64, count);
        assert!(loaded.iter().all(|msg| msg.is_admin));
        assert!(cache.get_loaded_messages(2, 20).is_err());
        assert_eq!(second.builtin.status.query_host_status().unwrap().loaded_messages_count, 0);
        first.update_ica(|s| {
            s.online_status.qqid = 10001;
            s.update_online_status(status::ica::OnlineData {
                qqid: 20002,
                ..Default::default()
            });
        });
        assert!(cache.get_loaded_messages(1, 20).is_err());
        assert_eq!(status.query_host_status().unwrap().loaded_messages_count, 0);
        drop(first);
        assert!(status.query_host_status().is_err(), "插件持有的服务不应延长宿主生命周期");
        assert!(permission.check_room(1).is_err());
        assert!(rooms.rooms().is_empty());
        let action = ica_ext_sdk::SendMessage {
            room_id: 1,
            text: Some("宿主已释放".into()),
            ..Default::default()
        };
        assert!(message.send_message(action).await.is_err());
    }
    #[tokio::test]
    async fn invalid_capacity_combinations_fail_before_starting_backends() {
        let base = crate::config::PyConfig::default();
        for py in [
            crate::config::PyConfig {
                max_inflight_hooks: 0,
                ..base.clone()
            },
            crate::config::PyConfig {
                max_concurrent_hooks: 2048,
                ..base.clone()
            },
            crate::config::PyConfig {
                max_concurrent_hooks_per_plugin: 64,
                ..base.clone()
            },
            crate::config::PyConfig {
                max_inflight_hooks_per_plugin: 2048,
                ..base.clone()
            },
            crate::config::PyConfig {
                reload_interval_ms: 0,
                ..base
            },
        ] {
            let config = BotConfig {
                py: Some(py),
                ..Default::default()
            };
            assert!(BotContext::new(config, tokio::runtime::Handle::current()).is_err());
        }
    }
}
