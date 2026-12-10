# Runtime restarts and owned handoff

A runtime restart performs state recovery without asking an assistant to run a
generic continuity check. The runtime preserves native conversation bindings,
marks interrupted turns and their user messages visibly, reconciles state, and
recovers valid explicitly queued requests. HTTP-only restarts leave a healthy
runtime's work alone. Existing explicitly enrolled goal timers are independent
commitments, not blanket restart checks.

The agent responsible for a planned runtime restart owns continuation:

1. Before restarting, read the authenticated `/agents/snapshot`, runtime status,
   current native bindings and queued requests. Save a private inventory of the
   exact agents and native threads doing unfinished authorized work. Inspect
   their latest substantive output and current goal/checkpoint; a persisted
   runtime, `alive`, old task or stale busy label is not evidence of work.
2. Preserve current approvals, user pauses, capacity waits, active helpers and
   queued continuation ownership. Do not include finished/idle conversations,
   diagnostic probes or routine heartbeat checks in the restart target list.
   Prefer the normal release handoff (the graceful drain below). A manual
   runtime restart requires authorization because it interrupts in-flight work.
3. After restart, verify the running runtime's release and authenticated Host
   health. Re-read each intended target immediately before intervening. If it
   has already resumed, has a valid continuation queued, is legitimately waiting,
   or now reports completion, do not send another prompt. Keep the same native
   thread and task constraints.
4. Directly message only genuinely stranded targets from the restarting agent,
   as itself: `clarp-admin prompt --to EXACT_SESSION --from YOUR_OWN_SESSION --text TEXT`.
   The Host refuses a `--from` that is not the calling turn's own agent.
   Compose a task-specific instruction naming the original request/checkpoint,
   operations whose results need reconciliation, acceptance criteria and limits.
   A generic instruction to search historical chats is not a handoff.
5. Verify an actual new assistant message or tool call in the target's native
   thread. An admitted message, process launch or `busy` badge is not enough.
   Report exactly who resumed and who remains waiting, rather than prompting
   the fleet again.

If the restarting agent itself will be interrupted, persist this inventory and
verification instructions in its existing goal checkpoint and arrange a scoped
owned continuation before restarting. Do not create a fleet-wide replacement
supervisor or depend on runtime startup to infer the work.

An unexpected crash has no agent authorizing a fresh inference request. Its
interruption markers remain visible until the user, an explicitly enrolled goal,
or an authorized recovering agent decides what to continue. Startup never spends
provider quota to ask idle conversations whether they have anything to do.

## Graceful release drain

`RuntimeReleaseMonitor` (`server/lib/runtime_release.py`) hands a runtime over
to a newly installed release without interrupting anything. It has two modes,
read live: `[runtime] release_drain = "natural"` (the default) or `"fenced"`;
`CLARP_RELEASE_DRAIN=natural` in the runtime's environment outranks the config
(the kill switch), and any other value is natural.

**Natural (default).** Nothing is ever held while something blocks the
handoff. The runtime looks every 30 seconds (`NATURAL_CHECK_SEC`) for a moment
with no blockers, the same set the seal uses (account-recovery parks the seal
may hand over count as clear, unless the last check refused that very set).
Only then does it fence, re-check and seal in one step under the admission
lock (`RuntimeRPCServer.seal_now`), so no request runs in between; if anything
appeared, the fence comes down at once and whatever arrived starts, nothing
lost. The fence lasts only for that check, never minutes; there are no
attempts, budget or backoff. Status shows `mode: "natural"` and phase
`waiting_idle` with the live blockers, and `last_event` `seal_missed` when a
check found something. Users see "Waiting for the Clarp update" only during
that brief check. A fully idle runtime still hands over at once. The owner asked
for this (via Solu, rda0af9c6fdc2) after the fenced retries held messages for
up to 15 minutes again and again.

**Fenced (opt-in).** The behaviour below, unchanged. Switching from fenced to
natural mid-attempt lifts the fence at once; natural to fenced starts a
fenced attempt.

1. It targets the release in `share/current` only when that release has both
   `RUNTIME_READY` and `INSTALL_OK` (the installer writes the latter after the
   health check), so a release still installing or being rolled back is never
   a target. A fully idle runtime hands over at once, as before.
2. Otherwise it raises the admission fence (`TurnDispatchService.begin_admission_fence`):
   in-flight turns, their retries and account-recovery resumes finish
   normally; no new turn starts. Every arrival (user, peer, automation,
   recovery, explicit send-now) is admitted to the durable queue in order and
   held; a normal send that would have preempted or steered waits instead.
   Held work without a queue row gets a `drain-park-<trace>` park row, rows are
   reordered to the agent's arrival order, and work an existing Stop pause
   could not hold on arrival (a normal send, a peer message, fresh user intent,
   an explicit send-now; never a goal wake) keeps `queued_turns.allow_paused`
   so the next runtime honours it. It only persists that right: any later Stop
   clears it, so nothing queued before a Stop runs past it after the handoff
   (as after a restart today). Pauses, cancels and Stop keep their meaning;
   `tests/unit/test_drain_pause_parity.py` pins the old behaviour.
