use std::{
    cell::{Cell, RefCell},
    error::Error,
    fmt,
    process::Command,
    ptr::NonNull,
    rc::Rc,
    time::{Duration, Instant},
};

use async_channel::{Receiver, Sender};
use block2::RcBlock;
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class,
    msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, ProtocolObject},
    sel,
};
use objc2_app_kit::{
    NSAccessibility, NSBackingStoreType, NSButton, NSColor, NSDragOperation, NSDraggingContext,
    NSDraggingItem, NSDraggingSession, NSDraggingSource, NSEvent, NSFont, NSFontWeightSemibold,
    NSGlassEffectView, NSGlassEffectViewStyle, NSImage, NSImageScaling, NSImageView,
    NSLineBreakMode, NSPanel, NSPopUpMenuWindowLevel, NSRunningApplication, NSScreen, NSTextField,
    NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState,
    NSVisualEffectView, NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_graphics::{
    CGPreflightScreenCaptureAccess, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGNullWindowID, kCGWindowBounds, kCGWindowLayer, kCGWindowNumber, kCGWindowOwnerPID,
};
use objc2_foundation::{
    NSArray, NSBundle, NSDictionary, NSFileManager, NSNumber, NSObjectProtocol, NSPoint, NSRect,
    NSSize, NSString, NSTimer, NSURL, ns_string,
};

/// Opens Privacy & Security > Screen & System Audio Recording (macOS 13 and later).
const SCREEN_RECORDING_PANE: &str =
    "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_ScreenCapture";
/// Opens Privacy & Security > Speech Recognition.
const SPEECH_RECOGNITION_PANE: &str = "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_SpeechRecognition";
/// The bundle identifier of System Settings, used to find and follow its window.
const SETTINGS_BUNDLE_ID: &str = "com.apple.systempreferences";
/// Repositioning and grant checks run this often while the guide is open.
const TICK: Duration = Duration::from_millis(250);
/// The guide closes itself after this long, so an abandoned card never lingers.
const LIFETIME: Duration = Duration::from_secs(10 * 60);
/// Movement before a press becomes a drag, matching AppKit's click tolerance.
const DRAG_THRESHOLD: f64 = 3.0;
const CARD_SIZE: NSSize = NSSize::new(420.0, 76.0);
const TILE_SIZE: f64 = 48.0;
const PADDING: f64 = 14.0;
const CLOSE_SIZE: f64 = 16.0;
const CORNER_RADIUS: f64 = 18.0;
/// Space between the card and the System Settings window.
const GAP: f64 = 12.0;
/// System Settings' list pane sits right of its sidebar; its center is near this
/// fraction of the window width at common sizes.
const LIST_PANE_CENTER: f64 = 0.64;
// Guide events are rare; a small bound avoids unbounded growth if the UI is busy.
const EVENT_CAPACITY: usize = 4;

/// Something the floating guide observed, delivered on the main thread's channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum GuideEvent {
    /// This process can now use Screen Recording; retry the capture.
    Granted,
    /// The user closed the card, or it expired after ten minutes.
    Closed,
}

/// Failure to open System Settings or show the drag guide.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PermissionGuideError {
    /// AppKit was called away from the main thread.
    NotMainThread,
    /// System Settings could not be opened at the Screen Recording pane.
    SettingsUnavailable,
    /// The process is not running from an `.app` bundle, so there is nothing to drag.
    NotBundled,
    /// `tccutil` could not reset this app's Screen Recording entry.
    ResetFailed {
        /// The exit status, when `tccutil` ran.
        status: Option<i32>,
    },
}

impl fmt::Display for PermissionGuideError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotMainThread => formatter.write_str("permission guide requires the main thread"),
            Self::SettingsUnavailable => formatter.write_str(
                "System Settings could not be opened; open Privacy & Security > Screen & System Audio Recording manually",
            ),
            Self::NotBundled => formatter.write_str(
                "this development build has no app bundle to drag; add the Halfstep binary in System Settings manually",
            ),
            Self::ResetFailed { status: Some(status) } => {
                write!(formatter, "resetting the Screen Recording entry failed (exit {status})")
            }
            Self::ResetFailed { status: None } => {
                formatter.write_str("resetting the Screen Recording entry failed")
            }
        }
    }
}

