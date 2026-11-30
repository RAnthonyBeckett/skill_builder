#!/usr/bin/env bash
# Local runner that drives `skill_builder batch` on a Google Colab GPU VM using
# the official Google Colab CLI (`colab`), moving one book at a time between
# local folders without Google Drive.
#
# Usage:
#   bash colab/cli/run_batch.sh --input-dir DIR --output-dir DIR --model-url URL [options]

set -uo pipefail

# Bash reads a script while it runs, so editing this file during a long batch would break
# the running copy. Run from a private snapshot instead.
if [[ -z "${SB_RUNNER_SNAPSHOT:-}" ]]; then
    _snap="$(mktemp "${TMPDIR:-/tmp}/sb_run_batch.XXXXXX")"
    cp "${BASH_SOURCE[0]}" "$_snap"
    SB_RUNNER_SNAPSHOT="$_snap" SB_SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)" \
        exec bash "$_snap" "$@"
fi
trap 'rm -f "$SB_RUNNER_SNAPSHOT"' EXIT

SCRIPT_DIR="${SB_SCRIPT_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

INPUT_DIR=""
OUTPUT_DIR=""
MODEL_URL=""
MODEL_SHA256=""
GPU="L4"
SESSION=""
LOG_FILE=""
COLAB_CMD="colab"
SHARD=""

VM_CREATED=0
VM_STOPPED=0
TMP_WORK_DIR=""

usage() {
    cat <<'EOF'
Usage:
  bash colab/cli/run_batch.sh --input-dir DIR --output-dir DIR --model-url URL [options]

Run skill_builder batch on a Google Colab GPU VM from a local terminal using
the official Google Colab CLI (`colab`), without a browser notebook or Google Drive.

Required options:
  --input-dir DIR       Local folder containing .epub books (directly or one folder below)
  --output-dir DIR      Local folder where finished <slug>.zip archives and state.db are saved
  --model-url URL       Direct HTTPS download URL for the GGUF model file on the VM

Optional options:
  --model-sha256 HEX    Expected SHA-256 hex digest to verify the downloaded GGUF model
  --gpu NAME            Colab GPU type passed to `colab new --gpu` (default: L4)
  --session NAME        Colab session name (default: sb-YYYYMMDD-HHMMSS)
  --log FILE            Path for JSON-lines run log (default: <output-dir>/run_log.jsonl)
  --shard N/M           Process only every M-th book starting at book N (1-based) of the
                        sorted list, so M runners on M VMs split one folder. Give each
                        runner its own --output-dir.
  --colab CMD           Colab CLI command or test wrapper path (default: colab)
  -h, --help            Show this help message and exit 0
EOF
}

utc_now() {
    date -u +"%Y-%m-%dT%H:%M:%SZ"
}

epoch_now() {
    date -u +"%s"
}

file_size_bytes() {
    local path="$1"
    if [[ -f "$path" && ! -L "$path" ]]; then
        wc -c < "$path" | tr -d '[:space:]'
    else
        printf '0'
    fi
}

format_bytes() {
    local b="${1:-0}"
    awk -v b="$b" 'BEGIN {
        if (b >= 1048576) printf "%.1f MB", b / 1048576.0;
        else if (b >= 1024) printf "%.1f KB", b / 1024.0;
        else printf "%d B", b;
    }'
}

json_escape() {
    local s
    s="$(printf '%s' "$1" | LC_ALL=C tr -cd '\11\12\40-\176')"
    s="${s//\\/\\\\}"
    s="${s//\"/\\\"}"
    s="${s//$'\t'/\\t}"
    s="${s//$'\n'/\\n}"
    printf '%s' "$s"
}

log_json() {
    local step="$1"
    local book="$2"
    local start_iso="$3"
    local end_iso="$4"
    local seconds="$5"
    local bytes="$6"
    local ok_bool="$7"
    local detail="$8"

    if [[ -z "$LOG_FILE" ]]; then
        return 0
    fi

    local step_esc detail_esc book_json
    step_esc="$(json_escape "$step")"
    detail_esc="$(json_escape "$detail")"
    if [[ -n "$book" ]]; then
        book_json="\"$(json_escape "$book")\""
    else
        book_json="null"
    fi

    printf '{"step":"%s","book":%s,"start":"%s","end":"%s","seconds":%d,"bytes":%d,"ok":%s,"detail":"%s"}\n' \
        "$step_esc" "$book_json" "$start_iso" "$end_iso" "$seconds" "$bytes" "$ok_bool" "$detail_esc" \
        >> "$LOG_FILE"
}

colab_exec_cmd() {
    if [[ -f "$COLAB_CMD" && ! -x "$COLAB_CMD" ]]; then
        COLAB_EXEC_CMD=(bash "$COLAB_CMD")
    else
        COLAB_EXEC_CMD=("$COLAB_CMD")
    fi
}

