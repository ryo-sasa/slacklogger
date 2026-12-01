#!/usr/bin/env bash
set -eu

# shellcheck source=dev-common.sh
. "$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/dev-common.sh"
run_slacklogger ingest-semantic-fixture "$@"
