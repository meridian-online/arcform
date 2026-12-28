#!/usr/bin/env bash
# arc-runner: the hosted runner's entrypoint. One run of one pinned Protocol:
#
#   inputs    read RUN_ID, RUN_TOKEN, PROTOCOL_REF and the two service URLs
#   exchange  trade the one-time token for a short-lived storage credential
#   fetch     fetch the Protocol's repository at its pinned commit
#   history   restore the earlier run logs the exchange's reply names into
#             the checkout's runs folder, so measure_history reads them
#   run       `arc run` as the unprivileged user `protocol`, renewing the
#             credential in the background while it runs; then, whenever arc
#             wrote a run log, upload checks.json, the run's status and the
#             checks that warned or failed, which the control plane emails from
#   outputs   after a run that succeeded, upload each file arc's run log
#             lists under the Protocol's declared outputs, then the record
#             itself as run.json, the sign that every output arrived
#   upload    write the console output where the exchange's reply said
#
# It exits 0 when the run and the upload succeed. Otherwise it exits with the
# code of the first step that failed, and its last line names that step:
#
#   10 inputs   11 exchange   12 fetch   13 run   14 outputs or upload
#   15 interrupted   16 history
#
# The credential, the renewal token and the console output stay in a directory only
# root can read. No Protocol step sees them: steps run as `protocol`, with an
# environment built from nothing (see as_protocol).
set -euo pipefail
umask 077

readonly STATE=/run/arc-runner
readonly LOG="$STATE/run.log"
readonly PROTOCOL_USER=protocol
readonly PROTOCOL_HOME=/home/protocol
readonly WORK="$PROTOCOL_HOME/protocol"
readonly SAFE_PATH=/usr/local/bin:/usr/bin:/bin

# Characters each value may hold. Tokens and credential parts go into curl's
# configuration on stdin, so a value that could hold a quote, a backslash or a
# newline is refused before it gets there.
readonly TOKEN_RE='^[A-Za-z0-9._~+/=-]{1,4096}$'
readonly RUN_ID_RE='^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$'
readonly NAME_RE='[A-Za-z0-9][A-Za-z0-9._-]{0,99}'
readonly REF_RE="^($NAME_RE)/($NAME_RE)@([0-9a-f]{40})\$"
readonly BUCKET_RE='^[a-z0-9][a-z0-9.-]{1,62}$'
readonly REGION_RE='^[a-z0-9-]{1,32}$'
readonly PREFIX_RE='^([A-Za-z0-9_.-]+/)+$'
# A run id as arc names its record <run_id>.json.
readonly RECORD_ID_RE='^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$'
# The most earlier run logs one run restores, and the largest one it takes.
readonly MAX_HISTORY=100
readonly MAX_HISTORY_BYTES=16777216
# One PUT carries up to 5 GiB; a larger output is refused, not split.
readonly MAX_OUTPUT_BYTES=5368709120

log_open=0      # 1 once run.log exists; 0 again once its upload has begun
finishing=0     # 1 once finish has begun
step=inputs     # the step under way, and its exit code
step_code=10
renew_pid=""
child_pid=""    # the git command or arc run under way, run in the background so a signal is handled at once
tail_pid=""
interrupted=0
protocol_ran=0  # 1 once arc run has ended
uploading_outputs=0  # 1 while the outputs step runs
upload_pid=""   # the curl of an upload under way, run in the background as child_pid is

say() {
  if [[ $log_open == 1 ]]; then
    printf 'arc-runner: %s\n' "$*" | tee -a "$LOG" >&2
  else
    printf 'arc-runner: %s\n' "$*" >&2
  fi
}

# as_protocol CMD...: run CMD as `protocol`, with no capabilities, no way to
# gain privileges, and an environment holding only what protocol_cmd lists.
# protocol_cmd is set once the inputs are read.
protocol_cmd=()
as_protocol() {
  "${protocol_cmd[@]}" "$@"
}

