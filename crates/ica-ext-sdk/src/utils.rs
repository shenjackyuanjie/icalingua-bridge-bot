//! 外部插件可选的管理员升级命令，沿用 v1 的 `request_reload` 动作。

use std::{
    fs::{self, File},
    future::Future,
    path::Path,
    process::Stdio,
    time::Duration,
};

use tokio::{process::Command, time::timeout};

use crate::{HostClient, NewMessage, SdkError, SendMessage};

/// 只由共享插件宿主在启动时登记，路径不来自聊天输入。
static SHARED_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

pub fn set_shared_directory(path: &Path) -> Result<(), &'static str> {
    SHARED_DIR
        .set(path.to_owned())
        .map_err(|_| "已登记共享插件目录")
}

/// 仅从插件代码提供的工作区构建同名二进制，不从消息读取路径、包名或 Git 参数。
pub struct CargoUpgrade {
    /// 主命令（含前导斜线），例如 `/image`。
    pub command: &'static str,
    /// 使用插件自己的 `env!("CARGO_PKG_NAME")`。
    pub package: &'static str,
    /// 含 Cargo.toml 的目录，相对路径基于清单中的 working_dir。
    pub workspace: &'static str,
}

impl CargoUpgrade {
    /// 在业务解析前、插件原有房间过滤后调用。返回 true 表示命令已消费。
    pub async fn handle(&self, host: &HostClient, msg: &NewMessage) -> bool {
        self.handle_with(host, msg, |reply| host.send_message(reply))
            .await
    }

    /// 需要登记出站回显的插件可自定义回执发送方式。
    pub async fn handle_with<F, Fut>(&self, host: &HostClient, msg: &NewMessage, send: F) -> bool
    where
        F: Fn(SendMessage) -> Fut,
        Fut: Future<Output = Result<(), SdkError>>,
    {
        if msg.is_from_self || msg.room_id == 0 || msg.is_reply {
            return false;
        }
        let mut words = msg.content.split_whitespace();
        if words.next() != Some(self.command) || words.next() != Some("upgrade") {
            return false;
        }
        let reply = |text: String| {
            send(SendMessage {
                room_id: msg.room_id,
                reply_to: Some(msg.msg_id.clone()),
                text: Some(text),
                images: Vec::new(),
            })
        };
        if !msg.is_admin {
            let _ = reply("仅宿主管理员可以升级插件。".into()).await;
            return true;
        }
        let pull = match (words.next(), words.next()) {
            (None, _) => false,
            (Some("git"), None) => true,
            _ => {
                let _ = reply(format!("用法：{} upgrade [git]", self.command)).await;
                return true;
            }
        };

        if host.is_scoped() && !host.scoped_reload_allowed() {
            let _ = reply("共享插件未获自重载权限，未构建。".into()).await;
            return true;
        }
        // 多个插件进程共用源码与 target，拉取、编译和请求热切期间不能交叉执行。
        let work = CargoUpgrade {
            command: self.command,
            package: self.package,
            workspace: if host.is_scoped() {
                "."
            } else {
                self.workspace
            },
        };
        let _lock = match work.lock_workspace() {
            Ok(lock) => lock,
            Err(reason) => {
                let _ = reply(reason.into()).await;
                return true;
            }
        };
        let action = if pull {
            "快进更新并构建"
        } else {
            "从本地源码构建"
        };
        let _ = reply(format!("正在{action} {}，成功后请求热重载。", self.package)).await;
        let result = match work.build(pull, host.is_scoped()).await {
            Err(reason) => reason,
            Ok(()) => match host
                .request_reload(Some(format!("{} upgrade", self.command)))
                .await
            {
                Ok(()) => "构建成功，宿主已受理热重载。请用 /bot-ls 确认新版状态。",
                Err(SdkError::Rejected(_)) => {
                    "构建成功，宿主拒绝重载。请检查 allow_self_reload 和插件状态。"
                }
                Err(_) => "构建成功，未取得重载回执。请先用 /bot-ls 核对状态。",
            },
        };
        if reply(format!("{}：{result}", self.package)).await.is_err() {
            host.warn("插件升级结果未取得消息回执，请查看 /bot-ls。");
        }
        true
    }

    fn lock_workspace(&self) -> Result<File, &'static str> {
        let root = Path::new(self.workspace);
        if !root.join("Cargo.toml").is_file() {
            return Err("找不到 Cargo 工作区，请检查插件 working_dir。");
        }
        let dir = root.join("target");
        let file = fs::create_dir_all(&dir)
            .and_then(|()| {
                File::options()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(dir.join(".ica-upgrade.lock"))
            })
            .map_err(|_| "无法创建升级锁，请检查构建目录权限。")?;
        fs2::FileExt::try_lock_exclusive(&file)
            .map_err(|_| "工作区升级锁不可用，可能有其他插件正在升级，请稍后再试。")?;
        Ok(file)
    }

    async fn build(&self, pull: bool, shared: bool) -> Result<(), &'static str> {
        if pull {
            self.run(
                "git",
                &["diff", "--quiet", "HEAD", "--"],
                30,
                "有未提交的改动或 Git 检查失败，未拉取也未重载。",
            )
            .await?;
            self.run(
                "git",
                &["pull", "--ff-only", "--no-rebase"],
                120,
                "Git 快进更新失败，请检查上游、网络或分支状态。未构建、未重载。",
            )
            .await?;
        }
        if shared {
            let dir = SHARED_DIR
                .get()
                .and_then(|p| p.to_str())
                .ok_or("共享发布目录未设置")?;
            let id = self
                .package
                .strip_suffix("-ext")
                .ok_or("不是受支持的共享插件")?;
            return self
                .run(
                    "pwsh",
                    &[
                        "-NoProfile",
                        "-NonInteractive",
                        "-File",
                        "build-shared.ps1",
                        "-Only",
                        id,
                        "-OutputDir",
                        dir,
                    ],
                    900,
                    "共享 DLL 构建或兼容检查失败，未切换；引擎变化需停机整组发布。",
                )
                .await;
        }
        self.run(
            "cargo",
            &[
                "build",
                "--release",
                "--locked",
                "--manifest-path",
                "Cargo.toml",
                "--target-dir",
                "target",
                "-p",
                self.package,
                "--bin",
                self.package,
            ],
            900,
            "构建失败，未请求重载。请在工作区手动构建检查。上次运行版本不变。",
        )
        .await
    }

    async fn run(
        &self,
        program: &str,
        args: &[&str],
        secs: u64,
        failed: &'static str,
    ) -> Result<(), &'static str> {
        let mut command = Command::new(program);
        command
            .current_dir(self.workspace)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        match timeout(Duration::from_secs(secs), command.status()).await {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(_) => Err(failed),
            Err(_) => Err("升级操作超时，未请求重载。请检查工作区状态。"),
        }
    }
}
