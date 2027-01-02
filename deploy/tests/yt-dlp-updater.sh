#!/usr/bin/env bash
set -Eeuo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf -- "$TMP"' EXIT
MOCK_BIN="$TMP/bin"
FIXTURES="$TMP/fixtures"
mkdir -p "$MOCK_BIN" "$FIXTURES"
for command in curl gpg jq mv sleep; do ln -s "$ROOT/deploy/tests/mock-command.sh" "$MOCK_BIN/$command"; done
export PATH="$MOCK_BIN:$PATH"
export FIXTURE_DIR="$FIXTURES"
export WOTOHA_YTDLP_APP_PATH="$TMP/mock-app"

fail() { printf 'FAIL updater test: %s\n' "$*" >&2; exit 1; }
pass() { printf 'ok - updater %s\n' "$*"; }

make_fixture() {
  local version="$1" mismatch="${2:-}" repository="${3:-yt-dlp/yt-dlp-nightly-builds}"
  printf 'signed-cli-%s\n' "$version" >"$FIXTURES/yt-dlp_linux"
  printf 'signed-python-%s\n' "$version" >"$FIXTURES/yt-dlp"
  local cli_hash python_hash
  cli_hash="$(sha256sum "$FIXTURES/yt-dlp_linux" | awk '{print $1}')"
  python_hash="$(sha256sum "$FIXTURES/yt-dlp" | awk '{print $1}')"
  case "$mismatch" in
    cli) cli_hash="$(printf '0%.0s' {1..64})" ;;
    python) python_hash="$(printf '0%.0s' {1..64})" ;;
  esac
  printf '%s  yt-dlp_linux\n%s  yt-dlp\n' "$cli_hash" "$python_hash" >"$FIXTURES/SHA2-256SUMS"
  printf 'mock detached signature\n' >"$FIXTURES/SHA2-256SUMS.sig"
  /usr/bin/python3 - "$FIXTURES/release.json" "$version" "$repository" <<'PY'
import json, sys
path, version, repository = sys.argv[1:]
names = ("yt-dlp_linux", "yt-dlp", "SHA2-256SUMS", "SHA2-256SUMS.sig")
json.dump({"tag_name": version, "assets": [{"name": name,
    "browser_download_url": f"https://github.com/{repository}/releases/download/{version}/{name}"}
    for name in names]}, open(path, "w", encoding="utf-8"))
PY
}

new_root() {
  local name="$1"
  WOTOHA_YTDLP_TOOLS_DIR="$TMP/$name"
  export WOTOHA_YTDLP_TOOLS_DIR
  mkdir -p "$WOTOHA_YTDLP_TOOLS_DIR/versions"
}

link_version() {
  local name="$1" version="$2"
  mkdir -p "$WOTOHA_YTDLP_TOOLS_DIR/versions/$version"
  ln -s "versions/$version" "$WOTOHA_YTDLP_TOOLS_DIR/$name"
}

make_installed_version() {
  local version="$1" directory="$WOTOHA_YTDLP_TOOLS_DIR/versions/$1" cli_hash python_hash
  mkdir -p "$directory"
  printf 'installed-cli-%s\n' "$version" >"$directory/yt-dlp_linux"
  printf 'installed-python-%s\n' "$version" >"$directory/yt-dlp"
  chmod 0755 "$directory/yt-dlp_linux"
  cli_hash="$(sha256sum "$directory/yt-dlp_linux" | awk '{print $1}')"
  python_hash="$(sha256sum "$directory/yt-dlp" | awk '{print $1}')"
  /usr/bin/python3 - "$directory/manifest.json" "$version" "$cli_hash" "$python_hash" \
    "$(stat --format=%s "$directory/yt-dlp_linux")" "$(stat --format=%s "$directory/yt-dlp")" <<'PY'
import json, sys
path, version, cli_hash, python_hash, cli_size, python_size = sys.argv[1:]
json.dump({"schema_version": 1, "repository": "yt-dlp/yt-dlp-nightly-builds",
    "version": version, "verified_at": "2026-12-28T00:00:00Z",
    "files": {"yt-dlp_linux": {"size": int(cli_size), "sha256": cli_hash},
    "yt-dlp": {"size": int(python_size), "sha256": python_hash}}},
    open(path, "w", encoding="utf-8"), separators=(",", ":"))
PY
}

run_once() {
  "$ROOT/deploy/yt-dlp-updater.sh" once
}

