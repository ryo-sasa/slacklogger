#!/usr/bin/env bash
# D0-only opt-in launcher. Never source dev-common.sh or an environment file.
set +x
set -euo pipefail
umask 0077

fail() {
    printf 'collector-launch: state=rejected code=%s\n' "$1" >&2
    exit 78
}

clean_environment=false
if [[ "${1-}" == --clean-environment ]]; then
    clean_environment=true
    shift
fi
[[ $# == 3 && "$1" == --profile ]] || fail usage
profile="$2"
action="$3"
case "$action" in
    --check|--run|--once|--retry-blocked-once) ;;
    *) fail usage ;;
esac
[[ "$profile" =~ ^/[[:alnum:]_./-]+/slacklogger-runtime-collector-d0-synthetic-[a-z0-9-]+/config/collector[.]conf$ ]] || fail profile_path

# exec -c removes inherited DB/Slack credentials, proxy and logging overrides.
# Only a nonsecret profile path and a fixed action cross this boundary.
if [[ "$clean_environment" == false ]]; then
    exec -c /bin/bash "${BASH_SOURCE[0]}" --clean-environment --profile "$profile" "$action"
fi
# The internal argument is not a way to bypass environment isolation.
while IFS= read -r exported_name; do
    case "$exported_name" in
        PWD|SHLVL|_) ;;
        *) fail inherited_environment ;;
    esac
done < <(compgen -e)
export PATH=/usr/bin:/bin LC_ALL=C

