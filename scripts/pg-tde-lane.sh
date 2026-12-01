#!/usr/bin/env bash
# 06PC の WSL で、合成データの試験に使う PostgreSQL 17（pg_tde）と OpenBao の
# 専用環境を 1 つ作り、指定の命令を動かして片付ける。使い方は --help。
set +x
set -Eeuo pipefail
umask 077

usage() {
    cat <<'EOF'
使い方:
  scripts/pg-tde-lane.sh --lane 55435|55433|65432 --source DIR --binaries DIR \
      --run-dir DIR [--timeout 秒] -- 命令 [引数...]

--lane      用意する接続先。1 回の実行で 1 つ。毎回新しいクラスタを作る。
              55435  TCP の slacklogger_tde_test。public_native_ledger →
                     public_collector_postgres、ingestion_ledger、slack_budget
                     用。ingestion_ledger は空の DB が要るので単独の回にする。
              55433  TCP の slacklogger_tde_test。tests/support/db_guard.rs を
                     使う試験、collector_executable_http、collector_runtime、
                     offline_pgstore 用。
              65432  Unix socket と JSON。browser_postgres、membership_postgres、
                     trial_postgres、directory_postgres 用。
--source    ビルドに使ったソースのディレクトリ。source.manifest（sha256sum の形）
            を置く。実行ファイルはビルド時の場所のソースを読むので、同じ場所を
            指定する。命令はこのディレクトリで動く。
--binaries  SHA256SUMS を置いたディレクトリ。SHA256SUMS の相対名のファイルは
            ここから専用環境へ写して $LANE_BIN_DIR に置く。絶対 path の行は、
            その場所のまま実行の前後に照合する。ビルドした時の target の
            実行ファイルを起動する試験は、その実行ファイルを絶対 path で書く。
            ビルドの直後に、ビルドの lock を持ったまま写して SHA256SUMS を作る。
--run-dir   この回の記録の場所。まだ無い path で、80 文字以内。終わると
            クラスタ、秘密、写した実行ファイルを消し、lane-result.txt と
            postgres.log を残す。65432 では
            /home/slackdev/slacklogger-auth-verification-<名前> にする。名前は
            英数字と - で 32 文字以内。試験がこの場所と実行 ID の一致を調べる。
--timeout   命令の制限時間。既定 1800 秒。

命令の環境変数:
  共通   SLACKLOGGER_MODE=d0、分離の証明（SLACKLOGGER_D0_ISOLATION_*）、
         SLACKLOGGER_AUTH_TEST_*、LANE、LANE_BIN_DIR、LANE_SOURCE_DIR、
         LANE_SOCKET_DIR、LANE_PG_PORT、LANE_PSQL（管理者の psql。
         例: "$LANE_PSQL" -d slacklogger_tde_test -c '...'）
  55435  TEST_DATABASE_URL、TEST_APP_DATABASE_URL、
         SLACKLOGGER_BUDGET_TEST_WORKER_URL
  55433  TEST_DATABASE_URL、TEST_APP_DATABASE_URL。URL に ?sslmode=disable は
         付けない。offline_pgstore は付いた URL を拒否する。
  65432  SLACKLOGGER_{AUTH_M2,MEMBERSHIP,TRIAL,DIRECTORY,ROLLOUT}_{SYNTHETIC,FIXTURE}
  試験ごとの SLACKLOGGER_D0_ISOLATED_* は命令の側で付ける。
  命令の環境変数はこれと PATH、LC_ALL、TZ、HOME、TMPDIR だけになる。
  PATH は PostgreSQL の bin とシステムの場所で、cargo は入らない。
  cargo test は package のディレクトリで試験を動かすので、相対 path を読む
  試験は命令の中で cd してから起動する。

lane で動かさない試験:
  collector_executable_http の executable_isolation_admission_only は
  「未実行」と理由を付けて記録する。55433、18200、18201、8080 が空いている
  ことを求めるので、PostgreSQL と OpenBao が動いている lane では必ず失敗し、
  lane の外には分離の証明が無い。同じ実行ファイルの DB の試験は、分離の確認
  （require_private_linux_network）を最初に行う。--ignored でまとめて動かす
  ときは --skip executable_isolation_admission_only を付ける。

例（命令を jobs.sh にまとめる）:
  scripts/pg-tde-lane.sh --lane 55435 --source ~/projects/slacklogger/verification-x \
      --binaries ~/x-evidence/bin --run-dir ~/x-evidence/lane-55435-1 \
      -- bash ~/x-evidence/jobs-55435.sh

ロールと DB:
  55435  slacklogger_owner（SUPERUSER）、slacklogger_app（NOINHERIT）、
         slacklogger_budget_test。DB slacklogger_tde_test
  55433  slacklogger_owner（SUPERUSER でない）、slacklogger_app（NOINHERIT）。
         DB slacklogger_tde_test。TCP で接続できるのは、この 2 つと
         slacklogger_attachment_importer、slacklogger_trial_web。後の 2 つの
         作成と CONNECT の付与は命令の側で行う（"$LANE_PSQL" を使う）
  65432  verify-public-wsl.sh と同じ 5 つの DB とロール

実行の条件:
  - このスクリプトは slacklogger-auth-build.lock を自分で取る。取れないときは
    何も作らずに終了 75。呼ぶ側は lock を持ったまま呼ばない。
  - 収集の本番の unit が動いている機械では動かない。
  - 利用者の UID は 1000。Windows の C の空きが 10880 MiB 以上要る。

終了コード: 命令の終了コード。片付けを確認できないときは 78、
lock が取れないときは 75、起動前の確認で断るときは 64。
EOF
}

