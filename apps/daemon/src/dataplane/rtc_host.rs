//! The native carrier for `rtc`: `webrtc-rs` in this process.
//!
//! Only the connection differs from `rtc_guest.rs`; the policy above it is the
//! same and lives in the parent module.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use tokio::sync::{mpsc, watch, Mutex, OwnedSemaphorePermit};
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;

use crate::dataplane::endpoint::{self, PeerAccess, PeerServices};
use crate::transport::admission::Admission;

use super::{
    DATA_CHANNEL_LABEL, RTC_ADMISSION_LIFETIME, RTC_CHANNEL_QUEUE, RTC_GATHER_TIMEOUT,
    RTC_HELLO_TIMEOUT,
};

struct RtcPeer {
    _connection: Arc<RTCPeerConnection>,
    _slot: OwnedSemaphorePermit,
}

type Registry = Arc<Mutex<HashMap<String, RtcPeer>>>;
static RTC_PEERS: OnceLock<Registry> = OnceLock::new();

fn peers() -> &'static Registry {
    RTC_PEERS.get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
}

fn peer_connection_is_dead(state: RTCPeerConnectionState) -> bool {
    matches!(
        state,
        RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
    )
}

pub(super) async fn negotiate(
    services: &PeerServices,
    offer: String,
    slot: OwnedSemaphorePermit,
    admission: Admission,
    capability_id: &str,
) -> Result<(String, serde_json::Value)> {
    let inherited = super::inherited_access(services)?;
    let state = services.state.clone();
    let (ice_servers, config_ms) = super::gathering_config(services).await;
    let api = APIBuilder::new().build();
    let connection = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers: vec![RTCIceServer {
                urls: ice_servers,
                ..Default::default()
            }],
            ..Default::default()
        })
        .await?,
    );

    let accepted_channel = Arc::new(AtomicBool::new(false));
    let authenticated = Arc::new(AtomicBool::new(false));
    let authenticated_for_channel = authenticated.clone();
    let connection_for_channel = Arc::downgrade(&connection);
    let registry_key = capability_id.to_owned();
    connection.on_data_channel(Box::new(move |channel: Arc<RTCDataChannel>| {
        let state = state.clone();
        let inherited = inherited.clone();
        let admission = admission.clone();
        let accepted_channel = accepted_channel.clone();
        let authenticated = authenticated_for_channel.clone();
        let connection = connection_for_channel.clone();
        let registry_key = registry_key.clone();
        Box::pin(async move {
            if channel.label() != DATA_CHANNEL_LABEL
                || !channel.ordered()
                || accepted_channel.swap(true, Ordering::AcqRel)
            {
                let _ = channel.close().await;
                remove_and_close(&registry_key, connection).await;
                return;
            }
            attach_channel(
                channel,
                state,
                inherited,
                admission,
                authenticated,
                connection,
                registry_key,
            );
        })
    }));

    let registry_key = capability_id.to_owned();
    let connection_for_state = Arc::downgrade(&connection);
    connection.on_peer_connection_state_change(Box::new(move |state| {
        let registry_key = registry_key.clone();
        let connection = connection_for_state.clone();
        Box::pin(async move {
            if peer_connection_is_dead(state) {
                if state == RTCPeerConnectionState::Closed {
                    peers().lock().await.remove(&registry_key);
                } else {
                    remove_and_close(&registry_key, connection).await;
                }
            }
        })
    }));

    connection
        .set_remote_description(RTCSessionDescription::offer(offer)?)
        .await?;
    let answer = connection.create_answer(None).await?;
    let gather_started = Instant::now();
    let mut gathering = connection.gathering_complete_promise().await;
    connection.set_local_description(answer).await?;
    let _ = tokio::time::timeout(RTC_GATHER_TIMEOUT, gathering.recv()).await;
    let gather_ms = gather_started.elapsed().as_millis() as u64;
    let local = connection
        .local_description()
        .await
        .ok_or_else(|| anyhow!("RTC answer was not created"))?;

    peers().lock().await.insert(
        capability_id.to_owned(),
        RtcPeer {
            _connection: connection.clone(),
            _slot: slot,
        },
    );
    let expiry_key = capability_id.to_owned();
    let expiry_connection = Arc::downgrade(&connection);
    let expiry_authenticated = authenticated.clone();
    tokio::spawn(async move {
        tokio::time::sleep(RTC_ADMISSION_LIFETIME + Duration::from_secs(2)).await;
        if !expiry_authenticated.load(Ordering::Acquire) {
            remove_and_close(&expiry_key, expiry_connection).await;
        }
    });
    let metadata = serde_json::json!({"rtcTiming": {"configMs": config_ms, "gatherMs": gather_ms}});
    Ok((local.sdp, metadata))
}

