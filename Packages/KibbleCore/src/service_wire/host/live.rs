use super::{EndpointError, clients::Lease};
use crate::{
    service::Failure,
    subscriptions::{Attachment, Delivery, Subscriptions},
};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    time::Instant,
    vec::Vec,
};

pub enum LiveEventPoll {
    Pending,
    Frame(Arc<[u8]>),
    Closed,
    AttachmentExpired,
    ResynchronizationRequired,
}

/// The transport sends the initial page and forwards subsequent committed
/// frames. The client's own apply/acknowledge path owns its resume cursor.
pub struct LiveEventStream {
    pub initial_page: Vec<u8>,
    receive: Receiver<Arc<[u8]>>,
    closed: Arc<AtomicBool>,
    overflowed: Arc<AtomicBool>,
    attachment: Option<Arc<Lease>>,
}

impl LiveEventStream {
    pub fn try_next(&self) -> LiveEventPoll {
        if self
            .attachment
            .as_ref()
            .is_some_and(|lease| !lease.active(Instant::now()))
        {
            return LiveEventPoll::AttachmentExpired;
        }
        match self.receive.try_recv() {
            Ok(bytes) => LiveEventPoll::Frame(bytes),
            Err(TryRecvError::Empty) => LiveEventPoll::Pending,
            Err(TryRecvError::Disconnected) if self.overflowed.load(Ordering::Acquire) => {
                LiveEventPoll::ResynchronizationRequired
            }
            Err(TryRecvError::Disconnected) => LiveEventPoll::Closed,
        }
    }
}

impl Drop for LiveEventStream {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}

struct Sink {
    sender: SyncSender<Arc<[u8]>>,
    closed: Arc<AtomicBool>,
    overflowed: Arc<AtomicBool>,
}

#[derive(Default)]
pub(super) struct LiveEvents {
    subscriptions: Subscriptions,
    sinks: BTreeMap<u8, Sink>,
}

impl LiveEvents {
    pub fn open(
        &mut self,
        initial_page: Vec<u8>,
        attachment: Option<Arc<Lease>>,
    ) -> Result<LiveEventStream, EndpointError> {
        let subscriptions = &mut self.subscriptions;
        self.sinks.retain(|slot, sink| {
            if !sink.closed.load(Ordering::Acquire) {
                return true;
            }
            if let Some(handle) = subscriptions.occupant(*slot) {
                subscriptions.remove(handle);
            }
            false
        });
        let plan = subscriptions
            .open_plan()
            .ok_or(EndpointError::Refused(Failure::Overloaded))?;
        let (sender, receive) = mpsc::sync_channel(plan.buffer);
        let handle = subscriptions
            .register(attachment.as_ref().map(|lease| lease.subscription_id()))
            .ok_or(EndpointError::Refused(Failure::Overloaded))?;
        let closed = Arc::new(AtomicBool::new(false));
        let overflowed = Arc::new(AtomicBool::new(false));
        self.sinks.insert(
            handle.slot,
            Sink {
                sender,
                closed: closed.clone(),
                overflowed: overflowed.clone(),
            },
        );
        Ok(LiveEventStream {
            initial_page,
            receive,
            closed,
            overflowed,
            attachment,
        })
    }

    pub fn publish(&mut self, bytes: &[u8]) {
        if self.sinks.is_empty() {
            return;
        }
        let bytes: Arc<[u8]> = Arc::from(bytes);
        let subscriptions = &mut self.subscriptions;
        self.sinks.retain(|slot, sink| {
            let Some(handle) = subscriptions.occupant(*slot) else {
                return false;
            };
            let delivery = match sink.sender.try_send(bytes.clone()) {
                Ok(()) => Delivery::Enqueued,
                Err(TrySendError::Full(_)) => {
                    sink.overflowed.store(true, Ordering::Release);
                    Delivery::Dropped
                }
                Err(TrySendError::Disconnected(_)) => Delivery::Terminated,
            };
            subscriptions.observe(handle, delivery) == crate::subscriptions::Effect::Keep
        });
    }

    pub fn close(&mut self) {
        self.subscriptions.drain();
        self.sinks.clear();
    }

    pub fn close_attachment(&mut self, attachment: Attachment) {
        let closed = self.subscriptions.close_attachment(attachment);
        self.sinks.retain(|slot, _| closed & (1u64 << slot) == 0);
    }
}
