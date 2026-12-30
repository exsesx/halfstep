# Privacy and data handling

Halfstep keeps conversation history on this Mac. Sending a message shares the
conversation context with the provider and account selected beside the composer.
Local storage does not make cloud inference local or end-to-end encrypted.

## What is stored

- Conversations, accepted inputs, attached images, partial replies, corrections, pinned context,
  and each conversation's chat context are stored in `~/Library/Application Support/Halfstep/conversations.sqlite3`.
  History remains until you delete it. The SQLite database is not encrypted by
  Halfstep; local account permissions and any disk encryption you enable provide
  the device's storage protection.
- API keys and ChatGPT access, refresh, and identity tokens are stored in macOS
  Keychain under Halfstep's own service. Halfstep does not import Codex or Claude
  credentials. Settings and conversation storage do not contain these credentials.
- Appearance, behavior, selected account/model identifiers, and your standing
  instructions are stored in `settings.json` beside the conversation database.
  If settings cannot be parsed or validated, the original bytes are copied to
  `settings.json.unreadable`. Halfstep keeps that copy, because after settings are
  saved again it is the only record of your original values; delete it yourself
  once you no longer need it. If your choice for **Zero data retention on
  OpenRouter** cannot be read, Halfstep turns it on and says so.
- Loaded model lists, each with the account it came from but no credentials, are
  kept in `model-catalogs.json` there, so the model menu fills before a refresh.
- An empty `instance.lock` file in the same directory keeps two Halfstep processes
  from using the application data at once. It remains after quitting and contains
  no conversation or account data.
- Copy and export actions put the chosen text, Markdown or JSON on the system
  clipboard. Other clipboard tools may retain it independently of Halfstep. Export's
  Save writes one file, only where you choose in the macOS save panel.

Deleting a conversation removes its live snapshot, image payloads, and journal records. It does
not promise forensic erasure of SQLite free pages, WAL files, backups, or copies
you exported. Editing a queued message, replacing chat context, updating or removing
a pin, or changing a conversation title removes the earlier text from the journal
and new JSON exports. Changing a pin or title leaves the original messages intact.
These changes have the same forensic erasure limits as deletion.

New JSON exports also omit old pin text and titles superseded in earlier builds.
Those older journal entries can still contain the text on disk until the same pin
or title changes again or you delete the conversation.

Signing out removes the selected local credential and,
for ChatGPT, the stored account identity along with its tokens, then attempts
provider revocation; a failed revocation is reported.

## Network and screen access

Opening saved chats does not start inference. Sign-in, model discovery, credential
actions, and sending a message are explicit actions. A request contains the
executed conversation history and protected working context needed for the reply.
Your **Instructions** (Settings) are sent at the start of every reply in every
conversation, and a conversation's **chat context** (its context view) at the start
of every reply in that conversation; each is at most 32 KB. JSON exports include
the chat context, not the instructions; Markdown exports hold the transcript only.
Use the context view to inspect the stored request manifest. Switching providers
is explicit; failures never silently fall back to a paid API.

Signing in to ChatGPT again while an account is still saved can include that
account's email as `login_hint` in the browser's authorization URL. The sign-in
service receives it, and the browser may retain the URL in its history. Signing out
removes that saved identity and its tokens. A random installation ID, which names
this Mac to the sign-in service and identifies no person, stays in Keychain.

Two features start requests without a Send: next-message suggestions and
conversation titles, both described below.

**Suggest my next message** (Settings, off by default). After a reply, Halfstep
waits until the conversation is visible and the composer is free. It sends
text from up to eight recent messages (about 12 KB in total), up to 3 KB of the
latest summary, and your current instructions and chat context in full. The
request uses the account that answered, even if you pick a different model next.
**Fast model** can fall back to the model that replied. **Same as chat** uses it
directly.

Turning off suggestions, disabling that provider or changing its API key cancels
pending suggestions. This cannot recall data already sent. Halfstep keeps
suggestions only in memory. Opening a saved conversation alone never requests one.

**Conversation titles.** After the first reply, Halfstep asks a fast model on
the same account for a short title. If a fast model is unavailable, it can use
the model that replied. The request includes text from up to four opening
messages. It leaves out queued inputs, your instructions and chat context.
Renaming a conversation prevents automatic title changes.

