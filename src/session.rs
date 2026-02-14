//! Cascade session manager — maps session IDs to cascade IDs for reuse.
//!
//! Mimics real webview behavior: one chat tab = one cascade with many messages.
//! Without this, every API call creates a new cascade — an obvious automation
//! fingerprint (100 calls = 100 single-message cascades).

use std::collections::HashMap;
use std::time::Instant;
use tokio::sync::RwLock;

const DEFAULT_SESSION: &str = "__default__";
const SESSION_TTL_SECS: u64 = 3600 * 4; // 4 hours

#[derive(Clone)]
struct Session {
    cascade_id: String,
    created: Instant,
    last_used: Instant,
    msg_count: u64,
}

pub struct SessionManager {
    sessions: RwLock<HashMap<String, Session>>,
}

/// Result of session resolution.
pub struct SessionResult {
    pub cascade_id: String,
}

impl SessionManager {
    pub fn new() -> Self {
        Self {
            sessions: RwLock::new(HashMap::new()),
        }
    }

    /// Get existing cascade for session, or create a new one.
    ///
    /// - `session_id = None` → use default session
    /// - `session_id = Some("new")` → always create fresh cascade
    /// - `session_id = Some("my-task")` → reuse cascade for that task
    ///
    /// Uses double-check locking to avoid TOCTOU races: after creating a cascade,
    /// re-acquires the lock and checks if another request raced us.
    pub async fn get_or_create<F, Fut>(
        &self,
        session_id: Option<&str>,
        create_fn: F,
    ) -> Result<SessionResult, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<String, String>>,
    {
        // "new" always creates a fresh cascade
        if session_id == Some("new") {
            let cascade_id = create_fn().await?;
            let new_sid = format!("s-{}", &uuid::Uuid::new_v4().to_string()[..8]);
            let mut sessions = self.sessions.write().await;
            sessions.insert(
                new_sid.clone(),
                Session {
                    cascade_id: cascade_id.clone(),
                    created: Instant::now(),
                    last_used: Instant::now(),
                    msg_count: 0,
                },
            );
            return Ok(SessionResult {
                cascade_id,
            });
        }

        let sid = session_id.unwrap_or(DEFAULT_SESSION).to_string();

        // Check existing — only need write lock for cleanup + mutation
        {
            let mut sessions = self.sessions.write().await;
            cleanup_expired(&mut sessions);
            if let Some(sess) = sessions.get_mut(&sid) {
                sess.last_used = Instant::now();
                sess.msg_count += 1;
                return Ok(SessionResult {
                    cascade_id: sess.cascade_id.clone(),
                });
            }
        }
        // Lock released before async create_fn

        // Create new cascade (this may take a while — lock is NOT held)
        let cascade_id = create_fn().await?;

        // Double-check: another request may have raced us and created the same session
        {
            let mut sessions = self.sessions.write().await;
            if let Some(existing) = sessions.get_mut(&sid) {
                // Another request won the race — use their cascade, discard ours
                existing.last_used = Instant::now();
                existing.msg_count += 1;
                return Ok(SessionResult {
                    cascade_id: existing.cascade_id.clone(),
                });
            }
            sessions.insert(
                sid.clone(),
                Session {
                    cascade_id: cascade_id.clone(),
                    created: Instant::now(),
                    last_used: Instant::now(),
                    msg_count: 1,
                },
            );
        }
        Ok(SessionResult {
            cascade_id,
        })
    }

    /// List all active sessions.
    pub async fn list_sessions(&self) -> serde_json::Value {
        let mut sessions = self.sessions.write().await;
        cleanup_expired(&mut sessions);

        let now = Instant::now();
        let mut map = serde_json::Map::new();
        for (sid, sess) in sessions.iter() {
            map.insert(
                sid.clone(),
                serde_json::json!({
                    "cascade_id": sess.cascade_id,
                    "msg_count": sess.msg_count,
                    "age_seconds": now.duration_since(sess.created).as_secs(),
                    "idle_seconds": now.duration_since(sess.last_used).as_secs(),
                }),
            );
        }
        serde_json::Value::Object(map)
    }

    /// Delete a session. Returns true if it existed.
    pub async fn delete_session(&self, session_id: &str) -> bool {
        let mut sessions = self.sessions.write().await;
        sessions.remove(session_id).is_some()
    }
}

fn cleanup_expired(sessions: &mut HashMap<String, Session>) {
    let now = Instant::now();
    sessions.retain(|_, s| {
        now.duration_since(s.last_used).as_secs() < SESSION_TTL_SECS
    });
}
