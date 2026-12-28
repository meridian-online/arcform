#!/usr/bin/env bash
# The runner image's acceptance tests. Each test starts a fresh stub (stub/stub.py:
# a credential exchange, an S3-compatible store and a git forge) on a private
# Docker network, runs the image once against it with `docker run --platform
# linux/arm64`, and checks the exit code, the stub's record and the console output the
# image uploaded. Nothing leaves the machine.
#
#   runner/tests/run.sh [IMAGE]     IMAGE defaults to arc-runner
#
# Exits 0 when every test passes.
set -euo pipefail

image=${1:-arc-runner}
here=$(cd "$(dirname "$0")" && pwd)
stub_image=arc-runner-stub
id=$$
net="arc-runner-test-$id"
stub="arc-runner-stub-$id"
out=$(mktemp -d)

cleanup() {
  docker rm -f "$stub" >/dev/null 2>&1 || true
  docker network rm "$net" >/dev/null 2>&1 || true
  rm -rf "$out"
}
trap cleanup EXIT

docker build --quiet -f "$here/stub/Dockerfile" -t "$stub_image" "$here" >/dev/null
docker network create "$net" >/dev/null

passed=0
failed=0
current=""
problems=()

expect() { # expect DESCRIPTION COMMAND...: record a failed expectation
  local what=$1
  shift
  if ! "$@"; then
    problems+=("$current: $what")
  fi
}

start_stub() { # start_stub RUN_ID TOKEN LIFETIME [EXCHANGE_FAILS] [PUT_DELAY] [HISTORY]
  docker rm -f "$stub" >/dev/null 2>&1 || true
  docker run --detach --name "$stub" --network "$net" --network-alias stub \
    -e STUB_RUN_ID="$1" -e STUB_RUN_TOKEN="$2" -e STUB_LIFETIME="$3" \
    -e STUB_EXCHANGE_FAILS="${4:-0}" -e STUB_PUT_DELAY="${5:-0}" -e STUB_HISTORY="${6:-}" \
    "$stub_image" >/dev/null
  for _ in $(seq 1 50); do
    if docker exec "$stub" python3 -I /stub/stub.py --state >/dev/null 2>&1; then return 0; fi
    sleep 0.2
  done
  echo "the stub did not start" >&2
  docker logs "$stub" >&2
  exit 1
}

state() { docker exec "$stub" python3 -I /stub/stub.py --state; }

run_image() { # run_image RUN_ID TOKEN PROTOCOL_REF [FORGE_URL]: the exit code; output in $out/<test>.out
  local code=0
  docker run --rm --platform linux/arm64 --network "$net" \
    -e RUN_ID="$1" -e RUN_TOKEN="$2" -e PROTOCOL_REF="$3" \
    -e CREDENTIAL_EXCHANGE_URL=http://stub:8080 \
    -e PROTOCOL_FORGE_URL="${4:-http://stub:8080/git}" \
    -e ARC_RUNNER_INSECURE_HTTP=1 \
    "$image" >"$out/$current.out" 2>&1 || code=$?
  echo "$code"
}

start_detached() { # start_detached RUN_ID TOKEN PROTOCOL_REF [FORGE_URL]: the container's id
  docker run --detach --platform linux/arm64 --network "$net" \
    -e RUN_ID="$1" -e RUN_TOKEN="$2" -e PROTOCOL_REF="$3" \
    -e CREDENTIAL_EXCHANGE_URL=http://stub:8080 \
    -e PROTOCOL_FORGE_URL="${4:-http://stub:8080/git}" \
    -e ARC_RUNNER_INSECURE_HTTP=1 \
    "$image"
}

stop_when() { # stop_when CID TEXT [DELAY]: DELAY seconds after the container's output shows TEXT, stop it as ECS would; sets code and stopped_in
  local cid=$1 text=$2 delay=${3:-0} started
  for _ in $(seq 1 100); do
    docker logs "$cid" 2>&1 | grep -qF -- "$text" && break
    sleep 0.1
  done
  sleep "$delay"
  started=$(date +%s)
  docker stop --time 30 "$cid" >/dev/null
  stopped_in=$(($(date +%s) - started))
  code=$(docker wait "$cid")
  docker logs "$cid" >"$out/$current.out" 2>&1
  docker rm "$cid" >/dev/null
}

uploaded_log() { # uploaded_log RUN_ID: the console output the image wrote, or nothing
  state | jq -r --arg k "sub_test/runs/$1/run.log" '.objects[$k].text // empty'
}