refuse() {
    printf 'lane_refused=%s\n' "$1" >&2
    exit "${2:-64}"
}

# ---------------------------------------------------------------- inner

# Runs inside the new user, network and mount namespaces.
inner() {
    lane=$1 source_dir=$2 root=$3 run_id=$4 snapshot=$5 selftest=$6 pg=$7 bao=$8
    command_timeout=$9
    shift 9
    [[ $1 == -- ]]
    shift

    phase=namespace_setup
    pg_started=false bao_pid='' secret_mounted=false command_pid=''
    trap 'inner_cleanup' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM HUP
    trap 'printf "lane_error phase=%s line=%s\n" "$phase" "$LINENO"' ERR

    mount --make-rprivate /
    ip link set lo up
    mount -t sysfs -o ro,nosuid,nodev,noexec sysfs /sys
    [[ $(ls /sys/class/net) == lo && -z $(ip route show) ]]
    [[ -z $(ip -6 route show | grep -v 'dev lo' || true) ]]
    mkdir -m 700 "$root/socket" "$root/secrets" "$root/tmp"
    mount -t tmpfs -o size=8m,mode=0700,nosuid,nodev,noexec tmpfs "$root/secrets"
    secret_mounted=true
    export HOME="$root" TMPDIR="$root/tmp"

    # OpenBao and pg_tde setup follow scripts/verify-public-wsl.sh.
    phase=synthetic_bao
    openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj '/CN=synthetic-lane' \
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
    setsid "$bao" server -config="$root/secrets/bao.hcl" >/dev/null 2>&1 9>&- &
    bao_pid=$!
    local -a curl_args=(--silent --show-error --noproxy '*' --connect-timeout 2 --max-time 10
        --cacert "$root/secrets/tls.crt")
    local ready=false
    for _ in {1..100}; do
        if curl "${curl_args[@]}" --fail 'https://127.0.0.1:18200/v1/sys/init' >/dev/null 2>&1; then
            ready=true
            break
        fi
        kill -0 "$bao_pid" 2>/dev/null || break
        sleep 0.1
    done
    $ready
    curl "${curl_args[@]}" --fail -X PUT --data '{"secret_shares":1,"secret_threshold":1}' \
        https://127.0.0.1:18200/v1/sys/init > "$root/secrets/init.json" 2>/dev/null
    jq -e '{key:.keys_base64[0]}' "$root/secrets/init.json" > "$root/secrets/unseal.json"
    curl "${curl_args[@]}" --fail -X PUT --data-binary "@$root/secrets/unseal.json" \
        https://127.0.0.1:18200/v1/sys/unseal >/dev/null 2>&1
    jq -er '"header = \"X-Vault-Token: " + .root_token + "\""' "$root/secrets/init.json" \
        > "$root/secrets/root-curl.conf"
    curl "${curl_args[@]}" --fail --config "$root/secrets/root-curl.conf" -X POST \
        --data '{"type":"kv","options":{"version":"2"}}' \
        https://127.0.0.1:18200/v1/sys/mounts/tde-fixture >/dev/null 2>&1
    curl "${curl_args[@]}" --fail --config "$root/secrets/root-curl.conf" -X PUT \
        --data '{"policy":"path \"tde-fixture/data/*\" { capabilities = [\"create\",\"read\",\"update\"] } path \"tde-fixture/metadata/*\" { capabilities = [\"list\"] } path \"sys/mounts/tde-fixture\" { capabilities = [\"read\"] }"}' \
        https://127.0.0.1:18200/v1/sys/policies/acl/tde-fixture >/dev/null 2>&1
    curl "${curl_args[@]}" --fail --config "$root/secrets/root-curl.conf" -X POST \
        --data '{"policies":["tde-fixture"],"no_default_policy":true,"ttl":"3h","explicit_max_ttl":"4h","renewable":false}' \
        https://127.0.0.1:18200/v1/auth/token/create > "$root/secrets/provider.json" 2>/dev/null
    jq -er '.auth.client_token' "$root/secrets/provider.json" > "$root/secrets/provider.token"

    phase=postgres_bootstrap
    "$pg/initdb" -D "$root/pgdata" -U fixture_bootstrap --auth-local=trust --auth-host=reject \
        --no-locale --encoding=UTF8 >/dev/null 2>&1
    cat >> "$root/pgdata/postgresql.conf" <<EOF
listen_addresses = ''
port = $lane
unix_socket_directories = '$root/socket'
unix_socket_permissions = 0700
shared_buffers = '32MB'
max_connections = 50
max_wal_size = '128MB'
min_wal_size = '32MB'
log_statement = 'none'
log_min_messages = 'warning'
log_min_error_statement = 'panic'
log_error_verbosity = 'terse'
log_connections = off
log_disconnections = off
EOF
    if [[ $selftest == 0 ]]; then
        printf "shared_preload_libraries = 'pg_tde'\n" >> "$root/pgdata/postgresql.conf"
    fi
    start_postgres
    psql_admin() {
        "$pg/psql" -X -w -qAt -v ON_ERROR_STOP=1 -h "$root/socket" -p "$lane" \
            -U fixture_bootstrap "$@"
    }
    if [[ $selftest == 0 ]]; then
        phase=tde_keys
        psql_admin -d postgres >/dev/null <<EOF
CREATE EXTENSION pg_tde;
SELECT pg_tde_add_global_key_provider_vault_v2('fixture', 'https://127.0.0.1:18200', 'tde-fixture', '$root/secrets/provider.token', '$root/secrets/tls.crt');
SELECT pg_tde_create_key_using_global_key_provider('fixture-wal', 'fixture');
SELECT pg_tde_create_key_using_global_key_provider('fixture-data', 'fixture');
SELECT pg_tde_set_server_key_using_global_key_provider('fixture-wal', 'fixture');
SELECT pg_tde_set_default_key_using_global_key_provider('fixture-data', 'fixture');
EOF
    fi

    phase=roles
    local limited='NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE NOREPLICATION'
    local -a databases
    case $lane in
        55435)
            databases=(slacklogger_tde_test)
            psql_admin -d postgres >/dev/null <<EOF
