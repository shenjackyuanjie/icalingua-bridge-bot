//! Icalingua、Tailchat 和配置加载错误类型。

use pyo3::PyErr;
use std::error::Error;
use std::fmt::{Display, Formatter};

#[derive(Debug)]
pub enum IcaError {
    /// Socket IO 链接错误
    SocketIoError(rust_socketio::Error),
    /// 登录失败
    LoginFailed(String),
    /// bridge 明确拒绝鉴权，不能通过重连恢复。
    AuthFailed(String),
    /// bridge 报告致命错误，不能通过重连恢复。
    Fatal(String),
    /// ICA 连接重试次数已经耗尽。
    ReconnectExhausted { attempts: usize, last_error: String },
    /// 群成员接口只接受负数群聊房间 ID。
    InvalidGroupRoomId(i64),
    /// 群成员请求在期限内没有收到 ACK。
    GroupMembersTimeout(i64),
    /// 群成员 ACK 无法按 Bridge 契约解析。
    InvalidGroupMembersResponse(String),
}

#[derive(Debug)]
pub enum TailchatError {
    /// Socket IO 链接错误
    SocketIoError(rust_socketio::Error),
    /// reqwest 相关错误
    ReqwestError(reqwest::Error),
    /// 登录失败
    LoginFailed(String),
}

#[derive(Debug)]
pub enum PyPluginInitError {
    /// 找不到初始化函数
    NoOnloadFunc,
    /// 找不到 manifest 定义
    NoManifest,
    /// manifest 类型错误
    ManifestTypeMismatch(String),
    /// 找不到插件文件
    PluginNotFound,
    /// 插件文件读取错误
    ReadPluginFaild(std::io::Error),
    /// 插件配置文件是文件夹
    PluginCfgIsDir(String),
    /// 插件配置文件读取错误
    ReadPluginCfgFaild(std::io::Error),
    /// 插件配置文件 toml 解析错误
    PluginConfigParseError(toml::de::Error),
    /// 写入插件配置文件默认内容错误
    WritePluginDefaultCfgFaild(std::io::Error),
    /// onload 函数返回了 err
    OnloadFailed(pyo3::PyErr),
    /// onunload 函数返回了 err
    OnUnloadFailed(pyo3::PyErr),
    /// 出现了 pyerror
    PyError(pyo3::PyErr),
    /// 插件生命周期协调失败。
    Lifecycle(String),
}

impl From<rust_socketio::Error> for IcaError {
    fn from(e: rust_socketio::Error) -> Self { IcaError::SocketIoError(e) }
}

impl From<rust_socketio::Error> for TailchatError {
    fn from(e: rust_socketio::Error) -> Self { TailchatError::SocketIoError(e) }
}

impl From<reqwest::Error> for TailchatError {
    fn from(e: reqwest::Error) -> Self { TailchatError::ReqwestError(e) }
}

impl From<pyo3::PyErr> for PyPluginInitError {
    fn from(value: PyErr) -> Self { PyPluginInitError::PyError(value) }
}

impl From<std::io::Error> for PyPluginInitError {
    fn from(value: std::io::Error) -> Self { PyPluginInitError::ReadPluginFaild(value) }
}

impl Display for IcaError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            IcaError::SocketIoError(e) => write!(f, "Socket IO 链接错误: {e}"),
            IcaError::LoginFailed(e) => write!(f, "登录失败: {e}"),
            IcaError::AuthFailed(e) => write!(f, "ICA 鉴权失败: {e}"),
            IcaError::Fatal(e) => write!(f, "ICA bridge 致命错误: {e}"),
            IcaError::ReconnectExhausted {
                attempts,
                last_error,
            } => write!(f, "ICA 重连已耗尽（{attempts} 次）: {last_error}"),
            IcaError::InvalidGroupRoomId(room_id) => {
                write!(f, "群成员查询只接受负数群聊 room_id，收到 {room_id}")
            }
            IcaError::GroupMembersTimeout(room_id) => {
                write!(f, "群 {room_id} 的成员列表 ACK 等待超时")
            }
            IcaError::InvalidGroupMembersResponse(message) => {
                write!(f, "群成员列表 ACK 解析失败: {message}")
            }
        }
    }
}

impl Display for TailchatError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            TailchatError::SocketIoError(e) => write!(f, "Socket IO 链接错误: {e}"),
            TailchatError::ReqwestError(e) => write!(f, "Reqwest 错误: {e}"),
            TailchatError::LoginFailed(e) => write!(f, "登录失败: {e}"),
        }
    }
}

impl Error for IcaError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            IcaError::SocketIoError(e) => Some(e),
            IcaError::LoginFailed(_)
            | IcaError::AuthFailed(_)
            | IcaError::Fatal(_)
            | IcaError::ReconnectExhausted { .. }
            | IcaError::InvalidGroupRoomId(_)
            | IcaError::GroupMembersTimeout(_)
            | IcaError::InvalidGroupMembersResponse(_) => None,
        }
    }
}

impl Error for TailchatError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            TailchatError::SocketIoError(e) => Some(e),
            TailchatError::ReqwestError(e) => Some(e),
            TailchatError::LoginFailed(_) => None,
        }
    }
}

impl Error for PyPluginInitError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            PyPluginInitError::NoOnloadFunc
            | PyPluginInitError::NoManifest
            | PyPluginInitError::ManifestTypeMismatch(_)
            | PyPluginInitError::PluginNotFound
            | PyPluginInitError::PluginCfgIsDir(_)
            | PyPluginInitError::Lifecycle(_) => None,
            PyPluginInitError::ReadPluginFaild(e)
            | PyPluginInitError::ReadPluginCfgFaild(e)
            | PyPluginInitError::WritePluginDefaultCfgFaild(e) => Some(e),
            PyPluginInitError::PluginConfigParseError(e) => Some(e),
            PyPluginInitError::PyError(e)
            | PyPluginInitError::OnloadFailed(e)
            | PyPluginInitError::OnUnloadFailed(e) => Some(e),
        }
    }
}

impl From<PyPluginInitError> for PyErr {
    fn from(value: PyPluginInitError) -> Self {
        pyo3::exceptions::PySystemError::new_err(value.to_string())
    }
}