wait_for_marker() {
  local marker="$1"
  for _ in {1..100}; do
    [[ -e "$marker" ]] && return 0
    /bin/sleep 0.05
  done
  return 1
}

stop_promptly() {
  local pid="$1"
  kill -TERM "$pid" 2>/dev/null || true
  if ! timeout 3s tail --pid="$pid" -f /dev/null; then
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    fail 'updater did not stop within three seconds after SIGTERM'
  fi
  wait "$pid" 2>/dev/null || true
}

cat >"$WOTOHA_YTDLP_APP_PATH" <<'APP'
#!/usr/bin/env bash
[[ ! -e "/proc/$$/fd/9" ]] || exit 9
if [[ -n "${FAKE_CHECK_DELAY_SECONDS:-}" ]]; then
  [[ -z "${FAKE_CHECK_STARTED_FILE:-}" ]] || printf started >"$FAKE_CHECK_STARTED_FILE"
  /bin/sleep "$FAKE_CHECK_DELAY_SECONDS"
fi
if [[ "${FAKE_CHECK_FAIL:-false}" == true ]]; then
  printf 'wotoha ytdlp-check: backend=cli canary=1 result=fail reason=media-status-403\n'
  exit 1
fi
[[ "$1" == --ytdlp-check && -x "$2/yt-dlp_linux" && -s "$2/yt-dlp" && -s "$2/manifest.json" ]]
APP
chmod +x "$WOTOHA_YTDLP_APP_PATH"

make_fixture 2026.12.27.010203
new_root success
run_once || fail 'valid signed release was not installed'
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")" == versions/2026.12.27.010203 ]] \
  || fail 'successful update did not switch current'
/usr/bin/python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d["schema_version"] == 1 and set(d["files"]) == {"yt-dlp_linux","yt-dlp"}' \
  "$WOTOHA_YTDLP_TOOLS_DIR/current/manifest.json" || fail 'installed manifest does not cover both artifacts'
pass 'signature, hashes, manifest, canary, and promotion'

current_link="$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")"
run_once >/dev/null || fail 'already-current result failed'
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")" == "$current_link" ]] || fail 'already-current changed current'
pass 'already-current stops without replacing the installed version'

printf 'damaged managed python artifact\n' >"$WOTOHA_YTDLP_TOOLS_DIR/current/yt-dlp"
run_once >/dev/null || fail 'damaged current version was not reinstalled'
cmp -s "$FIXTURES/yt-dlp" "$WOTOHA_YTDLP_TOOLS_DIR/current/yt-dlp" \
  || fail 'reinstalled current version does not match the signed artifact'
pass 'damaged current version is reinstalled'

new_root repair-preserves-previous
make_fixture 2026.12.27.010203
run_once >/dev/null || fail 'repair fixture current version was not installed'
make_installed_version 2026.12.26.010203
ln -s versions/2026.12.26.010203 "$WOTOHA_YTDLP_TOOLS_DIR/previous"
printf 'damaged current\n' >"$WOTOHA_YTDLP_TOOLS_DIR/current/yt-dlp"
run_once >/dev/null || fail 'current version with a previous target was not repaired'
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")" == versions/2026.12.27.010203 \
  && "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/previous")" == versions/2026.12.26.010203 \
  && -d "$WOTOHA_YTDLP_TOOLS_DIR/versions/2026.12.26.010203" ]] \
  || fail 'repair changed or removed the previous rollback target'
"$ROOT/deploy/yt-dlp-updater.sh" rollback >/dev/null || fail 'rollback lost previous after current repair'
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")" == versions/2026.12.26.010203 ]] \
  || fail 'rollback after repair did not select the preserved version B'
pass 'repair preserves previous and rollback target'

new_root rollback-same-pointer
make_installed_version 2026.12.27.010203
link_version current 2026.12.27.010203
ln -s versions/2026.12.27.010203 "$WOTOHA_YTDLP_TOOLS_DIR/previous"
"$ROOT/deploy/yt-dlp-updater.sh" rollback >/dev/null || fail 'same-pointer rollback failed'
[[ ! -e "$WOTOHA_YTDLP_TOOLS_DIR/current" && ! -e "$WOTOHA_YTDLP_TOOLS_DIR/previous" \
  && "$(<"$WOTOHA_YTDLP_TOOLS_DIR/hold")" == 2026.12.27.010203 ]] \
  || fail 'same-pointer rollback did not remove both links and hold the version'
pass 'rollback treats previous equal to current as no previous version'

