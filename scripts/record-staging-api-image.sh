#!/usr/bin/env bash
# Record the image a staging deploy actually ran, so a hand restart reuses it.
#
# QA LH-EXTRA-11 (OPS-43): on the staging host, a plain `docker compose up -d`
# in the deploy's checkout interpolates
# `image: ${LAKEHOUSE_API_IMAGE:-rantai-lakehouse-api:local}`
# (`docker-compose.yml`), and `LAKEHOUSE_API_IMAGE` reached compose ONLY
# through the deploy step's own environment. The `.env` compose reads had no
# line for it, so the manual restart after a deploy fell back to `:local`: on
# 29 Nov an eight-day-old image whose migrations were older than the schema
# the deploy's CI-built image had already applied, so `lakehouse-db-migrate`
# died with "migration 145 was previously applied but is missing in the
# resolved migrations" and the API was down for about half an hour.
#
# Persisting the tag the deploy ran into `.env` is what makes the manual
# restart start the image the schema belongs to. The write touches ONE key
# and is idempotent: the deploy rebuilds `.env` from scratch on every run, an
# operator may run this by hand after a rollback, and a second
# `LAKEHOUSE_API_IMAGE=` line would make "which image am I on" a last-wins
# guess.
#
# Usage: scripts/record-staging-api-image.sh <image-ref> [env-file]
#   scripts/record-staging-api-image.sh rantai-lakehouse-api:ci .env
set -euo pipefail

if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
  echo "usage: $0 <image-ref> [env-file]" >&2
  exit 2
fi

image="$1"
env_file="${2:-.env}"

# Fail closed on anything that is not an image reference. An empty value would
# put compose back on `:local` (the stale image this exists to prevent), and a
# value carrying whitespace or a newline would write a SECOND line into a file
# compose treats as code -- `ok\nPOSTGRES_PASSWORD=x` must never be recorded.
# Whitespace is refused on its own, before the pattern: it is the only way a
# value can span lines, and a line-based pattern would otherwise accept the
# first line of such a value.
case "$image" in
  *[[:space:]]*)
    printf 'refusing to record a value containing whitespace: %q\n' "$image" >&2
    exit 1
    ;;
esac
if ! printf '%s' "$image" | grep -Eq '^[A-Za-z0-9][A-Za-z0-9._/-]*(:[A-Za-z0-9._-]+)?(@sha256:[0-9a-f]{64})?$'; then
  echo "refusing to record a value that is not an image reference: '${image}'" >&2
  exit 1
fi

# Never create the file. A `.env` holding only this key is a `.env` without
# `POSTGRES_PASSWORD` and the other must-set values, and the next `up` fails
# on a different line than the one this script exists to keep right.
if [ ! -f "$env_file" ]; then
  echo "refusing to create ${env_file}: it must already exist (the deploy writes it before the stack starts)" >&2
  exit 1
fi

# Delete every existing line for the key, then append exactly one, on a line of
# its own. `sed -i '/^KEY=/d'` then `printf '\nKEY=..\n' >>` is the pattern the
# deploy already uses for its own keys (`LLM_KEY`): appending to a file whose
# last line has no trailing newline would otherwise glue the new line onto it.
sed -i '/^LAKEHOUSE_API_IMAGE=/d' "$env_file"
printf '\nLAKEHOUSE_API_IMAGE=%s\n' "$image" >> "$env_file"

echo "recorded LAKEHOUSE_API_IMAGE=${image} in ${env_file}"
