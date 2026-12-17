use std::{
    cell::Cell,
    error::Error,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use async_channel::{Receiver, Sender};
use block2::RcBlock;
use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, HotKeyParseError, Modifiers},
};
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject, Sel},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSImage, NSMenu, NSMenuDelegate, NSMenuItem, NSSquareStatusItemLength,
    NSStatusBar, NSStatusItem, NSView, NSWindow, NSWindowButton, NSWindowSharingType,
    NSWindowStyleMask, NSWindowTitleVisibility, NSWorkspace,
    NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification,
};
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleEventManager, NSData, NSDistributedNotificationCenter,
    NSNotification, NSNotificationSuspensionBehavior, NSObject, NSObjectProtocol, NSPoint, NSRect,
    NSSize, NSString, ns_string,
};
use raw_window_handle::{HandleError, HasWindowHandle, RawWindowHandle};

/// Menu actions are infrequent; this bounds queued clicks while the UI is busy.
const MENU_ACTION_CAPACITY: usize = 16;
const CORE_EVENT_CLASS: u32 = u32::from_be_bytes(*b"aevt");
const REOPEN_APPLICATION_EVENT: u32 = u32::from_be_bytes(*b"rapp");
/// Menu bar artwork is rendered at 2x but displayed at the standard 18-point size.
const MENU_ICON_POINTS: f64 = 18.0;
const MENU_ICON_PIXELS: u16 = 36;
/// The same vector mark the panel header uses; the menu icon is derived from it.
const MARK_SVG: &[u8] = include_bytes!("../../../assets/brand/halfstep-mark-mono.svg");
/// A presentation change's fade: long enough to read as one surface, short enough
/// that opening never waits on it.
const PANEL_FADE_SECONDS: f64 = 0.18;

/// Whether Halfstep's windows ask other processes not to capture them. Windows
/// created later, such as the permission guide card, read it when they open.
static HIDDEN_FROM_SCREEN_SHARING: AtomicBool = AtomicBool::new(true);

/// The two visible forms of the same conversation panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PanelPresentation {
    /// Display the complete conversation and composer.
    #[default]
    Expanded,
    /// Keep a compact draggable overlay available on screen.
    Collapsed,
}

/// A native panel frame size measured in macOS screen points.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PanelSize {
    /// The panel's horizontal extent.
    pub width: f64,
    /// The panel's vertical extent.
    pub height: f64,
}

impl PanelSize {
    /// The smallest compact overlay frame size before accessibility scaling.
    pub const COLLAPSED: Self = Self {
        width: 68.0,
        height: 40.0,
    };
    /// The smallest expanded panel that fits the conversation and settings controls.
    pub const EXPANDED_MINIMUM: Self = Self {
        width: 440.0,
        height: 460.0,
    };
}

/// Whether the main window is currently shown or hidden by the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowVisibility {
    /// The application's windows have not been hidden by macOS.
    Visible,
    /// macOS has hidden the application's windows.
    Hidden,
}

/// An explicit user action selected from Halfstep's native menu bar item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuBarAction {
    /// Open the expanded conversation, restoring the application if macOS hid it.
    Show,
    /// Collapse the conversation into its compact overlay.
    Hide,
    /// Toggle the panel after the registered global shortcut is pressed.
    ToggleWindow,
    /// Capture the screen and ask about it after the ask-about-screen shortcut is pressed.
    AskAboutScreen,
    /// Refresh rendering after macOS accessibility display preferences change.
    AccessibilityChanged,
    /// Open the application's settings view.
    Settings,
    /// Terminate the application through its normal lifecycle.
    Quit,
}

/// A failure to configure the application's own native macOS shell.
#[derive(Debug)]
#[non_exhaustive]
pub enum NativeShellError {
    /// AppKit controls can only be changed on the main thread.
    NotMainThread,
    /// The UI framework could not provide a currently valid window handle.
    WindowHandleUnavailable(HandleError),
    /// The provided handle is not an AppKit view.
    UnsupportedWindowHandle,
    /// The AppKit view is not currently attached to a window.
    WindowUnavailable,
    /// Opacity must be finite and between zero and one, inclusive.
    InvalidOpacity,
    /// Panel dimensions must be finite and positive.
    InvalidPanelSize,
    /// The native content host is unavailable for material installation.
    MaterialUnavailable,
    /// AppKit did not provide the requested named appearance.
    AppearanceUnavailable,
    /// macOS did not provide a button for the status item.
    MenuButtonUnavailable,
    /// The configured shortcut is not a valid modifier-and-key expression.
    InvalidShortcut(HotKeyParseError),
    /// Media transport keys require an event tap and are not supported here.
    UnsupportedMediaShortcut,
    /// Ordinary keys need Command, Control, or Option to avoid intercepting typing.
    ShortcutRequiresModifier,
    /// macOS could not register or remove a global keyboard shortcut.
    ShortcutRegistration(global_hotkey::Error),
    /// The shortcut is already assigned to Halfstep's other global action.
    ShortcutAlreadyAssigned,
}

impl fmt::Display for NativeShellError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotMainThread => formatter.write_str("native shell requires the main thread"),
            Self::WindowHandleUnavailable(error) => {
                write!(formatter, "window handle is unavailable: {error}")
            }
            Self::UnsupportedWindowHandle => formatter.write_str("window is not an AppKit window"),
            Self::WindowUnavailable => formatter.write_str("native view has no window"),
            Self::InvalidOpacity => formatter.write_str("opacity must be between 0 and 1"),
            Self::InvalidPanelSize => {
                formatter.write_str("panel dimensions must be finite and positive")
            }
            Self::MaterialUnavailable => {
                formatter.write_str("native panel material is unavailable")
            }
            Self::AppearanceUnavailable => {
                formatter.write_str("native panel appearance is unavailable")
            }
            Self::MenuButtonUnavailable => {
                formatter.write_str("macOS could not create the menu bar button")
            }
            Self::InvalidShortcut(error) => write!(formatter, "invalid shortcut: {error}"),
            Self::UnsupportedMediaShortcut => {
                formatter.write_str("choose a keyboard shortcut instead of a media playback key")
            }
            Self::ShortcutRequiresModifier => formatter.write_str(
                "include Command, Control, or Option in the shortcut; function keys may be used alone",
            ),
            Self::ShortcutRegistration(error) => write!(
                formatter,
                "could not change the global shortcut: {error}; try a combination not used by another app"
            ),
            Self::ShortcutAlreadyAssigned => formatter
                .write_str("this shortcut is already used by Halfstep's other global shortcut"),
        }
    }
}