run_colab() {
    if [[ -f "$COLAB_CMD" && ! -x "$COLAB_CMD" ]]; then
        bash "$COLAB_CMD" "$@"
    else
        "$COLAB_CMD" "$@"
    fi
}

# Seconds without any output before a running `colab exec` is treated as hung.
# The VM scripts print a heartbeat at least every 15 s, so silence means the
# connection dropped (the CLI can hang after "Connection was lost").
EXEC_IDLE_LIMIT="${SB_EXEC_IDLE_LIMIT:-300}"

# Run `colab exec ...` with its output shown and appended to $1, killing it if it
# goes silent for EXEC_IDLE_LIMIT seconds. Returns the exec exit code (124 if killed).
exec_watched() {
    local out="$1"
    shift
    local cmd=("$COLAB_CMD")
    if [[ -f "$COLAB_CMD" && ! -x "$COLAB_CMD" ]]; then
        cmd=(bash "$COLAB_CMD")
    fi
    : > "$out"
    "${cmd[@]}" "$@" > >(tee -a "$out") 2>&1 < /dev/null &
    local pid=$!
    local last_size=0 last_change size
    last_change="$(epoch_now)"
    while kill -0 "$pid" 2>/dev/null; do
        sleep 5
        size="$(file_size_bytes "$out")"
        if [[ "$size" != "$last_size" ]]; then
            last_size="$size"
            last_change="$(epoch_now)"
        elif (( $(epoch_now) - last_change >= EXEC_IDLE_LIMIT )); then
            printf 'No output for %d s; treating the connection as lost.\n' "$EXEC_IDLE_LIMIT" | tee -a "$out" >&2
            kill "$pid" 2>/dev/null
            sleep 2
            kill -9 "$pid" 2>/dev/null
            wait "$pid" 2>/dev/null
            return 124
        fi
    done
    wait "$pid"
}

# Run one line of Python in the session's kernel by piping it to `colab exec`.
# Used instead of `colab ssh`, which needs a local SSH key.
vm_python() {
    local attempt out
    for attempt in 1 2 3; do
        # A small command answers in seconds; the CLI can hang forever after a dropped connection.
        if out="$(printf '%s\n' "$1" | timeout "${SB_SMALL_EXEC_TIMEOUT:-120}" "${COLAB_EXEC_CMD[@]}" exec -s "$SESSION" --timeout 60 2>&1)"; then
            printf '%s\n' "$out"
            return 0
        fi
        sleep 5
    done
    printf '%s\n' "$out"
    return 1
}

find_companion_pdf() {
    local epub_path="$1"
    local slug="$2"
    local epub_dir
    epub_dir="$(dirname "$epub_path")"

    # 1. Same-stem .pdf directly beside the EPUB.
    local cand="${epub_dir}/${slug}.pdf"
    if [[ -f "$cand" && ! -L "$cand" ]]; then
        printf '%s' "$cand"
        return 0
    fi

    # 2. Sibling tree where the last /epub/ directory segment is replaced by /pdf/.
    local with_slash="${epub_dir}/"
    if [[ "$with_slash" == *"/epub/"* ]]; then
        local prefix="${with_slash%/epub/*}"
        local suffix="${with_slash##*/epub/}"
        cand="${prefix}/pdf/${suffix}${slug}.pdf"
        if [[ -f "$cand" && ! -L "$cand" ]]; then
            printf '%s' "$cand"
            return 0
        fi
    fi

    # 3. Fallback: replace "epub" with "pdf" anywhere in the directory path.
    if [[ "$epub_dir" == *"epub"* ]]; then
        cand="${epub_dir//epub/pdf}/${slug}.pdf"
        if [[ -f "$cand" && ! -L "$cand" ]]; then
            printf '%s' "$cand"
            return 0
        fi
    fi

    # 4. Uppercase fallback: replace "EPUB" with "PDF" in the directory path.
    if [[ "$epub_dir" == *"EPUB"* ]]; then
        cand="${epub_dir//EPUB/PDF}/${slug}.pdf"
        if [[ -f "$cand" && ! -L "$cand" ]]; then
            printf '%s' "$cand"
            return 0
        fi
    fi

    return 1
}

download_atomic() {
    local remote_path="$1"
    local local_final="$2"
    local local_part="${local_final}.part"
    local err_out=""

    rm -f "$local_part"
    if err_out="$(run_colab download -s "$SESSION" "$remote_path" "$local_part" 2>&1)"; then
        if [[ -f "$local_part" && ! -L "$local_part" ]]; then
            mv -f "$local_part" "$local_final"
            return 0
        fi
        rm -f "$local_part"
        printf '%s' "download finished without creating local file"
        return 1
    else
        rm -f "$local_part"
        printf '%s' "$err_out"
        return 1
    fi
}