uploaded() { # uploaded RUN_ID NAME: the object NAME the image wrote under its run's prefix, or nothing
  state | jq -r --arg k "sub_test/runs/$1/$2" '.objects[$k].text // empty'
}

keys_under() { # keys_under RUN_ID: every key the image wrote under its run's prefix, one per line, sorted
  state | jq -r --arg p "sub_test/runs/$1/" '.objects | keys[] | select(startswith($p)) | ltrimstr($p)' | sort
}

no_credential_in_objects() { # no object holds an issued credential part or renewal token
  local secret texts
  texts=$(state | jq -r '.objects[].text // empty')
  while read -r secret; do
    [[ -z $secret ]] && continue
    grep -qF -- "$secret" <<<"$texts" && return 1
  done < <(state | jq -r '.issued[] | .access_key_id, .secret_access_key, .session_token' && state | jq -r '.renewal_tokens[]')
  return 0
}

begin() {
  current=$1
  problems=()
}

end() {
  if ((${#problems[@]} == 0)); then
    passed=$((passed + 1))
    echo "ok      $current"
  else
    failed=$((failed + 1))
    echo "FAILED  $current"
    printf '          %s\n' "${problems[@]}"
    echo "        --- the image's output:"
    sed 's/^/        | /' "$out/$current.out"
  fi
}

contains() { grep -qF -- "$2" <<<"$1"; }
lacks() { ! grep -qF -- "$2" <<<"$1"; }
equals() { [[ $1 == "$2" ]]; }
at_least() { (($1 >= $2)); }

# Commits are made when the stub image is built; read them once.
start_stub probe probe-token 900
pinned=$(state | jq -r '.commits.sample[0]')
head_commit=$(state | jq -r '.commits.sample[1]')
fails_second=$(state | jq -r '.commits["fails-second"][0]')
prints_env=$(state | jq -r '.commits["prints-env"][0]')
slow=$(state | jq -r '.commits.slow[0]')
with_outputs=$(state | jq -r '.commits["with-outputs"][0]')
skipped_output=$(state | jq -r '.commits["skipped-output"][0]')
output_symlink=$(state | jq -r '.commits["output-symlink"][0]')
output_rewritten=$(state | jq -r '.commits["output-rewritten"][0]')
output_space=$(state | jq -r '.commits["output-space"][0]')
two_records=$(state | jq -r '.commits["two-records"][0]')
slow_upload=$(state | jq -r '.commits["slow-upload"][0]')
open_dataset_tools=$(state | jq -r '.commits["open-dataset-tools"][0]')
compares_history=$(state | jq -r '.commits["compares-history"][0]')
webhook_refused=$(state | jq -r '.commits["webhook-refused"][0]')

# ---------------------------------------------------------------------------
begin runs_pinned_protocol
run="run-pinned-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/sample@$pinned")
log=$(uploaded_log "$run")
expect "exit code 0, not $code" equals "$code" 0
expect "one exchange" equals "$(state | jq '.exchanges')" 1
expect "the console output is written under sub_test/runs/$run/" contains "$(state | jq -r '.puts[].key')" "sub_test/runs/$run/run.log"
expect "no upload refused" equals "$(state | jq '.rejected_puts | length')" 0
expect "the pinned commit ran" contains "$log" "sample - the pinned commit ran"
expect "the branch head did not run" lacks "$log" "the branch head ran"
expect "the head commit differs from the pinned one" lacks "$pinned" "$head_commit"
expect "the console output names the run and the reference" contains "$log" "run $run: test/sample@$pinned"
expect "the console output holds no terminal colour codes" lacks "$log" $'\e['
end

# ---------------------------------------------------------------------------
begin runs_open_dataset_tools
run="run-tools-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/open-dataset-tools@$open_dataset_tools")
log=$(uploaded_log "$run")
expect "exit code 0, not $code" equals "$code" 0
expect "python3 is on the step's PATH" contains "$log" "Python 3."
expect "uv is on the step's PATH" contains "$log" "uv 0."
expect "finetype is on the step's PATH" contains "$log" "finetype 0."
expect "the finetype extension loads from FINETYPE_DUCKDB_EXT" contains "$log" "tools - finetype extension v"
expect "an op: uv@1 step ran its script" contains "$log" "tools - uv ran the script: hello from the uv step on python 3."
end

# ---------------------------------------------------------------------------
begin fails_named_step
run="run-fails-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/fails-second@$fails_second")
log=$(uploaded_log "$run")
expect "exit code 13 (the run step), not $code" equals "$code" 13
expect "the console output is written" contains "$log" "arc-runner:"
expect "the first step ran" contains "$log" "first - ok"
expect "the console output names the failing step" contains "$log" "failed at run: step 'second' failed"
expect "the third step did not run" lacks "$log" "third - should never run"
expect "the image's last line names the failing step" contains "$(grep 'failed at' "$out/$current.out" | tail -n 1)" "step 'second' failed"
end

