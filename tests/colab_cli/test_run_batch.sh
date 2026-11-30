#!/usr/bin/env bash
# End-to-end tests for colab/cli/run_batch.sh using tests/colab_cli/fake_colab.
# Plain bash, no external test frameworks. Prints PASS/FAIL per test and exits
# non-zero if any test fails.

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
RUNNER="${REPO_ROOT}/colab/cli/run_batch.sh"
FAKE_COLAB_SRC="${SCRIPT_DIR}/fake_colab"
TEST_MODEL_URL="https://example.invalid/models/sample-model.gguf"

WORK_TMP="$(mktemp -d "${TMPDIR:-/tmp}/sb_test_colab_cli.XXXXXX")"
trap 'rm -rf "$WORK_TMP"' EXIT

# Copy fake_colab into the temp workspace and mark it executable without touching git permissions.
FAKE_COLAB="${WORK_TMP}/fake_colab"
cp "$FAKE_COLAB_SRC" "$FAKE_COLAB"
chmod +x "$FAKE_COLAB"

# Build fixture input tree:
#   books/epub/sub_a/book_alpha.epub
#   books/epub/sub_b/book_beta.epub
#   books/pdf/sub_a/book_alpha.pdf   (sibling pdf/ tree matching book_alpha only)
INPUT_EPUB_DIR="${WORK_TMP}/books/epub"
INPUT_PDF_DIR="${WORK_TMP}/books/pdf"
mkdir -p "${INPUT_EPUB_DIR}/sub_a" "${INPUT_EPUB_DIR}/sub_b" "${INPUT_PDF_DIR}/sub_a"
printf 'dummy epub alpha content\n' > "${INPUT_EPUB_DIR}/sub_a/book_alpha.epub"
printf 'dummy epub beta content\n' > "${INPUT_EPUB_DIR}/sub_b/book_beta.epub"
printf 'dummy companion pdf alpha content\n' > "${INPUT_PDF_DIR}/sub_a/book_alpha.pdf"

FAILURES=0

pass() {
    printf 'PASS: %s\n' "$1"
}

fail() {
    printf 'FAIL: %s -- %s\n' "$1" "$2" >&2
    FAILURES=$((FAILURES + 1))
}

first_match_line() {
    local pattern="$1"
    local file="$2"
    grep -n -E "$pattern" "$file" | head -n 1 | cut -d: -f1 || true
}

# ---------------------------------------------------------------------------
# Test (a): Two books run cleanly, order of calls, sibling PDF uploaded.
# ---------------------------------------------------------------------------
OUT_A="${WORK_TMP}/out_a"
ROOT_A="${WORK_TMP}/fake_root_a"
CALLS_A="${WORK_TMP}/calls_a.log"
LOG_A="${OUT_A}/run_log.jsonl"

test_a_ok=1
test_a_err=""

if ! FAKE_COLAB_ROOT="$ROOT_A" FAKE_COLAB_CALLS="$CALLS_A" \
    bash "$RUNNER" \
        --input-dir "$INPUT_EPUB_DIR" \
        --output-dir "$OUT_A" \
        --model-url "$TEST_MODEL_URL" \
        --gpu L4 \
        --session test-a \
        --colab "$FAKE_COLAB" > "${WORK_TMP}/stdout_a.log" 2>&1; then
    test_a_ok=0
    test_a_err="runner exited non-zero (see ${WORK_TMP}/stdout_a.log)"
fi

if [[ "$test_a_ok" -eq 1 ]]; then
    if [[ ! -s "${OUT_A}/title-of-book_alpha.zip" || ! -s "${OUT_A}/title-of-book_beta.zip" ]]; then
        test_a_ok=0
        test_a_err="expected both book_alpha.zip and book_beta.zip in output dir"
    elif [[ ! -s "${OUT_A}/state.db" ]]; then
        test_a_ok=0
        test_a_err="expected state.db in output dir"
    fi
fi

