---
name: clarp-goal
description: Own a durable outcome across turns with acceptance criteria, explicit limits, an adaptive working plan, evidence and reliable continuation. Use for substantial authorized work, recovery, or progress that must survive interruptions.
---

# Clarp Goal

Use `clarp-goal` as the single lifecycle entry point. This upgrades the existing
task-plan artifact; `clarp-agent-tasks` and `clarp-tasks` remain compatibility
routes. A goal is the outcome commitment. Its plan is your current strategy.
The native provider's goal loop is a separate execution capability, not the
Host commitment. Host recovery yields while a native goal owns continuation.

Verify your session/native binding using `clarp-sessions` before creating work.
State the authorized outcome, evidence needed to establish it, explicit limits,
and a useful initial strategy. Choose steps, collaborators and timing yourself.
Do not turn an interactive HTML planning proposal into execution authorization.

```sh
clarp-goal create SESSION ALIAS "Outcome" \
  '[{"id":"probe","title":"Probe the actual behavior"}]' \
  '{"outcome":"Deliver the requested outcome","criteria":["Observable acceptance result"],"limits":"No publication","enroll":true}'
clarp-goal list SESSION
clarp-goal get RETURNED_PLAN_ID
```

Keep the returned plan ID and revision; aliases are not global identifiers.
Creating another commitment does not cancel this one. Explicitly select the
intended goal for every change. Conflicts require reloading and reassessing;
never blindly retry with a newer revision.

```sh
clarp-goal step PLAN_ID REVISION probe in_progress
clarp-goal checkpoint PLAN_ID REVISION \
  '{"progress":"Probe found an existing path","next_work":"Inspect the new results and choose the next action","continuation":{"kind":"timer","due_at":EPOCH_MILLISECONDS}}'
clarp-goal replan PLAN_ID REVISION \
  '{"reason":"Existing path makes the first approach unnecessary","steps":[{"id":"reuse","title":"Validate and reuse the existing path"}]}'
```

Replan freely within scope: add, split, reorder, replace or retire methods.
Retired work remains visible with its reason and is never counted accomplished.
Required skipped/deferred work still needs resolution. Original acceptance
criteria remain intact even when the method changes. Record meaningful changes,
not every tool call. Wake prompts carry the current checkpoint as provisional
context: reassess fresh conditions rather than mechanically replaying old text.

Checkpoint, criterion evidence and a wake/dependency are persisted together:

```sh
clarp-goal checkpoint PLAN_ID REVISION \
  '{"progress":"Build launched","next_work":"Inspect its result","continuation":{"kind":"dependency","key":"build-unique-id","reason":"Waiting for build","due_at":TIMEOUT_EPOCH_MILLISECONDS}}'
clarp-goal dependency PLAN_ID REVISION \
  '{"key":"build-unique-id","outcome":"succeeded","evidence":"Exact build result/log path"}'
# Use outcome "failed" for an actual failure; never invent success after timeout.
```

A goal carries one wake, and a checkpoint never drops a dependency it is still
waiting for as a side effect. While `continuation.state` is `waiting` (a job, a
peer request or another dependency is pending):

- A checkpoint with no `continuation` saves your progress, next work and
  evidence and leaves the wake exactly as it is. This is the routine progress
  checkpoint; write it freely while a job runs.
- A checkpoint with a timer continuation is refused, and the error names the
  dependency (and job) it would have replaced. Nothing is saved, not the
  progress, evidence or documents either; send it again without `continuation`.
  This also happens when the job has already ended but the Host has not
  recorded that yet because you were busy: the goal still reads `waiting`.
  Omit `continuation` and its result still arrives as your next wake, or use
  `"replace_dependency": true` if you have read the result yourself.
- To be woken before the dependency ends, send the same dependency again (same
  `key`, same `job_handle`) with an earlier `due_at`. That wake tells you the job
  was still running and is no longer awaited: name it again in the checkpoint
  you write then, or its end wakes nobody.
- To stop waiting on purpose, say so: a different dependency replaces it, or a
  timer with `"replace_dependency": true`. The ledger records
  `dependency_replaced` with the key and job that were dropped.
- A `blocked` continuation holds the dependency: `resume` waits for it again
  and delivers a result that arrived meanwhile. While it is held, a checkpoint
  without `continuation` leaves the goal blocked: nothing wakes you, not even
  the job's end, until the goal is resumed.

