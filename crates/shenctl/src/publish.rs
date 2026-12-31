use crate::{PLUGINS, Workspaces};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    env::consts::{DLL_PREFIX, DLL_SUFFIX, EXE_SUFFIX},
    fs, io,
    path::Path,
};

fn digest(path: &Path) -> Result<String> {
    let mut f = fs::File::open(path).with_context(|| format!("无法读取 {}", path.display()))?;
    use std::io::Read;
    let mut hash = Sha256::new();
    let mut buffer = [0; 8192];
    loop {
        let n = f.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}

fn library(name: &str) -> String {
    format!("{DLL_PREFIX}shen_{name}{DLL_SUFFIX}")
}

pub(super) fn release(
    workspaces: &Workspaces,
    output: &Path,
    only: Option<&str>,
    monitor: bool,
    std: &Path,
) -> Result<()> {
    let bin = workspaces.native.join("target/shared/release");
    let launcher = workspaces.bot.join("target/launcher/release");
    let engine = digest(&bin.join(library("engine")))?;
    let runtime = digest(&bin.join(format!("shenbot{EXE_SUFFIX}")))?;
    fs::create_dir_all(output)?;
    let staging = tempfile::tempdir_in(output)?;
    let stage = staging.path();
    let mut files = Vec::new();
    for src in [
        bin.join(library("engine")),
        bin.join(format!("shenbot{EXE_SUFFIX}")),
        std.to_owned(),
    ] {
        let name = src.file_name().context("公共库缺少文件名")?;
        if only.is_some() {
            ensure!(
                digest(&output.join(name))? == digest(&src)?,
                "公共构建族发生变化；请停机整组发布"
            );
        } else {
            fs::copy(&src, stage.join(name))?;
            files.push(name.to_owned());
        }
    }
    if only.is_none() {
        let name = format!("shenctl{EXE_SUFFIX}");
        let src = launcher.join(&name);
        // Windows 不能原地替换正在运行的工具。未变化时无需写回。
        if !output.join(&name).is_file() || digest(&output.join(&name))? != digest(&src)? {
            fs::copy(src, stage.join(&name))?;
            files.push(name.into());
        }
    }
    for id in PLUGINS {
        if only.is_some_and(|p| p != id) || (id == "ds_monitor" && !monitor) {
            continue;
        }
        let file = format!("{id}{DLL_SUFFIX}");
        let sidecar = format!("{file}.json");
        fs::copy(bin.join(library(id)), stage.join(&file))?;
        let meta = serde_json::json!({"abi":1,"id":id,"engine":engine,"runtime":runtime,"sha256":digest(&stage.join(&file))?});
        fs::write(stage.join(&sidecar), serde_json::to_vec(&meta)?)?;
        files.push(file.into());
        files.push(sidecar.into());
    }
    // 先在同文件系统备齐产物，再逐文件原子替换，摘要最后可见；混合版本会被加载器拒绝。
    if only.is_none() && !output.join("shared.toml").try_exists()? {
        // 业务清单随插件仓更新；单独编译 Bot 或工具无需检出插件仓。
        let template = fs::read_to_string(workspaces.native.join("../docs/examples/shared.toml"))
            .context("无法读取 ica-plugin 的原生插件清单模板")?;
        let mut config = tempfile::NamedTempFile::new_in(output)?;
        use io::Write;
        config.write_all(
            template
                .replace(".dll", DLL_SUFFIX)
                .replace(".exe", EXE_SUFFIX)
                .as_bytes(),
        )?;
        config.persist_noclobber(output.join("shared.toml"))?;
    }
    for file in files {
        let target = output.join(&file);
        fs::rename(stage.join(&file), &target)
            .with_context(|| format!("无法替换 {}，整组更新请停机后重试", target.display()))?;
    }
    println!(
        "已发布 {} → {}",
        only.unwrap_or("单进程 Bot 及插件"),
        output.display()
    );
    Ok(())
}