if [[ "$test_a_ok" -eq 1 ]]; then
    l_new="$(first_match_line '^new ' "$CALLS_A")"
    l_tar="$(first_match_line '^upload .*/content/skill_builder_src\.tar\.gz$' "$CALLS_A")"
    l_setup="$(first_match_line '^exec .*vm_setup\.py ' "$CALLS_A")"
    l_up_epub="$(first_match_line '^upload .*/content/in/book_alpha/book_alpha\.epub$' "$CALLS_A")"
    l_up_pdf="$(first_match_line '^upload .*/content/in/book_alpha/book_alpha\.pdf$' "$CALLS_A")"
    l_batch="$(first_match_line '^exec .*vm_batch_one\.py .*SB_BOOK_DIR=/content/in/book_alpha' "$CALLS_A")"
    l_dl="$(first_match_line '^download .*/content/out/title-of-book_alpha\.zip ' "$CALLS_A")"
    l_stop="$(first_match_line '^stop ' "$CALLS_A")"

    if [[ -z "$l_new" || -z "$l_tar" || -z "$l_setup" || -z "$l_up_epub" || -z "$l_up_pdf" || -z "$l_batch" || -z "$l_dl" || -z "$l_stop" ]]; then
        test_a_ok=0
        test_a_err="missing expected call in log (new=$l_new tar=$l_tar setup=$l_setup epub=$l_up_epub pdf=$l_up_pdf batch=$l_batch dl=$l_dl stop=$l_stop)"
    elif ! (( l_new < l_tar && l_tar < l_setup && l_setup < l_up_epub && l_up_epub < l_up_pdf && l_up_pdf < l_batch && l_batch < l_dl && l_dl < l_stop )); then
        test_a_ok=0
        test_a_err="calls out of order (new=$l_new tar=$l_tar setup=$l_setup epub=$l_up_epub pdf=$l_up_pdf batch=$l_batch dl=$l_dl stop=$l_stop)"
    elif grep -q 'book_beta\.pdf' "$CALLS_A"; then
        test_a_ok=0
        test_a_err="book_beta.pdf was unexpectedly uploaded"
    elif [[ -d "${ROOT_A}/content/in/book_alpha" || -d "${ROOT_A}/content/in/book_beta" ]]; then
        test_a_ok=0
        test_a_err="cleanup did not remove /content/in/<slug> inside fake root"
    fi
fi

if [[ "$test_a_ok" -eq 1 ]]; then
    pass "(a) two books build cleanly with sibling PDF upload and ordered calls"
else
    fail "(a) two books build cleanly with sibling PDF upload and ordered calls" "$test_a_err"
fi

# ---------------------------------------------------------------------------
# Test (b): Re-run with the same output dir skips both books and still stops VM.
# ---------------------------------------------------------------------------
ROOT_B="${WORK_TMP}/fake_root_b"
CALLS_B="${WORK_TMP}/calls_b.log"
LOG_B="${OUT_A}/rerun_log.jsonl"

test_b_ok=1
test_b_err=""

if ! FAKE_COLAB_ROOT="$ROOT_B" FAKE_COLAB_CALLS="$CALLS_B" \
    bash "$RUNNER" \
        --input-dir "$INPUT_EPUB_DIR" \
        --output-dir "$OUT_A" \
        --model-url "$TEST_MODEL_URL" \
        --gpu L4 \
        --session test-b \
        --log "$LOG_B" \
        --colab "$FAKE_COLAB" > "${WORK_TMP}/stdout_b.log" 2>&1; then
    test_b_ok=0
    test_b_err="re-run exited non-zero"
fi

