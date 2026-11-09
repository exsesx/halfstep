use objc2::MainThreadMarker;
use objc2_app_kit::{NSAlert, NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::{NSString, ns_string};

/// Shows a startup failure even when launched from Finder without a terminal.
///
/// Call on the main thread before exiting. The message should explain recovery
/// without including credentials, conversation content, or raw error details.
pub fn show_startup_error(message: &str) {
    let Some(main_thread) = MainThreadMarker::new() else {
        return;
    };
    let application = NSApplication::sharedApplication(main_thread);
    application.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    application.activate();

    let alert = NSAlert::new(main_thread);
    alert.setMessageText(ns_string!("Halfstep could not start"));
    alert.setInformativeText(&NSString::from_str(message));
    alert.addButtonWithTitle(ns_string!("Quit"));
    alert.runModal();
}
