#!/usr/bin/env bash
# Static and offline compliance checks for material shipped in the container.
set -Eeuo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
VERSIONS="$ROOT/deploy/third-party-versions.env"
DOCKERFILE="$ROOT/Dockerfile"
PYTHON_REQUIREMENTS="$ROOT/deploy/python-worker-requirements.txt"
ABOUT_CONFIG="$ROOT/deploy/release-about.toml"
ABOUT_TEMPLATE="$ROOT/deploy/third-party-licenses.hbs"
NOTICES="$ROOT/THIRD_PARTY_NOTICES.md"
ATTRIBUTION_GENERATOR="$ROOT/deploy/generate-cargo-attributions.sh"

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

[[ -s "$VERSIONS" ]] || fail 'third-party version pins are required'
[[ -s "$DOCKERFILE" ]] || fail 'Dockerfile is required for container pin checks'
[[ -s "$PYTHON_REQUIREMENTS" ]] || fail 'hash-pinned Python worker requirements are required'
[[ -s "$ABOUT_CONFIG" && -s "$ABOUT_TEMPLATE" ]] \
  || fail 'cargo-about container policy and template are required'
[[ -s "$NOTICES" ]] || fail 'third-party container notices are required'
[[ -s "$ATTRIBUTION_GENERATOR" ]] || fail 'Cargo attribution generator is required'

bash -n "$ATTRIBUTION_GENERATOR" "$0"

# shellcheck source=/dev/null
source "$VERSIONS"
for variable in YTDLP_REPOSITORY YTDLP_VERSION PYTHON_YTDLP_VERSION \
  PYTHON_YTDLP_MODULE_VERSION REQUESTS_VERSION DENO_VERSION \
  DENO_X86_64_LINUX_GNU_SHA256; do
  [[ -n "${!variable:-}" ]] || fail "missing $variable"
done

case "$YTDLP_REPOSITORY" in
  yt-dlp/yt-dlp|yt-dlp/yt-dlp-nightly-builds) ;;
  *) fail 'YTDLP_REPOSITORY is not an official yt-dlp release repository' ;;
esac
[[ "$YTDLP_VERSION" =~ ^[0-9]{4}[.][0-9]{2}[.][0-9]{2}([.][0-9]{6})?$ ]] \
  || fail 'YTDLP_VERSION is not a release tag'
[[ "$PYTHON_YTDLP_MODULE_VERSION" =~ ^[0-9]{4}[.][0-9]{2}[.][0-9]{2}([.][0-9]{6})?$ ]] \
  || fail 'PYTHON_YTDLP_MODULE_VERSION is not a release version'
[[ "$PYTHON_YTDLP_VERSION" =~ ^[0-9]+([.][0-9]+)+([.]dev[0-9]+)?$ ]] \
  || fail 'PYTHON_YTDLP_VERSION is not a valid pinned distribution version'

# PEP 440 normalizes zero-padded numeric release segments in package metadata
# (for example, 07 becomes 7) while yt-dlp's module version keeps the tag form.
normalize_numeric_release() {
  local version="$1" normalized="" part
  local -a parts
  IFS='.' read -r -a parts <<< "$version"
  for part in "${parts[@]}"; do
    [[ "$part" =~ ^[0-9]+$ ]] || return 1
    normalized+="${normalized:+.}$((10#$part))"
  done
  printf '%s' "$normalized"
}
expected_python_ytdlp_distribution="$(normalize_numeric_release "$PYTHON_YTDLP_MODULE_VERSION")" \
  || fail 'PYTHON_YTDLP_MODULE_VERSION cannot be normalized as a PEP 440 release'
expected_python_ytdlp_distribution+='.dev0'
[[ "$PYTHON_YTDLP_VERSION" == "$expected_python_ytdlp_distribution" ]] \
  || fail 'Python yt-dlp distribution and module pins are inconsistent'
[[ "$REQUESTS_VERSION" =~ ^[0-9]+[.][0-9]+[.][0-9]+$ ]] \
  || fail 'REQUESTS_VERSION is not a release version'
[[ "$DENO_VERSION" =~ ^[0-9]+[.][0-9]+[.][0-9]+$ ]] \
  || fail 'DENO_VERSION is not a release version'
[[ "$DENO_X86_64_LINUX_GNU_SHA256" =~ ^[0-9a-f]{64}$ ]] \
  || fail 'Deno digest is not lowercase SHA-256'
printf 'ok - third-party version pins are present, well formed, and consistent\n'

require_docker_arg() {
  local name="$1" value="$2"
  awk -v expected="$name=$value" \
    '$1 == "ARG" && $2 == expected { found = 1 } END { exit !found }' \
    "$DOCKERFILE" || fail "Dockerfile ARG $name does not match its version pin"
}

require_docker_env() {
  local name="$1" value="$2"
  awk -v expected="$name=$value" \
    '$1 == "ENV" { in_env = 1 }
     in_env { for (field = 1; field <= NF; field++) if ($field == expected) found = 1
       if ($NF != "\\") in_env = 0
     }
     END { exit !found }' "$DOCKERFILE" \
    || fail "Dockerfile ENV $name does not match its version pin"
}