impl Error for PermissionGuideError {}

/// Whether macOS reports Screen Recording access for this process, without prompting.
///
/// macOS may keep this process's first answer until it relaunches. A `false` here after
/// the user granted access usually means System Settings' Quit & Reopen is needed.
pub(crate) fn screen_recording_allowed() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Opens System Settings at the Screen & System Audio Recording list.
///
/// # Errors
///
/// Returns an error off the main thread or when macOS cannot open the pane.
pub fn open_screen_recording_settings() -> Result<(), PermissionGuideError> {
    open_settings_pane(SCREEN_RECORDING_PANE)
}

/// Opens System Settings at the Speech Recognition list.
///
/// # Errors
///
/// Returns an error off the main thread or when macOS cannot open the pane.
pub fn open_speech_recognition_settings() -> Result<(), PermissionGuideError> {
    open_settings_pane(SPEECH_RECOGNITION_PANE)
}

/// Whether this app's bundle declares why it uses speech recognition. Without
/// it, macOS ends the process when access is requested, so dictation cannot work
/// at all, as in an unbundled development build.
pub fn declares_speech_recognition_use() -> bool {
    NSBundle::mainBundle()
        .objectForInfoDictionaryKey(&NSString::from_str("NSSpeechRecognitionUsageDescription"))
        .is_some()
}

fn open_settings_pane(pane: &str) -> Result<(), PermissionGuideError> {
    MainThreadMarker::new().ok_or(PermissionGuideError::NotMainThread)?;
    let url = NSURL::URLWithString(&NSString::from_str(pane))
        .ok_or(PermissionGuideError::SettingsUnavailable)?;

    if NSWorkspace::sharedWorkspace().openURL(&url) {
        Ok(())
    } else {
        Err(PermissionGuideError::SettingsUnavailable)
    }
}

/// Removes this app's Screen Recording entry so it can be added again.
///
/// Ad-hoc signed rebuilds look like new apps to macOS, leaving an entry that no longer
/// matches. This blocks while `tccutil` runs, so call it off the main thread.
///
/// # Errors
///
/// Returns an error outside an app bundle or when `tccutil` fails.
pub fn reset_screen_recording_grant() -> Result<(), PermissionGuideError> {
    let bundle_id = NSBundle::mainBundle()
        .bundleIdentifier()
        .ok_or(PermissionGuideError::NotBundled)?
        .to_string();
    let status = Command::new("/usr/bin/tccutil")
        .args(["reset", "ScreenCapture", &bundle_id])
        .output()
        .map_err(|_| PermissionGuideError::ResetFailed { status: None })?
        .status;

    if status.success() {
        Ok(())
    } else {
        Err(PermissionGuideError::ResetFailed {
            status: status.code(),
        })
    }
}

/// A floating card beside System Settings with Halfstep's icon to drag into the list.
///
/// Showing it opens the Screen Recording pane. The card follows the System Settings
/// window, stays out of the way while another app is frontmost, and reports a grant or
/// its closing through the returned channel. Dropping the value closes the card. It
/// must be created, used, and dropped on the main thread.
#[derive(Debug)]
#[must_use]
pub struct PermissionGuide {
    panel: Retained<NSPanel>,
    timer: Retained<NSTimer>,
}

impl PermissionGuide {
    /// Opens the Screen Recording pane and shows the drag card.
    ///
    /// # Errors
    ///
    /// Returns an error off the main thread, when System Settings cannot be opened, or
    /// when the process is not an `.app` bundle. The pane is still opened in that last
    /// case, so the user can add the app manually.
    pub fn show() -> Result<(Self, Receiver<GuideEvent>), PermissionGuideError> {
        let main_thread = MainThreadMarker::new().ok_or(PermissionGuideError::NotMainThread)?;
        open_screen_recording_settings()?;
        let bundle_url = app_bundle_url().ok_or(PermissionGuideError::NotBundled)?;
        let dismissed = Rc::new(Cell::new(false));
        let panel = card(&bundle_url, Rc::clone(&dismissed), main_thread);
        let (sender, receiver) = async_channel::bounded(EVENT_CAPACITY);
        let timer = follow_settings(panel.clone(), dismissed, sender);

        Ok((Self { panel, timer }, receiver))
    }
}

