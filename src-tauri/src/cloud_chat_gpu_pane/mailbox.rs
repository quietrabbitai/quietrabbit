//! A channel whose items must not be lost: a CEF browser on its way from
//! CEF's UI thread to the pane host (items.id=1026, PANE-3, PANE-4).
//!
//! A pane or popup can be closed while its browser is still being created.
//! With a plain channel the browser then sat in the queue, or was sent into it
//! a moment later, and was dropped without being closed: a hidden, signed-in
//! browser until the app exited. Here, dropping the receiver disposes of what
//! is queued, and a send after that disposes of the item at once. The two are
//! decided under one lock, so nothing falls between them, and every way of
//! forgetting a pane or popup is covered by dropping its state.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::cloud_chat_gpu_pane::lock_recover;

/// What to do with an item nobody will receive.
pub trait Dispose {
    fn dispose(self);
}

struct Queue<T> {
    items: VecDeque<T>,
    closed: bool,
}

pub struct MailSender<T: Dispose>(Arc<Mutex<Queue<T>>>);

pub struct MailReceiver<T: Dispose>(Arc<Mutex<Queue<T>>>);

pub fn mailbox<T: Dispose>() -> (MailSender<T>, MailReceiver<T>) {
    let queue = Arc::new(Mutex::new(Queue {
        items: VecDeque::new(),
        closed: false,
    }));
    (MailSender(queue.clone()), MailReceiver(queue))
}

impl<T: Dispose> Clone for MailSender<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Dispose> MailSender<T> {
    /// False if the receiver is gone: the item has been disposed of.
    pub fn send(&self, item: T) -> bool {
        let mut queue = lock_recover(&self.0);
        if queue.closed {
            drop(queue);
            item.dispose();
            return false;
        }
        queue.items.push_back(item);
        true
    }
}

impl<T: Dispose> MailReceiver<T> {
    pub fn try_recv(&self) -> Option<T> {
        lock_recover(&self.0).items.pop_front()
    }
}

impl<T: Dispose> Drop for MailReceiver<T> {
    fn drop(&mut self) {
        let left = {
            let mut queue = lock_recover(&self.0);
            queue.closed = true;
            std::mem::take(&mut queue.items)
        };
        left.into_iter().for_each(Dispose::dispose);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Stands for a browser: live until disposed of.
    struct Fake(Arc<AtomicUsize>);

    impl Fake {
        fn new(live: &Arc<AtomicUsize>) -> Self {
            live.fetch_add(1, Ordering::SeqCst);
            Self(live.clone())
        }
    }

    impl Dispose for Fake {
        fn dispose(self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn closing_before_the_browser_arrives_leaves_none_live() {
        let live = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mailbox();
        drop(rx);
        assert!(!tx.send(Fake::new(&live)));
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn closing_before_the_browser_is_picked_up_leaves_none_live() {
        let live = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mailbox();
        assert!(tx.send(Fake::new(&live)));
        assert!(tx.send(Fake::new(&live)));
        drop(rx);
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_browser_picked_up_belongs_to_its_owner() {
        let live = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mailbox();
        tx.send(Fake::new(&live));
        let held = rx.try_recv();
        drop(rx);
        assert!(held.is_some());
        assert_eq!(live.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_close_racing_a_send_leaves_none_live() {
        let live = Arc::new(AtomicUsize::new(0));
        for _ in 0..500 {
            let (tx, rx) = mailbox();
            let item = Fake::new(&live);
            let sender = std::thread::spawn(move || tx.send(item));
            drop(rx);
            sender.join().unwrap();
        }
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    /// Panes and popups both receive their browsers this way.
    #[test]
    fn no_browser_travels_on_a_plain_channel() {
        for (file, src) in [
            ("pane_host.rs", include_str!("pane_host.rs")),
            ("render.rs", include_str!("render.rs")),
        ] {
            for plain in [
                "Sender<cef::Browser>",
                "Receiver<cef::Browser>",
                "Sender<PopupLifecycleEvent>",
                "Receiver<PopupLifecycleEvent>",
            ] {
                for line in src.lines().filter(|l| l.contains(plain)) {
                    assert!(!line.contains("mpsc"), "{file}: {line}");
                }
            }
        }
    }
}
