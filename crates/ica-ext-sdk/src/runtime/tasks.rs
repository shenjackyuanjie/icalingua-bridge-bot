//! 每次挂载单独持有后台任务；接纳和封口在同一把短锁下完成。
use super::{HostClient, SdkError};
use std::sync::Mutex;
use tokio::task::JoinSet;

pub(super) struct Tasks(Mutex<Option<JoinSet<()>>>);

impl Default for Tasks {
    fn default() -> Self {
        Self(Mutex::new(Some(JoinSet::new())))
    }
}

impl Tasks {
    pub(super) fn take(&self) -> Option<JoinSet<()>> {
        self.0.lock().unwrap().take()
    }
}

impl HostClient {
    /// 注册本代的可取消任务。撤销时中止；需要持久化或排空的工作仍由 on_shutdown 显式收尾。
    pub fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) -> Result<(), SdkError> {
        let mut slot = self.tasks.0.lock().unwrap();
        self.check_open(&self.inner.pending.lock().unwrap())?;
        let tasks = slot.as_mut().ok_or(SdkError::Closed)?;
        while tasks.try_join_next().is_some() {}
        tasks.spawn(task);
        Ok(())
    }

    /// 由运行核心在退场时调用一次：先封口，再取消并等待后台任务，不持锁跨 await。
    #[doc(hidden)]
    pub async fn stop_tasks(&self) {
        if let Some(mut tasks) = self.tasks.take() {
            tasks.shutdown().await;
        }
    }
}
