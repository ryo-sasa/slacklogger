#!/usr/bin/env bash
# Offline contract only: no actual collector, DB, HTTP, systemd or SSH calls.
set +x
set -euo pipefail
umask 0077

test_dir="$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
repo="$(CDPATH= cd -- "$test_dir/../.." && pwd -P)"
unit="$repo/deploy/linux/slacklogger-collector-d0-synthetic.service"
wrapper="$repo/scripts/dev-slack-collect.sh"
checks=0

fail() {
    printf 'collector-service-contract: FAIL code=%s\n' "$1" >&2
    exit 1
}
pass() { checks=$((checks + 1)); }
has_line() {
    grep -Fxq -- "$2" "$1" || fail static_line
    pass
}
absent_pattern() {
    if grep -Eq -- "$2" "$1"; then fail static_forbidden; fi
    pass
}

bash -n "$wrapper" "$test_dir/contract.sh" || fail shell_syntax
pass
has_line "$unit" 'Restart=on-failure'
has_line "$unit" 'RestartSec=60s'
has_line "$unit" 'RestartPreventExitStatus=78'
has_line "$unit" 'StartLimitIntervalSec=30min'
has_line "$unit" 'StartLimitBurst=3'
has_line "$unit" 'KillSignal=SIGTERM'
has_line "$unit" 'KillMode=control-group'
has_line "$unit" 'TimeoutStopSec=30s'
has_line "$unit" 'StandardOutput=journal'
has_line "$unit" 'StandardError=journal'
has_line "$unit" 'IPAddressDeny=any'
has_line "$unit" 'IPAddressAllow=localhost'
has_line "$unit" 'ProtectSystem=strict'
has_line "$unit" 'ProtectHome=read-only'
has_line "$unit" 'MemorySwapMax=0'
has_line "$unit" 'UMask=0077'
has_line "$unit" 'NetworkNamespacePath=/home/slackdev/slacklogger-runtime-collector-d0-synthetic-@SNAPSHOT@/netns/collector'
has_line "$unit" 'WorkingDirectory=/home/slackdev/projects/slacklogger-isolated-collector-d0-synthetic-@SNAPSHOT@'
has_line "$unit" 'ExecStart=/usr/bin/bash /home/slackdev/projects/slacklogger-isolated-collector-d0-synthetic-@SNAPSHOT@/scripts/dev-slack-collect.sh --profile /home/slackdev/slacklogger-runtime-collector-d0-synthetic-@SNAPSHOT@/config/collector.conf --run'
absent_pattern "$unit" '^\[Install\]|^(Requires|Wants|ExecStartPre|SuccessExitStatus|Environment|EnvironmentFile)='
absent_pattern "$unit" '^ExecStart=.*(TOKEN|DATABASE_URL|CURSOR_SIGNING_KEY|--retry-blocked|serve)'
has_line "$wrapper" 'interval="${INTERVAL_SECONDS-300}"'
has_line "$wrapper" 'overlap="${OVERLAP_SECONDS-600}"'
has_line "$wrapper" 'args=(slack-collect --d0-synthetic-slack-base-url "$D0_SYNTHETIC_BASE_URL"'
has_line "$wrapper" '    --retry-blocked-once) args+=(--once --retry-blocked) ;;'
has_line "$wrapper" 'exec "$binary" "${args[@]}"'
absent_pattern "$wrapper" '^[[:space:]]*(source[[:space:]]|\.[[:space:]]|eval[[:space:]])'
absent_pattern "$wrapper" 'curl|wget|systemctl|journalctl|ssh |cargo run|load_slack_token|(^|[[:space:]])cat[[:space:]]'

temp_parent="${SLACKLOGGER_COLLECTOR_CONTRACT_TMPDIR:-${TMPDIR:-/tmp}}"
# Prefer OpenCode's pre-created temporary directory when present, without
# hard-coding one developer's macOS account path into the contract test.
if [[ -z "${SLACKLOGGER_COLLECTOR_CONTRACT_TMPDIR-}" && -n "${TMPDIR-}" && -d "${TMPDIR%/}/opencode" ]]; then
    temp_parent="${TMPDIR%/}/opencode"
