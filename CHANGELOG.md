# Changelog

Generated from [Conventional Commits](https://www.conventionalcommits.org/).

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
