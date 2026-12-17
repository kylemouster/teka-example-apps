use std::{sync::Arc, time::Duration};

use axum::{
    extract::ws::{Message, WebSocketUpgrade},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::Value;
use tokio::{
    sync::{Semaphore, watch},
    time::{interval, timeout},
};

use super::Service;

fn heartbeat() -> Message {
    Message::Text(r#"{"type":"HEARTBEAT"}"#.into())
}

/// Pushes a JSON view of the service to WebSocket clients when it changes.
pub(super) struct StatusStream {
    view: fn(&Service) -> Value,
    clients: Arc<Semaphore>,
    updates: watch::Sender<(Value, Message)>,
}

impl StatusStream {
    pub(super) fn new(view: fn(&Service) -> Value) -> Self {
        Self {
            view,
            clients: Arc::new(Semaphore::new(8)),
            updates: watch::Sender::new((Value::Null, heartbeat())),
        }
    }

    pub(super) fn sample(&self, service: &Service) {
        self.updates.send_if_modified(|(current, message)| {
            let next = (self.view)(service);
            let changed = *current != next;
            if changed {
                *message = Message::Text(next.to_string().into());
                *current = next;
            }
            changed
        });
    }

    pub(super) fn upgrade(&self, service: &Service, upgrade: WebSocketUpgrade) -> Response {
        let Ok(permit) = self.clients.clone().try_acquire_owned() else {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        };
        let mut updates = self.updates.subscribe();
        self.sample(service);
        let mut message = updates.borrow_and_update().1.clone();
        let shutdown = service.shutting_down.clone();
        upgrade.max_message_size(1024).on_upgrade(move |mut socket| async move {
            let _permit = permit;
            let mut tick = interval(Duration::from_secs(5));
            tick.reset();
            loop {
                if !matches!(timeout(Duration::from_secs(1), socket.send(message)).await, Ok(Ok(()))) {
                    return;
                }
                message = loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        incoming = socket.recv() => match incoming {
                            Some(Ok(message)) if !matches!(message, Message::Close(_)) => continue,
                            _ => return,
                        },
                        _ = tick.tick() => break heartbeat(),
                        changed = updates.changed() => {
                            if changed.is_err() { return; }
                            break updates.borrow_and_update().1.clone();
                        }
                    }
                };
            }
        })
    }
}