3. It seals (today's hard fence, `draining`, dispatch RPCs answer 503 for the
   moment before exit) only when nothing is owned: no active or spawning slot,
   terminal, compaction, Stop lease, account recovery park
   (`claude/codex_account_recovery`), shared-provider turn (a Codex app-server
   goal continuation) and no held work that is not yet durable. Then
   `mark_clean_handoff`, shutdown, and the new runtime recovers the durable
   queue exactly as at every boot.

   An account recovery park is handed over rather than waited out when it is
   the last thing owned and it is certain (Solu re7d614160304): the
   coordinator registered the turn while recovering, so no process ever ran
   for it (not a retry, not a continuation, no maintenance run, no unheard
   audio, not a new session); its conversation binding is unchanged; its
   queue is not paused; it still owns its slot with no launch running; and
   no recovery pass (the selector) is in flight. It then becomes a
   `recovery-park-<trace>` row at the head of the agent's queue (work that
   came from the durable queue keeps its own row instead: same id, parked,
   moved to the head, never a second row; a row that is not unambiguously its
   own refuses with `queued_row_uncertain`; lifting the fence queues it
   again), in one write
   transaction with the end of its turn row and an `idle` state that names
   the handoff (so a crash leaves no interrupted turn), and the same spec
   heads the in-memory queue with that park id, the slot given back. From
   there it is held work like any other: the next runtime recovers it in
   order, and a revert or a rollback between seal and exit starts it first.
   The seal writes `runtime-account-recovery.json` beside the clean-handoff
   marker with each recovering pool's original park start (timing only;
   credentials and the account choice stay with the selector), and the next
   runtime continues that recovery from it, so a handoff never restarts the
   30-minute park bound; a carry written, or a park start, outside
   [now - 1 hour, now + 60 s] is ignored and logged. The carry also
   names the agents whose parks were handed over, and the continued recovery
   does not end on an empty pass until they have been re-admitted and parked
   again (at most 2 minutes), whichever runs first at boot: its own timer or
   the queue recovery. So handed-over work never starts on the current
   account without a selector check. Anything
   else keeps blocking, and the seal's blockers say why
   (`account_recovery_refused: ["agent:reason"]`). A runtime built without
   the carry path (tests, older releases) blocks on every park as before.
4. The wait is monotonic and bounded: 15 minutes from raising the fence (a
   newer release retargets the same drain without extending it). When it
   expires the fence is lifted, held work starts in order with nothing lost or
   repeated, and the next attempt waits 5, 10, 20, 40, then 60 minutes. A
   rollback or lost readiness aborts the drain and forgets the backoff.

Runtime status shows `drain` (phase, target and running release, attempt,
`fenced_since`, `deadline`, `next_attempt_at`, `blockers` by kind,
`last_outcome`, `last_event`, `last_blockers`) and `held` (agents whose next
turn waits on the fence), and `GET /status` carries the same block as
`runtime.drain`, with `runtime.fenced`, `runtime.sealed` and
`runtime.draining` (true from the fence on, not only once sealed). A status
call that fails reports `available: false` with its reason and the last known
drain, never an idle block (docs/protocol.md; additive and diagnostic, no
contract bump). An agent whose next turn is held
shows, once its own turn has settled, the live status `limited` with the
headline "Waiting for the Clarp update" and no turn (`turn_id` and
`turn_started_ms` null; docs/live-items.md §1.3), cleared when the fence lifts
or the runtime seals for its handoff. The iOS lock-screen Live Activity and
desktop show it; the iOS in-app status line does not yet (it hides `limited`
without a running turn). Held messages show as queued in every client.
Order evidence, ids only and never message text: runtime status carries
`held_order` (per agent, in FIFO order, `{row, trace, origin}` where `row` is
the durable queue or park id, empty until the drain persists it). The journal
gets `drainHeldOrder event=seal|revert agent=… rows=…` at the seal and at a
revert, and the runtime that recovers the queue logs `queuedRecoveredOrder
agent=… rows=…` for the rows it re-admits, so the order before the handoff and
after it can be compared row by row.
The fence lives in process memory: a runtime that crashes mid-drain restarts
unfenced, recovers the durable queue, and its monitor decides again.

The budget comes from the live Host's history (7 days of `turns`/`state_log`
to 2026-10-10, turn end = first terminal state): single turns p50 28 s, p90
10 min, p95 25 min, p99 84 min, with some turns running 4 to 6 hours. Raising
the fence at each minute of the week, every in-flight turn had finished within
15 minutes 60% of the time (p50 6 min, 30 min 70%, 60 min 82%). Replaying the
policy, 15 minutes with a 5 to 60 minute backoff handed over within 1 hour 78%
and within 6 hours 96% of the time, with a mean 25 minutes of held admissions
per handoff; 30 minutes only reached 81% within 1 hour while doubling the
longest wait any one message sees.
