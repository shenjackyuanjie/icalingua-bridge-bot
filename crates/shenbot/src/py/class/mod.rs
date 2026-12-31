//! Python 插件可访问的配置、消息、清单和调度类型集合。

/// 加载 `config` 子模块。
pub mod config;
/// 加载 `ica` 子模块。
pub mod ica;
pub mod ica_connection;
/// 加载 `manifest` 子模块。
pub mod manifest;
/// 加载 `schedule` 子模块。
pub mod schedule;
/// 加载 `tailchat` 子模块。
pub mod tailchat;

use pyo3::{
    Bound, PyResult, Python,
    exceptions::PyRuntimeError,
    pyfunction, pymodule,
    types::{PyModule, PyModuleMethods},
    wrap_pyfunction,
};
use tracing::{Level, event};

use crate::py::{binding::RuntimeBinding, storage};

pub(super) fn sync_status_from_file(binding: &RuntimeBinding, py: Python<'_>) -> PyResult<()> {
    binding
        .with_host(py, |host| host.context.runtime.block_on(storage::sync_status_from_file(host)))?
        .map_err(|error| PyRuntimeError::new_err(error.to_string()))
}

pub(super) fn sync_status_to_file(binding: &RuntimeBinding, py: Python<'_>) -> PyResult<()> {
    binding
        .with_host(py, |host| host.context.runtime.block_on(storage::sync_status_to_file(host)))?
        .map_err(|error| PyRuntimeError::new_err(error.to_string()))
}

pub(super) fn set_plugin_status(
    binding: &RuntimeBinding,
    py: Python<'_>,
    plugin_name: &str,
    status: bool,
) -> PyResult<()> {
    binding
        .with_host(py, |host| {
            host.context
                .runtime
                .block_on(storage::set_plugin_status(host, plugin_name, status))
        })?
        .map_err(|error| PyRuntimeError::new_err(error.to_string()))
}

pub(super) fn get_plugin_status(
    binding: &RuntimeBinding,
    py: Python<'_>,
    plugin_name: &str,
) -> Option<bool> {
    binding
        .with_host(py, |host| host.storage.blocking_lock().get_status(plugin_name))
        .ok()
        .flatten()
}

pub(super) fn reload_plugin(binding: &RuntimeBinding, py: Python<'_>, plugin_name: &str) -> bool {
    binding
        .with_host(py, |host| {
            host.context.runtime.block_on(storage::reload_plugin(host, plugin_name)).is_ok()
        })
        .unwrap_or(false)
}

#[pyfunction]
#[pyo3(name = "python_plugin_path")]
/// 返回 Python 插件目录。
fn python_plugin_path(py: Python<'_>) -> PyResult<String> {
    Ok(RuntimeBinding::from_module(py)?.context.config.py().plugin_path.clone())
}

#[pyfunction]
#[pyo3(name = "python_config_path")]
/// 返回 Python 插件配置目录。
fn python_config_path(py: Python<'_>) -> PyResult<String> {
    Ok(RuntimeBinding::from_module(py)?.context.config.py().config_path.clone())
}

#[pyfunction]
#[pyo3(name = "debug")]
/// 向宿主日志输出调试信息，等同 IcaClient.debug。
fn debug(message: String) {
    event!(Level::DEBUG, "{}", message);
}

#[pyfunction]
#[pyo3(name = "info")]
/// 向宿主日志输出普通信息，等同 IcaClient.info。
fn info(message: String) {
    event!(Level::INFO, "{}", message);
}

#[pyfunction]
#[pyo3(name = "warn")]
/// 向宿主日志输出警告信息，等同 IcaClient.warn。
fn warn(message: String) {
    event!(Level::WARN, "{}", message);
}

/// Rust 侧向 Python 侧提供的 api
#[pymodule]
#[pyo3(name = "shenbot_api")]
fn rs_api_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("__version__", crate::VERSION)?;
    m.add("_version_", crate::VERSION)?;
    m.add("_ica_version_", crate::ICA_VERSION)?;
    m.add("_tailchat_version_", crate::TAILCHAT_VERSION)?;
    m.add_function(wrap_pyfunction!(python_plugin_path, m)?)?;
    m.add_function(wrap_pyfunction!(python_config_path, m)?)?;
    m.add_function(wrap_pyfunction!(ica_connection::watch_ica_connection, m)?)?;
    m.add_function(wrap_pyfunction!(debug, m)?)?;
    m.add_function(wrap_pyfunction!(info, m)?)?;
    m.add_function(wrap_pyfunction!(warn, m)?)?;
    m.add_class::<ica_connection::IcaConnectionStatePy>()?;
    m.add_class::<ica_connection::IcaConnectionWatchPy>()?;
    m.add_class::<config::ConfigStoragePy>()?;
    m.add_class::<manifest::PluginManifestPy>()?;
    m.add_class::<schedule::SchedulerPy>()?;
    // ica define
    m.add_class::<ica::NewMessagePy>()?;
    m.add_class::<ica::DeleteMessagePy>()?;
    m.add_class::<ica::SendMessagePy>()?;
    m.add_class::<ica::IcaRoomPy>()?;
    m.add_class::<ica::IcaGroupMemberPy>()?;
    m.add_class::<ica::IcaStatusPy>()?;
    // tailchat define
    m.add_class::<tailchat::TailchatReceiveMessagePy>()?;
    m.add_class::<tailchat::TailchatSendingMessagePy>()?;
    m.add_class::<tailchat::TailchatClientPy>()?;

    Ok(())
}

/// 在 python 初始化之前注册所有需要的类
///
/// WARNING: 这个函数需要在 Python 初始化之前调用，否则会导致报错
pub fn regist_class() {
    event!(Level::INFO, "向 Python 注册 Rust 侧模块/函数");
    unsafe {
        pyo3::ffi::PyImport_AppendInittab(
            rs_api_module::__PYO3_NAME.as_ptr(),
            Some(rs_api_module::__pyo3_init),
        );
    }

    event!(Level::INFO, "注册完成");
}
