#!/usr/bin/env bash
# 新しいワークスペース用のVMに、SlackLoggerのDB（Percona PostgreSQL 17＋pg_tde）を作る。
# rootで1回だけ実行する。既にクラスタ・ロール・DBがあれば何も変えずに止まる。
#
# 作るもの:
#   - 実行用の利用者 slacklogger（ホーム /var/lib/slacklogger）
#   - クラスタ 17/slacklogger（127.0.0.1:55434、systemd の postgresql@17-slacklogger）
#   - pg_tde のファイル鍵（/var/lib/postgresql/slacklogger-tde/keyring、postgres の 0600）
#   - DB slacklogger_k22、ロール（所有者・収集・Web・利用者登録・参加情報・アイコン）
#   - 各ロールの接続文字列 /var/lib/slacklogger/secrets/db-<役>.url（slacklogger の 0600）
#
# 収集は DB 名・ポート・ロール名を固定で確かめるため、この値は変えられない
# （apps/slacklogger/src/production_admission.rs）。パスワードは表示しない。
set -euo pipefail

PG_VERSION=17
CLUSTER=slacklogger
PORT=55434
DATABASE=slacklogger_k22
SERVICE_USER=slacklogger
SERVICE_HOME=/var/lib/slacklogger
KEY_DIR=/var/lib/postgresql/slacklogger-tde
PG_BIN=/usr/lib/postgresql/$PG_VERSION/bin

# 役の名前は、DB の名前とロールの名前の組（収集のロール名は固定）。
declare -A ROLES=(
  [owner]=slacklogger_owner
  [collector]=slacklogger_app
  [web]=slacklogger_web
  [directory]=slacklogger_directory
  [membership]=slacklogger_membership
  [avatars]=slacklogger_avatar
)

fail() { echo "setup-db: $*" >&2; exit 1; }

[[ $(id -u) == 0 ]] || fail "rootで実行してください"
[[ -x $PG_BIN/postgres ]] || fail "Percona PostgreSQL $PG_VERSION がありません（手順書の 2 を参照）"
[[ -f /usr/share/postgresql/$PG_VERSION/extension/pg_tde.control ]] || fail "pg_tde がありません"
[[ -f /usr/share/postgresql/$PG_VERSION/extension/vector.control ]] || fail "pgvector がありません"
if pg_lsclusters -h 2>/dev/null | awk '{print $1"/"$2}' | grep -qx "$PG_VERSION/$CLUSTER"; then
  fail "クラスタ $PG_VERSION/$CLUSTER は既にあります。変更せずに終わります"
fi

if ! id "$SERVICE_USER" >/dev/null 2>&1; then
  useradd --system --home-dir "$SERVICE_HOME" --create-home --shell /usr/sbin/nologin "$SERVICE_USER"
fi
install -d -o "$SERVICE_USER" -g "$SERVICE_USER" -m 0700 "$SERVICE_HOME" "$SERVICE_HOME/secrets"
for role in "${!ROLES[@]}"; do
  [[ ! -e $SERVICE_HOME/secrets/db-$role.url ]] || fail "$SERVICE_HOME/secrets/db-$role.url が既にあります"
done

# 1. クラスタ（ローカルの接続は peer、TCP は 127.0.0.1 だけで scram-sha-256）。
pg_createcluster "$PG_VERSION" "$CLUSTER" -p "$PORT" -- \
  --auth-local=peer --auth-host=scram-sha-256 --encoding=UTF8 --locale=C.UTF-8 >/dev/null
CONF_DIR=/etc/postgresql/$PG_VERSION/$CLUSTER
cat > "$CONF_DIR/conf.d/slacklogger.conf" <<'EOF'
listen_addresses = '127.0.0.1'
shared_preload_libraries = 'pg_tde'
password_encryption = 'scram-sha-256'
log_statement = 'none'
log_min_error_statement = 'panic'
log_connections = off
log_disconnections = off
EOF
pg_ctlcluster "$PG_VERSION" "$CLUSTER" start