Both features send the names of attached text files and counts of images and
PDFs. They leave out the attachments themselves.

Removing or replacing an API key prevents automatic titles and suggestions for
earlier replies from using the new key, including on retries. When **Regenerate
title** starts a new request, it uses the provider of the latest reply attempt
and its **currently saved API key**, which can belong to a different account.
For ChatGPT it uses the account selected for that reply.

**Search the web** (Settings, off by default) lets replies on ChatGPT, OpenAI,
Anthropic and Gemini connections use the provider's own web search and page reading.
OpenRouter replies never do. While it is on, the provider decides during a reply
whether to search, sends the search queries to its search service, and opens pages
itself: the site sees the provider's request, not this Mac's, and the provider
receives the queries, the addresses and the page text under that account's data
policy. Claude can open a page only if its address appeared in your message or in
an earlier search or page result, at most three searches and three pages per
reply. API searches are billed by the provider (about $10 per 1,000 on OpenAI and
Anthropic; Gemini includes a free monthly allowance and then about $14 per 1,000 on
Gemini 3 and newer models); ChatGPT plan searches use the plan. Halfstep shows each search or page
while it runs, and keeps the reply's text, its source links and the list of cited
pages; search results and page text are not stored or sent again, so a follow-up
question may search again. Summaries and next-message suggestions never search.
Halfstep itself still requests no page, and a source opens in your browser only
when you click it. To show a cited site's icon, Halfstep asks DuckDuckGo's icon
service (`icons.duckduckgo.com`) for it by host name, once per site per run, when a
reply with sources is drawn. Only hosts in that reply's provider-reported sources
are eligible, not arbitrary links in the reply text. DuckDuckGo receives the host
name, not the page address, and sees this Mac's address; the cited site is never
contacted. Local and IP-address hosts and hosts with private suffixes (including
`.lan`, `.home`, `.corp`, `.intranet`, `.private`, and `.internal`) are never sent.
Icons are kept in memory only, and a site without one shows a neutral globe.

Replies ask the provider to cache the conversation so the next reply can reuse it.
Anthropic requests carry a 5-minute cache marker. OpenRouter requests carry an
ephemeral cache marker except for model IDs starting with `openai/`, `deepseek/`,
`x-ai/`, or `groq/`, whose upstreams cache automatically. OpenAI API requests carry
the conversation's random ID as `prompt_cache_key`, while ChatGPT and Gemini cache
implicitly without extra request fields. Cache retention follows the provider's
policy. Summaries, suggestions and titles do not request caching, but an upstream
may still cache automatically.

ChatGPT, OpenAI API, and Gemini Interactions API requests use `store: false`, for
replies, titles, summaries and suggestions alike. This is a request setting, not a
promise about all provider-side logging or retention. Provider terms and account
controls still apply. OpenAI API, Anthropic, Gemini, and OpenRouter credentials use
their own billing and data policies, separately from a ChatGPT plan.

**Zero data retention on OpenRouter** (Settings > Advanced, off by default) limits
routing for replies, titles, summaries and suggestions. Halfstep asks OpenRouter
for providers listed as zero data retention that do not collect prompts
(`provider.zdr: true` and `provider.data_collection: "deny"`). If none can serve
the model, the request fails. Automatic titles and suggestions can fail quietly.
Automatic retries on another model keep the original request's retention setting.
Choosing **Resume** sends a new request using your current settings.
When the switch is off, Halfstep omits both fields and your account settings apply.

OpenRouter may still use providers that keep data for safety checks. To exclude
them, choose **ZDR only** in your OpenRouter privacy settings. Providers may cache
prompts in memory. The switch does not change what OpenRouter itself records.

OpenAI and Anthropic offer zero data retention for API keys only through an
agreement with your organization. Halfstep cannot turn it on or check it. Without
one, `store: false` does not stop OpenAI from keeping API data for abuse
monitoring for up to 30 days by default. Check your agreement for coverage of
web search, web fetch and prompt caching. ChatGPT sign-in follows your plan's terms instead.

