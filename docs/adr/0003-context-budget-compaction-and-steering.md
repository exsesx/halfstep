# 0003: Context budget, compaction, and queue steering

Status: Accepted

## Context

Conversations have explicit user-controlled queues, steering, pins, attachments, and automatic summarization when history approaches a model's context window. Every edge case between stopping, steering, editing, holding, and compacting must keep the transcript and provider requests deterministic.

## Decisions

### Context assembly
- **Retired correction records** (`crates/halfstep-core/src/context.rs`): `WorkingStateKind::Correction` records from older builds remain loadable for compatibility but are not sent as working state; their text is already present as ordinary user history.
- **Pin deduplication** (`crates/halfstep-core/src/context.rs`): Duplicate pins with identical text (such as a message pinned twice by an older build) are sent once.
- **Resuming partial vs. empty attempts** (`crates/halfstep-core/src/context.rs`): Only an unfinished attempt that produced non-empty text is continued with the trailing continuation note; an empty attempt is retried cleanly without a continuation note.
- **Suggestion prompts and attached text** (`crates/halfstep-core/src/suggestion.rs`): Next-message suggestion requests name attached text files rather than quoting them, because the user's typed words carry the intent.
- **Batch-level budget check** (`crates/halfstep-core/src/worker.rs`): Inputs and attachments in the current batch are checked against the budget before compaction runs, because summarizing earlier history cannot make room for what the current batch itself carries.

### Compaction lifecycle
- **Boundary validation** (`crates/halfstep-core/src/context.rs`): A saved compaction whose `through_run` is missing cannot mark a valid history boundary and is skipped.
- **Stopping and resuming compaction** (`crates/halfstep-core/src/worker.rs`): An unfinished summary is never saved; recovery clears `compacting` and Resume writes it again. Removing the last waiting input also cancels an in-flight summary because a summary only exists to make room for inputs after it.
- **Early stop on oversized summaries** (`crates/halfstep-core/src/worker.rs`): Once streamed summary text exceeds `compaction::summary_limit`, the worker finishes compaction immediately rather than waiting for tokens that `bounded_summary` would discard.

### Single active run, queue, holds, and steering
- **One active run across the engine** (`crates/halfstep-core/src/worker.rs`): Submitting in a conversation stops any other active conversation; if a newly eligible conversation cannot start because another is currently replying, it pauses instead of starting automatically later.
- **Steer vs. queue semantics** (`crates/halfstep-core/src/worker.rs`): After a stop or failure, a queued send joins the unfinished turn like a steer so the stopped input never runs separately behind it. Steering an idle conversation behaves like a normal send, and steering during compaction lets compaction finish and then answers through the steered input. Once a run starts, `Run::inputs` owns the steered batch and `steered_through` is cleared so retries read the batch from the run.
- **Clearing pause and error on empty queue** (`crates/halfstep-core/src/worker.rs`): Withdrawing the last waiting input clears `paused` and any failure because nothing remains to pause or retry.
- **Editing holds** (`crates/halfstep-core/src/worker.rs`): Moving a hold to another input wakes the previously held input if it is now free to run; saving an edited queued input releases its hold so dispatch continues with the updated text.
- **Transcript placement fast path** (`crates/halfstep-core/src/worker.rs`): `place_new_inputs` skips vector movement when the new input is already at the end of the transcript (the common case).