new_root damaged-candidate
link_version current 2026.12.26.010203
candidate="$WOTOHA_YTDLP_TOOLS_DIR/versions/2026.12.27.010203"
mkdir -p "$candidate"
printf 'damaged candidate\n' >"$candidate/yt-dlp_linux"
make_fixture 2026.12.27.010203
run_once >/dev/null || fail 'damaged leftover candidate was not replaced'
cmp -s "$FIXTURES/yt-dlp_linux" "$candidate/yt-dlp_linux" \
  || fail 'replacement candidate does not match the signed artifact'
pass 'damaged leftover candidate is replaced'

new_root image-current
make_fixture 2026.12.27.010203
export WOTOHA_YTDLP_IMAGE_VERSION=2026.12.27.010203
image_result="$(run_once)" || fail 'image-current release was not treated as a safe no-op'
[[ "$image_result" == *'image-is-current'* ]] || fail 'image-current result was not reported'
[[ ! -e "$WOTOHA_YTDLP_TOOLS_DIR/versions/2026.12.27.010203" ]] || fail 'image-current downloaded a candidate'
unset WOTOHA_YTDLP_IMAGE_VERSION
pass 'release not newer than the image stops before downloads'

for mode in bad-signature wrong-key cli-hash python-hash cli-oversize python-oversize; do
  new_root "$mode"
  make_fixture 2026.12.28.010203 "${mode%-hash}"
  case "$mode" in
    bad-signature) export FAKE_GPG_VERIFY_FAIL=true ;;
    wrong-key) export FAKE_GPG_KEY_FINGERPRINT=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA ;;
    cli-oversize) export FAKE_CURL_OVERSIZE=yt-dlp_linux ;;
    python-oversize) export FAKE_CURL_OVERSIZE=yt-dlp ;;
  esac
  if run_once >/dev/null 2>&1; then fail "$mode was accepted"; fi
  [[ ! -e "$WOTOHA_YTDLP_TOOLS_DIR/current" ]] || fail "$mode changed current"
  unset FAKE_GPG_VERIFY_FAIL FAKE_GPG_KEY_FINGERPRINT FAKE_CURL_OVERSIZE
done
pass 'bad signature, wrong key, both hash mismatches, and both size ceilings'

new_root downgrade
link_version current 2027.01.01.000001
make_fixture 2026.12.28.010203
if run_once >/dev/null 2>&1; then fail 'downgrade was accepted'; fi
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")" == versions/2027.01.01.000001 ]] || fail 'downgrade changed current'
pass 'downgrade rejection'

new_root check-fail
link_version current 2026.12.26.010203
make_fixture 2026.12.28.010203
export FAKE_CHECK_FAIL=true
if canary_output="$(run_once 2>&1)"; then fail 'failed candidate canary was accepted'; fi
[[ "$canary_output" == *'reason=media-status-403'* ]] || fail 'failed canary output was not printed'
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")" == versions/2026.12.26.010203 ]] || fail 'failed canary changed current'
unset FAKE_CHECK_FAIL
pass 'failed canary keeps current'

new_root switch-fail
link_version current 2026.12.26.010203
link_version previous 2026.12.25.010203
make_fixture 2026.12.28.010203
export FAKE_MV_FAIL_DEST=current
if run_once >/dev/null 2>&1; then fail 'injected switch failure was accepted'; fi
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")" == versions/2026.12.26.010203 ]] || fail 'failed switch changed current'
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/previous")" == versions/2026.12.25.010203 ]] || fail 'failed switch did not restore previous'
unset FAKE_MV_FAIL_DEST
pass 'failed symlink switch restores pointers and keeps current'

new_root rollback-with-previous
link_version current 2026.12.28.010203
link_version previous 2026.12.27.010203
"$ROOT/deploy/yt-dlp-updater.sh" rollback >/dev/null
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")" == versions/2026.12.27.010203 ]] || fail 'rollback did not restore previous'
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/previous")" == versions/2026.12.28.010203 ]] || fail 'rollback did not swap previous'
[[ "$(<"$WOTOHA_YTDLP_TOOLS_DIR/hold")" == 2026.12.28.010203 ]] || fail 'rollback did not hold rejected version'
make_fixture 2026.12.28.010203
run_once >/dev/null || fail 'held version was not treated as a safe no-op'
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")" == versions/2026.12.27.010203 ]] || fail 'held release replaced current'
pass 'rollback with previous and rejected-version hold'

