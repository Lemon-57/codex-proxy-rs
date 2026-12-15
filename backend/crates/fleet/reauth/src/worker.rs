//! 预置协议运行环境与有界子进程管道
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]

use crate::{host::fault, sdk::PluginFault};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
};

#[derive(Default)]
pub struct Output {
    pub step: String,
    pub result: Option<Value>,
    pub drained: bool,
}
pub struct Worker {
    pub child: Child,
    pub output: Arc<Mutex<Output>>,
    pub started: u64,
    pub flow: String,
    pub snapshot: Value,
    pub request_id: String,
    pub account_id: String,
    pub is_import: bool,
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// 部署时预先解包到 `<data_dir>/runtime` 的协议运行环境
#[derive(Clone)]
pub struct Runtime {
    runtime_dir: PathBuf,
    tmp_dir: PathBuf,
    ready: Arc<AtomicBool>,
}
const RUNTIME_CHECK: &str = "from selfcheck import check_runtime; check_runtime()";
const TERMINAL_EVENTS: [&str; 11] = [
    "complete",
    "free_fallback",
    "forced_workspace",
    "forced_free",
    "team_upgrade",
    "workspace_recovered",
    "same_workspace",
    "mailshop_rt",
    "sessions_cleaned",
    "sessions_verified",
    "error",
];

#[cfg(debug_assertions)]
fn test_command() -> Option<Command> {
    let python = std::env::var("RS_REAUTH_TEST_PYTHON").ok()?;
    let script = std::env::var("RS_REAUTH_TEST_WORKER").ok()?;
    let mut command = Command::new(python);
    command.arg("-B").arg(script);
    Some(command)
}

impl Runtime {
    #[must_use]
    pub fn new(data_dir: &Path) -> Self {
        Self {
            runtime_dir: data_dir.join("runtime"),
            tmp_dir: data_dir.join("tmp"),
            ready: Arc::new(AtomicBool::new(false)),
        }
    }
    pub fn cleanup(&self) -> Result<(), PluginFault> {
        self.ready.store(false, Ordering::SeqCst);
        Ok(())
    }
    fn ensure_runtime(&self) -> Result<&Path, PluginFault> {
        let root = self.runtime_dir.as_path();
        if !root.is_dir() {
            return Err(fault(
                "登录协议运行环境缺失，请先在数据目录的 runtime 下解包协议运行环境",
            ));
        }
        for required in [
            "usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
            "usr/local/bin/python3.11",
            "protocol/runner.py",
        ] {
            if !root.join(required).is_file() {
                return Err(fault(
                    "登录协议运行环境不完整，请重新解包数据目录下的 runtime",
                ));
            }
        }
        Ok(root)
    }
    fn ensure_tmp(&self) -> Result<&Path, PluginFault> {
        if !self.tmp_dir.is_dir() {
            std::fs::create_dir_all(&self.tmp_dir)
                .map_err(|_| fault("协议临时目录创建失败，请检查数据目录权限"))?;
        }
        Ok(self.tmp_dir.as_path())
    }
    fn python(&self) -> Result<Command, PluginFault> {
        let root = self.ensure_runtime()?;
        let tmp = self.ensure_tmp()?;
        let mut command = Command::new(root.join("usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2"));
        command
            .arg("--library-path")
            .arg(format!(
                "{}/usr/local/lib:{}/usr/lib/x86_64-linux-gnu",
                root.display(),
                root.display()
            ))
            .arg(root.join("usr/local/bin/python3.11"))
            .arg("-B");
        command
            .env_clear()
            .env("PYTHONHOME", root.join("usr/local"))
            .env("PYTHONPATH", root.join("protocol"))
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("TMPDIR", tmp)
            .env(
                "SSL_CERT_FILE",
                root.join("etc/ssl/certs/ca-certificates.crt"),
            )
            .env("HOME", tmp)
            .env("LANG", "C.UTF-8");
        Ok(command)
    }
    pub async fn prepare(&self) -> Result<(), PluginFault> {
        if self.ready.load(Ordering::SeqCst) {
            return Ok(());
        }
        #[cfg(debug_assertions)]
        if test_command().is_some() {
            self.ready.store(true, Ordering::SeqCst);
            return Ok(());
        }
        let mut command = self.python()?;
        let spawned = command
            .arg("-c")
            .arg(RUNTIME_CHECK)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| fault("协议进程无法启动，请检查插件数据盘的执行权限"))?;
        let mut child = RunningChild::new(spawned);
        let Some(status) = child.wait_exit(Duration::from_secs(20)).await else {
            child.kill().await;
            return Err(fault("协议运行环境自检超时或进程异常"));
        };
        if !status.success() {
            return Err(fault("协议依赖自检失败，尚未发起账号登录"));
        }
        self.ready.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn command(&self) -> Result<Command, PluginFault> {
        #[cfg(debug_assertions)]
        if let Some(command) = test_command() {
            return Ok(command);
        }
        let mut command = self.python()?;
        let root = self.ensure_runtime()?;
        command.arg(root.join("protocol/runner.py"));
        Ok(command)
    }
    #[expect(clippy::too_many_arguments, reason = "保留原插件 Worker 启动参数")]
    pub async fn start(
        &self,
        input: Value,
        flow: String,
        snapshot: Value,
        request_id: String,
        account_id: String,
        is_import: bool,
        notify: Arc<tokio::sync::Notify>,
    ) -> Result<Worker, PluginFault> {
        self.prepare().await?;
        let mut command = self.command()?;
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| fault("协议进程启动失败"))?;
        let stdout = child.stdout.take().ok_or_else(|| fault("协议通道不可用"))?;
        let mut stdin = child.stdin.take().ok_or_else(|| fault("协议通道不可用"))?;
        let bytes = serde_json::to_vec(&input).map_err(|_| fault("协议请求无效"))?;
        stdin
            .write_all(&bytes)
            .await
            .map_err(|_| fault("协议进程不可用"))?;
        stdin
            .shutdown()
            .await
            .map_err(|_| fault("协议进程不可用"))?;
        let output = Arc::new(Mutex::new(Output::default()));
        let target = Arc::clone(&output);
        let wake = Arc::clone(&notify);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout.take(131072));
            let mut line = String::new();
            loop {
                line.clear();
                if !matches!(reader.read_line(&mut line).await, Ok(n) if n > 0) {
                    break;
                }
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    break;
                };
                let Ok(mut data) = target.lock() else {
                    break;
                };
                match value["event"].as_str() {
                    Some("step") => {
                        data.step = match value["step"].as_str() {
                            Some("session") => "session",
                            Some("session_restart") => "session_restart",
                            Some("login") => "login",
                            Some("mailshop_rt") => "mailshop_rt",
                            Some("mfa") => "mfa",
                            Some("phone_resume") => "phone_resume",
                            Some("other_sessions") => "other_sessions",
                            Some("verify_refresh") => "verify_refresh",
                            _ => "running",
                        }
                        .into();
                    }
                    Some(
                        "complete"
                        | "free_fallback"
                        | "forced_workspace"
                        | "forced_free"
                        | "team_upgrade"
                        | "workspace_recovered"
                        | "same_workspace"
                        | "mailshop_rt"
                        | "sessions_cleaned"
                        | "sessions_verified"
                        | "error",
                    ) => {
                        data.result = Some(value);
                        wake.notify_one();
                        break;
                    }
                    _ => break,
                }
            }
            if let Ok(mut data) = target.lock() {
                data.drained = true;
            }
            wake.notify_one();
        });
        Ok(Worker {
            child,
            output,
            started: crate::host::now(),
            flow,
            snapshot,
            request_id,
            account_id,
            is_import,
        })
    }

    /// 一次性运行 `runner.py` 并返回终态事件；不占用后台任务锁
    pub async fn run_once(&self, input: Value, timeout: Duration) -> Result<Value, PluginFault> {
        self.prepare().await?;
        let mut command = self.command()?;
        let bytes = serde_json::to_vec(&input).map_err(|_| fault("协议请求无效"))?;
        let deadline = tokio::time::Instant::now().checked_add(timeout);
        let spawned = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| fault("协议进程启动失败"))?;
        let mut child = RunningChild::new(spawned);
        let stdout = match child
            .child
            .as_mut()
            .and_then(|process| process.stdout.take())
        {
            Some(stdout) => stdout,
            None => {
                child.kill().await;
                return Err(fault("协议通道不可用"));
            }
        };
        let mut stdin = match child
            .child
            .as_mut()
            .and_then(|process| process.stdin.take())
        {
            Some(stdin) => stdin,
            None => {
                child.kill().await;
                return Err(fault("协议通道不可用"));
            }
        };
        let write = async {
            stdin
                .write_all(&bytes)
                .await
                .map_err(|_| fault("协议进程不可用"))?;
            stdin.shutdown().await.map_err(|_| fault("协议进程不可用"))
        };
        let written = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, write).await,
            None => Ok(write.await),
        };
        drop(stdin);
        match written {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                child.kill().await;
                return Err(error);
            }
            Err(_) => {
                child.kill().await;
                return Err(fault("协议登录超时，未自动重试"));
            }
        }
        let read = read_terminal(stdout);
        let terminal = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, read).await,
            None => Ok(read.await),
        };
        match terminal {
            Ok(Ok(value)) => {
                child.finish().await;
                Ok(value)
            }
            Ok(Err(error)) => {
                child.kill().await;
                Err(error)
            }
            Err(_) => {
                child.kill().await;
                Err(fault("协议登录超时，未自动重试"))
            }
        }
    }
}