CREATE ROLE slacklogger_owner LOGIN SUPERUSER;
CREATE ROLE slacklogger_app LOGIN NOINHERIT $limited;
CREATE ROLE slacklogger_budget_test LOGIN $limited;
CREATE DATABASE slacklogger_tde_test OWNER slacklogger_owner TEMPLATE template0;
EOF
            ;;
        55433)
            databases=(slacklogger_tde_test)
            psql_admin -d postgres >/dev/null <<EOF
CREATE ROLE slacklogger_owner LOGIN $limited;
CREATE ROLE slacklogger_app LOGIN NOINHERIT $limited;
CREATE DATABASE slacklogger_tde_test OWNER slacklogger_owner TEMPLATE template0;
REVOKE ALL ON DATABASE slacklogger_tde_test FROM PUBLIC;
GRANT CONNECT ON DATABASE slacklogger_tde_test TO slacklogger_app;
EOF
            ;;
        65432)
            databases=(slacklogger_auth_m2_r1 slacklogger_membership_r1 slacklogger_trial_r1
                slacklogger_directory_r1 slacklogger_rollout_r1)
            psql_admin -d postgres >/dev/null <<EOF
CREATE ROLE slacklogger_app NOLOGIN $limited;
CREATE ROLE slacklogger_m2_owner LOGIN SUPERUSER;
CREATE ROLE slacklogger_m2_web_r1 LOGIN NOSUPERUSER NOBYPASSRLS;
CREATE ROLE slacklogger_membership_owner LOGIN SUPERUSER;
CREATE ROLE slacklogger_membership_writer_r1 LOGIN NOSUPERUSER NOBYPASSRLS;
CREATE ROLE slacklogger_membership_web_r1 LOGIN NOSUPERUSER NOBYPASSRLS;
CREATE ROLE slacklogger_trial_owner LOGIN SUPERUSER;
CREATE ROLE slacklogger_trial_admin_r1 LOGIN NOSUPERUSER NOBYPASSRLS;
CREATE ROLE slacklogger_trial_writer_r1 LOGIN NOSUPERUSER NOBYPASSRLS;
CREATE ROLE slacklogger_trial_web_r1 LOGIN NOSUPERUSER NOBYPASSRLS;
CREATE ROLE slacklogger_directory_owner LOGIN SUPERUSER;
CREATE ROLE slacklogger_directory_writer_r1 LOGIN NOSUPERUSER NOBYPASSRLS;
CREATE ROLE slacklogger_directory_membership_r1 LOGIN NOSUPERUSER NOBYPASSRLS;
CREATE ROLE slacklogger_directory_web_r1 LOGIN NOSUPERUSER NOBYPASSRLS;
CREATE ROLE slacklogger_rollout_owner LOGIN SUPERUSER;
CREATE DATABASE slacklogger_auth_m2_r1 OWNER slacklogger_m2_owner TEMPLATE template0;
CREATE DATABASE slacklogger_membership_r1 OWNER slacklogger_membership_owner TEMPLATE template0;
CREATE DATABASE slacklogger_trial_r1 OWNER slacklogger_trial_owner TEMPLATE template0;
CREATE DATABASE slacklogger_directory_r1 OWNER slacklogger_directory_owner TEMPLATE template0;
CREATE DATABASE slacklogger_rollout_r1 OWNER slacklogger_rollout_owner TEMPLATE template0;
EOF
            ;;
    esac

    phase=encrypted_restart
    stop_postgres
    if [[ $selftest == 0 ]]; then
        cat >> "$root/pgdata/postgresql.conf" <<EOF
