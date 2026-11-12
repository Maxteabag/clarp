import pathlib
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / "server"))
from lib import error_classify as ec


def test_connection_errors():
    for msg in [
        "API Error: The socket connection was closed unexpectedly.",
        "read ECONNRESET",
        "fetch failed",
        "Connection error.",
        "stream disconnected",
        "write EPIPE",
    ]:
        assert ec.classify_error(msg) == ec.CONNECTION, msg


def test_transient_api_errors():
    for msg in [
        "overloaded_error: Overloaded",
        "rate_limit_error: rate limited",
        "HTTP 429 Too Many Requests",
        "503 Service Unavailable",
        "502 Bad Gateway",
    ]:
        assert ec.classify_error(msg) == ec.TRANSIENT, msg


def test_usage_limit_errors_are_user_visible_not_transient():
    for msg in [
        "out of usage",
        "Usage limit reached for this account",
        "quota exceeded",
        "insufficient credits",
        "agy exited rc=1: Your AI credits balance is too low to continue.",
        "credit balance depleted",
        "Your workspace is out of credits. Ask your workspace owner to refill in order to continue.",
        "RESOURCE_EXHAUSTED: exceeded your current quota",
        "monthly limit reached",
        "You've hit your session limit · resets 3:20pm (Europe/Oslo)",
        # Grok Build: an exhausted balance arrives as an HTTP 402 blob. Before
        # this was recognised the turn classified UNKNOWN, which flips the
        # agent to IDLE — the chat just went silent with no badge at all.
        'Internal error: {\n  "message": "API error (status 402 Payment '
        'Required): Grok Build usage balance exhausted",\n  '
        '"http_status": 402\n}',
        "Grok Build usage balance exhausted",
        "API error (status 402 Payment Required)",
        "account balance exhausted",
    ]:
        assert ec.classify_error(msg) == ec.USAGE_LIMIT, msg


def test_stray_402_is_not_a_usage_limit():
    # A bare number must not trip the billing rule; only the HTTP status pair.
    assert ec.classify_error("wrote 402 tokens to the log") == ec.UNKNOWN


def test_runner_exit_errors_are_user_visible():
    for msg in [
        "codex exited rc=1",
        "clarp exited rc=2",
        "agy exited rc=1",
        "process exited code 1",
        "exit status 1",
    ]:
        assert ec.classify_error(msg) == ec.RUNNER_EXIT, msg


def test_interruptions_win_over_connection_noise():
    # A SIGTERM'd turn often also prints a broken-pipe message as it dies;
    # it must classify as INTERRUPTED, never auto-retried.
    assert ec.classify_error("turn_aborted reason=interrupted") == ec.INTERRUPTED
    assert ec.classify_error(
        "The user interrupted the previous turn; socket hang up"
    ) == ec.INTERRUPTED
    assert ec.classify_error("killed by signal SIGTERM") == ec.INTERRUPTED


def test_unknown_and_empty():
    assert ec.classify_error("") == ec.UNKNOWN
    assert ec.classify_error(None) == ec.UNKNOWN
    assert ec.classify_error("some unexpected parser crash") == ec.UNKNOWN


def test_clean_result():
    assert ec.classify_result({"duration_ms": 10}) == ec.CLEAN
    assert ec.classify_result({"subtype": "success", "is_error": False}) == ec.CLEAN
    assert ec.classify_result("not a dict") == ec.CLEAN


def test_error_result_classified_from_text():
    assert ec.classify_result(
        {"is_error": True,
         "result": "API Error: The socket connection was closed unexpectedly."}
    ) == ec.CONNECTION
    assert ec.classify_result(
        {"subtype": "error_during_execution", "error": "Overloaded"}
    ) == ec.TRANSIENT


def test_error_result_without_recognisable_text_defaults_to_transient():
    # An error-result we can't parse should still notify, not be ignored.
    assert ec.classify_result(
        {"is_error": True, "result": "???"}
    ) == ec.TRANSIENT


def test_expired_sign_in_is_auth_not_transient():
    # The exact CLI text from the 2026-09-19 reboot, when twelve agents were
    # dropped as "transient" and never retried.
    assert ec.classify_error("Failed to authenticate: OAuth session expired and could not be refreshed") == ec.AUTH
    assert ec.classify_error("Not logged in. Please run /login") == ec.AUTH
    assert ec.classify_error("token refresh failed: invalid_grant") == ec.AUTH
    # A usage limit that also mentions a token still counts as a usage limit.
    assert ec.classify_error("You've hit your usage limit; token expired") == ec.USAGE_LIMIT
    assert ec.AUTH in ec.NOTIFY


