//! 监管单代进程。无论新消息路由是否已经切走，都维护旧代的动作通道。

use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use ica_ext_sdk::{LogLevel, PluginToHost};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use super::ExtHostServices;
use super::actions::ActionContext;
use super::lifecycle::Instance;
use super::process::{PluginChild, PluginProcess, PluginStdout};

const MAX_PENDING_ACTIONS: usize = 16;
const MAX_PLUGIN_LOG_BYTES: usize = 64 * 1024;

pub(super) struct Monitor {
    pub(super) id: String,
    pub(super) generation: u64,
    pub(super) instance: Weak<Instance>,
    pub(super) run: Arc<()>,
    pub(super) process: PluginProcess,
    pub(super) services: Arc<dyn ExtHostServices>,
    pub(super) force: watch::Receiver<bool>,
    pub(super) finished: watch::Sender<bool>,
    pub(super) write_timeout: Duration,
}

// 监管任务最终可能通过 exited 启动下一代。擦除 future 类型，让各代相互独立。
pub(super) fn run(monitor: Monitor) -> BoxFuture<'static, ()> {
    Box::pin(async move {
        let Monitor {
            id,
            generation,
            instance,
            run,
            process,
            services,
            force,
            finished,
            write_timeout,
        } = monitor;
        let PluginProcess {
            stdin,
            stdout,
            child,
        } = process;
        let context = ActionContext {
            plugin_id: id.clone(),
            instance: instance.clone(),
            run: run.clone(),
            stdin,
            services,
            write_timeout,
        };
        let description = observe(generation, stdout, child, context, force).await;
        tracing::debug!(plugin_id = %id, generation, %description, "外部插件进程已退出");
        // 先放行正在等待此进程的退场操作；退出通知需要获取同一个管理锁。
        let _ = finished.send(true);
        if let Some(instance) = instance.upgrade() {
            instance.exited(&run, description).await;
        }
    })
}

async fn observe(
    generation: u64,
    mut stdout: PluginStdout,
    mut child: PluginChild,
    context: ActionContext,
    mut force: watch::Receiver<bool>,
) -> String {
    let mut pending = FuturesUnordered::new();
    let mut exit: Option<(String, Instant)> = None;
    let failure = loop {
        let exit_deadline = exit.as_ref().map_or_else(Instant::now, |(_, deadline)| *deadline);
        tokio::select! {
            biased;
            _ = force.changed() => break "外部插件已强制终止".into(),
            result = child.wait(), if exit.is_none() => match result {
                Ok(status) => exit = Some((format!("外部插件退出：{status}"), Instant::now() + context.write_timeout)),
                Err(error) => break format!("等待外部插件退出失败：{error}"),
            },
            _ = sleep_until(exit_deadline), if exit.is_some() => break exit.take().expect("已观察到退出").0,
            Some(()) = pending.next(), if !pending.is_empty() => {},
            event = stdout.recv(), if pending.len() < MAX_PENDING_ACTIONS => match event {
                Ok(Some(PluginToHost::Hello(_))) => break "外部插件在握手后重复发送 hello".into(),
                Ok(Some(PluginToHost::Log { level, message })) => {
                    log_plugin_message(&context.plugin_id, generation, level, &message);
                }
                Ok(Some(PluginToHost::SharedReport(report))) => {
                    if let Some(instance) = context.instance.upgrade() {
                        instance.shared_report(&context.run, report);
                    }
                }
                Ok(Some(action)) => pending.push(context.execute(action)),
                Ok(None) => {
                    if let Some((description, _)) = exit.take() { return description; }
                    break "外部插件关闭了协议输出".into();
                }
                Err(error) => break format!("外部插件输出协议错误：{error}"),
            },
        }
    };
    drop(pending);
    if let Err(error) = child.kill().await {
        tracing::warn!(plugin_id = %context.plugin_id, %error, "终止外部插件时出错");
    }
    failure
}

fn prepare_plugin_log(message: &str, max_bytes: usize) -> (&str, bool) {
    let trimmed = message.trim_end_matches(['\r', '\n']);
    if trimmed.len() <= max_bytes {
        return (trimmed, false);
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    (&trimmed[..end], true)
}

fn log_plugin_message(id: &str, generation: u64, level: LogLevel, message: &str) {
    let (body, truncated) = prepare_plugin_log(message, MAX_PLUGIN_LOG_BYTES);
    match (level, truncated) {
        (LogLevel::Debug, false) => tracing::debug!(generation, "[{id}] {body}"),
        (LogLevel::Info, false) => tracing::info!(generation, "[{id}] {body}"),
        (LogLevel::Warn, false) => tracing::warn!(generation, "[{id}] {body}"),
        (LogLevel::Error, false) => tracing::error!(generation, "[{id}] {body}"),
        (LogLevel::Debug, true) => tracing::debug!(generation, truncated = true, "[{id}] {body}"),
        (LogLevel::Info, true) => tracing::info!(generation, truncated = true, "[{id}] {body}"),
        (LogLevel::Warn, true) => tracing::warn!(generation, truncated = true, "[{id}] {body}"),
        (LogLevel::Error, true) => tracing::error!(generation, truncated = true, "[{id}] {body}"),
    }
}

#[cfg(test)]
mod tests {
    use super::prepare_plugin_log;

    #[test]
    fn plugin_log_preserves_newlines_and_ansi_and_truncates_utf8_safely() {
        let raw = "\x1b[32mHTTP server started\x1b[0m\n  main: -100\r\n  dev: -200\r\n";
        assert_eq!(
            prepare_plugin_log(raw, 1024),
            ("\x1b[32mHTTP server started\x1b[0m\n  main: -100\r\n  dev: -200", false)
        );
        assert_eq!(prepare_plugin_log("中文日志", 4), ("中", true));
    }
}
