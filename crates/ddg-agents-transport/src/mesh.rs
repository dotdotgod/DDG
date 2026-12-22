//! Scope captured for a leased QUIC connection.

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use ddg_agents_cloud::{Error as CloudError, auth::Operator, quic::OperatorRelay};
use ddg_agents_mesh::{Operator as EndpointKey, WarmEndpoint};
use tokio::{
    runtime::Handle,
    sync::watch,
    task::AbortHandle,
    time::{self, Instant},
};

pub use ddg_agents_mesh::ReconnectHint;

const REGISTER_TTL: Duration = Duration::from_secs(90);
const RENEW_PERIOD: Duration = Duration::from_secs(30);
type Registration = Option<(WarmEndpoint, Instant)>;

/// A shared slot for managed Native dials. The UI owns the registration task, not the dials.
#[derive(Clone, Default)]
pub(crate) struct RelaySlot(Arc<Mutex<Option<(Scope, watch::Receiver<Registration>)>>>);

impl RelaySlot {
    pub(crate) fn available(&self, scope: &Scope) -> Option<WarmEndpoint> {
        let slot = self.0.lock().unwrap();
        let (owner, rx) = slot.as_ref()?;
        if owner != scope || rx.has_changed().is_err() {
            return None;
        }
        let registration = rx.borrow();
        let (ep, expires) = registration.as_ref()?;
        (*expires > Instant::now() && ep.relay_ready()).then(|| ep.clone())
    }
}

/// Owns at most one renewable, outbound-only registration for a verified Native selection.
#[derive(Default)]
pub struct NativeRelay {
    slot: RelaySlot,
    task: Option<AbortHandle>,
}