def test_opencode_error_wordings():
    assert ec.classify_error(
        "Account peter-x is suspended, possibly due to reaching the monthly "
        "spending limit or failure to pay past invoices.") == ec.USAGE_LIMIT
    assert ec.classify_error("Payment Required: You have depleted your monthly "
                          "included credits.") == ec.USAGE_LIMIT
    assert ec.classify_error("getaddrinfo ETIMEOUT router.huggingface.co") == ec.CONNECTION
    assert ec.classify_error("The operation was aborted.") == ec.INTERRUPTED
    assert ec.classify_error("opencode exited rc=1") == ec.RUNNER_EXIT


def test_opencode_free_tier_refusal_is_a_plan_limit_with_a_plain_reason():
    raw = ("Error from provider (Console): OpenCode's free tier can only be "
           "used from within OpenCode")
    assert ec.classify_error(raw) == ec.USAGE_LIMIT
    assert "Choose another model" in ec.explain(raw)
    assert ec.explain("read ECONNRESET") == ""


def test_opencode_provider_outage_is_reported_not_retried_as_a_dropped_connection():
    """Retried as CONNECTION, a down free model kept the user on
    "Reconnecting" for four minutes and re-sent the prompt twice."""
    raw = "Error from provider (Console): Upstream request failed: Endpoint is unavailable."
    assert ec.classify_error(raw) == ec.TRANSIENT
    assert "provider is unavailable" in ec.explain(raw)


# The live failure of 2026-10-07: the saved Codex login fell from Pro to the
# free plan, and every turn on a Pro-only model died at compaction with this.
_COMPACT_PLAN_ERROR = (
    'Error running remote compact task: {"type":"error","status":400,'
    '"error":{"type":"invalid_request_error","message":"The \'gpt-6-astra\' '
    'model is not supported when using Codex with a ChatGPT account."}}')


def test_a_model_the_accounts_plan_does_not_include_is_an_account_problem():
    for msg in [
        _COMPACT_PLAN_ERROR,
        "The 'gpt-5.6-sol' model is not supported when using Codex with a ChatGPT account.",
        "unexpected status 400 Bad Request: The 'gpt-6-astra' model is not supported "
        "when using Codex with a ChatGPT account.",
        "This model is not available on your current plan.",
        "Your plan does not include access to gpt-6-astra.",
    ]:
        assert ec.classify_error(msg) == ec.ACCOUNT_PLAN, msg


def test_plan_wording_inside_a_usage_limit_stays_a_usage_limit():
    # Codex's limit message advertises a plan upgrade; it is still a limit
    # with a reset, not a model the plan lacks.
    msg = ("You've hit your usage limit. Upgrade to Pro "
           "(https://chatgpt.com/explore/pro) or try again at 3:29 PM.")
    assert ec.classify_error(msg) == ec.USAGE_LIMIT


def test_other_invalid_requests_are_not_account_problems():
    for msg in [
        "The model 'gpt-9' does not exist or you do not have access to it",
        '{"error":{"type":"invalid_request_error","message":"context_length_exceeded"}}',
        "Unsupported parameter: 'reasoning.effort' is not supported with this model.",
        "the plan step is not supported by this tool",
    ]:
        assert ec.classify_error(msg) != ec.ACCOUNT_PLAN, msg


def test_account_plan_failures_notify_the_user():
    assert ec.ACCOUNT_PLAN in ec.NOTIFY


def test_provider_message_unwraps_the_json_a_codex_error_carries():
    assert ec.provider_message(_COMPACT_PLAN_ERROR) == (
        "Error running remote compact task: The 'gpt-6-astra' model is not "
        "supported when using Codex with a ChatGPT account.")
    assert ec.provider_message("  plain failure\n") == "plain failure"
    assert ec.provider_message("") == ""
    # Malformed JSON is shown as it came, never dropped.
    assert ec.provider_message('boom: {"message": "unterminated') == (
        'boom: {"message": "unterminated')


def test_muse_session_lock_is_one_terminal_reason_even_with_provider_noise():
    for message in [
        'muse_session_locked: Session is held by pid 123; close it and resend.',
        'muse_session_locked: holder unverifiable; network error timeout waiting for response',
    ]:
        assert ec.classify_error(message) == 'muse_session_locked'
        assert ec.classify_error(message) in ec.NOTIFY
    assert ec.classify_error('some text mentions muse_session_locked') == ec.UNKNOWN


# A usage limit is two different things to anything that decides whether to
# wait: a window that resets by itself, and everything else filed under the
# same category (credits, billing, payment, suspension, a trial, a model that
# refuses this client), which only a person can clear.