new_root rollback-no-previous
link_version current 2026.12.28.010203
"$ROOT/deploy/yt-dlp-updater.sh" rollback >/dev/null
[[ ! -e "$WOTOHA_YTDLP_TOOLS_DIR/current" ]] || fail 'rollback without previous kept current'
[[ "$(<"$WOTOHA_YTDLP_TOOLS_DIR/hold")" == 2026.12.28.010203 ]] || fail 'no-previous rollback omitted hold'
pass 'rollback without previous falls back to image version'

new_root disabled
make_fixture 2026.12.28.010203
export WOTOHA_YTDLP_UPDATE_ENABLED=false
run_once >/dev/null || fail 'disabled one-shot was not idle'
[[ ! -e "$WOTOHA_YTDLP_TOOLS_DIR/versions/2026.12.28.010203" ]] || fail 'disabled updater downloaded a candidate'
unset WOTOHA_YTDLP_UPDATE_ENABLED
pass 'disabled updater performs no download'

new_root stable-channel
make_fixture 2026.12.28.010203 '' yt-dlp/yt-dlp
export WOTOHA_YTDLP_UPDATE_CHANNEL=stable
run_once >/dev/null || fail 'stable channel did not use its official repository'
unset WOTOHA_YTDLP_UPDATE_CHANNEL
pass 'stable channel uses the official stable repository'

new_root invalid-channel
export WOTOHA_YTDLP_UPDATE_CHANNEL=other
if run_once >/dev/null 2>&1; then fail 'unknown update channel was accepted'; fi
unset WOTOHA_YTDLP_UPDATE_CHANNEL
pass 'unknown channel is rejected'

new_root curl-asset-failure
make_fixture 2026.12.28.010203
export FAKE_CURL_FAIL_ASSET=yt-dlp FAKE_CURL_HTTP_STATUS=503 FAKE_CURL_EXIT_CODE=22
if curl_failure_output="$(run_once 2>&1)"; then fail 'failed asset download was accepted'; fi
[[ "$curl_failure_output" == *'asset=yt-dlp curl_exit=22 http_status=503'* ]] \
  || fail 'asset curl failure did not log its exit code and HTTP status'
unset FAKE_CURL_FAIL_ASSET FAKE_CURL_HTTP_STATUS FAKE_CURL_EXIT_CODE
pass 'network failure logs asset name, curl exit code, and HTTP status'

new_root curl-metadata-failure
make_fixture 2026.12.28.010203
export FAKE_CURL_FAIL_ASSET=latest FAKE_CURL_HTTP_STATUS=000 FAKE_CURL_EXIT_CODE=7
if curl_failure_output="$(run_once 2>&1)"; then fail 'failed release metadata request was accepted'; fi
[[ "$curl_failure_output" == *'asset=release-metadata curl_exit=7 http_status=000'* ]] \
  || fail 'metadata curl failure did not log its exit code and HTTP status'
unset FAKE_CURL_FAIL_ASSET FAKE_CURL_HTTP_STATUS FAKE_CURL_EXIT_CODE
pass 'metadata failures include safe curl diagnostics'

new_root retry-schedule
make_fixture 2026.12.28.010203
FAKE_CURL_FAIL_ASSET=latest FAKE_CURL_HTTP_STATUS=000 FAKE_CURL_EXIT_CODE=7 \
FAKE_SLEEP_RECORD_FILE="$TMP/retry-sleeps" FAKE_SLEEP_STOP_AFTER=5 \
WOTOHA_YTDLP_UPDATE_INTERVAL_SECONDS=3600 \
  "$ROOT/deploy/yt-dlp-updater.sh" run >"$TMP/retry-run.log" 2>&1 &
retry_run_pid=$!
if ! timeout 10s tail --pid="$retry_run_pid" -f /dev/null; then
  kill -TERM "$retry_run_pid" 2>/dev/null || true
  wait "$retry_run_pid" 2>/dev/null || true
  fail 'network retry schedule did not stop after its fixture sequence'
fi
wait "$retry_run_pid" 2>/dev/null || true
mapfile -t retry_sleeps <"$TMP/retry-sleeps"
[[ "${#retry_sleeps[@]}" == 5 ]] || fail 'network retry sequence did not make exactly three short retries'
[[ "${retry_sleeps[1]}" == 900 && "${retry_sleeps[2]}" == 900 && "${retry_sleeps[3]}" == 900 ]] \
  || fail 'network retries did not use 15-minute delays'
(( retry_sleeps[4] >= 3600 && retry_sleeps[4] <= 5400 )) \
  || fail 'updater did not return to its normal interval after three retries'
