//! Fixtures shared by the desktop tests.

use gpui_kit::{
    AnyWindowHandle, AppContext, Context, Entity, Pixels, Render, Size, TestAppContext, Window,
    base::Root,
};
use halfstep_core::SessionSnapshot;
use serde_json::{Value, json};

use crate::appearance::UiMetrics;

pub(crate) fn init(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(UiMetrics::default());
    });
}

/// Mount the same Kit root as the app, using GPUI's synchronous test window
/// so fixtures can borrow local data and control when pending tasks run.
pub(crate) fn open_window<V: Render>(
    cx: &mut TestAppContext,
    size: Option<Size<Pixels>>,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V,
) -> (AnyWindowHandle, Entity<V>) {
    let size = size.unwrap_or_else(|| {
        cx.read(|cx| cx.primary_display())
            .expect("test display")
            .default_bounds()
            .size
    });

    let mut content = None;
    let window = cx.open_window(size, |window, cx| {
        gpui_kit::base::set_popups_beyond_window(false, cx);
        let view = cx.new(|cx| build(window, cx));
        content = Some(view.clone());

        Root::new(view, window, cx)
    });

    (window.into(), content.expect("test window built its view"))
}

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
