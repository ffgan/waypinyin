//! Latest-value channel that can be sent from a blocking thread.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use event_listener::Event;

struct Shared<T> {
    value: Mutex<T>,
    version: AtomicU64,
    senders: AtomicUsize,
    event: Event,
}

pub(crate) struct Sender<T> {
    shared: Arc<Shared<T>>,
}

pub(crate) struct Receiver<T> {
    shared: Arc<Shared<T>>,
    seen: u64,
}

pub(crate) fn channel<T>(initial: T) -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        value: Mutex::new(initial),
        version: AtomicU64::new(0),
        senders: AtomicUsize::new(1),
        event: Event::new(),
    });
    (
        Sender {
            shared: Arc::clone(&shared),
        },
        Receiver { shared, seen: 0 },
    )
}

impl<T> Sender<T> {
    pub(crate) fn send_modify(&self, modify: impl FnOnce(&mut T)) {
        let mut value = lock(&self.shared.value);
        modify(&mut value);
        self.shared.version.fetch_add(1, Ordering::Release);
        drop(value);
        self.shared.event.notify(usize::MAX);
    }

    pub(crate) fn borrow(&self) -> MutexGuard<'_, T> {
        lock(&self.shared.value)
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        if self.shared.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.shared.event.notify(usize::MAX);
        }
    }
}

impl<T> Receiver<T> {
    pub(crate) fn borrow_and_update(&mut self) -> MutexGuard<'_, T> {
        let value = lock(&self.shared.value);
        self.seen = self.shared.version.load(Ordering::Acquire);
        value
    }

    pub(crate) async fn changed(&mut self) -> Result<(), ()> {
        loop {
            let listener = self.shared.event.listen();
            let version = self.shared.version.load(Ordering::Acquire);
            if version != self.seen {
                self.seen = version;
                return Ok(());
            }
            if self.shared.senders.load(Ordering::Acquire) == 0 {
                return Err(());
            }
            listener.await;
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn toggle_wakes_the_receiver_until_the_sender_drops() {
        let runtime = compio::runtime::Runtime::new().expect("compio runtime");
        runtime.block_on(async {
            let (mode, mut updates) = channel(false);
            assert!(!*updates.borrow_and_update());
            mode.send_modify(|chinese| *chinese = true);
            compio::time::timeout(Duration::from_secs(1), updates.changed())
                .await
                .expect("notified")
                .expect("sender alive");
            assert!(*updates.borrow_and_update());
            drop(mode);
            compio::time::timeout(Duration::from_secs(1), updates.changed())
                .await
                .expect("closed")
                .expect_err("sender dropped");
        });
    }
}
