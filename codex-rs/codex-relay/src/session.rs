use crate::{
    error::{Failure, Result},
    extractor::{RelayRequest, single},
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use uuid::Uuid;

type Digest = blake3::Hash;

#[derive(Clone)]
struct History {
    uuid: Uuid,
    model: String,
    generation: u64,
    turn: Option<Digest>,
    previous: VecDeque<Digest>,
    thread: Option<Digest>,
    count: usize,
    prefix: Digest,
    semantic: Digest,
    interrupted: bool,
    turn_state: Option<HeaderValue>,
}

struct Entry {
    history: Option<History>,
    active: Option<Uuid>,
    touched: Instant,
}

pub struct Store {
    entries: Mutex<HashMap<Digest, Entry>>,
    secret: [u8; 32],
    cap: usize,
    ttl: Duration,
}

pub struct Lease {
    store: Arc<Store>,
    key: Digest,
    id: Uuid,
    pending: Option<History>,
    pub session: Uuid,
    pub generation: u64,
    pub transition: &'static str,
    pub committed: bool,
}

impl Store {
    pub fn new(cap: usize, ttl: Duration) -> Arc<Self> {
        let mut secret = [0; 32];
        secret[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        secret[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        Arc::new(Self {
            entries: Mutex::new(HashMap::new()),
            secret,
            cap,
            ttl,
        })
    }
    fn lock(&self) -> MutexGuard<'_, HashMap<Digest, Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn hash(&self, data: &[u8]) -> Digest {
        blake3::keyed_hash(&self.secret, data)
    }

    pub fn begin(
        self: &Arc<Self>,
        r: &RelayRequest,
        headers: &HeaderMap,
        fallback: bool,
    ) -> Result<Lease> {
        let explicit = single(headers, "x-relay-session-key")?;
        let thread = single(headers, "thread-id")?;
        for value in [explicit, thread].into_iter().flatten() {
            if !(1..=128).contains(&value.len())
                || !value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            {
                return Err(Failure::invalid());
            }
        }
        // One configured downstream principal per process. Keep the key sources disjoint.
        let key = match (explicit, thread) {
            (Some(k), _) => self.hash(format!("explicit:{k}").as_bytes()),
            (_, Some(k)) => self.hash(format!("thread:{k}").as_bytes()),
            _ if fallback => self.hash(Uuid::new_v4().as_bytes()),
            _ => return Err(Failure::bad("missing_session_key")),
        };
        let thread = thread.map(|s| self.hash(s.as_bytes()));
        let turn = r.turn(headers)?.map(|s| self.hash(s.as_bytes()));
        let items = r.input.as_array().ok_or_else(Failure::invalid)?;
        let id = Uuid::new_v4();
        let now = Instant::now();
        let previous = {
            let mut entries = self.lock();
            entries.retain(|_, e| {
                e.active.is_some() || now.saturating_duration_since(e.touched) < self.ttl
            });
            if !entries.contains_key(&key) && entries.len() >= self.cap {
                let oldest = entries
                    .iter()
                    .filter(|(_, e)| e.active.is_none())
                    .min_by_key(|(_, e)| e.touched)
                    .map(|(k, _)| *k)
                    .ok_or_else(Failure::unavailable)?;
                entries.remove(&oldest);
            }
            let entry = entries.entry(key).or_insert(Entry {
                history: None,
                active: None,
                touched: now,
            });
            if entry.active.is_some() {
                return Err(Failure::new(StatusCode::CONFLICT, "session_busy"));
            }
            entry.active = Some(id);
            entry.history.clone()
        };
        let mut lease = Lease {
            store: self.clone(),
            key,
            id,
            pending: None,
            session: Uuid::new_v4(),
            generation: 1,
            transition: "start",
            committed: false,
        };
        // Hash outside the store lock. A dropped lease rolls back the reservation on any error.
        let digest = |v: &[Value]| -> Result<Digest> {
            Ok(self.hash(&serde_json::to_vec(v).map_err(|_| Failure::invalid())?))
        };
        let semantic = self.hash(&serde_json::to_vec(r).map_err(|_| Failure::invalid())?);
        let prefix = digest(items)?;
        let mut next = History {
            uuid: lease.session,
            model: r.model.clone(),
            generation: 1,
            turn,
            thread,
            previous: VecDeque::new(),
            count: items.len(),
            prefix,
            semantic,
            interrupted: false,
            turn_state: None,
        };
        if let Some(old) = previous {
            if thread.is_some() && old.thread.is_some() && thread != old.thread {
                return Err(Failure::bad("session_identity_conflict"));
            }
            next.thread = thread.or(old.thread);
            if old.model == r.model {
                if turn.is_some_and(|v| old.previous.contains(&v)) {
                    return Err(Failure::new(StatusCode::CONFLICT, "stale_turn"));
                }
                let extends =
                    items.len() >= old.count && digest(&items[..old.count])? == old.prefix;
                let added = if extends {
                    &items[old.count..]
                } else {
                    &items[..]
                };
                let has_user = added.iter().any(|item| item["role"] == "user");
                let has_tool = added.iter().any(|item| {
                    matches!(
                        item["type"].as_str(),
                        Some("function_call_output" | "custom_tool_call_output")
                    )
                });
                let same_turn = match (turn, old.turn) {
                    (Some(a), Some(b)) => a == b,
                    (Some(_), None) if !extends && has_user => false,
                    _ if semantic == old.semantic => old.interrupted,
                    _ if extends && has_user => false,
                    _ if extends && has_tool => true,
                    _ if !extends && has_user && thread.is_some() => false,
                    _ => return Err(Failure::bad("ambiguous_history")),
                };
                next.uuid = old.uuid;
                next.generation = old.generation;
                next.previous = old.previous;
                if same_turn {
                    next.turn = turn.or(old.turn);
                    next.turn_state = old.turn_state;
                    lease.transition = if old.interrupted && semantic == old.semantic {
                        "retry"
                    } else {
                        "continue"
                    };
                } else {
                    if let Some(last) = old.turn {
                        next.previous.push_back(last);
                    }
                    if next.previous.len() > 32 {
                        next.previous.pop_front();
                    }
                    next.generation += 1;
                    lease.transition = "new_turn";
                }
            } else {
                lease.transition = "model_change";
            }
        } else if explicit.is_none() && thread.is_none() {
            lease.transition = "ephemeral";
        }
        lease.session = next.uuid;
        lease.generation = next.generation;
        lease.pending = Some(next);
        Ok(lease)
    }
}

impl Lease {
    pub fn upstream_headers(&self) -> HeaderMap {
        let id = self.session.to_string();
        let mut headers = codex_api::build_session_headers(Some(id.clone()), Some(id));
        if let Some(state) = self.pending.as_ref().and_then(|h| h.turn_state.as_ref()) {
            headers.insert("x-codex-turn-state", state.clone());
        }
        headers
    }

    pub fn capture_state(&mut self, headers: &HeaderMap) {
        if let Some(history) = &mut self.pending
            && history.turn_state.is_none()
            && let Some(value) = headers.get("x-codex-turn-state")
            && !value.is_empty()
            && value.len() <= 8192
        {
            let mut state = value.clone();
            state.set_sensitive(true);
            history.turn_state = Some(state);
        }
    }

    pub fn finish(&mut self, interrupted: bool) {
        let Some(mut next) = self.pending.take() else {
            return;
        };
        let mut entries = self.store.lock();
        if let Some(entry) = entries.get_mut(&self.key)
            && entry.active == Some(self.id)
        {
            next.interrupted = interrupted;
            entry.history = Some(next);
            entry.active = None;
            entry.touched = Instant::now();
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.pending.is_none() && self.committed {
            return;
        }
        if self.committed {
            self.finish(true);
            return;
        }
        let mut entries = self.store.lock();
        if let Some(entry) = entries.get_mut(&self.key)
            && entry.active == Some(self.id)
        {
            entry.active = None;
            if entry.history.is_none() {
                entries.remove(&self.key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use serde_json::json;

    fn request(text: &str) -> serde_json::Result<RelayRequest> {
        serde_json::from_value(json!({"model":"test", "input":[{"role":"user", "content":text}]}))
    }

    #[test]
    fn rollback_and_late_drop_preserve_active_lease() -> Result<()> {
        let store = Store::new(1, Duration::from_secs(60));
        let mut headers = HeaderMap::new();
        headers.insert("thread-id", HeaderValue::from_static("fixture"));
        let req = request("repeat").map_err(|_| Failure::invalid())?;
        let mut first = store.begin(&req, &headers, false)?;
        first.committed = true;
        first.finish(false);
        let rolled_back = store.begin(&req, &headers, false)?;
        assert_eq!(rolled_back.generation, 2);
        drop(rolled_back);
        let mut next = store.begin(&req, &headers, false)?;
        assert_eq!(next.generation, 2);
        assert_eq!(next.session, first.session);
        drop(first);
        assert!(matches!(
            store.begin(&req, &headers, false),
            Err(Failure {
                code: "session_busy",
                ..
            })
        ));
        next.committed = true;
        drop(next);
        let retry = store.begin(&req, &headers, false)?;
        assert_eq!(retry.generation, 2);
        assert_eq!(retry.transition, "retry");
        Ok(())
    }

    #[test]
    fn reject_conflicting_metadata_and_mismatched_thread() -> Result<()> {
        let store = Store::new(4, Duration::from_secs(60));
        let mut headers = HeaderMap::new();
        headers.insert("x-relay-session-key", HeaderValue::from_static("test"));
        headers.insert("thread-id", HeaderValue::from_static("first"));
        let mut req = request("text").map_err(|_| Failure::invalid())?;
        let mut lease = store.begin(&req, &headers, false)?;
        lease.committed = true;
        lease.finish(false);
        headers.insert("thread-id", HeaderValue::from_static("second"));
        assert!(matches!(
            store.begin(&req, &headers, false),
            Err(Failure {
                code: "session_identity_conflict",
                ..
            })
        ));
        headers.insert("thread-id", HeaderValue::from_static("first"));
        headers.insert(
            "x-codex-turn-metadata",
            HeaderValue::from_static(r#"{"turn_id":"one"}"#),
        );
        req=serde_json::from_value(json!({"model":"test", "input":[], "client_metadata":{"x-codex-turn-metadata":r#"{"turn_id":"two"}"#}})).map_err(|_|Failure::invalid())?;
        assert!(matches!(
            req.turn(&headers),
            Err(Failure {
                code: "invalid_turn_metadata",
                ..
            })
        ));
        Ok(())
    }
}