impl Error for NativeShellError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::WindowHandleUnavailable(error) => Some(error),
            Self::InvalidShortcut(error) => Some(error),
            Self::ShortcutRegistration(error) => Some(error),
            _ => None,
        }
    }
}

/// Applies a hidden title and custom content area to an existing native panel.
///
/// Call on the main thread after the UI framework creates its resizable,
/// nonactivating panel. Existing style flags, window level, and collection behavior
/// remain intact. The framework supplies the draggable header and hide action.
/// The panel remains visible when another application becomes active.
/// It is hidden from screen sharing until [`set_hidden_from_screen_sharing`] says otherwise.
///
/// # Errors
///
/// Returns an error for an invalid opacity, a non-main-thread call, or an unavailable
/// AppKit window handle. Opacity accepts finite values from zero through one.
pub fn configure_panel(
    handle: &impl HasWindowHandle,
    opacity: f64,
) -> Result<(), NativeShellError> {
    validate_opacity(opacity)?;
    let window = native_window(handle)?;
    let style = window.styleMask() | NSWindowStyleMask::FullSizeContentView;
    window.setStyleMask(style);
    window.setTitle(ns_string!("Halfstep"));
    window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
    window.setTitlebarAppearsTransparent(true);
    window.setHidesOnDeactivate(false);
    window.setAlphaValue(opacity);

    hide_window_buttons(&window);
    apply_screen_sharing_preference(&window);

    Ok(())
}

/// Shows or hides the panel, and later Halfstep windows, in screen shares,
/// recordings and screenshots taken by other processes.
///
/// Hidden uses `NSWindowSharingNone`, which is best effort only: Apple calls the
/// constant legacy and says not to rely on it, and ScreenCaptureKit capture may
/// still show the window. Hidden also blanks the window for our own
/// `CGWindowListCreateImage` diagnostics. The choice applies immediately.
///
/// # Errors
///
/// Returns an error for a non-main-thread call or an unavailable AppKit window handle.
pub fn set_hidden_from_screen_sharing(
    handle: &impl HasWindowHandle,
    hidden: bool,
) -> Result<(), NativeShellError> {
    let window = native_window(handle)?;
    HIDDEN_FROM_SCREEN_SHARING.store(hidden, Ordering::Relaxed);
    apply_screen_sharing_preference(&window);

    Ok(())
}

/// Sets the expanded panel's minimum to [`PanelSize::EXPANDED_MINIMUM`] times
/// `scale`, so larger text still fits, and grows the panel when it is smaller.
/// Does nothing while the panel is collapsed, whose size is fixed.
///
/// # Errors
///
/// Returns an error for a scale that is not finite and positive, off the main
/// thread, or when the native window is unavailable.
pub fn set_expanded_panel_scale(
    handle: &impl HasWindowHandle,
    scale: f64,
) -> Result<(), NativeShellError> {
    if !scale.is_finite() || scale <= 0.0 {
        return Err(NativeShellError::InvalidPanelSize);
    }

    let window = native_window(handle)?;
    if !window.styleMask().contains(NSWindowStyleMask::Resizable) {
        return Ok(());
    }

    let minimum = NSSize::new(
        PanelSize::EXPANDED_MINIMUM.width * scale.max(1.0),
        PanelSize::EXPANDED_MINIMUM.height * scale.max(1.0),
    );
    window.setContentMinSize(minimum);

    let content = window.contentRectForFrameRect(window.frame()).size;
    if content.width < minimum.width || content.height < minimum.height {
        window.setContentSize(NSSize::new(
            content.width.max(minimum.width),
            content.height.max(minimum.height),
        ));
    }

    Ok(())
}

/// The level GPUI gives a pop-up window, `NSPopUpMenuWindowLevel`.
const POP_UP_WINDOW_LEVEL: isize = 101;
/// `NSNormalWindowLevel`, where open and save panels appear.
const NORMAL_WINDOW_LEVEL: isize = 0;

/// Lowers the panel to the normal window level while a system open or save panel
/// is showing, since those open beneath a pop-up window; `false` raises it back.
///
/// # Errors
///
/// Returns an error off the main thread or when the native window is unavailable.
pub fn set_panel_lowered_for_system_panel(
    handle: &impl HasWindowHandle,
    lowered: bool,
) -> Result<(), NativeShellError> {
    let window = native_window(handle)?;
    window.setLevel(if lowered {
        NORMAL_WINDOW_LEVEL
    } else {
        POP_UP_WINDOW_LEVEL
    });

    Ok(())
}

/// Applies the current screen-sharing choice to one of Halfstep's windows.
pub(super) fn apply_screen_sharing_preference(window: &NSWindow) {
    let sharing = if HIDDEN_FROM_SCREEN_SHARING.load(Ordering::Relaxed) {
        NSWindowSharingType::None
    } else {
        NSWindowSharingType::ReadOnly
    };

    window.setSharingType(sharing);
}