default_table_access_method = 'tde_heap'
pg_tde.enforce_encryption = on
pg_tde.wal_encrypt = on
EOF
    fi
    if [[ $lane != 65432 ]]; then
        {
            printf 'local all all trust\n'
            printf 'host slacklogger_tde_test slacklogger_owner 127.0.0.1/32 trust\n'
            printf 'host slacklogger_tde_test slacklogger_app 127.0.0.1/32 trust\n'
            [[ $lane != 55435 ]] ||
                printf 'host slacklogger_tde_test slacklogger_budget_test 127.0.0.1/32 trust\n'
            # The attachment tests also connect as these two; their command
            # creates the roles and grants CONNECT.
            [[ $lane != 55433 ]] ||
                printf 'host slacklogger_tde_test %s 127.0.0.1/32 trust\n' \
                    slacklogger_attachment_importer slacklogger_trial_web
            printf 'host all all 0.0.0.0/0 reject\nhost all all ::/0 reject\n'
        } > "$root/pgdata/pg_hba.conf"
        printf "listen_addresses = '127.0.0.1'\n" >> "$root/pgdata/postgresql.conf"
    fi
    start_postgres

    phase=database_profile
    local db
    for db in "${databases[@]}"; do
        [[ $selftest == 1 ]] || psql_admin -d "$db" -c 'CREATE EXTENSION pg_tde' >/dev/null
        psql_admin -d "$db" >/dev/null <<'EOF'
