# Changelog

Generated from [Conventional Commits](https://www.conventionalcommits.org/).

## 0.2.7 (2026-12-21)

### Features

- **desktop:** Adopt gpui-kit 1.1 link hover, a11y ids, and toasts (79603a2)

### Maintenance

- **deps:** Upgrade gpui-kit to 1.1.0 and gpui-fast to 0.1.24 (501867f)

- Harden dependencies, CI, and public-facing copy (41ae2ea)

- Upload only the release notes, not the app bundle (3230ba5)

## 0.2.6 (2026-12-17)

### Documentation

- Add skills, connectors, and phone access to later (9b8796c)

### Maintenance

- Rename the mise run task to start (a2b4ef8)

### Refactoring

- Move inline decisions to ADRs and ratchet down comments (fb8bb80)

## 0.2.5 (2026-12-17)

### Features

- **providers:** Add Gemini API key support (5f7127f)

## 0.2.4 (2026-12-17)

### Documentation

- Add replies in several conversations at once to later (89c5109)

- Add the review fixes to 0.2.4 (8c16130)

### Fixes

- **core:** Say when a message is too large for the model, and keep held and retried work moving (e9b5b5d)

- **providers:** End a declined sign-in at once and keep renewed tokens (b02f8b7)

- **macos:** Draw PDF pages at the preview's resolution (ddba8d0)

- **desktop:** Stop Quit from waiting forever and keep settings a newer build wrote (bec58f7)

- **desktop:** Filter Conversations by the search and keep a queued edit when leaving it (464f559)

### Maintenance

- Use the stable Rust toolchain (d94ab2e)

- Verify the install before quitting Halfstep and tighten packaging (4176800)

- **deps:** Upgrade GPUI Kit to 1.0.0 on official GPUI 0.3.0 (3eb6579)

### Performance

- Switch to gpui-fast and optimize runtime performance (6efd912)

### Refactoring

- **macos:** Remove the unused main-display capture (b73f0c2)

## 0.2.3 (2026-11-17)

### Documentation

- Add the thinking effort choice to 0.2.3 (0e63bfa)

### Features

- Choose a model's thinking effort from the model menu (eec1d9b)

- **desktop:** Remove Manage models from the model menu (1f46c9c)

### Fixes

- **desktop:** Repaint a draft attachment when the pointer hovers it (4400f6a)

### Maintenance

- Add an install task that replaces the app in /Applications (87cea69)

## 0.2.2 (2026-11-11)

### Documentation

- Add the Ask about screen change to 0.2.2 (a67e3af)

### Features

- **desktop:** Attach the Ask about screen capture to the draft (da06ddc)

### Fixes

- **desktop:** Stop showing a toast while a screenshot is captured (4da5385)

## 0.2.1 (2026-11-10)

### Documentation

- Add renaming a conversation from chat to 0.3 (fe6daf1)

- Add hiding the menu bar item to 0.3 (46dc7e0)

- Move hiding the menu bar item to 0.2.1 and add typed commands to later (9a55f1d)

### Features

- **desktop:** Hide the menu bar item and quit from Settings (1bb2f36)

- **desktop:** Remove the Command-Q shortcut (f1f8af7)

### Fixes

- **core:** Give next-message suggestions the instructions and chat context (fb75a97)

## 0.2.0 (2026-11-10)

### Documentation

- Require release validation before tagging (b495af7)

- Clarify privacy boundaries and retained local data (1503bde)

- Match privacy notes to merged behavior and add new-model support to 0.2 (b447575)

- Make 0.2 the current release and move unbuilt items to 0.3 (b58a43e)

- **desktop:** Drop two chat view doc lines left from removed functions (d3cf881)

### Features

- **providers:** Load model limits and support new model families (559210d)

- **desktop:** Add Escape, Cmd-N, Cmd-Y and Cmd-, panel shortcuts (c0053c8)

- **desktop:** Offer to set the open shortcut from the empty conversation (6f54133)

- **macos:** Read the macOS version and processor family (62bdd38)

- **desktop:** Add an About tab to Settings (32193cc)

- Allow 32 KB of instructions and chat context, with a size counter (f872c1a)

### Fixes

- **desktop:** Show startup failures and retry the instance lock (cc39489)

- **desktop:** Bound committed shutdown and sanitize quit diagnostics (991e705)

- **desktop:** Expand the panel on native reopen events (7229944)

- **providers:** Preserve long-running streams and classify failures (b1fdc13)

- **providers:** Persist live model metadata with desktop catalogs (6f890d1)

- **providers:** Bound renewal and discard spent OAuth sessions (73d6631)

- **providers:** Validate image limits before sending requests (22f68aa)

- **core:** Let new input end a pause and keep stop from pausing idle work (a64581d)

- **core:** Stop another conversation's run only for valid work here (afc1ea0)

- **core:** Treat whitespace-only replies as empty (3606924)

- **core:** Refuse attachments that one request can never carry (8674861)

- **Breaking:** **core:** Restart dispatch when a hold moves and key its release (d2a1f60). `ChatEngine::hold_pending` takes a `MessageId` instead
  of `Option<MessageId>`; release with `ChatEngine::release_pending`.

- **core:** Pause the queue when a reply cannot start (4c9f19b)

- **core:** Drop pins of a withdrawn input and blank them in the journal (30307e5)

- **core:** Retitle when the queued input a title came from is edited (6d9d36f)

- **core:** Keep only the latest text of edits and chat context in the journal (4d9246d)

- **core:** Match title results to the request that asked for them (6c14cf9)

- **desktop:** Fetch favicons only for sites the provider reported (69a73ba)

- **providers:** Keep common private network names from the icon service (125cb29)

- **desktop:** Drop site icons that declare more than 256 px (2e36512)

- **desktop:** Refuse conversation links that carry user info (4b8374c)

- **desktop:** Keep provider status in its row and stars across sign-out (5aa053c)

- **desktop:** Show steer and queue keys only while a reply runs (8d0c869)

- **desktop:** Let toasts inform without a check and notices be dismissed (4c72efb)

- **desktop:** Announce panel errors as alerts and the permission banner as status (fc405a2)

- **desktop:** Offer reset only when a restart or retry did not help (d23efb4)

- **desktop:** Keep queued-message edits and removed text (32360bd)

- **desktop:** Keep replies running when viewing another conversation (2ed9c19)

- **desktop:** Use one name for providers and replies across the panel (2bbf100)

- **desktop:** Keep the dictation button when access is denied (4b37d95)

- **desktop:** Capture the panel's display and bound capture time (5bcaf47)

- **desktop:** Refuse global shortcuts that editing or macOS rely on (397c0c0)

- **desktop:** Keep file pickers above the panel (037a0f2)

- **desktop:** Scale the panel's minimum size with the text size (12accb0)

- **desktop:** Show the scrollbar without the outline rail and widen the ring target (be23a91)

- **desktop:** Explain a missing model without opening Settings on screen asks (fa6e553)

- **desktop:** Forget code block views whose blocks moved (edc4493)

- **core:** Join a queued send to the stopped turn instead of re-running it (20edddc)

- **desktop:** Right-align values in the conversation info table (993c37f)

- **desktop:** Keep the models hint in place while catalogs load (7c7b238)

- **desktop:** Scroll the Providers tab as one page (31717a5)

- **desktop:** Delete queued messages outright and float timed notices (e1c76b1)

### Maintenance

- Package on a macOS 26 runner so actool can compile the .icon (8954f59)

- Harden macOS bundle signing and packaging (ad0b6eb)

- Validate packaging before release tags (9fb7083)

- Bump the minor version for breaking changes before 1.0 (14280b4)

- Stamp the commit into packaged builds (b29a59f)

### Performance

- **core:** Count request messages instead of listing their IDs (aafffb5)

- **core:** Store snapshots apart from the conversation list columns (9e9b9ca)

- **core:** Delete output deltas once a snapshot absorbs them (692f448)

- **core:** Export over a separate read connection (d5a5183)

- **core:** Keep recently used snapshots decoded in the worker (8ebfa46)

- **core:** Plan requests without copying history text (c65c811)

- **desktop:** Skip empty transcript splices (7d17f87)

- **desktop:** Cap the outline rail's ticks and reuse row visibility (dc6a684)

- **macos:** Read local times in one calendar call and remember them (d5f7ed9)

- **core:** Publish streamed reply text instead of whole snapshots (83afbc5)

- **desktop:** Make a message's text state when its row is first drawn (a0aaa61)

- **desktop:** Release decoded images and give draft cards thumbnails (be2256f)

### Refactoring

- **core:** Type journal events and share queue predicates (80d92a7)

- **core:** Give finishing a run one outcome and fix stale docs (6bf6fc0)

- **core:** Give providers and selections their own identity helpers (a416adf)

- **core:** Configure the engine's app settings in one command (7d1c3d8)

- **desktop:** Run both quit paths through one shutdown helper (6ff3558)

- **desktop:** Keep panel errors as typed values in one list (c0804ac)

- **desktop:** Move the Settings screen into its own view (3602e83)

- **desktop:** Group the chat view's outline, history, toast and capture state (c1aab7a)

- **desktop:** Share the chat view's engine command boilerplate (0d66038)

- **desktop:** Split a transcript row into bubble and action helpers (9c53460)

- **desktop:** Use the kit's one ease-out curve for tooltips (0589835)

### Tests

- **core:** Cover deleting a streaming conversation and a second summary (4581d38)

- **core:** Measure a long conversation through the store and worker (949d754)

- **desktop:** Pin the settings file format byte for byte (5e57fae)

- **desktop:** Gather main and chat view test modules at the end (9766ecd)

- **desktop:** Build conversation fixtures from one shared envelope (f73405b)

## 0.1.0 (2026-11-09)

### Documentation

- Add readme, contributing guide, and privacy notice (9914708)

- Describe the 0.1 features and correct privacy details (45717d6)

- **privacy:** Name titles alongside suggestions as requests without a Send (19638bb)

- **macos:** Describe captures of any display and document constants (381f0b0)

- Describe export v4, image replay and the RSA advisory (2b87a22)

- List the model catalog cache and drop window selection (69c7605)

- Date the advisory note and trim restating comments (f61d368)

- Say which export holds chat context and qualify the suggestion limit (b0ca9cc)

- **core:** Describe schema 6 migration and guard its backfill (e92e481)

- Add a roadmap and explain why Halfstep exists (4a210f6)

### Features

- Add the halfstep desktop chat app (a4c3765)

### Fixes

- **desktop:** Stop idle redraws when the outline rail is hidden (91be4c4)

- Send suggestions to the connection of the reply they follow (127bf4d)

- **providers:** Time out API model catalogs after 30 seconds (e571692)

- Keep renamed conversations in history by counting messages (bc637ca)

- **desktop:** Keep code and user text verbatim during citation cleanup (5c0a8b1)

- **core:** Keep a steered batch together across interrupted summaries (d20bb07)

- **macos:** Give the keyboard back when the panel collapses (668b3f5)

- **providers:** Keep the rotated refresh token when identity checks fail (3030b32)

- **providers:** Lift the Claude reply cap and bound stalled streams (54e6810)

- **export:** Write attachments as base64 and save off the UI thread (63d2755)

- **core:** Keep each conversation's latest update in the event queue (bfb1022)

- **settings:** Keep readable settings and a copy of an unreadable file (3dc7b0c)

- **connections:** Keep a pending sign-in when Providers is reopened (24aa334)

- **desktop:** Stop dictation out of sight and unstick panel states (93c7e5c)

- **core:** Keep a refused reply until it can be saved and redact withdrawn inputs (2af0c90)

- **desktop:** Keep message actions and the outline reachable from the keyboard (3fefccc)

- **core:** Leave queued inputs out of the title request (826679a)

- **core:** Drop a withdrawn first input from the title and journal (892a1a5)

- **core:** End a summary when its last queued input is withdrawn (82ffd1d)

- **providers:** Give chatgpt streams the five-minute idle limit (d116a7e)

- **core:** Export attachment names and pdf page counts (200b468)

- **core:** Check the context budget before reading image blobs (bba6833)

- **desktop:** Stop dictation when conversations or context opens (4e5f678)

- **desktop:** Retry the denied screen capture after access is granted (f009030)

- **macos:** Keep the permission guide card above the panel (81be8d7)

- **desktop:** Say why ask about screen did nothing while busy (26604d4)

- **desktop:** Keep a ChatGPT sign-in going when settings closes (9eb77a0)

- **desktop:** Save edited instructions when the app quits (b564495)

- **desktop:** Stop waiting on credential work after 10 seconds at quit (88415ec)

- **desktop:** Sync settings and model catalogs before replacing them (040e35b)

- **desktop:** Name the PDF page the preview actually shows (b7e1e72)

- **desktop:** Let the conversation error line be dismissed (9d95f24)

- **desktop:** Show the real version in settings and fix sign-in wording (33e2970)

- **macos:** Name the permission guide's close button the same everywhere (14a5527)

- **core:** Keep the worker alive when shutdown cannot save (9678e79)

- **desktop:** Retry the save on a second quit before closing (54ff3e7)

- **desktop:** Focus the composer after opening a conversation (0ae4b05)

- **desktop:** Save an edited chat context when quitting (fd2e3a6)

- **core:** Keep withdrawn text out of the dequeue journal (4922b5a)

- **providers:** Sign out of ChatGPT before revoking the session (1fb4062)

- **desktop:** Give each replacing write its own partial file (16467bf)

- **desktop:** Show a failed quit save even from the menu bar (8b4620b)

- **desktop:** Name a saved export and a capture in progress (3fd395f)

- **core:** Open even when one unfinished conversation is unreadable (dbdb4cf)

- **desktop:** Make quitting without saving an explicit choice (3537662)

- **desktop:** Resend a chat context edit only when it is unsaved (9bacf53)

- **desktop:** Keep unrelated errors when saving settings or quitting (b009da9)

- **desktop:** Keep conversations usable around unreadable or deleted ones (1637532)

- **desktop:** Retry a failed settings save and confirm it before quitting (8103965)

- **desktop:** Never drop a Context or Instructions edit too long to save (492e8d3)

- **desktop:** Keep a refused Context edit when another conversation's opens (2634c7e)

- **desktop:** Say which edit stops Quit and clear the limit warning once it fits (bb31875)

- Call the Providers tab by its name (f50c92b)

- **desktop:** Keep a conversation with an unsaved Context edit in the list (02e3f18)

- **desktop:** Clear only the Instructions limit row when Quit refuses (8379904)

- Keep a conversation with chat context but no messages in the list (7d7f008)

- **desktop:** Keep other errors when Quit refuses an edit too long to save (8cd4935)

- **desktop:** Start a fresh conversation when the open one has chat context (515ef40)

- **desktop:** Strengthen the collapsed-panel hairline under Increase Contrast (1682ebf)

- **desktop:** Keep the conversation row's check clear of the scrollbar (c4be5e7)

### Maintenance

- Add license, editor settings, and ignore rules (aea3067)

- Pin the rust toolchain and add mise tasks and changelog config (d74f023)

- Add macos check workflow and dependabot updates (6ab7351)

- **macos:** Add app bundle packaging and icon (f06beeb)

- Package with Xcode 26 and only outside pull requests (d094a90)

- Keep only line tables for dependencies in dev builds (582f303)

- **providers:** Use one reqwest with ring and the platform verifier (1ad6a62)

- Drop decorative tests and comments that restate the code (3a0de0e)

- Package from a clean bundle and trim logging features (40c23cc)

- **desktop:** Drop comments that restate the code (3397e60)

- Share one release build between build and package (95e122f)

- Drop restating comments and move two docs to their functions (c96c449)

- **desktop:** Trim two message layout comments (76c48b7)

- Correct the UI kit doc and drop three restating comments (5b133ec)

- Keep line tables only for dev and test builds (04482d9)

- Correct the panel anchoring doc and trim CI and comment duplicates (67be73c)

- **desktop:** Drop a comment that restates the row padding (e0a5906)

- Run on pull requests, tags and manual dispatch, not every push to main (636e79c)

- **changelog:** Skip the two commits emptied by the skills history rewrite (4016602)

### Performance

- **desktop:** Stop recounting context and previews on every frame (14bcac6)

- **desktop:** Read a message's text when copy is clicked (6c6704b)

- **desktop:** Save settings and model catalogs off the UI thread (4df7c5a)

### Refactoring

- **macos:** Delete the unused panel geometry probe and exports (dd389cc)

- **core:** Use std char-boundary helpers and drop futures-core (8432781)

- **macos:** Share one sRGB bitmap context for captures and PDFs (75e92d1)

- **providers:** Look up catalog entries in one place (ea1f56f)

### Tests

- **core:** Wait on a queued request instead of a sleep for titles (f38eaeb)

- **providers:** Cover ChatGPT token renewal against a loopback server (adafde2)

- **desktop:** Check icons in every module that names one (c068a78)

- **desktop:** Check a failed replacing write cleans up (7472137)
