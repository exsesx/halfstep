# Halfstep

A small, summoned chat companion for macOS, built in Rust with GPUI Kit.

**Status: early development.** Halfstep combines a native macOS shell with durable
local conversations and explicit provider connections. ChatGPT sign-in is the
default; OpenAI, Anthropic, Gemini, and OpenRouter API keys are supported as
explicit alternatives. Provider wire contracts are tested offline; API-key
connections still rely on manual end-to-end verification with your own credentials.

## Why Halfstep

Halfstep started after using floating AI overlays that answered one question at a
time. They were handy for a quick lookup, but they were not a harness around the
model: every request was fire and forget, with no thread memory and no awareness of
what came before. The forgetting was the worst part.

Halfstep is built the other way around. Every conversation is a thread that
remembers. History stays on your Mac, long chats are summarized instead of
dropped, your standing instructions and each conversation's context go with every
reply, and you can pick any conversation back up later.

## Run

Development currently targets Apple Silicon with macOS 15 or later. Install Xcode
with its command-line tools and Rust 1.99 or later through rustup. The repository uses
the stable Rust toolchain and resolves dependencies through `Cargo.lock`.

```sh
cargo run --locked -p halfstep
```

Running from `cargo run` launches without an `.app` bundle `Info.plist`, so macOS
Screen Recording, Microphone, and Speech Recognition prompts behave best when
packaged with `mise run package`.

Use **Collapse** to keep a small draggable overlay on screen. Click the overlay to
reopen the conversation. Halfstep has no Dock icon or application menu; its menu bar
item opens the panel, Settings, and Quit. A global toggle shortcut can be configured
and is unset by default. **Hide from the menu bar**, off by default, removes that icon for a cleaner menu bar;
open Halfstep with a shortcut or by launching it again, and quit from Settings >
General.

Settings has General, Chat, Shortcuts, Providers, Advanced and About tabs. They cover
appearance, density, 50–100% window opacity, which key sends, key labels, standing
instructions sent with every reply, web search, the global shortcuts, when long
conversations are summarized, and zero data retention on OpenRouter. Preferences save in
`~/Library/Application Support/Halfstep/settings.json`.

The panel uses native Liquid Glass on macOS 26 and later, with native vibrancy on
older supported versions. The material follows the selected appearance and respects
Reduce Transparency and Increase Contrast. **Hide from screen sharing**, on by
default, asks macOS to keep Halfstep's windows out of screen shares, demos, and
recordings so personal chats do not appear on shared screens. This is best effort:
other screen-capture apps can ignore macOS window-sharing exclusion, so Halfstep
cannot guarantee its windows stay out of third-party recordings.

Open **Settings > Providers**, connect the provider you want, load its models, and
select one before sending. API credentials stay in macOS Keychain. Nothing silently
falls back to a separately billed API. The lightning button beside the model turns
on the provider's faster, pricier mode for models that offer one.

Conversations stay on this Mac until you delete them. Each gets a short title written
by a fast model after the first reply; you can regenerate or rename it. Stop pauses
unfinished work. While a reply runs, Queue sends a message after it, and Steer stops
it and answers your message next, together with the one it interrupted; anything
else queued keeps its turn. Settings chooses which one the send key does; the
alternate chord does the other, as the hint under the composer shows. Resume and both
modes preserve the actual conversation rather than starting unrelated prompts.

Images attach by drop, paste or Finder copy, PDFs up to 20 MB and 100 pages go to
every provider, and a long paste or text file becomes a card sent with the message.
The microphone button dictates into the composer with on-device speech recognition.
**Search the web**, off by default, lets replies use the provider's own search and page
reading, with sources shown as citations.

**Suggest my next message**, off by default in Settings, shows a guess at your
next message in the empty composer after each reply; Tab fills it in without
sending. It uses the fast model on the chat model's connection (Claude Haiku 5.5,
GPT-6 Luna, or Gemini Flash-Lite) unless you choose the chat model itself.

