"""Classify how a turn ended, so the dispatcher knows whether to silently
retry, notify the user, or treat it as a clean finish.

A turn can end three interesting ways beyond "clean":

  * CONNECTION — the network pipe between the CLI and the API dropped
    mid-stream (socket closed, ECONNRESET, fetch failed, …). The model
    did not choose to stop; the link broke. These are worth a few silent
    auto-retries: a wifi/VPN blip usually clears in a second or two.

  * TRANSIENT — the API answered, but with a back-pressure / server error
    (overloaded, rate limited, 5xx). Retrying instantly tends to make it
    worse, so we surface these to the user rather than hammering.

  * INTERRUPTED — the turn was deliberately aborted (SIGTERM from /stop,
    Codex `turn_aborted`, user Esc). Never retry; the user is in control.

  * USAGE_LIMIT — the backend account is out of quota / credits / usage.
    Never retry silently; the user needs to know the agent cannot continue.

  * ACCOUNT_PLAN — the signed-in account's plan does not include the model
    (a ChatGPT login that fell from Pro to the free plan refuses Pro-only
    models). Another saved account may serve it, so account recovery
    applies; without one the user must switch account or model.

  * RUNNER_EXIT — the CLI process exited non-zero without a recognisable
    backend error. This is also user-visible because otherwise the agent can
    appear to stop and fall back to "Connected" with no explanation.

  * TIMEOUT — the backend itself reported a timeout in its error output.
    (There is no server-side per-turn watchdog any more — a hung turn is
    ended by the next preempting send — so this only matches backend text.)
    Never retry silently (it would likely wedge again), surface it to the user.

  * NOT_STARTED — the dispatcher ended a turn before any process ran for it:
    a turn parked for an account that was refused, or whose backend failed to
    start, when the park ended. Never produced by classifying backend output;
    the dispatcher names it itself, so that such a turn is not reported as a
    process that exited.

Anything else is CLEAN / UNKNOWN and flows through the normal path.

Both an error string (from `on_error`) and a result event (from
`on_result`, which can carry `is_error` / an error subtype) are accepted —
the dispatcher checks both surfaces because Claude Code reports an API
failure as an error-result on some paths and a non-zero exit on others.
"""
from __future__ import annotations

import json
import re
from typing import Any

CLEAN = "clean"
CONNECTION = "connection"
TRANSIENT = "transient"
INTERRUPTED = "interrupted"
USAGE_LIMIT = "usage_limit"
AUTH = "auth"                     # sign-in expired / refresh failed; account recovery applies
ACCOUNT_PLAN = "account_plan"     # the account's plan lacks the model; account recovery applies
RUNNER_EXIT = "runner_exit"
TIMEOUT = "timeout"
NOT_STARTED = "not_started"
UNKNOWN = "unknown"

# What a Codex turn says when its failure text reads like a usage limit but the
# provider did not confirm that the quota is exhausted. The category stays
# USAGE_LIMIT; this message is how a later reader of the stored state tells
# the two apart (nothing else on the state does, for a runtime of any age).
QUOTA_UNCONFIRMED_MESSAGE = "Codex could not complete this request. Try again"

# What a turn shows while it waits for an account, in its two forms: no
# account has usage, or the active one does not serve this turn's model while
# the rest of the pool works. The runtime writes them (turn_launcher) and the
# goal pass reads them back as "waited for an account" when a wake is refused
# at its resume with that state as its error (task_goal_recovery). Both go
# through here, so a new form cannot be written without being read: the
# second was added by PR 269 and was not read until this.
_ACCOUNT_WAIT_USAGE = "with available usage"
_ACCOUNT_WAIT_MODEL = ("that serves ", "; the active one does not right now")
_ACCOUNT_WAIT_RE = re.compile(
    r"Waiting for an? \S+ account (?:" + re.escape(_ACCOUNT_WAIT_USAGE) + "|"
    + re.escape(_ACCOUNT_WAIT_MODEL[0]) + r".+?" + re.escape(_ACCOUNT_WAIT_MODEL[1]) + ")")


