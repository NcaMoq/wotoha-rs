#!/usr/bin/env bash
# Docker deployment contract checks.
set -Eeuo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CLASSIFY="$ROOT/deploy/classify-youtube-probe.sh"
COMPOSE="$ROOT/compose.yaml"

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

pass() {
  printf 'ok - %s\n' "$*"
}

for command in bash grep; do
  command -v "$command" >/dev/null 2>&1 || fail "test prerequisite is missing: $command"
done

bash -n "$ROOT/deploy/prepare-docker-data.sh" "$ROOT/deploy/yt-dlp-updater.sh" \
  "$ROOT/deploy/tests/mock-command.sh" "$ROOT/deploy/tests/yt-dlp-updater.sh" \
  "$CLASSIFY" "$ROOT/deploy/tests/container-compliance.sh" "$0"
bash "$ROOT/deploy/tests/neural-model-compliance.sh"
bash "$ROOT/deploy/tests/container-compliance.sh"
bash "$ROOT/deploy/tests/yt-dlp-updater.sh"

awk_interval_pattern="awk.*[{][0-9]+(,[0-9]*)?[}]"
if grep -REn --include='*.sh' "$awk_interval_pattern" "$ROOT/deploy"; then
  fail 'deploy scripts must not use interval expressions in awk'
fi
pass 'deploy scripts avoid awk interval expressions'

for private_path in runtime.env data/ .cleanroom-private/ analysis-lab-runs/ \
  analysis-lab-report.json analysis-lab-fixtures.json; do
  git -C "$ROOT" check-ignore -q -- "$private_path" \
    || fail "private/generated path is not ignored: $private_path"
done
! grep -Fq 'VOLUME ["/wotoha"]' "$ROOT/Dockerfile" \
  || fail 'Dockerfile still declares an anonymous persistent volume'
grep -Fq 'COPY Cargo.toml Cargo.lock rust-toolchain.toml' "$ROOT/Dockerfile" \
  || fail 'Docker builder is missing explicit source copies'
pass 'Docker context and persistent-state boundaries are declared'

classifier_tmp="$(mktemp -d)"
trap 'rm -rf "$classifier_tmp"' EXIT
printf 'ERROR: Sign in to confirm you are not a bot. Use --cookies-from-browser.\n' \
  >"$classifier_tmp/challenge.log"
[[ "$(bash "$CLASSIFY" "$classifier_tmp/challenge.log")" == AUTH_OR_BOT_CHALLENGE ]] \
  || fail 'YouTube anti-bot fixture was not classified as an auth challenge'
printf 'PLAYABLE error: did not return a playable URL\n' >"$classifier_tmp/url.log"
[[ "$(bash "$CLASSIFY" "$classifier_tmp/url.log")" == PLAYBACK_URL_FAILURE ]] \
  || fail 'YouTube playback URL fixture was not classified correctly'
printf 'MEDIA_BYTES: failed to read range response\n' >"$classifier_tmp/media.log"
[[ "$(bash "$CLASSIFY" "$classifier_tmp/media.log")" == MEDIA_BYTE_FAILURE ]] \
  || fail 'YouTube media byte fixture was not classified correctly'
pass 'YouTube compatibility classifications cover challenge, URL, and media failures'

[[ "$(grep -Fc 'image: ${WOTOHA_IMAGE_REF:-ghcr.io/ncamoq/wotoha-rs:${WOTOHA_IMAGE_TAG:-set-WOTOHA_IMAGE_REF-or-WOTOHA_IMAGE_TAG}}' "$COMPOSE")" == 2 ]] \
  || fail 'Bot and updater do not use the same image expression'
grep -Fq '${WOTOHA_DATA_DIR:-./data}/tools:/wotoha/tools:ro' "$COMPOSE" \
  || fail 'Bot tools directory is not read-only'
grep -Fq '${WOTOHA_DATA_DIR:-./data}/tools:/wotoha/tools:rw' "$COMPOSE" \
  || fail 'Updater tools directory is not writable'
grep -Fq 'entrypoint: ["/app/updater/yt-dlp-updater.sh"]' "$COMPOSE" \
  || fail 'Updater entrypoint is missing'
grep -Fq 'command: ["run"]' "$COMPOSE" || fail 'Updater loop command is missing'
awk '/^  ytdlp-updater:/ { in_updater = 1; next }
     in_updater && /^  [[:alnum:]_-]+:/ { exit }
     in_updater && /^[[:space:]]+env_file:/ { found = 1 }
     END { exit found }' "$COMPOSE" \
  || fail 'Updater must not load runtime.env'
! grep -Eq '^[[:space:]]+depends_on:' "$COMPOSE" \
  || fail 'Updater must not depend on the Bot service'
[[ "$(grep -Fc 'size=1g' "$COMPOSE")" == 1 && "$(grep -Fc 'size=512m' "$COMPOSE")" == 1 ]] \
  || fail 'Bot and updater tmpfs size limits are missing'
[[ "$(grep -Fc 'no-new-privileges:true' "$COMPOSE")" == 2 \
  && "$(grep -Fc -- '- ALL' "$COMPOSE")" == 2 ]] || fail 'Both Compose services must be hardened'
grep -Fq 'WOTOHA_YTDLP_UPDATE_ENABLED:' "$COMPOSE" \
  && grep -Fq 'WOTOHA_YTDLP_UPDATE_CHANNEL:' "$COMPOSE" \
  && grep -Fq 'WOTOHA_YTDLP_UPDATE_INTERVAL_SECONDS:' "$COMPOSE" \
  || fail 'Updater settings are incomplete'
pass 'Compose isolates and hardens the updater and keeps the Bot tools read-only'

printf 'ok - Docker deployment contract suite\n'
