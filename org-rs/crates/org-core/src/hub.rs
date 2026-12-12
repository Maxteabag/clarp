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

#[derive(Default)]
pub struct RoomEventHub {
    channels: Mutex<HashMap<String, broadcast::Sender<RoomSseEvent>>>,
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

    fn sender_for(&self, room_id: &str) -> broadcast::Sender<RoomSseEvent> {
        let mut guard = self
            .channels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .entry(room_id.to_string())
            .or_insert_with(|| broadcast::channel(256).0)
            .clone()
    }

    pub fn subscribe(&self, room_id: &str) -> broadcast::Receiver<RoomSseEvent> {
        self.sender_for(room_id).subscribe()
    }

    pub fn publish(&self, room_id: &str, event: RoomSseEvent) {
        let tx = self.sender_for(room_id);
        let _ = tx.send(event);
    }
}