# ---------------------------------------------------------------------------
begin token_and_credential_kept_out_of_step_env
run="run-env-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/prints-env@$prints_env")
log=$(uploaded_log "$run")
expect "exit code 0, not $code" equals "$code" 0
expect "the step printed its environment" contains "$log" "RUN_ID=$run"
expect "the step ran as protocol" contains "$log" "HOME=/home/protocol"
expect "the one-time token is not in the console output" lacks "$log" "$token"
expect "RUN_TOKEN is not in the step's environment" lacks "$log" "RUN_TOKEN"
while read -r secret; do
  expect "an issued credential part or renewal token is not in the console output" lacks "$log" "$secret"
done < <(state | jq -r '.issued[] | .access_key_id, .secret_access_key, .session_token' && state | jq -r '.renewal_tokens[]')
end

# ---------------------------------------------------------------------------
begin renews_credential_while_running
run="run-slow-1"
token=$(openssl rand -hex 24)
# Credentials last 4 seconds; the Protocol runs for 7.
start_stub "$run" "$token" 4
code=$(run_image "$run" "$token" "test/slow@$slow")
log=$(uploaded_log "$run")
expect "exit code 0, not $code" equals "$code" 0
expect "at least one renewal, not $(state | jq '.renewals')" at_least "$(state | jq '.renewals')" 1
expect "the console output was signed with a renewed credential" equals \
  "$(state | jq -r '[.puts[].access_key_id] | map(. != $first) | all' --arg first "$(state | jq -r '.issued[0].access_key_id')")" true
expect "the step finished" contains "$log" "slow - done"
expect "no renewal refused" equals "$(state | jq '.renewal_refusals')" 0
end

# ---------------------------------------------------------------------------
begin uploads_the_log_when_stopped
run="run-stop-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
# Stop it once its seven-second step has started, as a Spot interruption would.
stop_when "$(start_detached "$run" "$token" "test/slow@$slow")" "slow - started"
log=$(uploaded_log "$run")
expect "exit code 15 (interrupted), not $code" equals "$code" 15
expect "the console output is written and names the interruption" contains "$log" "failed at interrupted: stopped during run"
expect "the step did not finish" lacks "$log" "slow - done"
expect "it stopped within ten seconds, not $stopped_in" at_least 10 "$stopped_in"
end

# ---------------------------------------------------------------------------
begin uploads_the_log_when_stopped_during_fetch
run="run-stall-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
# This forge never answers, so the fetch is under way when the stop comes.
stop_when "$(start_detached "$run" "$token" "test/sample@$pinned" http://stub:8080/stall)" "run $run:"
log=$(uploaded_log "$run")
expect "exit code 15 (interrupted), not $code" equals "$code" 15
expect "the console output is written and names the fetch" contains "$log" "failed at interrupted: stopped during fetch"
expect "it stopped within ten seconds, not $stopped_in" at_least 10 "$stopped_in"
end

# ---------------------------------------------------------------------------
begin fails_a_stalled_fetch
run="run-stall-2"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
# The same silent git server, left alone: the fetch gives up after a minute
# under 1 KB/s. This test takes that minute.
code=$(run_image "$run" "$token" "test/sample@$pinned" http://stub:8080/stall)
log=$(uploaded_log "$run")
expect "exit code 12 (fetch), not $code" equals "$code" 12
expect "the console output names the fetch" contains "$log" "failed at fetch: could not fetch test/sample"
expect "the console output gives git's reason" contains "$log" "Operation too slow"
end

# ---------------------------------------------------------------------------
begin refuses_a_reference_without_a_full_commit
run="run-ref-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/sample@main")
expect "exit code 10 (inputs), not $code" equals "$code" 10
expect "the token is not spent" equals "$(state | jq '.exchanges')" 0
expect "the output names the reference" contains "$(cat "$out/$current.out")" "PROTOCOL_REF must be"
code=$(run_image "$run" "$token" "test/sample@$(openssl rand -hex 32)")
expect "a 64-digit commit exits 10 (inputs), not $code" equals "$code" 10
expect "the token is still not spent" equals "$(state | jq '.exchange_posts')" 0
end

