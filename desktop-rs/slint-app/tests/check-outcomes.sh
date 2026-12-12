#!/usr/bin/env bash
# A passing first launch must never mask a failed restart or a missing
# verdict. Exercise the runner with controlled results in place of the UI.
set -euo pipefail
cd "$(dirname "$0")/../.."
scratch=$(mktemp -d /var/tmp/pod-runner-check.XXXXXX)
trap 'rm -rf -- "$scratch"' EXIT
cat > "$scratch/client" <<'FIXTURE'
#!/usr/bin/env bash
case "$SCENARIO-$CLARP_CHECK_PASS" in
    crash-restart) exit 73 ;;
    missing-once|silent-restart) echo "ok   no verdict" ;;
    failed-restart) echo E2E_FAIL ;;
    late-restart) echo E2E_PASS; exit 22 ;;
    *) echo E2E_PASS ;;
esac
FIXTURE
chmod +x "$scratch/client"
for scenario in passed crash missing silent failed late; do
    status=0
    CLARP_CHECK_WRAP="$scratch/client" SCENARIO=$scenario bash slint-app/tests/check.sh keymap "$scratch/$scenario" >"$scratch/$scenario.log" 2>&1 || status=$?
    if [[ "$scenario" == passed && $status != 0 || "$scenario" != passed && $status == 0 ]]; then
        cat "$scratch/$scenario.log" >&2
        echo "FAIL $scenario returned $status" >&2
        exit 1
    fi
    echo "ok   $scenario returned $status"
done
