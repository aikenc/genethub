use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use genehub_proto::{ErrorCode, ItemDelta, LiveOpen, SessionEvent};
use serde_json::json;
use tokio::sync::watch;

use super::endpoint::{send_error, send_protocol_error, PeerServices, ServerStream};
use crate::authz::StreamMethod;

/// Wire records carry only current execution output and handoff.
#[derive(Clone, serde::Serialize)]
pub(crate) struct LiveDelta {
    #[serde(flatten)]
    pub(crate) event: SessionEvent,
    #[serde(rename = "turnModelId", skip_serializing_if = "Option::is_none")]
    pub(crate) turn_model_id: Option<Option<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SessionPublication {
    Activity,
    History,
    LiveOnly,
}

impl SessionPublication {
    pub(crate) fn for_event(event: &SessionEvent) -> Option<Self> {
        use SessionEvent::*;
        Some(match event {
            TurnStarted { .. }
            | TurnCompleted { .. }
            | TurnFailed { .. }
            | TurnCanceled { .. }
            | PermissionRequested { .. }
            | PermissionResolved { .. }
            | SessionStatusChanged { .. } => Self::Activity,
            Item { .. } => Self::History,
            ItemDelta { .. } | TurnProgress { .. } => Self::LiveOnly,
            ModelChanged { .. }
            | ModeChanged { .. }
            | EffortChanged { .. }
            | FastChanged { .. }
            | RuntimeAxisChanged { .. }
            | TitleChanged { .. } => return None,
        })
    }
}

type EventQueue<T> = Arc<Mutex<VecDeque<Arc<T>>>>;
type Coalescer<T> = fn(&mut Arc<T>, &T) -> bool;

pub struct LiveReader<T = SessionEvent> {
    queue: EventQueue<T>,
    ready: watch::Receiver<()>,
}

impl<T> LiveReader<T> {
    pub(crate) fn try_recv(&mut self) -> Option<Arc<T>> {
        self.queue.lock().expect("live reader").pop_front()
    }

    pub(crate) async fn recv(&mut self) -> Option<Arc<T>> {
        loop {
            if let Some(event) = self.try_recv() {
                return Some(event);
            }
            if self.ready.changed().await.is_err() {
                return self.try_recv();
            }
        }
    }
}

/// Both adapter input and admitted live streams use bounded ordered readers.
#[derive(Clone)]
pub(crate) struct LiveFeed<T = SessionEvent> {
    capacity: usize,
    coalesce: Option<Coalescer<T>>,
    state: Arc<Mutex<FeedState<T>>>,
}

struct FeedState<T> {
    revision: u64,
    readers: Vec<(EventQueue<T>, watch::Sender<()>)>,
}

impl LiveFeed<SessionEvent> {
    pub(crate) fn adapter(capacity: usize) -> Self {
        Self {
            coalesce: Some(merge_text),
            ..Self::new(capacity)
        }
    }
}

impl<T> LiveFeed<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            coalesce: None,
            state: Arc::new(Mutex::new(FeedState {
                revision: 0,
                readers: Vec::new(),
            })),
        }
    }

    pub(crate) fn revision(&self) -> u64 {
        self.state.lock().expect("live feed").revision
    }

    pub(crate) fn subscribe(&self) -> (u64, LiveReader<T>) {
        let queue = EventQueue::<T>::default();
        let (writer, ready) = watch::channel(());
        let mut state = self.state.lock().expect("live feed");
        state.readers.retain(|(_, reader)| !reader.is_closed());
        state.readers.push((queue.clone(), writer));
        (state.revision, LiveReader { queue, ready })
    }

    pub(crate) fn send(&self, event: T) -> Option<()> {
        let mut state = self.state.lock().expect("live feed");
        state.revision += 1;
        if state.readers.is_empty() {
            return None;
        }
        let update = Arc::new(event);
        state.readers.retain(|(queue, reader)| {
            if reader.is_closed() {
                return false;
            }
            let mut queue = queue.lock().expect("live reader");
            // Batch only raw input. Every admitted wire record advances its cut once.
            if queue.len() >= self.capacity / 2
                && self
                    .coalesce
                    .is_some_and(|merge| queue.back_mut().is_some_and(|tail| merge(tail, &update)))
            {
                return true;
            }
            if queue.len() == self.capacity {
                queue.clear();
                return false;
            }
            let was_empty = queue.is_empty();
            queue.push_back(update.clone());
            if was_empty {
                reader.send_replace(());
            }
            true
        });
        (!state.readers.is_empty()).then_some(())
    }

    pub(crate) fn close(&self) {
        self.state.lock().expect("live feed").readers.clear();
    }
}