# ---------------------------------------------------------------------------
begin does_not_repeat_an_exchange_that_was_answered
run="run-once-1"
token=$(openssl rand -hex 24)
# The exchange spends the token, then answers 503.
start_stub "$run" "$token" 900 503
code=$(run_image "$run" "$token" "test/sample@$pinned")
expect "exit code 11 (exchange), not $code" equals "$code" 11
expect "one exchange request, not $(state | jq '.exchange_posts')" equals "$(state | jq '.exchange_posts')" 1
end

# ---------------------------------------------------------------------------
begin fails_fetch_of_an_unknown_commit
run="run-fetch-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
missing=$(openssl rand -hex 20)
code=$(run_image "$run" "$token" "test/sample@$missing")
log=$(uploaded_log "$run")
expect "exit code 12 (fetch), not $code" equals "$code" 12
expect "the console output names the fetch" contains "$log" "failed at fetch: could not fetch test/sample at $missing"
end

# ---------------------------------------------------------------------------
begin refuses_a_spent_token
run="run-spent-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
first=$(run_image "$run" "$token" "test/sample@$pinned")
code=$(run_image "$run" "$token" "test/sample@$pinned")
expect "the first run exits 0, not $first" equals "$first" 0
expect "the second exits 11 (exchange), not $code" equals "$code" 11
expect "the stub refused one exchange" equals "$(state | jq '.exchange_refusals')" 1
end

# ---------------------------------------------------------------------------
begin runs_pinned_protocol_with_outputs
run="run-outputs-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/with-outputs@$with_outputs")
log=$(uploaded_log "$run")
record=$(state | jq -r --arg k "sub_test/runs/$run/run.json" '.objects[$k].text // empty')
expect "exit code 0, not $code" equals "$code" 0
expect "no upload refused" equals "$(state | jq '.rejected_puts | length')" 0
expect "run.json is written" contains "$(keys_under "$run")" "run.json"
expect "run.log is written" contains "$(keys_under "$run")" "run.log"
expect "the record names the published Protocol it ran" equals "$(jq -r .run.protocol.reference <<<"$record")" "test/with-outputs@$with_outputs"
expect "the record lists four files" equals "$(jq '[.outputs[].files[]] | length' <<<"$record")" 4
expect "the record lists the nested file" contains "$(jq -r '.outputs[].files[].path' <<<"$record")" "build/parts/sub/b.txt"
while IFS=$'\t' read -r path sha; do
  expect "outputs/$path is uploaded with the record's sha256" equals \
    "$(state | jq -r --arg k "sub_test/runs/$run/outputs/$path" '.objects[$k].sha256 // empty')" "$sha"
done < <(jq -r '.outputs[].files[] | "\(.path)\t\(.sha256)"' <<<"$record")
expect "the uploads run in the record's order, run.json after the outputs, the console output last" equals \
  "$(state | jq -r --arg p "sub_test/runs/$run/" '[.puts[].key | ltrimstr($p)] | join(" ")')" \
  "checks.json outputs/build/out.parquet outputs/build/parts/ edge .txt outputs/build/parts/a.txt outputs/build/parts/sub/b.txt run.json run.log"
expect "the console output counts the outputs" contains "$log" "wrote 2 outputs: 4 files"
end

# ---------------------------------------------------------------------------
begin skips_an_output_whose_block_said_no
run="run-skipped-output-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/skipped-output@$skipped_output")
log=$(uploaded_log "$run")
record=$(state | jq -r --arg k "sub_test/runs/$run/run.json" '.objects[$k].text // empty')
expect "exit code 0, not $code" equals "$code" 0
expect "no upload refused" equals "$(state | jq '.rejected_puts | length')" 0
expect "only the made output is uploaded" equals "$(keys_under "$run")" $'checks.json\noutputs/build/always.parquet\nrun.json\nrun.log'
expect "run.json marks the skipped output not_made with no files" equals \
  "$(jq -r '.outputs[] | select(.path == "build/skipped.parquet") | "\(.not_made):\(.files | length)"' <<<"$record")" "true:0"
expect "checks.json records the skipped check under not_run" equals \
  "$(uploaded "$run" checks.json | jq -r '.checks.not_run')" "1"