/// Changes between the compact overlay and expanded panel while keeping its top center,
/// moved as needed to stay on the visible screen.
///
/// Collapsed panels use the supplied size, with [`PanelSize::COLLAPSED`] as their
/// minimum, and cannot be resized manually. Expanding
/// restores resizing and the supplied saved size, subject to
/// [`PanelSize::EXPANDED_MINIMUM`]. Moving the compact overlay therefore also moves
/// the next expanded panel. No conversation or editor state is changed, and the
/// renderer stays the first responder, so typing keeps working across the change.
///
/// GPUI callers must call `Window::bounds_changed` afterward using their existing
/// window context. Its native resize callback cannot reacquire the application
/// while this function is invoked from a GPUI update, leaving its viewport stale.
///
/// # Errors
///
/// Returns an error for invalid dimensions, a non-main-thread call, or an unavailable
/// AppKit window handle.
pub fn set_panel_presentation(
    handle: &impl HasWindowHandle,
    presentation: PanelPresentation,
    size: PanelSize,
) -> Result<(), NativeShellError> {
    let size = clamped_panel_size(presentation, size)?;
    let renderer = native_view(handle)?;
    let window = renderer
        .window()
        .ok_or(NativeShellError::WindowUnavailable)?;
    let previous = window.frame();
    let current_style = window.styleMask();
    let mut style = current_style;
    // The overlay is borderless: a titled window's frame draws a thin border along
    // its own corner radius, which cannot match the capsule. GPUI switches a titled
    // window to borderless and back the same way for simple fullscreen.
    let minimum = match presentation {
        PanelPresentation::Collapsed => {
            style.remove(NSWindowStyleMask::Resizable | NSWindowStyleMask::Titled);

            size
        }
        PanelPresentation::Expanded => {
            style.insert(NSWindowStyleMask::Resizable | NSWindowStyleMask::Titled);

            PanelSize::EXPANDED_MINIMUM
        }
    };
    window.setContentMinSize(NSSize::new(minimum.width, minimum.height));
    if style != current_style {
        window.setStyleMask(style);
        // Adding or removing Titled swaps the window's frame view, and AppKit then makes
        // the window itself first responder. Key equivalents still walk the view tree, so
        // bindings such as Enter work, but plain keyDown stops at the window and typed
        // characters are lost. GPUI restores its view the same way after its own style
        // change for simple fullscreen.
        window.makeFirstResponder(Some(&renderer));
        hide_window_buttons(&window);
    }

    let visible = window.screen().map(|screen| screen.visibleFrame());
    let frame = presentation_frame(previous, size, visible);
    window.setFrame_display(frame, false);
    // The style change keeps the content view, so an installed material survives it.
    crate::material::set_material_presentation(&window, presentation);
    // A transparent window's shadow follows its drawn content; recompute it for the
    // new shape instead of keeping the previous outline.
    window.invalidateShadow();

    Ok(())
}

/// Places a presentation change around the previous frame's top center, so the
/// panel opens centered on the overlay and collapses to the overlay at its top
/// center, and an undragged round trip lands where it started. The result is
/// kept inside the display's visible frame (below the menu bar, beside the
/// Dock); a frame larger than the display keeps its top-left corner visible.
fn presentation_frame(previous: NSRect, size: PanelSize, visible: Option<NSRect>) -> NSRect {
    let top = previous.origin.y + previous.size.height;
    let center_x = previous.origin.x + previous.size.width / 2.0;
    let mut origin = NSPoint::new(center_x - size.width / 2.0, top - size.height);

    if let Some(visible) = visible {
        let right = visible.origin.x + visible.size.width;
        let visible_top = visible.origin.y + visible.size.height;
        origin.x = origin.x.min(right - size.width).max(visible.origin.x);
        origin.y = origin
            .y
            .max(visible.origin.y)
            .min(visible_top - size.height);
    }

    NSRect::new(origin, NSSize::new(size.width, size.height))
}

fn clamped_panel_size(
    presentation: PanelPresentation,
    size: PanelSize,
) -> Result<PanelSize, NativeShellError> {
    if !size.width.is_finite()
        || !size.height.is_finite()
        || size.width <= 0.0
        || size.height <= 0.0
    {
        return Err(NativeShellError::InvalidPanelSize);
    }

    let minimum = match presentation {
        PanelPresentation::Collapsed => PanelSize::COLLAPSED,
        PanelPresentation::Expanded => PanelSize::EXPANDED_MINIMUM,
    };

    Ok(PanelSize {
        width: size.width.max(minimum.width),
        height: size.height.max(minimum.height),
    })
}

fn hide_window_buttons(window: &NSWindow) {
    for kind in [
        NSWindowButton::CloseButton,
        NSWindowButton::MiniaturizeButton,
        NSWindowButton::ZoomButton,
    ] {
        if let Some(button) = window.standardWindowButton(kind) {
            button.setHidden(true);
        }
    }
}

/// Changes panel opacity without modifying its style, size, position, or focus.
///
/// This applies alpha to the entire window, including text and controls. It does
/// not affect whether another application can record the window.
///
/// # Errors
///
/// Returns an error for an invalid opacity, a non-main-thread call, or an unavailable
/// AppKit window handle. Opacity accepts finite values from zero through one.
pub fn set_panel_opacity(
    handle: &impl HasWindowHandle,
    opacity: f64,
) -> Result<(), NativeShellError> {
    validate_opacity(opacity)?;
    let window = native_window(handle)?;
    if (window.alphaValue() - opacity).abs() > f64::EPSILON {
        window.setAlphaValue(opacity);
    }

    Ok(())
}

/// Fades the whole panel, native material included, from transparent to
/// `opacity` with an ease-out. Used right after a presentation change so
/// the new form appears instead of popping in.
pub fn fade_in_panel(handle: &impl HasWindowHandle, opacity: f64) -> Result<(), NativeShellError> {
    validate_opacity(opacity)?;

    let window = native_window(handle)?;
    window.setAlphaValue(0.0);
    let context = objc2::class!(NSAnimationContext);
    let timing = objc2::class!(CAMediaTimingFunction);
    // SAFETY: These are NSAnimationContext's documented class and instance
    // methods with their declared argument and return types; the grouping is
    // opened and closed on the main thread that owns this window, and the
    // animator proxy is the window's own and retained by AppKit while in use.
    unsafe {
        let _: () = msg_send![context, beginGrouping];
        let current: *mut AnyObject = msg_send![context, currentContext];
        let _: () = msg_send![current, setDuration: PANEL_FADE_SECONDS];
        // `kCAMediaTimingFunctionEaseOut`'s value.
        let curve: *mut AnyObject = msg_send![timing, functionWithName: ns_string!("easeOut")];
        let _: () = msg_send![current, setTimingFunction: curve];
        let animator: *mut AnyObject = msg_send![&*window, animator];
        let _: () = msg_send![animator, setAlphaValue: opacity];
        let _: () = msg_send![context, endGrouping];
    }

    Ok(())
}

