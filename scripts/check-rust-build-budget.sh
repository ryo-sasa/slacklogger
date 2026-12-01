#!/usr/bin/env bash
# Read-only admission check. Never create, delete, build or launch anything.
set +x
set -euo pipefail
export LC_ALL=C

fail() {
    printf 'rust-build-budget: state=rejected code=%s\n' "$1" >&2
    exit 78
}

pool=''
slot=''
cache_key=''
max_cache_mib=8192
reserve_mib=512
min_host_free_mib=10240
seen='|'
while (( $# > 0 )); do
    [[ $# -ge 2 ]] || fail usage
    option="$1"
    value="$2"
    case "$seen" in *"|$option|"*) fail duplicate_option ;; esac
    seen="$seen$option|"
    case "$option" in
        --pool) pool="$value" ;;
        --slot) slot="$value" ;;
        --cache-key) cache_key="$value" ;;
        --max-cache-mib) max_cache_mib="$value" ;;
        --reserve-mib) reserve_mib="$value" ;;
        --min-host-free-mib) min_host_free_mib="$value" ;;
        *) fail usage ;;
    esac
    shift 2
done

[[ "$pool" == /* && "$pool" != / && "$pool" != */ &&
   "$pool" != *$'\n'* && "$pool" != *$'\r'* ]] || fail pool_path
case "$slot" in cache-a|cache-b) ;; *) fail cache_slot ;; esac
[[ "$cache_key" =~ ^[a-f0-9]{64}$ ]] || fail cache_key
for number in "$max_cache_mib" "$reserve_mib" "$min_host_free_mib"; do
    [[ "$number" =~ ^[1-9][0-9]{0,6}$ ]] || fail budget_number
    (( number <= 1048576 )) || fail budget_number
done
(( min_host_free_mib >= 10240 && reserve_mib < max_cache_mib )) || fail budget_bounds

platform="$(uname -s 2>/dev/null)" || fail platform
case "$platform" in Linux|Darwin) ;; *) fail platform ;; esac
metadata() {
    case "$platform" in
        Linux) stat -c '%u:%a:%h:%s' -- "$1" 2>/dev/null ;;
        Darwin) stat -f '%u:%Lp:%l:%z' "$1" 2>/dev/null ;;
    esac
}
private_directory() {
    local identity uid mode links bytes
    [[ -d "$1" && ! -L "$1" ]] || fail directory_unavailable
    identity="$(metadata "$1")" || fail metadata_unavailable
    IFS=: read -r uid mode links bytes <<< "$identity"
    [[ "$uid:$mode" == "$EUID:700" ]] || fail directory_permissions
}
literal_file() {
    local identity uid mode links bytes literal expected_bytes
    [[ -f "$1" && ! -L "$1" && -r "$1" ]] || fail identity_file
    identity="$(metadata "$1")" || fail metadata_unavailable
    IFS=: read -r uid mode links bytes <<< "$identity"
    [[ "$uid:$mode:$links" == "$EUID:600:1" ]] || fail identity_permissions
    if [[ "$2" == digest_sha256 ]]; then
        expected_bytes=65
    else
        expected_bytes=$(( ${#2} + 1 ))
    fi
    [[ "$bytes" == "$expected_bytes" ]] || fail identity_format
    { IFS= read -r literal < "$1"; } 2>/dev/null || fail identity_format
    if [[ "$2" == digest_sha256 ]]; then
        [[ "$literal" =~ ^[a-f0-9]{64}$ ]] || fail identity_format
    else
        [[ "$literal" == "$2" ]] || fail identity_mismatch
    fi
}

private_directory "$pool"
pool_real="$(CDPATH= cd -- "$pool" 2>/dev/null && pwd -P)" || fail pool_path
[[ "$pool_real" == "$pool" ]] || fail noncanonical_pool
# The identity and key stay OUTSIDE target, including during later cleanup.
literal_file "$pool/.slacklogger-rust-cache-v1" slacklogger-rust-cache-v1
shopt -s nullglob dotglob
for entry in "$pool"/*; do
    case "${entry##*/}" in
        .slacklogger-rust-cache-v1) ;;
        cache-a|cache-b)
            private_directory "$entry"
            private_directory "$entry/target"
            literal_file "$entry/.cache-key" digest_sha256
            for member in "$entry"/*; do
                case "${member##*/}" in
                    .cache-key|target) ;;
                    *) fail foreign_slot_entry ;;
                esac
            done
            ;;
        *) fail unregistered_cache ;;
    esac
done
selected="$pool/$slot"
private_directory "$selected"
private_directory "$selected/target"
literal_file "$selected/.cache-key" "$cache_key"

# Neither find nor du follows symlinks. Reject them and special files rather
# than counting an unrelated tree through a link. These commands read metadata.
special="$(find "$pool" ! -type f ! -type d -print -quit 2>/dev/null)" || fail inventory_unavailable
[[ -z "$special" ]] || fail nonregular_cache_entry
usage="$(du -sk "$pool" 2>/dev/null)" || fail inventory_unavailable
IFS=$'\t ' read -r cache_kib ignored <<< "$usage"
[[ "$cache_kib" =~ ^(0|[1-9][0-9]{0,12})$ ]] || fail usage_format
(( cache_kib + reserve_mib * 1024 <= max_cache_mib * 1024 )) || fail cache_budget

# In WSL check the hosting Windows C drive, not ext4's virtual free space.
host_path=/
[[ ! -d /mnt/c ]] || host_path=/mnt/c
space="$(df -Pk "$host_path" 2>/dev/null)" || fail host_space_unavailable
host_free_kib="$(printf '%s\n' "$space" | awk 'NR == 2 { print $4 }' 2>/dev/null)" || fail host_space_unavailable
[[ "$host_free_kib" =~ ^(0|[1-9][0-9]{0,12})$ ]] || fail host_space_format
(( host_free_kib >= (min_host_free_mib + reserve_mib) * 1024 )) || fail host_space_budget

printf 'rust-build-budget: state=allowed cache_kib=%s host_free_kib=%s\n' "$cache_kib" "$host_free_kib"