fi
[[ -d "$temp_parent" ]] || fail temporary_parent
temp_parent="$(CDPATH= cd -- "$temp_parent" && pwd -P)" || fail temporary_parent
temp_root="$(mktemp -d "$temp_parent/slacklogger-collector-service-contract.XXXXXX")" || fail temporary_directory
cleanup() {
    # Only this invocation's newly created test directory is owned here.
    case "$temp_root" in "$temp_parent"/slacklogger-collector-service-contract.*) rm -rf -- "$temp_root" ;; esac
}
trap cleanup EXIT

owner="$temp_root/owner"
snapshot=contract-v1
source="$owner/projects/slacklogger-isolated-collector-d0-synthetic-$snapshot"
runtime="$owner/slacklogger-runtime-collector-d0-synthetic-$snapshot"
mkdir -p "$source/scripts" "$source/target/debug" "$runtime/config" "$runtime/netns"
chmod 700 "$runtime" "$runtime/config" "$runtime/netns"
cp "$wrapper" "$source/scripts/dev-slack-collect.sh"
launcher="$source/scripts/dev-slack-collect.sh"
binary="$source/target/debug/slacklogger"
profile="$runtime/config/collector.conf"
credentials="$runtime/config/collector.env"
output="$temp_root/output"
marker="$source/target/debug/unexpected-execution"
printf '%s\n' '#!/usr/bin/env bash' \
    'printf unexpected-execution > "$(dirname -- "${BASH_SOURCE[0]}")/unexpected-execution"' \
    'exit 91' > "$binary"
chmod 700 "$binary"
if command -v sha256sum >/dev/null 2>&1; then
    digest="$(sha256sum "$binary")"
else
    digest="$(shasum -a 256 "$binary")"
fi
digest="${digest%% *}"
password_marker=D0_CONTRACT_PASSWORD_MARKER
cursor_marker=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef

good_files() {
    printf '%s\n' 'D0_PROFILE_REVIEWED=yes' \
        'D0_SYNTHETIC_BASE_URL=http://127.0.0.1:28080/api/' \
        "BINARY_SHA256=$digest" 'HOST_NETWORK_NAMESPACE_ID=1:1' \
        'SLACKLOGGER_SLACK_TEAM_ID=T_SYN_A' \
        'SLACKLOGGER_ARCHIVE_WORKSPACE_ID=11111111-1111-4111-8111-111111111111' \
        'SLACKLOGGER_ARCHIVE_CHANNEL_ID=22222222-2222-4222-8222-222222222222' \
        'INTERVAL_SECONDS=300' 'OVERLAP_SECONDS=600' 'MAX_CYCLES=2' > "$profile"
    printf '%s\n' \
        "DATABASE_URL=postgresql://slacklogger_app:$password_marker@127.0.0.1:55433/slacklogger_tde_test" \
        "CURSOR_SIGNING_KEY=$cursor_marker" > "$credentials"
    chmod 600 "$profile" "$credentials"
}
replace_value() {
    local file="$1" key="$2" value="$3" line
    : > "$temp_root/edited"
    while IFS= read -r line; do
        case "$line" in "$key="*) continue ;; esac
        printf '%s\n' "$line" >> "$temp_root/edited"
    done < "$file"
    printf '%s=%s\n' "$key" "$value" >> "$temp_root/edited"
    # Preserve the existing file owner/mode; no atomic-install behavior claimed.
    cp "$temp_root/edited" "$file"
}
safe_output() {
    if grep -Fq -- "$password_marker" "$output" || grep -Fq -- "$cursor_marker" "$output" ||
       grep -Eq 'postgres(ql)?://' "$output"; then fail secret_output; fi
    [[ ! -e "$marker" ]] || fail binary_executed
}
expect_ok() {
    if ! /bin/bash "$launcher" --profile "$profile" --check > "$output" 2>&1; then
        grep -E '^collector-launch: state=rejected code=[a-z_]+$' "$output" >&2 || true
        fail valid_config
    fi
    grep -Fxq 'collector-launch: state=config_valid runtime=unverified' "$output" || fail misleading_success
    safe_output
    pass
}
expect_failure() {
    local expected="$1" code=0
    shift
    /bin/bash "$launcher" "$@" > "$output" 2>&1 || code=$?
    [[ "$code" == 78 ]] || fail rejection_exit
    grep -Fxq "collector-launch: state=rejected code=$expected" "$output" || fail rejection_code
    safe_output
    pass
}
expect_bad_check() { expect_failure "$1" --profile "$profile" --check; }

