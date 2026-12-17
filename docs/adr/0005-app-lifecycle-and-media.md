# 0005: App lifecycle, shutdown, and media capture

Status: Accepted

## Context

Halfstep must shut down reliably from both the menu bar and OS-committed quit without losing settings, edited instructions, or active Keychain/engine writes, and must capture screens, PDFs, and locale clock formatting accurately on macOS.

## Decisions

### Startup and shutdown ordering
- **Startup settings directory** (`apps/desktop/src/main.rs`): `SettingsStore::for_user()` can fail only when `HOME` is missing, which the earlier single-instance lock already requires.
- **Settings coalescing** (`apps/desktop/src/main.rs`): A queued settings write returning `None` means another task already flushed the newest bytes and reports the result.
- **Quit ordering and instruction commits** (`apps/desktop/src/main.rs`): Quitting from the menu bar or Settings does not blur the Instructions field, so Quit commits Instructions explicitly first. While an edit is over the byte limit, Instructions wait so the limit row does not overwrite another error; on Quit, the quit error banner replaces the blur limit row and reveals the panel (because quitting from the menu bar leaves the panel collapsed where the error would not be visible). Settings flush before stopping the engine while a failure can still keep Halfstep open; a pending OAuth sign-in is cancelled only once quitting proceeds so "Keep working" keeps the browser login alive.
- **Committed OS quit and runtime drop** (`apps/desktop/src/main.rs`): `cx.on_app_quit` runs its blocking cleanup before GPUI's 200 ms async-hook deadline so committed quits wait for Tokio and Keychain work. After `app.run` returns, `runtime.shutdown_timeout(1s)` ensures a timed-out engine or Keychain task cannot block `Runtime::drop` forever.

### Screen capture, PDF rendering, and clock formatting
- **Screenshot resolution and encoding** (`crates/halfstep-macos/src/screen_capture.rs`): Captures cap the longest edge at 2,576 px (the largest edge Claude reads without downscaling, and kept intact by current OpenAI models) to bound memory and payloads while keeping UI text sharp. Transparent pixels are flattened over white because JPEG has no alpha channel. Display lookup compares in AppKit's global coordinate space without flipping Y, and a dropped oneshot/channel receiver is ignored silently because it means the UI no longer needs the capture.
- **PDF rendering and margin trimming** (`crates/halfstep-macos/src/pdf.rs`): `CGPDFPageGetDrawingTransform` applies the page's rotation and aspect ratio but only shrinks to fit, so pages smaller than the target bounds are scaled up explicitly. Margin trimming treats pure white opaque pixels (`[255, 255, 255, 255]`) as background because they dominate document margins.
- **Locale clock and calendar caching** (`crates/halfstep-macos/src/clock.rs`): A cached `NSCalendar` updates its time zone when the default time zone changes; pointer equality against the last default zone avoids ObjC calls on the steady-state path. Timestamps convert to `f64` milliseconds (exact for the next 285,000 years). 24-hour clock detection queries the locale skeleton `"j"` and checks for the AM/PM marker `"a"`.
