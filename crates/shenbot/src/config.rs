//! 机器人、Icalingua、Tailchat 和 Python 插件配置模型。

use std::env;
use std::fs;

use colored::Colorize;
use serde::Deserialize;
use toml::from_str;

use crate::data_struct::{ica, tailchat};

/// Icalingua bot 的配置
#[derive(Debug, Clone, Deserialize)]
pub struct IcaConfig {
    /// icalingua 私钥
    pub private_key: String,
    /// icalingua 服务器地址
    pub host: String,
    /// bot 的 qq
    pub self_id: ica::UserId,
    /// 提醒的房间
    #[serde(default = "default_empty_i64_vec")]
    pub notice_room: Vec<ica::RoomId>,
    /// 是否提醒
    #[serde(default = "default_false")]
    pub notice_start: bool,
    /// 管理员列表
    #[serde(default = "default_empty_i64_vec")]
    pub admin_list: Vec<ica::UserId>,
    /// 过滤列表
    #[serde(default = "default_empty_i64_vec")]
    pub filter_list: Vec<ica::UserId>,
    /// 未配置则不限制；配置时只在列出的房间处理实时消息或发送宿主和外部插件消息。
    pub allow_rooms: Option<Vec<ica::RoomId>>,
}

impl IcaConfig {
    pub fn allows_room(&self, id: ica::RoomId) -> bool {
        self.allow_rooms.as_ref().is_none_or(|rooms| rooms.contains(&id))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TailchatConfig {
    /// 服务器地址
    pub host: String,
    /// 机器人 App ID
    pub app_id: String,
    /// 机器人 App Secret
    pub app_secret: String,
    /// 提醒的房间
    pub notice_room: Vec<(tailchat::GroupId, tailchat::ConverseId)>,
    /// 是否提醒
    #[serde(default = "default_false")]
    pub notice_start: bool,
    /// 管理员列表
    #[serde(default = "default_empty_str_vec")]
    pub admin_list: Vec<tailchat::UserId>,
    /// 过滤列表
    #[serde(default = "default_empty_str_vec")]
    pub filter_list: Vec<tailchat::UserId>,
}

/// 返回默认插件目录。
fn default_plugin_path() -> String { "./plugins".to_string() }
/// 返回默认配置目录。
fn default_config_path() -> String { "./config".to_string() }

#[derive(Debug, Clone, Deserialize)]
pub struct PyConfig {
    /// 插件路径
    #[serde(default = "default_plugin_path")]
    pub plugin_path: String,
    /// 配置文件夹路径
    #[serde(default = "default_config_path")]
    pub config_path: String,
    #[serde(default = "default_concurrent_hooks")]
    pub max_concurrent_hooks: usize,
    #[serde(default = "default_concurrent_hooks_per_plugin")]
    pub max_concurrent_hooks_per_plugin: usize,
    #[serde(default = "default_inflight_hooks")]
    pub max_inflight_hooks: usize,
    #[serde(default = "default_inflight_hooks_per_plugin")]
    pub max_inflight_hooks_per_plugin: usize,
    #[serde(default = "default_reload_interval_ms")]
    pub reload_interval_ms: u64,
}

fn default_concurrent_hooks() -> usize { 32 }
fn default_concurrent_hooks_per_plugin() -> usize { 8 }
fn default_inflight_hooks() -> usize { 1024 }
fn default_inflight_hooks_per_plugin() -> usize { 128 }
fn default_reload_interval_ms() -> u64 { 1000 }

impl Default for PyConfig {
    fn default() -> Self {
        Self {
            plugin_path: default_plugin_path(),
            config_path: default_config_path(),
            max_concurrent_hooks: 32,
            max_concurrent_hooks_per_plugin: 8,
            max_inflight_hooks: 1024,
            max_inflight_hooks_per_plugin: 128,
            reload_interval_ms: 1000,
        }
    }
}

impl PyConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.reload_interval_ms > 0, "py.reload_interval_ms 必须为正");
        let limits = [
            self.max_concurrent_hooks,
            self.max_concurrent_hooks_per_plugin,
            self.max_inflight_hooks,
            self.max_inflight_hooks_per_plugin,
        ];
        anyhow::ensure!(
            limits.iter().all(|n| *n > 0 && *n <= tokio::sync::Semaphore::MAX_PERMITS),
            "Python hook 上限必须为正且不超过 Semaphore 容量"
        );
        anyhow::ensure!(
            self.max_concurrent_hooks_per_plugin <= self.max_concurrent_hooks
                && self.max_inflight_hooks_per_plugin <= self.max_inflight_hooks,
            "单插件上限不能超过全局上限"
        );
        anyhow::ensure!(
            self.max_inflight_hooks >= self.max_concurrent_hooks
                && self.max_inflight_hooks_per_plugin >= self.max_concurrent_hooks_per_plugin,
            "在途上限不能低于执行上限"
        );
        Ok(())
    }
}

