use std::collections::HashMap;
use std::ops::DerefMut;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use p2panda::streams::EphemeralStreamPublisher;
use p2panda::{Topic, VerifyingKey};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock};
use tracing::{error, warn};

use crate::ephemeral_message::EphemeralMessage;
use crate::node::NodeInner;
use crate::traits::TopicSubscription;

const OFFLINE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthorTrackerMessage {
    Hello,
    Ping,
    Bye,
}

impl std::fmt::Display for AuthorTrackerMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            AuthorTrackerMessage::Hello => write!(f, "Hello message"),
            AuthorTrackerMessage::Ping => write!(f, "Ping message"),
            AuthorTrackerMessage::Bye => write!(f, "Bye message"),
        }
    }
}

pub struct AuthorTracker<T> {
    last_ping: Mutex<HashMap<VerifyingKey, Instant>>,
    subscribable_topic: Arc<T>,
    node: Arc<NodeInner>,
    topic: Topic,
    tx: RwLock<Option<EphemeralStreamPublisher<EphemeralMessage>>>,
}

impl<T: TopicSubscription> AuthorTracker<T> {
    pub fn new(node: Arc<NodeInner>, topic: Topic, subscribable_topic: Arc<T>) -> Arc<Self> {
        Arc::new(Self {
            last_ping: Mutex::new(HashMap::new()),
            subscribable_topic,
            node,
            topic,
            tx: RwLock::new(None),
        })
    }

    pub async fn set_topic_tx(&self, tx: Option<EphemeralStreamPublisher<EphemeralMessage>>) {
        let mut tx_guard = self.tx.write().await;

        // Send good bye message to the network
        if let Some(tx) = tx_guard.as_ref() {
            send_message(tx, AuthorTrackerMessage::Bye).await;
        }

        // Set all authors that the tracker has seen to offline, authors the tracker hasn't seen
        // are already offline
        let old_authors = std::mem::take(self.last_ping.lock().await.deref_mut());
        for author in old_authors.into_keys() {
            self.subscribable_topic.author_left(author);
            self.set_last_seen(author).await;
        }

        let this_author = self.node.verifying_key;
        if tx.is_some() {
            self.subscribable_topic.author_joined(this_author);
        } else {
            self.subscribable_topic.author_left(this_author);
            self.set_last_seen(this_author).await;
        }

        *tx_guard = tx;
    }

    pub async fn received(&self, author: VerifyingKey, message: AuthorTrackerMessage) {
        match message {
            AuthorTrackerMessage::Hello => {
                self.join(author).await;
            }
            AuthorTrackerMessage::Ping => {
                self.ping(author).await;
            }
            AuthorTrackerMessage::Bye => {
                self.left(author).await;
            }
        }
    }

    async fn send(&self, message: AuthorTrackerMessage) {
        if let Some(tx) = self.tx.read().await.as_ref() {
            send_message(tx, message).await;
        }
    }

    async fn join(&self, author: VerifyingKey) {
        self.last_ping.lock().await.insert(author, Instant::now());
        self.subscribable_topic.author_joined(author);
        self.set_last_seen(author).await;

        // Send a ping to the network to ensure that the new author knows we exist
        // Normally we send a ping every `OFFLINE_TIMEOUT / 2`
        self.send(AuthorTrackerMessage::Ping).await;
    }

    pub async fn ping(&self, author: VerifyingKey) {
        let old = self.last_ping.lock().await.insert(author, Instant::now());

        if old.is_none() {
            self.subscribable_topic.author_joined(author);

            // Our hello might have been lost (for example when it was send before we had any
            // neighbours), make sure the new author learns about us as well.
            self.send(AuthorTrackerMessage::Ping).await;
        }
        self.set_last_seen(author).await;
    }

    async fn left(&self, author: VerifyingKey) {
        self.last_ping.lock().await.remove(&author);
        self.subscribable_topic.author_left(author);
        self.set_last_seen(author).await;
    }

    pub async fn spawn(&self) {
        // Send a hello to the network so other authors know we joined the topic
        self.send(AuthorTrackerMessage::Hello).await;

        let mut interval = tokio::time::interval(OFFLINE_TIMEOUT / 2);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip over the first tick which completes immediately
        interval.tick().await;

        loop {
            interval.tick().await;

            // Send a ping to the network so that we won't be marked as offline
            self.send(AuthorTrackerMessage::Ping).await;
            let mut expired = Vec::new();
            self.last_ping.lock().await.retain(|author, instant| {
                if instant.elapsed() > OFFLINE_TIMEOUT {
                    expired.push(*author);
                    false
                } else {
                    true
                }
            });

            for author in expired {
                self.subscribable_topic.author_left(author);
                self.set_last_seen(author).await;
            }
        }
    }

    async fn set_last_seen(&self, author: VerifyingKey) {
        if let Err(error) = self
            .node
            .topic_store
            .set_last_seen_for_author(self.topic, author, Some(Utc::now()))
            .await
        {
            error!("Failed to set last seen for author {author}: {error}");
        }
    }
}

async fn send_message(
    tx: &EphemeralStreamPublisher<EphemeralMessage>,
    message: AuthorTrackerMessage,
) {
    if let Err(err) = tx.publish(EphemeralMessage::AuthorTracker(message)).await {
        warn!("error occurred when sending ephemeral message: {err}");
    }
}
