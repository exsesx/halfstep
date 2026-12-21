# Roadmap

Halfstep is meant to stay small: a chat panel you summon, ask, and dismiss, with
conversations that stay on your Mac. This page lists where it is heading. It is a
plan, not a promise. Items move between releases, and some will be dropped.

## 0.1

- Summoned panel with a collapsed overlay, a menu bar item, and global shortcuts.
- ChatGPT sign-in, or OpenAI, Anthropic and OpenRouter API keys.
- Durable local conversations with titles, automatic summaries of long chats,
  export, and a context view showing what each reply sends.
- Standing instructions for every reply and a chat context per conversation.
- Screenshots, Ask about screen, images, PDFs and long text as attachments.
- On-device dictation, optional web search, fast mode, and next-message
  suggestions.

## 0.2 (current)

- Faster long conversations: sending, opening and streaming stay quick with
  hundreds of turns, and images and PDF pages no longer pile up in memory.
- New models, such as Claude Fable 5.2, work as soon as your provider lists them,
  with their real context and output limits.
- A reply keeps running while you look at or start another conversation, and a
  message sent after Stop is answered together with the stopped turn.
- Keyboard: Escape closes Settings or collapses the panel, Cmd-N starts a
  conversation, Cmd-Y opens Conversations, and Cmd-, toggles Settings.
- Clearer provider status and errors; saving an API key loads its models.
- Privacy: site icons only for cited sources, no earlier copies kept when you edit
  a queued message or chat context, and signing out removes the saved account.
- Reliability fixes from the 0.1 review.
- 0.2.1: an option to hide the menu bar item for a cleaner menu bar when you open
  Halfstep by shortcut, and a Quit button in Settings.
- 0.2.2: the Ask about screen shortcut attaches the screenshot to the draft and
  sends nothing, so you can add several and write your own question.
- 0.2.3: choose how hard a model thinks from the model menu, per model, with the
  level shown beside the model name.
- 0.2.4: fixes from a review of the whole app. Search in Conversations filters the
  list, an edited queued message is kept when you leave it, PDF previews are sharp,
  a declined sign-in ends at once, and a file too large for the model says so.
- 0.2.5: Gemini API key support, including model discovery, thinking levels, PDFs,
  and web search.
- 0.2.6: architecture decision records, inline comment ratchet, and `mise run start`.
- 0.2.7: link URL previews on hover, stable accessibility identifiers, selectable
  metadata labels, and native toast notifications via GPUI Kit 1.1.

## 0.3 (next)

- Zero data retention on OpenRouter, and clear guidance for OpenAI, Anthropic, and
  Gemini accounts that have a retention agreement.
- Inline charts and boxes in replies.
- Conversation actions (rename, regenerate title, delete) reachable without a
  right-click.
- Rename a conversation by asking for it in chat.

## Later

Ideas we want but have not scheduled:

- Retry a reply, retry with another model, and edit and resend a message.
- Replies in several conversations at the same time, so sending in one no longer
  stops a reply still running in another.
- Full-text search across conversations.
- Fork a conversation into a new one that keeps its context, instructions and
  history.
- Profiles: saved presets of instructions and model.
- Attach a folder as context.
- Notarized builds and automatic updates.
- Local models through Ollama, then LM Studio.
- Tools, designed carefully before any are built.
- Typed commands in the composer, as a proposal first.
- Skills, slash commands and connectors: teach Halfstep about your apps, call a
  skill by name, and connect accounts such as email so replies can use them.
- Halfstep from your phone: ask from an iPhone or a browser and see the same
  conversation on your Mac.
- Running in a workspace folder with agents.
- Asking about selected text or the clipboard.