if [[ "$test_b_ok" -eq 1 ]]; then
    if grep -Eq '^upload .*\.(epub|pdf)$' "$CALLS_B"; then
        test_b_ok=0
        test_b_err="book files were uploaded on re-run even though zips already existed"
    elif ! grep -q '"book":"book_alpha".*"skipped, already done"' "$LOG_B"; then
        test_b_ok=0
        test_b_err="book_alpha was not logged as skipped, already done"
    elif ! grep -q '"book":"book_beta".*"skipped, already done"' "$LOG_B"; then
        test_b_ok=0
        test_b_err="book_beta was not logged as skipped, already done"
    elif [[ "$(grep -c '^stop ' "$CALLS_B" || true)" -ne 1 ]]; then
        test_b_ok=0
        test_b_err="stop was not called exactly once on re-run"
    fi
fi

if [[ "$test_b_ok" -eq 1 ]]; then
    pass "(b) re-run skips existing zips without book uploads and stops VM"
else
    fail "(b) re-run skips existing zips without book uploads and stops VM" "$test_b_err"
fi

# ---------------------------------------------------------------------------
# Test (c): FAKE_COLAB_FAIL_EXEC on book 1 exits non-zero and stops VM once.
# ---------------------------------------------------------------------------
OUT_C="${WORK_TMP}/out_c"
ROOT_C="${WORK_TMP}/fake_root_c"
CALLS_C="${WORK_TMP}/calls_c.log"

test_c_ok=1
test_c_err=""

FAKE_COLAB_ROOT="$ROOT_C" FAKE_COLAB_CALLS="$CALLS_C" FAKE_COLAB_FAIL_EXEC="book_alpha" \
    bash "$RUNNER" \
        --input-dir "$INPUT_EPUB_DIR" \
        --output-dir "$OUT_C" \
        --model-url "$TEST_MODEL_URL" \
        --gpu L4 \
        --session test-c \
        --colab "$FAKE_COLAB" > "${WORK_TMP}/stdout_c.log" 2>&1
rc_c=$?

stop_count_c="$(grep -c '^stop ' "$CALLS_C" || true)"
if [[ "$rc_c" -eq 0 ]]; then
    test_c_ok=0
    test_c_err="expected non-zero exit code when book_alpha exec fails, got 0"
elif [[ "$stop_count_c" -ne 1 ]]; then
    test_c_ok=0
    test_c_err="expected stop to appear exactly once, saw $stop_count_c"
fi

if [[ "$test_c_ok" -eq 1 ]]; then
    pass "(c) exec failure on book 1 exits non-zero and calls stop exactly once"
else
    fail "(c) exec failure on book 1 exits non-zero and calls stop exactly once" "$test_c_err"
fi

# ---------------------------------------------------------------------------
# Test (d): Log file is valid JSON per line with usage_before and usage_after.
# ---------------------------------------------------------------------------
test_d_ok=1
test_d_err=""

if [[ ! -s "$LOG_A" ]]; then
    test_d_ok=0
    test_d_err="log file missing or empty: $LOG_A"
else
    if ! python3 - "$LOG_A" > "${WORK_TMP}/py_d.out" 2>&1 <<'PYEOF'
import json
import sys

path = sys.argv[1]
required_keys = {"step", "book", "start", "end", "seconds", "bytes", "ok", "detail"}
steps = []
with open(path, "r", encoding="utf-8") as handle:
    lines = [line.rstrip("\n") for line in handle if line.strip()]

if not lines:
    raise SystemExit("log file has no JSON lines")

for idx, line in enumerate(lines, start=1):
    obj = json.loads(line)
    if not isinstance(obj, dict):
        raise SystemExit(f"line {idx} is not a JSON object")
    missing = required_keys - set(obj.keys())
    if missing:
        raise SystemExit(f"line {idx} missing keys: {sorted(missing)}")
    if not isinstance(obj["ok"], bool):
        raise SystemExit(f"line {idx} field 'ok' is not boolean")
    steps.append(obj["step"])

if "usage_before" not in steps:
    raise SystemExit("missing usage_before step")
if "usage_after" not in steps:
    raise SystemExit("missing usage_after step")
PYEOF
    then
        test_d_ok=0
        test_d_err="$(cat "${WORK_TMP}/py_d.out")"
    fi
