//! Routes are cached per caller and machine to conserve the Hub's ticket allowance.
//! After a spent ticket fails, retries are held briefly and report when dialing resumes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use genehub_proto::HubTicket;
use serde_json::json;
use tokio::sync::Mutex;

use super::output::CliFailure;
use super::query::{connect_error, remote_connect_error};
use super::rpc::Rpc;

const IDLE: Duration = Duration::from_secs(90);
const MAX_AGE: Duration = Duration::from_secs(600);
const SWEEP_EVERY: Duration = Duration::from_secs(30);
const HOLD_FAILURE: Duration = Duration::from_secs(10);

struct Link {
    remote: Arc<Rpc>,
    opened: Instant,
    used: Instant,
}

impl Link {
    fn usable(&self, now: Instant) -> bool {
        self.remote.is_open()
            && now.duration_since(self.used) < IDLE
            && now.duration_since(self.opened) < MAX_AGE
    }
}

/// One slot per caller and machine. The caller is part of the key because the
/// local daemon decides per caller whether it may fetch a ticket at all, and a
/// reused connection must not let one caller ride on another's admission.
type Slot = Arc<Mutex<Held>>;

#[derive(Default)]
enum Held {
    #[default]
    Empty,
    Connected(Link),
    Failed(Instant, CliFailure),
}

impl Held {
    fn idle(&self, now: Instant) -> bool {
        match self {
            Self::Empty => true,
            Self::Connected(link) => !link.usable(now),
            Self::Failed(at, _) => now.duration_since(*at) >= HOLD_FAILURE,
        }
    }
}

#[derive(Default)]
pub(crate) struct Pool {
    slots: HashMap<String, Slot>,
    sweeping: bool,
}

fn slot(pool: &StdMutex<Pool>, key: &str) -> Slot {
    let mut pool = pool.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    pool.slots.entry(key.to_string()).or_default().clone()
}

/// Live readers need their own carrier. Other commands share a route per caller.
pub(super) async fn connect(machine_id: &str, dedicated: bool) -> Result<Arc<Rpc>, CliFailure> {
    if dedicated {
        return dial(machine_id, true)
            .await
            .map_err(|failure| failure.failure);
    }
    let state = super::local_state().map_err(CliFailure::protocol)?;
    let pool = &state.hosted_routes;
    let key = format!("{:?}\0{machine_id}", super::caller_principal());
    let slot = slot(pool, &key);
    // Held across the dial so concurrent commands to one machine wait for the
    // first connection instead of each spending a ticket on their own.
    let mut held = slot.lock().await;
    let now = Instant::now();
    match &mut *held {
        Held::Connected(link) if link.usable(now) => {
            link.used = now;
            return Ok(link.remote.clone());
        }
        Held::Failed(at, failure) if now.duration_since(*at) < HOLD_FAILURE => {
            return Err(held_back(machine_id, failure, now.duration_since(*at)));
        }
        _ => {}
    }
    *held = Held::Empty;
    let result = match dial(machine_id, false).await {
        Ok(remote) => {
            let now = Instant::now();
            *held = Held::Connected(Link {
                remote: remote.clone(),
                opened: now,
                used: now,
            });
            Ok(remote)
        }
        Err(Failed { mut failure, spent }) => {
            if spent {
                *held = Held::Failed(Instant::now(), failure.clone());
                failure = noted(
                    failure,
                    [("retryAfterMs", json!(HOLD_FAILURE.as_millis() as u64))],
                );
            }
            Err(failure)
        }
    };
    drop(held);
    keep_swept(pool);
    result
}

/// Replays a spent-ticket failure with the remaining retry delay.
fn held_back(machine_id: &str, failure: &CliFailure, waited: Duration) -> CliFailure {
    let mut failure = failure.clone();
    let after = (HOLD_FAILURE - waited).as_millis() as u64;
    let after_s = after.div_ceil(1000);
    let ago_s = waited.as_secs();
    let then = if failure.retryable {
        format!("retry in {after_s}s and the call will really connect again")
    } else {
        format!("a call after {after_s}s will really connect again")
    };
    failure.message = format!(
        "not reconnected: {machine_id} failed {ago_s}s ago and this call did not dial again, \
         to spare the Hub's route allowance; {then}. The earlier failure was: {}",
        failure.message
    );
    noted(
        failure,
        [
            ("retryAfterMs", json!(after)),
            ("reconnected", json!(false)),
            ("failedMsAgo", json!(waited.as_millis() as u64)),
        ],
    )
}

fn noted<const N: usize>(
    mut failure: CliFailure,
    notes: [(&str, serde_json::Value); N],
) -> CliFailure {
    let mut details = match failure.details.take() {
        Some(serde_json::Value::Object(details)) => details,
        _ => serde_json::Map::new(),
    };
    details.extend(
        notes
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value)),
    );
    failure.details = Some(serde_json::Value::Object(details));
    failure
}