fn validate_opacity(opacity: f64) -> Result<(), NativeShellError> {
    if !opacity.is_finite() || !(0.0..=1.0).contains(&opacity) {
        return Err(NativeShellError::InvalidOpacity);
    }

    Ok(())
}

pub(super) fn native_window(
    handle: &impl HasWindowHandle,
) -> Result<Retained<NSWindow>, NativeShellError> {
    native_view(handle)?
        .window()
        .ok_or(NativeShellError::WindowUnavailable)
}

pub(super) fn native_view(
    handle: &impl HasWindowHandle,
) -> Result<Retained<NSView>, NativeShellError> {
    let _main_thread = MainThreadMarker::new().ok_or(NativeShellError::NotMainThread)?;
    let borrowed = handle
        .window_handle()
        .map_err(NativeShellError::WindowHandleUnavailable)?;
    let RawWindowHandle::AppKit(appkit) = borrowed.as_raw() else {
        return Err(NativeShellError::UnsupportedWindowHandle);
    };

    // SAFETY: The borrowed WindowHandle guarantees its non-null pointer is a live
    // NSView for this borrow. MainThreadMarker above checked AppKit's thread rule.
    // Retaining it lets the material adapter reparent the view without a lifetime gap.
    unsafe { Retained::retain(appkit.ns_view.cast::<NSView>().as_ptr()) }
        .ok_or(NativeShellError::WindowUnavailable)
}

#[derive(Debug)]
struct MenuTargetIvars {
    sender: Sender<MenuBarAction>,
    presentation: Cell<PanelPresentation>,
}

define_class!(
    // SAFETY: NSObject imposes no additional subclass requirements. This class
    // has no Drop implementation and all AppKit access remains main-thread-only.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = MenuTargetIvars]
    #[derive(Debug)]
    struct HalfstepMenuTarget;

    // SAFETY: NSObjectProtocol adds no safety requirements.
    unsafe impl NSObjectProtocol for HalfstepMenuTarget {}

    // SAFETY: NSMenuDelegate requires a main-thread-only NSObject, as declared
    // above. AppKit owns the menu throughout each delegate callback.
    unsafe impl NSMenuDelegate for HalfstepMenuTarget {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            if let Some(item) = menu.itemAtIndex(0) {
                item.setTitle(presentation_title(
                    self.ivars().presentation.get(),
                    application_visibility(self.mtm()),
                ));
            }
        }
    }

    impl HalfstepMenuTarget {
        // SAFETY: The action selector accepts the nullable sender object supplied
        // by AppKit and returns void. No Rust borrow escapes the callback.
        #[unsafe(method(toggleWindow:))]
        fn toggle_window(&self, _sender: Option<&AnyObject>) {
            let action = presentation_action(
                self.ivars().presentation.get(),
                application_visibility(self.mtm()),
            );
            let _ = self.ivars().sender.try_send(action);
        }

        // SAFETY: This action has AppKit's sender-to-void method signature.
        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            let _ = self.ivars().sender.try_send(MenuBarAction::Settings);
        }

        // SAFETY: This action has AppKit's sender-to-void method signature.
        #[unsafe(method(quitHalfstep:))]
        fn quit_halfstep(&self, _sender: Option<&AnyObject>) {
            let _ = self.ivars().sender.try_send(MenuBarAction::Quit);
        }

        // SAFETY: Foundation delivers distributed notifications on the main
        // thread on supported macOS versions. The notification argument is live
        // for this callback; its contents are unused.
        #[unsafe(method(openExistingInstance:))]
        fn open_existing_instance(&self, _notification: &NSNotification) {
            let _ = self.ivars().sender.try_send(MenuBarAction::Show);
        }

        // SAFETY: Apple event handlers receive the event and reply descriptors
        // on the main thread; neither descriptor escapes this callback.
        #[unsafe(method(reopenApplication:withReplyEvent:))]
        fn reopen_application(&self, _event: &NSAppleEventDescriptor, _reply: &NSAppleEventDescriptor) {
            let _ = self.ivars().sender.try_send(MenuBarAction::Show);
        }
    }
);

impl HalfstepMenuTarget {
    fn new(sender: Sender<MenuBarAction>, main_thread: MainThreadMarker) -> Retained<Self> {
        let target = Self::alloc(main_thread).set_ivars(MenuTargetIvars {
            sender,
            presentation: Cell::new(PanelPresentation::Expanded),
        });

        // SAFETY: NSObject's init accepts this allocated NSObject subclass and
        // returns an initialized instance. The ivars were installed above.
        unsafe { msg_send![super(target), init] }
    }
}

