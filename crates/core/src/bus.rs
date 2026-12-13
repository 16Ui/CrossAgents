//! Event bus: persist, then broadcast, then notify sinks.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::{Mutex, broadcast};

use crate::error::CoreError;
use crate::event::{Event, EventKind, EventSink};
use crate::store::Store;

const CHANNEL_CAPACITY: usize = 1024;

/// How many live event streams are open. The hub's own sinks are not streams, so this is the
/// GUI (and a `crossagents events` tail): the browser tools answer at once that a window is
/// needed when it is zero, instead of waiting for a viewer that is not there (docs/BROWSER.md).
#[derive(Debug, Default)]
pub struct Viewers {
    open: AtomicUsize,
}

impl Viewers {
    /// Counts one stream until the guard is dropped.
    pub fn attach(self: &Arc<Self>) -> ViewerGuard {
        self.open.fetch_add(1, Ordering::SeqCst);
        ViewerGuard(self.clone())
    }

    pub fn count(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }
}

/// One open stream; dropping it (the client went away) stops counting it.
pub struct ViewerGuard(Arc<Viewers>);

impl Drop for ViewerGuard {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct EventBus {
    store: Arc<dyn Store>,
    tx: broadcast::Sender<Event>,
    sinks: Vec<Arc<dyn EventSink>>,
    /// Serializes append + broadcast so subscribers always see events in `seq` order.
    publish_lock: Mutex<()>,
    // Subscription and the broadcast watermark advance under the same short lock.
    range: Arc<std::sync::Mutex<(u64, u64)>>,
}

impl EventBus {
    pub fn new(store: Arc<dyn Store>) -> Self {
        let (tx, _) = broadcast::channel(CHANNEL_CAPACITY);
        Self {
            store,
            tx,
            sinks: Vec::new(),
            publish_lock: Mutex::new(()),
            range: Default::default(),
        }
    }

    pub fn with_sink(mut self, sink: Arc<dyn EventSink>) -> Self {
        self.sinks.push(sink);
        self
    }

    pub fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    pub async fn publish(&self, kind: EventKind) -> Result<Event, CoreError> {
        self.publish_delivery(kind, None).await
    }

    pub async fn publish_delivery(
        &self,
        kind: EventKind,
        record: Option<crate::store::DeliveryRecord>,
    ) -> Result<Event, CoreError> {
        let event = {
            let _guard = self.publish_lock.lock().await;
            let event = match record {
                Some(record) => self.store.append_delivery(kind, record).await?,
                None => self.store.append_event(kind).await?,
            };
            // Having no subscribers is fine.
            let mut range = self.range.lock().unwrap();
            if range.0 == 0 {
                range.0 = event.seq;
            }
            range.1 = event.seq;
            let _ = self.tx.send(event.clone());
            event
        };
        for sink in &self.sinks {
            sink.handle(&event).await;
        }
        Ok(event)
    }

