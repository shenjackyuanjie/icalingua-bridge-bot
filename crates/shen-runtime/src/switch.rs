//! 单元换代顺序。调用方持有管理操作的独占权，完成候选预检后再进入这里。

use std::pin::Pin;

type Step<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `suspend` 摘除并排空旧代，成功后才交出回退凭据；没有旧代时返回 `None`。
/// `activate` 只在候选就绪后切换路由，返回被替换的旧代，失败时自行清理候选。
/// 回退只恢复服务，不把原来的升级失败报告为成功。
pub async fn replace<B, Old, Fallback, E>(
    backend: &mut B,
    serial: bool,
    suspend: impl FnOnce(&mut B) -> Step<'_, Result<Option<Fallback>, E>>,
    activate: impl FnOnce(&mut B) -> Step<'_, Result<Option<Old>, E>>,
    retire: impl FnOnce(&mut B, Old) -> Step<'_, Result<(), E>>,
    rollback: impl FnOnce(&mut B, Fallback, E) -> Step<'_, E>,
) -> Result<(), E> {
    let fallback = if serial {
        suspend(backend).await?
    } else {
        None
    };
    match activate(backend).await {
        Ok(Some(old)) => retire(backend, old).await,
        Ok(None) => Ok(()),
        Err(error) => match fallback {
            Some(previous) => Err(rollback(backend, previous, error).await),
            None => Err(error),
        },
    }
}