Screen capture is an explicit one-shot action. It excludes Halfstep from its own
capture and encodes a JPEG in memory, with a maximum 2576-pixel long edge and 5 MiB
payload. The draft shows a preview and Remove control. Capturing alone does not
send anything; Send stores the image with the message and includes it in the
selected provider's request. Accepted images stay stored until the conversation
is deleted, and are sent with later replies until a context summary covers them. Draft images are not saved across quit.
An image keeps the name it was attached with (its file name, "Screenshot" for a
capture, or "Image" for a paste) in the local conversation; providers receive only
the image itself.

When you attach a PDF (up to 20 MB and 100 pages), Halfstep sends it to the provider
you chose, just like an image. Its file name stays on your Mac, and the provider
receives it as `document.pdf`. On OpenRouter, if the model you chose can't read PDFs
itself, OpenRouter converts the PDF with Mistral OCR before passing it on. Mistral
then processes the document's contents, and OpenRouter bills a small per-page fee to
your account. If you enable **Zero data retention on OpenRouter**, Halfstep requests
native PDF processing instead. A model that cannot read the PDF itself fails.

A long paste or an attached text file becomes a card in the draft. Its text is sent
as part of the message, wrapped with the name it was attached under (the file name,
or "Pasted text"), so unlike image and PDF names, a text attachment's name reaches
the provider.

The optional Ask about screen shortcut is unset by default. Pressing it is the other
explicit capture action: it captures the display under the pointer once, with
Halfstep's windows left out, and attaches it to the draft like the capture button
does. Nothing is sent until you send the message. Halfstep has no
system-audio, ambient-sensing, or continuous screen-capture feature.

Dictation is the only microphone use. The microphone is open only from pressing the
composer's microphone button until you press it again, edit or send the text,
collapse the panel, open Settings, or an error ends the session. Speech is recognized by macOS on this Mac: the request requires on-device
recognition, so audio is not sent to Apple or any other server. Audio is passed
straight to the recognizer and never written to disk; only the resulting text lands
in the composer, and it is sent only when you send the message. macOS asks for
Microphone and Speech Recognition access on first use.

Hide from screen sharing is on by default: Halfstep's windows ask macOS to leave them
out of screen sharing, demos, recordings and screenshots taken by other apps so personal
chats do not appear on shared screens. This is best effort, since an app that captures
the screen can ignore the request, so it cannot guarantee its windows stay out of
another application's screen recording. The optional Keep the standard pointer setting
(Settings > Advanced) keeps the arrow cursor over Halfstep to avoid cursor shape changes
during screen shares and recordings.

Image previews remain inside Halfstep. They do not open Quick Look or create a
temporary screenshot file for an external viewer.

Markdown links open only HTTP or HTTPS destinations after you click them. The app
does not provide a network client for remote Markdown images, so replies cannot
silently load a remote tracking image. Attached-image previews use only local bytes.

Failure diagnostics contain only categories and allowlisted technical metadata,
such as HTTP status, a Keychain status number, or a JSON error position. Halfstep
does not log error messages, response bodies, URLs, credentials, or prompts through
this channel. Each finished reply also logs its token counts (input, cached input,
cache writes, output) and nothing else. The desktop accepts only its exact
diagnostics target at info level or above, ignores `RUST_LOG`, and excludes
surrounding span data so dependency request tracing cannot print conversation
content. These diagnostics go to stderr;
Halfstep adds no telemetry upload or automatic log-file retention.

## Verification and limits

The implementation has offline tests for OAuth state, PKCE/OIDC identity checks,
stream failures, credential separation, and durable interruption/recovery. A live
ChatGPT sign-in, model catalog, and short response were verified during development
on November 1, 2026. Other providers, live token renewal/revocation, and a full
network-traffic audit remain unverified.

This is a development build, not a security certification. As of 0.2.7
(December 2026), `cargo audit` reports one open vulnerability advisory
(RUSTSEC-2023-0071, RSA private-key timing) in a transitive dependency (`rsa` via
`openidconnect`); Halfstep's production code uses that crate only for public
signature verification, and the timing attack requires private-key operations (unit
tests generate an ephemeral in-memory key only for offline token fixtures).