def account_wait_message(backend: str, model: str | None = "") -> str:
    """The sentence for a turn parked for an account. With ``model`` (None
    for a turn that names none): the active account does not serve it now."""
    if model == "":
        return f"Waiting for a {backend} account {_ACCOUNT_WAIT_USAGE}"
    return (f"Waiting for a {backend} account {_ACCOUNT_WAIT_MODEL[0]}"
            f"{model or 'this model'}{_ACCOUNT_WAIT_MODEL[1]}")


def is_account_wait_message(text: str | None) -> bool:
    """Whether a failure text is, whole, a turn's wait for an account."""
    return bool(_ACCOUNT_WAIT_RE.fullmatch(text or ""))
MUSE_SESSION_LOCKED = "muse_session_locked"

# Categories that should flip the agent to the INTERRUPTED badge once we
# stop trying (connection errors only reach here after retries are spent).
NOTIFY = frozenset({CONNECTION, TRANSIENT, INTERRUPTED, USAGE_LIMIT, AUTH, ACCOUNT_PLAN,
                    RUNNER_EXIT, TIMEOUT, NOT_STARTED, MUSE_SESSION_LOCKED})

# Order matters: INTERRUPTED is checked before CONNECTION because a SIGTERM'd
# turn often *also* prints a broken-pipe message as it dies, and we must not
# auto-retry something the user deliberately stopped.
_TIMEOUT_RE = re.compile(
    r"turn timed out|watchdog|idle timeout|no output for|"
    r"timeout waiting for response",
    re.I,
)
_INTERRUPTED_RE = re.compile(
    r"turn[_ ]aborted|deliberately interrupted|user interrupted|"
    r"sigterm|sigint|killed by signal|aborted by user|interrupted the previous|"
    # OpenCode's MessageAbortedError after a stop.
    r"operation was aborted",
    re.I,
)
_CONNECTION_RE = re.compile(
    r"socket connection was closed|socket hang ?up|connection closed|"
    r"econnreset|epipe|etimedout|enetunreach|econnrefused|"
    # A DNS lookup that timed out or failed (OpenCode: "getaddrinfo ETIMEOUT").
    r"getaddrinfo|eai_again|enotfound|"
    r"fetch failed|network (error|timeout)|stream (disconnected|interrupted)|"
    r"connection error|connection reset|premature close|terminated unexpectedly",
    re.I,
)
_TRANSIENT_RE = re.compile(
    r"overloaded|rate[ _]?limit|too many requests|\b429\b|"
    r"\b5\d{2}\b|internal server error|service unavailable|bad gateway|"
    r"gateway time-?out|api (error|timeout).*(retry|temporar)|temporarily unavailable|"
    # OpenCode's gateway when the model's own provider is down. Retrying it as
    # a dropped connection kept the user on "Reconnecting" for four minutes.
    r"upstream request failed|endpoint is unavailable",
    re.I,
)
# USAGE_LIMIT in two named parts, because the category holds two different
# things for anything that decides whether to wait. Together they are the
# category (one word list; ``usage_limit_resets`` reads the same parts, so the
# two cannot drift).
#
# A usage window: the account's allowance is spent until its window resets.
# Nothing to do but wait, or use another account.
_USAGE_WINDOW_PATTERN = (
    r"out of usage|usage (limit|cap|quota|exhausted|exceeded|reached)|"
    r"session limit|hit your .*limit.*resets"
)
# Everything else: credits, billing, payment, a suspended account, a monthly
# or hard limit, a trial, a model that refuses this client. No reset clears
# these; a person has to pay, raise the limit, or pick another model or
# account. A quota that is merely "exceeded" is here too: it is not known to
# clear by waiting.
_USAGE_OTHER_PATTERN = (
    r"out of credits?|workspace is out of credits?|"
    # Grok reports exhaustion as "Grok Build usage balance exhausted"; the
    # noun there is "balance", qualified by usage/credit/account.
    r"(quota|credits?|(?:usage|credit|account) balance) "
    r"(exceeded|exhausted|depleted|reached|used up)|"
    r"insufficient (quota|credits?|credit balance)|"
    r"exceeded your current quota|monthly limit|billing hard limit|"
    # Fireworks through OpenCode: "Account … is suspended, possibly due to
    # reaching the monthly spending limit".
    r"monthly spending limit|monthly included credits|"
    # OpenCode's free Zen models refuse clients other than OpenCode's own
    # apps. A plan limit, not an outage: another model works.
    r"free tier can only be used from within opencode|"
    # HTTP 402 is a billing terminal by definition, and is how Grok surfaces
    # an exhausted balance. Keep it anchored to the status word/number pair so
    # a stray "402" in unrelated output cannot trip it.
    r"payment required|status(?: code)? 402\b|\b402 payment\b|"
    r"resource[_ ]exhausted|no credits? remaining|trial quota|"
    # Antigravity (agy 1.2.15+): "Your AI credits balance is too low to continue."
    r"credits? balance is too low"
)
_USAGE_LIMIT_RE = re.compile(_USAGE_WINDOW_PATTERN + "|" + _USAGE_OTHER_PATTERN, re.I)
_USAGE_WINDOW_RE = re.compile(_USAGE_WINDOW_PATTERN, re.I)
_USAGE_OTHER_RE = re.compile(_USAGE_OTHER_PATTERN, re.I)
# A text of the category that states its own reset is a window, whatever else
# it calls the allowance. Muse says "Subscription quota exhausted. Your usage
# window resets at ..." (27 failures on workstation-a on 2026-11-11), and "quota
# exhausted" alone is in the other part. Unless it also names something no
# reset clears. These two are read only by ``usage_limit_resets``; the
# category's own pattern is not touched.
_STATES_ITS_RESET_RE = re.compile(r"\bresets\b|\breset (?:at|in|on)\b|\bwill reset\b", re.I)
_NO_RESET_CLEARS_RE = re.compile(
    r"\bcredits?\b|payment|suspend|billing|\btrial\b|free tier", re.I)
