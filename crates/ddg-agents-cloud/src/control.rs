//! Host handoff coordination. A paused caller must not admit new operations.
use crate::{Error, Result};
use std::{
    future::Future,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

#[derive(Clone)]
pub struct HostControl(Arc<Inner>);

struct Inner {
    writes: Mutex<(bool, usize)>,
    epoch: watch::Sender<u64>,
    write_count: watch::Sender<usize>,
}

impl Default for HostControl {
    fn default() -> Self {
        Self(Arc::new(Inner {
            writes: Mutex::new((false, 0)),
            epoch: watch::channel(0).0,
            write_count: watch::channel(0).0,
        }))
    }
}

impl HostControl {
    pub fn pause(&self) -> Pause {
        let mut state = self.0.writes.lock().unwrap();
        assert!(!state.0, "host handoff already paused");
        state.0 = true;
        self.0.epoch.send_modify(|n| *n += 1);
        Pause(self.clone())
    }

    pub fn operation(&self) -> Option<Operation> {
        let state = self.0.writes.lock().unwrap();
        (!state.0).then(|| Operation(self.clone(), self.0.epoch.subscribe()))
    }
}

pub struct Pause(HostControl);
impl Pause {
    pub async fn wait_for_writes(&self) {
        let mut writes = self.0.0.write_count.subscribe();
        let _ = writes.wait_for(|n| *n == 0).await;
    }
}
impl Drop for Pause {
    fn drop(&mut self) {
        self.0.0.writes.lock().unwrap().0 = false;
    }
}

#[derive(Clone)]
pub struct Operation(HostControl, watch::Receiver<u64>);
impl Operation {
    pub fn is_current(&self) -> bool {
        !self.1.has_changed().unwrap_or(true)
    }

    pub async fn cancellable<T>(&self, f: impl Future<Output = Result<T>>) -> Result<T> {
        let mut epoch = self.1.clone();
        tokio::select! {
            biased;
            _ = epoch.changed() => Err(Error::Transport),
            result = f => result,
        }
    }

    /// Run a durable mutation whose completion must remain observable after caller cancellation.
    pub async fn store_write<T: Send + 'static>(
        &self,
        write: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let guard = self.begin_write()?;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            write()
        })
        .await
        .map_err(|_| crate::store::StoreError::Io)?
    }

    pub(crate) fn begin_write(&self) -> Result<WriteGuard> {
        let inner = &self.0.0;
        let mut state = inner.writes.lock().unwrap();
        if state.0 || !self.is_current() {
            return Err(Error::Transport);
        }
        state.1 += 1;
        inner.write_count.send_replace(state.1);
        Ok(WriteGuard(self.0.clone()))
    }
}

pub(crate) struct WriteGuard(HostControl);
impl Drop for WriteGuard {
    fn drop(&mut self) {
        let inner = &self.0.0;
        let mut state = inner.writes.lock().unwrap();
        state.1 -= 1;
        inner.write_count.send_replace(state.1);
    }
}
