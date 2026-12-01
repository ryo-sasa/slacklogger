#!/usr/bin/env python3
"""Root-only provisioning of the dedicated synthetic-data PostgreSQL databases.

Requires the existing SlackLogger development cluster on port 55432. Secrets
are generated on the WSL host and written only to its private runtime directory.
This script never prints passwords or connection strings.
"""
import os
from pathlib import Path
import pwd
import secrets
import subprocess


def sql(statement, database="postgres"):
    result = subprocess.run(
        ["runuser", "-u", "postgres", "--", "psql", "-X", "-q", "-t", "-A",
         "-p", "55432", "-d", database, "-v", "ON_ERROR_STOP=1"],
        input=statement, text=True, capture_output=True, check=False,
    )
    if result.returncode:
        raise SystemExit("Development database provisioning failed; sensitive SQL output withheld.")
    return result.stdout.strip()


if os.geteuid() != 0:
    raise SystemExit("Run as root in the dedicated WSL development environment.")

runtime = Path("/srv/slacklogger/dev/config")
runtime.mkdir(parents=True, exist_ok=True)
os.chmod(runtime, 0o700)
identity = pwd.getpwnam("slackdev")
os.chown(runtime, identity.pw_uid, identity.pw_gid)
env_path = runtime / "development.env"
if env_path.exists():
    raise SystemExit("Existing development.env preserved; provisioning was already performed.")

passwords = {role: secrets.token_hex(32) for role in ("slacklogger_owner", "slacklogger_app")}
for role, password in passwords.items():
    exists = sql(f"SELECT 1 FROM pg_roles WHERE rolname = '{role}';")
    if exists:
        raise SystemExit(f"Role {role} already exists; refusing to rotate credentials implicitly.")
    sql(f"CREATE ROLE {role} LOGIN PASSWORD '{password}' NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS;")

for database in ("slacklogger_dev", "slacklogger_test"):
    exists = sql(f"SELECT 1 FROM pg_database WHERE datname = '{database}';")
    if exists:
        raise SystemExit(f"Database {database} already exists; refusing to alter unrelated data.")
    sql(f"CREATE DATABASE {database} OWNER slacklogger_owner;")
    sql(f"REVOKE ALL ON DATABASE {database} FROM PUBLIC; GRANT CONNECT ON DATABASE {database} TO slacklogger_app;")
    sql("CREATE EXTENSION vector; CREATE EXTENSION pg_trgm; REVOKE CREATE ON SCHEMA public FROM PUBLIC;", database)

def url(role, database):
    return f"postgresql://{role}:{passwords[role]}@127.0.0.1:55432/{database}"

configuration = {
    "DATABASE_URL": url("slacklogger_app", "slacklogger_dev"),
    "MIGRATION_DATABASE_URL": url("slacklogger_owner", "slacklogger_dev"),
    "TEST_DATABASE_URL": url("slacklogger_owner", "slacklogger_test"),
    "TEST_APP_DATABASE_URL": url("slacklogger_app", "slacklogger_test"),
    "CURSOR_SIGNING_KEY": secrets.token_hex(32),
    "SLACKLOGGER_MODE": "d0",
}
descriptor = os.open(env_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
with os.fdopen(descriptor, "w") as output:
    for key, value in configuration.items():
        output.write(f"{key}='{value}'\n")
os.chown(env_path, identity.pw_uid, identity.pw_gid)
print("Created two isolated development databases, non-superuser roles, and private runtime configuration.")
print("Extensions: vector and pg_trgm. No real Slack data was loaded.")