# require_url NAME VALUE: the value is an https URL, or http when the test-only
# ARC_RUNNER_INSECURE_HTTP=1 is set.
require_url() {
  local name=$1 value=$2
  if [[ $value =~ ^https://[^[:space:]\"\\]+$ ]]; then return 0; fi
  if [[ ${ARC_RUNNER_INSECURE_HTTP:-} == 1 && $value =~ ^http://[^[:space:]\"\\]+$ ]]; then
    return 0
  fi
  return 1
}

stop_renewal() {
  if [[ -n $renew_pid ]]; then
    kill "$renew_pid" 2>/dev/null || true
    wait "$renew_pid" 2>/dev/null || true
    renew_pid=""
  fi
}

# finish CODE STEP [DETAIL]: upload the console output if there is one, then exit. CODE 0
# is success; otherwise STEP is named on the last line.
finish() {
  local code=$1 step=$2 detail=${3:-}
  local upload_ok=1
  finishing=1
  # The console output's upload is never stopped as an output's would be.
  uploading_outputs=0
  if [[ $code != 0 ]]; then
    say "failed at $step${detail:+: $detail}"
  else
    say "run succeeded"
  fi
  if [[ $log_open == 1 ]]; then
    log_open=0
    if ! upload_log; then
      upload_ok=0
      printf 'arc-runner: failed at upload: the console output was not written\n' >&2
    fi
  fi
  stop_renewal
  if [[ $code == 0 && $upload_ok == 0 ]]; then
    exit 14
  fi
  exit "$code"
}

# shellcheck disable=SC2317,SC2329 # invoked by the trap below
on_signal() {
  interrupted=1
  # An upload under way finishes, and keeps the exit code it was given.
  [[ $finishing == 1 ]] && return 0
  if [[ $uploading_outputs == 1 ]]; then
    # The outputs step sees `interrupted`, abandons the rest and goes to the
    # log: a Spot interruption gives two minutes, and the console output matters more
    # than a partial set of outputs.
    if [[ -n $upload_pid ]]; then kill -TERM "$upload_pid" 2>/dev/null || true; fi
    return 0
  fi
  if [[ -n $child_pid ]]; then
    # wait_child sees `interrupted` and finishes once the child has stopped.
    kill -TERM "$child_pid" 2>/dev/null || true
    # The child has ten seconds to stop before it is killed.
    (
      sleep 10
      kill -KILL "$child_pid" 2>/dev/null || true
    ) &
  elif [[ $protocol_ran == 1 ]]; then
    finish 15 interrupted "stopped after the Protocol ran"
  else
    finish 15 interrupted "stopped during $step"
  fi
}
trap on_signal TERM INT

# A command that fails under `set -e` outside the checks above still ends in
# finish, so the console output is uploaded and the exit code names the step.
# shellcheck disable=SC2317,SC2329 # invoked by the trap below
on_exit() {
  local rc=$?
  if [[ $finishing == 0 && $log_open == 1 ]]; then
    finish "$step_code" "$step" "an unexpected error (status $rc)"
  fi
}
trap on_exit EXIT

# post_json URL TOKEN OUT: POST with a bearer token, the reply body to OUT.
# Prints the HTTP status; fails when no reply came. The token may be good for
# one use only, so the POST is repeated only when curl could not resolve or
# connect to the host, and so sent nothing; never after a timeout or an error
# answer, when the server may already have spent the token.
post_json() {
  local url=$1 token=$2 out=$3 attempt rc status
  for attempt in 1 2 3 4; do
    rc=0
    status=$(printf 'header = "Authorization: Bearer %s"\n' "$token" |
      curl --config - --silent --show-error --output "$out" --write-out '%{http_code}' \
        --connect-timeout 10 --max-time 30 \
        -X POST -H 'Accept: application/json' "$url") || rc=$?
    case $rc in
      0) printf '%s' "$status"; return 0 ;;
      6 | 7) ((attempt < 4)) && sleep $((attempt * 2)) ;;
      *) return 1 ;;
    esac
  done
  return 1
}

# store_credential REPLY: check the credential in an exchange or renewal
# reply and make it the current one. The renewal token is the exchange's and
# lasts the run: a renewal reply carries a credential and nothing else.
store_credential() {
  local reply=$1 field value expires
  for field in access_key_id secret_access_key session_token; do
    value=$(jq -r --arg f "$field" '.credential[$f] // empty' "$reply")
    [[ $value =~ $TOKEN_RE ]] || { say "the reply's credential.$field is missing or malformed"; return 1; }
  done
  expires=$(jq -r '.credential.expires_at // empty' "$reply")
  if [[ -z $expires ]] || ! date -u -d "$expires" +%s >/dev/null 2>&1; then
    say "the reply's credential.expires_at is not a time"
    return 1
  fi
  jq '.credential' "$reply" >"$STATE/credential.json.new"
  mv -f "$STATE/credential.json.new" "$STATE/credential.json"
}

# renew_once: 0 renewed, 2 try again later, 3 refused (the run is over as far
# as the control plane is concerned). 408 and 429 are worth trying again.
renew_once() {
  local status
  status=$(post_json "$EXCHANGE/v1/runs/$RUN_ID/credentials/renew" "$(<"$STATE/renewal_token")" "$STATE/renew.json") || return 2
  case $status in
    2??) store_credential "$STATE/renew.json" || return 2 ;;
    408 | 429) return 2 ;;
    4??) return 3 ;;
    *) return 2 ;;
  esac
}