With no dependency pending, a checkpoint without `continuation` schedules a wake
two minutes later, as before. That includes a goal you blocked with a `blocked`
continuation and no dependency: a bare checkpoint ends the blocker.

Track detached workers (including systemd/nohup and watchers) with
[clarp-background-jobs](../clarp-background-jobs/SKILL.md), so purpose, status,
output and cancellation remain visible while this goal waits.

A worker must retain the goal identity/revision and unique dependency key. A stale
callback is rejected; reload to reconcile it rather than overriding a newer plan.
A lost callback times out into owner reconciliation. Scheduling is not delivery:
inspect continuation state/history for the admission receipt, failures and retry
state. A running checklist row alone is not a live process.

The Host records, once per wake, what became of one that did not complete:
`wake_undelivered` when it never started (it was refused, its backend failed to
start, or its queued row was retired) and `wake_failed` when its turn started
and then failed. `continuation.reason` then reads "Wake did not start: ..." or
"Wake started and failed: ...", with the attempt and the time of the next try.
The wake is sent again on a growing backoff: 2, 4, 8, 16 and 32 minutes, then
hourly.

- Failures count against the goal's recovery limit (default 5). Five wakes that
  fail at once use it up in about an hour; then `continuation.state` is
  `attention`, names the last failure, and nothing more wakes you until you
  checkpoint or the goal is resumed. Nothing notifies the user of that state.
- Failures only a person can clear count too, and the `attention` reason says
  what to do: sign in again; switch account or model when the plan lacks the
  model; pay, raise the limit or pick another model or account when credits,
  billing, a spending limit or a trial are the cause.
- A wake that fails only because no account has usage left until its window
  resets does not count. The reason says "no account with usage", quotes the
  provider's own words when the wake got far enough to hear them, and gives the
  next try as HH:MM in the Host's local time; the Host keeps trying.
- Whatever the reason, a goal none of whose wakes has completed for 8 days
  goes to `attention`, and the reason names the last failure. Only a wake that
  runs to its end, a checkpoint or a resume ends that count.

```sh
clarp-goal checkpoint PLAN_ID REVISION \
  '{"progress":"All acceptance checks passed","next_work":"Close with evidence","evidence":{"criterion-1":"Exact probe result"}}'
clarp-goal complete PLAN_ID REVISION
clarp-goal pause PLAN_ID REVISION '{"reason":"User paused this goal"}'
clarp-goal resume PLAN_ID REVISION '{"reason":"User explicitly resumed this goal"}'
clarp-goal cancel PLAN_ID REVISION '{"reason":"User cancelled the outcome"}'
```

Completion requires evidence for every criterion and resolution of required work;
a final answer or all-terminal checklist is insufficient. Preserve the original
goal when answering side questions. Respect explicit stops and pending approvals;
never self-approve or resume user-paused work without renewed authorization.
Recovery uses bounded backoff and stops for attention when its configured attempt
budget is exhausted. Choose explicit blockers or agent-authored timer/event waits
when appropriate; no fixed self-prompt cadence is required.

Historical plans remain readable and unenrolled. For an unfinished historical
plan, explicitly `enroll PLAN_ID REVISION JSON_GOAL` with the actual outcome,
criteria, limits and `enroll:true`; do not infer missing evidence or mass-enroll
old commitments. On an older Host without `clarp-goal`, use `clarp-tasks` plus
`clarp-self-prompt`/background jobs and retain honest checkpoints until upgraded.

## Subgoals and the ledger

Give a goal explicit subgoals when the outcome has parts with their own reason and
evidence. They are retired, never deleted, and each change needs the subgoal's
current revision:

```sh
clarp-goal subgoal PLAN_ID add \
  '{"subgoal_id":"phone","title":"Works on the user'\''s phone","intent":"The original acceptance","criteria":["Real events from user testing"]}'
clarp-goal subgoal PLAN_ID update \
  '{"subgoal_id":"phone","expected_revision":1,"fields":{"current_action":"Waiting for build 2741"},"reason":"Install not verified"}'
clarp-goal ledger PLAN_ID
```