/// 返回默认的空整数列表。
fn default_empty_i64_vec() -> Vec<i64> { Vec::new() }
/// 返回默认的空字符串列表。
fn default_empty_str_vec() -> Vec<String> { Vec::new() }
/// 返回布尔默认值 false。
fn default_false() -> bool { false }

/// 主配置
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BotConfig {
    /// 是否启用 icalingua
    #[serde(default = "default_false")]
    pub enable_ica: bool,
    /// Ica 配置
    pub ica: Option<IcaConfig>,

    /// 是否启用 Tailchat
    #[serde(default = "default_false")]
    pub enable_tailchat: bool,
    /// Tailchat 配置
    pub tailchat: Option<TailchatConfig>,

    /// 是否启用 Python 插件
    #[serde(default = "default_false")]
    pub enable_py: bool,
    /// Python 插件配置
    pub py: Option<PyConfig>,
}

impl BotConfig {
    /// 创建并初始化对应的数据结构。
    pub fn new_from_path(config_file_path: String) -> Self {
        // try read config from file
        let config = fs::read_to_string(&config_file_path).expect("Failed to read config file");
        let table = from_str::<toml::Table>(&config)
            .unwrap_or_else(|e| panic!("读取配置 {config_file_path} 失败：{}", e.message()));
        if table.get("enable_ext").and_then(toml::Value::as_bool) == Some(true) {
            panic!("外部进程插件已移除，请移除 enable_ext 并使用带 --plugins 的原生版 shenbot");
        }
        let ret: Self = table.try_into().unwrap_or_else(|e: toml::de::Error| {
            panic!("配置 {config_file_path} 无效：{}", e.message())
        });
        ret
    }
    /// 创建并初始化对应的数据结构。
    pub fn new_from_cli() -> Self {
        // let config_file_path = env::args().nth(1).expect("No config path given");
        // -c <config_file_path>
        let mut config_file_path = "./config.toml".to_string();
        let mut args = env::args();
        while let Some(arg) = args.next() {
            if arg == "-c" {
                config_file_path = args.next().unwrap_or_else(|| {
                    panic!("{}", "No config path given\nUsage: -c <config_file_path>".red())
                });
                break;
            }
        }
        Self::new_from_path(config_file_path)
    }

    /// 检查是否启用 ica
    pub fn check_ica(&self) -> bool { self.enable_ica }

    /// 检查是否启用 Tailchat
    pub fn check_tailchat(&self) -> bool { self.enable_tailchat }

    /// 检查是否启用 Python 插件
    pub fn check_py(&self) -> bool { self.enable_py }

    /// 返回 Icalingua 配置。
    pub fn ica(&self) -> &IcaConfig { self.ica.as_ref().expect("No ica config found") }
    /// 返回 Tailchat 配置。
    pub fn tailchat(&self) -> &TailchatConfig {
        self.tailchat.as_ref().expect("No tailchat config found")
    }
    /// 返回 Python 插件配置。
    pub fn py(&self) -> &PyConfig { self.py.as_ref().expect("No py config found") }
}
