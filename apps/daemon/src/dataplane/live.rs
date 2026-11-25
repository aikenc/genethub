use std::sync::{Arc, Mutex};

use anyhow::Result;
use genehub_proto::{ErrorCode, ExchangeResponseHead, LiveOpen, SequencedEvent, SessionEvent};
use serde_json::json;
use tokio::sync::mpsc;

use super::endpoint::{send_error, send_protocol_error, PeerServices, ServerStream};
use crate::authz::StreamMethod;

type Update = Arc<SequencedEvent>;
pub(crate) type LiveReader = mpsc::Receiver<Update>;

/// Live updates share one payload, and readers with full queues detach.
#[derive(Default)]
pub(crate) struct LiveFeed(Mutex<(u64, Vec<mpsc::Sender<Update>>)>);

impl LiveFeed {
    pub(crate) fn revision(&self) -> u64 {
        self.0.lock().expect("live feed").0
    }

    pub(crate) fn subscribe(&self) -> LiveReader {
        let (writer, reader) = mpsc::channel(1024);
        let mut state = self.0.lock().expect("live feed");
        state.1.retain(|reader| !reader.is_closed());
        state.1.push(writer);
        reader
    }

    pub(crate) fn emit(&self, session_id: String, event: SessionEvent) {
        let mut state = self.0.lock().expect("live feed");
        state.0 += 1;
        if !state.1.is_empty() {
            let update = Arc::new(SequencedEvent { seq: state.0, session_id, event });
            state.1.retain(|reader| reader.try_send(update.clone()).is_ok());
        }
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
    let mut receiver = match services.state.sessions.open_live(&open.session_id).await {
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
            metadata: json!({"codec": "json-u32be"}),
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
        let feed = LiveFeed::default();
        let stalled = feed.subscribe();
        let mut current = feed.subscribe();
        for index in 1..=1025 {
            feed.emit("s1".into(), SessionEvent::TitleChanged { title: index.to_string() });
            assert_eq!(current.try_recv().unwrap().seq, index);
        }
        assert!(stalled.is_closed());
        assert_eq!(feed.revision(), 1025);
        assert!(matches!(feed.subscribe().try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }
}