script_dir="$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" 2>/dev/null && pwd -P)" || fail source_path
project_dir="$(CDPATH= cd -- "$script_dir/.." 2>/dev/null && pwd -P)" || fail source_path
source_name="${project_dir##*/}"
[[ "$source_name" =~ ^slacklogger-isolated-collector-d0-synthetic-([a-z0-9][a-z0-9-]{0,31})$ ]] || fail source_not_isolated
snapshot="${BASH_REMATCH[1]}"
projects_dir="${project_dir%/*}"
[[ "${projects_dir##*/}" == projects ]] || fail source_path
owner_root="${projects_dir%/*}"
runtime="$owner_root/slacklogger-runtime-collector-d0-synthetic-$snapshot"
[[ "$profile" == "$runtime/config/collector.conf" ]] || fail profile_snapshot_mismatch
case "$project_dir" in /mnt/*|/srv/slacklogger/dev/*) fail source_path ;; esac

platform="$(uname -s 2>/dev/null)" || fail platform
metadata() {
    case "$platform" in
        Linux) stat -c '%u:%a' -- "$1" 2>/dev/null ;;
        Darwin) stat -f '%u:%Lp' "$1" 2>/dev/null ;;
        *) return 1 ;;
    esac
}
private_directory() {
    [[ -d "$1" && ! -L "$1" ]] || fail runtime_permissions
    [[ "$(metadata "$1")" == "$EUID:700" ]] || fail runtime_permissions
}
private_file() {
    [[ -f "$1" && ! -L "$1" && -r "$1" ]] || fail config_permissions
    [[ "$(metadata "$1")" == "$EUID:600" ]] || fail config_permissions
}
private_directory "$runtime"
private_directory "$runtime/config"
runtime_real="$(CDPATH= cd -- "$runtime" 2>/dev/null && pwd -P)" || fail runtime_path
[[ "$runtime_real" == "$runtime" ]] || fail runtime_path
private_file "$profile"
credentials="$runtime/config/collector.env"
private_file "$credentials"

# Parse a small literal format without source/eval, interpolation or logging
# values. Separate whitelists keep owner/migration/Slack secrets out of runtime.
parse_file() {
    local file="$1" kind="$2" line key value seen='|'
    while IFS= read -r line || [[ -n "$line" ]]; do
        case "$line" in ''|\#*) continue ;; esac
        [[ "$line" == *=* && "$line" != *$'\r'* ]] || fail config_format
        key="${line%%=*}"
        value="${line#*=}"
        case "$seen" in *"|$key|"*) fail duplicate_key ;; esac
        seen="$seen$key|"
        case "$kind:$key" in
            profile:D0_PROFILE_REVIEWED|profile:D0_SYNTHETIC_BASE_URL|profile:BINARY_SHA256|profile:HOST_NETWORK_NAMESPACE_ID|profile:SLACKLOGGER_SLACK_TEAM_ID|profile:SLACKLOGGER_ARCHIVE_WORKSPACE_ID|profile:SLACKLOGGER_ARCHIVE_CHANNEL_ID|profile:INTERVAL_SECONDS|profile:OVERLAP_SECONDS|profile:MAX_CYCLES|profile:OLDEST|credentials:DATABASE_URL|credentials:CURSOR_SIGNING_KEY)
                printf -v "$key" '%s' "$value"
                ;;
            *) fail unknown_key ;;
        esac
    done < "$file"
}
parse_file "$profile" profile
parse_file "$credentials" credentials

[[ "${D0_PROFILE_REVIEWED-}" == yes ]] || fail review_required
# The fixed option below must exist in the frozen CLI. Unknown-option failure
# is safe; this launcher never omits it or falls back to the live Slack mode.
[[ "${D0_SYNTHETIC_BASE_URL-}" =~ ^http://127[.]0[.]0[.]1:([1-9][0-9]{0,4})/api/$ ]] || fail synthetic_endpoint
mock_port="${BASH_REMATCH[1]}"
(( mock_port <= 65535 )) || fail synthetic_endpoint
[[ "${BINARY_SHA256-}" =~ ^[a-f0-9]{64}$ ]] || fail binary_digest_required
[[ "${HOST_NETWORK_NAMESPACE_ID-}" =~ ^[0-9]+:[0-9]+$ ]] || fail namespace_review_required
[[ "${SLACKLOGGER_SLACK_TEAM_ID-}" == T_SYN_A &&
   "${SLACKLOGGER_ARCHIVE_WORKSPACE_ID-}" == 11111111-1111-4111-8111-111111111111 &&
   "${SLACKLOGGER_ARCHIVE_CHANNEL_ID-}" == 22222222-2222-4222-8222-222222222222 ]] || fail synthetic_mapping

interval="${INTERVAL_SECONDS-300}"
overlap="${OVERLAP_SECONDS-600}"
[[ "$interval" =~ ^[1-9][0-9]{0,3}$ ]] || fail interval_bounds
(( interval <= 3600 )) || fail interval_bounds
[[ "$overlap" =~ ^(0|[1-9][0-9]{0,3})$ ]] || fail overlap_bounds
(( overlap <= 3600 )) || fail overlap_bounds
if [[ "${MAX_CYCLES+x}" == x ]]; then
    [[ "$MAX_CYCLES" =~ ^[1-9][0-9]{0,5}$ ]] || fail cycle_bounds
    (( MAX_CYCLES <= 100000 )) || fail cycle_bounds
fi
if [[ "${OLDEST+x}" == x ]]; then
    [[ "$OLDEST" =~ ^(0|[1-9][0-9]*)[.][0-9]{6}$ ]] || fail oldest_format
fi

# Preserve the CLI's fixed D0 DB guard, using test DBs only. Identical names and
# ports refer to NEW clusters inside the mandatory private namespace, not host
# development/test services. Namespace verification below is required to run.
database_pattern='^postgres(ql)?://slacklogger_app:[^@/?#[:space:]]+@127[.]0[.]0[.]1:(55432/slacklogger_test|55433/slacklogger_tde_test)([?]sslmode=disable)?$'
[[ "${DATABASE_URL-}" =~ $database_pattern ]] || fail isolated_database_required
case "${BASH_REMATCH[2]}" in
    55432/slacklogger_test) database_port=55432 ;;
    55433/slacklogger_tde_test) database_port=55433 ;;
esac
(( database_port != mock_port )) || fail isolated_database_required
[[ "${CURSOR_SIGNING_KEY-}" =~ ^[a-fA-F0-9]{64}$ ]] || fail cursor_key_format

binary="$project_dir/target/debug/slacklogger"
[[ -f "$binary" && ! -L "$binary" && -x "$binary" ]] || fail binary_unavailable
binary_directory="$(CDPATH= cd -- "$project_dir/target/debug" 2>/dev/null && pwd -P)" || fail binary_unavailable
[[ "$binary_directory" == "$project_dir/target/debug" ]] || fail binary_unavailable
binary_metadata="$(metadata "$binary")" || fail binary_permissions
[[ "$binary_metadata" =~ ^([0-9]+):([0-7]{3,4})$ ]] || fail binary_permissions
[[ "${BASH_REMATCH[1]}" == "$EUID" ]] || fail binary_permissions
binary_mode="${BASH_REMATCH[2]}"
(( (8#$binary_mode & 0022) == 0 )) || fail binary_permissions
if command -v sha256sum >/dev/null 2>&1; then
    digest="$(sha256sum "$binary" 2>/dev/null)" || fail binary_digest
else
    digest="$(shasum -a 256 "$binary" 2>/dev/null)" || fail binary_digest
fi
[[ "${digest%% *}" == "$BINARY_SHA256" ]] || fail binary_digest

if [[ "$action" == --check ]]; then
    printf '%s\n' 'collector-launch: state=config_valid runtime=unverified'
    exit 0
fi

# --check is offline. Every actual launch must already be inside the reviewed
# private namespace; this script does not create/join namespaces or services.
[[ "$platform" == Linux ]] || fail linux_namespace_required
private_directory "$runtime/netns"
namespace_file="$runtime/netns/collector"
[[ -f "$namespace_file" && ! -L "$namespace_file" ]] || fail namespace_unavailable
self_namespace="$(stat -Lc '%d:%i' /proc/self/ns/net 2>/dev/null)" || fail namespace_unavailable
profile_namespace="$(stat -Lc '%d:%i' "$namespace_file" 2>/dev/null)" || fail namespace_unavailable
[[ "$self_namespace" == "$profile_namespace" &&
   "$self_namespace" != "$HOST_NETWORK_NAMESPACE_ID" ]] || fail namespace_not_isolated

args=(slack-collect --d0-synthetic-slack-base-url "$D0_SYNTHETIC_BASE_URL"
    --team-id "$SLACKLOGGER_SLACK_TEAM_ID"
    --archive-workspace-id "$SLACKLOGGER_ARCHIVE_WORKSPACE_ID"
    --archive-channel-id "$SLACKLOGGER_ARCHIVE_CHANNEL_ID"
    --interval-seconds "$interval" --overlap-seconds "$overlap")
[[ "${OLDEST+x}" != x ]] || args+=(--oldest "$OLDEST")
case "$action" in
    --run) [[ "${MAX_CYCLES+x}" != x ]] || args+=(--max-cycles "$MAX_CYCLES") ;;
    --once) args+=(--once) ;;
    --retry-blocked-once) args+=(--once --retry-blocked) ;;
esac
export DATABASE_URL CURSOR_SIGNING_KEY
export SLACKLOGGER_MODE=d0 HOME="$owner_root"
cd -- "$project_dir"
printf '%s\n' 'collector-launch: profile=d0_synthetic state=starting'
# No pipe/background shell: the binary owns PID, exit status and SIGINT/TERM.
exec "$binary" "${args[@]}"
