# Changelog

Generated from [Conventional Commits](https://www.conventionalcommits.org/).

## 0.2.7 (2026-12-21)

### Features

- **desktop:** Adopt gpui-kit 1.1 link hover, a11y ids, and toasts (2a8e896)

### Maintenance

- **deps:** Upgrade gpui-kit to 1.1.0 and gpui-fast to 0.1.24 (7070066)

## 0.2.6 (2026-12-17)

### Documentation

- Add skills, connectors, and phone access to later (3a82406)

### Maintenance

- Rename the mise run task to start (0a274df)

### Refactoring

- Move inline decisions to ADRs and ratchet down comments (59d62df)

## 0.2.5 (2026-12-17)

### Features

- **providers:** Add Gemini API key support (bcfef35)

## 0.2.4 (2026-12-17)

### Documentation

- Add replies in several conversations at once to later (6cebef3)

- Add the review fixes to 0.2.4 (ca813bb)

### Fixes

- **core:** Say when a message is too large for the model, and keep held and retried work moving (b5f67a7)

- **providers:** End a declined sign-in at once and keep renewed tokens (f86cc3d)

- **macos:** Draw PDF pages at the preview's resolution (02dd778)

- **desktop:** Stop Quit from waiting forever and keep settings a newer build wrote (fd5e151)

- **desktop:** Filter Conversations by the search and keep a queued edit when leaving it (5e2e693)

### Maintenance

- Use the stable Rust toolchain (afe8e54)

- Verify the install before quitting Halfstep and tighten packaging (53d2cdb)

- **deps:** Upgrade GPUI Kit to 1.0.0 on official GPUI 0.3.0 (af77769)

### Performance

- Switch to gpui-fast and optimize runtime performance (25224fd)

### Refactoring

- **macos:** Remove the unused main-display capture (18c0b4a)

## 0.2.3 (2026-11-17)

### Documentation

- Add the thinking effort choice to 0.2.3 (dda433a)

### Features

- Choose a model's thinking effort from the model menu (f9dc8ad)

- **desktop:** Remove Manage models from the model menu (bedf1ba)

### Fixes

- **desktop:** Repaint a draft attachment when the pointer hovers it (5b23821)

### Maintenance

- Add an install task that replaces the app in /Applications (945db41)

## 0.2.2 (2026-11-11)

### Documentation

- Add the Ask about screen change to 0.2.2 (1fb90c9)

### Features

- **desktop:** Attach the Ask about screen capture to the draft (29701bd)

### Fixes

- **desktop:** Stop showing a toast while a screenshot is captured (6bd9847)

## 0.2.1 (2026-11-10)

### Documentation

- Add renaming a conversation from chat to 0.3 (d807917)

- Add hiding the menu bar item to 0.3 (57e8653)

- Move hiding the menu bar item to 0.2.1 and add typed commands to later (4a3c8a0)

### Features

- **desktop:** Hide the menu bar item and quit from Settings (0ec1a9b)

- **desktop:** Remove the Command-Q shortcut (1c1def9)

### Fixes

- **core:** Give next-message suggestions the instructions and chat context (adbf0ca)

## 0.2.0 (2026-11-10)

### Documentation

- Require release validation before tagging (3c51179)

- Clarify privacy boundaries and retained local data (d51302a)

- Match privacy notes to merged behavior and add new-model support to 0.2 (28bb655)

- Make 0.2 the current release and move unbuilt items to 0.3 (6b78ec5)

- **desktop:** Drop two chat view doc lines left from removed functions (d033e20)

### Features

- **providers:** Load model limits and support new model families (0cf4264)

- **desktop:** Add Escape, Cmd-N, Cmd-Y and Cmd-, panel shortcuts (327ffc9)

- **desktop:** Offer to set the open shortcut from the empty conversation (f4bba5f)

- **macos:** Read the macOS version and processor family (e929a8a)

- **desktop:** Add an About tab to Settings (4420cfb)

- Allow 32 KB of instructions and chat context, with a size counter (6aa9fd9)

### Fixes

- **desktop:** Show startup failures and retry the instance lock (0237318)

- **desktop:** Bound committed shutdown and sanitize quit diagnostics (4849249)

- **desktop:** Expand the panel on native reopen events (25ced99)

- **providers:** Preserve long-running streams and classify failures (b247e44)

- **providers:** Persist live model metadata with desktop catalogs (a2e984a)

- **providers:** Bound renewal and discard spent OAuth sessions (6ecbea1)

- **providers:** Validate image limits before sending requests (2ab6fdb)

- **core:** Let new input end a pause and keep stop from pausing idle work (7a51bcc)

- **core:** Stop another conversation's run only for valid work here (a91afe0)

- **core:** Treat whitespace-only replies as empty (3263a1c)

- **core:** Refuse attachments that one request can never carry (70db071)

- **Breaking:** **core:** Restart dispatch when a hold moves and key its release (0108b38). `ChatEngine::hold_pending` takes a `MessageId` instead
  of `Option<MessageId>`; release with `ChatEngine::release_pending`.

- **core:** Pause the queue when a reply cannot start (8a6a6a6)

- **core:** Drop pins of a withdrawn input and blank them in the journal (13538c5)

- **core:** Retitle when the queued input a title came from is edited (8620041)

- **core:** Keep only the latest text of edits and chat context in the journal (91a5e93)

- **core:** Match title results to the request that asked for them (24b770f)

- **desktop:** Fetch favicons only for sites the provider reported (a4ef0bd)

- **providers:** Keep common private network names from the icon service (ba475cb)

- **desktop:** Drop site icons that declare more than 256 px (8f04609)

- **desktop:** Refuse conversation links that carry user info (302a47a)

- **desktop:** Keep provider status in its row and stars across sign-out (6a5d5d6)

- **desktop:** Show steer and queue keys only while a reply runs (063a720)

- **desktop:** Let toasts inform without a check and notices be dismissed (3193e58)

- **desktop:** Announce panel errors as alerts and the permission banner as status (2f6917b)

- **desktop:** Offer reset only when a restart or retry did not help (048a6ac)

- **desktop:** Keep queued-message edits and removed text (8e900dd)

- **desktop:** Keep replies running when viewing another conversation (5ab8f6b)

- **desktop:** Use one name for providers and replies across the panel (6608093)

- **desktop:** Keep the dictation button when access is denied (439bf15)

- **desktop:** Capture the panel's display and bound capture time (234a928)

- **desktop:** Refuse global shortcuts that editing or macOS rely on (717c322)

- **desktop:** Keep file pickers above the panel (0e53e08)

- **desktop:** Scale the panel's minimum size with the text size (2a74d34)

- **desktop:** Show the scrollbar without the outline rail and widen the ring target (a735810)

- **desktop:** Explain a missing model without opening Settings on screen asks (e1bcaa4)

- **desktop:** Forget code block views whose blocks moved (aa00fd2)

- **core:** Join a queued send to the stopped turn instead of re-running it (ba21e67)

- **desktop:** Right-align values in the conversation info table (b889a7e)

- **desktop:** Keep the models hint in place while catalogs load (ea15a74)

- **desktop:** Scroll the Providers tab as one page (ea04b4d)

- **desktop:** Delete queued messages outright and float timed notices (5e49529)

### Maintenance

- Package on a macOS 26 runner so actool can compile the .icon (6f419a7)

- Harden macOS bundle signing and packaging (de07e9f)

- Validate packaging before release tags (6f56ecb)

- Bump the minor version for breaking changes before 1.0 (1c178a3)

- Stamp the commit into packaged builds (4b03b22)

### Performance

- **core:** Count request messages instead of listing their IDs (280de70)

- **core:** Store snapshots apart from the conversation list columns (2e93f86)

- **core:** Delete output deltas once a snapshot absorbs them (93e9c6c)

- **core:** Export over a separate read connection (2e96b8d)

- **core:** Keep recently used snapshots decoded in the worker (310881f)

- **core:** Plan requests without copying history text (212802b)

- **desktop:** Skip empty transcript splices (6c56bf9)

- **desktop:** Cap the outline rail's ticks and reuse row visibility (7cc28dc)

- **macos:** Read local times in one calendar call and remember them (772a5b9)

- **core:** Publish streamed reply text instead of whole snapshots (6f3f77e)

- **desktop:** Make a message's text state when its row is first drawn (a045479)

- **desktop:** Release decoded images and give draft cards thumbnails (529cf0a)

### Refactoring

- **core:** Type journal events and share queue predicates (0416840)

- **core:** Give finishing a run one outcome and fix stale docs (f782431)

- **core:** Give providers and selections their own identity helpers (285eb6c)

- **core:** Configure the engine's app settings in one command (12fb881)

- **desktop:** Run both quit paths through one shutdown helper (e98ea3b)

- **desktop:** Keep panel errors as typed values in one list (b126525)

- **desktop:** Move the Settings screen into its own view (9fad66d)

- **desktop:** Group the chat view's outline, history, toast and capture state (6a5939d)

- **desktop:** Share the chat view's engine command boilerplate (3c473aa)

- **desktop:** Split a transcript row into bubble and action helpers (bac9780)

- **desktop:** Use the kit's one ease-out curve for tooltips (13e6dc0)

### Tests

- **core:** Cover deleting a streaming conversation and a second summary (3b15439)

- **core:** Measure a long conversation through the store and worker (1d4e97b)

- **desktop:** Pin the settings file format byte for byte (6de8904)

- **desktop:** Gather main and chat view test modules at the end (85f0552)

- **desktop:** Build conversation fixtures from one shared envelope (d8f8a36)

## 0.1.0 (2026-11-09)

### Documentation

- Add readme, contributing guide, and privacy notice (84270ef)

- Describe the 0.1 features and correct privacy details (82777b7)

- **privacy:** Name titles alongside suggestions as requests without a Send (996aff0)

- **macos:** Describe captures of any display and document constants (ccf0113)

- Describe export v4, image replay and the RSA advisory (a632455)

- List the model catalog cache and drop window selection (7358b8c)

- Date the advisory note and trim restating comments (7057915)

- Say which export holds chat context and qualify the suggestion limit (f860f61)

- **core:** Describe schema 6 migration and guard its backfill (5ecf22c)

- Add a roadmap and explain why Halfstep exists (a316d6b)

### Features

- Add the halfstep desktop chat app (bef1c5a)

### Fixes

- **desktop:** Stop idle redraws when the outline rail is hidden (dc5a5b6)

- Send suggestions to the connection of the reply they follow (7675630)

- **providers:** Time out API model catalogs after 30 seconds (097ef78)

- Keep renamed conversations in history by counting messages (bf71df0)

- **desktop:** Keep code and user text verbatim during citation cleanup (f4af28b)

- **core:** Keep a steered batch together across interrupted summaries (1a3bb6a)

- **macos:** Give the keyboard back when the panel collapses (f77ea5f)

- **providers:** Keep the rotated refresh token when identity checks fail (462b9f5)

- **providers:** Lift the Claude reply cap and bound stalled streams (4c9fd5b)

- **export:** Write attachments as base64 and save off the UI thread (cef9f5b)

- **core:** Keep each conversation's latest update in the event queue (439d849)

- **settings:** Keep readable settings and a copy of an unreadable file (74ad223)

- **connections:** Keep a pending sign-in when Providers is reopened (2372276)

- **desktop:** Stop dictation out of sight and unstick panel states (a70a031)

- **core:** Keep a refused reply until it can be saved and redact withdrawn inputs (0c9eb53)

- **desktop:** Keep message actions and the outline reachable from the keyboard (7d85fc0)

- **core:** Leave queued inputs out of the title request (4801c11)

- **core:** Drop a withdrawn first input from the title and journal (8100a0c)

- **core:** End a summary when its last queued input is withdrawn (f943af6)

- **providers:** Give chatgpt streams the five-minute idle limit (56a6d62)

- **core:** Export attachment names and pdf page counts (def83ef)

- **core:** Check the context budget before reading image blobs (4f9b718)

- **desktop:** Stop dictation when conversations or context opens (31b69ef)

- **desktop:** Retry the denied screen capture after access is granted (3f32028)

- **macos:** Keep the permission guide card above the panel (a9d855a)

- **desktop:** Say why ask about screen did nothing while busy (35fd34b)

- **desktop:** Keep a ChatGPT sign-in going when settings closes (e15e7ae)

- **desktop:** Save edited instructions when the app quits (e3453d9)

- **desktop:** Stop waiting on credential work after 10 seconds at quit (9f0406c)

- **desktop:** Sync settings and model catalogs before replacing them (3f7d7e8)

- **desktop:** Name the PDF page the preview actually shows (0580b68)

- **desktop:** Let the conversation error line be dismissed (ba82860)

- **desktop:** Show the real version in settings and fix sign-in wording (431c154)

- **macos:** Name the permission guide's close button the same everywhere (eefc645)

- **core:** Keep the worker alive when shutdown cannot save (7b777c6)

- **desktop:** Retry the save on a second quit before closing (8798473)

- **desktop:** Focus the composer after opening a conversation (5672913)

- **desktop:** Save an edited chat context when quitting (1a50421)

- **core:** Keep withdrawn text out of the dequeue journal (6ec498f)

- **providers:** Sign out of ChatGPT before revoking the session (7af4753)

- **desktop:** Give each replacing write its own partial file (1f97c02)

- **desktop:** Show a failed quit save even from the menu bar (2d99f89)

- **desktop:** Name a saved export and a capture in progress (91d664b)

- **core:** Open even when one unfinished conversation is unreadable (6d595bd)

- **desktop:** Make quitting without saving an explicit choice (ba0813e)

- **desktop:** Resend a chat context edit only when it is unsaved (e37ec01)

- **desktop:** Keep unrelated errors when saving settings or quitting (86a48f5)

- **desktop:** Keep conversations usable around unreadable or deleted ones (4e1c19c)

- **desktop:** Retry a failed settings save and confirm it before quitting (b8090c3)

- **desktop:** Never drop a Context or Instructions edit too long to save (9dc72b6)

- **desktop:** Keep a refused Context edit when another conversation's opens (10637de)

- **desktop:** Say which edit stops Quit and clear the limit warning once it fits (200c3d8)

- Call the Providers tab by its name (ea589af)

- **desktop:** Keep a conversation with an unsaved Context edit in the list (2c67c32)

- **desktop:** Clear only the Instructions limit row when Quit refuses (d3deb1e)

- Keep a conversation with chat context but no messages in the list (c60872a)

- **desktop:** Keep other errors when Quit refuses an edit too long to save (108d560)

- **desktop:** Start a fresh conversation when the open one has chat context (06e859d)

- **desktop:** Strengthen the collapsed-panel hairline under Increase Contrast (8498940)

- **desktop:** Keep the conversation row's check clear of the scrollbar (f3a6b25)

### Maintenance

- Add license, editor settings, and ignore rules (eb0b2bf)

- Pin the rust toolchain and add mise tasks and changelog config (96602d6)

- Add macos check workflow and dependabot updates (fc3c697)

- **macos:** Add app bundle packaging and icon (aa2f651)

- Package with Xcode 26 and only outside pull requests (1e6389f)

- Keep only line tables for dependencies in dev builds (46b6bf8)

- **providers:** Use one reqwest with ring and the platform verifier (82536d7)

- Drop decorative tests and comments that restate the code (8658121)

- Package from a clean bundle and trim logging features (0918281)

- **desktop:** Drop comments that restate the code (5892ccc)

- Share one release build between build and package (fee3f09)

- Drop restating comments and move two docs to their functions (8bede17)

- **desktop:** Trim two message layout comments (957708f)

- Correct the UI kit doc and drop three restating comments (e462d0f)

- Keep line tables only for dev and test builds (9b7d45d)

- Correct the panel anchoring doc and trim CI and comment duplicates (f69ec64)

- **desktop:** Drop a comment that restates the row padding (2c4f3ed)

- Run on pull requests, tags and manual dispatch, not every push to main (00c6cb3)

- **changelog:** Skip the two commits emptied by the skills history rewrite (628e67f)

### Performance

- **desktop:** Stop recounting context and previews on every frame (b40070b)

- **desktop:** Read a message's text when copy is clicked (6ad7cb9)

- **desktop:** Save settings and model catalogs off the UI thread (a8106fb)

### Refactoring

- **macos:** Delete the unused panel geometry probe and exports (20a772b)

- **core:** Use std char-boundary helpers and drop futures-core (94f0904)

- **macos:** Share one sRGB bitmap context for captures and PDFs (aa6e0e9)

- **providers:** Look up catalog entries in one place (d994099)

### Tests

- **core:** Wait on a queued request instead of a sleep for titles (dc1657b)

- **providers:** Cover ChatGPT token renewal against a loopback server (ddd888c)

- **desktop:** Check icons in every module that names one (3f6aacc)

- **desktop:** Check a failed replacing write cleans up (0e4a83b)
