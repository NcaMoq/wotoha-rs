#!/usr/bin/env bash
set -Eeuo pipefail

readonly ROOT="${WOTOHA_YTDLP_TOOLS_DIR:-/wotoha/tools/ytdlp}"
readonly VERSIONS="$ROOT/versions"
readonly CURRENT="$ROOT/current"
readonly PREVIOUS="$ROOT/previous"
readonly HOLD="$ROOT/hold"
readonly KEY="${WOTOHA_YTDLP_PUBLIC_KEY:-/app/updater/yt-dlp-public.key}"
readonly APP="${WOTOHA_YTDLP_APP_PATH:-/app/wotoha-app}"
readonly MAX_CLI_BYTES=$((128 * 1024 * 1024))
readonly MAX_PYTHON_BYTES=$((16 * 1024 * 1024))
readonly MAX_SUMS_BYTES=$((256 * 1024))
readonly MAX_SIGNATURE_BYTES=$((64 * 1024))
readonly EXPECTED_FINGERPRINT=AC0CBBE6848D6A873464AF4E57CF65933B5A7581
readonly REPOSITORY_NIGHTLY=yt-dlp/yt-dlp-nightly-builds
readonly REPOSITORY_STABLE=yt-dlp/yt-dlp

stop_requested=false
sleep_pid=""
active_child_pid=""
active_child_interruptible=false
result_version="unknown"
result_detail="failed"
readonly NETWORK_RETRY_DELAY_SECONDS=900
readonly MAX_NETWORK_RETRIES=3

log_result() {
  printf 'yt-dlp-updater: %s version=%s\n' "$1" "$2"
}

network_retry_schedule() {
  local network_failure="$1" retry_count="$2" normal_delay="$3"
  if [[ "$network_failure" == true ]] && (( retry_count < MAX_NETWORK_RETRIES )); then
    printf '%s %s\n' "$NETWORK_RETRY_DELAY_SECONDS" "$((retry_count + 1))"
  else
    printf '%s 0\n' "$normal_delay"
  fi
}

on_term() {
  stop_requested=true
  if [[ -n "$sleep_pid" ]]; then
    kill -TERM "$sleep_pid" 2>/dev/null || true
  fi
  if [[ -n "$active_child_pid" && "$active_child_interruptible" == true ]]; then
    kill -TERM -- "-$active_child_pid" 2>/dev/null \
      || kill -TERM "$active_child_pid" 2>/dev/null \
      || true
  fi
}

wait_for_active_child() {
  local child_pid="$active_child_pid" status=0
  while [[ -n "$child_pid" ]]; do
    if wait "$child_pid"; then
      status=0
      break
    else
      status=$?
    fi
    kill -0 "$child_pid" 2>/dev/null || break
  done
  active_child_pid=""
  active_child_interruptible=false
  return "$status"
}

run_child() {
  local interruptible=true
  if [[ "${1:-}" == --critical ]]; then
    interruptible=false
    shift
  fi
  if [[ "$stop_requested" == true && "$interruptible" == true ]]; then
    return 143
  fi
  active_child_interruptible="$interruptible"
  setsid "$@" 9>&- &
  active_child_pid=$!
  if [[ "$stop_requested" == true && "$interruptible" == true ]]; then
    kill -TERM -- "-$active_child_pid" 2>/dev/null \
      || kill -TERM "$active_child_pid" 2>/dev/null \
      || true
  fi
  wait_for_active_child
}

valid_version() {
  [[ "$1" =~ ^[0-9]{4}\.[0-9]{2}\.[0-9]{2}(\.[0-9]{6})?$ ]]
}