Every goal change you make is also kept in the append-only ledger with its
reason and the state before and after; `ledger` reads it. If a bookkeeping
delegate keeps your books (`clarp-goal-bookkeeping`), its observations and
claims appear there too, marked as its own; they never complete or change your goal.
While a delegate keeps your books, the Host accepts changes to your goals only from
your own turn (its Clarp identity), the apps, or verified peers, so run
`clarp-goal` from your turn or a worker it launched.

## Working context belongs to the goal

Keep evolving instructions, architecture reasoning, constraints and next-slice
findings in named Markdown documents or JSON records. Their internal structure
is yours; no fixed outline or database migration is needed.

```sh
clarp-goal document PLAN_ID PLAN_REVISION \
  '{"name":"working-notes.md","format":"markdown","content":"# Current reasoning\nReassess the latest probe; do not redo completed work.","document_revision":0,"reason":"Initial findings"}'
clarp-goal read PLAN_ID working-notes.md
# Read a historical document revision:
clarp-goal read PLAN_ID working-notes.md 1
```

A `clarp-goal` argument that is exactly `-` means standard input, whichever
argument it is: the tool reads what is piped into it in its place (one `-` per
call; `... | clarp-goal document PLAN_ID PLAN_REVISION -`). Pipe a JSON body
that may pass 100 KiB this way, because one argument holds at most 128 KiB. A
text of exactly `-` (a step's detail, say) can therefore no longer be passed as
an argument. Still keep `progress` and `next_work` short and put the history in a
document like this one.

For JSON, use `format:"json"` and put any JSON value in `content`.
`document_revision:0` creates; later writes require the exact current revision.
A checkpoint may include a `documents` array of these same records, atomically
saving notes, evidence, next work and continuation. Plan and document conflicts
abort the entire transaction. `get` lists names/revisions; wake prompts include
that index so the owner can retrieve the current context selectively.

The database is authoritative. If exporting a working copy, retain its goal,
name and revision alongside it, then explicitly synchronize with that revision.
A stale copy must be reconciled, never silently overwrite a newer document.
Documents are limited to 64 KiB each: reference managed files/assets for large
logs, media and build evidence. Database persistence survives process/Host
restarts; it is not replication, backups or recovery after losing the Host disk.

Keep a checkpoint's progress and next_work short, a few KB: the goal's
`checkpoint` keeps them whole, and they go with every read of the plan, every
artifact list that shows it, and every goal tick. Records of work done, long
notes and evidence belong in documents, which are read only on demand. The
goal's history (its last 200 entries) keeps of each checkpoint only the first
280 characters of each text, with `progress_bytes`/`next_work_bytes` and
`progress_sha256`/`next_work_sha256` beside them; read the whole current texts
from `goal.checkpoint`, and earlier ones from your documents. Checkpoints of
about 95 KB each once grew one goal's history to 6.5 MB, before it kept
excerpts.

For an existing Clarp background job, include its generation-specific
`job_handle` in the dependency continuation, alongside the unique key and timeout.
The Host verifies matching goal owner and job generation, then observes terminal
success/failure directly. A replaced or missing worker prompts reconciliation;
its status never automatically supplies criterion evidence or completes the goal.

If the owner's native conversation intentionally changes, recovery stops. Verify
the new binding with `clarp-sessions`, pause the goal, then explicitly use
`rebind PLAN_ID REVISION '{"native_session_id":"VERIFIED_ID","reason":"Why the conversation changed"}'`.
This retains the outcome/criteria/history and leaves the goal paused; resume only
within current authorization. A stale wake can never silently choose a new owner.

`next_work` can carry your dynamically composed continuation instructions,
including what changed, current constraints, and work that must not be repeated.
It remains provisional context on the next wake. Optional nonblocking questions
may coexist with authorized independent work. A card asked without
`--blocks-progress`, approval or question, leaves the goal running: its jobs and
timers still wake you while the user decides, so go on with work that does not
depend on the answer. Only a card asked with `--blocks-progress` holds automatic
continuation until it is answered, withdrawn or expired: ask with it when nothing
independent is left to do, so the goal does not wake you for nothing.

A manually tracked goal (`enroll:false`) never claims an automatic wake. To opt
it in later, verify its owner binding and use
`enroll PLAN_ID REVISION '{"enroll":true,"reason":"Owner opted into recovery"}'`.
Existing outcome, criteria, evidence and documents stay intact.