as_postgres() {
  runuser -u postgres -- "$PG_BIN/psql" -X -q -At -v ON_ERROR_STOP=1 -p "$PORT" "$@"
}

# 2. pg_tde の鍵（ファイル鍵）と、暗号化の強制。
install -d -o postgres -g postgres -m 0700 "$KEY_DIR"
as_postgres -d postgres >/dev/null <<EOF
CREATE EXTENSION pg_tde;
SELECT pg_tde_add_global_key_provider_file('slacklogger-file', '$KEY_DIR/keyring');
SELECT pg_tde_create_key_using_global_key_provider('slacklogger-wal', 'slacklogger-file');
SELECT pg_tde_create_key_using_global_key_provider('slacklogger-data', 'slacklogger-file');
SELECT pg_tde_set_server_key_using_global_key_provider('slacklogger-wal', 'slacklogger-file');
SELECT pg_tde_set_default_key_using_global_key_provider('slacklogger-data', 'slacklogger-file');
ALTER SYSTEM SET default_table_access_method = 'tde_heap';
ALTER SYSTEM SET pg_tde.enforce_encryption = on;
ALTER SYSTEM SET pg_tde.wal_encrypt = on;
EOF
chmod 0600 "$KEY_DIR/keyring"
pg_ctlcluster "$PG_VERSION" "$CLUSTER" restart

# 3. ロールと DB。パスワードは生成して接続文字列のファイルにだけ書く。
declare -A PASSWORDS
for role in "${!ROLES[@]}"; do
  PASSWORDS[$role]=$(openssl rand -hex 32)
done
{
  echo "SET password_encryption = 'scram-sha-256';"
  for role in "${!ROLES[@]}"; do
    echo "CREATE ROLE ${ROLES[$role]} LOGIN NOINHERIT NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD '${PASSWORDS[$role]}';"
  done
  echo "ALTER ROLE ${ROLES[owner]} INHERIT;"
  echo "CREATE DATABASE $DATABASE OWNER ${ROLES[owner]} TEMPLATE template0 ENCODING 'UTF8' LOCALE 'C.UTF-8';"
  echo "REVOKE ALL ON DATABASE $DATABASE FROM PUBLIC;"
  for role in "${!ROLES[@]}"; do
    echo "GRANT CONNECT ON DATABASE $DATABASE TO ${ROLES[$role]};"
  done
} | as_postgres -d postgres >/dev/null
as_postgres -d "$DATABASE" >/dev/null <<EOF
CREATE EXTENSION pg_tde;
CREATE EXTENSION vector;
CREATE EXTENSION pg_trgm;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
ALTER SCHEMA public OWNER TO ${ROLES[owner]};
-- アイコンの worker は、自分の読む表が暗号化されているかを確かめる。
GRANT EXECUTE ON FUNCTION pg_tde_is_encrypted(regclass) TO ${ROLES[avatars]};
EOF

ready=$(as_postgres -d "$DATABASE" -c "SELECT current_setting('default_table_access_method') = 'tde_heap'
  AND current_setting('pg_tde.enforce_encryption') = 'on'
  AND current_setting('pg_tde.wal_encrypt') = 'on'")
[[ $ready == t ]] || fail "pg_tde の設定が有効になっていません"

umask 077
for role in "${!ROLES[@]}"; do
  file=$SERVICE_HOME/secrets/db-$role.url
  printf 'postgres://%s:%s@127.0.0.1:%s/%s\n' "${ROLES[$role]}" "${PASSWORDS[$role]}" "$PORT" "$DATABASE" > "$file"
  chown "$SERVICE_USER:$SERVICE_USER" "$file"
  chmod 0600 "$file"
done
systemctl enable "postgresql@$PG_VERSION-$CLUSTER" >/dev/null 2>&1 || true

echo "setup-db: クラスタ $PG_VERSION/$CLUSTER（127.0.0.1:$PORT）、DB $DATABASE、ロール ${#ROLES[@]} 件を作りました"
echo "setup-db: 鍵 $KEY_DIR/keyring は DB と同じディスクにあります。別の場所にも控えてください"
