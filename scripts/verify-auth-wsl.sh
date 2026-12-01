#!/usr/bin/env bash
# Parent-operated synthetic fixture only. Run in a fresh user/net/mount namespace
# with a live host witness. Source/binaries must be pinned before this invocation.
set +x
set -Eeuo pipefail
umask 077
export LC_ALL=C

phase=admission
root=${1-}
source_root=${2-}
binary_root=${3-}
snapshot=${4-}
run=${SLACKLOGGER_D0_ISOLATION_RUN_ID-}
pg=/srv/slacklogger/lab/postgres17/bin
bao=/srv/slacklogger/lab/bin/bao
bao_pid=''
pg_pid=''
pg_ticks=''
secret_mounted=false
success=false
ticks() { local s; s=$(cat "/proc/$1/stat" 2>/dev/null) || return; s=${s##*) }; set -- $s; printf '%s' "${20}"; }
cleanup() {
    local status=$?
    trap - EXIT INT TERM
    set +e
    if [[ -n "$pg_pid" && "$(ticks "$pg_pid")" == "$pg_ticks" &&
          "$(readlink "/proc/$pg_pid/exe" 2>/dev/null)" == "$pg/postgres" ]]; then
        "$pg/pg_ctl" -D "$root/pgdata" -m fast -w -t 30 stop >/dev/null 2>&1
    fi
    if [[ -n "$bao_pid" ]]; then kill -TERM "$bao_pid" 2>/dev/null; wait "$bao_pid" 2>/dev/null; fi
    if $secret_mounted; then umount "$root/secrets" >/dev/null 2>&1; fi
    if [[ -n "$pg_pid" ]] && [[ "$(ticks "$pg_pid")" == "$pg_ticks" ]]; then
        printf 'fixture_cleanup=owned_postgres_still_present\n'
        status=78
    fi
    if $success && [[ "$status" == 0 ]]; then printf 'fixture_result=passed\n';
    else printf 'fixture_result=failed phase=%s\n' "$phase"; fi
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
[[ $(id -u) == 1000 && $(id -ru) == 1000 ]]
[[ "$run" =~ ^[a-zA-Z0-9-]{1,32}$ && "$snapshot" =~ ^[0-9a-f]{64}$ ]]
[[ "$root" == "/home/slackdev/slacklogger-auth-verification-$run" ]]
[[ $(realpath -e "$root") == "$root" && $(stat -c '%u:%a' "$root") == 1000:700 ]]
[[ "$source_root" == /home/slackdev/projects/slacklogger/verification-* && $(realpath -e "$source_root") == "$source_root" ]]
[[ "$binary_root" == "$root/bin" && -d "$binary_root" && ! -L "$binary_root" ]]
[[ ! -e "$root/pgdata" && ! -e "$root/secrets" && ! -e "$root/socket" ]]
[[ ${SLACKLOGGER_D0_ISOLATION_SNAPSHOT-} == "$snapshot" ]]
[[ ${SLACKLOGGER_D0_ISOLATION_PROOF_FILE-} == "$root/proof" ]]
[[ $(df -Pk /mnt/c | awk 'NR==2 {print $4}') -ge 11010048 ]]
for name in $(compgen -e); do [[ "$name" != PG* ]] || unset "$name"; done

# Keep capabilities through exec only to configure this newly unshared namespace.
# Its loopback and sysfs changes cannot alter the host network/mount namespace.
phase=namespace_setup
ip link set lo up
mount -t sysfs -o ro,nosuid,nodev,noexec sysfs /sys
[[ $(ls /sys/class/net) == lo && -z $(ip route show) ]]
[[ -z $(ip -6 route show | grep -v 'dev lo' || true) ]]
mkdir -m 700 "$root/socket" "$root/secrets" "$root/tmp"
mount -t tmpfs -o size=8m,mode=0700,nosuid,nodev,noexec tmpfs "$root/secrets"
secret_mounted=true
export HOME="$root" TMPDIR="$root/tmp" SLACKLOGGER_MODE=d0
export SLACKLOGGER_AUTH_TEST_ROOT="$root"
export SLACKLOGGER_AUTH_TEST_PG_TDE_VERSION=2.2
export SLACKLOGGER_AUTH_TEST_VECTOR_VERSION=0.8.6

phase=synthetic_bao
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj '/CN=synthetic-auth-fixture' \
    -addext 'subjectAltName=IP:127.0.0.1' -addext 'basicConstraints=critical,CA:TRUE' \
    -keyout "$root/secrets/tls.key" -out "$root/secrets/tls.crt" >/dev/null 2>&1
cat > "$root/secrets/bao.hcl" <<EOF
disable_mlock = true
ui = false
storage "inmem" {}
listener "tcp" {
  address = "127.0.0.1:18200"
  tls_cert_file = "$root/secrets/tls.crt"
  tls_key_file = "$root/secrets/tls.key"
}
api_addr = "https://127.0.0.1:18200"
cluster_addr = "https://127.0.0.1:18201"
log_level = "error"
EOF
"$bao" server -config="$root/secrets/bao.hcl" >/dev/null 2>&1 &
bao_pid=$!
curl_args=(--silent --show-error --noproxy '*' --connect-timeout 2 --max-time 10 --cacert "$root/secrets/tls.crt")
ready=false
for _ in {1..100}; do
    if curl "${curl_args[@]}" --fail 'https://127.0.0.1:18200/v1/sys/init' >/dev/null 2>&1; then ready=true; break; fi
    kill -0 "$bao_pid" 2>/dev/null || break
    sleep 0.1
done
$ready
curl "${curl_args[@]}" --fail -X PUT --data '{"secret_shares":1,"secret_threshold":1}' \
    https://127.0.0.1:18200/v1/sys/init > "$root/secrets/init.json" 2>/dev/null
jq -e '{key:.keys_base64[0]}' "$root/secrets/init.json" > "$root/secrets/unseal.json"
curl "${curl_args[@]}" --fail -X PUT --data-binary "@$root/secrets/unseal.json" \
    https://127.0.0.1:18200/v1/sys/unseal >/dev/null 2>&1
jq -er '"header = \"X-Vault-Token: " + .root_token + "\""' "$root/secrets/init.json" > "$root/secrets/root-curl.conf"
curl "${curl_args[@]}" --fail --config "$root/secrets/root-curl.conf" -X POST \
    --data '{"type":"kv","options":{"version":"2"}}' \
    https://127.0.0.1:18200/v1/sys/mounts/tde-fixture >/dev/null 2>&1
curl "${curl_args[@]}" --fail --config "$root/secrets/root-curl.conf" -X PUT \
    --data '{"policy":"path \"tde-fixture/data/*\" { capabilities = [\"create\",\"read\",\"update\"] } path \"tde-fixture/metadata/*\" { capabilities = [\"list\"] } path \"sys/mounts/tde-fixture\" { capabilities = [\"read\"] }"}' \
    https://127.0.0.1:18200/v1/sys/policies/acl/tde-fixture >/dev/null 2>&1
curl "${curl_args[@]}" --fail --config "$root/secrets/root-curl.conf" -X POST \
    --data '{"policies":["tde-fixture"],"no_default_policy":true,"ttl":"1h","explicit_max_ttl":"2h","renewable":false}' \
    https://127.0.0.1:18200/v1/auth/token/create > "$root/secrets/provider.json" 2>/dev/null
jq -er '.auth.client_token' "$root/secrets/provider.json" > "$root/secrets/provider.token"

phase=postgres_bootstrap
"$pg/initdb" -D "$root/pgdata" -U fixture_bootstrap --auth-local=trust --auth-host=reject --no-locale --encoding=UTF8 >/dev/null 2>&1
cat >> "$root/pgdata/postgresql.conf" <<EOF
listen_addresses = ''
port = 65432
unix_socket_directories = '$root/socket'
unix_socket_permissions = 0700
shared_preload_libraries = 'pg_tde'
shared_buffers = '32MB'
max_connections = 24
max_wal_size = '128MB'
min_wal_size = '32MB'
log_statement = 'none'
log_min_messages = 'fatal'
log_min_error_statement = 'panic'
log_error_verbosity = 'terse'
log_connections = off
log_disconnections = off
EOF
"$pg/pg_ctl" -D "$root/pgdata" -l /dev/null -w -t 30 start >/dev/null 2>&1
read -r pg_pid < "$root/pgdata/postmaster.pid"
pg_ticks=$(ticks "$pg_pid")
psql() {
    "$pg/psql" -X -w -qAt -v ON_ERROR_STOP=1 -v VERBOSITY=sqlstate \
        -h "$root/socket" -p 65432 -U fixture_bootstrap "$@" 2>&1 | awk '
        /^(ERROR|FATAL):[[:space:]]+[A-Z0-9]{5}$/ { print "fixture_sqlstate=" $NF }
    '
}
phase=tde_provider
psql -d postgres <<EOF
CREATE EXTENSION pg_tde;
-- OpenBao's root namespace uses the installed five-argument overload. Provider
-- validation also requires LIST on this synthetic mount's metadata, above.
SELECT pg_tde_add_global_key_provider_vault_v2('fixture', 'https://127.0.0.1:18200', 'tde-fixture', '$root/secrets/provider.token', '$root/secrets/tls.crt');
EOF
phase=tde_create_keys
psql -d postgres <<'SQL'
SELECT pg_tde_create_key_using_global_key_provider('fixture-wal', 'fixture');
SELECT pg_tde_create_key_using_global_key_provider('fixture-data', 'fixture');
SQL
phase=tde_assign_keys
psql -d postgres <<'SQL'
SELECT pg_tde_set_server_key_using_global_key_provider('fixture-wal', 'fixture');
SELECT pg_tde_set_default_key_using_global_key_provider('fixture-data', 'fixture');
SQL
phase=fixture_roles
psql -d postgres <<'SQL'
CREATE ROLE slacklogger_app NOLOGIN;
CREATE ROLE slacklogger_m2_owner LOGIN SUPERUSER;
CREATE ROLE slacklogger_m2_web_r1 LOGIN;
CREATE ROLE slacklogger_membership_owner LOGIN SUPERUSER;
CREATE ROLE slacklogger_membership_writer_r1 LOGIN;
CREATE ROLE slacklogger_membership_web_r1 LOGIN;
CREATE ROLE slacklogger_trial_owner LOGIN SUPERUSER;
CREATE ROLE slacklogger_trial_admin_r1 LOGIN;
CREATE ROLE slacklogger_trial_writer_r1 LOGIN;
CREATE ROLE slacklogger_trial_web_r1 LOGIN;
CREATE ROLE slacklogger_directory_owner LOGIN SUPERUSER;
CREATE ROLE slacklogger_directory_writer_r1 LOGIN;
CREATE ROLE slacklogger_directory_membership_r1 LOGIN;
CREATE ROLE slacklogger_directory_web_r1 LOGIN;
CREATE DATABASE slacklogger_auth_m2_r1 OWNER slacklogger_m2_owner TEMPLATE template0;
CREATE DATABASE slacklogger_membership_r1 OWNER slacklogger_membership_owner TEMPLATE template0;
CREATE DATABASE slacklogger_trial_r1 OWNER slacklogger_trial_owner TEMPLATE template0;
CREATE DATABASE slacklogger_directory_r1 OWNER slacklogger_directory_owner TEMPLATE template0;
SQL
cat >> "$root/pgdata/postgresql.conf" <<EOF
default_table_access_method = 'tde_heap'
pg_tde.enforce_encryption = on
pg_tde.wal_encrypt = on
EOF
phase=encrypted_postgres_restart
"$pg/pg_ctl" -D "$root/pgdata" -m fast -w -t 30 restart -l /dev/null >/dev/null 2>&1
read -r pg_pid < "$root/pgdata/postmaster.pid"
pg_ticks=$(ticks "$pg_pid")
phase=database_profiles
for db in slacklogger_auth_m2_r1 slacklogger_membership_r1 slacklogger_trial_r1 slacklogger_directory_r1; do
    psql -d "$db" <<'SQL'
CREATE EXTENSION pg_tde;
CREATE EXTENSION vector;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA public FROM PUBLIC;
SQL
done
jq -n --arg root "$root" '{socket_dir:($root+"/socket"),data_dir:($root+"/pgdata"),database:"slacklogger_auth_m2_r1",owner_user:"slacklogger_m2_owner",web_user:"slacklogger_m2_web_r1"}' > "$root/browser.json"
jq -n --arg root "$root" '{socket_dir:($root+"/socket"),data_dir:($root+"/pgdata"),database:"slacklogger_membership_r1",owner_user:"slacklogger_membership_owner",writer_user:"slacklogger_membership_writer_r1",web_user:"slacklogger_membership_web_r1"}' > "$root/membership.json"
jq -n --arg root "$root" '{socket_dir:($root+"/socket"),data_dir:($root+"/pgdata"),database:"slacklogger_trial_r1",owner_user:"slacklogger_trial_owner",admin_user:"slacklogger_trial_admin_r1",writer_user:"slacklogger_trial_writer_r1",web_user:"slacklogger_trial_web_r1"}' > "$root/trial.json"
jq -n --arg root "$root" '{socket_dir:($root+"/socket"),data_dir:($root+"/pgdata"),database:"slacklogger_directory_r1",owner_user:"slacklogger_directory_owner",directory_user:"slacklogger_directory_writer_r1",membership_user:"slacklogger_directory_membership_r1",web_user:"slacklogger_directory_web_r1"}' > "$root/directory.json"
export SLACKLOGGER_AUTH_M2_SYNTHETIC=1 SLACKLOGGER_AUTH_M2_FIXTURE="$root/browser.json"
export SLACKLOGGER_MEMBERSHIP_SYNTHETIC=1 SLACKLOGGER_MEMBERSHIP_FIXTURE="$root/membership.json"
export SLACKLOGGER_TRIAL_SYNTHETIC=1 SLACKLOGGER_TRIAL_FIXTURE="$root/trial.json"
export SLACKLOGGER_DIRECTORY_SYNTHETIC=1 SLACKLOGGER_DIRECTORY_FIXTURE="$root/directory.json"
cd "$source_root"
suite_failed=false
for suite in browser_postgres membership_postgres trial_postgres directory_postgres; do
    phase=$suite
    printf 'fixture_suite=%s\n' "$suite"
    # No raw panic/response/SQL/token output is retained. Only libtest aggregate
    # and source-location lines survive. The pipeline retains the harness status.
    if "$binary_root/$suite" --ignored --test-threads=1 2>&1 | awk '
        /^test result: / { print; next }
        /^fixture_migration_sqlstate=([A-Z0-9]{5}|unknown)$/ { print; next }
        /^fixture_http_failure route=[a-z_]+ expected=[0-9]+ actual=[0-9]+$/ { print; next }
        /^thread .* panicked at [a-zA-Z0-9_/.:-]+:$/ { sub(/^.* panicked at /,"failure_location="); print }
    '; then
        :
    else
        suite_failed=true
    fi
done
if $suite_failed; then phase=database_suites; exit 1; fi
success=true