# renew_loop: renew once two thirds of the current credential's life has
# passed; back off on errors; stop when the control plane refuses.
renew_loop() {
  trap - TERM INT EXIT
  local expires left wait backoff=2 rc
  while :; do
    expires=$(date -u -d "$(jq -r '.expires_at' "$STATE/credential.json")" +%s)
    left=$((expires - $(date -u +%s)))
    wait=$((left * 2 / 3))
    ((wait < 1)) && wait=1
    sleep "$wait"
    while :; do
      rc=0
      renew_once || rc=$?
      case $rc in
        0) backoff=2; break ;;
        3) say "credential renewal refused; the run's credential will lapse"; return 0 ;;
        *) say "credential renewal failed; retrying in ${backoff}s"
           sleep "$backoff"; ((backoff < 30)) && backoff=$((backoff * 2)) ;;
      esac
    done
  done
}

# url_key KEY: KEY with each /-separated segment percent-encoded once, every
# byte but A-Z a-z 0-9 - _ . ~, as S3 expects in a signed path.
url_key() {
  jq -rn --arg k "$1" '$k | split("/") | map(@uri) | join("/")'
}

# upload_file KEY PATH CONTENT_TYPE HASH: PUT PATH at <prefix>KEY in the
# bucket, HASH being its SHA-256. Signs with one credential throughout: the
# renewal loop may replace credential.json between reads, and it renames a
# whole file into place, so a copy holds one credential. curl runs in the
# background so a stop is handled at once; on_signal stops it during the
# outputs step.
upload_file() {
  local key=$1 path=$2 type=$3 hash=$4 cred="$STATE/credential.upload.json" akid secret session url rc
  cp "$STATE/credential.json" "$cred" || return 1
  akid=$(jq -r '.access_key_id' "$cred") || return 1
  secret=$(jq -r '.secret_access_key' "$cred") || return 1
  session=$(jq -r '.session_token' "$cred") || return 1
  url="$STORAGE_ENDPOINT/$STORAGE_BUCKET/$(url_key "$LOG_PREFIX$key")" || return 1
  # A transfer slower than 1 KB/s for a minute fails rather than holding the run.
  {
    printf 'user = "%s:%s"\n' "$akid" "$secret"
    printf 'header = "x-amz-security-token: %s"\n' "$session"
  } | curl --config - --fail --silent --show-error --retry 3 --globoff \
        --connect-timeout 10 --speed-limit 1000 --speed-time 60 \
        --aws-sigv4 "aws:amz:$STORAGE_REGION:s3" \
        -H "x-amz-content-sha256: $hash" \
        -H "Content-Type: $type" \
        --upload-file "$path" --output /dev/null "$url" >&2 &
  upload_pid=$!
  # A stop that came before curl started has no curl to stop yet.
  if [[ $interrupted == 1 && $uploading_outputs == 1 ]]; then
    kill -TERM "$upload_pid" 2>/dev/null || true
  fi
  while :; do
    rc=0
    wait "$upload_pid" || rc=$?
    [[ -e /proc/$upload_pid ]] && continue
    break
  done
  upload_pid=""
  return "$rc"
}