USAGE_WINDOWS = [
    "out of usage",
    "Usage limit reached for this account",
    "You've hit your session limit · resets 3:20pm (Europe/Oslo)",
    "You've hit your usage limit. Upgrade to Pro or try again at 5:08 PM.",
    "Claude usage limit reached. Your limit will reset at 1pm",
    "You have hit your weekly limit, which resets Friday",
]
NOT_CLEARED_BY_A_RESET = [
    "agy exited rc=1: Your AI credits balance is too low to continue.",
    "Your workspace is out of credits. Ask your workspace owner to refill in order to continue.",
    "out of credit",
    "API error (status 402 Payment Required)",
    "status code 402",
    "402 Payment",
    "Account acct-1 is suspended, possibly due to reaching the monthly spending limit",
    "You have used your monthly included credits",
    "You have reached your billing hard limit",
    "Your trial quota is used up for this model",
    "free tier can only be used from within opencode",
    "insufficient credits",
    "insufficient quota",
    "credit balance depleted",
    "Grok Build usage balance exhausted",
    "account balance exhausted",
    "no credits remaining",
    "RESOURCE_EXHAUSTED: exceeded your current quota",
    "quota exceeded",
    "monthly limit reached",
    # Both readings in one text: it is not known to clear by waiting.
    "Usage limit reached. Your credits balance is too low to continue.",
]


# Muse's wording, as workstation-a recorded it 27 times on 2026-11-11 (the request
# id replaced). "Quota exhausted" alone reads as billing; this text says when
# its window resets.
MUSE_WINDOW = (
    "Muse Code failed: API error 429 [request_id=00000000-0000-0000-0000-000000000000]: "
    "Subscription quota exhausted. Your usage window resets at 2026-11-16T00:00:00Z. "
    "(rate_limit_error)")
STATES_ITS_RESET = [
    MUSE_WINDOW,
    "Quota exhausted. Resets at 15:00.",
    "quota exceeded; your usage window resets in 3 hours",
    "Monthly limit reached. It will reset on the 1st.",
    "Quota exhausted. Limits reset at 15:00.",
    "Quota exhausted. It will reset tomorrow.",
]
# A reset is stated, and so is something no reset clears.
STATES_A_RESET_BUT_NEEDS_A_PERSON = [
    "Quota exhausted. Your credits reset at midnight.",
    "Payment required. Your usage window resets at 2026-11-16T00:00:00Z.",
    "Account suspended: quota exhausted. Your usage window resets at 15:00.",
    "You have reached your billing hard limit. It resets at the next period.",
    "Your trial quota is used up. Your usage window resets at 15:00.",
    "Free tier quota exhausted. Your usage window resets at 00:00 UTC.",
]


def test_a_text_that_states_its_reset_is_a_window():
    """Whatever else it calls the allowance, unless it also names credits,
    payment, suspension, billing, a trial or the free tier."""
    for msg in STATES_ITS_RESET:
        assert ec.classify_error(msg) == ec.USAGE_LIMIT, msg
        assert ec.usage_limit_resets(msg) is True, msg
    for msg in STATES_A_RESET_BUT_NEEDS_A_PERSON:
        assert ec.classify_error(msg) == ec.USAGE_LIMIT, msg
        assert ec.usage_limit_resets(msg) is False, msg
    # A reset in a text that is no usage limit at all is nothing.
    assert ec.usage_limit_resets("The preview server resets at midnight") is False
    assert ec.usage_limit_resets("Connection reset by peer") is False


def test_only_a_usage_window_clears_at_a_reset():
    for msg in USAGE_WINDOWS:
        assert ec.classify_error(msg) == ec.USAGE_LIMIT, msg
        assert ec.usage_limit_resets(msg) is True, msg
    for msg in NOT_CLEARED_BY_A_RESET:
        assert ec.classify_error(msg) == ec.USAGE_LIMIT, msg
        assert ec.usage_limit_resets(msg) is False, msg


def test_what_is_no_usage_limit_does_not_reset_either():
    for msg in ["", None, "read ECONNRESET", "claude exited rc=1", "wrote 402 tokens to the log"]:
        assert ec.usage_limit_resets(msg) is False, msg


def test_the_category_is_exactly_the_two_readings_together():
    """One word list, in two named parts: nothing is a usage limit that is in
    neither, and the split cannot drift from the category."""
    assert ec._USAGE_LIMIT_RE.pattern == (
        ec._USAGE_WINDOW_PATTERN + "|" + ec._USAGE_OTHER_PATTERN)
