//! Shared ownership of an Agent process and its replies. The process protocol
//! determines which frames are replies and which are unsolicited updates.

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use tokio::sync::{oneshot, watch, Mutex};
use tokio::task::JoinHandle;

use crate::dataplane::stdio_sync::{write_frame, StdioSyncBridge};
use crate::os_process::{Child, ChildStdin, Command};

const INITIALIZE_BUDGET: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct LogRing(std::sync::Mutex<VecDeque<String>>);

impl LogRing {
    pub fn push(&self, line: String) {
        let mut lines = self.0.lock().expect("Agent logs");
        if lines.len() == 500 {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    pub fn tail(&self, count: usize) -> Vec<String> {
        let lines = self.0.lock().expect("Agent logs");
        lines
            .iter()
            .skip(lines.len().saturating_sub(count))
            .cloned()
            .collect()
    }
    pub fn append_tail(&self, message: &mut String, count: usize) {
        let tail = self.tail(count);
        if !tail.is_empty() {
            message.push('（');
            message.push_str(&tail.join(" / "));
            message.push('）');
        }
    }
}

#[derive(Debug)]
pub(super) enum CallError {
    Timeout,
    Gone(String),
    Remote(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => f.write_str("没有在限定时间内回应"),
            Self::Gone(why) => write!(f, "Agent 不在运行：{why}"),
            Self::Remote(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CallError {}

type Reply = oneshot::Sender<Result<Value, CallError>>;
type Pending = std::sync::Mutex<Option<HashMap<u64, Reply>>>;

struct Waiting<'a> {
    pending: &'a Pending,
    id: u64,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.lock().expect("Agent replies").as_mut() {
            pending.remove(&self.id);
        }
    }
}

pub(super) struct Peer {
    stdin: Mutex<ChildStdin>,
    pending: Arc<Pending>,
    next_id: AtomicU64,
    ended: watch::Receiver<bool>,
    child: Mutex<Option<Child>>,
    stdout: Mutex<Option<JoinHandle<()>>>,
    stderr: Mutex<Option<JoinHandle<()>>>,
    logs: Arc<LogRing>,
}

impl Peer {
    pub async fn launch(
        mut command: Command,
        target: String,
        logs: Arc<LogRing>,
        initialize: Value,
        ready: impl FnOnce(Value) -> Result<()>,
        on_notification: impl FnMut(&str, Value, &std::sync::Weak<Self>) + Send + 'static,
    ) -> Result<Arc<Self>> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        super::owned_child(&mut command);
        let child = command
            .spawn()
            .map_err(|error| anyhow!("无法启动 {target}：{error}"))?;
        let peer = Self::attach(child, target, logs, on_notification);
        let result = peer
            .call("initialize", initialize, INITIALIZE_BUDGET)
            .await
            .map_err(|error| anyhow!("Agent 没有完成握手：{error}"))
            .and_then(ready);
        if let Err(error) = result {
            peer.kill().await;
            let mut message = error.to_string();
            peer.logs.append_tail(&mut message, 5);
            return Err(anyhow!(message));
        }
        Ok(peer)
    }

    pub async fn reap(&self) -> Option<super::Ending> {
        let ending = self.ending().await;
        self.kill().await;
        ending
    }

    pub fn attach(
        mut child: Child,
        target: String,
        logs: Arc<LogRing>,
        mut on_notification: impl FnMut(&str, Value, &std::sync::Weak<Self>) + Send + 'static,
    ) -> Arc<Self> {
        let output = child.stdout.take().expect("stdout was piped");
        let errors = child.stderr.take().expect("stderr was piped");
        let stdin = child.stdin.take().expect("stdin was piped");
        let pending = Arc::new(Pending::new(Some(HashMap::new())));
        let (ended, exit) = watch::channel(false);

        let stderr = tokio::spawn({
            let logs = logs.clone();
            let target = target.clone();
            async move {
                let mut reader = StdioSyncBridge::new(errors, u64::MAX);
                while let Ok(Some(line)) = reader.read(false).await {
                    let line = String::from_utf8_lossy(line);
                    tracing::info!(target: "agent", "{target}: {line}");
                    logs.push(line.into_owned());
                }
            }
        });

        let peer = Arc::new(Self {
            stdin: Mutex::new(stdin),
            pending: pending.clone(),
            next_id: AtomicU64::new(1),
            ended: exit,
            child: Mutex::new(Some(child)),
            stdout: Mutex::new(None),
            stderr: Mutex::new(Some(stderr)),
            logs: logs.clone(),
        });
        let origin = Arc::downgrade(&peer);
        *peer.stdout.try_lock().expect("new Agent stdout") = Some(tokio::spawn(async move {
            let mut reader = StdioSyncBridge::new(output, u64::MAX);
            while let Ok(Some(line)) = reader.read(false).await {
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let Ok(mut frame) = serde_json::from_slice::<serde_json::Map<String, Value>>(line)
                else {
                    logs.push("[daemon] 无法解析 Agent 协议行".into());
                    continue;
                };
                if let Some(id) = frame.get("id").and_then(Value::as_u64) {
                    if frame.contains_key("method") {
                        continue;
                    }
                    let waiting = pending
                        .lock()
                        .expect("Agent replies")
                        .as_mut()
                        .and_then(|waiting| waiting.remove(&id));
                    if let Some(reply) = waiting {
                        let result = match frame.remove("error") {
                            Some(error) => Err(CallError::Remote(
                                error["message"]
                                    .as_str()
                                    .unwrap_or("Agent 返回了错误")
                                    .into(),
                            )),
                            None => Ok(frame.remove("result").unwrap_or_default()),
                        };
                        let _ = reply.send(result);
                    }
                } else if let Some(method) = frame.remove("method").and_then(|method| {
                    if let Value::String(value) = method {
                        Some(value)
                    } else {
                        None
                    }
                }) {
                    on_notification(&method, frame.remove("params").unwrap_or_default(), &origin);
                }
            }
            // Removing the table also refuses calls registered after EOF.
            pending.lock().expect("Agent replies").take();
            ended.send_replace(true);
            tracing::info!(target: "agent", "{target}: exited");
        }));
        peer
    }

    pub fn exited(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut ended = self.ended.clone();
        async move {
            let _ = ended.wait_for(|exited| *exited).await;
        }
    }

    pub async fn active_pid(&self) -> Option<u32> {
        self.child.lock().await.as_ref().and_then(Child::id)
    }

    async fn send(&self, frame: &Value) -> anyhow::Result<()> {
        write_frame(&mut *self.stdin.lock().await, frame).await
    }

    pub async fn notify(&self, method: &str, params: Value) -> anyhow::Result<()> {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value, CallError> {
        self.call_if(method, params, deadline, || Ok(())).await
    }

    /// Check ownership under the writer lock so a close can follow a start
    /// already on the pipe or prevent one that has not been written yet.
    pub async fn call_if(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
        admit: impl FnOnce() -> Result<(), CallError>,
    ) -> Result<Value, CallError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .expect("Agent replies")
            .as_mut()
            .ok_or_else(exited)?
            .insert(id, sender);
        let _waiting = Waiting {
            pending: &self.pending,
            id,
        };
        tokio::time::timeout(deadline, async {
            {
                let mut stdin = self.stdin.lock().await;
                admit()?;
                write_frame(&mut *stdin, &frame)
                    .await
                    .map_err(|error| CallError::Gone(error.to_string()))?;
            }
            receiver.await.map_err(|_| exited())?
        })
        .await
        .map_err(|_| CallError::Timeout)?
    }

    pub async fn ending(&self) -> Option<super::Ending> {
        super::ending(&self.child).await
    }

    pub async fn diagnose(&self, label: &str, ending: Option<super::Ending>) -> String {
        settle(&self.stderr).await;
        let mut message = match ending {
            Some(ending) => ending.describe(label),
            None => format!("{label} 意外退出了"),
        };
        let tail = self.logs.tail(20);
        if tail.is_empty() {
            message.push_str("，而且它什么都没说。日志里有它这一趟的全部输出。");
        } else {
            message.push_str(&format!(": {}", tail.join(" / ")));
        }
        message
    }

    pub async fn close(&self) -> anyhow::Result<()> {
        super::close_child(&self.child).await
    }

    pub async fn kill(&self) {
        if let Err(error) = self.close().await {
            tracing::warn!(%error, "could not confirm the Agent process exited");
        }
        settle(&self.stdout).await;
        settle(&self.stderr).await;
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        for task in [self.stdout.get_mut(), self.stderr.get_mut()]
            .into_iter()
            .flatten()
        {
            task.abort();
        }
    }
}

fn exited() -> CallError {
    CallError::Gone("进程已退出".into())
}

async fn settle(task: &Mutex<Option<JoinHandle<()>>>) {
    let mut task = task.lock().await;
    if let Some(mut running) = task.take() {
        if tokio::time::timeout(Duration::from_secs(1), &mut running)
            .await
            .is_err()
        {
            running.abort();
        }
    }
}