good_files
expect_ok
expect_failure usage
expect_failure usage --profile "$profile" --check --once
expect_failure usage --profile "$profile" --token should-not-be-accepted
expect_failure profile_path --profile /srv/slacklogger/dev/config/development.env --run
expect_failure profile_snapshot_mismatch --profile "$owner/slacklogger-runtime-collector-d0-synthetic-other/config/collector.conf" --check
code=0
/bin/bash "$wrapper" --profile "$profile" --check > "$output" 2>&1 || code=$?
[[ "$code" == 78 ]] && grep -Fxq 'collector-launch: state=rejected code=source_not_isolated' "$output" || fail ordinary_checkout
safe_output
pass

# Inherited ordinary-development and Slack settings must not reach the child.
if ! DATABASE_URL=ordinary-db CURSOR_SIGNING_KEY=ordinary-key \
    SLACKLOGGER_SLACK_TOKEN= SLACKLOGGER_SLACK_TOKEN_FILE=/not-a-token \
    SLACKLOGGER_DEVELOPMENT_ENV=/srv/slacklogger/dev/config/development.env \
    HTTP_PROXY=http://invalid.invalid RUST_LOG=trace \
    /bin/bash "$launcher" --profile "$profile" --check > "$output" 2>&1; then fail environment_isolation; fi
safe_output
pass
expect_failure inherited_environment --clean-environment --profile "$profile" --check

for value in 0 3601 0001 1e3 ''; do
    good_files
    replace_value "$profile" INTERVAL_SECONDS "$value"
    expect_bad_check interval_bounds
done
for value in -1 3601 00 ''; do
    good_files
    replace_value "$profile" OVERLAP_SECONDS "$value"
    expect_bad_check overlap_bounds
done
for value in 0 100001 0001 ''; do
    good_files
    replace_value "$profile" MAX_CYCLES "$value"
    expect_bad_check cycle_bounds
done
for value in 'https://slack.com/api/' 'http://localhost:28080/api/' \
    'http://127.0.0.1:0/api/' 'http://127.0.0.1:028080/api/' \
    'http://127.0.0.1:65536/api/' 'http://127.0.0.1:28080/api' \
    'http://127.0.0.1:28080/api/?token=x' 'http://127.0.0.1:28080/api/#x' \
    'http://user@127.0.0.1:28080/api/' 'http://[::1]:28080/api/'; do
    good_files
    replace_value "$profile" D0_SYNTHETIC_BASE_URL "$value"
    expect_bad_check synthetic_endpoint
done

good_files
replace_value "$profile" INTERVAL_SECONDS 3600
replace_value "$profile" OVERLAP_SECONDS 0
replace_value "$profile" MAX_CYCLES 100000
expect_ok
good_files
grep -Ev '^(INTERVAL_SECONDS|OVERLAP_SECONDS)=' "$profile" > "$temp_root/edited"
cp "$temp_root/edited" "$profile"
expect_ok
good_files
printf '%s\n' 'INTERVAL_SECONDS=10' >> "$profile"
expect_bad_check duplicate_key
for key in SLACKLOGGER_SLACK_TOKEN SLACKLOGGER_SLACK_TOKEN_FILE MIGRATION_DATABASE_URL TEST_DATABASE_URL D0_SYNTHETIC_URL_FLAG; do
    good_files
    printf '%s=\n' "$key" >> "$credentials"
    expect_bad_check unknown_key
