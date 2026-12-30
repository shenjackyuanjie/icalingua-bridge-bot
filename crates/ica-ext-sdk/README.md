# ica-ext-sdk

ica-bot 原生外部进程插件 SDK。运行 `cargo build -p ica-ext-sdk --example echo` 可构建[最小回显示例](examples/echo.rs)。它订阅 `/echo` 前缀，并在原房间引用回复命令内容。

## 插件接口

- 实现 `PluginHandler`，并用 `run(manifest, handler).await` 启动；每个进程只运行一次。标准输出专用于 NDJSON；结构化日志可通过 `HostClient::{try_log, debug, info, warn, error}` 发送单向 `log` 帧交由宿主按对应级别原样记录（保留多行换行与 ANSI 转义符，单条上限 64 KiB），启动前与异常退路仍写入标准错误（宿主按行清洗）。
- `on_ready` 接收握手快照（含 `host_version`、`version_str`、`ica_version`、`startup_time_ms`、`connection.generation` 与房间列表），可以发动作。它完成后才派发普通事件。事件回调可以并发，不能依赖回调的完成顺序。SDK 最多缓存或并发运行 32 个业务事件；满时丢弃新业务事件并在 stderr 提示一次，回执和停机指令照常处理。
- `HostClient` 可以克隆；每个动作等待自己的回执。独立模式不自动超时或重发；本地取消等待、超时或 `SdkError::Closed` 都不能证明宿主没有执行。`SdkError::Rejected` 表示宿主明确返回失败回执。
- 收到 `shutdown` 后不再派发新事件，立即与已开始的回调并行执行 `on_shutdown`。宽限期内双方继续交换动作与回执。若插件自行派生后台任务，应在 `on_shutdown` 里等待它们；SDK 等待已跟踪回调结束或宽限到期。

## 可选：共享子插件

`PluginHandler::shared_ids()` 默认空，仅共享宿主覆盖。宿主进程在 `on_ready` 为每次挂载创建 `HostClient::scoped`，通过 `startup_error` 判断初始化结果；`on_shared_command` 接收管理命令，根端使用 `shared_report` 回传全量快照和操作结果。系统消息使用 `on_shared_system`。子端拿不到根端权限。

子实例 `revoke()` 后所有克隆同时失效，撤销未完成等待，不撤回已发动作。子端出站等位限制 30 秒、发送后等待回执限制 180 秒；超时按 Closed 处理，不自动重发。连接与房间快照按序分发；不要把业务事件与连接状态视为一个事务。

共享的 `CargoUpgrade` 在 `native-plugins` 工作目录调用清单所在发布目录中的 `shenctl[.exe] build <固定单元> --output-dir <部署目录>`，由子单元的 `allow_self_reload` 控制。只使用绝对路径，不从 PATH 查找该工具；缺失时在拉取源码前拒绝。正常路径不会重启整个进程。独立进程仍按下文处理。

## 可选：管理员构建并热重载

在插件原有的房间、停机检查之后，业务解析之前调用。清单要启用 `allow_self_reload = true`，`working_dir` 指向受信任的本地源码工作区，`binary` 指向该工作区的 `target/release/<包名>`（Windows 为 `.exe`）。插件应订阅对应命令。

```rust,ignore
const UPGRADE: ica_ext_sdk::utils::CargoUpgrade = ica_ext_sdk::utils::CargoUpgrade {
    command: "/demo",
    package: env!("CARGO_PKG_NAME"),
    workspace: ".",
};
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
