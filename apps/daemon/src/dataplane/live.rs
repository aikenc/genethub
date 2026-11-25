use std::sync::{Arc, Mutex};

use anyhow::Result;
use genehub_proto::{ErrorCode, ExchangeResponseHead, LiveOpen, SessionEvent};
use serde_json::json;
use tokio::sync::mpsc;

use super::endpoint::{send_error, send_protocol_error, PeerServices, ServerStream};
use crate::authz::StreamMethod;

pub(crate) type LiveReader = mpsc::Receiver<Arc<SessionEvent>>;

/// Both adapter input and admitted live streams use bounded ordered readers.
#[derive(Clone)]
pub(crate) struct LiveFeed {
    capacity: usize,
    state: Arc<Mutex<FeedState>>,
}

#[derive(Default)]
struct FeedState {
    revision: u64,
    readers: Vec<mpsc::Sender<Arc<SessionEvent>>>,
}

impl LiveFeed {
    pub(crate) fn new(capacity: usize) -> Self {
        Self { capacity, state: Default::default() }
    }

    pub(crate) fn revision(&self) -> u64 {
        self.state.lock().expect("live feed").revision
    }

    pub(crate) fn subscribe(&self) -> (u64, LiveReader) {
        let (writer, reader) = mpsc::channel(self.capacity);
        let mut state = self.state.lock().expect("live feed");
        state.readers.retain(|reader| !reader.is_closed());
        state.readers.push(writer);
        (state.revision, reader)
    }

    pub(crate) fn send(&self, event: SessionEvent) -> Option<()> {
        let mut state = self.state.lock().expect("live feed");
        state.revision += 1;
        if !state.readers.is_empty() {
            let update = Arc::new(event);
            state.readers.retain(|reader| reader.try_send(update.clone()).is_ok());
        }
        (!state.readers.is_empty()).then_some(())
    }

    pub(crate) fn close(&self) {
        self.state.lock().expect("live feed").readers.clear();
    }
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
        assert!(matches!(feed.subscribe().1.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }
}