impl NativeRelay {
    pub fn update(&mut self, rt: &Handle, scope: &Scope, operator: &Operator) {
        if self
            .slot
            .0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(old, _)| old == scope)
        {
            return;
        }
        self.stop();
        let Ok(session) = scope.operator_session_id.parse() else {
            return;
        };
        let (tx, rx) = watch::channel(None);
        *self.slot.0.lock().unwrap() = Some((scope.clone(), rx));
        let op = operator.clone();
        let task = rt.spawn(maintain_relay(
            tx,
            move |id| {
                let op = op.clone();
                async move { op.quic_register_relay(session, &id).await }
            },
            EndpointKey::bind_registered,
        ));
        self.task = Some(task.abort_handle());
    }

    pub fn attach(&self, dial: &mut OperatorDial) {
        dial.relay_slot = Some(self.slot.clone());
    }

    pub fn stop(&mut self) {
        self.slot.0.lock().unwrap().take();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for NativeRelay {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn maintain_relay<E: Clone, R, B>(
    tx: watch::Sender<Option<(E, Instant)>>,
    register: impl Fn(String) -> R,
    bind: impl Fn(EndpointKey, String) -> B,
) where
    R: Future<Output = ddg_agents_cloud::Result<OperatorRelay>>,
    B: Future<Output = Result<E, ddg_agents_mesh::Error>>,
{
    let mut next = Instant::now();
    'new_key: loop {
        let mut key = Some(EndpointKey::default());
        let id = key.as_ref().unwrap().endpoint_id();
        let mut bound: Option<(E, String, Instant)> = None;
        loop {
            let expires = bound.as_ref().map(|(_, _, expires)| *expires);
            time::sleep_until(expires.map_or(next, |at| at.min(next))).await;
            let started = Instant::now();
            if expires.is_some_and(|at| started >= at) {
                tx.send_replace(None);
                continue 'new_key;
            }
            next = started + RENEW_PERIOD;
            let deadline = expires.map_or(next, |at| at.min(next));
            let relay = match time::timeout_at(deadline, register(id.clone())).await {
                Ok(Ok(reg)) => reg.relay_url,
                Err(_)
                | Ok(Err(
                    CloudError::Transport
                    | CloudError::Api {
                        status: 409 | 429 | 500 | 502..=599,
                        ..
                    },
                )) => continue,
                _ => break 'new_key,
            };
            // Use the request start as a conservative bound on the server-side TTL.
            let valid_until = started + REGISTER_TTL;
            let endpoint = match bound.take() {
                Some((ep, old_relay, at)) if old_relay == relay && Instant::now() < at => ep,
                Some(_) => {
                    // Retire the old registration without closing any leased streams.
                    tx.send_replace(None);
                    continue 'new_key;
                }
                None => match time::timeout(RENEW_PERIOD, bind(key.take().unwrap(), relay.clone()))
                    .await
                {
                    Ok(Ok(ep)) if Instant::now() < valid_until => ep,
                    Ok(Err(
                        ddg_agents_mesh::Error::InvalidRelayUrl
                        | ddg_agents_mesh::Error::InvalidProbe,
                    )) => break 'new_key,
                    _ => continue 'new_key,
                },
            };
            if tx.send(Some((endpoint.clone(), valid_until))).is_err() {
                return;
            }
            bound = Some((endpoint, relay, valid_until));
        }
    }
    tx.send_replace(None);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    pub cloud_origin: String,
    pub account_id: String,
    pub organization_id: String,
    pub operator_session_id: String,
}

#[derive(Clone)]
pub struct OperatorDial {
    pub(crate) scope: Scope,
    pub(crate) operator: ddg_agents_cloud::auth::Operator,
    pub(crate) machine: uuid::Uuid,
    pub(crate) session: uuid::Uuid,
    pub(crate) reconnect_hint: ReconnectHint,
    pub(crate) relay_slot: Option<RelaySlot>,
}

impl OperatorDial {
    /// Share only path discovery state with a replacement managed dial, not authorization.
    /// Callers must keep the hint bound to the same scope, machine, and host pin.
    pub fn reconnect_hint_mut(&mut self) -> &mut ReconnectHint {
        &mut self.reconnect_hint
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, future};

    const OLD: &str = "https://a.fixture.invalid/";
    const NEW: &str = "https://b.fixture.invalid/";

    fn api(status: u16) -> CloudError {
        CloudError::Api {
            status,
            code: ddg_agents_cloud::ApiCode::Unknown,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn relay_recovers_in_place_and_rebinds_only_when_needed() {
        let (tx, mut rx) = watch::channel(None);
        let (calls, mut attempts) = tokio::sync::mpsc::unbounded_channel();
        let start = Instant::now();
        let task = tokio::spawn(maintain_relay(
            tx,
            {
                let attempt = Cell::new(0);
                move |id| {
                    let n = attempt.replace(attempt.get() + 1);
                    calls.send((Instant::now(), id)).unwrap();
                    async move {
                        let url = match n {
                            0 => return Err(api(409)),
                            1 => return future::pending().await,
                            2 => return Err(CloudError::Transport),
                            3 => return Err(api(429)),
                            4 => return Err(api(503)),
                            5..=6 | 8..=9 => OLD,
                            7 => return Err(api(503)),
                            10..=11 => NEW,
                            _ => return Err(api(403)),
                        };
                        Ok(OperatorRelay {
                            relay_url: url.into(),
                        })
                    }
                }
            },
            {
                let binds = Cell::new(0);
                move |key, relay| {
                    let n = binds.replace(binds.get() + 1);
                    future::ready(if n == 0 {
                        Err(ddg_agents_mesh::Error::Bind)
                    } else {
                        Ok((key.endpoint_id(), relay))
                    })
                }
            },
        ));
        let (_, initial) = attempts.recv().await.unwrap();
        for n in 1..=6 {
            let (at, id) = attempts.recv().await.unwrap();
            assert_eq!(at, start + RENEW_PERIOD * n);
            assert_eq!(id == initial, n < 6);
        }
        rx.changed().await.unwrap();
        let (active, expires) = rx.borrow_and_update().clone().unwrap();
        assert_eq!(active.1, OLD);
        assert_eq!(expires, start + RENEW_PERIOD * 6 + REGISTER_TTL);
        assert_eq!(attempts.recv().await.unwrap().1, active.0);
        assert_eq!(rx.borrow().as_ref().unwrap().1, expires);
        assert_eq!(attempts.recv().await.unwrap().1, active.0);
        rx.changed().await.unwrap();
        let (renewed, new_expiry) = rx.borrow_and_update().clone().unwrap();
        assert_eq!(renewed, active);
        assert_eq!(new_expiry, expires + RENEW_PERIOD * 2);

        // Simulate sleep past TTL. No attempt renews the now-expired endpoint.
        time::advance(REGISTER_TTL + Duration::from_secs(1)).await;
        let (woke, replacement) = attempts.recv().await.unwrap();
        assert_ne!(replacement, active.0);
        rx.changed().await.unwrap();
        let ((bound_id, _), _) = rx.borrow_and_update().clone().unwrap();
        assert_eq!(bound_id, replacement);
        assert_eq!(
            attempts.recv().await.unwrap(),
            (woke + RENEW_PERIOD, replacement.clone())
        );
        rx.changed().await.unwrap();
        assert!(rx.borrow_and_update().is_none());
        let (at, moved) = attempts.recv().await.unwrap();
        assert_eq!(at, woke + RENEW_PERIOD * 2);
        assert_ne!(moved, replacement);
        rx.changed().await.unwrap();
        assert_eq!(
            rx.borrow_and_update().as_ref().unwrap().0,
            (moved, NEW.into())
        );
        task.await.unwrap();
        assert!(rx.borrow().is_none());
        assert_eq!(attempts.recv().await.unwrap().0, woke + RENEW_PERIOD * 3);
        assert!(attempts.recv().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn relay_auth_and_unsupported_statuses_are_not_retried() {
        for status in [401, 403, 404, 405, 501] {
            let (tx, rx) = watch::channel(None::<((), Instant)>);
            let calls = Cell::new(0);
            maintain_relay(
                tx,
                |_| {
                    assert_eq!(calls.replace(calls.get() + 1), 0);
                    future::ready(Err(api(status)))
                },
                |_, _| -> future::Ready<Result<(), ddg_agents_mesh::Error>> { unreachable!() },
            )
            .await;
            assert!(rx.borrow().is_none());
        }
    }
}
