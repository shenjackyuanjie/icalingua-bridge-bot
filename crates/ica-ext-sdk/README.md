# ica-ext-sdk 0.10

为同进程的可信原生插件提供类型化接口。删除原有 `run`、`Session`、帧编解码和子进程握手。实现 `PluginHandler`，由工厂返回 `PluginManifest` 和处理器，交给 `shen-runtime` 管理。发布时 Bot、引擎和插件必须同工具链整组构建。

## 生命周期和调用

- `on_ready` 接收当前 `HostSnapshot` 快照，启动失败由 `startup_error` 报告并透传简短原因。事件按 `Subscribe` 初筛，系统消息通过 `on_system_message` 独立投递；房间和连接快照可合并。`on_shutdown` 中排空业务队列并释放资源。`HostClient::spawn` 仅用于可取消任务。
- Bot 实现 [HostServices](src/runtime/actions.rs)。`HostClient` 在当前任务里调用宿主，单插件最多并行 16 个网络动作（宿主总配额 64），等待名额 30 秒，执行上限 180 秒；本地只读查询（`query_host_status` / `get_loaded_messages`）不占网络动作配额。撤销会取消挂起的 Future，不会撤回已提交的外部请求。不要自动重发结果不明的动作。
- `query_host_status` 和 `get_loaded_messages` 使用 `builtin.status` 和 `builtin.cache`。读取缓存不会重放事件；引用回复的 `reply_to` 必须来自同一房间。图片通过 `Image::from_bytes` 或 `Image::from_path` 进程内直传。消息和动作类型见 [数据结构](src/types.rs)。
- `HostClient::new(Arc<dyn HostServices>)` 可接入测试替身；未实现的业务动作默认拒绝。业务插件使用宿主传入的客户端，不自行创建。

## 命令注册与进程内服务

命令表由插件自己持有，将 `ROUTES.commands()` 赋给 `Subscribe.commands`；前缀订阅只用于初筛，实际派发必须使用 `resolve`。

```rust
use ica_ext_sdk::commands::{Command, CommandRegistry};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Route { Help, Search }
const ROUTES: CommandRegistry<Route> = CommandRegistry::new(&[
    Command::new("/demo", Route::Help),
    Command::new("/demo search", Route::Search).aliases(&["/find"]),
]);
let hit = ROUTES.resolve("/find  A B").unwrap();
assert_eq!(hit.action, Route::Search);
assert_eq!((hit.name, hit.matched, hit.rest), ("/demo search", "/find", "  A B"));
```

从首字符起匹配完整命令词，词间允许空白，最长路径优先，同长取先注册者。参数、引用策略、白名单和权限仍由插件检查；不要把命中根命令当成子命令参数合法。`rest` 保留末词之后的原始文本，换行敏感命令应自行限制首行。不同插件之间不抢占命令。

共享实例在 `on_ready` 成功后通过 `PluginHandler::register_services` 导出类型；消费方按需查询，无启动顺序要求。类型必须由两端依赖的同一公共 crate 提供。

```rust
use ica_ext_sdk::{HostClient, PluginHandler, Services};
struct Counter(pub u64); // 实际使用时放在共享契约包。
struct Provider;
impl PluginHandler for Provider {
    fn register_services(&self, exports: &mut Services) -> Result<(), &'static str> {
        exports.provide(Counter(1))
    }
}
fn sample(host: &HostClient) -> Option<u64> {
    Some(host.service::<Counter>("provider")?.0)
}
```

- 每个提供者每种类型只能注册一次，重复时 `provide` 返回错误，用 `?` 使候选初始化失败。多个插件可以提供同一类型，`host.services::<T>()` 按清单顺序返回 `(插件 ID, Arc<T>)`。
- 服务与路由在同一时刻发布，停用或撤销后新查询不再发现旧服务。并行热切失败不替换旧服务；串行排空期间可能暂时没有服务，回退通过旧工厂重新构造。
- `Arc` 是本次查找的快照，不要跨事件缓存或依靠撤销强制收回已有引用。实现需自行保护敏感操作，服务不是权限边界。不要在回调中阻塞运行时，也不要把配置、凭据、HostClient 或整套插件对象作为公共服务暴露。

## 可选：管理员构建并热重载

SDK 不再调用 Cargo、Git 或选择部署目录。插件市场的 `ext-common` 提供命令鉴权、锁管理、工作区定位与回复，构建发布调用受信目录的 `shenctl[.exe] build <固定单元> --output-dir <目录>`，不查询 PATH。缺少工具或未开启原生插件自重载时拒绝更新。

推荐在可信 `ica-bot` 根目录启动，旁边保留 `ica-plugin/native-plugins` 工作区（仍支持从原插件仓及发布目录定位），并在相应清单项显式设置 `allow_self_reload = true`。

```rust,ignore
const UPGRADE: ext_common::Upgrade = ext_common::upgrade!("/demo", "demo");
if UPGRADE.handle(&host, &msg).await {
    return;
}
```

- `/demo upgrade`：`shenctl build <id>`，校验公共产物并发布单库，成功才请求宿主重载自己。`/demo upgrade git` 先检查插件仓已跟踪文件没有未提交修改，再通过插件仓当前分支的已配置上游 `git pull --ff-only --no-rebase`。不自动回退已拉取的源码。
- 仅信任 `NewMessage.is_admin`（宿主管理员），忽略自发消息和引用。参数、目标和路径来自插件，不接受聊天传入的 URL、分支或命令。需要登记发送队列的插件可使用 `handle_with` 自定义回执发送。
- 使用工作区 `target` 下的文件锁防止并发升级。Git 拉取限时 120 秒，构建限时 15 分钟。构建输出不进入聊天，失败时在工作区手动重现。受理不代表新版本已启动。
- 该功能会以 Bot 用户身份编译并运行本地或上游代码。仅对可信仓库和管理员开放，Git 凭据须可非交互使用；如无需自升级，不要在插件中接入此工具。