fn attach_channel(
    channel: Arc<RTCDataChannel>,
    state: crate::state::Shared,
    inherited: PeerAccess,
    admission: Admission,
    authenticated: Arc<AtomicBool>,
    connection: std::sync::Weak<RTCPeerConnection>,
    registry_key: String,
) {
    let (messages_tx, messages_rx) = mpsc::channel::<Vec<u8>>(RTC_CHANNEL_QUEUE);
    let (closed_tx, closed_rx) = watch::channel(false);
    channel.on_message(Box::new(move |message: DataChannelMessage| {
        let messages = messages_tx.clone();
        Box::pin(async move {
            if message.is_string || message.data.len() > genehub_proto::MAX_DATA_FRAME_BYTES {
                return;
            }
            let _ = messages.send(message.data.to_vec()).await;
        })
    }));
    channel.on_close(Box::new(move || {
        let closed = closed_tx.clone();
        let connection = connection.clone();
        let registry_key = registry_key.clone();
        Box::pin(async move {
            let _ = closed.send(true);
            remove_and_close(&registry_key, connection).await;
        })
    }));
    let open_channel = channel.clone();
    channel.on_open(Box::new(move || {
        Box::pin(async move {
            tokio::spawn(async move {
                if let Err(error) = serve_channel(
                    open_channel,
                    messages_rx,
                    closed_rx,
                    state,
                    inherited,
                    admission,
                    authenticated,
                )
                .await
                {
                    tracing::debug!(%error, "RTC data channel stopped");
                }
            });
        })
    }));
}

async fn serve_channel(
    channel: Arc<RTCDataChannel>,
    mut messages: mpsc::Receiver<Vec<u8>>,
    mut closed: watch::Receiver<bool>,
    state: crate::state::Shared,
    inherited: PeerAccess,
    admission: Admission,
    authenticated: Arc<AtomicBool>,
) -> Result<()> {
    let hello = tokio::select! {
        hello = tokio::time::timeout(RTC_HELLO_TIMEOUT, messages.recv()) => {
            hello.map_err(|_| anyhow!("RTC peer hello timed out"))?
                .ok_or_else(|| anyhow!("RTC data channel closed before hello"))?
        }
        _ = closed.changed() => return Err(anyhow!("RTC data channel closed before hello")),
    };
    let accepted = super::accept_peer(&state, inherited, admission, &hello)?;
    channel
        .send(&Bytes::from(serde_json::to_vec(&accepted.welcome)?))
        .await?;
    authenticated.store(true, Ordering::Release);

    let (inbound, mut outbound, carrier) = endpoint::carrier_channels();
    let write_channel = channel.clone();
    let mut writer = tokio::spawn(async move {
        while let Some(record) = outbound.recv().await {
            write_channel.send(&Bytes::from(record)).await?;
        }
        Result::<()>::Ok(())
    });
    let mut forward = tokio::spawn(async move {
        while let Some(record) = messages.recv().await {
            if inbound.send(record).await.is_err() {
                break;
            }
        }
    });
    let mut endpoint = tokio::spawn(endpoint::serve(
        state,
        accepted.key,
        accepted.access,
        carrier,
        endpoint::CarrierKind::Rtc,
    ));

    let result = tokio::select! {
        result = &mut endpoint => result.context("RTC endpoint task stopped").flatten(),
        result = &mut writer => result.context("RTC writer task stopped").flatten(),
        _ = &mut forward => Ok(()),
        _ = closed.changed() => Ok(()),
    };
    endpoint.abort();
    writer.abort();
    forward.abort();
    let _ = channel.close().await;
    result
}

async fn remove_and_close(registry_key: &str, connection: std::sync::Weak<RTCPeerConnection>) {
    let connection = connection.upgrade();
    peers().lock().await.remove(registry_key);
    if let Some(connection) = connection {
        let _ = connection.close().await;
    }
}