cleanup_on_exit() {
    local rc=$?
    trap - EXIT INT TERM

    if [[ "$VM_CREATED" -eq 1 && "$VM_STOPPED" -eq 0 ]]; then
        VM_STOPPED=1

        local stop_start stop_end stop_t0 stop_t1 stop_secs stop_out stop_ok stop_detail
        stop_start="$(utc_now)"
        stop_t0="$(epoch_now)"
        if stop_out="$(run_colab stop -s "$SESSION" 2>&1)"; then
            stop_ok="true"
            stop_detail="${stop_out:-stopped session $SESSION}"
        else
            stop_ok="false"
            stop_detail="colab stop failed: ${stop_out:-unknown error}"
        fi
        stop_end="$(utc_now)"
        stop_t1="$(epoch_now)"
        stop_secs=$((stop_t1 - stop_t0))
        log_json "stop" "" "$stop_start" "$stop_end" "$stop_secs" 0 "$stop_ok" "$stop_detail"
        printf 'Stopped VM session %s (%d s).\n' "$SESSION" "$stop_secs"

        local st_start st_end st_t0 st_t1 st_secs st_out st_ok st_detail
        st_start="$(utc_now)"
        st_t0="$(epoch_now)"
        if st_out="$(run_colab status 2>&1)"; then
            st_ok="true"
            st_detail="${st_out:-status checked}"
        else
            st_ok="false"
            st_detail="colab status failed: ${st_out:-unknown error}"
        fi
        st_end="$(utc_now)"
        st_t1="$(epoch_now)"
        st_secs=$((st_t1 - st_t0))
        log_json "status" "" "$st_start" "$st_end" "$st_secs" 0 "$st_ok" "$st_detail"
        printf 'Checked Colab status (%d s).\n' "$st_secs"
    fi

    if [[ -n "$TMP_WORK_DIR" && -d "$TMP_WORK_DIR" ]]; then
        rm -rf "$TMP_WORK_DIR"
    fi
    rm -f "${SB_RUNNER_SNAPSHOT:-}"

    exit "$rc"
}

on_signal_int() {
    printf 'Received SIGINT; stopping VM session %s.\n' "$SESSION" >&2
    exit 130
}

on_signal_term() {
    printf 'Received SIGTERM; stopping VM session %s.\n' "$SESSION" >&2
    exit 143
}