expect "the console output reports skipped checks in checks.json" contains "$log" "0 passed, 0 warned, 0 failed, 1 not run"
expect "the console output counts the made and skipped outputs apart" contains "$log" "wrote 1 output, 1 not made this time: 1 files"
end

# ---------------------------------------------------------------------------
begin uploads_no_outputs_when_a_step_fails
run="run-fails-2"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/fails-second@$fails_second")
expect "exit code 13 (the run step), not $code" equals "$code" 13
expect "only checks.json and run.log are written" equals "$(keys_under "$run")" $'checks.json\nrun.log'
expect "checks.json says the run failed" equals "$(uploaded "$run" checks.json | jq -r .status)" failed
end

# ---------------------------------------------------------------------------
begin refuses_an_output_outside_the_checkout
run="run-symlink-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/output-symlink@$output_symlink")
log=$(uploaded_log "$run")
expect "exit code 14 (outputs), not $code" equals "$code" 14
expect "the console output names the refused output" contains "$log" "output build/out.txt is refused: it is a symlink"
expect "only checks.json and run.log are written" equals "$(keys_under "$run")" $'checks.json\nrun.log'
expect "no uploaded object holds a credential part" no_credential_in_objects
end

# ---------------------------------------------------------------------------
begin refuses_an_output_changed_after_the_run
run="run-rewritten-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/output-rewritten@$output_rewritten")
log=$(uploaded_log "$run")
expect "exit code 14 (outputs), not $code" equals "$code" 14
expect "the console output names the changed output" contains "$log" "output build/out.txt changed after arc recorded it"
expect "neither the output nor run.json is written" equals "$(keys_under "$run")" $'checks.json\nrun.log'
end

# ---------------------------------------------------------------------------
begin uploads_an_output_with_a_space_in_its_name
run="run-space-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/output-space@$output_space")
expect "exit code 0, not $code" equals "$code" 0
expect "no upload refused" equals "$(state | jq '.rejected_puts | length')" 0
expect "the output keeps its name" equals "$(keys_under "$run")" $'checks.json\noutputs/build/my out.csv\nrun.json\nrun.log'
expect "its bytes arrived" equals \
  "$(state | jq -r --arg k "sub_test/runs/$run/outputs/build/my out.csv" '.objects[$k].text // empty')" $'a,b\n1,2'
end

# ---------------------------------------------------------------------------
begin refuses_more_than_one_run_log
run="run-records-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/two-records@$two_records")
log=$(uploaded_log "$run")
expect "exit code 14 (outputs), not $code" equals "$code" 14
expect "the console output says how many records" contains "$log" "expected one run log under build/.arcform/runs/, found 2"
expect "the console output names the leftover record" contains "$log" "20260101-000000-leftover.json"
expect "only run.log is written" equals "$(keys_under "$run")" "run.log"
end

# ---------------------------------------------------------------------------
begin stopped_during_output_upload
run="run-stop-outputs-1"
token=$(openssl rand -hex 24)
# Each output's PUT waits five seconds, so the stop comes mid-upload.
start_stub "$run" "$token" 900 0 5
stop_when "$(start_detached "$run" "$token" "test/slow-upload@$slow_upload")" "uploading the run's outputs" 2
log=$(uploaded_log "$run")
expect "exit code 15 (interrupted), not $code" equals "$code" 15
expect "the console output names the interruption" contains "$log" "failed at interrupted: stopped during the output upload"
expect "run.log is written" contains "$(keys_under "$run")" "run.log"
expect "run.json is not written" lacks "$(keys_under "$run")" "run.json"
expect "the second output is not written" lacks "$(keys_under "$run")" "outputs/build/b.bin"
expect "it stopped within ten seconds, not $stopped_in" at_least 10 "$stopped_in"
end

