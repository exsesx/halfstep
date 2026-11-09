//! Helpers shared by the integration tests.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use halfstep_core::{EngineEvent, SessionId, SessionSnapshot};

/// Follows engine events the way the app does and returns the conversation's state
/// after `event`: a snapshot replaces it and streamed text is appended to it.
///
/// Session IDs are unique, so tests running at once never share an entry. Streamed
/// text whose snapshot was never followed is skipped.
pub fn follow(event: EngineEvent) -> Option<SessionSnapshot> {
    static LATEST: OnceLock<Mutex<HashMap<SessionId, SessionSnapshot>>> = OnceLock::new();
    let mut latest = LATEST
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    match event {
        EngineEvent::SessionChanged(session) => {
            latest.insert(session.id, session.clone());

            Some(session)
        }
        EngineEvent::ReplyStreamed {
            session,
            run,
            from,
            text,
        } => {
            let snapshot = latest.get_mut(&session)?;

            snapshot
                .append_streamed(run, from, &text)
                .then(|| snapshot.clone())
        }
        EngineEvent::SessionDeleted(_) | EngineEvent::StorageFailed(_) => None,
    }
}
