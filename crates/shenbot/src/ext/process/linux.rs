//! Linux 在回收组长前清理同组后代，避免进程组号被复用。
use std::{io, os::fd::AsRawFd, process::ExitStatus};

use tokio::{
    process::{self, Command},
    signal::unix::{Signal, SignalKind, signal},
};

pub(super) fn configure(command: &mut Command) -> io::Result<Signal> {
    command.process_group(0);
    // 先订阅再启动，极短命的插件也不会漏掉退出通知。
    signal(SignalKind::child())
}

pub(super) fn tune_pipe(pipe: &impl AsRawFd) {
    // 借用的管道在调用期间有效；系统配额不足时继续使用原容量。
    if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETPIPE_SZ, 128 * 1024) } == -1 {
        tracing::debug!(error = %io::Error::last_os_error(), "插件管道无法扩容，保留原容量");
    }
}

pub(super) struct Child {
    inner: process::Child,
    sigchld: Signal,
    group: Option<libc::pid_t>,
}

impl Child {
    pub(super) fn new(inner: process::Child, sigchld: Signal) -> Self {
        // process_group(0) 在 exec 前完成，组号就是新子进程的 PID。
        let group = inner.id().map(|id| id as libc::pid_t);
        Self {
            inner,
            sigchld,
            group,
        }
    }

    pub(super) async fn wait(&mut self) -> io::Result<ExitStatus> {
        // SIGCHLD 可能来自其他子进程。先观察退出，不调用会释放 PID 的 wait/try_wait。
        while self.group.is_some() {
            if self.sigchld.recv().await.is_none() {
                return Err(io::Error::other("插件退出通知已关闭"));
            }
            self.terminate_group(false)?;
        }
        self.inner.wait().await
    }

    pub(super) async fn kill(&mut self) -> io::Result<()> {
        self.terminate_group(true)?;
        // 组长若自行迁出进程组，仍单独终止并等待这个直接子进程。
        self.inner.kill().await
    }

    fn terminate_group(&mut self, force: bool) -> io::Result<()> {
        let Some(pid) = self.group else {
            return Ok(());
        };
        // 不允许 kill(0)、kill(-1) 或向宿主所在组发信号。
        if pid <= 1 || pid == unsafe { libc::getpgrp() } {
            return Err(io::Error::other("拒绝终止无效的插件进程组"));
        }
        // 强制终止也先用 waitid 验证直接子进程归属；ECHILD 时绝不使用旧组号。
        if !exited(pid)? && !force {
            return Ok(());
        }
        // 本对象独占组长的 wait；即使组长已退出，未回收的 PID 仍占用组号。
        if unsafe { libc::kill(-pid, libc::SIGKILL) } == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        // 在首次可能回收组长的 await 之前解除守卫，取消等待或重复 kill 均不会再发信号。
        self.group = None;
        Ok(())
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if let Err(error) = self.terminate_group(true) {
            tracing::warn!(%error, "终止插件进程组失败");
        }
        // Tokio 的 kill_on_drop 兜底终止并回收直接子进程。
    }
}

fn exited(pid: libc::pid_t) -> io::Result<bool> {
    loop {
        // WNOHANG 无事件时 si_pid 为零；WNOWAIT 将退出状态留给 Tokio。
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        // info 为有效的可写缓冲区，只查询指定的直接子进程。
        if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) } == 0 {
            return Ok(unsafe { info.si_pid() } == pid);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}