# ---------------------------------------------------------------------------
begin restores_history_and_fails_a_halved_count
run="run-history-1"
token=$(openssl rand -hex 24)
# One earlier record counted 200 codes; the run counts 50. The second is gone.
start_stub "$run" "$token" 900 0 0 "before-200.json gone.json"
code=$(run_image "$run" "$token" "test/compares-history@$compares_history")
log=$(uploaded_log "$run")
checks=$(uploaded "$run" checks.json)
expect "exit code 13 (the run step), not $code" equals "$code" 13
expect "both records were asked for" equals "$(state | jq -r '.record_gets | join(" ")')" "before-200.json gone.json"
expect "the console output counts the restored record and the gone one" contains "$log" "restored 1 earlier run logs; 1 were gone"
expect "the comparison check failed" contains "$log" "check 'halved' failed"
expect "the console output names no record URL" lacks "$log" "/records/"
expect "checks.json and run.log are written, not run.json" equals "$(keys_under "$run")" $'checks.json\nrun.log'
expect "checks.json says the run failed" equals "$(jq -r .status <<<"$checks")" failed
expect "checks.json names the failed check, its severity and risk" equals \
  "$(jq -c '.failed_checks' <<<"$checks")" \
  '[{"name":"halved","severity":"error","risk":"a row count under half the previous run'"'"'s means rows went missing","rows_returned":1}]'
expect "checks.json holds no sample rows" lacks "$checks" "sample"
end

# ---------------------------------------------------------------------------
begin restores_history_and_uploads_its_own_record
run="run-history-2"
token=$(openssl rand -hex 24)
# The earlier record counted 60 codes, so 50 is not under half.
start_stub "$run" "$token" 900 0 0 "before-60.json"
code=$(run_image "$run" "$token" "test/compares-history@$compares_history")
log=$(uploaded_log "$run")
record=$(uploaded "$run" run.json)
expect "exit code 0, not $code" equals "$code" 0
expect "the console output counts the restored record" contains "$log" "restored 1 earlier run logs"
expect "run.json is this run's record, not the restored one" lacks "$(jq -r .run.run_id <<<"$record")" "20260102-000000-before"
expect "run.json records the passing check" equals "$(jq -c .run.checks <<<"$record")" '{"passed":1,"warned":0,"failed":0}'
expect "checks.json says the run passed" equals "$(uploaded "$run" checks.json | jq -r .status)" passed
expect "checks.json, run.json and run.log are written" equals "$(keys_under "$run")" $'checks.json\nrun.json\nrun.log'
end

# ---------------------------------------------------------------------------
begin fails_history_the_store_cannot_serve
run="run-history-3"
token=$(openssl rand -hex 24)
# The second record's store answers 500, which curl tries again and gives up on.
start_stub "$run" "$token" 900 0 0 "before-60.json fails-500.json"
code=$(run_image "$run" "$token" "test/compares-history@$compares_history")
log=$(uploaded_log "$run")
expect "exit code 16 (history), not $code" equals "$code" 16
expect "the console output names the record and the answer" contains "$log" "failed at history: could not fetch earlier run log 2 of 2: the store answered 500"
expect "the Protocol did not run" lacks "$log" "check 'halved'"
expect "the console output names no record URL" lacks "$log" "/records/"
expect "only run.log is written" equals "$(keys_under "$run")" "run.log"
end

# ---------------------------------------------------------------------------
begin fails_history_that_is_not_a_run_log
run="run-history-4"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900 0 0 "not-a-record.json"
code=$(run_image "$run" "$token" "test/compares-history@$compares_history")
log=$(uploaded_log "$run")
expect "exit code 16 (history), not $code" equals "$code" 16
expect "the console output says the record is not a run log" contains "$log" "failed at history: earlier run log 1 of 1 is not a run log"
expect "the Protocol did not run" lacks "$log" "check 'halved'"
expect "the console output names no record URL" lacks "$log" "/records/"
expect "only run.log is written" equals "$(keys_under "$run")" "run.log"
end

# ---------------------------------------------------------------------------
begin refuses_a_webhook_to_a_metadata_address
run="run-webhook-1"
token=$(openssl rand -hex 24)
start_stub "$run" "$token" 900
code=$(run_image "$run" "$token" "test/webhook-refused@$webhook_refused")
log=$(uploaded_log "$run")
record=$(uploaded "$run" run.json)
expect "exit code 0, not $code" equals "$code" 0
expect "the console output says the webhook was refused" contains "$log" \
  "the notify webhook was not delivered: the receiver's address is private, loopback, link-local or a cloud metadata address"
expect "the record says nothing was sent" equals "$(jq -c '.run.notify | {delivered, attempts}' <<<"$record")" '{"delivered":false,"attempts":0}'
expect "the console output does not name the address" lacks "$log" "169.254.169.254"
expect "checks.json says the run warned" equals "$(uploaded "$run" checks.json | jq -r .status)" warned
expect "checks.json names the warning" equals "$(uploaded "$run" checks.json | jq -r '.failed_checks[].name')" odd
end

echo
echo "$passed passed, $failed failed"
((failed == 0))
