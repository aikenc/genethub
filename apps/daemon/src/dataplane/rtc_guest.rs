//! The component carrier for `rtc`: the shell holds the connection.
//!
//! Only the connection differs from `rtc_host.rs`. Everything a peer is judged
//! by — the slot it has to win, the capability it has to present, the hello it
//! has to send before it is anything but a stranger — is decided here, exactly
//! as it is there, because none of it is knowledge the shell has.

use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use genet_wasi::rtc::{Config, Session, State};
use tokio::sync::OwnedSemaphorePermit;

use crate::dataplane::endpoint::{self, PeerAccess, PeerServices};
use crate::transport::admission::Admission;

use super::{
    DATA_CHANNEL_LABEL, RTC_ADMISSION_LIFETIME, RTC_CHANNEL_QUEUE, RTC_GATHER_TIMEOUT,
    RTC_HELLO_TIMEOUT,
};

pub(super) async fn negotiate(
    services: &PeerServices,
    offer: String,
    slot: OwnedSemaphorePermit,
    admission: Admission,
    _capability_id: &str,
) -> Result<(String, serde_json::Value)> {
    let (ice_servers, config_ms) = super::gathering_config(services).await;
    let session = Session::accept(
        &offer,
        &Config {
            ice_servers,
            channel_label: DATA_CHANNEL_LABEL.to_string(),
            gather_timeout: RTC_GATHER_TIMEOUT,
            max_message_bytes: genehub_proto::MAX_DATA_FRAME_BYTES,
            queue_depth: RTC_CHANNEL_QUEUE,
        },
    )?;
    // A little longer than the shell's own gathering timeout, so the answer
    // that timeout produces is still collected rather than raced away.
    let answer_started = Instant::now();
    let sdp = session
        .answer(RTC_GATHER_TIMEOUT + RTC_HELLO_TIMEOUT)
        .await?;
    let answer_ms = answer_started.elapsed().as_millis() as u64;

    let state = services.state.clone();
    let inherited = super::inherited_access(services)?;
    tokio::spawn(async move {
        if let Err(error) = serve(session, slot, state, inherited, admission).await {
            tracing::debug!(%error, "RTC data channel stopped");
        }
    });

    let metadata = serde_json::json!({"rtcTiming": {"configMs": config_ms, "answerMs": answer_ms}});
    Ok((sdp, metadata))
}

async fn wait_until_open(session: &Session, patience: std::time::Duration) -> Result<()> {
    let deadline = tokio::time::Instant::now() + patience;
    loop {
        match session.state() {
            State::Open => return Ok(()),
            State::Closed => anyhow::bail!("RTC data channel closed before it opened"),
            State::Connecting => {}
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("RTC data channel did not open in time");
        }
        genet_wasi::poll::idle().await;
    }
}

/// Waits out the peer's hello, then carries records until either side stops.
///
/// Holding the session and the slot for the whole of it is what bounds an
/// unproven peer: a channel that never opens, or opens and says nothing, ends
/// at the hello timeout, and dropping the session there is what hangs up.
async fn serve(
    session: Session,
    _slot: OwnedSemaphorePermit,
    state: crate::state::Shared,
    inherited: PeerAccess,
    admission: Admission,
) -> Result<()> {
    wait_until_open(&session, RTC_ADMISSION_LIFETIME).await?;
    let hello = tokio::time::timeout(RTC_HELLO_TIMEOUT, session.next())
        .await
        .map_err(|_| anyhow!("RTC peer hello timed out"))?
        .ok_or_else(|| anyhow!("RTC data channel closed before hello"))?;

    let accepted = super::accept_peer(&state, inherited, admission, &hello)?;
    session.send(&serde_json::to_vec(&accepted.welcome)?)?;

    let (inbound, outbound, carrier) = endpoint::carrier_channels();
    let mut endpoint = tokio::spawn(endpoint::serve(
        state,
        accepted.key,
        accepted.access,
        carrier,
        endpoint::CarrierKind::Rtc,
    ));
    let carried = carry(&session, inbound, outbound);
    let result = tokio::select! {
        result = &mut endpoint => result.context("RTC endpoint task stopped").flatten(),
        result = carried => result,
    };
    endpoint.abort();
    result
}

/// Moves records between the channel and the endpoint until one of them ends.
///
/// One task rather than a reader and a writer, because the channel is polled
/// rather than awaited: two tasks would be two timers waiting on the same
/// connection. While records are moving it does not wait at all; it only backs
/// off once both directions are quiet.
async fn carry(
    session: &Session,
    inbound: tokio::sync::mpsc::Sender<Vec<u8>>,
    mut outbound: tokio::sync::mpsc::Receiver<Vec<u8>>,
) -> Result<()> {
    let mut pending = None;
    loop {
        let mut moved = false;
        while let Some(record) = session.receive() {
            moved = true;
            if inbound.send(record).await.is_err() {
                return Ok(());
            }
        }
        loop {
            if pending.is_none() {
                match outbound.try_recv() {
                    Ok(record) => pending = Some(record),
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            match session.send(pending.as_ref().unwrap()) {
                Ok(()) => {
                    pending = None;
                    moved = true;
                }
                // Keep exactly this unsent record while the host drains. The
                // next iteration still receives ACKs/data, avoiding a duplex
                // deadlock when both peers are waiting for send capacity.
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
        if session.state() == State::Closed {
            return Ok(());
        }
        if moved {
            crate::blocking::breathe().await;
        } else {
            genet_wasi::poll::idle().await;
        }
    }
}
