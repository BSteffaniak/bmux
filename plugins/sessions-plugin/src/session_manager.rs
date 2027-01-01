//! Session manager, owned by the sessions plugin.
//!
//! `SessionManager` tracks every session known to the host: its
//! identity, name, and client set. The sessions plugin owns and
//! constructs this type: the activated plugin instance holds it, and
//! other plugins reach session records only through the plugin's typed
//! services.
//!
//! The heavier `SessionRuntimeManager` (pane PTY processes, snapshot
//! plumbing, event fan-out) remains in `packages/server` — it is too
//! entangled with server-specific runtime primitives (`bmux_pty`,
//! tokio channels, recording runtimes) to relocate without a
//! dependency explosion.

use bmux_error::Result;
use bmux_session_models::{Session, SessionId, SessionInfo};
use std::collections::BTreeMap;

/// Authoritative session roster. Owns every live session's static
/// identity and client-set metadata.
#[derive(Debug, Default)]
pub struct SessionManager {
    sessions: BTreeMap<SessionId, Session>,
}

impl bmux_snapshot_runtime::Saved for SessionManager {
    type Part = Vec<Session>;

    fn saved(&self) -> Vec<Session> {
        self.sessions
            .values()
            .cloned()
            .map(|mut session| {
                // A client is one connection: its membership ends with it.
                session.clients.clear();
                session
            })
            .collect()
    }

    fn removed(before: &Vec<Session>, after: &Vec<Session>) -> bool {
        before
            .iter()
            .any(|session| after.iter().all(|kept| kept.id != session.id))
    }
}

impl SessionManager {
    /// Construct an empty session manager.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            sessions: BTreeMap::new(),
        }
    }

    /// Create a new session with an optional name. Returns the
    /// generated id.
    ///
    /// # Errors
    ///
    /// Today this method is infallible but keeps the `Result` return
    /// type for symmetry with [`Self::insert_session`] and for future
    /// capacity errors.
    pub fn create_session(&mut self, name: Option<String>) -> Result<SessionId> {
        let session = Session::new(name);
        let id = session.id;
        self.sessions.insert(id, session);
        Ok(id)
    }

    /// Insert a preconstructed session (used by restore paths).
    ///
    /// # Errors
    ///
    /// Returns an error when a session with the same id already exists.
    pub fn insert_session(&mut self, session: Session) -> Result<()> {
        let id = session.id;
        if self.sessions.contains_key(&id) {
            return Err(bmux_error::err!("Session already exists: {id}"));
        }
        self.sessions.insert(id, session);
        Ok(())
    }

    /// Add the `saved` sessions that are not here. Those that are may run, and
    /// stay as they are. The clients in older files are of connections that
    /// are gone.
    pub fn restore(&mut self, saved: Vec<Session>) {
        for mut session in saved {
            session.clients.clear();
            self.sessions.entry(session.id).or_insert(session);
        }
    }

    /// Reference to a session by id.
    #[must_use]
    pub fn get_session(&self, session_id: &SessionId) -> Option<&Session> {
        self.sessions.get(session_id)
    }

    /// Rename a session by id.
    ///
    /// # Errors
    ///
    /// Returns an error when no session has the given id.
    pub fn rename_session(&mut self, session_id: SessionId, name: String) -> Result<()> {
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return Err(bmux_error::err!("Session not found: {session_id}"));
        };
        session.name = Some(name);
        Ok(())
    }

    /// Mutable reference to a session by id.
    pub fn get_session_mut(&mut self, session_id: &SessionId) -> Option<&mut Session> {
        self.sessions.get_mut(session_id)
    }

    /// List every session as a `SessionInfo` record.
    #[must_use]
    pub fn list_sessions(&self) -> Vec<SessionInfo> {
        self.sessions.values().map(Into::into).collect()
    }

    /// Remove a session by id.
    ///
    /// # Errors
    ///
    /// Returns an error if no session has the given id.
    pub fn remove_session(&mut self, session_id: &SessionId) -> Result<()> {
        if self.sessions.remove(session_id).is_some() {
            Ok(())
        } else {
            Err(bmux_error::err!("Session not found: {session_id}"))
        }
    }

    /// Remove `client_id` from every session it is a member of (its
    /// connection ended).
    pub fn remove_client_everywhere(&mut self, client_id: &bmux_session_models::ClientId) {
        for session in self.sessions.values_mut() {
            session.remove_client(client_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SessionManager;
    use bmux_session_models::ClientId;
    use bmux_snapshot_runtime::Saved as _;

    /// A client is one connection: a file brings none back, and a restore
    /// asked for while clients are connected leaves them where they are.
    #[test]
    fn members_are_live_connections_only() {
        let (gone, live) = (ClientId::new(), ClientId::new());
        let mut manager = SessionManager::new();
        let id = manager.create_session(None).unwrap();
        manager.get_session_mut(&id).unwrap().add_client(live);
        let mut file = manager.saved();
        assert!(file[0].clients.is_empty());

        // As an older version saved it.
        file[0].add_client(gone);
        let later = manager.create_session(None).unwrap();
        manager.restore(file.clone());
        assert!(manager.get_session(&later).is_some(), "started since");
        let members = |manager: &SessionManager| manager.get_session(&id).unwrap().clients.clone();
        assert_eq!(members(&manager), [live].into());

        let mut restarted = SessionManager::new();
        restarted.restore(file);
        assert!(members(&restarted).is_empty());
    }

    #[test]
    fn rename_session_updates_display_name() {
        let mut manager = SessionManager::new();
        let session_id = manager
            .create_session(Some("old".to_string()))
            .expect("create should succeed");

        manager
            .rename_session(session_id, "new".to_string())
            .expect("rename should succeed");

        let session = manager
            .get_session(&session_id)
            .expect("renamed session should exist");
        assert_eq!(session.name.as_deref(), Some("new"));
    }
}