/// Owns the native menu bar item and its action target for the application's lifetime.
///
/// Create and retain this value on the main thread. Halfstep runs as an accessory
/// app without a Dock icon or application menu, so this item is its main entry point
/// unless [`Self::set_status_item_visible`] hides it. The value also owns the global
/// shortcuts and the relaunch and reopen handlers, so keep it alive while the item is
/// hidden. Actions are delivered through a bounded async channel without timers or
/// polling. Dropping the value removes the status item. This type cannot move across
/// threads.
#[derive(Debug)]
#[must_use]
pub struct MenuBar {
    status_item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    visibility_item: Retained<NSMenuItem>,
    target: Retained<HalfstepMenuTarget>,
    main_thread: MainThreadMarker,
    shortcuts: Option<GlobalShortcuts>,
    accessibility_observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl MenuBar {
    /// Creates a status item whose menu opens on any click, as for other menu bar extras.
    ///
    /// The initial title assumes the panel is expanded. Update it with
    /// [`Self::set_presentation`] whenever the panel expands or collapses.
    ///
    /// # Errors
    ///
    /// Returns an error outside the main thread or if AppKit cannot create a button.
    pub fn new() -> Result<(Self, Receiver<MenuBarAction>), NativeShellError> {
        let main_thread = MainThreadMarker::new().ok_or(NativeShellError::NotMainThread)?;
        let (sender, receiver) = async_channel::bounded(MENU_ACTION_CAPACITY);
        let menu = NSMenu::new(main_thread);
        let target = HalfstepMenuTarget::new(sender, main_thread);
        menu.setAutoenablesItems(false);
        menu.setDelegate(Some(ProtocolObject::from_ref(&*target)));

        let visibility_item = menu_item(
            "Collapse Halfstep",
            sel!(toggleWindow:),
            &target,
            main_thread,
        );
        menu.addItem(&visibility_item);
        menu.addItem(&menu_item(
            "Settings…",
            sel!(openSettings:),
            &target,
            main_thread,
        ));
        menu.addItem(&NSMenuItem::separatorItem(main_thread));
        menu.addItem(&menu_item(
            "Quit Halfstep",
            sel!(quitHalfstep:),
            &target,
            main_thread,
        ));

        let status_bar = NSStatusBar::systemStatusBar();
        let status_item = status_bar.statusItemWithLength(NSSquareStatusItemLength);
        let Some(button) = status_item.button(main_thread) else {
            status_bar.removeStatusItem(&status_item);

            return Err(NativeShellError::MenuButtonUnavailable);
        };

        let icon = menu_icon_png()
            .map(|png| NSData::with_bytes(&png))
            .and_then(|data| NSImage::initWithData(NSImage::alloc(), &data));

        if let Some(icon) = icon {
            icon.setSize(NSSize::new(MENU_ICON_POINTS, MENU_ICON_POINTS));
            icon.setTemplate(true);
            icon.setAccessibilityDescription(Some(ns_string!("Halfstep")));
            button.setImage(Some(&icon));
        } else {
            button.setTitle(ns_string!("H"));
        }

        button.setToolTip(Some(ns_string!("Halfstep")));
        // An attached menu opens on left click, right click, Control-click and
        // accessibility activation, and AppKit highlights the button while it is shown.
        status_item.setMenu(Some(&menu));

        let sender = target.ivars().sender.clone();
        let notification = RcBlock::new(move |_: std::ptr::NonNull<NSNotification>| {
            let _ = sender.try_send(MenuBarAction::AccessibilityChanged);
        });
        // SAFETY: This process-lifetime notification name is supplied by AppKit.
        // The block captures only a Send + Sync channel sender; no AppKit object
        // crosses threads. MenuBar retains and unregisters the returned observer.
        let accessibility_observer = unsafe {
            NSWorkspace::sharedWorkspace()
                .notificationCenter()
                .addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification),
                    None,
                    None,
                    &notification,
                )
        };

        // SAFETY: The retained target implements this notification-to-void
        // selector. Distributed notifications are delivered on the main thread,
        // and Drop unregisters the observer before releasing the target.
        unsafe {
            NSDistributedNotificationCenter::defaultCenter()
                .addObserver_selector_name_object_suspensionBehavior(
                    &target,
                    sel!(openExistingInstance:),
                    Some(crate::instance::open_notification_name()),
                    None,
                    NSNotificationSuspensionBehavior::DeliverImmediately,
                );
        }

        // GPUI's delegate ignores reopen when the collapsed panel is visible.
        // SAFETY: The public Apple event API takes a retained target, its two-
        // descriptor selector, and UInt32 event codes. Drop removes this handler.
        unsafe {
            let _: () = msg_send![
                &*NSAppleEventManager::sharedAppleEventManager(),
                setEventHandler: &*target,
                andSelector: sel!(reopenApplication:withReplyEvent:),
                forEventClass: CORE_EVENT_CLASS,
                andEventID: REOPEN_APPLICATION_EVENT,
            ];
        }

        Ok((
            Self {
                status_item,
                menu,
                visibility_item,
                target,
                main_thread,
                shortcuts: None,
                accessibility_observer,
            },
            receiver,
        ))
    }

    /// Keeps native menu actions aligned with the expanded or compact panel.
    ///
    /// The menu also refreshes from AppKit when opened, including after Hide Others
    /// in another application. Actions always consult native visibility.
    pub fn set_presentation(&self, presentation: PanelPresentation) {
        self.target.ivars().presentation.set(presentation);
        self.visibility_item
            .setTitle(presentation_title(presentation, self.window_visibility()));
    }

    /// Shows or hides the status item without removing it.
    ///
    /// AppKit can restore an item's visibility from user defaults at launch, so call
    /// this with the saved setting after [`Self::new`] instead of relying on the
    /// restored state.
    pub fn set_status_item_visible(&self, visible: bool) {
        self.status_item.setVisible(visible);
    }

    /// Reads the application's native hidden state, including changes made by macOS.
    #[must_use]
    pub fn window_visibility(&self) -> WindowVisibility {
        application_visibility(self.main_thread)
    }

    /// Registers an optional user-selected global toggle shortcut.
    ///
    /// Modifiers come before the final key. `None` clears the shortcut. The default
    /// registers nothing. Invalid or conflicting replacements preserve the previous
    /// binding. Regular keys use Carbon hotkey registration, without event taps or
    /// Accessibility access; media playback keys are rejected. Retain one `MenuBar`
    /// for the application lifetime because the hotkey event callback is process-wide.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid syntax, media playback keys, or failed native
    /// registration. The caller should display the error and retain its saved setting.
    pub fn set_toggle_shortcut(&mut self, shortcut: Option<&str>) -> Result<(), NativeShellError> {
        self.set_shortcut(ShortcutSlot::Toggle, shortcut)
    }

    /// Registers an optional global shortcut that delivers [`MenuBarAction::AskAboutScreen`].
    ///
    /// Follows the same syntax and rules as [`Self::set_toggle_shortcut`], and refuses
    /// the combination already used by the toggle shortcut.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid syntax, media playback keys, a combination already
    /// assigned to the toggle, or failed native registration.
    pub fn set_ask_about_screen_shortcut(
        &mut self,
        shortcut: Option<&str>,
    ) -> Result<(), NativeShellError> {
        self.set_shortcut(ShortcutSlot::AskAboutScreen, shortcut)
    }

    fn set_shortcut(
        &mut self,
        slot: ShortcutSlot,
        shortcut: Option<&str>,
    ) -> Result<(), NativeShellError> {
        let next = shortcut.map(parse_shortcut).transpose()?;

        if self.shortcuts.is_none() && next.is_none() {
            return Ok(());
        }

        if self.shortcuts.is_none() {
            let sender = self.target.ivars().sender.clone();
            self.shortcuts = Some(GlobalShortcuts::new(sender)?);
        }

        if let Some(shortcuts) = self.shortcuts.as_mut() {
            shortcuts.replace(slot, next)?;
        }

        Ok(())
    }
}