fi

if [[ "$test_d_ok" -eq 1 ]]; then
    pass "(d) run_log.jsonl is valid JSON per line with usage_before and usage_after"
else
    fail "(d) run_log.jsonl is valid JSON per line with usage_before and usage_after" "$test_d_err"
fi

# ---------------------------------------------------------------------------
# Test (e): run_batch.sh --help exits 0.
# ---------------------------------------------------------------------------
help_out="$(bash "$RUNNER" --help 2>&1)"
rc_e=$?
if [[ "$rc_e" -eq 0 ]] && [[ "$help_out" == *"--input-dir"* ]] && [[ "$help_out" == *"--model-url"* ]]; then
    pass "(e) run_batch.sh --help exits 0"
else
    fail "(e) run_batch.sh --help exits 0" "exit code $rc_e"
fi

# ---------------------------------------------------------------------------
# Tests (f) and (g): a dropped setup connection and a hung, silent setup exec are
# both retried, the books still finish, and stop is called exactly once.
# ---------------------------------------------------------------------------
for variant in f g; do
    out_v="${WORK_TMP}/out_${variant}"
    root_v="${WORK_TMP}/fake_root_${variant}"
    calls_v="${WORK_TMP}/calls_${variant}.log"
    if [[ "$variant" == "f" ]]; then
        label="(f) dropped setup connection is retried and the run completes"
        flaky=1; hang=""
    else
        label="(g) silent hung setup exec is killed, retried and the run completes"
        flaky=""; hang=1
    fi
    FAKE_COLAB_ROOT="$root_v" FAKE_COLAB_CALLS="$calls_v" \
    FAKE_COLAB_FLAKY_SETUP="$flaky" FAKE_COLAB_HANG_SETUP="$hang" SB_EXEC_IDLE_LIMIT=6 \
        bash "$RUNNER" \
            --input-dir "$INPUT_EPUB_DIR" \
            --output-dir "$out_v" \
            --model-url "$TEST_MODEL_URL" \
            --session "test-${variant}" \
            --colab "$FAKE_COLAB" > "${WORK_TMP}/stdout_${variant}.log" 2>&1
    rc_v=$?
    setup_calls="$(grep -c 'vm_setup\.py' "$calls_v" || true)"
    stop_calls="$(grep -c '^stop' "$calls_v" || true)"
    if [[ "$rc_v" -eq 0 && -s "${out_v}/title-of-book_alpha.zip" && -s "${out_v}/title-of-book_beta.zip" \
          && "$setup_calls" -eq 2 && "$stop_calls" -eq 1 ]]; then
        pass "$label"
    else
        fail "$label" "rc=$rc_v setup_calls=$setup_calls stop_calls=$stop_calls (see ${WORK_TMP}/stdout_${variant}.log)"
    fi
done
pkill -f 'sleep 3600' 2>/dev/null || true

# ---------------------------------------------------------------------------
# Test (h): --shard 1/2 and 2/2 split the books with no overlap and no gaps.
# ---------------------------------------------------------------------------
for s in 1 2; do
    FAKE_COLAB_ROOT="${WORK_TMP}/fake_root_h${s}" FAKE_COLAB_CALLS="${WORK_TMP}/calls_h${s}.log" \
        bash "$RUNNER" --input-dir "$INPUT_EPUB_DIR" --output-dir "${WORK_TMP}/out_h${s}" \
            --model-url "$TEST_MODEL_URL" --session "test-h${s}" --shard "${s}/2" \
            --colab "$FAKE_COLAB" > "${WORK_TMP}/stdout_h${s}.log" 2>&1
done
h1="$(ls "${WORK_TMP}/out_h1"/*.zip 2>/dev/null | xargs -n1 basename 2>/dev/null)"
h2="$(ls "${WORK_TMP}/out_h2"/*.zip 2>/dev/null | xargs -n1 basename 2>/dev/null)"
if [[ "$h1" == "title-of-book_alpha.zip" && "$h2" == "title-of-book_beta.zip" ]]; then
    pass "(h) --shard 1/2 and 2/2 split the books with no overlap"