Code blocks have Copy and wrap/unwrap controls. Mermaid diagrams and
[charts and cards](#charts-and-cards-in-replies) appear directly in the panel.
History, Markdown or JSON export, deletion, and a context inspector are available
from the conversation view; the inspector also holds the conversation's
chat context, sent with every reply in it. Context follows the selected model's context
window and is shown in estimated tokens by a small ring below the composer. When a
conversation reaches the summary threshold (90% of the window by default), the
selected model summarizes the earliest exchanges and the conversation continues; the
original messages stay in history and exports.

Screenshot capture runs only when clicked; macOS may ask for Screen Recording
permission. The image stays in the draft for preview or removal. Send saves the
attachment with the conversation and sends it to the selected provider.
An optional **Ask about screen** shortcut (Settings, unset by default) works from any
app: it attaches a capture of the display under the pointer to the draft and changes
nothing else, so the app you are using keeps focus. Press it again to add another
screenshot, then open Halfstep and write what you want to know.

### Charts and cards in replies

Ask the model to put one JSON object in a `ui` code block. Give it an example in
your message or standing instructions, since Halfstep doesn't add this format to
prompts automatically. For example, to compare daily totals:

````markdown
```ui
{"type": "bar", "title": "Commits", "data": [{"label": "Mon", "value": 4}, {"label": "Tue", "value": 7}]}
```
````

| `type` | Fields |
| --- | --- |
| `bar`, `line`, `pie` | `data`: objects with a `label` and numeric `value` |
| `stacked_bar` | `series`: names; `data`: objects with a `label` and a `values` array in series order |
| `stats` | `items`: objects with a `label`, `value` and optional `note` |
| `table` | `columns`: names; `rows`: arrays with one cell per column |
| `key_value` | `items`: objects with a `label` and `value` |
| `callout` | `text`; optional `tone`: `info` (default), `success`, `warning` or `error` |

Every type accepts an optional `title`. Use plain text for labels and notes, and
text or numbers for stats, table cells and key-value pairs. A line needs at least
two points. Pie and stacked bars take nonnegative values, and a pie needs a positive
total. Halfstep displays up to 50 items, 8 slices or series, and 6 columns per block.

Titles, labels and column names fit on one line of up to 120 characters. Other
text can span lines and contain up to 2,000 characters. Nonzero numbers must have
an absolute value between `1e-12` and `9007199254740991`. For precise decimal
values in cards or tables, use strings to avoid rounding.

Use **Show source** to inspect the JSON. Invalid or unsupported blocks, including
those with unknown fields or more than 32 KiB of JSON, stay visible as code.

## Develop

With [mise](https://mise.jdx.dev/) installed:

```sh
mise run check
mise run package
mise run changelog
```

`check` runs formatting checks, comment policy checks, Clippy, tests, and documentation checks.
`package` creates a development bundle at `dist/Halfstep.app` and
`dist/Halfstep-macos-arm64.zip`. It signs with `HALFSTEP_CODESIGN_IDENTITY`, or with
the keychain's only Apple Development identity, so Keychain and Screen Recording keep
trusting the app across rebuilds; otherwise it falls back to ad-hoc signing and warns.
It is not a notarized distribution build.
`changelog` previews release notes generated from Conventional Commits.

Packaging compiles the editable `packaging/macos/Halfstep.icon` with Apple's
`actool`, producing modern light/dark icon assets and a legacy `.icns` fallback.
Packaging needs Xcode 26 or later, for Icon Composer support.

See [CONTRIBUTING.md](CONTRIBUTING.md) for all tasks and the release workflow.

## Current scope

- **Continue with ChatGPT** uses OpenAI's documented public sign-in flow.
- OpenAI, Anthropic, Gemini, and OpenRouter use Rig 0.46.0 with explicit API credentials.
- A Rust session actor and SQLite own accepted input, queue, and history.
- Explicit screenshots attach to the next message with preview and removal before Send.
- Dictation is the only audio input. System audio, ambient sensing, recall of
  summarized messages, and distribution updates are not implemented. See the
  [roadmap](ROADMAP.md) for what is planned.

See [privacy and data handling](PRIVACY.md) for what is stored locally and what
leaves the Mac. Architecture is documented in each crate's rustdoc: run
`cargo doc --no-deps --open` for the chat engine (`halfstep-core`), the native shell and screen
capture (`halfstep-macos`), and provider connections (`halfstep-providers`).

## License

Halfstep is licensed under [Apache-2.0](LICENSE). Its dependencies keep their own
licenses; see [third-party notices](THIRD_PARTY_NOTICES.md).