impl Drop for PermissionGuide {
    fn drop(&mut self) {
        self.timer.invalidate();
        self.panel.orderOut(None);
    }
}

/// The running app's bundle, or `None` for a bare development binary.
fn app_bundle_url() -> Option<Retained<NSURL>> {
    let url = NSBundle::mainBundle().bundleURL();
    let is_app = url
        .pathExtension()
        .is_some_and(|extension| extension.to_string().eq_ignore_ascii_case("app"));

    is_app.then_some(url)
}

fn card(
    bundle_url: &NSURL,
    dismissed: Rc<Cell<bool>>,
    main_thread: MainThreadMarker,
) -> Retained<NSPanel> {
    let bounds = NSRect::new(NSPoint::ZERO, CARD_SIZE);
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(main_thread),
        bounds,
        NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    panel.setFloatingPanel(true);
    // Above Halfstep's own panel, a pop-up window that can cover System Settings.
    panel.setLevel(NSPopUpMenuWindowLevel + 1);
    panel.setBecomesKeyOnlyIfNeeded(true);
    panel.setHidesOnDeactivate(false);
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(true);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    crate::shell::apply_screen_sharing_preference(&panel);
    // SAFETY: The guide retains the panel and closes it explicitly, so AppKit must not
    // also release it on close.
    unsafe { panel.setReleasedWhenClosed(false) };

    let content = NSView::initWithFrame(NSView::alloc(main_thread), bounds);
    let tile = DragTile::new(bundle_url, dismissed, main_thread);
    tile.setFrame(NSRect::new(
        NSPoint::new(PADDING, (CARD_SIZE.height - TILE_SIZE) / 2.0),
        NSSize::new(TILE_SIZE, TILE_SIZE),
    ));
    content.addSubview(&tile);

    let name = NSFileManager::defaultManager().displayNameAtPath(
        &bundle_url
            .path()
            .unwrap_or_else(|| NSString::from_str("Halfstep")),
    );
    let name = name.to_string();
    let name = name.strip_suffix(".app").unwrap_or(&name);
    let text_x = PADDING * 2.0 + TILE_SIZE;
    let text_width = CARD_SIZE.width - text_x - PADDING - CLOSE_SIZE;
    let title = label(
        &format!("Drag {name} into the list above"),
        // SAFETY: AppKit exports this font weight constant for the process lifetime.
        NSFont::systemFontOfSize_weight(13.0, unsafe { NSFontWeightSemibold }),
        &NSColor::labelColor(),
        main_thread,
    );
    title.setFrame(NSRect::new(
        NSPoint::new(text_x, CARD_SIZE.height / 2.0 + 1.0),
        NSSize::new(text_width, 18.0),
    ));
    let detail = label(
        "Then switch it on. If macOS asks, choose Quit & Reopen.",
        NSFont::systemFontOfSize(11.0),
        &NSColor::secondaryLabelColor(),
        main_thread,
    );
    detail.setFrame(NSRect::new(
        NSPoint::new(text_x, CARD_SIZE.height / 2.0 - 17.0),
        NSSize::new(text_width, 16.0),
    ));
    content.addSubview(&title);
    content.addSubview(&detail);

    if let Some(close) = close_button(&tile, main_thread) {
        close.setFrame(NSRect::new(
            NSPoint::new(
                CARD_SIZE.width - CLOSE_SIZE - PADDING / 2.0,
                CARD_SIZE.height - CLOSE_SIZE - PADDING / 2.0,
            ),
            NSSize::new(CLOSE_SIZE, CLOSE_SIZE),
        ));
        content.addSubview(&close);
    }

    panel.setContentView(Some(&material(content, bounds, main_thread)));

    panel
}

