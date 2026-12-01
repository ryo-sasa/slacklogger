#!/usr/bin/env bash
set -eu

# Start only the selected SlackLogger development unit(s). This never enables
# a unit and never starts PostgreSQL, SSH, Tailscale, or another service.

if [ "$(id -u)" -ne 0 ]; then
    printf '%s\n' 'start-dev-services.sh must run as root.' >&2
    exit 1
fi
if [ "$#" -gt 1 ]; then
    printf '%s\n' 'usage: start-dev-services.sh [api|embedding|all]' >&2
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
        units=(slacklogger-embedding-dev.service slacklogger-api-dev.service)
        ;;
    *)
        printf '%s\n' 'usage: start-dev-services.sh [api|embedding|all]' >&2
        exit 2
        ;;
esac

failed=0
for unit in "${units[@]}"; do
    if systemctl start "${unit}"; then
        printf 'Started: %s\n' "${unit}"
    else
        printf 'Failed to start: %s\n' "${unit}" >&2
        failed=1
    fi
done
exit "${failed}"
