//! 共享管理回执与状态只属于当前进程；切换路由时一并丢弃，唤醒所有等待者。

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use ica_ext_sdk::{HostToPlugin, SharedAction, SharedCommand, SharedReport};
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::{ExtPluginError, ExtPluginState, ExtPluginSummary, Instance};

#[derive(Default)]
pub(super) struct SharedState {
    entries: BTreeMap<String, ExtPluginSummary>,
    last_id: u64,
    /// 命令等待可能先于 worker 结束；迟到的最终快照只接受一次，且不能越过新命令。
    awaiting_report: bool,
    pending: Option<oneshot::Sender<Result<bool, ExtPluginError>>>,
}

impl SharedState {
    pub(super) fn summary(
        &self,
        id: &str,
        phase: ExtPluginState,
        generation: Option<u64>,
    ) -> ExtPluginSummary {
        self.entries.get(id).cloned().unwrap_or_else(|| ExtPluginSummary {
            id: id.to_owned(),
            name: None,
            version: None,
            enabled: false,
            state: if phase == ExtPluginState::Active {
                ExtPluginState::Starting
            } else {
                phase
            },
            last_error: None,
            generation,
        })
    }
}

/// 超时或调用方被取消时撤销等待，不能删除新进程中相同编号的请求。
struct Pending<'a> {
    instance: &'a Instance,
    run: Arc<()>,
    req_id: u64,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let mut state = self.instance.state();
        if state.is_current(&self.run) && state.shared.last_id == self.req_id {
            state.shared.pending = None;
        }
    }
}

impl Instance {
    pub(super) fn matches_shared_ids<'a>(
        &self,
        ids: impl ExactSizeIterator<Item = &'a str>,
    ) -> bool {
        if ids.len() != self.shared_ids().len() {
            return false;
        }
        let actual: HashSet<_> = ids.collect();
        self.shared_ids().iter().all(|id| actual.contains(id.as_str()))
    }

    pub(in crate::ext) fn cancel_shared_commands(&self) { self.state().shared.pending = None; }

    pub(in crate::ext) async fn shared_command(
        &self,
        id: &str,
        action: SharedAction,
    ) -> Result<bool, ExtPluginError> {
        let (_pending, response) = {
            let mut state = self.state();
            if self.is_closing() {
                return Err(ExtPluginError::new("外部插件宿主正在关闭"));
            }
            let active =
                state.active.as_ref().ok_or_else(|| ExtPluginError::new("共享单元未运行"))?;
            // 一个共享进程按顺序执行管理命令，避免排空期间积压已超时的操作。
            if state.shared.pending.is_some() {
                return Err(ExtPluginError::new("共享单元管理命令繁忙"));
            }
            let req_id = state
                .shared
                .last_id
                .checked_add(1)
                .ok_or_else(|| ExtPluginError::new("共享命令编号已耗尽"))?;
            let run = active.run.clone();
            // 在路由锁内同步入队并登记回执，避免切代窗口；等待期间不占用管理锁。
            active
                .stdin
                .try_send(&HostToPlugin::SharedCommand(SharedCommand {
                    id: id.to_owned(),
                    action,
                    req_id,
                }))
                .map_err(|error| ExtPluginError::new(format!("共享命令未能入队：{error}")))?;
            let (tx, rx) = oneshot::channel();
            state.shared.last_id = req_id;
            state.shared.awaiting_report = true;
            state.shared.pending = Some(tx);
            (
                Pending {
                    instance: self,
                    run,
                    req_id,
                },
                rx,
            )
        };
        let limit = Duration::from_millis(self.grace_ms) + self.handshake_timeout;
        timeout(limit, response)
            .await
            .map_err(|_| ExtPluginError::new("共享命令等待超时，请用 /bot-ls 核对状态"))?
            .map_err(|_| ExtPluginError::new("共享单元已退出、换代或关闭"))?
    }

    pub(in crate::ext) fn shared_report(&self, run: &Arc<()>, report: SharedReport) {
        let mut state = self.state();
        if self.is_closing() || !state.is_current(run) || self.shared_ids().is_empty() {
            return;
        }
        if let Some(result) = &report.result {
            if !state.shared.awaiting_report || result.req_id != state.shared.last_id {
                return;
            }
            state.shared.awaiting_report = false;
        }
        // SDK 队列满时可发无快照的失败回执，不能覆盖最近的有效状态。
        let rejection =
            report.entries.is_empty() && report.result.as_ref().is_some_and(|result| !result.ok);
        if !rejection {
            if !self.matches_shared_ids(report.entries.iter().map(|entry| entry.id.as_str())) {
                tracing::warn!(plugin_id = %self.config.id, "共享状态报告的 ID 与配置不匹配");
                if report.result.is_some()
                    && let Some(tx) = state.shared.pending.take()
                {
                    let _ = tx.send(Err(ExtPluginError::new("共享状态报告的 ID 与配置不匹配")));
                }
                return;
            }
            let generation = state.active.as_ref().map(|active| active.candidate.generation);
            state.shared.entries = report
                .entries
                .into_iter()
                .map(|entry| {
                    let phase = match entry.state.as_str() {
                        "active" => ExtPluginState::Active,
                        "starting" => ExtPluginState::Starting,
                        "draining" => ExtPluginState::Draining,
                        "stopped" => ExtPluginState::Stopped,
                        _ => ExtPluginState::Failed,
                    };
                    (
                        entry.id.clone(),
                        ExtPluginSummary {
                            id: entry.id,
                            name: Some(entry.name),
                            enabled: entry.enabled,
                            state: phase,
                            version: None,
                            last_error: None,
                            generation,
                        },
                    )
                })
                .collect();
        }
        if let Some(result) = report.result
            && let Some(tx) = state.shared.pending.take()
        {
            let _ = tx.send(if result.ok {
                Ok(result.changed)
            } else {
                Err(ExtPluginError::new(result.error.unwrap_or_else(|| "共享命令失败".into())))
            });
        }
    }
}