/// Wraps the card in Liquid Glass where available, else a HUD vibrancy view, matching
/// Halfstep's own panel.
fn material(
    content: Retained<NSView>,
    bounds: NSRect,
    main_thread: MainThreadMarker,
) -> Retained<NSView> {
    if AnyClass::get(c"NSGlassEffectView").is_some() {
        let glass = NSGlassEffectView::initWithFrame(NSGlassEffectView::alloc(main_thread), bounds);
        glass.setStyle(NSGlassEffectViewStyle::Regular);
        glass.setCornerRadius(CORNER_RADIUS);
        glass.setContentView(Some(&content));

        return Retained::into_super(glass);
    }

    let vibrancy =
        NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(main_thread), bounds);
    vibrancy.setMaterial(NSVisualEffectMaterial::HUDWindow);
    vibrancy.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    vibrancy.setState(NSVisualEffectState::Active);
    vibrancy.setWantsLayer(true);

    if let Some(layer) = vibrancy.layer() {
        layer.setCornerRadius(CORNER_RADIUS);
        layer.setMasksToBounds(true);
    }

    vibrancy.addSubview(&content);

    Retained::into_super(vibrancy)
}

fn label(
    text: &str,
    font: Retained<NSFont>,
    color: &NSColor,
    main_thread: MainThreadMarker,
) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&NSString::from_str(text), main_thread);
    label.setFont(Some(&font));
    label.setTextColor(Some(color));
    label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

    label
}

fn close_button(tile: &DragTile, main_thread: MainThreadMarker) -> Option<Retained<NSButton>> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str("xmark.circle.fill"),
        Some(&NSString::from_str("Close")),
    )?;
    // SAFETY: The tile implements `closeCard:` with AppKit's sender-to-void signature and
    // lives as long as the panel that owns this button.
    let button = unsafe {
        NSButton::buttonWithImage_target_action(
            image.as_ref(),
            Some(tile),
            Some(sel!(closeCard:)),
            main_thread,
        )
    };
    button.setBordered(false);
    button.setContentTintColor(Some(&NSColor::tertiaryLabelColor()));
    button.setToolTip(Some(&NSString::from_str("Close")));

    Some(button)
}

/// Repositions the card beside System Settings and watches for a grant or close.
fn follow_settings(
    panel: Retained<NSPanel>,
    dismissed: Rc<Cell<bool>>,
    sender: Sender<GuideEvent>,
) -> Retained<NSTimer> {
    let deadline = Instant::now() + LIFETIME;
    let finished = Cell::new(false);
    let anchor = Cell::new(None);
    let last_origin: Cell<Option<(f64, f64)>> = Cell::new(None);
    let tick = RcBlock::new(move |timer: NonNull<NSTimer>| {
        if finished.get() {
            return;
        }

        let event = if screen_recording_allowed() {
            Some(GuideEvent::Granted)
        } else if Instant::now() >= deadline || dismissed.get() {
            Some(GuideEvent::Closed)
        } else {
            None
        };

        if let Some(event) = event {
            finished.set(true);
            panel.orderOut(None);
            let _ = sender.try_send(event);
            // SAFETY: AppKit passes the live timer that is running this block.
            unsafe { timer.as_ref() }.invalidate();

            return;
        }

        if !settings_or_halfstep_frontmost() {
            if last_origin.replace(None).is_some() {
                panel.orderOut(None);
            }

            return;
        }

        match settings_window_frame(&anchor) {
            Some(window) => {
                let origin = card_origin(window, panel_screen_frame(window));
                let next = (origin.x, origin.y);
                if last_origin.get() != Some(next) {
                    panel.setFrameOrigin(origin);
                    panel.orderFrontRegardless();
                    last_origin.set(Some(next));
                }
            }
            None => {
                if last_origin.replace(None).is_some() {
                    panel.orderOut(None);
                }
            }
        }
    });

    // SAFETY: The block only touches main-thread AppKit objects and is scheduled on the
    // main run loop, which runs it on the main thread.
    unsafe {
        NSTimer::scheduledTimerWithTimeInterval_repeats_block(TICK.as_secs_f64(), true, &tick)
    }
}

