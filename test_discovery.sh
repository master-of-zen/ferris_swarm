#!/usr/bin/env bash
# Both historical discovery entry points exercise the current worker and client.
set -euo pipefail
exec "$(dirname "$0")/test_mdns.sh" "$@"
