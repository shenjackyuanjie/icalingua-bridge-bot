# Shenbot 0.10：内置与原生插件

Bot 只启动一个进程。原生处理器通过 `HostClient` 调用 Bot，和内置插件共用事件、服务目录与管理入口，不再使用 NDJSON、外部插件可执行文件或独立的 `plugin-host`。ICA 侧仍使用 Socket.IO + oicq Bridge；Python 和 Tailchat 的既有入口保留。

## 启动

- 仅使用内置和 Python：在本仓库运行 `cargo run --locked -p shenbot -- -c <配置路径>`，不扫描原生清单。
- 使用原生库：两个仓库并排检出相同的 0.10 分支。在 `ica-plugin/native-plugins` 执行 `cargo run --locked -p shenctl -- build`，在新的发布目录编辑 `shared.toml`，然后仍从 `native-plugins` 运行 `target/dist/shenbot -c <配置绝对路径>`。Windows 使用 `.exe`。**只运行这个 Bot**。首次使用建议运行 `python -B tests/single_bot.py target/dist` 做隔离验收。
- 清单默认与程序同目录，`--plugins PATH` 可指定同目录的另一份清单；库名只能是同目录文件名。业务参数、Python 插件路径等相对路径均基于启动目录。更改清单后需重启。
- 删除主配置中的 `enable_ext`、`[ext]` 和旧插件目录内的 `*.plugins.toml`。旧开关为真时启动会提示迁移。不要把旧程序、库、摘要复制到新目录，迁移前先停止旧 Bot。

## 内置插件

| ID | 功能 | 管理 |
| --- | --- | --- |
| `builtin.status` | 宿主状态和缓存计数 | 常驻 |
| `builtin.cache` | 按账号、房间隔离的有界消息缓存 | 常驻 |
| `builtin.admin` | `/bot-ls`、`/bot-help`、启停和重载 | 常驻，防止禁用恢复入口 |
| `builtin.info` | `/bot-rs`、`/bot-py`、`/bot-permission` | 本次运行可启停 |
| `builtin.fetch` | `/bot-fetch` 更新当前房间 | 本次运行可启停 |

`/bot-ls` 显示实例标识与活动状态。管理员直接发送 `/bot-disable-<client-id> builtin.info` 或 `/bot-enable-<client-id> builtin.info`；内置代码随 Bot 编译，不能热重载。内置 ID 先注册；原生库（含禁用项）先于 Python 占用 ID。不得用同名脚本覆盖。

## 开发和更新

[SDK](../crates/ica-ext-sdk/README.md) 定义命令、事件和服务。`BotHost::with_units` 接收可信工厂。`shen-runtime` 负责每代事件、服务发布、排空和失败恢复。SDK 的状态和缓存查询与内置服务读同一份快照，缓存读取仍校验房间。已加载消息最多保留 64 个房间、每房间 200 条，总负载预算 16 MiB。

在插件工作区用 `target/dist/shenctl build query` 更新产物，成功后由管理员发送 `/bot-reload-<client-id> query`。公共引擎、Bot 或工具链变动需整组发布并重启。原生库有宿主进程权限；逻辑退场不卸载库，崩溃可能结束整个 Bot。仅加载可信构建。监测、计算和构建仍可能按业务需要运行外部工具。
