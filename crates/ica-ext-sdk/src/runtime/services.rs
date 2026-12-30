//! 同一共享宿主内的类型化服务。不序列化服务，不使用进程全局单例。
use std::{
    any::{Any, TypeId},
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
};

use super::HostClient;

/// 仅在候选初始化期间可写；发布后随该代实例一起切换和摘除。
#[derive(Default)]
pub struct Services(HashMap<TypeId, Arc<dyn Any + Send + Sync>>);

impl Services {
    /// 键由提供者的插件 ID 和具体类型组成。同一实例内不得重复导出相同类型。
    pub fn provide<T: Send + Sync + 'static>(&mut self, value: T) -> Result<(), &'static str> {
        match self.0.entry(TypeId::of::<T>()) {
            Entry::Vacant(slot) => {
                slot.insert(Arc::new(value));
                Ok(())
            }
            Entry::Occupied(_) => Err("同一插件重复注册了相同类型的服务"),
        }
    }
}

pub(super) type Lookup = Arc<dyn Fn() -> Vec<(String, Arc<Services>)> + Send + Sync>;

impl HostClient {
    /// 按清单顺序读取活动服务快照。停用、连接到独立进程或作用域失效时不返回相应服务。
    /// 不在路由锁内调用业务实现；取得的 Arc 允许本次调用自然结束，跨事件须重新查询。
    pub fn services<T: Send + Sync + 'static>(&self) -> Vec<(String, Arc<T>)> {
        let Some(lookup) = self.scope.as_ref().and_then(|scope| scope.lookup.as_ref()) else {
            return Vec::new();
        };
        if self
            .check_open(&self.inner.pending.lock().unwrap())
            .is_err()
        {
            return Vec::new();
        }
        let exports = lookup();
        if self
            .check_open(&self.inner.pending.lock().unwrap())
            .is_err()
        {
            return Vec::new();
        }
        exports
            .into_iter()
            .filter_map(|(id, services)| {
                let value = services
                    .0
                    .get(&TypeId::of::<T>())?
                    .clone()
                    .downcast()
                    .ok()?;
                Some((id, value))
            })
            .collect()
    }

    /// 指定提供者，避免同类型的多个插件互相覆盖。
    pub fn service<T: Send + Sync + 'static>(&self, provider: &str) -> Option<Arc<T>> {
        self.services::<T>()
            .into_iter()
            .find_map(|(id, value)| (id == provider).then_some(value))
    }

    /// 仅供运行核心为新挂载安装目录；子客户端不能更换身份或目录。
    #[doc(hidden)]
    pub fn scoped_with_services(
        &self,
        id: String,
        reload: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
        lookup: impl Fn() -> Vec<(String, Arc<Services>)> + Send + Sync + 'static,
    ) -> Self {
        if self.is_scoped() {
            return self.clone();
        }
        self.new_scope(id, reload, Some(Arc::new(lookup)))
    }
}