upload_log() {
  local sealed="$STATE/run.log.sealed" hash
  # Upload a copy, which the renewal loop cannot append to meanwhile, without
  # the terminal colour codes arc writes.
  sed 's/\x1b\[[0-9;?]*[ -\/]*[@-~]//g' "$LOG" >"$sealed" || return 1
  hash=$(sha256sum "$sealed" | cut -d' ' -f1) || return 1
  upload_file run.log "$sealed" 'text/plain; charset=utf-8' "$hash" || return 1
  printf 'arc-runner: wrote the console output to %s/%s\n' "$STORAGE_BUCKET" "${LOG_PREFIX}run.log" >&2
}

# inside_checkout PATH: PATH is no symlink and resolves to a regular file
# inside the checkout. Prints why not, and fails, otherwise.
inside_checkout() {
  local path=$1 real
  if [[ -L $path ]]; then echo "it is a symlink"; return 1; fi
  real=$(realpath -e -- "$path" 2>/dev/null) || { echo "it is not there"; return 1; }
  if [[ $real != "$WORK"/* ]]; then echo "it resolves outside the checkout"; return 1; fi
  if [[ ! -f $real || -L $real ]]; then echo "it is not a regular file"; return 1; fi
}

# stop_if_interrupted: end the outputs step as interrupted when a stop came.
stop_if_interrupted() {
  if [[ $interrupted == 1 ]]; then
    finish 15 interrupted "stopped during the output upload"
  fi
}

# ---- inputs -------------------------------------------------------------------

[[ $(id -u) == 0 ]] || { say "failed at inputs: the entrypoint must start as root"; exit 10; }
install -d -m 0700 "$STATE"

RUN_ID=${RUN_ID:-}
PROTOCOL_REF=${PROTOCOL_REF:-}
EXCHANGE=${CREDENTIAL_EXCHANGE_URL:-}
FORGE=${PROTOCOL_FORGE_URL:-}
run_token=${RUN_TOKEN:-}
# The token leaves the environment before anything else starts.
unset RUN_TOKEN

[[ $RUN_ID =~ $RUN_ID_RE ]] || { say "failed at inputs: RUN_ID is missing or malformed"; exit 10; }
[[ $run_token =~ $TOKEN_RE ]] || { say "failed at inputs: RUN_TOKEN is missing or malformed"; exit 10; }
if [[ $PROTOCOL_REF =~ $REF_RE ]]; then
  namespace=${BASH_REMATCH[1]}
  name=${BASH_REMATCH[2]}
  commit=${BASH_REMATCH[3]}
else
  say "failed at inputs: PROTOCOL_REF must be <namespace>/<name>@<full commit>"
  exit 10
fi
if [[ $namespace == *..* || $name == *..* || $name == *.git ]]; then
  say "failed at inputs: PROTOCOL_REF names an invalid repository"
  exit 10
fi
require_url CREDENTIAL_EXCHANGE_URL "$EXCHANGE" || { say "failed at inputs: CREDENTIAL_EXCHANGE_URL is missing or not https"; exit 10; }
require_url PROTOCOL_FORGE_URL "$FORGE" || { say "failed at inputs: PROTOCOL_FORGE_URL is missing or not https"; exit 10; }
EXCHANGE=${EXCHANGE%/}
FORGE=${FORGE%/}

protocol_cmd=(
  setpriv --reuid="$PROTOCOL_USER" --regid="$PROTOCOL_USER" --init-groups
  --no-new-privs --inh-caps=-all --bounding-set=-all
  env -i HOME="$PROTOCOL_HOME" PATH="$SAFE_PATH" LANG=C.UTF-8 NO_COLOR=1
  RUN_ID="$RUN_ID" PROTOCOL_REF="$PROTOCOL_REF"
  FINETYPE_DUCKDB_EXT="${FINETYPE_DUCKDB_EXT:-}"
  # arc's notify webhook refuses private, link-local and cloud-metadata
  # addresses, judged after DNS resolution.
  ARC_NOTIFY_PUBLIC_ONLY=1
)

# ---- exchange -----------------------------------------------------------------

step=exchange
step_code=11
reply="$STATE/exchange.json"
status=$(post_json "$EXCHANGE/v1/runs/$RUN_ID/credentials" "$run_token" "$reply") ||
  { say "failed at exchange: no reply from the credential exchange"; exit 11; }
run_token=""
[[ $status == 2?? ]] || { say "failed at exchange: the credential exchange answered $status"; exit 11; }
store_credential "$reply" || { say "failed at exchange: the reply did not hold a usable credential"; exit 11; }
renewal_token=$(jq -r '.renewal_token // empty' "$reply")
[[ $renewal_token =~ $TOKEN_RE ]] || { say "failed at exchange: the reply's renewal_token is missing or malformed"; exit 11; }
printf '%s' "$renewal_token" >"$STATE/renewal_token"
renewal_token=""

STORAGE_ENDPOINT=$(jq -r '.storage.endpoint // empty' "$reply")
STORAGE_BUCKET=$(jq -r '.storage.bucket // empty' "$reply")
STORAGE_REGION=$(jq -r '.storage.region // "auto"' "$reply")
LOG_PREFIX=$(jq -r '.run_log.prefix // empty' "$reply")
# The earlier run logs to restore, one URL a line. A URL may carry a
# signature in its query, so it is never printed.
history_list="$STATE/history.txt"
if ! jq -r --argjson max "$MAX_HISTORY" '
    (.history.records // []) as $r
    | if ($r | type) != "array" then error("history.records is not a list")
      elif ($r | length) > $max then error("history.records lists more than \($max)")
      else $r[] | if type == "string" then . else error("a history record is not a URL") end end
  ' "$reply" >"$history_list" 2>/dev/null; then
  rm -f "$reply"
  say "failed at exchange: history.records must be a list of at most $MAX_HISTORY URLs"
  exit 11
fi
rm -f "$reply"
while IFS= read -r url; do
  require_url history.records "$url" || { say "failed at exchange: a history.records entry is not an https URL"; exit 11; }
done <"$history_list"
require_url storage.endpoint "$STORAGE_ENDPOINT" || { say "failed at exchange: storage.endpoint is missing or not https"; exit 11; }
STORAGE_ENDPOINT=${STORAGE_ENDPOINT%/}
[[ $STORAGE_BUCKET =~ $BUCKET_RE ]] || { say "failed at exchange: storage.bucket is missing or malformed"; exit 11; }
[[ $STORAGE_REGION =~ $REGION_RE ]] || { say "failed at exchange: storage.region is malformed"; exit 11; }
if [[ ! $LOG_PREFIX =~ $PREFIX_RE || /$LOG_PREFIX == */../* || /$LOG_PREFIX == */./* || $LOG_PREFIX != */runs/"$RUN_ID"/ && $LOG_PREFIX != runs/"$RUN_ID"/ ]]; then
  say "failed at exchange: run_log.prefix must be a folder ending runs/$RUN_ID/"
  exit 11
fi

# From here on the run has somewhere to write its log.
: >"$LOG"
log_open=1
say "run $RUN_ID: $PROTOCOL_REF"

renew_loop &
renew_pid=$!

# start_child CMD...: start CMD as `protocol` in the background, its output
# appended to the console output. A simple command, not as_protocol, so that $! is the
# process that becomes CMD (setpriv and env each exec the next) and a signal
# sent to it reaches CMD. Bash runs a trap only between commands, so a
# foreground child would hold off a stop until it ended.
start_child() {
  "${protocol_cmd[@]}" "$@" >>"$LOG" 2>&1 &
  child_pid=$!
}

# wait_child: wait for the child; return its status, or finish as
# interrupted when a signal arrived meanwhile.
wait_child() {
  local rc
  while :; do
    rc=0
    wait "$child_pid" || rc=$?
    # A trapped signal ends the wait early, while the child is still running
    # or not yet reaped, and its /proc entry is still there; waiting again
    # reaps it.
    [[ -e /proc/$child_pid ]] && continue
    break
  done
  child_pid=""
  if [[ $interrupted == 1 ]]; then
    [[ -n $tail_pid ]] && wait "$tail_pid" 2>/dev/null
    finish 15 interrupted "stopped during $step"
  fi
  return "$rc"
}

# run_child CMD...: start_child, then wait_child.
run_child() {
  start_child "$@"
  wait_child
}

# ---- fetch --------------------------------------------------------------------

step=fetch
step_code=12
repo_url="$FORGE/$namespace/$name.git"
install -d -o "$PROTOCOL_USER" -g "$PROTOCOL_USER" -m 0755 "$WORK"
cd "$WORK"
# A transfer slower than 1 KB/s for a minute fails, so a stalled server ends
# the step rather than holding the run.
if ! run_child git init --quiet "$WORK" ||
  ! run_child git -C "$WORK" -c http.lowSpeedLimit=1000 -c http.lowSpeedTime=60 \
    fetch --quiet --depth 1 --no-tags "$repo_url" "$commit" ||
  ! run_child git -C "$WORK" -c advice.detachedHead=false checkout --quiet --detach FETCH_HEAD; then
  finish 12 fetch "could not fetch $namespace/$name at $commit"
fi
head=$(as_protocol git -C "$WORK" rev-parse 'HEAD^{commit}') || finish 12 fetch "could not read the checkout's HEAD"
[[ $head == "$commit" ]] || finish 12 fetch "fetched $head, not the pinned $commit"
[[ -f $WORK/arcform.yaml ]] || finish 12 fetch "no arcform.yaml at the repository's root"
say "fetched $namespace/$name at $commit"

# ---- history ------------------------------------------------------------------

runs_dir="$WORK/build/.arcform/runs"
restored_list="$STATE/restored.txt"
: >"$restored_list"

# fetch_record URL OUT: GET URL into OUT, which may hold at most
# MAX_HISTORY_BYTES, and set fetch_status to the HTTP status, or `curl <code>`
# when curl failed; curl's own messages, which can quote the URL, go nowhere.
# The URL reaches curl on standard input, not as an argument. curl runs in the
# background, as child_pid, so a stop is handled at once; for that this runs in
# the entrypoint's own shell, never in a command substitution.
fetch_status=""
fetch_record() {
  local url=$1 out=$2 rc=0
  printf 'url = "%s"\n' "$url" |
    curl --config - --silent --globoff --output "$out" --write-out '%{http_code}' \
      --connect-timeout 10 --max-time 60 --max-filesize "$MAX_HISTORY_BYTES" \
      --retry 3 -H 'Accept: application/json' >"$STATE/history.status" 2>/dev/null &
  child_pid=$!
  wait_child || rc=$?
  if ((rc == 0)); then fetch_status=$(<"$STATE/history.status"); else fetch_status="curl $rc"; fi
}

if [[ -s $history_list ]]; then
  step=history
  step_code=16
  total=$(wc -l <"$history_list")
  as_protocol mkdir -p "$runs_dir" || finish 16 history "could not make build/.arcform/runs/ in the checkout"
  restored=0
  missing=0
  n=0
  while IFS= read -r url; do
    n=$((n + 1))
    got="$STATE/history.json"
    rm -f "$got"
    fetch_record "$url" "$got"
    case $fetch_status in
      200) ;;
      404 | 410)
        say "earlier run log $n of $total is gone; carrying on without it"
        missing=$((missing + 1))
        continue ;;
      curl*) finish 16 history "could not fetch earlier run log $n of $total: $fetch_status failed" ;;
      *) finish 16 history "could not fetch earlier run log $n of $total: the store answered $fetch_status" ;;
    esac
    id=$(jq -r 'if type == "object" and (.run.run_id | type) == "string" then .run.run_id else empty end' "$got" 2>/dev/null) || id=""
    [[ $id =~ $RECORD_ID_RE ]] || finish 16 history "earlier run log $n of $total is not a run log"
    if grep -qxF -- "$id" "$restored_list"; then continue; fi
    # Written as `protocol`, and never over a file the checkout holds, so a
    # link the Protocol committed cannot steer the write.
    # shellcheck disable=SC2016 # $1 is expanded by the inner shell
    if ! as_protocol sh -c 'set -C; cat >"$1"' sh "$runs_dir/$id.json" <"$got" 2>/dev/null; then
      finish 16 history "could not restore earlier run $id: the checkout already holds build/.arcform/runs/$id.json"
    fi
    # arc finds the last run by modified time, so a restored record takes its
    # run's start, not the order the reply listed it in. A start that does not
    # read as a time leaves the record as written.
    started=$(jq -r '.run.started_at // empty | strings' "$got" 2>/dev/null) || started=""
    if [[ -n $started ]] && date -u -d "$started" >/dev/null 2>&1; then
      as_protocol touch -d "$started" "$runs_dir/$id.json" 2>/dev/null || true
    fi
    printf '%s\n' "$id" >>"$restored_list"
    restored=$((restored + 1))
  done <"$history_list"
  rm -f "$STATE/history.json" "$STATE/history.status"
  summary="restored $restored earlier run logs"
  ((missing > 0)) && summary+="; $missing were gone"
  say "$summary"