pass 'network failures retry after 15 minutes at most three times'

new_root interrupt-run
make_installed_version 2026.12.26.010203
link_version current 2026.12.26.010203
make_fixture 2026.12.28.010203
FAKE_CURL_DELAY_SECONDS=60 FAKE_CURL_DELAY_ASSET=latest \
FAKE_CURL_STARTED_FILE="$TMP/run-curl-started" FAKE_SLEEP_RECORD_FILE="$TMP/run-sleep" \
  "$ROOT/deploy/yt-dlp-updater.sh" run >"$TMP/interrupt-run.log" 2>&1 &
interrupt_run_pid=$!
wait_for_marker "$TMP/run-curl-started" || fail 'run did not start its delayed curl request'
stop_promptly "$interrupt_run_pid"
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")" == versions/2026.12.26.010203 \
  && "$(<"$WOTOHA_YTDLP_TOOLS_DIR/current/yt-dlp")" == installed-python-2026.12.26.010203 ]] \
  || fail 'interrupted run damaged the current version'
[[ -z "$(find "$WOTOHA_YTDLP_TOOLS_DIR" -maxdepth 2 -name '.tmp.*' -print -quit)" \
  && -z "$(find "$WOTOHA_YTDLP_TOOLS_DIR" -maxdepth 1 -name '.update.*' ! -name '.update.lock' -print -quit)" ]] \
  || fail 'interrupted run retained temporary files'
pass 'run forwards SIGTERM to curl, removes temporaries, and preserves current'

new_root interrupt-once
make_installed_version 2026.12.26.010203
link_version current 2026.12.26.010203
make_fixture 2026.12.28.010203
FAKE_CHECK_DELAY_SECONDS=60 FAKE_CHECK_STARTED_FILE="$TMP/check-started" \
  "$ROOT/deploy/yt-dlp-updater.sh" once >"$TMP/interrupt-once.log" 2>&1 &
interrupt_once_pid=$!
wait_for_marker "$TMP/check-started" || fail 'once did not start its delayed canary check'
stop_promptly "$interrupt_once_pid"
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")" == versions/2026.12.26.010203 \
  && "$(<"$WOTOHA_YTDLP_TOOLS_DIR/current/yt-dlp")" == installed-python-2026.12.26.010203 ]] \
  || fail 'interrupted once damaged the current version'
[[ -z "$(find "$WOTOHA_YTDLP_TOOLS_DIR" -maxdepth 2 -name '.tmp.*' -print -quit)" \
  && -z "$(find "$WOTOHA_YTDLP_TOOLS_DIR" -maxdepth 1 -name '.update.*' ! -name '.update.lock' -print -quit)" ]] \
  || fail 'interrupted once retained temporary files'
pass 'once forwards SIGTERM through the canary tree and preserves current'

new_root interrupt-rollback
make_installed_version 2026.12.26.010203
link_version current 2026.12.26.010203
make_fixture 2026.12.28.010203
FAKE_CURL_DELAY_SECONDS=60 FAKE_CURL_DELAY_ASSET=latest \
FAKE_CURL_STARTED_FILE="$TMP/rollback-curl-started" \
  "$ROOT/deploy/yt-dlp-updater.sh" once >"$TMP/rollback-owner.log" 2>&1 &
rollback_owner_pid=$!
wait_for_marker "$TMP/rollback-curl-started" || fail 'rollback fixture did not acquire update lock'
"$ROOT/deploy/yt-dlp-updater.sh" rollback >"$TMP/interrupt-rollback.log" 2>&1 &
interrupt_rollback_pid=$!
/bin/sleep 0.05
stop_promptly "$interrupt_rollback_pid"
flock -n "$WOTOHA_YTDLP_TOOLS_DIR/.update.lock" true \
  && fail 'interrupted rollback released the lock while once still ran'
stop_promptly "$rollback_owner_pid"
flock -n "$WOTOHA_YTDLP_TOOLS_DIR/.update.lock" true \
  || fail 'interrupted once did not release the update lock after its child ended'
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current")" == versions/2026.12.26.010203 ]] \
  || fail 'interrupted rollback changed current'
pass 'rollback interruption waits for active update and leaves current usable'

lock_test_root="$TMP/unwritable-lock"
mkdir "$lock_test_root"
chmod 0555 "$lock_test_root"
lock_result="$(WOTOHA_YTDLP_TOOLS_DIR="$lock_test_root" \
  "$ROOT/deploy/yt-dlp-updater.sh" once)" \
  && fail 'unwritable updater root was accepted'
