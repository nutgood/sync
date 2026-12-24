//! A slow object store or a queue of public requests must not delay renewal.
//! Each server has at most two private threads. They outlive reconnects so
//! an outage cannot build up blocked workers or a backlog of stale pulses.
use super::*;
use std::sync::Mutex;
use tokio::sync::{mpsc, oneshot};

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Lane(Mutex<Option<mpsc::Sender<Job>>>);

impl Lane {
    fn sender(&self, name: &'static str) -> Result<mpsc::Sender<Job>> {
        let mut current = self.0.lock().map_err(|_| StoreError::Interrupted)?;
        if let Some(sender) = &*current
            && !sender.is_closed()
        {
            return Ok(sender.clone());
        }
        let (send, mut receive) = mpsc::channel::<Job>(1);
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                while let Some(job) = receive.blocking_recv() {
                    job();
                }
            })
            .map_err(|_| invalid("could not start FoundationDB coordination thread"))?;
        *current = Some(send.clone());
        Ok(send)
    }
}

#[derive(Default)]
pub(super) struct Lanes {
    heartbeat: Lane,
    relay: Lane,
}

pub(crate) enum Control {
    Heartbeat,
    Relay,
}

impl FoundationStore {
    pub(crate) async fn control<T: Send + 'static>(
        &self,
        work: Control,
        f: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let sender = match work {
            Control::Heartbeat => self.lanes.heartbeat.sender("sync-fdb-lease")?,
            Control::Relay => self.lanes.relay.sender("sync-fdb-relay")?,
        };
        let db = self.clone();
        let (send, receive) = oneshot::channel();
        sender
            .send(Box::new(move || {
                if !send.is_closed() {
                    let _ = send.send(f(&db));
                }
            }))
            .await
            .map_err(|_| StoreError::Interrupted)?;
        receive.await.map_err(|_| StoreError::Interrupted)?
    }
}