# Parse command-line arguments.
while [[ $# -gt 0 ]]; do
    case "$1" in
        --input-dir)
            [[ $# -lt 2 ]] && { echo "Error: --input-dir requires a directory argument." >&2; exit 2; }
            INPUT_DIR="$2"
            shift 2
            ;;
        --input-dir=*)
            INPUT_DIR="${1#*=}"
            shift
            ;;
        --output-dir)
            [[ $# -lt 2 ]] && { echo "Error: --output-dir requires a directory argument." >&2; exit 2; }
            OUTPUT_DIR="$2"
            shift 2
            ;;
        --output-dir=*)
            OUTPUT_DIR="${1#*=}"
            shift
            ;;
        --model-url)
            [[ $# -lt 2 ]] && { echo "Error: --model-url requires a URL argument." >&2; exit 2; }
            MODEL_URL="$2"
            shift 2
            ;;
        --model-url=*)
            MODEL_URL="${1#*=}"
            shift
            ;;
        --model-sha256)
            [[ $# -lt 2 ]] && { echo "Error: --model-sha256 requires a hex digest argument." >&2; exit 2; }
            MODEL_SHA256="$2"
            shift 2
            ;;
        --model-sha256=*)
            MODEL_SHA256="${1#*=}"
            shift
            ;;
        --gpu)
            [[ $# -lt 2 ]] && { echo "Error: --gpu requires a GPU name." >&2; exit 2; }
            GPU="$2"
            shift 2
            ;;
        --gpu=*)
            GPU="${1#*=}"
            shift
            ;;
        --session)
            [[ $# -lt 2 ]] && { echo "Error: --session requires a session name." >&2; exit 2; }
            SESSION="$2"
            shift 2
            ;;
        --session=*)
            SESSION="${1#*=}"
            shift
            ;;
        --log)
            [[ $# -lt 2 ]] && { echo "Error: --log requires a file path." >&2; exit 2; }
            LOG_FILE="$2"
            shift 2
            ;;
        --log=*)
            LOG_FILE="${1#*=}"
            shift
            ;;
        --shard)
            [[ $# -lt 2 ]] && { echo "Error: --shard requires N/M, for example 1/2." >&2; exit 2; }
            SHARD="$2"
            shift 2
            ;;
        --shard=*)
            SHARD="${1#*=}"
            shift
            ;;
        --colab)
            [[ $# -lt 2 ]] && { echo "Error: --colab requires a command path." >&2; exit 2; }
            COLAB_CMD="$2"
            shift 2
            ;;
        --colab=*)
            COLAB_CMD="${1#*=}"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Error: unknown option '$1'. Run with --help to see valid options." >&2
            exit 2
            ;;
    esac
done

if [[ -z "$INPUT_DIR" ]]; then
    echo "Error: --input-dir is required." >&2
    exit 2
fi
if [[ -z "$OUTPUT_DIR" ]]; then
    echo "Error: --output-dir is required." >&2
    exit 2
fi
if [[ -z "$MODEL_URL" ]]; then
    echo "Error: --model-url is required." >&2
    exit 2
fi
if [[ ! -d "$INPUT_DIR" || -L "$INPUT_DIR" ]]; then
    echo "Error: --input-dir does not exist or is not a real directory: $INPUT_DIR" >&2
    exit 2
fi
if [[ -L "$OUTPUT_DIR" ]]; then
    echo "Error: --output-dir cannot be a symbolic link: $OUTPUT_DIR" >&2
    exit 2
fi

SHARD_N=1
SHARD_M=1
if [[ -n "$SHARD" ]]; then
    if [[ ! "$SHARD" =~ ^([0-9]+)/([0-9]+)$ ]] || (( BASH_REMATCH[1] < 1 || BASH_REMATCH[1] > BASH_REMATCH[2] )); then
        echo "Error: --shard must be N/M with 1 <= N <= M, got '$SHARD'." >&2
        exit 2
    fi
    SHARD_N="${BASH_REMATCH[1]}"
    SHARD_M="${BASH_REMATCH[2]}"
fi

mkdir -p "$OUTPUT_DIR"

if [[ -z "$SESSION" ]]; then
    SESSION="sb-$(date -u +%Y%m%d-%H%M%S)"
fi
if [[ -z "$LOG_FILE" ]]; then
    LOG_FILE="${OUTPUT_DIR}/run_log.jsonl"
fi
mkdir -p "$(dirname "$LOG_FILE")"

# books_done.tsv: "<epub file stem>\t<zip name>" for every zip this runner has downloaded.
MANIFEST="${OUTPUT_DIR}/books_done.tsv"
book_is_done() {
    local stem="$1" zip_name
    [[ -f "$MANIFEST" ]] || return 1
    while IFS=$'\t' read -r s zip_name; do
        if [[ "$s" == "$stem" && -f "${OUTPUT_DIR}/${zip_name}" ]]; then
            return 0
        fi
    done < "$MANIFEST"
    return 1
}

colab_exec_cmd
TMP_WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/sb_colab_cli.XXXXXX")"
trap cleanup_on_exit EXIT
trap on_signal_int INT
trap on_signal_term TERM

# Step 1: log `colab usage` before creating the VM.
t0="$(epoch_now)"
start_iso="$(utc_now)"
if usage_out="$(run_colab usage 2>&1)"; then
    usage_ok="true"
else
    usage_ok="false"
fi
t1="$(epoch_now)"
end_iso="$(utc_now)"
secs=$((t1 - t0))
log_json "usage_before" "" "$start_iso" "$end_iso" "$secs" 0 "$usage_ok" "${usage_out:-}"
printf 'Checked Colab usage before run (%d s).\n' "$secs"

# Step 2: create the Colab VM session. From here, the EXIT/INT/TERM trap stops it once.
t0="$(epoch_now)"
start_iso="$(utc_now)"
if new_out="$(run_colab new -s "$SESSION" --gpu "$GPU" 2>&1)"; then
    VM_CREATED=1
    t1="$(epoch_now)"
    end_iso="$(utc_now)"
    secs=$((t1 - t0))
    log_json "new" "" "$start_iso" "$end_iso" "$secs" 0 "true" "${new_out:-created session $SESSION on $GPU}"
    printf 'Created VM session %s with GPU %s (%d s).\n' "$SESSION" "$GPU" "$secs"
else
    t1="$(epoch_now)"
    end_iso="$(utc_now)"
    secs=$((t1 - t0))
    log_json "new" "" "$start_iso" "$end_iso" "$secs" 0 "false" "${new_out:-colab new failed}"
    printf 'Error: failed to create VM session %s: %s\n' "$SESSION" "${new_out:-unknown error}" >&2
    exit 1
fi

# Step 3: build source tarball from git HEAD and upload it to /content/skill_builder_src.tar.gz.
TMP_TAR="${TMP_WORK_DIR}/skill_builder_src.tar.gz"
t0="$(epoch_now)"
start_iso="$(utc_now)"
if archive_out="$(git -C "$REPO_ROOT" archive --format=tar.gz -o "$TMP_TAR" HEAD 2>&1)"; then
    tar_bytes="$(file_size_bytes "$TMP_TAR")"
    t1="$(epoch_now)"
    end_iso="$(utc_now)"
    secs=$((t1 - t0))
    log_json "archive_source" "" "$start_iso" "$end_iso" "$secs" "$tar_bytes" "true" "archived git HEAD"
    printf 'Packed repository source (%s in %d s).\n' "$(format_bytes "$tar_bytes")" "$secs"
else
    t1="$(epoch_now)"
    end_iso="$(utc_now)"
    secs=$((t1 - t0))
    log_json "archive_source" "" "$start_iso" "$end_iso" "$secs" 0 "false" "${archive_out:-git archive failed}"
    printf 'Error: git archive failed: %s\n' "${archive_out:-unknown error}" >&2
    exit 1
fi

t0="$(epoch_now)"
start_iso="$(utc_now)"
if up_out="$(run_colab upload -s "$SESSION" "$TMP_TAR" /content/skill_builder_src.tar.gz 2>&1)"; then
    t1="$(epoch_now)"
    end_iso="$(utc_now)"
    secs=$((t1 - t0))
    log_json "upload_source" "" "$start_iso" "$end_iso" "$secs" "$tar_bytes" "true" "uploaded /content/skill_builder_src.tar.gz"
    printf 'Source tarball uploaded (%s in %d s).\n' "$(format_bytes "$tar_bytes")" "$secs"
else
    t1="$(epoch_now)"
    end_iso="$(utc_now)"
    secs=$((t1 - t0))
    log_json "upload_source" "" "$start_iso" "$end_iso" "$secs" "$tar_bytes" "false" "${up_out:-upload failed}"
    printf 'Error: failed to upload source tarball: %s\n' "${up_out:-unknown error}" >&2
    exit 1
fi

# Step 4: upload existing OUTPUT_DIR/state.db if present so skill_builder batch can resume.
if [[ -f "${OUTPUT_DIR}/state.db" && ! -L "${OUTPUT_DIR}/state.db" ]]; then
    db_bytes="$(file_size_bytes "${OUTPUT_DIR}/state.db")"
    vm_python "import os; os.makedirs('/content/out', exist_ok=True)" >/dev/null 2>&1
    t0="$(epoch_now)"
    start_iso="$(utc_now)"
    if up_db_out="$(run_colab upload -s "$SESSION" "${OUTPUT_DIR}/state.db" /content/out/state.db 2>&1)"; then
        t1="$(epoch_now)"
        end_iso="$(utc_now)"
        secs=$((t1 - t0))
        log_json "upload_state_db" "" "$start_iso" "$end_iso" "$secs" "$db_bytes" "true" "uploaded existing state.db"
        printf 'Existing state.db uploaded (%s in %d s).\n' "$(format_bytes "$db_bytes")" "$secs"
    else
        t1="$(epoch_now)"
        end_iso="$(utc_now)"
        secs=$((t1 - t0))
        log_json "upload_state_db" "" "$start_iso" "$end_iso" "$secs" "$db_bytes" "false" "${up_db_out:-upload failed}"
        printf 'Error: failed to upload existing state.db: %s\n' "${up_db_out:-unknown error}" >&2
        exit 1
    fi
fi

# Step 5: run vm_setup.py on the VM and require [READY].
setup_args=(exec -s "$SESSION" -f "${SCRIPT_DIR}/vm_setup.py" --timeout 0 --env "MODEL_URL=${MODEL_URL}")
if [[ -n "$MODEL_SHA256" ]]; then
    setup_args+=(--env "MODEL_SHA256=${MODEL_SHA256}")
fi

# Wait until the kernel answers before sending real work (a fresh VM can drop the first call).
ready_ok=0
for attempt in 1 2 3 4 5; do
    if vm_python 'print("vm-ok")' 2>/dev/null | grep -q 'vm-ok'; then
        ready_ok=1
        break
    fi
    printf 'VM kernel not answering yet (attempt %d of 5); waiting 15 s.\n' "$attempt"
    sleep 15
done
if [[ "$ready_ok" -ne 1 ]]; then
    now_iso="$(utc_now)"
    log_json "kernel_ready" "" "$now_iso" "$now_iso" 0 0 "false" "kernel did not answer after 5 attempts"
    printf 'Error: the VM kernel never answered.\n' >&2
    exit 1
fi

setup_out="${TMP_WORK_DIR}/vm_setup.out"
t0="$(epoch_now)"
start_iso="$(utc_now)"
# vm_setup.py skips finished stages, so a dropped connection is retried safely.
for attempt in 1 2 3; do
    exec_watched "$setup_out" "${setup_args[@]}"
    setup_rc=$?
    if [[ "$setup_rc" -eq 0 ]] && grep -Fq '[READY]' "$setup_out"; then
        break
    fi
    if grep -Fq '[FAILED]' "$setup_out"; then
        break
    fi
    printf 'VM setup connection dropped (attempt %d of 3); retrying.\n' "$attempt" >&2
    sleep 10
done
t1="$(epoch_now)"
end_iso="$(utc_now)"
secs=$((t1 - t0))

if [[ "$setup_rc" -eq 0 ]] && grep -Fq '[READY]' "$setup_out"; then
    log_json "vm_setup" "" "$start_iso" "$end_iso" "$secs" 0 "true" "VM ready"
    printf 'VM setup finished and reported ready (%d s).\n' "$secs"
else
    fail_detail="vm_setup exited ${setup_rc} without [READY]"
    log_json "vm_setup" "" "$start_iso" "$end_iso" "$secs" 0 "false" "$fail_detail"
    printf 'Error: VM setup failed (%s).\n' "$fail_detail" >&2
    exit 1
fi

# Step 6: discover books (*.epub directly in INPUT_DIR or one folder below, sorted) and process one by one.
EPUB_FILES=()
epub_pos=0
while IFS= read -r epub_entry; do
    if [[ -n "$epub_entry" && -f "$epub_entry" && ! -L "$epub_entry" ]]; then
        epub_pos=$((epub_pos + 1))
        if (( (epub_pos - SHARD_N) % SHARD_M == 0 )); then
            EPUB_FILES+=("$epub_entry")
        fi
    fi
done < <(find "$INPUT_DIR" -maxdepth 2 -type f -name '*.epub' | LC_ALL=C sort)

TOTAL_BOOKS="${#EPUB_FILES[@]}"
ALL_BOOKS_OK=1
printf 'Found %d book(s) in %s.\n' "$TOTAL_BOOKS" "$INPUT_DIR"

book_idx=0
if [[ "$TOTAL_BOOKS" -gt 0 ]]; then
for epub_path in "${EPUB_FILES[@]}"; do
    book_idx=$((book_idx + 1))
    epub_name="$(basename "$epub_path")"
    slug="${epub_name%.epub}"
    # skill_builder names each zip after the book's title, not its file name, so the
    # manifest records which zip(s) each file produced.
    if book_is_done "$slug"; then
        now_iso="$(utc_now)"
        log_json "book_skip" "$slug" "$now_iso" "$now_iso" 0 0 "true" "skipped, already done"
        printf 'Book %d/%d (%s): skipped, already done.\n' "$book_idx" "$TOTAL_BOOKS" "$slug"
        continue
    fi

    # Make the book's folder on the VM, then upload the EPUB.
    if ! vm_python "import os; os.makedirs('/content/in/${slug}', exist_ok=True); os.makedirs('/content/out', exist_ok=True); print('DIRS-OK')" | grep -q 'DIRS-OK'; then
        now_iso="$(utc_now)"
        log_json "make_dirs" "$slug" "$now_iso" "$now_iso" 0 0 "false" "could not create /content/in/${slug} on the VM"
        printf 'Book %d/%d (%s): could not create its folder on the VM.\n' "$book_idx" "$TOTAL_BOOKS" "$slug" >&2
        ALL_BOOKS_OK=0
        continue
    fi
    epub_bytes="$(file_size_bytes "$epub_path")"
    t0="$(epoch_now)"
    start_iso="$(utc_now)"
    if up_epub_out="$(run_colab upload -s "$SESSION" "$epub_path" "/content/in/${slug}/${slug}.epub" 2>&1)"; then
        t1="$(epoch_now)"
        end_iso="$(utc_now)"
        secs=$((t1 - t0))
        log_json "upload_epub" "$slug" "$start_iso" "$end_iso" "$secs" "$epub_bytes" "true" "uploaded EPUB"
        printf 'Book %d/%d uploaded (%s in %d s).\n' "$book_idx" "$TOTAL_BOOKS" "$(format_bytes "$epub_bytes")" "$secs"
    else
        t1="$(epoch_now)"
        end_iso="$(utc_now)"
        secs=$((t1 - t0))
        log_json "upload_epub" "$slug" "$start_iso" "$end_iso" "$secs" "$epub_bytes" "false" "${up_epub_out:-upload failed}"
        printf 'Book %d/%d (%s): EPUB upload failed (%d s).\n' "$book_idx" "$TOTAL_BOOKS" "$slug" "$secs" >&2
        ALL_BOOKS_OK=0
        continue
    fi

    # Upload companion PDF if found beside the EPUB or in a sibling pdf tree.
    if pdf_path="$(find_companion_pdf "$epub_path" "$slug")"; then
        pdf_bytes="$(file_size_bytes "$pdf_path")"
        t0="$(epoch_now)"
        start_iso="$(utc_now)"
        if up_pdf_out="$(run_colab upload -s "$SESSION" "$pdf_path" "/content/in/${slug}/${slug}.pdf" 2>&1)"; then
            t1="$(epoch_now)"
            end_iso="$(utc_now)"
            secs=$((t1 - t0))
            log_json "upload_pdf" "$slug" "$start_iso" "$end_iso" "$secs" "$pdf_bytes" "true" "uploaded companion PDF"
            printf 'Book %d/%d companion PDF uploaded (%s in %d s).\n' "$book_idx" "$TOTAL_BOOKS" "$(format_bytes "$pdf_bytes")" "$secs"
        else
            t1="$(epoch_now)"
            end_iso="$(utc_now)"
            secs=$((t1 - t0))
            log_json "upload_pdf" "$slug" "$start_iso" "$end_iso" "$secs" "$pdf_bytes" "false" "${up_pdf_out:-upload failed}"
            printf 'Book %d/%d (%s): companion PDF upload failed (%d s).\n' "$book_idx" "$TOTAL_BOOKS" "$slug" "$secs" >&2
            ALL_BOOKS_OK=0
            continue
        fi
    fi

    # Execute vm_batch_one.py for this book.
    book_out="${TMP_WORK_DIR}/book_${book_idx}.out"
    t0="$(epoch_now)"
    start_iso="$(utc_now)"
    # skill_builder resumes finished chapters from state.db, so a dropped connection is retried.
    for attempt in 1 2 3; do
        exec_watched "$book_out" exec -s "$SESSION" -f "${SCRIPT_DIR}/vm_batch_one.py" \
            --timeout 0 \
            --env "SB_BOOK_DIR=/content/in/${slug}"
        exec_rc=$?
        if grep -Eq '^\[RESULT\] [0-9]+$' "$book_out"; then
            break
        fi
        printf 'Book %d/%d connection dropped (attempt %d of 3); retrying.\n' "$book_idx" "$TOTAL_BOOKS" "$attempt" >&2
        sleep 10
    done
    t1="$(epoch_now)"
    end_iso="$(utc_now)"
    secs=$((t1 - t0))

    result_line="$(grep -E '^\[RESULT\] [0-9]+$' "$book_out" | tail -n 1 || true)"
    book_result=""
    if [[ -n "$result_line" ]]; then
        book_result="${result_line#\[RESULT\] }"
    fi

    book_succeeded=0
    if [[ "$exec_rc" -eq 0 && "$book_result" == "0" ]]; then
        book_succeeded=1
        log_json "batch_one" "$slug" "$start_iso" "$end_iso" "$secs" 0 "true" "result 0"
        printf 'Book %d/%d (%s) built (%d s).\n' "$book_idx" "$TOTAL_BOOKS" "$slug" "$secs"
    else
        ALL_BOOKS_OK=0
        if [[ -n "$book_result" ]]; then
            batch_detail="skill_builder batch exited ${book_result} (exec exit ${exec_rc})"
        else
            batch_detail="vm_batch_one failed with exec exit ${exec_rc} and no [RESULT]"
        fi
        log_json "batch_one" "$slug" "$start_iso" "$end_iso" "$secs" 0 "false" "$batch_detail"
        printf 'Book %d/%d (%s) failed: %s (%d s).\n' "$book_idx" "$TOTAL_BOOKS" "$slug" "$batch_detail" "$secs" >&2
    fi

    # Download every zip on the VM that is not local yet (if result was 0).
    if [[ "$book_succeeded" -eq 1 ]]; then
        got_zip=0
        while IFS= read -r zip_name; do
            [[ -z "$zip_name" || -f "${OUTPUT_DIR}/${zip_name}" ]] && continue
            t0="$(epoch_now)"
            start_iso="$(utc_now)"
            if dl_err="$(download_atomic "/content/out/${zip_name}" "${OUTPUT_DIR}/${zip_name}")"; then
                zip_bytes="$(file_size_bytes "${OUTPUT_DIR}/${zip_name}")"
                t1="$(epoch_now)"
                end_iso="$(utc_now)"
                secs=$((t1 - t0))
                log_json "download_zip" "$slug" "$start_iso" "$end_iso" "$secs" "$zip_bytes" "true" "downloaded ${zip_name}"
                printf 'Book %d/%d zip downloaded: %s (%s in %d s).\n' "$book_idx" "$TOTAL_BOOKS" "$zip_name" "$(format_bytes "$zip_bytes")" "$secs"
                printf '%s\t%s\n' "$slug" "$zip_name" >> "$MANIFEST"
                got_zip=1
            else
                t1="$(epoch_now)"
                end_iso="$(utc_now)"
                secs=$((t1 - t0))
                log_json "download_zip" "$slug" "$start_iso" "$end_iso" "$secs" 0 "false" "${dl_err:-download failed}"
                printf 'Book %d/%d (%s): failed to download %s (%d s).\n' "$book_idx" "$TOTAL_BOOKS" "$slug" "$zip_name" "$secs" >&2
            fi
        done < <(vm_python "import os; print('\n'.join('ZIP:'+n for n in sorted(os.listdir('/content/out')) if n.endswith('.zip')))" 2>/dev/null | sed -n 's/^ZIP://p')
        if [[ "$got_zip" -ne 1 ]]; then
            ALL_BOOKS_OK=0
            now_iso="$(utc_now)"
            log_json "download_zip" "$slug" "$now_iso" "$now_iso" 0 0 "false" "no new zip found in /content/out"
            printf 'Book %d/%d (%s): no new zip found on the VM.\n' "$book_idx" "$TOTAL_BOOKS" "$slug" >&2
        fi
    fi

    # ALWAYS download /content/out/state.db to OUTPUT_DIR atomically.
    t0="$(epoch_now)"
    start_iso="$(utc_now)"
    if dl_db_err="$(download_atomic "/content/out/state.db" "${OUTPUT_DIR}/state.db")"; then
        db_bytes="$(file_size_bytes "${OUTPUT_DIR}/state.db")"
        t1="$(epoch_now)"
        end_iso="$(utc_now)"
        secs=$((t1 - t0))
        log_json "download_state_db" "$slug" "$start_iso" "$end_iso" "$secs" "$db_bytes" "true" "downloaded state.db"
        printf 'Book %d/%d state.db synced (%s in %d s).\n' "$book_idx" "$TOTAL_BOOKS" "$(format_bytes "$db_bytes")" "$secs"
    else
        t1="$(epoch_now)"
        end_iso="$(utc_now)"
        secs=$((t1 - t0))
        log_json "download_state_db" "$slug" "$start_iso" "$end_iso" "$secs" 0 "false" "${dl_db_err:-state.db not downloaded}"
        printf 'Book %d/%d (%s): state.db not downloaded (%d s).\n' "$book_idx" "$TOTAL_BOOKS" "$slug" "$secs" >&2
    fi

    # Remove this book's input directory from the VM to reclaim disk space.
    t0="$(epoch_now)"
    start_iso="$(utc_now)"
    if rm_out="$(vm_python "import shutil; shutil.rmtree('/content/in/${slug}', ignore_errors=True)" 2>&1)"; then
        t1="$(epoch_now)"
        end_iso="$(utc_now)"
        secs=$((t1 - t0))
        log_json "cleanup_book" "$slug" "$start_iso" "$end_iso" "$secs" 0 "true" "removed /content/in/${slug}"
        printf 'Book %d/%d input cleaned from VM (%d s).\n' "$book_idx" "$TOTAL_BOOKS" "$secs"
    else
        t1="$(epoch_now)"
        end_iso="$(utc_now)"
        secs=$((t1 - t0))
        log_json "cleanup_book" "$slug" "$start_iso" "$end_iso" "$secs" 0 "false" "${rm_out:-cleanup failed}"
        printf 'Book %d/%d (%s): VM input cleanup failed (%d s).\n' "$book_idx" "$TOTAL_BOOKS" "$slug" "$secs" >&2
    fi
done
fi

# Step 7: download SKILL_ROUTER.md and router.json if present (missing is not an error).
for router_file in "SKILL_ROUTER.md" "router.json"; do
    t0="$(epoch_now)"
    start_iso="$(utc_now)"
    if dl_r_err="$(download_atomic "/content/out/${router_file}" "${OUTPUT_DIR}/${router_file}")"; then
        r_bytes="$(file_size_bytes "${OUTPUT_DIR}/${router_file}")"
        t1="$(epoch_now)"
        end_iso="$(utc_now)"
        secs=$((t1 - t0))
        log_json "download_router" "" "$start_iso" "$end_iso" "$secs" "$r_bytes" "true" "downloaded ${router_file}"
        printf 'Downloaded %s (%s in %d s).\n' "$router_file" "$(format_bytes "$r_bytes")" "$secs"
    else
        t1="$(epoch_now)"
        end_iso="$(utc_now)"
        secs=$((t1 - t0))
        log_json "download_router" "" "$start_iso" "$end_iso" "$secs" 0 "true" "${router_file} not present on VM"
        printf '%s not present on VM; continuing.\n' "$router_file"
    fi
done

# Step 8: log `colab usage` after the batch; the EXIT trap then stops the VM and logs `colab status`.
t0="$(epoch_now)"
start_iso="$(utc_now)"
if usage_after_out="$(run_colab usage 2>&1)"; then
    usage_after_ok="true"
else
    usage_after_ok="false"
fi
t1="$(epoch_now)"
end_iso="$(utc_now)"
secs=$((t1 - t0))
log_json "usage_after" "" "$start_iso" "$end_iso" "$secs" 0 "$usage_after_ok" "${usage_after_out:-}"
printf 'Checked Colab usage after run (%d s).\n' "$secs"

# Exit 0 only if every discovered book ended with a zip.
final_rc=0
if [[ "$ALL_BOOKS_OK" -ne 1 ]]; then
    final_rc=1
fi
if [[ "$TOTAL_BOOKS" -gt 0 ]]; then
    for epub_path in "${EPUB_FILES[@]}"; do
        epub_name="$(basename "$epub_path")"
        slug="${epub_name%.epub}"
        if ! book_is_done "$slug"; then
            final_rc=1
        fi
    done
fi

exit "$final_rc"
