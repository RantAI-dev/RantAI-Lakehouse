#!/usr/bin/env bash
# Tests for scripts/record-staging-api-image.sh (OPS-43 / QA LH-EXTRA-11).
#
# No network, no containers: the script only edits an env file, so these tests
# drive it against files in a temporary directory and read them back. What is
# proved: the recorded key is exactly one line whatever the file's previous
# state, the other keys of the file are untouched, a value that is not an image
# reference is refused with the file left alone, and a missing `.env` is never
# created.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
HELPER="${SCRIPT_DIR}/../../record-staging-api-image.sh"

RED='\033[0;31m'
GREEN='\033[0;32m'
NC='\033[0m'

PASS=0
FAIL=0

log_pass() {
  printf '%b\n' "${GREEN}PASS${NC} $1"
  PASS=$((PASS + 1))
}

log_fail() {
  printf '%b\n' "${RED}FAIL${NC} $1"
  FAIL=$((FAIL + 1))
}

if [ ! -f "$HELPER" ]; then
  printf '%s\n' "Helper not found at $HELPER" >&2
  exit 1
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# The other keys the deploy writes before this script runs: a `.env` this
# script must never truncate, reorder or rewrite.
write_env() {
  cat > "$1" <<'EOF'
POSTGRES_PASSWORD=not-a-real-value
LAKEHOUSE_DB_APP_PASSWORD=not-a-real-value
# a comment the deploy wrote
NEXT_PUBLIC_SSO_ENABLED=true
EOF
}

expect_eq() {
  local name="$1" expected="$2" actual="$3"
  if [ "$expected" = "$actual" ]; then
    log_pass "$name"
  else
    log_fail "$name: expected '${expected}', got '${actual}'"
  fi
}

expect_fail() {
  local name="$1"
  shift
  local out rc=0
  out="$("$@" 2>&1)" || rc=$?
  if [ "$rc" -ne 0 ]; then
    log_pass "$name"
  else
    log_fail "$name: expected a non-zero exit, got 0 (output: ${out})"
  fi
}

count_key() {
  # shellcheck disable=SC2016 # the pattern is a literal regex, not a variable
  grep -c '^LAKEHOUSE_API_IMAGE=' "$1" || true
}

# ── 1. The tag is recorded, and every other key survives byte for byte ──────
ENV1="${TMP}/env1"
write_env "$ENV1"
before_others="$(grep -v '^LAKEHOUSE_API_IMAGE=' "$ENV1")"
"$HELPER" rantai-lakehouse-api:ci "$ENV1" >/dev/null
expect_eq "records the tag once" "1" "$(count_key "$ENV1")"
expect_eq "records the tag verbatim" "LAKEHOUSE_API_IMAGE=rantai-lakehouse-api:ci" \
  "$(grep '^LAKEHOUSE_API_IMAGE=' "$ENV1")"
expect_eq "leaves every other key untouched" "$before_others" \
  "$(grep -v '^LAKEHOUSE_API_IMAGE=' "$ENV1")"

# ── 2. Idempotent: a second run replaces the line, it does not add one ──────
"$HELPER" rantai-lakehouse-api:local "$ENV1" >/dev/null
expect_eq "a second run still leaves exactly one line" "1" "$(count_key "$ENV1")"
expect_eq "a second run replaces the tag" "LAKEHOUSE_API_IMAGE=rantai-lakehouse-api:local" \
  "$(grep '^LAKEHOUSE_API_IMAGE=' "$ENV1")"
expect_eq "a second run still leaves every other key untouched" "$before_others" \
  "$(grep -v '^LAKEHOUSE_API_IMAGE=' "$ENV1")"

# ── 3. A file whose last line has no trailing newline is not glued ──────────
ENV3="${TMP}/env3"
printf 'POSTGRES_PASSWORD=not-a-real-value\nNEXT_PUBLIC_SSO_ENABLED=true' > "$ENV3"
"$HELPER" rantai-lakehouse-api:ci "$ENV3" >/dev/null
expect_eq "does not glue the new line onto the last one" \
  "NEXT_PUBLIC_SSO_ENABLED=true" "$(grep -v '^LAKEHOUSE_API_IMAGE=' "$ENV3" | tail -n 1)"
expect_eq "appends exactly one line to a file without a trailing newline" \
  "1" "$(count_key "$ENV3")"

# ── 4. A digest-pinned reference is accepted ───────────────────────────────
ENV4="${TMP}/env4"
write_env "$ENV4"
digest="ghcr.io/rantai-dev/lakehouse-api:0.2.1@sha256:$(printf '0%.0s' $(seq 1 64))"
"$HELPER" "$digest" "$ENV4" >/dev/null
expect_eq "records a digest-pinned reference" "LAKEHOUSE_API_IMAGE=${digest}" \
  "$(grep '^LAKEHOUSE_API_IMAGE=' "$ENV4")"

# ── 5. Values that are not image references are refused, file untouched ────
ENV5="${TMP}/env5"
write_env "$ENV5"
write_env "${TMP}/env5.expected"
expect_fail "refuses an empty value" "$HELPER" "" "$ENV5"
expect_fail "refuses a value with whitespace" "$HELPER" "two tags" "$ENV5"
expect_fail "refuses a second line injected through the value" "$HELPER" \
  "$(printf 'ok\nPOSTGRES_PASSWORD=owned')" "$ENV5"
expect_fail "refuses a value with a shell substitution" "$HELPER" '$(id)' "$ENV5"
expect_eq "a refused value leaves the file unchanged" "" \
  "$(diff -u "${TMP}/env5.expected" "$ENV5" >/dev/null 2>&1 || echo differs)"

# ── 6. A missing .env is refused, never created ───────────────────────────
MISSING="${TMP}/no-such-env"
expect_fail "refuses a missing env file" "$HELPER" "rantai-lakehouse-api:ci" "$MISSING"
if [ -e "$MISSING" ]; then
  log_fail "does not create a missing env file"
else
  log_pass "does not create a missing env file"
fi

printf '\n%s passed, %s failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
