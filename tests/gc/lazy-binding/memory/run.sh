#!/usr/bin/env bash

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Check lazy-binding memory counts using in-page assertions and
# per-process CSV samples from JS_DestroyContext.
#
# Usage:
#   run.sh [--binary PATH] [--filter STR] [--timeout SECS] [--verbose] [-x]
#   -x  Keep the temporary directory with CSVs and logs.

set -o errexit
set -o nounset
set -o pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd "${SCRIPT_DIR}/../../../.." && pwd)
PREF_FILE="${REPO_ROOT}/resources/wpt-prefs.json"

BINARY="${REPO_ROOT}/target/release/servoshell"
FILTER=""
TIMEOUT_SECS=60
VERBOSE=0
KEEP_TMPDIR=0

usage() {
  sed -n '7,12p' "$0" | sed -e 's/^# \{0,1\}//' | sed '/./!d'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary) BINARY=${2:?--binary needs a path}; shift 2 ;;
    --binary=*) BINARY=${1#*=}; shift ;;
    --filter) FILTER=${2:?--filter needs a string}; shift 2 ;;
    --filter=*) FILTER=${1#*=}; shift ;;
    --timeout) TIMEOUT_SECS=${2:?--timeout needs seconds}; shift 2 ;;
    --timeout=*) TIMEOUT_SECS=${1#*=}; shift ;;
    --verbose|-v) VERBOSE=1; shift ;;
    -x) KEEP_TMPDIR=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

[[ "${BINARY}" = /* ]] || BINARY="${REPO_ROOT}/${BINARY}"
if [[ ! -x "${BINARY}" ]]; then
  echo "error: ${BINARY} is not executable" >&2
  exit 2
fi
if [[ ! -f "${PREF_FILE}" ]]; then
  echo "error: ${PREF_FILE} is missing" >&2
  exit 2
fi

pages=("${SCRIPT_DIR}"/*.html)
generated_dir="${SCRIPT_DIR}/.generated"
mkdir -p "${generated_dir}"
tmpdir=$(mktemp -d "${generated_dir}/run.XXXXXXXX")
echo "Temporary results directory: ${tmpdir}"
if [[ ${KEEP_TMPDIR} -eq 0 ]]; then
  trap 'rm -rf "${tmpdir}"' EXIT
fi

# Expand the seven nested divs 17,280 times before loading the static page.
rainbow="${tmpdir}/01-static-rainbow.html"
ln -s "${SCRIPT_DIR}/mb.js" "${tmpdir}/mb.js"
awk '
  /^    <div class="a">/ {
    for (i = 0; i < 17280; i++) print
    next
  }
  { print }
' "${SCRIPT_DIR}/01-static-rainbow.html.in" >"${rainbow}"
pages=("${pages[0]}" "${rainbow}" "${pages[@]:1}")

total=0
failed=0
skipped=0

for page in "${pages[@]}"; do
  name=$(basename "${page}")
  base=${name%.html}
  if [[ -n "${FILTER}" && "${name}" != *"${FILTER}"* ]]; then
    skipped=$((skipped + 1))
    continue
  fi
  total=$((total + 1))

  log=${tmpdir}/${base}.log
  csv=${tmpdir}/${base}.csv
  status=0
  timeout --kill-after=5 "${TIMEOUT_SECS}s" \
    env SERVO_LAZY_BINDING_STATS=1 SERVO_MEMORY_STATS_PATH="${csv}" \
    "${BINARY}" -z \
    --prefs-file "${PREF_FILE}" "file://${page}" \
    >"${log}" 2>&1 || status=$?

  failures=$(grep -c '^\[FAIL\] ' "${log}" 2>/dev/null || true)
  summary=$(grep -c "^\[PASS\] ${base} " "${log}" 2>/dev/null || true)

  page_failed=0
  if [[ ${status} -eq 124 || ${status} -eq 137 ]]; then
    echo "[FAIL] ${name} (timed out after ${TIMEOUT_SECS}s)"
    page_failed=1
  elif [[ ${status} -ne 0 || ${failures} -ne 0 || ${summary} -eq 0 ]]; then
    echo "[FAIL] ${name} (exit ${status}, ${failures} failed checks, ${summary} summaries)"
    page_failed=1
  elif python3 "${SCRIPT_DIR}/check_stats.py" "${base}" "${csv}" >>"${log}" 2>&1; then
    echo "[PASS] ${name}"
  else
    echo "[FAIL] ${name} (shutdown memory stats)"
    page_failed=1
  fi

  if [[ ${page_failed} -ne 0 ]]; then
    failed=$((failed + 1))
  fi

  if [[ ${VERBOSE} -eq 1 || ${page_failed} -ne 0 ]]; then
    sed 's/^/    /' "${log}"
  fi
done

passed=$((total - failed))
if [[ ${skipped} -gt 0 ]]; then
  echo "lazy-binding memory: ${passed}/${total} pages passed (${skipped} skipped by --filter)"
else
  echo "lazy-binding memory: ${passed}/${total} pages passed"
fi
[[ ${failed} -eq 0 ]]
