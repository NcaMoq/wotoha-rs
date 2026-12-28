#!/usr/bin/env bash
set -Eeuo pipefail

name="${0##*/}"
case "$name" in
  curl)
    output="" maximum="" max_time="" url="" write_out="" retries="" retry_delay="" retry_all_errors=false
    while (($#)); do
      case "$1" in
        -o|--output) output="$2"; shift 2 ;;
        --max-filesize) maximum="$2"; shift 2 ;;
        --max-time) max_time="$2"; shift 2 ;;
        --write-out) write_out="$2"; shift 2 ;;
        --retry) retries="$2"; shift 2 ;;
        --retry-delay) retry_delay="$2"; shift 2 ;;
        --proto|--proto-redir|--connect-timeout) shift 2 ;;
        --fail|--silent|--show-error|--location|--remove-on-error|--retry-all-errors)
          [[ "$1" != --retry-all-errors ]] || retry_all_errors=true
          shift ;;
        https://*) url="$1"; shift ;;
        *) shift ;;
      esac
    done
    [[ -n "$url" && -n "$output" && -n "${FIXTURE_DIR:-}" ]]
    asset="${url##*/}"
    expected_retries=8
    expected_max_time=180
    if [[ "$url" == */releases/latest ]]; then expected_retries=5; expected_max_time=30; fi
    [[ "$retries" == "$expected_retries" && "$retry_delay" == 1 \
      && "$retry_all_errors" == true && "$max_time" == "$expected_max_time" ]] \
      || { printf 'unexpected curl retry policy for %s\n' "$asset" >&2; exit 65; }
    if [[ -n "${FAKE_CURL_STARTED_FILE:-}" ]]; then
      printf '%s\n' "$asset" >>"$FAKE_CURL_STARTED_FILE"
    fi
    if [[ -n "${FAKE_CURL_DELAY_SECONDS:-}" ]] \
      && { [[ -z "${FAKE_CURL_DELAY_ASSET:-}" ]] || [[ "$FAKE_CURL_DELAY_ASSET" == "$asset" ]]; }; then
      /bin/sleep "$FAKE_CURL_DELAY_SECONDS"
    fi
    if [[ "${FAKE_CURL_FAIL_ASSET:-}" == "$asset" ]]; then
      printf '%s' "${FAKE_CURL_HTTP_STATUS:-503}"
      exit "${FAKE_CURL_EXIT_CODE:-22}"
    fi
    if [[ "$url" == */releases/latest ]]; then
      source_file="$FIXTURE_DIR/release.json"
    else
      case "${url##*/}" in
        yt-dlp_linux) source_file="$FIXTURE_DIR/yt-dlp_linux" ;;
        yt-dlp) source_file="$FIXTURE_DIR/yt-dlp" ;;
        SHA2-256SUMS) source_file="$FIXTURE_DIR/SHA2-256SUMS" ;;
        SHA2-256SUMS.sig) source_file="$FIXTURE_DIR/SHA2-256SUMS.sig" ;;
        *) exit 64 ;;
      esac
    fi
    if [[ "${FAKE_CURL_OVERSIZE:-}" == "$asset" ]]; then
      [[ -z "$write_out" ]] || printf '200'
      exit 63
    fi
    [[ -f "$source_file" ]] || exit 66
    size="$(stat --format=%s "$source_file")"
    [[ -z "$maximum" ]] || (( size <= maximum )) || exit 63
    mkdir -p "$(dirname "$output")"
    cp -- "$source_file" "$output"
    [[ -z "$write_out" ]] || printf '200'
    ;;
  gpg)
    [[ ! -e "/proc/$$/fd/9" ]] || exit 9
    if [[ " $* " == *" --with-colons "* ]]; then
      printf 'pub:-:2048:1:57CF65933B5A7581:0:0:::::::\n'
      printf 'fpr:::::::::%s:\n' "${FAKE_GPG_KEY_FINGERPRINT:-AC0CBBE6848D6A873464AF4E57CF65933B5A7581}"
      exit 0
    fi
    if [[ " $* " == *" --verify "* ]]; then
      [[ "${FAKE_GPG_VERIFY_FAIL:-false}" != true ]] || exit 1
      printf '[GNUPG:] VALIDSIG %s 2026-12-27 1798320000 0 4 0 1 10 00 %s\n' \
        "${FAKE_GPG_SIGNATURE_FINGERPRINT:-AC0CBBE6848D6A873464AF4E57CF65933B5A7581}" \
        "${FAKE_GPG_PRIMARY_FINGERPRINT:-AC0CBBE6848D6A873464AF4E57CF65933B5A7581}"
      exit 0
    fi
    exit 0
    ;;
  jq)
    args=" $* "
    file="${!#}"
    if [[ "$args" == *".tag_name"* ]]; then
      /usr/bin/python3 - "$file" <<'PY'
