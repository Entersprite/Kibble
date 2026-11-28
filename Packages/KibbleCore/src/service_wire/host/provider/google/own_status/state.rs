use super::Availability;
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedMutexGuard, watch};

#[derive(Clone, Copy)]
pub(in crate::service_wire::host) enum Part {
    Custom,
    Availability,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(in crate::service_wire::host) struct Revision {
    value: u64,
    pub pending: bool,
}

#[derive(Clone, Copy, Default)]
pub(in crate::service_wire::host) struct View {
    custom: Revision,
    pub availability: Revision,
    pub current: Option<Availability>,
    pub confirmed_write: Option<Revision>,
}

impl View {
    fn revision(&mut self, part: Part) -> &mut Revision {
        match part {
            Part::Custom => &mut self.custom,
            Part::Availability => &mut self.availability,
        }
    }
}

#[derive(Clone)]
pub(in crate::service_wire::host) struct OwnState {
    custom: Arc<Mutex<()>>,
    availability: Arc<Mutex<()>>,
    view: watch::Sender<View>,
}

impl Default for OwnState {
    fn default() -> Self {
        Self {
            custom: Arc::default(),
            availability: Arc::default(),
            view: watch::channel(View::default()).0,
        }
    }
}

impl OwnState {
    pub fn watch(&self) -> watch::Receiver<View> {
        self.view.subscribe()
    }

    pub fn snapshot(&self) -> View {
        *self.view.borrow()
    }

    pub fn read_revision(&self, part: Part) -> Option<Revision> {
        let revision = *self.snapshot().revision(part);
        (!revision.pending).then_some(revision)
    }

    pub fn reconcile(&self, availability: Availability) {
        self.view.send_if_modified(|view| {
            if view.current == Some(availability) {
                return false;
            }
            view.current = Some(availability);
            true
        });
    }

    pub async fn acquire(&self, part: Part) -> OwnedMutexGuard<()> {
        let lock = match part {
            Part::Custom => &self.custom,
            Part::Availability => &self.availability,
        };
        lock.clone().lock_owned().await
    }

    pub(super) fn begin(&self, part: Part, lock: OwnedMutexGuard<()>) -> Option<Write> {
        let next = self.snapshot().revision(part).value.checked_add(1)?;
        self.view.send_modify(|view| {
            *view.revision(part) = Revision {
                value: next,
                pending: true,
            }
        });
        Some(Write {
            state: self.clone(),
            part,
            _lock: lock,
        })
    }
}

pub(super) struct Write {
    state: OwnState,
    part: Part,
    _lock: OwnedMutexGuard<()>,
}

impl Write {
    pub fn settled_availability(&self, availability: Availability, fully_accepted: bool) {
        self.state.view.send_modify(|view| {
            view.current = Some(availability);
            if fully_accepted {
                view.confirmed_write = Some(Revision {
                    pending: false,
                    ..view.availability
                });
            }
        });
    }
}

impl Drop for Write {
    fn drop(&mut self) {
        self.state
            .view
            .send_modify(|view| view.revision(self.part).pending = false);
    }
}