version_newer() {
  local left="$1" right="$2" left_part right_part index
  local -a left_parts right_parts
  IFS=. read -r -a left_parts <<<"$left"
  IFS=. read -r -a right_parts <<<"$right"
  for index in 0 1 2 3; do
    left_part="${left_parts[$index]:-0}"
    right_part="${right_parts[$index]:-0}"
    left_part=$((10#$left_part))
    right_part=$((10#$right_part))
    (( left_part > right_part )) && return 0
    (( left_part < right_part )) && return 1
  done
  return 1
}

link_version() {
  local path="$1" target version
  [[ -L "$path" ]] || return 1
  target="$(readlink -- "$path")" || return 1
  [[ "$target" =~ ^versions/([0-9]{4}\.[0-9]{2}\.[0-9]{2}(\.[0-9]{6})?)$ ]] || return 1
  version="${BASH_REMATCH[1]}"
  valid_version "$version" || return 1
  printf '%s\n' "$version"
}

repository_for_channel() {
  case "${WOTOHA_YTDLP_UPDATE_CHANNEL:-nightly}" in
    nightly) printf '%s\n' "$REPOSITORY_NIGHTLY" ;;
    stable) printf '%s\n' "$REPOSITORY_STABLE" ;;
    *) return 1 ;;
  esac
}

download_asset() {
  local url="$1" output="$2" limit="$3" expected_prefix="$4"
  local asset_name="${output##*/}" status_file="${output}.http-status" curl_exit http_status=000
  [[ "$url" == "$expected_prefix"* ]] || return 1
  if run_child curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
    --connect-timeout 10 --max-time 180 --retry 8 --retry-all-errors --retry-delay 1 \
    --max-filesize "$limit" --remove-on-error --write-out '%{http_code}' \
    "$url" -o "$output" >"$status_file" 2>/dev/null; then
    curl_exit=0
  else
    curl_exit=$?
    http_status="$(cat -- "$status_file" 2>/dev/null || printf '000')"
    rm -f -- "$status_file"
    log_curl_failure "$asset_name" "$curl_exit" "$http_status"
    return 1
  fi
  rm -f -- "$status_file"
  local size
  size="$(stat --format=%s -- "$output")" || return 1
  (( size > 0 && size <= limit ))
}

log_curl_failure() {
  printf 'yt-dlp-updater: network-failure asset=%s curl_exit=%s http_status=%s\n' "$1" "$2" "$3"
}

asset_url() {
  jq -er --arg name "$1" \
    '[.assets[] | select(.name == $name)] | if length == 1 then .[0].browser_download_url else error("invalid release assets") end' \
    "$2" 2>/dev/null
}

managed_version_valid() {
  local directory="$1" expected_version="$2" manifest_values manifest_version
  local cli_size cli_digest python_size python_digest actual_size actual_digest
  [[ -d "$directory" && ! -L "$directory" ]] || return 1
  [[ -f "$directory/manifest.json" && ! -L "$directory/manifest.json" ]] || return 1
  [[ -f "$directory/yt-dlp_linux" && ! -L "$directory/yt-dlp_linux" && -x "$directory/yt-dlp_linux" ]] || return 1
  [[ -f "$directory/yt-dlp" && ! -L "$directory/yt-dlp" ]] || return 1
  manifest_values="$(jq -er --arg version "$expected_version" \
    'select(.schema_version == 1 and .version == $version and (.repository == "yt-dlp/yt-dlp" or .repository == "yt-dlp/yt-dlp-nightly-builds") and (.verified_at | type == "string" and length > 0) and (.files["yt-dlp_linux"].size | type == "number" and . > 0) and (.files["yt-dlp"].size | type == "number" and . > 0) and (.files["yt-dlp_linux"].sha256 | test("^[0-9a-f]{64}$")) and (.files["yt-dlp"].sha256 | test("^[0-9a-f]{64}$"))) | [.version, (.files["yt-dlp_linux"].size | tostring), .files["yt-dlp_linux"].sha256, (.files["yt-dlp"].size | tostring), .files["yt-dlp"].sha256] | @tsv' \
    "$directory/manifest.json" 2>/dev/null)" || return 1
  IFS=$'\t' read -r manifest_version cli_size cli_digest python_size python_digest <<<"$manifest_values"
  [[ "$manifest_version" == "$expected_version" && "$cli_size" =~ ^[0-9]+$ && "$python_size" =~ ^[0-9]+$ ]] || return 1
  actual_size="$(stat --format=%s -- "$directory/yt-dlp_linux" 2>/dev/null)" || return 1
  [[ "$actual_size" == "$cli_size" ]] || return 1
  actual_digest="$(sha256sum -- "$directory/yt-dlp_linux" 2>/dev/null | awk '{print $1}')" || return 1
  [[ "$actual_digest" == "$cli_digest" ]] || return 1
  actual_size="$(stat --format=%s -- "$directory/yt-dlp" 2>/dev/null)" || return 1
  [[ "$actual_size" == "$python_size" ]] || return 1
  actual_digest="$(sha256sum -- "$directory/yt-dlp" 2>/dev/null | awk '{print $1}')" || return 1
  [[ "$actual_digest" == "$python_digest" ]]
}

verify_signature() {
  local sums="$1" signature="$2" gpg_home="$3" status fingerprints fingerprint
  mkdir -m 0700 -- "$gpg_home" || return 1
  run_child gpg --no-autostart --batch --homedir "$gpg_home" --import "$KEY" >/dev/null 2>&1 || return 1
  if ! run_child gpg --no-autostart --batch --homedir "$gpg_home" --with-colons --fingerprint \
    >"$gpg_home/fingerprints.txt" 2>/dev/null; then
    return 1
  fi
  fingerprints="$(awk -F: '$1 == "fpr" { print $10 }' "$gpg_home/fingerprints.txt")" || return 1
  grep -Fxq "$EXPECTED_FINGERPRINT" <<<"$fingerprints" || return 1
  if ! run_child gpg --no-autostart --batch --homedir "$gpg_home" --status-fd 1 \
    --verify "$signature" "$sums" >"$gpg_home/verify.status" 2>/dev/null; then
    return 1
  fi
  status="$(cat -- "$gpg_home/verify.status")" || return 1
  fingerprint="$(awk '$1 == "[GNUPG:]" && $2 == "VALIDSIG" { print (NF >= 12 ? $12 : $3) }' <<<"$status")" || return 1
  [[ "$fingerprint" == "$EXPECTED_FINGERPRINT" ]]
}

signed_digest() {
  local sums="$1" filename="$2" matches
  matches="$(awk -v name="$filename" '$2 == name { print $1 }' "$sums")"
  [[ "$matches" =~ ^[0-9a-f]{64}$ ]] || return 1
  printf '%s\n' "$matches"
}

write_manifest() {
  local candidate="$1" repository="$2" version="$3" cli_digest="$4" python_digest="$5"
  local cli_size python_size verified_at
  cli_size="$(stat --format=%s -- "$candidate/yt-dlp_linux")" || return 1
  python_size="$(stat --format=%s -- "$candidate/yt-dlp")" || return 1
  verified_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)" || return 1
  if ! jq -n --arg repository "$repository" --arg version "$version" --arg verified_at "$verified_at" \
    --arg cli_digest "$cli_digest" --arg python_digest "$python_digest" \
    --argjson cli_size "$cli_size" --argjson python_size "$python_size" \
    '{schema_version:1,repository:$repository,version:$version,verified_at:$verified_at,files:{"yt-dlp_linux":{size:$cli_size,sha256:$cli_digest},"yt-dlp":{size:$python_size,sha256:$python_digest}}}' \
    >"$candidate/manifest.json"; then
    return 1
  fi
  chmod 0644 "$candidate/manifest.json" || return 1
}