    pub fn reliable(&self) -> ReliableEvents {
        let range = self.range.lock().unwrap();
        ReliableEvents {
            rx: self.subscribe(),
            store: self.store.clone(),
            range: self.range.clone(),
            cursor: range.1,
            backlog: Default::default(),
            until: 0,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }
}

/// Lossless across broadcast lag for this subscription. Replays bounded SQLite
/// pages only on overflow. A fresh subscription starts at the current bus head.
pub struct ReliableEvents {
    rx: broadcast::Receiver<Event>,
    store: Arc<dyn Store>,
    range: Arc<std::sync::Mutex<(u64, u64)>>,
    cursor: u64,
    until: u64,
    backlog: std::collections::VecDeque<Event>,
}
impl ReliableEvents {
    pub async fn recv(&mut self) -> Result<Event, broadcast::error::RecvError> {
        loop {
            if let Some(event) = self.backlog.pop_front() {
                if event.seq > self.cursor {
                    self.cursor = event.seq;
                    return Ok(event);
                }
                continue;
            }
            if self.until > self.cursor {
                match self.store.events_since(self.cursor, 256).await {
                    Ok(page) if !page.is_empty() => {
                        self.backlog
                            .extend(page.into_iter().take_while(|e| e.seq <= self.until));
                        if self.backlog.is_empty() {
                            self.cursor = self.until;
                        }
                    }
                    Ok(_) => self.cursor = self.until,
                    Err(err) => {
                        tracing::warn!(%err,"retrying event replay");
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                }
                continue;
            }
            match self.rx.recv().await {
                Ok(event) if event.seq > self.cursor => {
                    self.cursor = event.seq;
                    return Ok(event);
                }
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    let range = *self.range.lock().unwrap();
                    if self.cursor == 0 {
                        self.cursor = range.0.saturating_sub(1);
                    }
                    self.until = range.1;
                    tracing::warn!(
                        missed,
                        after = self.cursor,
                        until = self.until,
                        "replaying event backlog"
                    );
                }
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use chrono::Utc;
    use uuid::Uuid;

    use super::*;
    use crate::event::EVENT_SCHEMA_VERSION;
    use crate::ids::{AgentId, RunId, TaskId};
    use crate::model::{Agent, AgentStatus, Run, Task};
    use crate::store::AgentKey;

    #[derive(Default)]
    struct MemStore {
        events: StdMutex<Vec<Event>>,
    }

    impl crate::DeliveryStore for MemStore {}

    #[async_trait]
    impl Store for MemStore {
        async fn insert_agent(&self, _: &Agent) -> Result<(), CoreError> {
            unimplemented!()
        }
        async fn get_agent(&self, _: &AgentKey) -> Result<Agent, CoreError> {
            unimplemented!()
        }
        async fn list_agents(&self) -> Result<Vec<Agent>, CoreError> {
            unimplemented!()
        }
        async fn delete_agent(&self, _: AgentId) -> Result<(), CoreError> {
            unimplemented!()
        }
        async fn update_agent_status(&self, _: AgentId, _: AgentStatus) -> Result<(), CoreError> {
            unimplemented!()
        }
        async fn append_event(&self, kind: EventKind) -> Result<Event, CoreError> {
            let mut events = self.events.lock().unwrap();
            let event = Event {
                seq: events.len() as u64 + 1,
                id: Uuid::now_v7(),
                ts: Utc::now(),
                schema: EVENT_SCHEMA_VERSION,
                kind,
            };
            events.push(event.clone());
            Ok(event)
        }
        async fn events_since(&self, after: u64, _: u32) -> Result<Vec<Event>, CoreError> {
            let events = self.events.lock().unwrap();
            Ok(events.iter().filter(|e| e.seq > after).cloned().collect())
        }
        async fn latest_event_seq(&self) -> Result<u64, CoreError> {
            Ok(self.events.lock().unwrap().len() as u64)
        }
        async fn insert_run(&self, _: &Run) -> Result<(), CoreError> {
            unimplemented!()
        }
        async fn get_run(&self, _: RunId) -> Result<Run, CoreError> {
            unimplemented!()
        }
        async fn list_runs(&self) -> Result<Vec<Run>, CoreError> {
            unimplemented!()
        }
        async fn update_run(&self, _: &Run) -> Result<(), CoreError> {
            unimplemented!()
        }
        async fn insert_task(&self, _: &Task) -> Result<(), CoreError> {
            unimplemented!()
        }
        async fn get_task(&self, _: TaskId) -> Result<Task, CoreError> {
            unimplemented!()
        }
        async fn list_tasks(&self, _: RunId) -> Result<Vec<Task>, CoreError> {
            unimplemented!()
        }
        async fn update_task(&self, _: &Task) -> Result<(), CoreError> {
            unimplemented!()
        }
        async fn insert_account(&self, _: &crate::Account) -> Result<(), CoreError> {
            unimplemented!()
        }
        async fn get_account(&self, _: &str) -> Result<crate::Account, CoreError> {
            unimplemented!()
        }
        async fn list_accounts(&self) -> Result<Vec<crate::Account>, CoreError> {
            unimplemented!()
        }
        async fn delete_account(&self, _: &str) -> Result<(), CoreError> {
            unimplemented!()
        }
    }

    #[derive(Default)]
    struct CountingSink(AtomicUsize);

    #[async_trait]
    impl EventSink for CountingSink {
        async fn handle(&self, _: &Event) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn event_only_store_refuses_an_untracked_delivery() {
        let store = Arc::new(MemStore::default());
        let bus = EventBus::new(store.clone());
        assert!(matches!(
            bus.publish_delivery(EventKind::HubStopping, Some(Default::default()))
                .await,
            Err(CoreError::Unsupported(_))
        ));
        assert_eq!(store.latest_event_seq().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn lag_catches_up_once_from_subscription_boundary() {
        let bus = EventBus::new(Arc::new(MemStore::default()));
        bus.publish(EventKind::HubStopping).await.unwrap();
        let mut events = bus.reliable();
        for _ in 0..CHANNEL_CAPACITY + 10 {
            bus.publish(EventKind::HubStopping).await.unwrap();
        }
        for seq in 2..=CHANNEL_CAPACITY as u64 + 11 {
            assert_eq!(events.recv().await.unwrap().seq, seq);
        }
        let tail = bus.publish(EventKind::HubStopping).await.unwrap();
        assert_eq!(events.recv().await.unwrap(), tail);
    }

    #[tokio::test]
    async fn publish_persists_broadcasts_and_notifies() {
        let store = Arc::new(MemStore::default());
        let sink = Arc::new(CountingSink::default());
        let bus = EventBus::new(store.clone()).with_sink(sink.clone());
        let mut rx = bus.subscribe();

        let first = bus
            .publish(EventKind::HubStarted {
                version: "0".into(),
            })
            .await
            .unwrap();
        let second = bus.publish(EventKind::HubStopping).await.unwrap();

        assert_eq!((first.seq, second.seq), (1, 2));
        assert_eq!(store.events_since(0, 10).await.unwrap().len(), 2);
        assert_eq!(rx.recv().await.unwrap(), first);
        assert_eq!(rx.recv().await.unwrap(), second);
        assert_eq!(sink.0.load(Ordering::SeqCst), 2);
    }
}
