# ica-ext-sdk

ica-bot 原生外部进程插件 SDK。运行 `cargo build -p ica-ext-sdk --example echo` 可构建[最小回显示例](examples/echo.rs)。它订阅 `/echo` 前缀，并在原房间引用回复命令内容。

## 插件接口

- 实现 `PluginHandler`，并用 `run(manifest, handler).await` 启动；每个进程只运行一次。标准输出专用于 NDJSON；结构化日志可通过 `HostClient::{try_log, debug, info, warn, error}` 发送单向 `log` 帧交由宿主按对应级别原样记录（保留多行换行与 ANSI 转义符，单条上限 64 KiB），启动前与异常退路仍写入标准错误（宿主按行清洗）。
- `on_ready` 接收握手快照（含 `host_version`、`version_str`、`ica_version`、`startup_time_ms`、`connection.generation` 与房间列表），可以发动作。它完成后才派发普通事件。事件回调可以并发，不能依赖回调的完成顺序。SDK 最多缓存或并发运行 32 个业务事件；满时丢弃新业务事件并在 stderr 提示一次，回执和停机指令照常处理。
- `HostClient` 可以克隆；每个动作等待自己的回执。独立模式不自动超时或重发；本地取消等待、超时或 `SdkError::Closed` 都不能证明宿主没有执行。`SdkError::Rejected` 表示宿主明确返回失败回执。
- 收到 `shutdown` 后不再派发新事件，清理托管任务后与尚未完成的回调并行执行 `on_shutdown`。宽限期内双方继续交换动作与回执。若插件自行派生后台任务，应在 `on_shutdown` 里等待它们；SDK 等待已跟踪回调结束或宽限到期。

## 0.10：会话与业务实例

- `PluginHandler` 只表示业务实例。`on_event` 默认按事件类型调用原回调；覆盖它会接管整条分发路径。独立插件仍通过 `run` 启动，SDK 自动将它适配为一个 `Session`。
- `Session` 是进程端点。多插件宿主实现 `shared_ids`、`start`、`dispatch`、`control`、`stop`；原 `on_shared_command` 迁到 `control`。控制、回执和关机不作为业务事件分发。
- Bot 和 `shen-runtime` 使用 `Subscribe::accepts`。系统消息单独匹配 `system_messages`；独立插件仍收到 v1 `new_message`，共享路由使用 `Event::SharedSystem`，匹配后默认交给业务 `on_message`。
- 一次挂载一个 `HostClient::scoped`。`host.spawn(future)?` 注册可直接取消的循环或定时任务，退出时先停止接纳并取消、等待，再调用 `on_shutdown`；不要用它承载必须提交的事务。显式 `revoke()` 立即关闭全部克隆的动作权限并请求取消，不等待任务结束。裸 `tokio::spawn` 不受此管理。
- 子端等位限制 30 秒、发送后等待回执限制 180 秒。撤销不撤回已发动作，超时按 Closed 处理，不自动重发。连接和房间快照按序合并，不能与业务事件视为同一事务。

## 命令注册与进程内服务

命令表由插件自己持有，独立 stdio 和共享宿主共用，不改变 ext v1。将 `ROUTES.commands()` 赋给 `Subscribe.commands`；前缀订阅只用于初筛，实际派发必须使用 `resolve`。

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
- 仅在同一可信共享宿主内发现服务。独立进程返回 `None` 或空列表，不发生隐式 RPC。Rust 接口已改变，旧共享宿主和业务库必须在新目录整组重建。

## 可选：管理员构建并热重载

SDK 不再调用 Cargo、Git 或选择部署目录。插件市场的 `ext-common` 提供命令鉴权与回复，`shenctl` 库负责互斥、预检和构建。共享部署调用受信目录的 `shenctl[.exe] build <固定单元> --output-dir <目录>`，不查询 PATH。缺少工具或未开启共享子单元自重载时拒绝更新。

在插件原有的房间、停机检查之后，业务解析之前调用。清单要启用 `allow_self_reload = true`，`working_dir` 指向受信任的本地源码工作区，`binary` 指向该工作区的 `target/release/<包名>`（Windows 为 `.exe`）。插件应订阅对应命令。

```rust,ignore
const UPGRADE: ext_common::Upgrade = ext_common::upgrade!("/demo");
if UPGRADE.handle(&host, &msg).await {
    return;
}
```

- `/demo upgrade`：`cargo build --release --locked`，仅构建与包同名的二进制，成功才请求宿主重载自己。`/demo upgrade git` 先检查已跟踪文件没有未提交修改，再通过当前分支的已配置上游 `git pull --ff-only --no-rebase`。不自动回退已拉取的源码。
- 仅信任 `NewMessage.is_admin`（宿主管理员），忽略自发消息和引用。参数、目标和路径来自插件，不接受聊天传入的 URL、分支或命令。需要登记发送队列的插件可使用 `handle_with` 自定义回执发送。
- 使用工作区 `target` 下的文件锁防止并发升级。Git 拉取限时 120 秒，构建限时 15 分钟。构建输出不进入协议管道或聊天，失败时在工作区手动重现。受理不代表新版本已启动。
- 该功能会以 Bot 用户身份编译并运行本地或上游代码。仅对可信仓库和管理员开放，Git 凭据须可非交互使用；如无需自升级，不要在插件中接入此工具。宿主开关只限制重载，不限制子进程构建。

## 宿主接口

- 双方使用[线协议类型](src/protocol.rs)；消息由顶层 `type` 区分。正文限制为 16 MiB，不含 LF 或 CRLF；使用 `FrameReader` 和 `encode_frame` 共用边界检查。`HelloAck`、`ConnectionState`、`Subscribe` 和 `Room` 新增字段均带 `#[serde(default)]`，`PluginHandler` 新增事件回调（`on_message_candidate`、`on_join_request`、`on_delete_message`、`on_message_updated`）均带默认空实现，兼容既有 v1 插件。`Room::is_group()` 判断是否为群聊（`room_id < 0`）。
- `send_message.reply_to` 是当前房间里的目标消息 ID。图片传本机路径优先；收到引用图片时可以用附件 `fid` 调用 `get_nt_pic_url`。
- 成功的 `get_nt_pic_url` 回执在 `result` 中返回 `{"url":"…"}`；`query_host_status` 直接返回 `HostStatus` 对象；`get_group_members` / `get_muted_group_members` 返回 `{"members":[…]}`（`Vec<GroupMember>`）；`get_friends` / `get_groups` 分别返回 `{"friends":[…]}` / `{"groups":[…]}`；`get_system_messages` 返回系统申请对象；`fetch_messages`、`search_messages`、`fetch_messages_by_sender`、`fetch_messages_around`、`fetch_image_messages`、`get_loaded_messages` 与 `get_forward_messages` 返回 `{"messages":[…]}`（`Vec<NewMessage>`，且不会重放为 `new_message` 事件）。`set_group_ban`、`send_room_sign_in`、`delete_message`、`send_poke`、`handle_request`、`report_read` 与 `send_merged_forward` 成功回执仅表示 Bridge 受理。`request_reload` 的成功回执只表示受理；宿主应先把回执交给旧代，再启动热切，不能等旧代退出后才回执。