fi

# ---- run ----------------------------------------------------------------------

step=run
step_code=13
offset=$(($(stat -c %s "$LOG") + 1))
# Passed as a flag, not read from the environment, so a second `arc run` a step
# starts does not record this Protocol's address as its own.
start_child arc run --protocol-ref "$PROTOCOL_REF"
# Stream the run's output to standard output, which the operator's logs keep.
tail -c "+$offset" -f --pid="$child_pid" "$LOG" &
tail_pid=$!
arc_status=0
wait_child || arc_status=$?
protocol_ran=1
wait "$tail_pid" 2>/dev/null || true
tail_pid=""

# Nothing the Protocol left running may rewrite the record, or a file between
# the check of its hash and its upload. Kill on every pass, so a process forked
# during one kill dies on the next.
for _ in $(seq 1 50); do
  pkill -KILL -u "$PROTOCOL_USER" 2>/dev/null || true
  pgrep -u "$PROTOCOL_USER" >/dev/null || break
  sleep 0.1
done
left_running=0
pgrep -u "$PROTOCOL_USER" >/dev/null && left_running=1

# The run log arc wrote: every record under build/.arcform/runs/ but those
# the history step restored. More than one would leave the wrong run's list to
# upload; so would a record a Protocol step replaced with a link out of the
# checkout. Prints why when there is not exactly one usable record.
record="$STATE/run.json"
take_record() {
  local found=() path why names
  shopt -s nullglob
  for path in "$runs_dir"/*.json; do
    grep -qxF -- "$(basename "$path" .json)" "$restored_list" || found+=("$path")
  done
  shopt -u nullglob
  if ((${#found[@]} != 1)); then
    names=$(printf '%s ' "${found[@]##*/}")
    echo "expected one run log under build/.arcform/runs/, found ${#found[@]}${names:+: ${names% }}"
    return 1
  fi
  why=$(inside_checkout "${found[0]}") || { echo "the run log ${found[0]##*/} is refused: $why"; return 1; }
  cp -- "${found[0]}" "$record" || { echo "could not copy the run log"; return 1; }
}