/// Places the card just below the Settings window, centered under its list pane, or
/// inside the window's bottom edge when there is no room below. Stays on screen.
fn card_origin(window: NSRect, screen: NSRect) -> NSPoint {
    let pane_center = window.origin.x + window.size.width * LIST_PANE_CENTER;
    let below = window.origin.y - GAP - CARD_SIZE.height;
    let y = if below >= screen.origin.y {
        below
    } else {
        window.origin.y + GAP
    };
    let x = (pane_center - CARD_SIZE.width / 2.0)
        .max(screen.origin.x + GAP)
        .min(screen.origin.x + screen.size.width - CARD_SIZE.width - GAP);

    NSPoint::new(x, y)
}

fn settings_or_halfstep_frontmost() -> bool {
    let Some(front) = NSWorkspace::sharedWorkspace().frontmostApplication() else {
        return false;
    };

    front.processIdentifier() == std::process::id() as i32
        || front
            .bundleIdentifier()
            .is_some_and(|id| id.to_string() == SETTINGS_BUNDLE_ID)
}

/// The visible frame of the screen holding most of `window`, or the main screen.
fn panel_screen_frame(window: NSRect) -> NSRect {
    let Some(main_thread) = MainThreadMarker::new() else {
        return window;
    };
    let center = NSPoint::new(
        window.origin.x + window.size.width / 2.0,
        window.origin.y + window.size.height / 2.0,
    );
    let screens = NSScreen::screens(main_thread);
    let containing = screens
        .iter()
        .find(|screen| contains(screen.frame(), center));

    containing
        .or_else(|| NSScreen::mainScreen(main_thread))
        .map_or(window, |screen| screen.visibleFrame())
}

fn contains(rect: NSRect, point: NSPoint) -> bool {
    point.x >= rect.origin.x
        && point.x < rect.origin.x + rect.size.width
        && point.y >= rect.origin.y
        && point.y < rect.origin.y + rect.size.height
}

/// The main System Settings window in AppKit screen coordinates, or `None` while it is
/// absent or another System Settings window is in front of it.
///
/// The card stays with the window it first anchored to, so alerts and other System
/// Settings windows never pull it around. Reads window bounds and numbers
/// only, which needs no Accessibility or Screen Recording access.
fn settings_window_frame(anchor: &Cell<Option<i64>>) -> Option<NSRect> {
    let main_thread = MainThreadMarker::new()?;
    let settings = NSRunningApplication::runningApplicationsWithBundleIdentifier(ns_string!(
        "com.apple.systempreferences"
    ));
    let pid = settings.firstObject()?.processIdentifier();
    let windows = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    )?;
    // SAFETY: CFArray is toll-free bridged to NSArray, and the window list holds only
    // CFDictionary values, which are toll-free bridged to NSDictionary.
    let windows: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*(&*windows as *const _ as *const NSArray<NSDictionary<NSString, AnyObject>>) };
    // SAFETY: These Core Graphics keys are immutable CFStrings for the process lifetime,
    // toll-free bridged to NSString.
    let (owner_key, layer_key, bounds_key, number_key) = unsafe {
        (
            bridged(kCGWindowOwnerPID),
            bridged(kCGWindowLayer),
            bridged(kCGWindowBounds),
            bridged(kCGWindowNumber),
        )
    };
    let primary_height = NSScreen::screens(main_thread)
        .firstObject()
        .map(|screen| screen.frame().size.height)?;

    let candidates: Vec<(i64, NSRect)> = windows
        .iter()
        .filter_map(|window| {
            let owner = number(&window, owner_key)?.intValue();
            let layer = number(&window, layer_key)?.intValue();

            if owner != pid || layer != 0 {
                return None;
            }

            let bounds = window.objectForKey(bounds_key)?;
            let bounds = bounds.downcast_ref::<NSDictionary>()?;
            // SAFETY: Window bounds dictionaries have NSString keys and NSNumber values.
            let bounds: &NSDictionary<NSString, AnyObject> = unsafe {
                &*(bounds as *const NSDictionary as *const NSDictionary<NSString, AnyObject>)
            };
            let value = |key: &NSString| number(bounds, key).map(|number| number.doubleValue());

            let id = number(&window, number_key)?.longLongValue();

            Some((
                id,
                appkit_rect(
                    value(ns_string!("X"))?,
                    value(ns_string!("Y"))?,
                    value(ns_string!("Width"))?,
                    value(ns_string!("Height"))?,
                    primary_height,
                ),
            ))
        })
        .collect();
    let (id, frame) = anchored_window(&candidates, anchor.get())?;
    anchor.set(Some(id));

    // The window list runs front to back. Another Settings window in front, such as the
    // Quit & Reopen alert, means the switch is already on, so the card steps aside.
    let frontmost = candidates.first().is_some_and(|(front, _)| *front == id);

    frontmost.then_some(frame)
}