atomic_link() {
  local name="$1" target="$2" tmp
  tmp="$ROOT/.${name}.new.$$"
  rm -f -- "$tmp"
  ln -s -- "$target" "$tmp" || return 1
  if ! run_child --critical mv -Tf -- "$tmp" "$ROOT/$name"; then
    rm -f -- "$tmp"
    return 1
  fi
}

with_update_lock() {
  local wait_mode="$1" internal_command="$2" status=0
  if [[ "$ROOT" != /* ]]; then
    log_result invalid-tools-root unknown
    return 1
  fi
  if ! mkdir -p -- "$ROOT"; then
    log_result mkdir-failed unknown
    return 1
  fi
  if ! { exec 9>"$ROOT/.update.lock"; } 2>/dev/null; then
    log_result lock-open-failed unknown
    return 1
  fi
  if [[ "$wait_mode" == wait ]]; then
    active_child_interruptible=true
    flock -w 180 9 &
    active_child_pid=$!
    if [[ "$stop_requested" == true ]]; then
      kill -TERM "$active_child_pid" 2>/dev/null || true
    fi
    if ! wait_for_active_child; then
      exec 9>&-
      [[ "$stop_requested" == true ]] && return 143
      log_result locked unknown
      return 1
    fi
  else
    active_child_interruptible=true
    flock -n 9 &
    active_child_pid=$!
    if [[ "$stop_requested" == true ]]; then
      kill -TERM "$active_child_pid" 2>/dev/null || true
    fi
    if ! wait_for_active_child; then
      exec 9>&-
      [[ "$stop_requested" == true ]] && return 143
      log_result locked unknown
      return 0
    fi
  fi
  active_child_interruptible=true
  "$0" "$internal_command" 9>&- &
  active_child_pid=$!
  if [[ "$stop_requested" == true ]]; then
    kill -TERM "$active_child_pid" 2>/dev/null || true
  fi
  if wait_for_active_child; then
    status=0
  else
    status=$?
  fi
  flock -u 9 || true
  exec 9>&-
  return "$status"
}

cleanup_versions() {
  local keep_current="${1:-}" keep_previous="${2:-}" entry base
  for entry in "$VERSIONS"/* "$VERSIONS"/.[!.]* "$VERSIONS"/..?*; do
    [[ -e "$entry" || -L "$entry" ]] || continue
    base="${entry##*/}"
    [[ "$base" == "$keep_current" || "$base" == "$keep_previous" ]] && continue
    if [[ -L "$entry" || ! -d "$entry" ]]; then
      rm -f -- "$entry" || true
    else
      rm -rf -- "$entry" || true
    fi
  done
}

cleanup_stale_temporaries() {
  local entry
  for entry in "$VERSIONS"/.tmp.* "$ROOT"/.update.*; do
    [[ "$entry" == "$ROOT/.update.lock" ]] && continue
    [[ -e "$entry" || -L "$entry" ]] || continue
    if [[ -L "$entry" || ! -d "$entry" ]]; then
      rm -f -- "$entry" || true
    else
      rm -rf -- "$entry" || true
    fi
  done
}

perform_update() {
  local repository channel release_url release_file tag current_version="" previous_version=""
  local cli_url python_url sums_url signature_url tmp candidate candidate_new candidate_backup canary_directory canary_log
  local cli_digest python_digest actual_digest current_target previous_target cli_size python_size
  channel="${WOTOHA_YTDLP_UPDATE_CHANNEL:-nightly}"
  if ! repository="$(repository_for_channel)"; then
    result_detail="invalid-channel"
    return 1
  fi
  if [[ "$ROOT" != /* ]]; then
    result_detail="invalid-tools-root"
    return 1
  fi
  if ! mkdir -p -- "$VERSIONS"; then
    result_detail="mkdir-versions-failed"
    return 1
  fi
  cleanup_stale_temporaries
  current_version="$(link_version "$CURRENT" 2>/dev/null || true)"
  previous_version="$(link_version "$PREVIOUS" 2>/dev/null || true)"
  if [[ -e "$CURRENT" && -z "$current_version" ]]; then
    result_detail="invalid-current"
    return 1
  fi
  if [[ -e "$PREVIOUS" && -z "$previous_version" ]]; then
    result_detail="invalid-previous"
    return 1
  fi
  if ! tmp="$(mktemp -d "$ROOT/.update.XXXXXXXX")"; then
    result_detail="mktemp-failed"
    return 1
  fi
  release_file="$tmp/release.json"
  release_url="https://api.github.com/repos/$repository/releases/latest"
  local metadata_status_file="$tmp/release.http-status" metadata_http_status=000 metadata_curl_exit
  if run_child curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
    --connect-timeout 10 --max-time 30 --retry 5 --retry-all-errors --retry-delay 1 \
    --max-filesize 4194304 --remove-on-error \
    --write-out '%{http_code}' "$release_url" -o "$release_file" >"$metadata_status_file" 2>/dev/null; then
    rm -f -- "$metadata_status_file"
  else
    metadata_curl_exit=$?
    metadata_http_status="$(cat -- "$metadata_status_file" 2>/dev/null || printf '000')"
    rm -f -- "$metadata_status_file"
    log_curl_failure release-metadata "$metadata_curl_exit" "$metadata_http_status"
    result_detail="metadata-failed"
    rm -rf -- "$tmp"
    return 1
  fi
  tag="$(jq -er '.tag_name | select(type == "string" and test("^[0-9]{4}[.][0-9]{2}[.][0-9]{2}([.][0-9]{6})?$"))' "$release_file" 2>/dev/null)" || {
    result_detail="metadata-invalid"
    rm -rf -- "$tmp"
    return 1
  }
  result_version="$tag"
  if [[ -r "$HOLD" ]] && [[ "$(<"$HOLD")" == "$tag" ]]; then
    result_detail="held"
    rm -rf -- "$tmp"
    return 0
  fi
  if [[ -n "$current_version" ]]; then
    if [[ "$tag" == "$current_version" ]] && managed_version_valid "$VERSIONS/$current_version" "$current_version"; then
      result_detail="current"
      rm -rf -- "$tmp"
      return 0
    fi
    if [[ "$tag" != "$current_version" ]] && ! version_newer "$tag" "$current_version"; then
      result_detail="downgrade-rejected"
      rm -rf -- "$tmp"
      return 1
    fi
  elif valid_version "${WOTOHA_YTDLP_IMAGE_VERSION:-}" \
    && ! version_newer "$tag" "$WOTOHA_YTDLP_IMAGE_VERSION"; then
    result_detail="image-is-current"
    rm -rf -- "$tmp"
    return 0
  fi
  cli_url="$(asset_url yt-dlp_linux "$release_file")" || { result_detail="asset-missing"; rm -rf -- "$tmp"; return 1; }
  python_url="$(asset_url yt-dlp "$release_file")" || { result_detail="asset-missing"; rm -rf -- "$tmp"; return 1; }
  sums_url="$(asset_url SHA2-256SUMS "$release_file")" || { result_detail="asset-missing"; rm -rf -- "$tmp"; return 1; }
  signature_url="$(asset_url SHA2-256SUMS.sig "$release_file")" || { result_detail="asset-missing"; rm -rf -- "$tmp"; return 1; }
  local prefix="https://github.com/$repository/releases/download/$tag/"
  if ! download_asset "$cli_url" "$tmp/yt-dlp_linux" "$MAX_CLI_BYTES" "$prefix" \
    || ! download_asset "$python_url" "$tmp/yt-dlp" "$MAX_PYTHON_BYTES" "$prefix" \
    || ! download_asset "$sums_url" "$tmp/SHA2-256SUMS" "$MAX_SUMS_BYTES" "$prefix" \
    || ! download_asset "$signature_url" "$tmp/SHA2-256SUMS.sig" "$MAX_SIGNATURE_BYTES" "$prefix"; then
    result_detail="download-failed"
    rm -rf -- "$tmp"
    return 1
  fi
  if ! verify_signature "$tmp/SHA2-256SUMS" "$tmp/SHA2-256SUMS.sig" "$tmp/gnupg"; then
    result_detail="signature-rejected"
    rm -rf -- "$tmp"
    return 1
  fi
  cli_digest="$(signed_digest "$tmp/SHA2-256SUMS" yt-dlp_linux)" || { result_detail="hash-list-invalid"; rm -rf -- "$tmp"; return 1; }
  python_digest="$(signed_digest "$tmp/SHA2-256SUMS" yt-dlp)" || { result_detail="hash-list-invalid"; rm -rf -- "$tmp"; return 1; }
  actual_digest="$(sha256sum "$tmp/yt-dlp_linux" | awk '{print $1}')"
  [[ "$actual_digest" == "$cli_digest" ]] || { result_detail="cli-hash-mismatch"; rm -rf -- "$tmp"; return 1; }
  actual_digest="$(sha256sum "$tmp/yt-dlp" | awk '{print $1}')"
  [[ "$actual_digest" == "$python_digest" ]] || { result_detail="python-hash-mismatch"; rm -rf -- "$tmp"; return 1; }
  cli_size="$(stat --format=%s -- "$tmp/yt-dlp_linux")"
  python_size="$(stat --format=%s -- "$tmp/yt-dlp")"
  candidate="$VERSIONS/$tag"
  candidate_new="$VERSIONS/.tmp.$tag.$$"
  candidate_backup="$VERSIONS/.tmp.old.$tag.$$"
  rm -rf -- "$candidate_new"
  rm -rf -- "$candidate_backup"
  if ! mkdir -m 0755 -- "$candidate_new"; then
    result_detail="candidate-mkdir-failed"
    rm -rf -- "$candidate_new" "$tmp"
    return 1
  fi
  if ! install -m 0755 -- "$tmp/yt-dlp_linux" "$candidate_new/yt-dlp_linux"; then
    result_detail="install-cli-failed"
    rm -rf -- "$candidate_new" "$tmp"
    return 1
  fi
  if ! install -m 0755 -- "$tmp/yt-dlp" "$candidate_new/yt-dlp"; then
    result_detail="install-python-failed"
    rm -rf -- "$candidate_new" "$tmp"
    return 1
  fi
  if ! write_manifest "$candidate_new" "$repository" "$tag" "$cli_digest" "$python_digest"; then
    result_detail="manifest-write-failed"
    rm -rf -- "$candidate_new" "$tmp"
    return 1
  fi
  canary_directory="$candidate_new"
  if [[ -e "$candidate" || -L "$candidate" ]]; then
    if managed_version_valid "$candidate" "$tag"; then
      actual_digest="$(sha256sum -- "$candidate/yt-dlp_linux" | awk '{print $1}')"
      if [[ "$actual_digest" == "$cli_digest" ]] \
        && [[ "$(sha256sum -- "$candidate/yt-dlp" | awk '{print $1}')" == "$python_digest" ]]; then
        canary_directory="$candidate"
      fi
    fi
  fi
  canary_log="$tmp/canary.log"
  if ! run_child timeout --signal=TERM --kill-after=5s 120s "$APP" --ytdlp-check "$canary_directory" >"$canary_log" 2>&1; then
    cat -- "$canary_log"
    result_detail="canary-failed"
    rm -rf -- "$candidate_new" "$tmp"
    return 1
  fi
  if [[ "$canary_directory" == "$candidate_new" ]]; then
    if [[ -e "$candidate" || -L "$candidate" ]]; then
      if ! run_child --critical mv -- "$candidate" "$candidate_backup"; then
        result_detail="candidate-mv-backup-failed"
        rm -rf -- "$candidate_new" "$tmp"
        return 1
      fi
      if ! run_child --critical mv -- "$candidate_new" "$candidate"; then
        mv -- "$candidate_backup" "$candidate" || true
        result_detail="candidate-mv-failed"
        rm -rf -- "$candidate_new" "$tmp"
        return 1
      fi
      rm -rf -- "$candidate_backup"
    elif ! run_child --critical mv -- "$candidate_new" "$candidate"; then
      result_detail="candidate-mv-failed"
      rm -rf -- "$candidate_new" "$tmp"
      return 1
    fi
  else
    rm -rf -- "$candidate_new"
  fi
  if [[ -n "$current_version" && "$tag" == "$current_version" ]]; then
    rm -rf -- "$tmp"
    result_detail="repaired"
    cleanup_versions "$current_version" "$previous_version"
    return 0
  fi
  current_target="versions/$tag"
  previous_target=""
  if [[ -n "$previous_version" ]]; then
    previous_target="$(readlink -- "$PREVIOUS")"
  fi
  if [[ -n "$current_version" ]]; then
    local old_current_target
    old_current_target="$(readlink -- "$CURRENT")"
    if ! atomic_link previous "$old_current_target"; then
      result_detail="previous-mv-failed"
      rm -f -- "$ROOT/.previous.new.$$"
      rm -rf -- "$tmp"
      return 1
    fi
  else
    rm -f -- "$PREVIOUS"
  fi
  if ! atomic_link current "$current_target"; then
    result_detail="current-mv-failed"
    rm -f -- "$ROOT/.current.new.$$"
    if [[ -n "$previous_target" ]]; then
      atomic_link previous "$previous_target" || true
    else
      rm -f -- "$PREVIOUS"
    fi
    rm -rf -- "$tmp"
    return 1
  fi
  rm -rf -- "$tmp"
  result_detail="updated"
  cleanup_versions "$tag" "$current_version"
  return 0
}

do_once() {
  result_version="unknown"
  result_detail="failed"
  if perform_update; then
    log_result "$result_detail" "$result_version"
    return 0
  fi
  log_result "$result_detail" "$result_version"
  if [[ "$result_detail" == metadata-failed || "$result_detail" == download-failed ]]; then
    return 75
  fi
  return 1
}

do_rollback() {
  local current_version previous_version
  if ! mkdir -p -- "$VERSIONS"; then
    log_result mkdir-versions-failed unknown
    return 1
  fi
  current_version="$(link_version "$CURRENT" 2>/dev/null || true)"
  previous_version="$(link_version "$PREVIOUS" 2>/dev/null || true)"
  if [[ -e "$CURRENT" && -z "$current_version" ]] || [[ -e "$PREVIOUS" && -z "$previous_version" ]]; then
    log_result rollback-rejected unknown
    return 1
  fi
  if [[ -z "$current_version" ]]; then
    log_result no-current unknown
    return 1
  fi
  if [[ "$previous_version" == "$current_version" ]]; then
    previous_version=""
  fi
  if ! printf '%s\n' "$current_version" >"$ROOT/.hold.new.$$"; then
    log_result hold-write-failed "$current_version"
    return 1
  fi
  if ! chmod 0644 "$ROOT/.hold.new.$$"; then
    rm -f -- "$ROOT/.hold.new.$$"
    log_result hold-chmod-failed "$current_version"
    return 1
  fi
  if [[ -n "$previous_version" ]]; then
    local old_current
    old_current="$(readlink -- "$CURRENT")"
    if ! atomic_link previous "$old_current" \
      || ! atomic_link current "versions/$previous_version"; then
      rm -f -- "$ROOT/.current.new.$$" "$ROOT/.previous.new.$$" "$ROOT/.hold.new.$$"
      log_result rollback-failed "$current_version"
      return 1
    fi
    if ! run_child --critical mv -f -- "$ROOT/.hold.new.$$" "$HOLD"; then
      log_result hold-mv-failed "$current_version"
      return 1
    fi
    cleanup_versions "$previous_version" "$current_version"
    log_result rolled-back "$previous_version"
  else
    rm -f -- "$CURRENT"
    rm -f -- "$PREVIOUS"
    if ! run_child --critical mv -f -- "$ROOT/.hold.new.$$" "$HOLD"; then
      log_result hold-mv-failed "$current_version"
      return 1
    fi
    cleanup_versions "" ""
    log_result removed-current "$current_version"
  fi
}

do_status() {
  local current_version previous_version held_version
  current_version="$(link_version "$CURRENT" 2>/dev/null || printf 'image')"
  previous_version="$(link_version "$PREVIOUS" 2>/dev/null || printf 'none')"
  held_version="$(cat -- "$HOLD" 2>/dev/null || printf 'none')"
  printf 'yt-dlp-updater: status current=%s previous=%s held=%s\n' \
    "$current_version" "$previous_version" "$held_version"
}

do_run() {
  local interval jitter delay network_retries=0 network_failure run_status schedule
  interval="${WOTOHA_YTDLP_UPDATE_INTERVAL_SECONDS:-21600}"
  if [[ ! "$interval" =~ ^[0-9]+$ ]] || (( interval < 3600 )); then
    log_result invalid-interval unknown
    return 2
  fi
  if ! repository_for_channel >/dev/null; then
    log_result invalid-channel unknown
    return 2
  fi
  jitter=$((RANDOM % 31))
  sleep_pid=""
  sleep "$jitter" & sleep_pid=$!
  wait "$sleep_pid" 2>/dev/null || true
  sleep_pid=""
  while [[ "$stop_requested" != true ]]; do
    if [[ "${WOTOHA_YTDLP_UPDATE_ENABLED:-true}" == "false" ]]; then
      result_detail="disabled"
      result_version="unknown"
      log_result "$result_detail" "$result_version"
      sleep 3600 & sleep_pid=$!
      wait "$sleep_pid" 2>/dev/null || true
      sleep_pid=""
      continue
    fi
    run_status=0
    network_failure=false
    if with_update_lock try internal-once; then
      :
    else
      run_status=$?
      [[ "$run_status" == 75 ]] && network_failure=true
    fi
    [[ "$stop_requested" == true ]] && break
    jitter=$((RANDOM % 1801))
    schedule="$(network_retry_schedule "$network_failure" "$network_retries" "$((interval + jitter))")"
    read -r delay network_retries <<<"$schedule"
    sleep "$delay" & sleep_pid=$!
    wait "$sleep_pid" 2>/dev/null || true
    sleep_pid=""
  done
}

trap 'on_term TERM' TERM
trap 'on_term INT' INT

command_name="${1:-run}"
case "$command_name" in
  run) do_run ;;
  once)
    if [[ "${WOTOHA_YTDLP_UPDATE_ENABLED:-true}" == "false" ]]; then
      log_result disabled unknown
      exit 0
    fi
    with_update_lock try internal-once
    ;;
  rollback) with_update_lock wait internal-rollback ;;
  status) do_status ;;
  internal-once) do_once ;;
  internal-rollback) do_rollback ;;
  *) printf 'usage: %s {run|once|rollback|status}\n' "$0" >&2; exit 2 ;;
esac