[[ "$lock_result" == *'lock-open-failed'* ]] || fail 'unwritable updater root did not report lock-open-failed'
chmod 0755 "$lock_test_root"
rmdir "$lock_test_root"
pass 'unwritable updater root reports a lock-open failure'

new_root run-wait
link_version current 2026.12.26.010203
link_version previous 2026.12.25.010203
make_fixture 2026.12.27.010203
RANDOM=7 WOTOHA_YTDLP_UPDATE_INTERVAL_SECONDS=3600 \
  "$ROOT/deploy/yt-dlp-updater.sh" run >"$TMP/run-wait.log" 2>&1 &
run_pid=$!
for _ in {1..350}; do
  [[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current" 2>/dev/null || true)" == versions/2026.12.27.010203 ]] && break
  sleep 0.1
done
[[ "$(readlink "$WOTOHA_YTDLP_TOOLS_DIR/current" 2>/dev/null || true)" == versions/2026.12.27.010203 ]] \
  || { cat "$TMP/run-wait.log"; fail 'run loop did not finish its update before entering the wait'; }
# Allow post-promotion cleanup to finish before checking the lock is released.
flock -w 10 "$WOTOHA_YTDLP_TOOLS_DIR/.update.lock" true || fail 'run loop retained the update lock during its wait'
"$ROOT/deploy/yt-dlp-updater.sh" rollback >/dev/null || fail 'rollback did not acquire the lock during run wait'
run_once >/dev/null || fail 'once did not acquire the lock during run wait'
kill -TERM "$run_pid" 2>/dev/null || true
wait "$run_pid" 2>/dev/null || true
pass 'run releases the lock during its wait so rollback and once can run'

export WOTOHA_YTDLP_UPDATE_ENABLED=false
"$ROOT/deploy/yt-dlp-updater.sh" run >/dev/null 2>&1 &
run_pid=$!
sleep 0.05
kill -TERM "$run_pid" 2>/dev/null || true
if ! timeout 5s tail --pid="$run_pid" -f /dev/null; then
  kill -KILL "$run_pid" 2>/dev/null || true
  fail 'updater run loop did not respond promptly to SIGTERM'
fi
wait "$run_pid" 2>/dev/null || true
unset WOTOHA_YTDLP_UPDATE_ENABLED
pass 'run loop exits promptly on SIGTERM'

new_root cleanup
link_version current 2026.12.25.010203
link_version previous 2026.12.24.010203
mkdir -p "$WOTOHA_YTDLP_TOOLS_DIR/versions/2026.12.20.010203" \
  "$WOTOHA_YTDLP_TOOLS_DIR/versions/.tmp.stale" "$WOTOHA_YTDLP_TOOLS_DIR/.update.stale"
make_fixture 2026.12.28.010203
run_once >/dev/null || fail 'cleanup fixture update failed'
[[ -d "$WOTOHA_YTDLP_TOOLS_DIR/versions/2026.12.28.010203" \
  && -d "$WOTOHA_YTDLP_TOOLS_DIR/versions/2026.12.25.010203" ]] || fail 'cleanup removed an active version'
[[ ! -e "$WOTOHA_YTDLP_TOOLS_DIR/versions/2026.12.20.010203" \
  && ! -e "$WOTOHA_YTDLP_TOOLS_DIR/versions/.tmp.stale" \
  && ! -e "$WOTOHA_YTDLP_TOOLS_DIR/.update.stale" ]] || fail 'cleanup retained stale directories'
pass 'cleanup retains current and previous only'

new_root symlink-escape
outside="$TMP/outside-preserved"
mkdir -p "$outside"
printf preserve >"$outside/sentinel"
ln -s "$outside" "$WOTOHA_YTDLP_TOOLS_DIR/versions/2026.12.20.010203"
link_version current 2026.12.26.010203
make_fixture 2026.12.28.010203
run_once >/dev/null || fail 'escape fixture update failed'
[[ -f "$outside/sentinel" && "$(<"$outside/sentinel")" == preserve ]] || fail 'cleanup followed an escaping symlink'
pass 'cleanup removes escaping symlinks without following them'

new_root status
"$ROOT/deploy/yt-dlp-updater.sh" status | grep -Fq 'current=image previous=none held=none' \
  || fail 'status did not report image fallback'
pass 'status command'

printf 'ok - yt-dlp updater offline scenarios\n'
