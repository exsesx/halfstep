//! Fixtures shared by the desktop tests.

use halfstep_core::SessionSnapshot;
use serde_json::{Value, json};

/// A saved conversation built from `fields`, with every field left out taking
/// the value of an empty, idle conversation created at time zero.
pub(crate) fn snapshot(fields: Value) -> SessionSnapshot {
    let mut snapshot = json!({
        "id": "00000000-0000-0000-0000-000000000001",
        "title": "Fixture",
        "created_at_ms": 0,
        "updated_at_ms": 0,
        "paused": false,
        "last_error": null,
        "messages": [],
        "pending": [],
        "runs": [],
        "working_state": []
    });

    let (Value::Object(defaults), Value::Object(fields)) = (&mut snapshot, fields) else {
        panic!("a conversation fixture is a JSON object");
    };
    defaults.extend(fields);

    serde_json::from_value(snapshot).expect("valid conversation fixture")
}