done
good_files
replace_value "$profile" D0_PROFILE_REVIEWED "\$(touch $temp_root/injection-marker)"
expect_bad_check review_required
[[ ! -e "$temp_root/injection-marker" ]] || fail shell_injection
pass
good_files
replace_value "$profile" SLACKLOGGER_SLACK_TEAM_ID T_OTHER
expect_bad_check synthetic_mapping
good_files
replace_value "$profile" SLACKLOGGER_ARCHIVE_CHANNEL_ID 33333333-3333-4333-8333-333333333333
expect_bad_check synthetic_mapping
good_files
replace_value "$profile" OLDEST 01.000000
expect_bad_check oldest_format
good_files
replace_value "$credentials" DATABASE_URL "postgresql://slacklogger_app:$password_marker@127.0.0.1:55432/slacklogger_dev"
expect_bad_check isolated_database_required
good_files
replace_value "$credentials" DATABASE_URL "postgresql://slacklogger_app:$password_marker@host.invalid:55433/slacklogger_tde_test"
expect_bad_check isolated_database_required
good_files
replace_value "$credentials" DATABASE_URL "postgresql://slacklogger_app:$password_marker@127.0.0.1:28080/slacklogger_tde_test"
expect_bad_check isolated_database_required
good_files
replace_value "$credentials" DATABASE_URL "postgresql://slacklogger_owner:$password_marker@127.0.0.1:55433/slacklogger_tde_test"
expect_bad_check isolated_database_required
good_files
replace_value "$credentials" DATABASE_URL "postgresql://slacklogger_app:$password_marker@127.0.0.1:55432/slacklogger_tde_test"
expect_bad_check isolated_database_required
good_files
replace_value "$profile" D0_SYNTHETIC_BASE_URL http://127.0.0.1:55433/api/
expect_bad_check isolated_database_required
good_files
replace_value "$credentials" DATABASE_URL "postgresql://slacklogger_app:$password_marker@127.0.0.1:55432/slacklogger_test?sslmode=disable"
expect_ok
good_files
replace_value "$credentials" CURSOR_SIGNING_KEY invalid
expect_bad_check cursor_key_format
good_files
replace_value "$profile" BINARY_SHA256 invalid
expect_bad_check binary_digest_required
good_files
replace_value "$profile" BINARY_SHA256 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
expect_bad_check binary_digest
good_files
replace_value "$profile" HOST_NETWORK_NAMESPACE_ID unreviewed
expect_bad_check namespace_review_required
good_files
chmod 644 "$credentials"
expect_bad_check config_permissions
good_files
mv "$credentials" "$temp_root/symlink-target"
ln -s "$temp_root/symlink-target" "$credentials"
expect_bad_check config_permissions
rm -- "$credentials"
good_files
chmod 755 "$runtime"
expect_bad_check runtime_permissions
chmod 700 "$runtime"
chmod 720 "$binary"
expect_bad_check binary_permissions
chmod 700 "$binary"
mv "$binary" "$temp_root/binary-target"
ln -s "$temp_root/binary-target" "$binary"
expect_bad_check binary_unavailable
rm -- "$binary"
mv "$temp_root/binary-target" "$binary"
mv "$source/target" "$temp_root/target-real"
ln -s "$temp_root/target-real" "$source/target"
expect_bad_check binary_unavailable
rm -- "$source/target"
mv "$temp_root/target-real" "$source/target"

# Mac must reject actual launch. Linux with an ordinary file (not a matching
# nsfs namespace) must reject too; neither path executes the fake binary.
good_files
touch "$runtime/netns/collector"
case "$(uname -s)" in
    Darwin) expect_failure linux_namespace_required --profile "$profile" --run ;;
    Linux) expect_failure namespace_not_isolated --profile "$profile" --run ;;
    *) fail unsupported_test_platform ;;
esac

printf 'collector-service-contract: PASS checks=%s runtime=not_run\n' "$checks"