# The CLI's own wording when its OAuth token is gone. Twelve agents launched
# together 30 s after a reboot on 2026-09-19 all failed this way; it was
# classified TRANSIENT, which is never retried, so every heartbeat and the
# scheduled prompts were silently dropped. The account selector knows how to
# refresh and switch, so this routes to the same recovery a usage limit does.
_AUTH_RE = re.compile(
    r"failed to authenticate|oauth session expired|could not be refreshed|"
    r"not logged in|invalid_grant|token (has )?expired|"
    r"\b401\b.*unauthori[sz]ed|unauthori[sz]ed.*\b401\b|"
    r"please run /login|run `?claude login`?|"
    # agy: "Request had insufficient authentication scopes.. Please log out
    # (/logout) and log back in (/login)."
    r"insufficient authentication scopes|log back in \(/login\)",
    re.I,
)
# Checked after USAGE_LIMIT: Codex's limit message also advertises a plan
# upgrade. On 2026-10-07 a login that had silently dropped to the free plan
# failed every gpt-6-astra turn at compaction with the first wording; it
# matched nothing, so each turn read as a one-second success.
_ACCOUNT_PLAN_RE = re.compile(
    r"model is not supported when using codex with a chatgpt account|"
    r"not (?:available|supported|included) (?:on|in|with|for) your (?:current )?plan|"
    r"your (?:current )?plan does not (?:include|support|have access)",
    re.I,
)
_RUNNER_EXIT_RE = re.compile(
    r"\b(codex|clarp|agy|claude|agent|opencode)\s+exited\s+rc=\d+|"
    r"\b(exit status|exited with code)\s+\d+|"
    r"\bprocess exited\b.*\b(rc|code)=?\s*\d+",
    re.I,
)


