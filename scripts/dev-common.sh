#!/usr/bin/env bash
set -eu

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(CDPATH= cd -- "${SCRIPT_DIR}/.." && pwd)"
DEV_ENV_FILE="${SLACKLOGGER_DEVELOPMENT_ENV:-/srv/slacklogger/dev/config/development.env}"

if [ ! -r "${DEV_ENV_FILE}" ]; then
    printf '%s\n' 'SlackLogger development.env is missing or unreadable.' >&2
    exit 1
fi

set -a
# shellcheck disable=SC1090
. "${DEV_ENV_FILE}"
set +a

cd "${PROJECT_DIR}"

CARGO_BIN="${CARGO_BIN:-cargo}"
if ! command -v "${CARGO_BIN}" >/dev/null 2>&1 && [ -x "${HOME}/.cargo/bin/cargo" ]; then
    CARGO_BIN="${HOME}/.cargo/bin/cargo"
fi
if ! command -v "${CARGO_BIN}" >/dev/null 2>&1; then
    printf '%s\n' 'cargo is missing from PATH and ~/.cargo/bin/cargo is unavailable.' >&2
    exit 1
fi

run_slacklogger() {
    "${CARGO_BIN}" run -- "$@"
}