require_docker_arg YTDLP_REPOSITORY "$YTDLP_REPOSITORY"
require_docker_arg YTDLP_VERSION "$YTDLP_VERSION"
require_docker_arg DENO_VERSION "$DENO_VERSION"
require_docker_arg DENO_SHA256 "$DENO_X86_64_LINUX_GNU_SHA256"
require_docker_env WOTOHA_YTDLP_PYTHON_EXPECTED_VERSION "$PYTHON_YTDLP_MODULE_VERSION"
grep -Fq 'WOTOHA_YTDLP_IMAGE_VERSION=$YTDLP_VERSION' "$DOCKERFILE" \
  || fail 'Docker image yt-dlp version is not tied to the CLI build pin'
grep -Fq 'COPY deploy/yt-dlp-updater.sh deploy/yt-dlp-public.key /app/updater/' "$DOCKERFILE" \
  || fail 'Docker image does not include the updater and public verification key'
printf 'ok - Dockerfile ARG and ENV values match the version pins\n'

# The checked-in requirements use one pinned project followed by one or more
# continued SHA-256 hash lines. Reject unpinned or unhashed additions as well
# as malformed continuation lines.
awk '
function trim(value) {
  sub(/^[[:space:]]+/, "", value)
  sub(/[[:space:]]+$/, "", value)
  return value
}
function without_continuation(value) {
  value = trim(value)
  if (substr(value, length(value), 1) == "\\") {
    value = substr(value, 1, length(value) - 1)
  }
  return trim(value)
}
BEGIN { pending = 0; hash_seen = 0; requirement_count = 0; require_hashes_count = 0 }
{
  line = trim($0)
  if (line == "" || line ~ /^#/) next
  if (line == "--require-hashes") {
    require_hashes_count++
    next
  }
  if (line ~ /^[A-Za-z0-9][A-Za-z0-9._-]*==[^[:space:]]+[[:space:]]*\\$/) {
    if (pending) exit 1
    requirement_count++
    pending = 1
    hash_seen = 0
    next
  }
  if (line ~ /^--hash=sha256:[0-9a-f]+([[:space:]]*\\)?$/) {
    if (!pending) exit 1
    hash = without_continuation(line)
    sub(/^--hash=sha256:/, "", hash)
    if (length(hash) != 64) exit 1
    hash_seen = 1
    if (substr(trim(line), length(trim(line)), 1) != "\\") {
      pending = 0
      hash_seen = 0
    }
    next
  }
  exit 1
}
END {
  if (require_hashes_count != 1 || pending || requirement_count == 0) exit 1
}
' "$PYTHON_REQUIREMENTS" \
  || fail 'Python worker requirements must be pinned with == and include SHA-256 hashes under --require-hashes'

require_python_pin() {
  local package="$1" expected="$2" actual
  actual="$(awk -v package="$package" '
    {
      line = $0
      sub(/^[[:space:]]*/, "", line)
      prefix = package "=="
      if (index(line, prefix) == 1) {
        value = substr(line, length(prefix) + 1)
        sub(/[[:space:]]+$/, "", value)
        if (substr(value, length(value), 1) == "\\") value = substr(value, 1, length(value) - 1)
        sub(/[[:space:]]+$/, "", value)
        found++
        result = value
      }
    }
    END { if (found != 1) exit 1; print result }
  ' "$PYTHON_REQUIREMENTS")" || fail "Python requirements do not contain one exact $package pin"
  [[ "$actual" == "$expected" ]] || fail "Python requirement $package does not match its version pin"
}
require_python_pin requests "$REQUESTS_VERSION"
require_python_pin yt-dlp "$PYTHON_YTDLP_VERSION"
printf 'ok - Python worker requirements enforce hashes and match yt-dlp and Requests pins\n'

! grep -Fq 'LGPL-2.1-or-later' "$ABOUT_CONFIG" \
  || fail 'container license policy must not broadly accept LGPL-2.1-or-later'
grep -Fq 'MPL-2.0' "$ABOUT_CONFIG" \
  || fail 'container license policy does not explicitly review MPL-2.0'
grep -Fqx 'ignore-build-dependencies = false' "$ABOUT_CONFIG" \
  || fail 'container license policy must include locked build dependencies'
grep -Fqx 'ignore-dev-dependencies = false' "$ABOUT_CONFIG" \
  || fail 'container license policy must include the complete workspace graph'
grep -Fq 'https://crates.io/api/v1/crates/{{crate.name}}/{{crate.version}}/download' "$ABOUT_TEMPLATE" \
  || fail 'cargo-about template does not expose exact crate source downloads'
printf 'ok - cargo-about license policy and source links are present\n'

grep -Fq 'cargo install cargo-about --version 0.9.1 --locked --features cli' "$DOCKERFILE" \
  || fail 'Dockerfile must install cargo-about 0.9.1 with --locked'
grep -Fq 'cargo about generate --frozen --fail' "$DOCKERFILE" \
  || fail 'Dockerfile must generate licenses with --frozen --fail'
printf 'ok - Dockerfile pins cargo-about and fails closed when generating licenses\n'

for notice_path in \
  '/app/licenses/Cargo.lock' \
  '/app/licenses/rust/license-inventory.json' \
  '/app/licenses/rust/THIRD_PARTY_LICENSES.html' \
  '/app/licenses/rust/THIRD_PARTY_ATTRIBUTIONS.txt'; do
  grep -Fq -- "$notice_path" "$NOTICES" \
    || fail "notices do not describe generated container license material: $notice_path"
done
grep -Fq 'https://www.mozilla.org/MPL/2.0/' "$NOTICES" \
  || fail 'notices do not link the MPL-2.0 terms'
for model_contract in \
  'include_bytes!' \
  'does not duplicate the approximately 10 MiB' \
  'copyright attribution and complete pinned MIT license texts are included' \
  '/app/licenses/models/' \
  'No training files or datasets are included.' \
  'may have separate terms'; do
  grep -Fq -- "$model_contract" "$NOTICES" \
    || fail "notices are missing embedded-model container attribution: $model_contract"
done
! grep -Fq "This is sufficient for MIT's redistribution terms" "$NOTICES" \
  || fail 'notices make an unsupported blanket MIT sufficiency claim'
! grep -Fq 'MIT imposes no source-availability requirement' "$NOTICES" \
  || fail 'notices make an unsupported source-availability conclusion'
printf 'ok - container notices describe generated licenses, MPL terms, and embedded model attribution\n'

work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT

if command -v cargo >/dev/null 2>&1 && command -v jq >/dev/null 2>&1; then
  metadata_file="$work_dir/cargo-metadata.json"
  cargo metadata --locked --format-version 1 > "$metadata_file" \
    || fail 'cargo metadata could not read the locked dependency graph'
  mpl_packages="$(jq -er '
    [.packages[] | select((.license // "") | contains("MPL-2.0"))
      | [.name, .version, (.repository // "")] | @tsv] | .[]
  ' "$metadata_file")" || fail 'could not read MPL-2.0 packages from locked Cargo metadata'
  [[ -n "$mpl_packages" ]] || fail 'locked dependency graph has no MPL-2.0 packages to audit'
  while IFS=$'\t' read -r name version repository; do
    repository="${repository%$'\r'}"
    [[ -n "$repository" ]] || fail "MPL-2.0 package has no upstream repository: $name $version"
    source_url="https://crates.io/api/v1/crates/$name/$version/download"
    grep -Fq -- "$source_url" "$NOTICES" \
      || fail "notices lack the exact crates.io source link for MPL-2.0 package: $name $version"
    grep -Fq -- "$repository" "$NOTICES" \
      || fail "notices lack the upstream repository for MPL-2.0 package: $name $version"
  done <<< "$mpl_packages"
  printf 'ok - all locked MPL-2.0 packages have exact source and upstream links\n'
else
  missing_tools=()
  command -v cargo >/dev/null 2>&1 || missing_tools+=(cargo)
  command -v jq >/dev/null 2>&1 || missing_tools+=(jq)
  if [[ ${CI+x} == x ]]; then
    fail "CI requires cargo and jq for the locked MPL-2.0 source audit (missing: ${missing_tools[*]})"
  fi
  printf 'skip - locked MPL-2.0 package source audit (developer machine is missing: %s)\n' "${missing_tools[*]}"
fi

if command -v jq >/dev/null 2>&1; then
  fixture_dir="$work_dir/attribution-fixture"
  mkdir -p "$fixture_dir"
  attribution_source="$fixture_dir/attribution-source"
  mkdir -p "$attribution_source"
  printf '[package]\nname = "fixture"\nversion = "1.0.0"\n' \
    > "$attribution_source/Cargo.toml"
  printf 'Copyright 2026 Attribution Fixture\n' > "$attribution_source/COPYRIGHT"
  jq --null-input --arg manifest "$attribution_source/Cargo.toml" \
    '{packages: [{name: "fixture", version: "1.0.0", source: "registry+fixture", manifest_path: $manifest}]}' \
    > "$fixture_dir/metadata.json"
  bash "$ATTRIBUTION_GENERATOR" "$fixture_dir/metadata.json" "$fixture_dir/attributions.txt"
  grep -Fq '===== fixture 1.0.0' "$fixture_dir/attributions.txt" \
    && grep -Fq 'Copyright 2026 Attribution Fixture' "$fixture_dir/attributions.txt" \
    || fail 'offline attribution fixture omitted a package copyright file'
  printf 'ok - Cargo attribution generator passes its offline fixture\n'
else
  if [[ ${CI+x} == x ]]; then
    fail 'CI requires jq for the offline Cargo attribution fixture'
  fi
  printf 'skip - offline Cargo attribution fixture (developer machine is missing: jq)\n'
fi

printf 'ok - container redistribution compliance checks passed\n'