/// Shows the panel without activating Halfstep, so the frontmost app keeps focus.
///
/// Unhides the application if macOS hid it, then orders the panel in front.
///
/// # Errors
///
/// Returns an error for a non-main-thread call or an unavailable AppKit window handle.
pub fn show_panel_without_activation(
    handle: &impl HasWindowHandle,
) -> Result<(), NativeShellError> {
    let window = native_window(handle)?;
    let main_thread = MainThreadMarker::new().ok_or(NativeShellError::NotMainThread)?;
    let application = NSApplication::sharedApplication(main_thread);

    if application.isHidden() {
        application.unhideWithoutActivation();
    }
    window.orderFrontRegardless();

    Ok(())
}

/// Makes the panel the key window without activating Halfstep, and says whether
/// it is key now.
///
/// A nonactivating panel takes keystrokes while the app in front stays active,
/// but only while it is key; AppKit can hand key status back to that app (for
/// example as a menu closes), so callers check again shortly after.
///
/// # Errors
///
/// Returns an error for an unavailable AppKit window handle.
pub fn make_panel_key(handle: &impl HasWindowHandle) -> Result<bool, NativeShellError> {
    let window = native_window(handle)?;
    if !window.isKeyWindow() {
        window.makeKeyAndOrderFront(None);
    }

    Ok(window.isKeyWindow())
}

/// Gives the keyboard back to the app in front when the panel is key.
///
/// While key, the nonactivating panel holds the keyboard for itself, even when it
/// is collapsed or no longer wants text, so keystrokes meant for the app in front
/// would keep landing in the panel. Resigning key returns them to that app's
/// focused field without activating either app.
///
/// # Errors
///
/// Returns an error for an unavailable AppKit window handle.
pub fn release_panel_key(handle: &impl HasWindowHandle) -> Result<(), NativeShellError> {
    let window = native_window(handle)?;
    if window.isKeyWindow() {
        // AppKit has no public call that drops key status without ordering the
        // window out or keying another one. GPUI resigns its own panels this way.
        window.resignKeyWindow();
    }

    Ok(())
}

/// Keeps the panel's text input working while Halfstep is not the active app.
///
/// macOS activates a view's text input context only for the key window of the
/// active app. The panel opens without activating Halfstep, so while another app
/// stays in front its input context stayed inactive: keystrokes reached the
/// window and its key bindings, but typed characters were dropped. This activates
/// the panel's input context whenever the panel becomes key. Dropping the value
/// stops observing.
pub struct PanelTextInput {
    observer: Retained<ProtocolObject<dyn objc2_foundation::NSObjectProtocol>>,
}

impl PanelTextInput {
    /// Starts observing the panel's key changes, and activates its input context
    /// now if it is already key.
    ///
    /// # Errors
    ///
    /// Returns an error for an unavailable AppKit window handle.
    pub fn install(handle: &impl HasWindowHandle) -> Result<Self, NativeShellError> {
        let view = native_view(handle)?;
        let window = view.window().ok_or(NativeShellError::WindowUnavailable)?;
        if window.isKeyWindow() {
            activate_text_input(&view);
        }

        let block_view = view.clone();
        let became_key = RcBlock::new(move |_: std::ptr::NonNull<NSNotification>| {
            activate_text_input(&block_view);
        });
        let object: &AnyObject = window.as_ref();
        // SAFETY: AppKit posts this window's key notifications on the main thread,
        // where the block runs and touches the view. The returned token is retained
        // by `PanelTextInput` and unregistered in its Drop.
        let observer = unsafe {
            objc2_foundation::NSNotificationCenter::defaultCenter()
                .addObserverForName_object_queue_usingBlock(
                    Some(objc2_app_kit::NSWindowDidBecomeKeyNotification),
                    Some(object),
                    None,
                    &became_key,
                )
        };

        Ok(Self { observer })
    }
}

impl Drop for PanelTextInput {
    fn drop(&mut self) {
        let observer: &AnyObject = self.observer.as_ref();
        // SAFETY: This token came from the default center's block registration and
        // is retained until after its removal.
        unsafe {
            objc2_foundation::NSNotificationCenter::defaultCenter().removeObserver(observer);
        }
    }
}

fn activate_text_input(view: &NSView) {
    // SAFETY: `inputContext` is NSView's documented getter, returning a nullable
    // NSTextInputContext; `activate` takes no arguments and returns nothing. Both
    // run on the main thread that owns the view.
    unsafe {
        let context: *mut AnyObject = msg_send![view, inputContext];
        if !context.is_null() {
            let _: () = msg_send![context, activate];
        }
    }
}

impl Drop for MenuBar {
    fn drop(&mut self) {
        // SAFETY: These UInt32 codes match the public Apple event registration.
        unsafe {
            let _: () = msg_send![
                &*NSAppleEventManager::sharedAppleEventManager(),
                removeEventHandlerForEventClass: CORE_EVENT_CLASS,
                andEventID: REOPEN_APPLICATION_EVENT,
            ];
        }

        // SAFETY: This target is registered for this exact distributed
        // notification and remains retained until after removal.
        unsafe {
            NSDistributedNotificationCenter::defaultCenter().removeObserver_name_object(
                &self.target,
                Some(crate::instance::open_notification_name()),
                None,
            );
        }

        let observer: &AnyObject = self.accessibility_observer.as_ref();
        // SAFETY: This token came from this notification center's block observer
        // registration and remains retained until after its removal.
        unsafe {
            NSWorkspace::sharedWorkspace()
                .notificationCenter()
                .removeObserver(observer);
        }

        self.status_item.setMenu(None);
        self.menu.setDelegate(None);
        NSStatusBar::systemStatusBar().removeStatusItem(&self.status_item);
    }
}

fn application_visibility(main_thread: MainThreadMarker) -> WindowVisibility {
    if NSApplication::sharedApplication(main_thread).isHidden() {
        WindowVisibility::Hidden
    } else {
        WindowVisibility::Visible
    }
}