import json, re, sys
tag = json.load(open(sys.argv[1], encoding="utf-8")).get("tag_name")
if not isinstance(tag, str) or not re.fullmatch(r"[0-9]{4}\.[0-9]{2}\.[0-9]{2}(?:\.[0-9]{6})?", tag):
    raise SystemExit(1)
print(tag)
PY
      exit
    fi
    if [[ "$args" == *"--arg name"* ]]; then
      asset_name=""
      while (($#)); do
        if [[ "$1" == --arg && "${2:-}" == name ]]; then asset_name="$3"; break; fi
        shift
      done
      /usr/bin/python3 - "$file" "$asset_name" <<'PY'
import json, sys
release = json.load(open(sys.argv[1], encoding="utf-8"))
assets = [item.get("browser_download_url") for item in release.get("assets", []) if item.get("name") == sys.argv[2]]
if len(assets) != 1 or not isinstance(assets[0], str):
    raise SystemExit(1)
print(assets[0])
PY
      exit
    fi
    if [[ "$args" == *"--arg version"* && "$file" == *.json ]]; then
      expected_version=""
      while (($#)); do
        if [[ "$1" == --arg && "${2:-}" == version ]]; then expected_version="$3"; break; fi
        shift
      done
      /usr/bin/python3 - "$file" "$expected_version" <<'PY'
import json, re, sys
try:
    manifest = json.load(open(sys.argv[1], encoding="utf-8"))
    version = sys.argv[2]
    files = manifest["files"]
    cli, python = files["yt-dlp_linux"], files["yt-dlp"]
    valid = (manifest.get("schema_version") == 1 and manifest.get("version") == version
        and isinstance(manifest.get("verified_at"), str) and len(manifest["verified_at"]) > 0
        and manifest.get("repository") in ("yt-dlp/yt-dlp", "yt-dlp/yt-dlp-nightly-builds")
        and all(isinstance(item.get("size"), int) and item["size"] > 0
                and re.fullmatch(r"[0-9a-f]{64}", item.get("sha256", ""))
                for item in (cli, python)))
    if not valid:
        raise SystemExit(1)
    print("\t".join(map(str, (version, cli["size"], cli["sha256"], python["size"], python["sha256"]))))
except (OSError, ValueError, KeyError, TypeError):
    raise SystemExit(1)
PY
      exit
    fi
    if [[ "$args" == *" -n "* ]]; then
      declare -A values=()
      while (($#)); do
        case "$1" in
          --arg|--argjson) values["$2"]="$3"; shift 3 ;;
          *) shift ;;
        esac
      done
      /usr/bin/python3 - "${values[repository]}" "${values[version]}" "${values[verified_at]}" \
        "${values[cli_digest]}" "${values[python_digest]}" "${values[cli_size]}" "${values[python_size]}" <<'PY'
import json, sys
repository, version, verified_at, cli_hash, py_hash, cli_size, py_size = sys.argv[1:]
print(json.dumps({"schema_version": 1, "repository": repository, "version": version,
    "verified_at": verified_at, "files": {"yt-dlp_linux": {"size": int(cli_size), "sha256": cli_hash},
    "yt-dlp": {"size": int(py_size), "sha256": py_hash}}}, separators=(",", ":")))
PY
      exit
    fi
    exit 64
    ;;
  mv)
    destination="${!#}"
    if [[ "${FAKE_MV_FAIL_DEST:-}" == "${destination##*/}" ]]; then exit 1; fi
    exec /bin/mv "$@"
    ;;
  sleep)
    if [[ -n "${FAKE_SLEEP_RECORD_FILE:-}" ]]; then
      printf '%s\n' "$*" >>"$FAKE_SLEEP_RECORD_FILE"
      count="$(wc -l <"$FAKE_SLEEP_RECORD_FILE")"
      if [[ -n "${FAKE_SLEEP_STOP_AFTER:-}" ]] && (( count == FAKE_SLEEP_STOP_AFTER )); then
        kill -TERM "$PPID" 2>/dev/null || true
      fi
      exit 0
    fi
    exec /bin/sleep "$@"
    ;;
  *)
    printf 'unexpected mock command: %s\n' "$name" >&2
    exit 64
    ;;
esac