# Refusals whose raw text does not tell the user what to do, and what to show
# instead. The category still comes from classify_error.
_EXPLANATIONS: tuple[tuple[re.Pattern[str], str], ...] = (
    (re.compile(r"free tier can only be used from within opencode", re.I),
     "This free OpenCode model only runs in OpenCode's own apps. "
     "Choose another model for this agent"),
    (re.compile(r"upstream request failed|endpoint is unavailable", re.I),
     "This model's provider is unavailable right now. "
     "Try again later or choose another model"),
)


def usage_limit_resets(message: str | None) -> bool:
    """Whether a failure text is a usage window that clears at its reset.

    True only for a text that reads as a spent window and as nothing else of
    the USAGE_LIMIT category. A text that also names credits, billing, payment
    or the like is not known to clear by waiting. A text of the category that
    states its reset ("Your usage window resets at ...") is a window unless
    it names credits, payment, suspension, billing, a trial or the free tier.
    The category itself
    (``classify_error``) is unchanged; this is for callers that would
    otherwise wait on something only a person can fix."""
    text = message or ""
    if _STATES_ITS_RESET_RE.search(text) and _USAGE_LIMIT_RE.search(text):
        return not _NO_RESET_CLEARS_RE.search(text)
    return bool(_USAGE_WINDOW_RE.search(text)) and not _USAGE_OTHER_RE.search(text)


def explain(message: str | None) -> str:
    """A plain reason for a known refusal, or "" when the category's own
    wording will do."""
    text = message or ""
    for pattern, reason in _EXPLANATIONS:
        if pattern.search(text):
            return reason
    return ""


_PROVIDER_MESSAGE_RE = re.compile(r'"message"\s*:\s*"((?:[^"\\]|\\.)*)"')


def provider_message(message: str | None) -> str:
    """The error as a person should read it: a provider's JSON body, which
    Codex appends to its own prefix, replaced by the message inside it.
    Text that is not such a body comes back as it was, stripped."""
    text = (message or "").strip()
    start = text.find("{")
    if start < 0:
        return text
    found = _PROVIDER_MESSAGE_RE.findall(text[start:])
    if not found:
        return text
    try:
        inner = json.loads(f'"{found[-1]}"')
    except ValueError:
        return text
    prefix = text[:start].strip()
    return f"{prefix} {inner}".strip() if prefix else inner


def classify_error(message: str | None) -> str:
    """Classify a free-text error string from a runner's `on_error`."""
    text = (message or "").strip()
    if not text:
        return UNKNOWN
    if text.startswith(MUSE_SESSION_LOCKED + ":"):
        return MUSE_SESSION_LOCKED
    # Checked before INTERRUPTED: a watchdog kill is a SIGTERM, so its death
    # message can also match the interrupt patterns — but it's a timeout, not
    # a user-initiated stop, and should be reported as such.
    if _TIMEOUT_RE.search(text):
        return TIMEOUT
    if _INTERRUPTED_RE.search(text):
        return INTERRUPTED
    if _USAGE_LIMIT_RE.search(text):
        return USAGE_LIMIT
    if _ACCOUNT_PLAN_RE.search(text):
        return ACCOUNT_PLAN
    if _AUTH_RE.search(text):
        return AUTH
    if _CONNECTION_RE.search(text):
        return CONNECTION
    if _TRANSIENT_RE.search(text):
        return TRANSIENT
    if _RUNNER_EXIT_RE.search(text):
        return RUNNER_EXIT
    return UNKNOWN


def classify_result(event: Any) -> str:
    """Classify a stream-json `result` event.

    A clean turn returns CLEAN. An error-result (Claude sets `is_error` or a
    `subtype` like ``error_during_execution``) is classified from whatever
    error text the event carries, falling back to TRANSIENT for an
    error-result with no recognisable message (better to notify than to hang
    on a silent failure)."""
    if not isinstance(event, dict):
        return CLEAN
    subtype = str(event.get("subtype") or "")
    is_error = bool(event.get("is_error")) or "error" in subtype.lower()
    if not is_error:
        return CLEAN
    text = " ".join(
        str(event.get(k) or "")
        for k in ("result", "error", "message", "subtype")
    )
    cat = classify_error(text)
    return cat if cat != UNKNOWN else TRANSIENT