else
    fail "(h) --shard 1/2 and 2/2 split the books with no overlap" "shard1=[$h1] shard2=[$h2]"
fi
if bash "$RUNNER" --input-dir "$INPUT_EPUB_DIR" --output-dir "${WORK_TMP}/out_hx" \
        --model-url "$TEST_MODEL_URL" --shard 3/2 --colab "$FAKE_COLAB" > /dev/null 2>&1; then
    fail "(h2) --shard 3/2 is rejected" "runner accepted it"
else
    pass "(h2) --shard 3/2 is rejected"
fi

# ---------------------------------------------------------------------------
# Test (i): a small make-folder call that hangs is timed out and retried.
# Test (j): editing run_batch.sh while it runs does not break the running copy.
# ---------------------------------------------------------------------------
FAKE_COLAB_ROOT="${WORK_TMP}/fake_root_i" FAKE_COLAB_CALLS="${WORK_TMP}/calls_i.log" \
FAKE_COLAB_HANG_DIRS=1 SB_SMALL_EXEC_TIMEOUT=5 \
    bash "$RUNNER" --input-dir "$INPUT_EPUB_DIR" --output-dir "${WORK_TMP}/out_i" \
        --model-url "$TEST_MODEL_URL" --session test-i --colab "$FAKE_COLAB" > "${WORK_TMP}/stdout_i.log" 2>&1
rc_i=$?
if [[ "$rc_i" -eq 0 && -s "${WORK_TMP}/out_i/title-of-book_alpha.zip" && -s "${WORK_TMP}/out_i/title-of-book_beta.zip" ]]; then
    pass "(i) hung make-folder call is timed out, retried and the run completes"
else
    fail "(i) hung make-folder call is timed out, retried and the run completes" "rc=$rc_i (see ${WORK_TMP}/stdout_i.log)"
fi
pkill -f 'sleep 3600' 2>/dev/null || true

RUNNER_COPY="${WORK_TMP}/runner_copy/colab/cli/run_batch.sh"
mkdir -p "$(dirname "$RUNNER_COPY")"
cp "${REPO_ROOT}/colab/cli/"* "$(dirname "$RUNNER_COPY")/"
( cd "${WORK_TMP}/runner_copy" && git init -q && git add -A && git -c user.email=t@t -c user.name=t commit -qm t )
FAKE_COLAB_ROOT="${WORK_TMP}/fake_root_j" FAKE_COLAB_CALLS="${WORK_TMP}/calls_j.log" \
FAKE_COLAB_HANG_SETUP=1 SB_EXEC_IDLE_LIMIT=6 \
    bash "$RUNNER_COPY" --input-dir "$INPUT_EPUB_DIR" --output-dir "${WORK_TMP}/out_j" \
        --model-url "$TEST_MODEL_URL" --session test-j --colab "$FAKE_COLAB" > "${WORK_TMP}/stdout_j.log" 2>&1 &
pid_j=$!
sleep 3
printf '\n)) this line is a syntax error (( \n' >> "$RUNNER_COPY"
wait "$pid_j"
rc_j=$?
if [[ "$rc_j" -eq 0 && -s "${WORK_TMP}/out_j/title-of-book_beta.zip" ]]; then
    pass "(j) editing run_batch.sh mid-run does not break the running copy"
else
    fail "(j) editing run_batch.sh mid-run does not break the running copy" "rc=$rc_j (see ${WORK_TMP}/stdout_j.log)"
fi
pkill -f 'sleep 3600' 2>/dev/null || true

if [[ "$FAILURES" -gt 0 ]]; then
    printf 'Test suite finished with %d failure(s).\n' "$FAILURES" >&2
    exit 1
fi

printf 'All 11 tests passed.\n'
exit 0
