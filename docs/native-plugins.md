# Shenbot 0.10：内置与原生插件

Bot 只启动一个进程。原生处理器通过 `HostClient` 调用 Bot，和内置插件共用事件、服务目录与管理入口，不再使用 NDJSON、外部插件可执行文件或独立的 `plugin-host`。ICA 侧仍使用 Socket.IO + oicq Bridge；Python 和 Tailchat 的既有入口保留。

## 启动

- 仅使用内置和 Python：在本仓库运行 `cargo run --locked -p shenbot -- -c <配置路径>`，不扫描原生清单。
- 使用原生插件：并排检出同版的 `ica-bot` 和 `ica-plugin`。以下命令全部在 **`ica-bot` 根目录**执行：

```powershell
cargo run --locked -p shenctl -- build
python -B ../ica-plugin/native-plugins/tests/single_bot.py target/dist
# 核对 target/dist/shared.toml 和 Bot 配置后再上线
./target/dist/shenbot.exe -c <Bot配置绝对路径>
```

Linux 启动时省略 `.exe`。`shenctl` 只负责构建发布，不是常驻服务。仍可在没有插件仓时编译普通版 Bot 和工具本身。

- 默认发布到 `ica-bot/target/dist`。可追加 `--output-dir <目录>`，相对路径按调用目录解析。需要 DS Monitor 时追加 `--monitor-source <web_craw源码目录>` 或设置 `DS_MONITOR_SOURCE`。离线构建示例：`cargo run --locked --offline -p shenctl -- build --offline`。
- 业务库与清单模板仍在 `ica-plugin`。新清单按 Bot 根目录启动填写，指向 `../ica-plugin/config` 和 `../ica-plugin/plugins`。已有清单不会被覆盖；旧部署切换启动目录时，要核对清单参数和 Python 插件配置中的相对路径。
- 清单默认与程序同目录，`--plugins PATH` 可指定同目录的另一份清单；库名只能是同目录文件名。业务参数、Python 插件路径等相对路径均基于启动目录。更改清单后需重启。
- 删除主配置中的 `enable_ext`、`[ext]` 和旧插件目录内的 `*.plugins.toml`。旧开关为真时启动会提示迁移。不要把旧程序、库、摘要复制到新目录，迁移前先停止旧 Bot。

## 内置插件

| ID | 功能 | 管理 |
| --- | --- | --- |
| `builtin.permission` | 管理员、过滤名单、房间许可与账号绑定 | 常驻 |
| `builtin.message` | ICA 发送、图片、引用、查询、合并转发和撤回 | 常驻 |
| `builtin.room` | 房间快照、好友与群目录、成员、禁言、签到和戳一戳 | 常驻 |
| `builtin.status` | 宿主状态和缓存计数 | 常驻 |
| `builtin.cache` | 按账号、房间隔离的有界消息缓存 | 常驻 |
| `builtin.admin` | `/bot-ls`、`/bot-help`、启停和重载 | 常驻，防止禁用恢复入口 |
| `builtin.info` | `/bot-rs`、`/bot-py`、`/bot-permission` | 本次运行可启停 |
| `builtin.fetch` | `/bot-fetch` 更新当前房间 | 本次运行可启停 |

`/bot-ls` 显示实例标识与活动状态（内置 `[builtin]`、原生 `[native]`、Python `[py]`）。管理员直接发送 `/bot-disable-<client-id> builtin.info` 或 `/bot-enable-<client-id> builtin.info`；内置代码随 Bot 编译，不能热重载。内置 ID 先注册；原生库（含禁用项）先于 Python 占用 ID。不得用同名脚本覆盖。

## 会话与权限

- ICA 的内置命令、原生 `HostClient` 与 Python 高层接口共用服务。原生调用沿用 SDK 方法，不必依赖 Bot 内部类型。管理员操作要求直接发送；引用和机器人自身消息不能触发管理命令。Tailchat 沿用自身的账号与管理员规则。
- `allow_rooms` 使用群负号、私聊正号。房间快照、群和好友目录、Python 跨房搜索只返回获准房间；读取缓存、查询成员与 `watch_ica_connection().send_text` 同样校验房间与预期账号。断开、换号或本代尚未收到完整 `setAllRooms` 时，房间列表为空。
- Python 回调中的 `IcaClient` 属于产生事件的连接。重连后从新回调取客户端；旧客户端的发送、撤回、群操作及 `emit_event`/`request_event` 均拒绝旧代调用。图片或文件准备完毕后再核对连接；发送成功仅表示受理，结果不明不会自动重发。
- 原生库和 Python 都应来自可信来源。底层 `emit_event`、`request_event` 和原始 Bridge hook 保留协议语义，房间许可不是对插件的安全沙箱。

## 开发和更新

[SDK](../crates/ica-ext-sdk/README.md) 定义命令、事件和服务。`BotHost::with_units` 接收可信工厂。`shen-runtime` 负责每代事件、服务发布、排空和失败恢复。SDK 的状态和缓存查询与内置服务读同一份快照，缓存读取仍校验房间。已加载消息最多保留 64 个房间、每房间 200 条，总负载预算 16 MiB。

在 `ica-bot` 根目录用 `target/dist/shenctl build query` 更新产物，成功后由管理员发送 `/bot-reload-<client-id> query`。公共引擎、Bot 或工具链变动需整组发布并重启。原生库有宿主进程权限；逻辑退场不卸载库，崩溃可能结束整个 Bot。仅加载可信构建。监测、计算和构建仍可能按业务需要运行外部工具。