CREATE EXTENSION vector;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
EOF
        if [[ $lane == 55433 ]]; then
            psql_admin -d "$db" -c 'CREATE EXTENSION pg_trgm' >/dev/null
        else
            # As verify-public-wsl.sh does.  The semantic search tests on 55433
            # need the vector functions, so that lane keeps them.
            psql_admin -d "$db" -c 'REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA public FROM PUBLIC' >/dev/null
        fi
        if [[ $selftest == 0 ]]; then
            [[ $(psql_admin -d "$db" -c "SELECT current_setting('default_table_access_method') = 'tde_heap'
                AND current_setting('pg_tde.enforce_encryption') = 'on'
                AND current_setting('pg_tde.wal_encrypt') = 'on'
                AND EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'pg_tde' AND extversion = '2.2')
                AND EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'vector' AND extversion = '0.8.6')") == t ]]
        fi
    done

    cat > "$root/lane-psql" <<EOF
#!/bin/sh
exec '$pg/psql' -X -w -v ON_ERROR_STOP=1 -h '$root/socket' -p '$lane' -U fixture_bootstrap "\$@"
EOF
    chmod 500 "$root/lane-psql"

    # Some tests start psql by name.
    local -a lane_env=(
        "PATH=$pg:$PATH"
        SLACKLOGGER_MODE=d0
        "SLACKLOGGER_D0_ISOLATION_RUN_ID=$run_id"
        "SLACKLOGGER_D0_ISOLATION_SNAPSHOT=$snapshot"
        "SLACKLOGGER_D0_ISOLATION_PROOF_FILE=$root/proof"
        "SLACKLOGGER_AUTH_TEST_ROOT=$root"
        SLACKLOGGER_AUTH_TEST_PG_TDE_VERSION=2.2
        SLACKLOGGER_AUTH_TEST_VECTOR_VERSION=0.8.6
        "LANE=$lane" "LANE_BIN_DIR=$root/bin" "LANE_SOURCE_DIR=$source_dir"
        "LANE_SOCKET_DIR=$root/socket" "LANE_PG_PORT=$lane" "LANE_PSQL=$root/lane-psql"
    )
    local url="127.0.0.1:$lane/slacklogger_tde_test"
    # offline_pgstore (55433) accepts only the URL without a query.  55435 keeps
    # the form verify-public-wsl.sh uses.
    [[ $lane != 55435 ]] || url+='?sslmode=disable'
    case $lane in
        55435 | 55433)
            lane_env+=("TEST_DATABASE_URL=postgresql://slacklogger_owner@$url"
                "TEST_APP_DATABASE_URL=postgresql://slacklogger_app@$url")
            [[ $lane != 55435 ]] ||
                lane_env+=("SLACKLOGGER_BUDGET_TEST_WORKER_URL=postgresql://slacklogger_budget_test@$url")
            ;;
        65432)
            fixture_json browser slacklogger_auth_m2_r1 \
                owner_user=slacklogger_m2_owner web_user=slacklogger_m2_web_r1
            fixture_json membership slacklogger_membership_r1 \
                owner_user=slacklogger_membership_owner writer_user=slacklogger_membership_writer_r1 \
                web_user=slacklogger_membership_web_r1
            fixture_json trial slacklogger_trial_r1 owner_user=slacklogger_trial_owner \
                admin_user=slacklogger_trial_admin_r1 writer_user=slacklogger_trial_writer_r1 \
                web_user=slacklogger_trial_web_r1
            fixture_json directory slacklogger_directory_r1 owner_user=slacklogger_directory_owner \
                directory_user=slacklogger_directory_writer_r1 \
                membership_user=slacklogger_directory_membership_r1 \
                web_user=slacklogger_directory_web_r1
            fixture_json rollout slacklogger_rollout_r1 owner_user=slacklogger_rollout_owner
            lane_env+=(
                SLACKLOGGER_AUTH_M2_SYNTHETIC=1 "SLACKLOGGER_AUTH_M2_FIXTURE=$root/browser.json"
                SLACKLOGGER_MEMBERSHIP_SYNTHETIC=1 "SLACKLOGGER_MEMBERSHIP_FIXTURE=$root/membership.json"
                SLACKLOGGER_TRIAL_SYNTHETIC=1 "SLACKLOGGER_TRIAL_FIXTURE=$root/trial.json"
                SLACKLOGGER_DIRECTORY_SYNTHETIC=1 "SLACKLOGGER_DIRECTORY_FIXTURE=$root/directory.json"
                SLACKLOGGER_ROLLOUT_SYNTHETIC=1 "SLACKLOGGER_ROLLOUT_FIXTURE=$root/rollout.json"
            )
            ;;
    esac

    phase='command'
    printf 'lane_ready lane=%s\n' "$lane"
    trap - ERR
    cd "$source_dir"
    local status=0
    env "${lane_env[@]}" setsid --wait timeout --signal=TERM --kill-after=15s \
        "${command_timeout}s" "$@" 9>&- &
    command_pid=$!
    wait "$command_pid" || status=$?
    command_pid=''
    cd /
    printf 'lane_command_status=%s\n' "$status"
    printf '%s\n' "$status" > "$root/command-status"
    exit "$status"
}

fixture_json() {
    local name=$1 database=$2
    shift 2
    local -a args=(--arg socket_dir "$root/socket" --arg data_dir "$root/pgdata"
        --arg database "$database")
    local filter='{socket_dir:$socket_dir,data_dir:$data_dir,database:$database'
    local pair
    for pair in "$@"; do
        args+=(--arg "${pair%%=*}" "${pair#*=}")
        filter+=",${pair%%=*}:\$${pair%%=*}"
    done
    jq -n "${args[@]}" "$filter}" > "$root/$name.json"
}

start_postgres() {
    "$pg/pg_ctl" -D "$root/pgdata" -l "$root/postgres.log" -w -t 30 start >/dev/null 2>&1 9>&-
    pg_started=true
}

stop_postgres() {
    "$pg/pg_ctl" -D "$root/pgdata" -m fast -w -t 30 stop >/dev/null 2>&1
    pg_started=false
}

