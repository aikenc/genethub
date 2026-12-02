//! Shared ownership of an Agent process and its replies. The process protocol
//! determines which frames are replies and which are unsolicited updates.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{oneshot, watch, Mutex};
use tokio::task::JoinHandle;

use crate::dataplane::stdio_sync::{write_frame, StdioSyncBridge};
use crate::os_process::{Child, ChildStdin};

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
}

pub(super) enum Wire {
    Builtin,
    Script,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum ReplyId {
    Builtin(String),
    Script(u64),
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
type Pending = std::sync::Mutex<Option<HashMap<ReplyId, Reply>>>;

struct Waiting<'a> {
    pending: &'a Pending,
    id: ReplyId,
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
    pub fn attach(
        mut child: Child,
        wire: Wire,
        target: String,
        logs: Arc<LogRing>,
        mut on_frame: impl FnMut(Value, &std::sync::Weak<Self>) + Send + 'static,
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
                let Ok(frame) = serde_json::from_slice::<Value>(line) else {
                    logs.push("[daemon] 无法解析 Agent 协议行".into());
                    continue;
                };
                if let Some(id) = wire.reply_id(&frame) {
                    let waiting = pending
                        .lock()
                        .expect("Agent replies")
                        .as_mut()
                        .and_then(|waiting| waiting.remove(&id));
                    if let Some(reply) = waiting {
                        let _ = reply.send(wire.reply(frame));
                    }
                } else {
                    on_frame(frame, &origin);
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

    pub async fn send(&self, frame: &Value) -> anyhow::Result<()> {
        write_frame(&mut *self.stdin.lock().await, frame).await
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value, CallError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.request(ReplyId::Script(id), &frame, deadline).await
    }

    pub async fn builtin_call(
        &self,
        id: String,
        frame: &Value,
        deadline: Duration,
    ) -> Result<Value, CallError> {
        self.request(ReplyId::Builtin(id), frame, deadline).await
    }

    async fn request(
        &self,
        id: ReplyId,
        frame: &Value,
        deadline: Duration,
    ) -> Result<Value, CallError> {
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .expect("Agent replies")
            .as_mut()
            .ok_or_else(exited)?
            .insert(id.clone(), sender);
        let _waiting = Waiting {
            pending: &self.pending,
            id,
        };
        tokio::time::timeout(deadline, async {
            self.send(frame)
                .await
                .map_err(|error| CallError::Gone(error.to_string()))?;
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
            tracing::warn!(%error, "could not confirm the Agent script exited");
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

impl Wire {
    fn reply_id(&self, frame: &Value) -> Option<ReplyId> {
        match self {
            Self::Builtin if frame["type"] == "response" => {
                frame["id"].as_str().map(|id| ReplyId::Builtin(id.into()))
            }
            Self::Script if frame["method"].as_str().is_none() => {
                frame["id"].as_u64().map(ReplyId::Script)
            }
            _ => None,
        }
    }

    fn reply(&self, mut frame: Value) -> Result<Value, CallError> {
        match self {
            Self::Builtin => Ok(frame),
            Self::Script if frame.get("error").is_some() => Err(CallError::Remote(
                frame["error"]["message"]
                    .as_str()
                    .unwrap_or("Agent 脚本返回了错误")
                    .into(),
            )),
            Self::Script => Ok(frame.get_mut("result").map(Value::take).unwrap_or_default()),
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