struct RunningChild {
    child: Option<Child>,
}

impl RunningChild {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    async fn wait_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let child = self.child.as_mut()?;
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(Ok(status)) => {
                self.child = None;
                Some(status)
            }
            Ok(Err(_)) | Err(_) => None,
        }
    }

    async fn kill(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill().await;
        }
        self.child = None;
    }

    async fn finish(&mut self) {
        let Some(child) = self.child.as_mut() else {
            return;
        };
        let waited = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
        if matches!(waited, Ok(Ok(_))) {
            self.child = None;
            return;
        }
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill().await;
        }
        self.child = None;
    }
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                drop(handle.spawn(async move {
                    let _ = child.wait().await;
                }));
            }
        }
    }
}

async fn read_terminal(stdout: ChildStdout) -> Result<Value, PluginFault> {
    let mut reader = BufReader::new(stdout.take(131072));
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader
            .read_line(&mut line)
            .await
            .map_err(|_| fault("协议输出读取失败"))?;
        if bytes == 0 {
            return Err(fault("协议进程已退出，未取得有效回调"));
        }
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            return Err(fault("协议输出格式无效"));
        };
        match value["event"].as_str() {
            Some("step") => continue,
            Some(event) if TERMINAL_EVENTS.contains(&event) => return Ok(value),
            _ => return Err(fault("协议事件无效")),
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::*;

    #[test]
    fn missing_runtime_directory_is_reported_without_panicking() {
        let root = std::env::temp_dir().join("reauth-missing-runtime-fixture");
        let runtime = Runtime::new(&root);
        assert!(
            runtime
                .ensure_runtime()
                .err()
                .is_some_and(|error| error.message.contains("运行环境缺失"))
        );
    }
}