# Processes of this network namespace, other than this shell and the helper.
# Namespaces of processes outside this user namespace cannot be read, and those
# processes cannot belong to this lane, so they are skipped.
namespace_processes() {
    python3 -I -B - "$$" "$1" <<'PY'
import os
import signal
import sys
import time

shell, action = int(sys.argv[1]), sys.argv[2]
own = os.stat('/proc/self/ns/net').st_ino


def helper_chain():
    # This helper, the subshell of a command substitution, and the lane shell.
    chain, pid = {shell}, os.getpid()
    while pid > 1 and pid != shell:
        chain.add(pid)
        with open('/proc/%d/stat' % pid, 'rb') as stream:
            pid = int(stream.read(4096).rsplit(b') ', 1)[1].split()[1])
    return chain


def members():
    skip = helper_chain()
    found = []
    for name in os.listdir('/proc'):
        if not name.isdecimal() or int(name) in skip:
            continue
        try:
            if os.stat('/proc/%s/ns/net' % name).st_ino != own:
                continue
            with open('/proc/%s/stat' % name, 'rb') as stream:
                state = stream.read(4096).rsplit(b') ', 1)[1].split()[0]
        except OSError:
            continue
        if state != b'Z':
            found.append(int(name))
    return found


if action == 'kill':
    for number, wait in ((signal.SIGTERM, 5.0), (signal.SIGKILL, 5.0)):
        for pid in members():
            try:
                os.kill(pid, number)
            except OSError:
                pass
        end = time.monotonic() + wait
        while members() and time.monotonic() < end:
            time.sleep(0.1)
print(len(members()))
PY
}

inner_cleanup() {
    local status=$? failed=0 left
    trap - EXIT ERR INT TERM HUP
    set +e
    cd /
    if [[ -n $command_pid ]]; then
        kill -TERM "$command_pid" 2>/dev/null
    fi
    if $pg_started || [[ -e $root/pgdata/postmaster.pid ]]; then
        "$pg/pg_ctl" -D "$root/pgdata" -m fast -w -t 20 stop >/dev/null 2>&1 ||
            "$pg/pg_ctl" -D "$root/pgdata" -m immediate -w -t 10 stop >/dev/null 2>&1
    fi
    [[ ! -e $root/pgdata/postmaster.pid ]] || { printf 'lane_cleanup=postgres_not_stopped\n'; failed=1; }
    if [[ -n $bao_pid ]]; then
        kill -TERM "$bao_pid" 2>/dev/null
        wait "$bao_pid" 2>/dev/null
    fi
    left=$(namespace_processes count)
    if [[ $left != 0 ]]; then
        printf 'lane_cleanup=killing_leftover_processes count=%s\n' "$left"
        namespace_processes kill >/dev/null
        left=$(namespace_processes count)
        [[ $left == 0 ]] || { printf 'lane_cleanup=processes_not_stopped\n'; failed=1; }
    fi
    if $secret_mounted; then
        if umount "$root/secrets" 2>/dev/null && ! mountpoint -q "$root/secrets" &&
            [[ -z $(find "$root/secrets" -mindepth 1 -print -quit) ]]; then
            :
        else
            printf 'lane_cleanup=secrets_not_unmounted\n'
            failed=1
        fi
    fi
    if [[ $failed == 0 ]]; then
        rm -rf -- "$root/pgdata" "$root/socket" "$root/secrets" "$root/tmp"
        rm -f -- "$root"/{browser,membership,trial,directory,rollout}.json "$root/lane-psql"
        printf 'lane_cleanup=ok\n'
        : > "$root/cleanup-ok"
    fi
    exit "$status"
}

# ---------------------------------------------------------------- outer

# Answers the tests' isolation check from the host namespaces: it hands over its
# own network and mount namespace descriptors, which the test compares with the
# proof file and with its own namespaces (apps/slacklogger/tests/support/d0_isolation.rs).
witness() {
    exec python3 -I -B - "$@" <<'PY'
import os
import re
import socket
import struct
import sys

root, run, snapshot = sys.argv[1:4]
parent = os.getppid()
descriptors = [os.open('/proc/self/ns/net', os.O_RDONLY), os.open('/proc/self/ns/mnt', os.O_RDONLY)]
path = root + '/witness.sock'
server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
server.bind(path)
os.chmod(path, 0o600)
server.listen(64)
net, mnt = os.fstat(descriptors[0]), os.fstat(descriptors[1])
fields = [('version', 2), ('run', run), ('snapshot', snapshot), ('uid', os.getuid()),
          ('pid', os.getpid()), ('socket', path), ('net_dev', net.st_dev),
          ('net_ino', net.st_ino), ('mnt_dev', mnt.st_dev), ('mnt_ino', mnt.st_ino)]
pending = root + '/proof.pending'
handle = os.open(pending, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
os.write(handle, ''.join('%s=%s\n' % item for item in fields).encode('ascii'))
os.close(handle)
os.link(pending, root + '/proof')
os.unlink(pending)
server.settimeout(1.0)
while os.getppid() == parent:
    try:
        connection, _ = server.accept()
    except socket.timeout:
        continue
    with connection:
        try:
            connection.settimeout(3.0)
            raw = connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize('3i'))
            if struct.unpack('3i', raw)[1] != os.getuid():
                continue
            request = b''
            while len(request) <= 256:
                chunk = connection.recv(257 - len(request))
                if not chunk:
                    break
                request += chunk
            pattern = re.escape(('%s %s ' % (run, snapshot)).encode()) + rb'[0-9a-f]{32}\n'
            if re.fullmatch(pattern, request):
                socket.send_fds(connection, [b'OK ' + request], descriptors)
        except OSError:
            continue
PY
}

