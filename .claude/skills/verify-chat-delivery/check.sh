#!/usr/bin/env bash
# See ../../verification/run.sh for what this takes and how it exits.
here=$(cd "$(dirname "$0")" && pwd)
exec "$here/../../verification/run.sh" delivery "$here" "$@"