fn merge_text(previous: &mut Arc<SessionEvent>, update: &SessionEvent) -> bool {
    let SessionEvent::ItemDelta {
        turn_id,
        item_id,
        delta: ItemDelta::Text { delta },
    } = update
    else {
        return false;
    };
    let SessionEvent::ItemDelta {
        turn_id: previous_turn,
        item_id: previous_item,
        delta: ItemDelta::Text { delta: text },
    } = previous.as_ref()
    else {
        return false;
    };
    if previous_turn != turn_id || previous_item != item_id || text.len() + delta.len() > 16 * 1024
    {
        return false;
    }
    if let SessionEvent::ItemDelta {
        delta: ItemDelta::Text { delta: text },
        ..
    } = Arc::make_mut(previous)
    {
        text.push_str(delta);
        return true;
    }
    false
}

pub(super) async fn handle(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    let body = stream.read_body(8192).await?;
    let open: LiveOpen = match serde_json::from_slice(&body) {
        Ok(open) => open,
        Err(_) => return send_error(stream, ErrorCode::BadRequest, "invalid live scope").await,
    };
    let (base, mut receiver) = match services.state.sessions.open_live(&open.session_id).await {
        Ok(events) => events,
        Err(error) => {
            return send_protocol_error(stream, crate::router::protocol_failure(error)).await
        }
    };
    let allowed = || services.stream_admitted(StreamMethod::Live);
    if !allowed() {
        return send_error(stream, ErrorCode::Forbidden, "live authorization revoked").await;
    }

    stream
        .respond_messages(json!({"baseRevision": base, "sessionId": open.session_id}))
        .await?;
    while let Some(update) = receiver.recv().await {
        if !allowed() {
            break;
        }
        let delta: &LiveDelta = &update;
        stream.write_message(delta).await?;
    }
    stream.finish().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_reader_is_detached_without_delaying_other_receivers() {
        let feed = LiveFeed::new(1024);
        let (base, mut stalled) = feed.subscribe();
        let (_, mut current) = feed.subscribe();
        assert_eq!(base, 0);
        for index in 1..=1025 {
            let event = SessionEvent::TitleChanged {
                title: index.to_string(),
            };
            assert!(feed.send(event.clone()).is_some());
            assert_eq!(*current.try_recv().unwrap(), event);
        }
        assert!(stalled.ready.has_changed().is_err());
        assert!(stalled.try_recv().is_none());
        assert_eq!(feed.revision(), 1025);
        assert!(feed.subscribe().1.try_recv().is_none());
    }

    #[test]
    fn the_wire_carries_the_execution_model_at_start_without_a_metadata_event() {
        let started = SessionEvent::TurnStarted {
            turn_id: "t1".into(),
            started_at_ms: 1,
        };
        assert_eq!(
            SessionPublication::for_event(&started),
            Some(SessionPublication::Activity)
        );
        let delta = LiveDelta {
            event: started.clone(),
            turn_model_id: Some(Some("executed".into())),
        };
        let record = serde_json::to_value(delta).unwrap();
        assert_eq!(record["type"], "turnStarted");
        assert_eq!(record["turnModelId"], "executed");
        assert_eq!(
            serde_json::from_value::<SessionEvent>(record).unwrap(),
            started
        );
        assert_eq!(
            SessionPublication::for_event(&SessionEvent::ModelChanged {
                model_id: "selected".into()
            }),
            None
        );
    }

    #[tokio::test]
    async fn adapter_batches_a_text_burst_without_reordering_the_terminal() {
        let feed = LiveFeed::adapter(32);
        let (_, mut reader) = feed.subscribe();
        let mut expected = String::new();
        for index in 0..4000 {
            let delta = format!("f{index} ");
            expected.push_str(&delta);
            assert!(feed
                .send(SessionEvent::ItemDelta {
                    turn_id: "turn".into(),
                    item_id: "assistant".into(),
                    delta: ItemDelta::Text { delta },
                })
                .is_some());
        }
        let barrier = SessionEvent::TurnCanceled {
            turn_id: "turn".into(),
        };
        assert!(feed.send(barrier.clone()).is_some());
        feed.close();
        let mut actual = String::new();
        loop {
            let event = reader.recv().await.unwrap();
            match event.as_ref() {
                SessionEvent::ItemDelta {
                    delta: ItemDelta::Text { delta },
                    ..
                } => {
                    assert!(delta.len() <= 16 * 1024);
                    actual.push_str(delta);
                }
                event => {
                    assert_eq!(*event, barrier);
                    break;
                }
            }
        }
        assert_eq!(actual, expected);
        assert!(reader.recv().await.is_none());
    }
}