/// Keeps the anchored window while it exists; otherwise anchors to the largest window,
/// which is the main Settings window rather than a sheet or prompt.
fn anchored_window(candidates: &[(i64, NSRect)], anchor: Option<i64>) -> Option<(i64, NSRect)> {
    let area = |rect: &NSRect| rect.size.width * rect.size.height;

    anchor
        .and_then(|anchor| candidates.iter().find(|(id, _)| *id == anchor))
        .or_else(|| {
            candidates
                .iter()
                .max_by(|(_, left), (_, right)| area(left).total_cmp(&area(right)))
        })
        .copied()
}

/// Converts top-left-origin Core Graphics bounds to bottom-left-origin AppKit coordinates.
fn appkit_rect(x: f64, y: f64, width: f64, height: f64, primary_height: f64) -> NSRect {
    NSRect::new(
        NSPoint::new(x, primary_height - y - height),
        NSSize::new(width, height),
    )
}

/// # Safety
///
/// `key` must be a live CFString, which is toll-free bridged to NSString.
unsafe fn bridged<T>(key: &T) -> &NSString {
    // SAFETY: Guaranteed by the caller.
    unsafe { &*(key as *const T as *const NSString) }
}

fn number(
    dictionary: &NSDictionary<NSString, AnyObject>,
    key: &NSString,
) -> Option<Retained<NSNumber>> {
    dictionary
        .objectForKey(key)
        .and_then(|value| value.downcast::<NSNumber>().ok())
}

#[derive(Debug)]
struct DragTileIvars {
    bundle_url: Retained<NSURL>,
    icon: Retained<NSImage>,
    press: RefCell<Option<Retained<NSEvent>>>,
    /// Set when the user closes the card, so hiding it behind another app is not a close.
    dismissed: Rc<Cell<bool>>,
}

define_class!(
    // SAFETY: NSImageView imposes no additional subclass requirements. The class has
    // no Drop implementation and is only used on the main thread.
    #[unsafe(super(NSImageView, objc2_app_kit::NSControl, objc2_app_kit::NSView, objc2_app_kit::NSResponder, objc2_foundation::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DragTileIvars]
    #[derive(Debug)]
    struct DragTile;

    // SAFETY: NSObjectProtocol adds no safety requirements.
    unsafe impl NSObjectProtocol for DragTile {}

    // SAFETY: AppKit calls this on the main thread with a live dragging session.
    unsafe impl NSDraggingSource for DragTile {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn source_operations(
            &self,
            _session: &NSDraggingSession,
            _context: NSDraggingContext,
        ) -> NSDragOperation {
            NSDragOperation::Copy
        }
    }

    impl DragTile {
        // SAFETY: Returning YES lets the first click in the inactive panel start a drag.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        // SAFETY: AppKit passes the live mouse-down event for this view.
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.ivars().press.replace(Some(event.retain()));
        }

        // SAFETY: AppKit passes the live drag event for this view.
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let Some(press) = self.ivars().press.borrow().clone() else {
                return;
            };
            let start = press.locationInWindow();
            let now = event.locationInWindow();

            if (now.x - start.x).hypot(now.y - start.y) < DRAG_THRESHOLD {
                return;
            }

            self.ivars().press.replace(None);
            self.begin_drag(&press);
        }

        // SAFETY: AppKit passes the live mouse-up event for this view.
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            self.ivars().press.replace(None);
        }

        // SAFETY: The close button's action has AppKit's sender-to-void signature.
        #[unsafe(method(closeCard:))]
        fn close_card(&self, _sender: Option<&AnyObject>) {
            self.ivars().dismissed.set(true);

            if let Some(window) = self.window() {
                window.orderOut(None);
            }
        }
    }
);