fn presentation_action(
    presentation: PanelPresentation,
    visibility: WindowVisibility,
) -> MenuBarAction {
    match (presentation, visibility) {
        (PanelPresentation::Expanded, WindowVisibility::Visible) => MenuBarAction::Hide,
        _ => MenuBarAction::Show,
    }
}

fn presentation_title(
    presentation: PanelPresentation,
    visibility: WindowVisibility,
) -> &'static NSString {
    match presentation_action(presentation, visibility) {
        MenuBarAction::Hide => ns_string!("Collapse Halfstep"),
        _ => ns_string!("Open Halfstep"),
    }
}

/// Which of Halfstep's global actions a shortcut triggers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShortcutSlot {
    Toggle,
    AskAboutScreen,
}

// Stands for "no ask-about-screen hotkey"; registered ids are `u32`, so none collide.
const NO_HOTKEY: u64 = u64::MAX;

/// Both global shortcuts, sharing one hotkey manager and its process-wide handler.
struct GlobalShortcuts {
    manager: GlobalHotKeyManager,
    toggle: Option<HotKey>,
    ask_about_screen: Option<HotKey>,
    // The handler runs outside `MenuBar`, so it reads the ask-about-screen id here;
    // every other registered id is the toggle.
    ask_about_screen_id: Arc<AtomicU64>,
}

impl fmt::Debug for GlobalShortcuts {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GlobalShortcuts")
            .field("toggle", &self.toggle)
            .field("ask_about_screen", &self.ask_about_screen)
            .finish_non_exhaustive()
    }
}

impl GlobalShortcuts {
    fn new(sender: Sender<MenuBarAction>) -> Result<Self, NativeShellError> {
        let manager = GlobalHotKeyManager::new().map_err(NativeShellError::ShortcutRegistration)?;
        let ask_about_screen_id = Arc::new(AtomicU64::new(NO_HOTKEY));
        let handler_id = Arc::clone(&ask_about_screen_id);
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            if event.state != HotKeyState::Pressed {
                return;
            }

            let action = if u64::from(event.id) == handler_id.load(Ordering::Relaxed) {
                MenuBarAction::AskAboutScreen
            } else {
                MenuBarAction::ToggleWindow
            };
            let _ = sender.try_send(action);
        }));

        Ok(Self {
            manager,
            toggle: None,
            ask_about_screen: None,
            ask_about_screen_id,
        })
    }

    fn replace(
        &mut self,
        slot: ShortcutSlot,
        next: Option<HotKey>,
    ) -> Result<(), NativeShellError> {
        let (current, other) = match slot {
            ShortcutSlot::Toggle => (self.toggle, self.ask_about_screen),
            ShortcutSlot::AskAboutScreen => (self.ask_about_screen, self.toggle),
        };

        if current == next {
            return Ok(());
        }

        if next.is_some() && next == other {
            return Err(NativeShellError::ShortcutAlreadyAssigned);
        }

        if let Some(next) = next {
            self.manager
                .register(next)
                .map_err(NativeShellError::ShortcutRegistration)?;
        }

        if let Some(current) = current
            && let Err(error) = self.manager.unregister(current)
        {
            if let Some(next) = next {
                let _ = self.manager.unregister(next);
            }

            return Err(NativeShellError::ShortcutRegistration(error));
        }

        match slot {
            ShortcutSlot::Toggle => self.toggle = next,
            ShortcutSlot::AskAboutScreen => {
                self.ask_about_screen = next;
                let id = next.map_or(NO_HOTKEY, |hotkey| u64::from(hotkey.id()));
                self.ask_about_screen_id.store(id, Ordering::Relaxed);
            }
        }

        Ok(())
    }
}

fn parse_shortcut(shortcut: &str) -> Result<HotKey, NativeShellError> {
    let hotkey: HotKey = shortcut
        .parse()
        .map_err(NativeShellError::InvalidShortcut)?;

    // global-hotkey's macOS media path creates a CGEventTap. Only its Carbon
    // keyboard registration path is used by this application.
    if matches!(
        hotkey.key,
        Code::MediaPlayPause
            | Code::MediaTrackNext
            | Code::MediaTrackPrevious
            | Code::MediaFastForward
            | Code::MediaRewind
    ) {
        return Err(NativeShellError::UnsupportedMediaShortcut);
    }

    let function_key = matches!(
        hotkey.key,
        Code::F1
            | Code::F2
            | Code::F3
            | Code::F4
            | Code::F5
            | Code::F6
            | Code::F7
            | Code::F8
            | Code::F9
            | Code::F10
            | Code::F11
            | Code::F12
            | Code::F13
            | Code::F14
            | Code::F15
            | Code::F16
            | Code::F17
            | Code::F18
            | Code::F19
            | Code::F20
    );
    let command_modifier = hotkey
        .mods
        .intersects(Modifiers::META | Modifiers::CONTROL | Modifiers::ALT);

    if !function_key && !command_modifier {
        return Err(NativeShellError::ShortcutRequiresModifier);
    }

    Ok(hotkey)
}

fn menu_item(
    title: &str,
    action: Sel,
    target: &HalfstepMenuTarget,
    main_thread: MainThreadMarker,
) -> Retained<NSMenuItem> {
    // SAFETY: All supplied selectors are declared on HalfstepMenuTarget with
    // AppKit action signatures. MenuBar retains that target for the menu's lifetime.
    unsafe {
        let item = NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(main_thread),
            &NSString::from_str(title),
            Some(action),
            ns_string!(""),
        );
        item.setTarget(Some(target));

        item
    }
}

