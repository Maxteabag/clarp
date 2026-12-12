use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::sync::{broadcast, watch};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSseEvent {
    pub event_type: String,
    pub id: String,
    pub data: Value,
}

struct RoomChannel {
    sender: broadcast::Sender<RoomSseEvent>,
    empty_through: i64,
}

#[derive(Default)]
pub struct RoomEventHub {
    channels: Mutex<HashMap<String, RoomChannel>>,
    removals: watch::Sender<()>,
}

impl RoomEventHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wake existing readers to check whether their own account still
    /// exists. The notification contains no member identity.
    pub fn account_removed(&self) {
        self.removals.send_replace(());
    }

    pub fn account_removals(&self) -> watch::Receiver<()> {
        self.removals.subscribe()
    }

    pub fn subscribe(&self, room_id: &str) -> broadcast::Receiver<RoomSseEvent> {
        self.subscribe_with_history(room_id).0
    }

    /// A room can begin long after other rooms. Share one proven lower
    /// bound with its readers for the lifetime of this in-memory channel.
    pub fn subscribe_with_history(
        &self,
        room_id: &str,
    ) -> (broadcast::Receiver<RoomSseEvent>, i64) {
        let mut channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(channel) = channels.get(room_id) {
            return (channel.sender.subscribe(), channel.empty_through);
        }
        let (sender, receiver) = broadcast::channel(256);
        channels.insert(
            room_id.to_owned(),
            RoomChannel {
                sender,
                empty_through: 0,
            },
        );
        (receiver, 0)
    }

    /// SQLite assigns messages monotonically increasing sequence numbers,
    /// even after deletion. Do not retain message contents or membership.
    pub fn note_empty_prefix(&self, room_id: &str, through: i64) {
        let mut channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(channel) = channels.get_mut(room_id) {
            channel.empty_through = channel.empty_through.max(through);
        }
    }

    pub fn publish(&self, room_id: &str, event: RoomSseEvent) {
        // Write-only rooms need no broadcast buffer. A new reader can
        // replay from the durable log. Wake listeners outside the map lock.
        let sender = {
            let mut channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            let Some(channel) = channels.get(room_id) else {
                return;
            };
            if channel.sender.receiver_count() == 0 {
                channels.remove(room_id);
                return;
            }
            channel.sender.clone()
        };
        let _ = sender.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unobserved_rooms_need_no_queue_and_readers_can_return() {
        let hub = RoomEventHub::new();
        let send = || {
            hub.publish(
                "first",
                RoomSseEvent {
                    event_type: "message".into(),
                    id: "1".into(),
                    data: Value::Null,
                },
            )
        };
        send();
        assert!(hub.channels.lock().unwrap().is_empty());
        for _ in 0..2 {
            let mut one = hub.subscribe("first");
            let mut two = hub.subscribe("first");
            send();
            assert_eq!(one.try_recv().unwrap().id, "1");
            assert_eq!(two.try_recv().unwrap().id, "1");
            drop(one);
            send();
            assert_eq!(two.try_recv().unwrap().id, "1");
            drop(two);
            send();
            assert!(hub.channels.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn a_listener_can_reenter_the_hub_when_it_is_woken() {
        use std::future::Future;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::task::{Context, Wake, Waker};

        struct Listener {
            hub: Arc<RoomEventHub>,
            free: AtomicBool,
        }
        impl Wake for Listener {
            fn wake(self: Arc<Self>) {
                self.free
                    .store(self.hub.channels.try_lock().is_ok(), Ordering::SeqCst);
            }
        }
        let hub = Arc::new(RoomEventHub::new());
        let listener = Arc::new(Listener {
            hub: hub.clone(),
            free: AtomicBool::new(false),
        });
        let waker = Waker::from(listener.clone());
        let mut context = Context::from_waker(&waker);
        let mut reader = hub.subscribe("first");
        let mut read = Box::pin(reader.recv());
        assert!(read.as_mut().poll(&mut context).is_pending());
        hub.publish(
            "first",
            RoomSseEvent {
                event_type: "message".into(),
                id: "1".into(),
                data: Value::Null,
            },
        );
        assert!(listener.free.load(Ordering::SeqCst));
        assert!(read.as_mut().poll(&mut context).is_ready());
    }
}