/// Closes connections nobody reused in time, so an idle machine does not keep
/// a route and a relay slot open until the next command happens along.
fn keep_swept(pool: &Arc<StdMutex<Pool>>) {
    {
        let mut pool = pool.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if pool.sweeping {
            return;
        }
        pool.sweeping = true;
    }
    let pool = Arc::downgrade(pool);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(SWEEP_EVERY).await;
            let now = Instant::now();
            let Some(owner) = pool.upgrade() else { return };
            let mut pool = owner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pool.slots
                .retain(|_, slot| slot.try_lock().map_or(true, |held| !held.idle(now)));
            if pool.slots.is_empty() {
                pool.sweeping = false;
                return;
            }
        }
    });
}

/// A route the Hub issued a moment ago can still be refused while the relay
/// or the target catches up with it. That is not a revoked pairing, so it gets
/// one fresh ticket before it is reported, and then as something to retry.
struct Failed {
    failure: CliFailure,
    /// Whether the Hub issued a ticket for this attempt.
    spent: bool,
}

async fn dial(machine_id: &str, dedicated: bool) -> Result<Arc<Rpc>, Failed> {
    let mut spent = false;
    let refused = loop {
        let ticket = ticket(machine_id).await.map_err(|failure| Failed { failure, spent })?;
        let error = match Rpc::dial_hosted(ticket, dedicated).await {
            Ok(remote) => return Ok(remote),
            Err(error) => error,
        };
        let Some(message) = error.credential_rejection() else {
            return Err(Failed { failure: remote_connect_error(machine_id, error), spent: true });
        };
        if spent {
            break message.to_owned();
        }
        spent = true;
    };
    Err(Failed {
        spent: true,
        failure: CliFailure {
            code: "routeRefused",
            message: format!(
                "{machine_id} refused a route the Hub had just issued ({refused}); \
                 nothing here was revoked, retry shortly"
            ),
            retryable: true,
            details: Some(json!({"machineId": machine_id, "stage": "hostedRoute"})),
            exit: super::EXIT_UNREACHABLE,
        },
    })
}

/// Fetches a route using the local daemon’s Hub enrollment.
async fn ticket(machine_id: &str) -> Result<HubTicket, CliFailure> {
    let local = Rpc::connect().await.map_err(connect_error)?;
    local
        .action("hub.connect", json!({"machineId": machine_id}))
        .await
        .map_err(|error| {
            let mut failure = CliFailure::from(error);
            failure.message = format!(
                "Hub ticket request for {machine_id} failed: {}",
                failure.message
            );
            failure.details = Some(
                json!({"machineId": machine_id, "stage": "hubTicket", "upstream": failure.details}),
            );
            failure
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hosted_retries_are_scoped_to_the_callers_daemon() {
        use crate::{config::Paths, state::AppState};

        let root = tempfile::tempdir().unwrap();
        let first = AppState::build(Paths::new(root.path().join("first")))
            .await
            .unwrap();
        let second = AppState::build(Paths::new(root.path().join("second")))
            .await
            .unwrap();
        let hello =
            crate::router::peer_identity(&first, genehub_proto::TransportKind::Loopback).await;
        let second_hello =
            crate::router::peer_identity(&second, genehub_proto::TransportKind::Loopback).await;
        assert_eq!(
            hello.daemon_instance_id,
            super::super::update_runtime(&first).instance_id
        );
        assert_ne!(hello.daemon_instance_id, second_hello.daemon_instance_id);
        let key = "LocalUser\0mch_a";
        *slot(&first.hosted_routes, key).lock().await = Held::Failed(Instant::now(), unreachable());
        assert!(matches!(
            *slot(&first.hosted_routes, key).lock().await,
            Held::Failed(..)
        ));
        assert!(matches!(
            *slot(&second.hosted_routes, key).lock().await,
            Held::Empty
        ));
    }

    fn unreachable() -> CliFailure {
        CliFailure {
            code: "unreachable",
            message: "relay closed the connection".into(),
            retryable: true,
            details: Some(json!({"machineId": "mch_a"})),
            exit: super::super::EXIT_UNREACHABLE,
        }
    }

    #[test]
    fn a_repeated_failure_says_it_did_not_connect_and_when_one_will() {
        let held = held_back("mch_a", &unreachable(), Duration::from_millis(3_200));
        assert_eq!(held.code, "unreachable");
        assert!(held.retryable);
        assert!(
            held.message
                .starts_with("not reconnected: mch_a failed 3s ago"),
            "{}",
            held.message
        );
        assert!(held.message.contains("retry in 7s"), "{}", held.message);
        assert!(
            held.message.ends_with("relay closed the connection"),
            "{}",
            held.message
        );
        let details = held.details.unwrap();
        assert_eq!(details["retryAfterMs"], 6_800);
        assert_eq!(details["reconnected"], false);
        assert_eq!(details["failedMsAgo"], 3_200);
        assert_eq!(details["machineId"], "mch_a");
    }

    #[test]
    fn a_repeat_of_a_final_failure_does_not_invite_a_retry() {
        let mut failure = unreachable();
        failure.retryable = false;
        let held = held_back("mch_a", &failure, Duration::ZERO);
        assert!(!held.retryable);
        assert!(!held.message.contains("retry in"), "{}", held.message);
        assert!(
            held.message.contains("after 10s will really connect"),
            "{}",
            held.message
        );
    }
}