# upload_checks: put checks.json beside the console output: the run's status as arc's
# notify webhook names it (failed for any outcome but success or when a check
# failed, else warned when a check warned, else passed), its check counts and
# each check that warned or failed, with no sample rows. The control plane
# emails a managed Protocol's owner from it.
upload_checks() {
  local summary="$STATE/checks.json" hash
  jq '{
      version: "v1",
      run_id: .run.run_id,
      protocol: .run.protocol.name,
      outcome: .run.outcome,
      status: (if .run.outcome != "success" or (.run.checks.failed // 0) > 0 then "failed"
               elif (.run.checks.warned // 0) > 0 then "warned" else "passed" end),
      checks: ({passed: (.run.checks.passed // 0), warned: (.run.checks.warned // 0),
                failed: (.run.checks.failed // 0)}
               + (if (.run.checks.not_run // 0) > 0 then {not_run: .run.checks.not_run} else {} end)),
      failed_checks: [.steps[]?.check | select(. != null and .success == false)
                      | {name, severity, risk, rows_returned}]
    }' "$record" >"$summary" 2>/dev/null || return 1
  hash=$(sha256sum "$summary" | cut -d' ' -f1) || return 1
  upload_file checks.json "$summary" application/json "$hash" || return 1
  say "wrote checks.json: $(jq -r '"\(.status); \(.checks.passed) passed, \(.checks.warned) warned, \(.checks.failed) failed" + (if (.checks.not_run // 0) > 0 then ", \(.checks.not_run) not run" else "" end)' "$summary")"
}

if [[ $arc_status != 0 ]]; then
  failed_step=$(grep -o "step '[^']*' failed" "$LOG" | tail -n 1 || true)
  # A run that failed still tells the control plane which checks failed, when
  # arc got as far as writing its record and nothing is left running.
  if [[ $left_running == 1 ]]; then
    say "checks.json not written: processes the Protocol left running could not be stopped"
  elif why=$(take_record); then
    upload_checks || say "could not upload checks.json"
  else
    say "checks.json not written: $why"
  fi
  finish 13 run "${failed_step:+$failed_step; }arc exited $arc_status"
fi

# ---- outputs ------------------------------------------------------------------

step=outputs
step_code=14
if [[ $left_running == 1 ]]; then
  finish 14 outputs "processes the Protocol left running could not be stopped"
fi
stop_if_interrupted
why=$(take_record) || finish 14 outputs "$why"
# From here a stop abandons the uploads for the console output (see on_signal).
uploading_outputs=1
if ! upload_checks; then
  stop_if_interrupted
  finish 14 outputs "could not upload checks.json"
fi
stop_if_interrupted
say "uploading the run's outputs"

# Each file as "<sha256>\t<bytes>\t<path>", one per line, tab-separated so a
# path keeps any leading or trailing space. Outputs marked not_made by a skipped
# condition list no files and are not uploaded. Paths with a control character,
# an absolute path or a '.', '..' or empty segment are refused here, so a key
# never leaves the run's prefix.
listing="$STATE/outputs.txt"
if ! jq -r '
    (.outputs // []) as $o
    | if ($o | type) != "array" then error("outputs is not a list") else . end
    | $o[]
    | if has("not_made") and (.not_made | type) != "boolean"
      then error("not_made is not a boolean")
      elif (.not_made // false)
      then if ((.files // []) | length) != 0
           then error("a not_made output lists files")
           else empty end
      else (.files // error("an output has no files"))[]
           | if (.path | type) != "string" or (.path | explode | any(. < 32 or . == 127))
                or (.path | startswith("/")) or ("/" + .path + "/" | test("/(\\.\\.?)?/"))
             then error("a file path is not a plain relative path")
             elif (.sha256 | type) != "string" or (.sha256 | test("^[0-9a-f]{64}$") | not)
             then error("a sha256 is malformed")
             elif (.bytes | type) != "number" then error("a size is not a number")
             else "\(.sha256)\t\(.bytes)\t\(.path)" end
      end
  ' "$record" >"$listing" 2>"$STATE/outputs.err"; then
  finish 14 outputs "the run log's outputs are malformed: $(head -c 200 "$STATE/outputs.err")"
fi
made=$(jq '[(.outputs // [])[] | select((.not_made // false) | not)] | length' "$record")
not_made=$(jq '[(.outputs // [])[] | select(.not_made == true)] | length' "$record")

files=0
total=0
while IFS=$'\t' read -r sha bytes rel; do
  stop_if_interrupted
  path="$WORK/$rel"
  why=$(inside_checkout "$path") || finish 14 outputs "output $rel is refused: $why"
  size=$(stat -c %s -- "$path") || finish 14 outputs "could not read output $rel"
  if ((size > MAX_OUTPUT_BYTES)); then
    finish 14 outputs "output $rel is $size bytes, over the 5 GiB one upload carries"
  fi
  actual=$(sha256sum -- "$path" | cut -d' ' -f1) || finish 14 outputs "could not read output $rel"
  if [[ $actual != "$sha" || $size != "$bytes" ]]; then
    finish 14 outputs "output $rel changed after arc recorded it"
  fi
  stop_if_interrupted
  if ! upload_file "outputs/$rel" "$path" application/octet-stream "$sha"; then
    stop_if_interrupted
    finish 14 outputs "could not upload output $rel"
  fi
  files=$((files + 1))
  total=$((total + size))
done <"$listing"
stop_if_interrupted

# Last, and only once every output has arrived: a folder holding run.json holds
# a complete set.
record_hash=$(sha256sum "$record" | cut -d' ' -f1)
if ! upload_file run.json "$record" application/json "$record_hash"; then
  stop_if_interrupted
  finish 14 outputs "could not upload the run log"
fi
uploading_outputs=0
if ((not_made > 0)); then
  output_noun="outputs"
  ((made == 1)) && output_noun="output"
  say "wrote $made $output_noun, $not_made not made this time: $files files, $total bytes"
else
  say "wrote $made outputs: $files files, $total bytes"
fi
finish 0 outputs