/// Rasterizes the shared vector mark for `NSStatusItem`, which takes bitmap data.
/// Returns `None` if the embedded SVG cannot be rendered; the caller falls back to text.
fn menu_icon_png() -> Option<Vec<u8>> {
    use resvg::{tiny_skia, usvg};

    let tree = usvg::Tree::from_data(MARK_SVG, &usvg::Options::default()).ok()?;
    let pixels = u32::from(MENU_ICON_PIXELS);
    let mut pixmap = tiny_skia::Pixmap::new(pixels, pixels)?;
    let edge = f32::from(MENU_ICON_PIXELS);
    let size = tree.size();
    let transform = tiny_skia::Transform::from_scale(edge / size.width(), edge / size.height());
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    pixmap.encode_png().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
    }

    #[test]
    fn presentation_frames_share_a_top_center_and_round_trip() {
        let panel = rect(100.0, 200.0, 520.0, 640.0);
        let pill = PanelSize {
            width: 68.0,
            height: 40.0,
        };
        let open = PanelSize {
            width: 520.0,
            height: 640.0,
        };

        let collapsed = presentation_frame(panel, pill, None);
        let reopened = presentation_frame(collapsed, open, None);

        assert_eq!(collapsed, rect(326.0, 800.0, 68.0, 40.0));
        assert_eq!(reopened, panel);
    }

    #[test]
    fn opening_near_an_edge_stays_on_the_visible_frame() {
        let visible = rect(0.0, 0.0, 1512.0, 945.0);
        let open = PanelSize {
            width: 520.0,
            height: 640.0,
        };

        let right_edge = presentation_frame(rect(1430.0, 400.0, 68.0, 40.0), open, Some(visible));
        let bottom_left = presentation_frame(rect(4.0, 4.0, 68.0, 40.0), open, Some(visible));
        let too_large = presentation_frame(
            rect(10.0, 10.0, 68.0, 40.0),
            PanelSize {
                width: 2000.0,
                height: 1200.0,
            },
            Some(visible),
        );

        assert_eq!(right_edge, rect(992.0, 0.0, 520.0, 640.0));
        assert_eq!(bottom_left, rect(0.0, 0.0, 520.0, 640.0));
        assert_eq!(too_large.origin, NSPoint::new(0.0, -255.0));
    }

    #[test]
    fn menu_icon_renders_the_shared_mark() {
        let png = menu_icon_png().expect("embedded mark renders");
        let pixmap = resvg::tiny_skia::Pixmap::decode_png(&png).expect("rendered icon is a PNG");

        assert_eq!(pixmap.width(), u32::from(MENU_ICON_PIXELS));
        assert_eq!(pixmap.height(), u32::from(MENU_ICON_PIXELS));
        assert!(
            pixmap.pixels().iter().any(|pixel| pixel.alpha() > 0),
            "the mark must draw visible strokes"
        );
        assert!(
            pixmap
                .pixels()
                .first()
                .is_some_and(|pixel| pixel.alpha() == 0),
            "the template background must stay transparent"
        );
    }

    #[test]
    fn opacity_rejects_nonfinite_and_out_of_range_values() {
        for opacity in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.01, 1.01] {
            assert!(
                matches!(
                    validate_opacity(opacity),
                    Err(NativeShellError::InvalidOpacity)
                ),
                "opacity {opacity} must be rejected before AppKit is called"
            );
        }

        for opacity in [0.0, 0.85, 1.0] {
            assert!(validate_opacity(opacity).is_ok());
        }
    }

    #[test]
    fn shortcuts_need_a_modifier_and_a_keyboard_key() {
        let shortcut = parse_shortcut("F8").expect("valid example shortcut");

        assert_eq!(shortcut.key, Code::F8);
        assert!(matches!(
            parse_shortcut("Command+UnknownKey"),
            Err(NativeShellError::InvalidShortcut(_))
        ));

        for key in [
            "MediaPlayPause",
            "MediaTrackNext",
            "MediaTrackPrevious",
            "MediaFastForward",
            "MediaRewind",
        ] {
            assert!(
                matches!(
                    parse_shortcut(key),
                    Err(NativeShellError::UnsupportedMediaShortcut)
                ),
                "{key} must not enter the event-tap registration path"
            );
        }

        for shortcut in ["A", "Shift+A", "Enter", "ArrowLeft"] {
            assert!(
                matches!(
                    parse_shortcut(shortcut),
                    Err(NativeShellError::ShortcutRequiresModifier)
                ),
                "{shortcut} must not intercept ordinary typing or navigation"
            );
        }

        for shortcut in [
            "Command+K",
            "Control+ArrowLeft",
            "Option+A",
            "Control+Option+S",
            "F1",
            "Shift+F12",
        ] {
            assert!(
                parse_shortcut(shortcut).is_ok(),
                "{shortcut} should be supported"
            );
        }
    }

    #[test]
    fn externally_hidden_panels_offer_open_even_if_they_were_expanded() {
        assert_eq!(
            presentation_action(PanelPresentation::Expanded, WindowVisibility::Hidden),
            MenuBarAction::Show
        );
        assert_eq!(
            presentation_action(PanelPresentation::Collapsed, WindowVisibility::Visible),
            MenuBarAction::Show
        );
        assert_eq!(
            presentation_action(PanelPresentation::Expanded, WindowVisibility::Visible),
            MenuBarAction::Hide
        );
    }

    #[test]
    fn panel_sizes_keep_scaling_clamp_to_minimums_and_reject_invalid_values() {
        let scaled = PanelSize {
            width: 102.0,
            height: 60.0,
        };

        assert_eq!(
            clamped_panel_size(PanelPresentation::Collapsed, scaled).expect("valid scaled size"),
            scaled
        );
        assert_eq!(
            clamped_panel_size(PanelPresentation::Collapsed, PanelSize::COLLAPSED)
                .expect("valid default size"),
            PanelSize::COLLAPSED
        );

        let undersized = PanelSize {
            width: 34.0,
            height: 20.0,
        };

        assert_eq!(
            clamped_panel_size(PanelPresentation::Collapsed, undersized)
                .expect("undersized dimensions clamp to minimum"),
            PanelSize::COLLAPSED
        );
        assert_eq!(
            clamped_panel_size(PanelPresentation::Expanded, undersized)
                .expect("expanded dimensions keep their existing minimum"),
            PanelSize::EXPANDED_MINIMUM
        );

        for size in [
            PanelSize {
                width: 0.0,
                height: 40.0,
            },
            PanelSize {
                width: 144.0,
                height: -1.0,
            },
            PanelSize {
                width: f64::NAN,
                height: 40.0,
            },
            PanelSize {
                width: 144.0,
                height: f64::INFINITY,
            },
        ] {
            assert!(
                matches!(
                    clamped_panel_size(PanelPresentation::Collapsed, size),
                    Err(NativeShellError::InvalidPanelSize)
                ),
                "invalid native dimensions must be rejected: {size:?}"
            );
        }
    }
}
