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

bash -n "$ROOT/deploy/prepare-docker-data.sh" "$CLASSIFY" \
  "$ROOT/deploy/tests/container-compliance.sh" "$0"
bash "$ROOT/deploy/tests/neural-model-compliance.sh"
bash "$ROOT/deploy/tests/container-compliance.sh"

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

if command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
  assert_compose_image() {
    local scenario="$1" expected="$2" actual
    shift 2
    actual="$(env -u WOTOHA_IMAGE_REF -u WOTOHA_IMAGE_TAG "$@" \
      docker compose --env-file /dev/null -f "$COMPOSE" config --images)" \
      || fail "Compose configuration is invalid for $scenario"
    [[ "$actual" == "$expected" ]] \
      || fail "Compose image for $scenario was '$actual', expected '$expected'"
  }

  assert_compose_image 'reference only' 'ghcr.io/ncamoq/wotoha-rs@sha256:reference-test' \
    'WOTOHA_IMAGE_REF=ghcr.io/ncamoq/wotoha-rs@sha256:reference-test'
  assert_compose_image 'tag only' 'ghcr.io/ncamoq/wotoha-rs:sha-test' \
    'WOTOHA_IMAGE_TAG=sha-test'
  assert_compose_image 'both reference and tag' 'ghcr.io/ncamoq/wotoha-rs@sha256:reference-test' \
    'WOTOHA_IMAGE_REF=ghcr.io/ncamoq/wotoha-rs@sha256:reference-test' \
    'WOTOHA_IMAGE_TAG=sha-test'
  assert_compose_image 'neither setting' \
    'ghcr.io/ncamoq/wotoha-rs:set-WOTOHA_IMAGE_REF-or-WOTOHA_IMAGE_TAG'
  grep -Fq 'read_only: true' "$COMPOSE" \
    || fail 'Compose root filesystem is not read-only'
  grep -Fq 'cap_drop:' "$COMPOSE" \
    || fail 'Compose does not drop capabilities'
  grep -Fq 'stop_grace_period: 30s' "$COMPOSE" \
    || fail 'Compose stop grace period is not explicit'
  pass 'Compose resolves reference, tag, precedence, and missing-setting images'
else
  pass 'Compose runtime validation skipped because Docker is unavailable'
fi

printf 'ok - Docker deployment contract suite\n'
