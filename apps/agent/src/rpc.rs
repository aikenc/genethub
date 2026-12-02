//! JSONL transport. Strict LF framing, stdout carries protocol frames only.

use genehub_proto::{AgentLiveEvent, SessionEvent, LIVE_METHOD};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

enum Frame {
    Live(SessionEvent),
    Reply(Value),
    /// Answered once everything queued before it has reached stdout.
    Flush(oneshot::Sender<()>),
}

/// Handle used by every part of the agent to emit frames. Cloning is cheap and
/// all writes funnel through one task, so frames never interleave.
#[derive(Clone)]
pub struct Emitter {
    tx: mpsc::UnboundedSender<Frame>,
}

impl Emitter {
    pub fn live(&self, event: SessionEvent) {
        // A closed channel means stdout is gone; nothing useful left to do.
        let _ = self.tx.send(Frame::Live(event));
    }

    pub fn reply(&self, id: Option<u64>, result: Option<Value>) {
        if let Some(id) = id {
            let _ = self.tx.send(Frame::Reply(serde_json::json!({
                "jsonrpc": "2.0", "id": id, "result": result
            })));
        }
    }

    pub fn reject(&self, id: Option<u64>, error: impl Into<String>) {
        if let Some(id) = id {
            let _ = self.tx.send(Frame::Reply(serde_json::json!({
                "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": error.into() }
            })));
        }
    }

    /// Waits for the write queue to drain. Call before exiting, otherwise
    /// pending frames die with the runtime.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Frame::Flush(tx)).is_ok() {
            let _ = rx.await;
        }
    }

    pub fn discard() -> Self {
        Self {
            tx: mpsc::unbounded_channel().0,
        }
    }

    #[cfg(test)]
    fn collector(sink: mpsc::UnboundedSender<Value>) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<Frame>();
        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                match frame {
                    Frame::Live(event) => {
                        if sink
                            .send(serde_json::to_value(event).expect("live event"))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Frame::Reply(value) => {
                        if sink.send(value).is_err() {
                            break;
                        }
                    }
                    Frame::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Emitter { tx }
    }

    #[cfg(test)]
    pub fn for_test(sink: mpsc::UnboundedSender<Value>) -> Self {
        Self::collector(sink)
    }
}

/// Spawns the writer task and returns its handle.
pub fn start_writer(session_id: Option<String>) -> Emitter {
    let session_id = session_id.unwrap_or_default();
    let (tx, mut rx) = mpsc::unbounded_channel::<Frame>();
    tokio::spawn(async move {
        let mut stdout = crate::os_io::stdout();
        while let Some(frame) = rx.recv().await {
            let value = match frame {
                Frame::Live(event) => serde_json::json!({
                    "jsonrpc": "2.0", "method": LIVE_METHOD,
                    "params": AgentLiveEvent { session_id: session_id.clone(), event }
                }),
                Frame::Reply(value) => value,
                Frame::Flush(done) => {
                    let _ = stdout.flush().await;
                    let _ = done.send(());
                    continue;
                }
            };
            if stdout
                .write_all(format!("{value}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
            let _ = stdout.flush().await;
        }
    });
    Emitter { tx }
}

/// Reads stdin as JSONL. Splits on `\n` only and tolerates a trailing `\r`;
/// Unicode line separators stay inside JSON strings where they belong.
pub fn start_reader() -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let mut lines = BufReader::new(crate::os_io::stdin()).split(b'\n');
        while let Ok(Some(chunk)) = lines.next_segment().await {
            let mut text = String::from_utf8_lossy(&chunk).into_owned();
            if text.ends_with('\r') {
                text.pop();
            }
            if text.trim().is_empty() {
                continue;
            }
            if tx.send(text).is_err() {
                break;
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_reach_the_sink_in_order() {
        let (sink, mut rx) = mpsc::unbounded_channel();
        let emitter = Emitter::for_test(sink);
        emitter.live(SessionEvent::TurnStarted {
            turn_id: "t".into(),
            started_at_ms: 0,
        });
        emitter.live(SessionEvent::TurnCanceled {
            turn_id: "t".into(),
        });
        emitter.flush().await;

        assert_eq!(rx.recv().await.unwrap()["type"], "turnStarted");
        assert_eq!(rx.recv().await.unwrap()["type"], "turnCanceled");
    }
}
