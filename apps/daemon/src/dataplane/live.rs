use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use genehub_proto::{ErrorCode, ExchangeResponseHead, ItemDelta, LiveOpen, SessionEvent};
use serde_json::json;
use tokio::sync::watch;

use super::endpoint::{send_error, send_protocol_error, PeerServices, ServerStream};
use crate::authz::StreamMethod;

type EventQueue = Arc<Mutex<VecDeque<Arc<SessionEvent>>>>;

pub struct LiveReader {
    queue: EventQueue,
    ready: watch::Receiver<()>,
}

impl LiveReader {
    pub(crate) fn is_closed(&self) -> bool {
        self.ready.has_changed().is_err()
    }

    pub(crate) fn try_recv(&mut self) -> Option<Arc<SessionEvent>> {
        self.queue.lock().expect("live reader").pop_front()
    }

    pub(crate) async fn recv(&mut self) -> Option<Arc<SessionEvent>> {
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
pub(crate) struct LiveFeed {
    capacity: usize,
    coalesce: bool,
    state: Arc<Mutex<FeedState>>,
}

#[derive(Default)]
struct FeedState {
    revision: u64,
    readers: Vec<(EventQueue, watch::Sender<()>)>,
}

impl LiveFeed {
    pub(crate) fn new(capacity: usize) -> Self {
        Self { capacity, coalesce: false, state: Default::default() }
    }

    pub(crate) fn adapter(capacity: usize) -> Self {
        Self { coalesce: true, ..Self::new(capacity) }
    }

    pub(crate) fn revision(&self) -> u64 {
        self.state.lock().expect("live feed").revision
    }

    pub(crate) fn subscribe(&self) -> (u64, LiveReader) {
        let queue = EventQueue::default();
        let (writer, ready) = watch::channel(());
        let mut state = self.state.lock().expect("live feed");
        state.readers.retain(|(_, reader)| !reader.is_closed());
        state.readers.push((queue.clone(), writer));
        (state.revision, LiveReader { queue, ready })
    }

    pub(crate) fn send(&self, event: SessionEvent) -> Option<()> {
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
            if self.coalesce
                && queue.len() >= self.capacity / 2
                && queue.back_mut().is_some_and(|tail| merge_text(tail, &update))
            {
                return true;
            }
            if queue.len() == self.capacity {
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
        turn_id, item_id, delta: ItemDelta::Text { delta },
    } = update else {
        return false;
    };
    let SessionEvent::ItemDelta {
        turn_id: previous_turn, item_id: previous_item, delta: ItemDelta::Text { delta: text },
    } = previous.as_ref() else {
        return false;
    };
    if previous_turn != turn_id || previous_item != item_id || text.len() + delta.len() > 16 * 1024 {
        return false;
    }
    if let SessionEvent::ItemDelta { delta: ItemDelta::Text { delta: text }, .. } = Arc::make_mut(previous) {
        text.push_str(delta);
        return true;
    }
    false
}

pub(super) async fn handle(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    let body = stream.read_body(8192).await?;
    let open: LiveOpen = match serde_json::from_slice(&body) {
        Ok(open) => open,
        Err(_) => {
            return send_error(stream, 400, ErrorCode::BadRequest, "invalid live scope").await
        }
    };
    let (base, mut receiver) = match services.state.sessions.open_live(&open.session_id).await {
        Ok(events) => events,
        Err(error) => {
            return send_protocol_error(stream, crate::router::protocol_failure(error)).await
        }
    };
    let allowed =
        || services.admission_valid() && services.principal().permits_stream(StreamMethod::Live);
    if !allowed() {
        return send_error(
            stream,
            403,
            ErrorCode::Forbidden,
            "live authorization revoked",
        )
        .await;
    }

    stream
        .respond(&ExchangeResponseHead {
            status: 200,
            metadata: json!({"codec": "json-u32be", "baseRevision": base, "sessionId": open.session_id}),
            body_length: None,
            error: None,
        })
        .await?;
    while let Some(update) = receiver.recv().await {
        if receiver.is_closed() || !allowed() {
            break;
        }
        stream.write_message(update.as_ref()).await?;
    }
    stream.finish().await
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_reader_is_detached_without_delaying_other_receivers() {
        let feed = LiveFeed::new(1024);
        let (base, stalled) = feed.subscribe();
        let (_, mut current) = feed.subscribe();
        assert_eq!(base, 0);
        for index in 1..=1025 {
            let event = SessionEvent::TitleChanged { title: index.to_string() };
            assert!(feed.send(event.clone()).is_some());
            assert_eq!(*current.try_recv().unwrap(), event);
        }
        assert!(stalled.is_closed());
        assert_eq!(feed.revision(), 1025);
        assert!(feed.subscribe().1.try_recv().is_none());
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
        let barrier = SessionEvent::TurnCanceled { turn_id: "turn".into() };
        assert!(feed.send(barrier.clone()).is_some());
        feed.close();
        let mut actual = String::new();
        loop {
            let event = reader.recv().await.unwrap();
            match event.as_ref() {
                SessionEvent::ItemDelta { delta: ItemDelta::Text { delta }, .. } => {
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