verify_sums() {
    # $1 binaries directory. Relative names are files in it; absolute ones stay in place.
    local line digest path file
    local count=0
    while IFS= read -r line || [[ -n $line ]]; do
        [[ $line =~ ^([0-9a-f]{64})\ [\ *](.+)$ ]] || return 1
        digest=${BASH_REMATCH[1]} path=${BASH_REMATCH[2]}
        if [[ $path == /* ]]; then
            file=$path
        else
            [[ $path =~ ^[A-Za-z0-9_][A-Za-z0-9_.-]*$ && $path != SHA256SUMS ]] || return 1
            file=$1/$path
        fi
        [[ -f $file && $(sha256sum < "$file" | cut -c1-64) == "$digest" ]] || return 1
        count=$((count + 1))
    done < "$1/SHA256SUMS"
    [[ $count -gt 0 ]]
}

main() {
    local lane='' source_dir='' binaries='' run_dir='' command_timeout=1800
    while [[ $# -gt 0 ]]; do
        case $1 in
            --help | -h) usage; exit 0 ;;
            --lane) lane=${2-}; shift 2 ;;
            --source) source_dir=${2-}; shift 2 ;;
            --binaries) binaries=${2-}; shift 2 ;;
            --run-dir) run_dir=${2-}; shift 2 ;;
            --timeout) command_timeout=${2-}; shift 2 ;;
            --) shift; break ;;
            *) refuse unknown_argument ;;
        esac
    done
    [[ $lane =~ ^(55435|55433|65432)$ ]] || refuse lane
    [[ -n $source_dir && -n $binaries && -n $run_dir ]] || refuse missing_argument
    [[ $command_timeout =~ ^[1-9][0-9]{0,4}$ ]] || refuse timeout
    [[ $# -gt 0 ]] || refuse missing_command
    [[ $(id -u) == 1000 ]] || refuse uid

    # The self-test exercises everything except pg_tde on a development machine
    # without it.  It is refused wherever the real lane can run.
    local selftest=0 pg=/srv/slacklogger/lab/postgres17/bin bao=/srv/slacklogger/lab/bin/bao
    local lock=/srv/slacklogger/ledger-test/slacklogger-auth-build.lock
    if [[ ${PG_TDE_LANE_SELFTEST-} == no-tde ]]; then
        [[ ! -e /srv/slacklogger ]] || refuse selftest_not_allowed_here
        selftest=1
        pg=${PG_TDE_LANE_SELFTEST_PG_BIN:?} bao=${PG_TDE_LANE_SELFTEST_BAO:?}
        lock=${PG_TDE_LANE_SELFTEST_LOCK:?}
        printf 'lane_selftest=no_tde result_is_not_a_tde_verification=1\n'
    fi
    if command -v systemctl >/dev/null &&
        systemctl is-active --quiet slacklogger-k22-public-collector.service 2>/dev/null; then
        refuse production_host
    fi
    [[ -x $pg/postgres && -x $bao ]] || refuse server_binaries_missing

    exec 9>> "$lock" || refuse lock_open
    flock -n 9 || refuse lock_busy 75

    source_dir=$(realpath -e -- "$source_dir") || refuse source
    [[ -f $source_dir/source.manifest ]] || refuse source_manifest_missing
    (cd "$source_dir" && sha256sum --check --status source.manifest) || refuse source_changed
    binaries=$(realpath -e -- "$binaries") || refuse binaries
    [[ -f $binaries/SHA256SUMS ]] || refuse sha256sums_missing
    verify_sums "$binaries" || refuse binaries_changed
    local parent name
    parent=$(realpath -e -- "$(dirname -- "$run_dir")") || refuse run_dir_parent
    name=$(basename -- "$run_dir")
    run_dir=$parent/$name
    [[ $run_dir =~ ^/[A-Za-z0-9_./-]+$ && ${#run_dir} -le 80 ]] || refuse run_dir_path
    [[ ! -e $run_dir && ! -L $run_dir ]] || refuse run_dir_exists
    [[ $lane != 65432 ||
        $run_dir =~ ^/home/slackdev/slacklogger-auth-verification-[A-Za-z0-9-]{1,32}$ ]] ||
        refuse run_dir_for_65432
    if [[ $selftest == 0 ]]; then
        local free
        free=$(df -Pk /mnt/c | awk 'NR==2 {print $4}')
        [[ $free =~ ^[0-9]+$ && $free -ge $((10880 * 1024)) ]] || refuse host_free_space
    fi

    mkdir -m 700 -- "$run_dir" "$run_dir/bin"
    cp -- "$binaries/SHA256SUMS" "$run_dir/SHA256SUMS"
    local line path
    while IFS= read -r line || [[ -n $line ]]; do
        path=${line:66}
        if [[ $path != /* ]]; then
            cp --no-clobber -- "$binaries/$path" "$run_dir/bin/$path"
            chmod 500 "$run_dir/bin/$path"
        fi
    done < "$run_dir/SHA256SUMS"
    local line_check
    while IFS= read -r line_check || [[ -n $line_check ]]; do
        path=${line_check:66}
        [[ $path == /* ]] ||
            [[ $(sha256sum < "$run_dir/bin/$path" | cut -c1-64) == "${line_check:0:64}" ]] ||
            refuse binaries_changed_during_copy
    done < "$run_dir/SHA256SUMS"

    local snapshot run_id started
    snapshot=$(sha256sum < "$source_dir/source.manifest" | cut -c1-64)
    run_id="lane$lane-$(date -u +%Y%m%d%H%M%S)-$$"
    [[ $lane != 65432 ]] || run_id=${run_dir##*/slacklogger-auth-verification-}
    started=$(date -u +%Y-%m-%dT%H:%M:%SZ)

    local witness_pid='' inner_pid='' status=0
    # shellcheck disable=SC2064
    trap 'outer_stop' EXIT
    trap '[[ -z $inner_pid ]] || kill -TERM "$inner_pid" 2>/dev/null' INT TERM HUP
    witness "$run_dir" "$run_id" "$snapshot" 9>&- &
    witness_pid=$!
    for _ in {1..100}; do
        [[ -e $run_dir/proof ]] && break
        kill -0 "$witness_pid" 2>/dev/null || break
        sleep 0.05
    done
    [[ -e $run_dir/proof ]] || refuse witness_not_ready

    local self tools_path=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
    [[ $selftest == 0 ]] || tools_path=$PATH
    self=$(realpath -e -- "${BASH_SOURCE[0]}")
    local bash_bin
    bash_bin=$(command -v bash)
    unshare --user --map-current-user --keep-caps --net --mount -- \
        env -i "PATH=$tools_path" LC_ALL=C TZ=UTC "$bash_bin" "$self" --inner \
        "$lane" "$source_dir" "$run_dir" "$run_id" "$snapshot" "$selftest" "$pg" "$bao" \
        "$command_timeout" -- "$@" &
    inner_pid=$!
    wait "$inner_pid" || status=$?
    # A signal interrupts wait before the inner script has finished cleaning up.
    while kill -0 "$inner_pid" 2>/dev/null; do
        wait "$inner_pid" || status=$?
    done
    inner_pid=''

    local cleanup=ok binaries_after=unchanged
    [[ -f $run_dir/cleanup-ok ]] || cleanup=failed
    verify_sums "$binaries" || binaries_after=changed
    if [[ $cleanup == ok ]]; then
        rm -rf -- "${run_dir:?}/bin"
    fi
    {
        printf 'lane=%s\nselftest=%s\nsource_manifest_sha256=%s\n' "$lane" "$selftest" "$snapshot"
        printf 'started=%s\nfinished=%s\n' "$started" "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        printf 'command='
        printf '%q ' "$@"
        printf '\ncommand_status=%s\nlane_exit=%s\n' \
            "$(cat "$run_dir/command-status" 2>/dev/null || printf 'not_finished')" "$status"
        printf 'cleanup=%s\nbinaries_after=%s\n' "$cleanup" "$binaries_after"
        sed 's/^/sha256 /' "$run_dir/SHA256SUMS"
    } > "$run_dir/lane-result.txt"
    rm -f -- "$run_dir/command-status" "$run_dir/cleanup-ok"
    [[ $cleanup == ok && $binaries_after == unchanged ]] || status=78
    printf 'lane_result lane=%s exit=%s cleanup=%s binaries_after=%s\n' \
        "$lane" "$status" "$cleanup" "$binaries_after"
    exit "$status"
}

outer_stop() {
    local status=$?
    trap - EXIT INT TERM HUP
    if [[ -n ${witness_pid-} ]]; then
        kill -TERM "$witness_pid" 2>/dev/null || true
        wait "$witness_pid" 2>/dev/null || true
    fi
    [[ -z ${run_dir-} ]] || rm -f -- "$run_dir/witness.sock" "$run_dir/proof"
    exit "$status"
}

if [[ ${1-} == --inner ]]; then
    shift
    inner "$@"
else
    main "$@"
fi
