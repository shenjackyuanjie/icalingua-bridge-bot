//! 从 Bot 根目录构建单进程原生版；发布操作不直接触发运行中实例重载。
mod publish;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

const PLUGINS: [&str; 7] = [
    "admin",
    "query",
    "codex",
    "image",
    "noticer",
    "namer",
    "ds_monitor",
];

#[derive(Parser)]
#[command(version, about = "从 ica-bot 根目录构建原生版 Bot 或发布单个业务插件")]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// 整组发布；指定 ID 时验证公共产物，仅替换该插件及摘要。
    Build {
        #[arg(value_parser = PLUGINS)]
        plugin: Option<String>,
        #[arg(long, default_value = "target/dist")]
        output_dir: PathBuf,
        /// 已审核的 web_craw 源码目录，默认取 DS_MONITOR_SOURCE。
        #[arg(long)]
        monitor_source: Option<PathBuf>,
        /// 只使用本地 Cargo 缓存。
        #[arg(long)]
        offline: bool,
    },
}

/// 工具与发布目录属于 Bot，业务构建和互斥锁始终属于同一插件工作区。
struct Workspaces {
    bot: PathBuf,
    native: PathBuf,
}

impl Workspaces {
    fn locate() -> Result<Self> {
        let cwd = env::current_dir()?;
        let (bot, native) = if cwd.join("crates/shenctl/Cargo.toml").is_file() {
            (cwd.clone(), cwd.join("../ica-plugin/native-plugins"))
        } else {
            // 运行中的插件以业务仓为工作目录调用发布目录里的 shenctl。
            (cwd.join("../../ica-bot"), cwd)
        };
        ensure!(
            bot.join("crates/shenctl/Cargo.toml").is_file()
                && bot.join("crates/shenbot/Cargo.toml").is_file(),
            "请在 ica-bot 根目录执行 shenctl build"
        );
        ensure!(
            native.join("Cargo.toml").is_file()
                && native.join("host/Cargo.toml").is_file()
                && native.join("engine/Cargo.toml").is_file(),
            "未找到原生工作区 {}，请并排检出同版本的 ica-bot 和 ica-plugin",
            native.display()
        );
        Ok(Self { bot, native })
    }
}

fn main() -> Result<()> {
    let Action::Build {
        plugin,
        output_dir,
        monitor_source,
        offline,
    } = Cli::parse().command;
    ensure!(
        cfg!(any(windows, all(target_os = "linux", target_env = "gnu"))),
        "支持 Windows 或 glibc Linux"
    );
    let workspaces = Workspaces::locate()?;
    let source = monitor_source
        .or_else(|| {
            env::var_os("DS_MONITOR_SOURCE")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .map(fs::canonicalize)
        .transpose()
        .context("无法访问监测源码目录")?;
    ensure!(
        plugin.as_deref() != Some("ds_monitor") || source.is_some(),
        "ds_monitor 需要 --monitor-source"
    );
    let target = workspaces.native.join("target");
    fs::create_dir_all(&target)?;
    let lock = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(target.join(".shenctl.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock).context("本工作区已有 shenctl 构建任务")?;
    if plugin.is_none() {
        build(&workspaces.bot, false, offline, None)?;
    }
    build(&workspaces.native, true, offline, source.as_deref())?;
    let std = dynamic_std()?;
    publish::release(
        &workspaces,
        &output_dir,
        plugin.as_deref(),
        source.is_some(),
        &std,
    )
}

fn build(workspace: &Path, shared: bool, offline: bool, source: Option<&Path>) -> Result<()> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(workspace)
        .args(["build", "--release", "--locked", "-j", "2"])
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("DS_MONITOR_SOURCE");
    if offline {
        cmd.arg("--offline");
    }
    if let Some(root) = source {
        cmd.env("DS_MONITOR_SOURCE", root);
    }
    if shared {
        // 同一特性闭包，单插件更新也不能改变共享引擎的链接方式。
        let flags = if cfg!(target_os = "linux") {
            "-C prefer-dynamic -C link-arg=-Wl,-rpath,$ORIGIN:$ORIGIN/.."
        } else {
            "-C prefer-dynamic"
        };
        cmd.env("RUSTFLAGS", flags)
            .args(["--target-dir", "target/shared", "-p", "shen-native"]);
        for id in PLUGINS {
            cmd.arg("-p")
                .arg(format!("{}-plugin", id.replace('_', "-")));
        }
    } else {
        cmd.args(["--target-dir", "target/launcher", "-p", "shenctl"]);
    }
    ensure!(
        cmd.status().context("无法启动 Cargo")?.success(),
        "构建失败，未发布"
    );
    Ok(())
}

fn dynamic_std() -> Result<PathBuf> {
    let output = Command::new("rustc")
        .args(["--print", "target-libdir"])
        .output()?;
    ensure!(output.status.success(), "无法解析 Rust 动态标准库");
    let dir = String::from_utf8(output.stdout)?;
    let mut found = None;
    for entry in fs::read_dir(dir.trim())? {
        let path = entry?.path();
        if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
            n.starts_with(&format!("{}std-", env::consts::DLL_PREFIX))
                && n.ends_with(env::consts::DLL_SUFFIX)
        }) && path.is_file()
        {
            ensure!(found.replace(path).is_none(), "当前工具链有多份动态标准库");
        }
    }
    found.context("当前工具链没有动态标准库")
}
