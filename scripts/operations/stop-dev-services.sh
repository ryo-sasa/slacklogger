#!/usr/bin/env bash
set -eu

# Stop only the selected SlackLogger development unit(s). This never disables
# boot configuration and never stops PostgreSQL, SSH, Tailscale, or another
# service.

if [ "$(id -u)" -ne 0 ]; then
    printf '%s\n' 'stop-dev-services.sh must run as root.' >&2
    exit 1
fi
if [ "$#" -gt 1 ]; then
    printf '%s\n' 'usage: stop-dev-services.sh [api|embedding|all]' >&2
    exit 2
fi

selection="${1:-all}"
case "${selection}" in
    api)
        units=(slacklogger-api-dev.service)
        ;;
    embedding)
        units=(slacklogger-embedding-dev.service)
        ;;
    all)
        units=(slacklogger-api-dev.service slacklogger-embedding-dev.service)
        ;;
    *)
        printf '%s\n' 'usage: stop-dev-services.sh [api|embedding|all]' >&2
        exit 2
        ;;
esac

failed=0
for unit in "${units[@]}"; do
    if systemctl stop "${unit}"; then
        printf 'Stopped: %s\n' "${unit}"
    else
        printf 'Failed to stop: %s\n' "${unit}" >&2
        failed=1
    fi
done
exit "${failed}"