impl DragTile {
    fn new(
        bundle_url: &NSURL,
        dismissed: Rc<Cell<bool>>,
        main_thread: MainThreadMarker,
    ) -> Retained<Self> {
        let path = bundle_url.path().unwrap_or_else(|| NSString::from_str(""));
        let icon = NSWorkspace::sharedWorkspace().iconForFile(&path);
        let tile = Self::alloc(main_thread).set_ivars(DragTileIvars {
            bundle_url: bundle_url.retain(),
            icon: icon.clone(),
            press: RefCell::new(None),
            dismissed,
        });
        // SAFETY: NSImageView's init accepts this allocated subclass with ivars set.
        let tile: Retained<Self> = unsafe { msg_send![super(tile), init] };
        tile.setImage(Some(&icon));
        tile.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        tile.setToolTip(Some(&NSString::from_str(
            "Drag into the Screen & System Audio Recording list",
        )));
        tile.setAccessibilityLabel(Some(&NSString::from_str(
            "Halfstep app icon. Drag it into the Screen & System Audio Recording list.",
        )));

        tile
    }

    fn begin_drag(&self, press: &NSEvent) {
        let ivars = self.ivars();
        let writer = ProtocolObject::from_ref(&*ivars.bundle_url);
        let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer);
        // SAFETY: The icon is a live image and the frame is this view's bounds.
        unsafe { item.setDraggingFrame_contents(self.bounds(), Some(&ivars.icon)) };
        let items = NSArray::from_retained_slice(&[item]);
        let session = self.beginDraggingSessionWithItems_event_source(
            &items,
            press,
            ProtocolObject::from_ref(self),
        );
        session.setAnimatesToStartingPositionsOnCancelOrFail(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_graphics_bounds_flip_to_appkit_coordinates() {
        let rect = appkit_rect(100.0, 50.0, 800.0, 600.0, 1117.0);

        assert_eq!(rect.origin, NSPoint::new(100.0, 467.0));
        assert_eq!(rect.size, NSSize::new(800.0, 600.0));
    }

    #[test]
    fn card_sits_under_the_list_pane_or_inside_the_window_when_no_room() {
        let screen = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1512.0, 945.0));
        let raised = NSRect::new(NSPoint::new(300.0, 300.0), NSSize::new(800.0, 600.0));
        let low = NSRect::new(NSPoint::new(300.0, 20.0), NSSize::new(800.0, 600.0));
        let at_edge = NSRect::new(NSPoint::new(1100.0, 300.0), NSSize::new(400.0, 600.0));
        let centered_x = 300.0 + 800.0 * LIST_PANE_CENTER - CARD_SIZE.width / 2.0;

        assert_eq!(
            card_origin(raised, screen),
            NSPoint::new(centered_x, 300.0 - GAP - CARD_SIZE.height)
        );
        assert_eq!(
            card_origin(low, screen),
            NSPoint::new(centered_x, 20.0 + GAP)
        );
        assert_eq!(
            card_origin(at_edge, screen).x,
            1512.0 - CARD_SIZE.width - GAP,
            "the card never runs off the screen"
        );
    }

    #[test]
    fn the_card_stays_with_the_main_window_when_a_prompt_appears() {
        let main = NSRect::new(NSPoint::new(300.0, 300.0), NSSize::new(800.0, 600.0));
        let prompt = NSRect::new(NSPoint::new(500.0, 500.0), NSSize::new(260.0, 180.0));

        assert_eq!(
            anchored_window(&[(7, prompt), (3, main)], None),
            Some((3, main))
        );
        assert_eq!(
            anchored_window(&[(9, prompt), (3, main)], Some(3)),
            Some((3, main)),
            "a new frontmost prompt does not take over"
        );
        assert_eq!(
            anchored_window(&[(9, prompt)], Some(3)),
            Some((9, prompt)),
            "the card re-anchors only when its window is gone"
        );
        assert_eq!(anchored_window(&[], Some(3)), None);
    }
}
