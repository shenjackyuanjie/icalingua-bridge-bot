//! 进程内插件接口与宿主服务。
pub mod commands;
pub mod protocol;
mod runtime;
pub use async_trait::async_trait;
pub use protocol::*;
pub use runtime::{
    Event, HostClient, HostServices, MAX_EVENTS, PluginHandler, PluginManifest, Services, Snapshots,
};

#[derive(Debug)]
pub enum SdkError {
    /// 作用域已撤销或等待超时；不得自动重发已提交的动作。
    Closed,
    Rejected(String),
}
impl std::fmt::Display for SdkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => f.write_str("插件已退场或动作超时"),
            Self::Rejected(message) => write!(f, "宿主拒绝动作：{message}"),
        }
    }
}
impl std::error::Error for SdkError {}
