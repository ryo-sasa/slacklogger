#!/usr/bin/env bash
set -eu

# Install exactly the two scoped development units. This script does not
# enable either unit, change boot configuration, or touch any other service.

if [ "$(id -u)" -ne 0 ]; then
    printf '%s\n' 'install-dev-services.sh must run as root.' >&2
    exit 1
fi
if [ "$#" -ne 0 ]; then
    printf '%s\n' 'usage: install-dev-services.sh' >&2
    exit 2
fi

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(CDPATH= cd -- "${SCRIPT_DIR}/../.." && pwd)"
UNIT_DIR=/etc/systemd/system
DEVELOPMENT_ENV=/srv/slacklogger/dev/config/development.env
API_ENV=/srv/slacklogger/dev/config/api.env
EMBEDDING_TOKEN=/srv/slacklogger/dev/secrets/embedding.token

for private_file in \
    "${DEVELOPMENT_ENV}" \
    "${EMBEDDING_TOKEN}"; do
    if [ ! -f "${private_file}" ] || [ -L "${private_file}" ]; then
        printf '%s\n' 'required private development file is missing or symlinked.' >&2
        exit 1
    fi
    owner_mode="$(stat -c '%U %a' "${private_file}" 2>/dev/null)" || {
        printf '%s\n' 'required private development file metadata is unavailable.' >&2
        exit 1
    }
    if [ "${owner_mode}" != 'slackdev 600' ]; then
        printf '%s\n' 'required private development file must be slackdev:0600.' >&2
        exit 1
    fi
done

if [ ! -r "${PROJECT_DIR}/scripts/operations/prepare_api_env.py" ]; then
    printf '%s\n' 'prepare_api_env.py is missing from the checkout.' >&2
    exit 1
fi
PYTHON_BIN="${PYTHON_BIN:-python3}"
if ! command -v "${PYTHON_BIN}" >/dev/null 2>&1; then
    printf '%s\n' 'python3 is required to prepare the private API environment.' >&2
    exit 1
fi
"${PYTHON_BIN}" "${PROJECT_DIR}/scripts/operations/prepare_api_env.py" \
    --source "${DEVELOPMENT_ENV}" \
    --destination "${API_ENV}"

if [ ! -f "${API_ENV}" ] || [ -L "${API_ENV}" ]; then
    printf '%s\n' 'prepared API environment is missing or symlinked.' >&2
    exit 1
fi
api_owner_mode="$(stat -c '%U %a' "${API_ENV}" 2>/dev/null)" || {
    printf '%s\n' 'prepared API environment metadata is unavailable.' >&2
    exit 1
}
if [ "${api_owner_mode}" != 'slackdev 600' ]; then
    printf '%s\n' 'prepared API environment must be slackdev:0600.' >&2
    exit 1
fi

install -o root -g root -m 0644 \
    "${PROJECT_DIR}/deploy/systemd/slacklogger-api-dev.service" \
    "${UNIT_DIR}/slacklogger-api-dev.service"
install -o root -g root -m 0644 \
    "${PROJECT_DIR}/deploy/systemd/slacklogger-embedding-dev.service" \
    "${UNIT_DIR}/slacklogger-embedding-dev.service"

systemctl daemon-reload
printf '%s\n' 'Installed slacklogger-api-dev.service and slacklogger-embedding-dev.service.'
printf '%s\n' 'Units remain disabled; use start-dev-services.sh for an explicit start.'
