#!/usr/bin/env bash
# Parent-operated, fresh synthetic PG17/TDE/OpenBao fixture only. The producer
# pins the four arguments, artifacts, v2 host witness and capacity policy first.
# It binds root/frozen-runtime.json by SLACKLOGGER_FIXTURE_POLICY_SHA256 and owns
# the start/during/final capacity monitor; this driver has no legacy floor.
set +x
set -Eeuo pipefail
umask 077
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin LC_ALL=C
# Never retain raw command, provider, SQL, panic or connection diagnostics.
exec 2>/dev/null

phase=admission
root=${1-}
source_root=${2-}
binary_root=${3-}
snapshot=${4-}
run=${SLACKLOGGER_D0_ISOLATION_RUN_ID-}
runtime_floor_mib=${SLACKLOGGER_RUNTIME_FLOOR_MIB-}
headroom_mib=${SLACKLOGGER_HEADROOM_MIB-}
policy_sha256=${SLACKLOGGER_FIXTURE_POLICY_SHA256-}
fixture_contract=${SLACKLOGGER_FIXTURE_CONTRACT-}
fixture_port=${SLACKLOGGER_FIXTURE_PORT-}
cleanup_receipt=${SLACKLOGGER_FIXTURE_CLEANUP_RECEIPT-}
owned_marker=${SLACKLOGGER_FIXTURE_OWNED_MARKER-}
provided_minimum_free_kib=${SLACKLOGGER_PUBLIC_FIXTURE_MIN_FREE_KIB-}
test_targets=${TEST_TARGETS-}
required_targets='browser_postgres membership_postgres trial_postgres directory_postgres public_native_ledger public_collector_postgres avatar_candidates_postgres postgres_store timeline_window_postgres archive_adapters'
minimum_free_kib=''
pg=/srv/slacklogger/lab/postgres17/bin
bao=/srv/slacklogger/lab/bin/bao
pg_exe=''
bao_exe=''
pg_pid=''
pg_ticks=''
pg_generation=0
pg_start_pending=false
bao_pid=''
bao_ticks=''
pg_port=65432
secret_mounted=false
namespace_admitted=false
evidence_admitted=false
policy_admitted=false
success=false
suite_failed=false
failure_phase=''

ticks() {
    local value
    value=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
    value=${value##*) }
    set -- $value
    [[ ${20-} =~ ^[0-9]+$ ]] || return 1
    printf '%s' "${20}"
}
process_state() {
    local value
    value=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
    value=${value##*) }
    printf '%s' "${value%% *}"
}
owned_process() {
    local pid=$1 born=$2 executable=$3
    [[ "$pid" =~ ^[1-9][0-9]*$ && "$born" =~ ^[1-9][0-9]*$ && -n "$executable" ]] &&
        [[ "$(ticks "$pid")" == "$born" &&
           "$(stat -c '%u' "/proc/$pid")" == 1000 &&
           "$(readlink "/proc/$pid/exe")" == "$executable" ]]
}
capacity_ok() {
    local free
    $policy_admitted || return 1
    [[ "$minimum_free_kib" =~ ^[1-9][0-9]{0,11}$ ]] || return 1
    [[ -f "$root/frozen-runtime.json" && ! -L "$root/frozen-runtime.json" &&
       $(stat -c '%u:%a:%h' "$root/frozen-runtime.json") == 1000:600:1 ]] || return 1
    [[ $(timeout --foreground --signal=TERM --kill-after=1s 2s sha256sum "$root/frozen-runtime.json" | cut -d' ' -f1) == "$policy_sha256" ]] || return 1
    free=$(timeout --foreground --signal=TERM --kill-after=1s 2s df -Pk /mnt/c | awk 'NR==2 {print $4}') || return 1
    [[ "$free" =~ ^[0-9]{1,12}$ && "$free" -ge "$minimum_free_kib" ]]
}
capacity_check() {
    if ! capacity_ok; then
        failure_phase=${failure_phase:-$phase}
        printf 'fixture_capacity=refused phase=%s\n' "$phase"
        exit 78
    fi
}
write_safe_marker() {
    # Only fixed status codes / synthetic process identity enter these arguments.
    # O_EXCL + no-replace link publication preserves existing evidence; after
    # removing the private staging link, every published JSON has one link.
    timeout --foreground --signal=TERM --kill-after=1s 2s python3 -I - "$root" "$run" "$snapshot" "$@" <<'PY'
import json
import os
import re
import stat
import sys
root, run, snapshot, operation, *args = sys.argv[1:]
directory = root + "/evidence"
metadata = os.stat(directory, follow_symlinks=False)
if not (stat.S_ISDIR(metadata.st_mode) and metadata.st_uid == 1000
        and stat.S_IMODE(metadata.st_mode) == 0o700 and os.path.realpath(directory) == directory):
    raise SystemExit(78)
def publish(name, value, previous=None):
    path = directory + "/" + name
    temporary = path + ".pending"
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "wb") as stream:
        stream.write((json.dumps(value, separators=(",", ":")) + "\n").encode("ascii"))
        stream.flush()
        os.fsync(stream.fileno())
    if previous is None:
        os.link(temporary, path, follow_symlinks=False)
        os.unlink(temporary)
    else:
        current = os.stat(path, follow_symlinks=False)
        if (current.st_dev, current.st_ino, current.st_mtime_ns, current.st_ctime_ns) != previous:
            raise SystemExit(78)
        # Only this fixture's verified cumulative marker is replaced. Immutable
        # per-start receipts above remain available even if this update fails.
        os.replace(temporary, path)
    metadata = os.stat(path, follow_symlinks=False)
    if not (stat.S_ISREG(metadata.st_mode) and metadata.st_uid == 1000
            and stat.S_IMODE(metadata.st_mode) == 0o600 and metadata.st_nlink == 1):
        raise SystemExit(78)
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)
if operation == "process":
    kind, generation, pid, born, executable = args
    if (kind not in ("postgres", "bao") or not re.fullmatch(r"[1-9][0-9]?", generation)
            or not re.fullmatch(r"[1-9][0-9]{0,19}", pid)
            or not re.fullmatch(r"[1-9][0-9]{0,19}", born)
            or not re.fullmatch(r"/srv/slacklogger/[A-Za-z0-9_./-]+", executable)):
        raise SystemExit(78)
    pid_number = int(pid)
    if os.stat(f"/proc/{pid}").st_uid != 1000 or os.readlink(f"/proc/{pid}/exe") != executable:
        raise SystemExit(78)
    with open(f"/proc/{pid}/stat", encoding="ascii") as stream:
        if stream.read(4096).rsplit(") ", 1)[1].split()[19] != born:
            raise SystemExit(78)
    process = dict(kind=kind, pid=pid_number, start_ticks=int(born),
                   pgid=os.getpgid(pid_number), sid=os.getsid(pid_number), exe=executable)
    if process["pgid"] <= 1 or process["sid"] <= 1:
        raise SystemExit(78)
    publish(f"fixture-{kind}-{generation}.safe.json", dict(
        schema="slacklogger-multichannel-fixture-process-v1", run=run, snapshot=snapshot,
        generation=int(generation), **process))
    path = directory + "/fixture-owned.safe.json"
    previous = None
    processes = []
    if os.path.lexists(path):
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        before = os.fstat(fd)
        if not (stat.S_ISREG(before.st_mode) and before.st_uid == 1000
                and stat.S_IMODE(before.st_mode) == 0o600 and before.st_nlink == 1
                and 0 < before.st_size <= 65536):
            raise SystemExit(78)
        with os.fdopen(fd, "rb") as stream:
            value = json.loads(stream.read(65537))
            after = os.fstat(stream.fileno())
        previous = before.st_dev, before.st_ino, before.st_mtime_ns, before.st_ctime_ns
        if previous != (after.st_dev, after.st_ino, after.st_mtime_ns, after.st_ctime_ns):
            raise SystemExit(78)
        if (set(value) != {"schema", "run", "snapshot", "processes"}
                or value["schema"] != "slacklogger-multichannel-fixture-owned-v1"
                or value["run"] != run or value["snapshot"] != snapshot
                or type(value["processes"]) is not list or not 1 <= len(value["processes"]) < 16):
            raise SystemExit(78)
        processes = value["processes"]
        if any(item["pid"] == pid_number and item["start_ticks"] == int(born) for item in processes):
            raise SystemExit(78)
    publish("fixture-owned.safe.json", dict(
        schema="slacklogger-multichannel-fixture-owned-v1", run=run, snapshot=snapshot,
        processes=processes + [process]), previous)
elif operation == "cleanup":
    state, original, cleanup, status, pg_stopped, bao_stopped, namespace_zero, unmounted, empty = args
    if state not in ("passed", "failed") or any(not re.fullmatch(r"[0-9]{1,3}", n)
            for n in (original, cleanup, status)) or any(n not in ("0", "1")
            for n in (pg_stopped, bao_stopped, namespace_zero, unmounted, empty)):
        raise SystemExit(78)
    stopped = int(pg_stopped == bao_stopped == namespace_zero == "1")
    publish("fixture-cleanup-status.safe.json", dict(
        schema="slacklogger-multichannel-fixture-cleanup-status-v1", run=run, snapshot=snapshot,
        pg="stopped" if pg_stopped == "1" else "not_confirmed",
        bao="stopped" if bao_stopped == "1" else "not_confirmed",
        namespace="zero" if namespace_zero == "1" else "not_confirmed",
        secrets="unmounted_empty" if unmounted == empty == "1" else "not_confirmed",
        original_status=int(original), cleanup_status=int(cleanup), exit_status=int(status)))
    publish("fixture-cleanup.safe.json", dict(
        schema="slacklogger-multichannel-fixture-cleanup-v1", run=run, snapshot=snapshot,
        port=55435, state=state,
        test_targets="browser_postgres membership_postgres trial_postgres directory_postgres public_native_ledger public_collector_postgres avatar_candidates_postgres postgres_store timeline_window_postgres archive_adapters".split(),
        owned_processes_stopped=stopped, secrets_empty=int(unmounted == empty == "1")))
else:
    raise SystemExit(78)
PY
}
secrets_are_empty() {
    local found
    [[ -d "$root/secrets" && ! -L "$root/secrets" &&
       $(realpath -e "$root/secrets") == "$root/secrets" &&
       $(stat -c '%u:%a' "$root/secrets") == 1000:700 ]] || return 1
    # Do not print filenames or inspect former secret contents.
    found=$(find "$root/secrets" -mindepth 1 -maxdepth 1 -printf x -quit) || return 1
    [[ -z "$found" ]]
}
capture_postgres() {
    local pid born
    [[ -f "$root/pgdata/postmaster.pid" && ! -L "$root/pgdata/postmaster.pid" ]] || return 1
    read -r pid < "$root/pgdata/postmaster.pid" || return 1
    born=$(ticks "$pid") || return 1
    owned_process "$pid" "$born" "$pg_exe" || return 1
    # Only the newly created, private PGDATA supplies this PID. Check argv too.
    tr '\0' '\n' < "/proc/$pid/cmdline" | grep -Fx -- "$root/pgdata" >/dev/null || return 1
    pg_pid=$pid
    pg_ticks=$born
    pg_generation=$((pg_generation + 1))
    write_safe_marker process postgres "$pg_generation" "$pg_pid" "$pg_ticks" "$pg_exe"
}
capture_bao_birth() {
    local born value
    [[ "$bao_pid" =~ ^[1-9][0-9]*$ ]] || return 1
    born=$(ticks "$bao_pid") || return 1
    owned_process "$bao_pid" "$born" "$bao_exe" || return 1
    value=$(cat "/proc/$bao_pid/stat") || return 1
    value=${value##*) }
    set -- $value
    # Birth recovery is permitted only for this driver's own direct child, never
    # for another Bao/session with a coincident PID or executable path.
    [[ ${2-} == "$$" ]] || return 1
    bao_ticks=$born
    write_safe_marker process bao 1 "$bao_pid" "$bao_ticks" "$bao_exe"
}
postgres_start() {
    local status=0
    capacity_check
    pg_start_pending=true
    "$pg/pg_ctl" -D "$root/pgdata" -l /dev/null -w -t 30 start >/dev/null 2>&1 || status=$?
    # Capture even a failed start which left an owned server running, so the EXIT
    # trap can stop it. Never substitute another cluster or an old PID receipt.
    capture_postgres || { [[ "$status" != 0 ]] || status=78; }
    pg_start_pending=false
    [[ "$status" == 0 ]] || exit "$status"
}
postgres_stop() {
    owned_process "$pg_pid" "$pg_ticks" "$pg_exe" || exit 78
    [[ "$(head -n 1 "$root/pgdata/postmaster.pid")" == "$pg_pid" ]] || exit 78
    "$pg/pg_ctl" -D "$root/pgdata" -m fast -w -t 30 stop >/dev/null 2>&1
    [[ ! -e "$root/pgdata/postmaster.pid" &&
       ( "$(ticks "$pg_pid" || true)" != "$pg_ticks" || "$(process_state "$pg_pid" || true)" == Z ) ]] || exit 78
    pg_pid=''
    pg_ticks=''
}
cleanup() {
    local original_status=$? status cleanup_status=0 wait_status=0 state=failed
    local pg_stopped=1 bao_stopped=1 namespace_zero=0 secrets_unmounted=0 secrets_empty=0
    status=$original_status
    trap - EXIT ERR INT TERM
    set +e
    # A TERM while pg_ctl is waiting can run this trap before the normal capture.
    # Recover only from the PID file of our fresh private PGDATA, with the same
    # UID/startticks/exe/argv proof; unknown processes are never stopped.
    if $namespace_admitted && $pg_start_pending && [[ -z "$pg_pid" && -e "$root/pgdata/postmaster.pid" ]]; then
        capture_postgres || cleanup_status=78
    fi
    if [[ -n "$pg_pid" ]]; then
        if owned_process "$pg_pid" "$pg_ticks" "$pg_exe" &&
           [[ "$(head -n 1 "$root/pgdata/postmaster.pid")" == "$pg_pid" ]]; then
            # Leave room within the producer's 30s TERM grace for Bao, the audit,
            # unmount and durable receipt. Failure never relaxes admission.
            timeout --foreground --signal=TERM --kill-after=1s 11s "$pg/pg_ctl" -D "$root/pgdata" -m fast -w -t 10 stop >/dev/null 2>&1 || cleanup_status=78
        elif [[ "$(ticks "$pg_pid" || true)" == "$pg_ticks" ]]; then
            printf 'fixture_cleanup=postgres_identity_mismatch\n'
            cleanup_status=78
        fi
        if [[ ( "$(ticks "$pg_pid" || true)" == "$pg_ticks" &&
                "$(process_state "$pg_pid" || true)" != Z ) || -e "$root/pgdata/postmaster.pid" ]]; then
            printf 'fixture_cleanup=owned_postgres_still_present\n'
            pg_stopped=0
            cleanup_status=78
        fi
    fi
    if $namespace_admitted && [[ -e "$root/pgdata/postmaster.pid" || -L "$root/pgdata/postmaster.pid" ]]; then
        pg_stopped=0
        cleanup_status=78
    fi
    if [[ "$pg_stopped" == 1 ]]; then printf 'fixture_cleanup=postgres_stopped\n';
    else printf 'fixture_cleanup=postgres_stop_not_confirmed\n'; fi
    if $namespace_admitted && [[ -n "$bao_pid" && -z "$bao_ticks" ]]; then
        capture_bao_birth || cleanup_status=78
    fi
    if [[ -n "$bao_pid" ]]; then
        if owned_process "$bao_pid" "$bao_ticks" "$bao_exe"; then
            kill -TERM "$bao_pid" 2>/dev/null
            for _ in {1..30}; do
                owned_process "$bao_pid" "$bao_ticks" "$bao_exe" || break
                sleep 0.1
            done
            if owned_process "$bao_pid" "$bao_ticks" "$bao_exe"; then
                kill -KILL "$bao_pid" 2>/dev/null
                cleanup_status=78
            fi
        elif [[ "$(ticks "$bao_pid" || true)" == "$bao_ticks" &&
                "$(process_state "$bao_pid" || true)" != Z ]]; then
            printf 'fixture_cleanup=bao_identity_mismatch\n'
            cleanup_status=78
        fi
        # A stopped/reaped child may have a nonzero termination status; it must
        # not replace the original shell/test failure code.
        if [[ -n "$bao_ticks" &&
              ( "$(ticks "$bao_pid" || true)" != "$bao_ticks" ||
                "$(process_state "$bao_pid" || true)" == Z ) ]]; then
            wait "$bao_pid" 2>/dev/null || wait_status=$?
        else
            printf 'fixture_cleanup=owned_bao_still_present\n'
            bao_stopped=0
            cleanup_status=78
        fi
    fi
    if [[ "$bao_stopped" == 1 ]]; then printf 'fixture_cleanup=bao_stopped\n';
    else printf 'fixture_cleanup=bao_stop_not_confirmed\n'; fi
    if $namespace_admitted; then
        # Read-only audit of this UID's namespace, not a kill-all operation. All
        # fixture children retain UID 1000. Exclude only this audit helper, its
        # timeout parent, and this driver. Run directly (no lingering audit
        # command-substitution shell) and emit no PID/body details.
        if timeout --foreground --signal=TERM --kill-after=1s 2s python3 -I - "$$" <<'PY'
import os
import sys
excluded = {os.getpid(), os.getppid(), int(sys.argv[1])}
with open("/proc/self/uid_map", encoding="ascii") as stream:
    current_uid_map = stream.read(4096)
current = tuple((os.stat(f"/proc/self/ns/{kind}").st_dev,
                 os.stat(f"/proc/self/ns/{kind}").st_ino) for kind in ("net", "mnt"))
count = 0
for name in os.listdir("/proc"):
    if not name.isdecimal() or int(name) in excluded:
        continue
    try:
        if os.stat(f"/proc/{name}").st_uid != 1000:
            continue
        # Host production processes may intentionally deny ptrace/ns access.
        # A different user mapping proves they are not children of this newly
        # unshared fixture; do not inspect their namespace or treat them as ours.
        with open(f"/proc/{name}/uid_map", encoding="ascii") as stream:
            if stream.read(4096) != current_uid_map:
                continue
        identity = tuple((os.stat(f"/proc/{name}/ns/{kind}").st_dev,
                          os.stat(f"/proc/{name}/ns/{kind}").st_ino) for kind in ("net", "mnt"))
        if identity == current:
            count += 1
    except FileNotFoundError:
        continue
    except PermissionError:
        # If namespace identity cannot be established, no zero-process claim.
        raise SystemExit(78)
raise SystemExit(0 if count == 0 else 78)
PY
        then
            namespace_zero=1
            printf 'fixture_cleanup=namespace_processes_zero\n'
        else
            printf 'fixture_cleanup=namespace_processes_remaining_or_unknown\n'
            cleanup_status=78
        fi
    fi
    if $secret_mounted; then
        if [[ "$cleanup_status" == 0 ]]; then
            if timeout --foreground --signal=TERM --kill-after=1s 2s umount "$root/secrets" >/dev/null 2>&1; then
                if mountpoint -q "$root/secrets"; then
                    cleanup_status=78
                else
                    # util-linux mountpoint: 32 means an existing non-mountpoint;
                    # other probe errors are not evidence of a successful detach.
                    if [[ $? == 32 ]]; then
                        secrets_unmounted=1
                        printf 'fixture_cleanup=temporary_secrets_unmounted\n'
                        if secrets_are_empty; then
                            secrets_empty=1
                            printf 'fixture_cleanup=temporary_secrets_empty\n'
                        else
                            printf 'fixture_cleanup=temporary_secrets_not_empty_or_unknown\n'
                            cleanup_status=78
                        fi
                    else cleanup_status=78; fi
                fi
            else
                printf 'fixture_cleanup=temporary_secrets_unmount_not_confirmed\n'
                cleanup_status=78
            fi
        else
            # Do not detach a live server's provider. Producer must confirm the
            # namespace is gone; all disk DB/source/evidence are retained.
            printf 'fixture_cleanup=temporary_secrets_unmount_not_confirmed\n'
        fi
    fi
    if $namespace_admitted && ! capacity_ok; then
        printf 'fixture_capacity=refused phase=cleanup\n'
        cleanup_status=78
    fi
    [[ "$cleanup_status" == 0 ]] || status=78
    if ! $success && [[ "$status" == 0 ]]; then status=1; fi
    if $success && [[ "$status" == 0 ]]; then state=passed; fi
    if $evidence_admitted; then
        if ! write_safe_marker cleanup "$state" "$original_status" "$cleanup_status" "$status" \
            "$pg_stopped" "$bao_stopped" "$namespace_zero" "$secrets_unmounted" "$secrets_empty"; then
            printf 'fixture_cleanup=receipt_write_failed\n'
            cleanup_status=78
            status=78
        fi
    fi
    printf 'fixture_exit original=%s cleanup=%s status=%s\n' "$original_status" "$cleanup_status" "$status"
    if $success && [[ "$status" == 0 ]]; then printf 'fixture_result=passed\n';
    else printf 'fixture_result=failed phase=%s\n' "${failure_phase:-$phase}"; fi
    exit "$status"
}
trap cleanup EXIT
trap 'status=$?; fail_line=$LINENO; failure_phase=${failure_phase:-$phase}; printf "fixture_error=command_failed phase=%s line=%s status=%s\n" "$phase" "$fail_line" "$status"; if [[ "$phase" == admission ]]; then status=78; fi; exit "$status"' ERR
trap 'failure_phase=${failure_phase:-$phase}; exit 130' INT
trap 'failure_phase=${failure_phase:-$phase}; exit 143' TERM

# Only isolation/capacity bindings survive from the producer. In particular no
# PG*, URL, proxy, OpenBao token, real Slack credential or original HOME survives.
for name in $(compgen -e); do
    case "$name" in
        SLACKLOGGER_D0_ISOLATION_RUN_ID|SLACKLOGGER_D0_ISOLATION_SNAPSHOT|SLACKLOGGER_D0_ISOLATION_PROOF_FILE) ;;
        *) unset "$name" ;;
    esac
done
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin LC_ALL=C TZ=UTC

[[ $# == 4 && $(id -u) == 1000 && $(id -ru) == 1000 ]]
[[ "$run" =~ ^[a-zA-Z0-9-]{1,32}$ && "$snapshot" =~ ^[0-9a-f]{64}$ ]]
[[ "$run" =~ ^multi-${snapshot:0:12}(-r[2-9])?$ ]]
[[ "$root" == "/home/slackdev/slacklogger-auth-verification-$run" ]]
[[ $(realpath -e "$root") == "$root" && $(stat -c '%u:%a' "$root") == 1000:700 ]]
[[ "$source_root" == "/home/slackdev/projects/slacklogger/verification-${snapshot:0:12}" && $(realpath -e "$source_root") == "$source_root" ]]
[[ "$binary_root" == "$root/bin" && -d "$binary_root" && ! -L "$binary_root" ]]
[[ $(realpath -e "$binary_root") == "$binary_root" && $(stat -c '%u:%a' "$binary_root") == 1000:700 ]]
[[ $(realpath -e "$root/evidence") == "$root/evidence" && $(stat -c '%u:%a' "$root/evidence") == 1000:700 ]]
[[ -f "$source_root/source.manifest" && ! -L "$source_root/source.manifest" && $(stat -c '%h' "$source_root/source.manifest") == 1 ]]
for name in pgdata secrets socket tmp browser.json membership.json trial.json directory.json rollout.json owner-sql; do
    [[ ! -e "$root/$name" && ! -L "$root/$name" ]]
done
for name in fixture-postgres-{1..3}.safe.json fixture-bao-1.safe.json fixture-owned.safe.json fixture-cleanup-status.safe.json fixture-cleanup.safe.json; do
    [[ ! -e "$root/evidence/$name" && ! -L "$root/evidence/$name" &&
       ! -e "$root/evidence/$name.pending" && ! -L "$root/evidence/$name.pending" ]]
done
admission_mismatch() {
    # Fixed item identifiers only; no value, path, pid or environment content.
    printf 'fixture_error=admission_mismatch item=%s\n' "$1"
    exit 78
}
[[ "$fixture_contract" == multichannel-fixture-v1 ]] || admission_mismatch fixture_contract
[[ "$fixture_port" == 55435 ]] || admission_mismatch fixture_port
[[ "$cleanup_receipt" == "$root/evidence/fixture-cleanup.safe.json" ]] || admission_mismatch cleanup_receipt
[[ "$test_targets" == "$required_targets" ]] || admission_mismatch test_targets
[[ "$owned_marker" == "$root/evidence/fixture-owned.safe.json" ]] || admission_mismatch owned_marker
[[ "$policy_sha256" =~ ^[0-9a-f]{64}$ && "$runtime_floor_mib" =~ ^[1-9][0-9]{0,6}$ && "$headroom_mib" =~ ^[1-9][0-9]{0,6}$ ]] || admission_mismatch policy_format
[[ "$runtime_floor_mib" -ge 10624 && "$runtime_floor_mib" -le 1048576 &&
   "$headroom_mib" -ge 256 && "$headroom_mib" -le 1048576 ]] || admission_mismatch budget_bounds
[[ "$provided_minimum_free_kib" == "$(((runtime_floor_mib + headroom_mib) * 1024))" ]] || admission_mismatch minimum_kib
[[ ${SLACKLOGGER_D0_ISOLATION_SNAPSHOT-} == "$snapshot" ]] || admission_mismatch snapshot_env
[[ ${SLACKLOGGER_D0_ISOLATION_PROOF_FILE-} == "$root/proof" ]] || admission_mismatch proof_env
evidence_admitted=true

# Verify the binding and the witness liveness BEFORE mutating this namespace.
# Namespace identity of the witness is checked by the runtime (outside this child
# user namespace). Every DB test also performs the unchanged live SCM_RIGHTS witness
# challenge (d0_isolation::require) before any fixture URL/config/connection read.
# The witness must be live here: a stopped witness cannot answer that challenge,
# so admission refuses with a dedicated safe line instead of starting the fixture.
python3 -I - "$root" "$run" "$snapshot" "$runtime_floor_mib" "$headroom_mib" "$policy_sha256" <<'PY' || exit $?
import hashlib
import json
import os
import stat
import sys


def refuse(code):
    # Fixed identifiers only; never a pid, path, value or exception text.
    sys.stdout.write(code + "\n")
    sys.stdout.flush()
    raise SystemExit(78)


def proc_stat(path):
    # A witness can stop at any moment. A vanished process is a stopped witness;
    # a process we cannot inspect is unverified. Neither is a crash.
    try:
        return os.stat(path)
    except (FileNotFoundError, ProcessLookupError):
        refuse("fixture_error=admission_witness_stopped")
    except PermissionError:
        refuse("fixture_error=admission_witness_unverified")


def proc_read(path):
    # Only for files readable without ptrace (status, stat, cmdline). exe and ns
    # links are not read here: from this child user namespace they are denied.
    try:
        with open(path, "rb") as stream:
            return stream.read(65537)
    except (FileNotFoundError, ProcessLookupError):
        refuse("fixture_error=admission_witness_stopped")
    except PermissionError:
        refuse("fixture_error=admission_witness_unverified")


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise SystemExit(78)
        result[key] = value
    return result


def validate_policy(envelope, run, snapshot, floor, headroom):
    # Pure portion shared by source-only synthetic sanity tests. No fallback.
    manifest = envelope["manifest"]
    policy = envelope["policies"]["fixture"]
    targets = ["browser_postgres", "membership_postgres", "trial_postgres", "directory_postgres",
               "public_native_ledger", "public_collector_postgres", "avatar_candidates_postgres",
               "postgres_store", "timeline_window_postgres", "archive_adapters"]
    if (manifest["run"] != run or manifest["source_manifest_sha256"] != snapshot
            or manifest["source_remote"] != "/home/slackdev/projects/slacklogger/verification-" + snapshot[:12]
            or manifest["fixture_driver"]["path"] != "scripts/verify-public-wsl.sh"
            or manifest["fixture_driver"]["contract"] != "multichannel-fixture-v1"
            or manifest["fixture_driver"]["port"] != 55435
            or [target["name"] for target in manifest["test_targets"]] != targets
            or policy["schema"] != "slacklogger-multichannel-budget-policy-v1"
            or type(policy["runtime_floor_mib"]) is not int or policy["runtime_floor_mib"] != int(floor)
            or not 10624 <= policy["runtime_floor_mib"] <= 1048576
            or type(policy["headroom_mib"]) is not int or policy["headroom_mib"] != int(headroom)
            or not 256 <= policy["headroom_mib"] <= 1048576
            or manifest["budget"]["runtime_floor_mib"] != policy["runtime_floor_mib"]
            or manifest["budget"]["headroom_mib"] != policy["headroom_mib"]
            or type(policy["cache_max_mib"]) is not int or policy["cache_max_mib"] != 8192):
        raise SystemExit(78)


def main():
    root, run, snapshot, floor, headroom, policy_sha = sys.argv[1:]

    def checked_file(path, mode, maximum=None):
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        metadata = os.fstat(fd)
        if not (stat.S_ISREG(metadata.st_mode) and metadata.st_uid == 1000
                and stat.S_IMODE(metadata.st_mode) == mode and metadata.st_nlink == 1
                and (maximum is None or 0 < metadata.st_size <= maximum)):
            raise SystemExit(78)
        return fd, metadata

    def stable_bytes(path, mode, maximum):
        fd, before = checked_file(path, mode, maximum)
        with os.fdopen(fd, "rb") as stream:
            raw = stream.read(maximum + 1)
            after = os.fstat(stream.fileno())
        if (before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns, before.st_ctime_ns) != (
                after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns, after.st_ctime_ns):
            raise SystemExit(78)
        return raw


    policy_raw = stable_bytes(root + "/frozen-runtime.json", 0o600, 2 * 1024 * 1024)
    if hashlib.sha256(policy_raw).hexdigest() != policy_sha:
        raise SystemExit(78)
    envelope = json.loads(policy_raw, object_pairs_hook=unique_object)
    validate_policy(envelope, run, snapshot, floor, headroom)
    fd, before = checked_file(root + "/proof", 0o600, 2048)
    with os.fdopen(fd, "rb") as stream:
        raw = stream.read(2049)
        after = os.fstat(stream.fileno())
    if (before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns, before.st_ctime_ns) != (
            after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns, after.st_ctime_ns):
        raise SystemExit(78)
    keys = ("version", "run", "snapshot", "uid", "pid", "socket", "net_dev", "net_ino", "mnt_dev", "mnt_ino")
    lines = raw.decode("ascii").splitlines()
    if len(lines) != len(keys) or not raw.endswith(b"\n"):
        raise SystemExit(78)
    proof = {}
    for key, line in zip(keys, lines):
        if not line.startswith(key + "="):
            raise SystemExit(78)
        proof[key] = line[len(key) + 1:]
    if (proof["version"], proof["run"], proof["snapshot"], proof["uid"]) != ("2", run, snapshot, "1000"):
        raise SystemExit(78)
    for key in ("pid", "net_dev", "net_ino", "mnt_dev", "mnt_ino"):
        value = proof[key]
        if not value.isdecimal() or value.startswith("0") or len(value) > 20:
            raise SystemExit(78)
    pid = int(proof["pid"])
    # Liveness and non-ptrace identity only. The exe and ns identities were checked
    # in the runtime's namespace (witness_preflight) before this driver started; the
    # in-band SCM_RIGHTS challenge in each DB test is the namespace proof. Reads here
    # are status/stat/cmdline/socket, which the child user namespace can see.
    if pid <= 1 or proc_stat("/proc/%d" % pid).st_uid != 1000:
        raise SystemExit(78)
    uid_lines = [line.split() for line in proc_read("/proc/%d/status" % pid).decode("ascii", "replace").splitlines()
                 if line.startswith("Uid:")]
    if len(uid_lines) != 1 or len(uid_lines[0]) < 2 or uid_lines[0][1] != "1000":
        raise SystemExit(78)
    # argv0 is weaker than exe (it is what the runtime passed to Popen); the
    # runtime preflight compared the real exe, so this only detects gross mismatch.
    if proc_read("/proc/%d/cmdline" % pid).split(b"\0", 1)[0] != (root + "/bin/witness").encode("utf-8"):
        raise SystemExit(78)
    # Start ticks must be a live, non-zombie process record. Pid-reuse identity
    # against the spawn-time value is enforced by the runtime preflight.
    raw_stat = proc_read("/proc/%d/stat" % pid)
    stat_fields = raw_stat.rsplit(b") ", 1)[1].split()
    if int(stat_fields[19]) <= 0 or stat_fields[0] == b"Z":
        raise SystemExit(78)
    if proof["socket"] != root + "/witness.sock":
        raise SystemExit(78)
    socket = os.stat(proof["socket"], follow_symlinks=False)
    if not (stat.S_ISSOCK(socket.st_mode) and socket.st_uid == 1000 and stat.S_IMODE(socket.st_mode) == 0o600):
        raise SystemExit(78)
    required = {"witness", "browser_postgres", "membership_postgres", "trial_postgres",
                "directory_postgres", "public_native_ledger", "public_collector_postgres",
                "avatar_candidates_postgres", "postgres_store", "timeline_window_postgres", "archive_adapters"}
    fd, _ = checked_file(root + "/evidence/binaries.sha256", 0o600, 16384)
    with os.fdopen(fd, "r", encoding="ascii") as stream:
        manifest = stream.read(16385)
    seen = set()
    for line in manifest.splitlines():
        digest, separator, path = line.partition("  ")
        if (not separator or len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest)
                or os.path.dirname(path) != root + "/bin" or path in seen):
            raise SystemExit(78)
        seen.add(path)
        fd, _ = checked_file(path, 0o500)
        checksum = hashlib.sha256()
        with os.fdopen(fd, "rb") as stream:
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                checksum.update(block)
        if checksum.hexdigest() != digest:
            raise SystemExit(78)
    if not {root + "/bin/" + name for name in required}.issubset(seen):
        raise SystemExit(78)


try:
    main()
except Exception as error:
    # Only the exception class name leaves the process; never its message or arguments.
    sys.stdout.write("fixture_error=admission_python_exception type=%s\n" % type(error).__name__)
    sys.stdout.flush()
    raise SystemExit(79)
PY
namespace_admitted=true
policy_admitted=true
minimum_free_kib=$(((runtime_floor_mib + headroom_mib) * 1024))
capacity_check
[[ $(sha256sum "$source_root/source.manifest" | cut -d' ' -f1) == "$snapshot" ]]
(cd "$source_root" && sha256sum --check --status source.manifest)
pg_exe=$(realpath -e "$pg/postgres")
bao_exe=$(realpath -e "$bao")
[[ -x "$pg_exe" && -x "$bao_exe" ]]
printf 'fixture_artifacts=verified\n'

phase=namespace_setup
mount --make-rprivate /
ip link set lo up
mount -t sysfs -o ro,nosuid,nodev,noexec sysfs /sys
[[ $(ls /sys/class/net) == lo && -z $(ip route show) ]]
[[ -z $(ip -6 route show | grep -v 'dev lo' || true) ]]
mkdir -m 700 "$root/socket" "$root/secrets" "$root/tmp"
mount -t tmpfs -o size=8m,mode=0700,nosuid,nodev,noexec tmpfs "$root/secrets"
secret_mounted=true
export HOME="$root" TMPDIR="$root/tmp" SLACKLOGGER_MODE=d0
export SLACKLOGGER_AUTH_TEST_ROOT="$root"
export SLACKLOGGER_AUTH_TEST_PG_TDE_VERSION=2.2 SLACKLOGGER_AUTH_TEST_VECTOR_VERSION=0.8.6

phase=synthetic_bao
capacity_check
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj '/CN=synthetic-public-fixture' \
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
# Keep the provider available while the owned PG shuts down after monitor TERM.
# Only this driver's PID/startticks/exe-checked trap signals this private session.
# Defer signals only through fork/birth capture, so cleanup never waits on an
# independent live child whose startticks were not recorded yet.
pending_start_signal=0
trap 'pending_start_signal=130' INT
trap 'pending_start_signal=143' TERM
setsid "$bao" server -config="$root/secrets/bao.hcl" >/dev/null 2>&1 &
bao_pid=$!
bao_ticks=$(ticks "$bao_pid" || true)
trap 'failure_phase=${failure_phase:-$phase}; exit 130' INT
trap 'failure_phase=${failure_phase:-$phase}; exit 143' TERM
[[ "$pending_start_signal" == 0 ]] || exit "$pending_start_signal"
[[ "$bao_ticks" =~ ^[1-9][0-9]*$ ]]
# Exec can race with fork. Record only a verified owned executable, before any
# provider initialization, and never signal a reused PID on the startup path.
for _ in {1..20}; do
    owned_process "$bao_pid" "$bao_ticks" "$bao_exe" && break
    [[ $(ticks "$bao_pid" || true) == "$bao_ticks" ]] || break
    sleep 0.05
done
owned_process "$bao_pid" "$bao_ticks" "$bao_exe"
write_safe_marker process bao 1 "$bao_pid" "$bao_ticks" "$bao_exe"
curl_args=(--silent --show-error --noproxy '*' --connect-timeout 2 --max-time 10 --cacert "$root/secrets/tls.crt")
ready=false
for _ in {1..100}; do
    if curl "${curl_args[@]}" --fail 'https://127.0.0.1:18200/v1/sys/init' >/dev/null 2>&1; then ready=true; break; fi
    owned_process "$bao_pid" "$bao_ticks" "$bao_exe" || break
    sleep 0.1
done
$ready
owned_process "$bao_pid" "$bao_ticks" "$bao_exe"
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
capacity_check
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
postgres_start
psql() {
    "$pg/psql" -X -w -qAt -v ON_ERROR_STOP=1 -v VERBOSITY=sqlstate \
        -h "$root/socket" -p "$pg_port" -U fixture_bootstrap "$@" 2>&1 | awk '
        /(^|: )(ERROR|FATAL):[[:space:]]+[A-Z0-9]{5}$/ { print "fixture_sqlstate=" $NF }
    '
}
phase=tde_provider
psql -d postgres <<EOF
CREATE EXTENSION pg_tde;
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
CREATE ROLE slacklogger_app NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE NOREPLICATION;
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
SQL
cat >> "$root/pgdata/postgresql.conf" <<EOF
default_table_access_method = 'tde_heap'
pg_tde.enforce_encryption = on
pg_tde.wal_encrypt = on
EOF
phase=encrypted_postgres_restart
postgres_stop
postgres_start
phase=database_profiles
for db in slacklogger_auth_m2_r1 slacklogger_membership_r1 slacklogger_trial_r1 slacklogger_directory_r1 slacklogger_rollout_r1; do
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
jq -n --arg root "$root" '{socket_dir:($root+"/socket"),data_dir:($root+"/pgdata"),database:"slacklogger_rollout_r1",owner_user:"slacklogger_rollout_owner"}' > "$root/rollout.json"
export SLACKLOGGER_ROLLOUT_SYNTHETIC=1 SLACKLOGGER_ROLLOUT_FIXTURE="$root/rollout.json"
cd "$source_root"

run_suite() {
    # Optional third argument "rollout": the same exact one-test filter, reported as
    # rollout_diag instead of a second fixture_suite_exit (the producer lists one per binary).
    local suite=$1 test_name=$2 report=${3-suite}
    local -a statuses
    phase=$suite
    capacity_check
    printf 'fixture_suite=%s\n' "$suite"
    # BEGIN SAFE_LIBTEST_FILTER: exact one-test aggregate; zero ignored/measured.
    if timeout --foreground --signal=TERM --kill-after=10s 300s "$binary_root/$suite" --ignored --exact "$test_name" --test-threads=1 --nocapture 2>&1 | awk '
        length($0) > 256 { next }
        /^test result: (ok|FAILED)\. [0-9]+ passed; [0-9]+ failed; [0-9]+ ignored; [0-9]+ measured; [0-9]+ filtered out; finished in [0-9.]+s$/ {
            summaries++
            print
            if ($3 == "ok." && $4 == 1 && $6 == 0 && $8 == 0 && $10 == 0) valid++
            next
        }
        /^fixture_migration_sqlstate=([A-Z0-9]{5}|unknown)$/ { print; next }
        /^fixture_http_failure route=[a-z_]+ expected=[0-9]+ actual=[0-9]+$/ { print; next }
        /^directory_diag mutation=[0-6] result=(Ok|StaleAttempt|Unavailable|Configuration|ScopeRejected|Incomplete|RateLimited|Deferred|Blocked)$/ ||
        /^directory_diag_commit mutation=[0-6] result=(Ok|StaleAttempt|Unavailable|Configuration|ScopeRejected|Incomplete|RateLimited|Deferred|Blocked)$/ ||
        /^directory_diag_validate mutation=[0-6] ok=(true|false)$/ { print; next }
        /^rollout_diag step=[a-z0-9_]{1,40} ok=(true|false)$/ { print; next }
        /^rollout_diag_sql step=[a-z0-9_]{1,40} sqlstate=([A-Z0-9]{5}|none) rc=(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9][0-9]|[0-9])$/ { print; next }
        /^thread .* panicked at [a-zA-Z0-9_\/.:-]+:$/ { sub(/^.* panicked at /,"failure_location="); print }
        END { if (summaries != 1 || valid != 1) exit 42 }
    '; then
        statuses=( "${PIPESTATUS[@]}" )
    else
        statuses=( "${PIPESTATUS[@]}" )
    fi
    # END SAFE_LIBTEST_FILTER
    if [[ $report == rollout ]]; then
        if [[ "${statuses[0]}" == 0 && "${statuses[1]}" == 0 ]]; then
            printf 'rollout_diag step=rust_suite ok=true\n'
        else
            printf 'rollout_diag step=rust_suite ok=false\n'
        fi
    else
        printf 'fixture_suite_exit suite=%s harness=%s aggregate=%s\n' "$suite" "${statuses[0]}" "${statuses[1]}"
    fi
    if [[ "${statuses[0]}" != 0 || "${statuses[1]}" != 0 ]]; then
        suite_failed=true
        failure_phase=${failure_phase:-$phase}
    fi
    capacity_check
}
run_suite browser_postgres signed_oidc_postgres_browser_isolation_and_revocation
run_suite membership_postgres complete_membership_publication_api_isolation_and_fencing
run_suite trial_postgres trial_provisioning_atomicity_revocation_and_runtime_privileges
run_suite directory_postgres directory_registration_freshness_revocation_and_role_boundaries
if $suite_failed; then exit 1; fi

# Owner rollout 15 -> 19 on the separate synthetic rollout DB. The Rust test seeds its 15-era
# state (including one enabled, collecting existing channel), migrates it, and leaves it
# committed. The generated owner SQL is rehearsed with psql on that DB, covering both the
# new-row path and the existing-row path. Inputs are synthetic (tests/owner-sql/
# synthetic_rollout.py); no production DB, Slack or network is used, and psql output is
# dropped except sqlstate.
run_suite directory_postgres migration_rollout_from_15_to_19_with_owner_sql_boundaries rollout
if $suite_failed; then exit 1; fi
phase=owner_sql_rollout
rollout_db=slacklogger_rollout_r1
rollout_owner=slacklogger_rollout_owner
owner_sql_root="$root/owner-sql"
rollout_failed=false
rollout_count_sql='SELECT (SELECT count(*) FROM channels),(SELECT count(*) FROM collection_targets),(SELECT count(*) FROM memberships),(SELECT count(*) FROM membership_sync_state),(SELECT count(*) FROM channel_grants),(SELECT count(*) FROM workspace_directory_targets),(SELECT count(*) FROM sessions),(SELECT count(*) FROM public_collection_target_admissions)'
rollout_step() {
    # $1 fixed step identifier, $2 true|false. Nothing else is printed.
    printf 'rollout_diag step=%s ok=%s\n' "$1" "$2"
    [[ "$2" == true ]] || rollout_failed=true
}
owner_sql_query() {
    "$pg/psql" -X -w -qAt -F'|' -v ON_ERROR_STOP=1 -h "$root/socket" -p "$pg_port" \
        -U "$rollout_owner" -d "$rollout_db" -c "$1" 2>/dev/null
}
owner_sql_counts() {
    owner_sql_query "$rollout_count_sql"
}
existing_digest() {
    # Requires ex_uuid, which is validated as a canonical UUID before this runs.
    owner_sql_query "SELECT md5(coalesce(string_agg(concat_ws('|', c.id, c.slack_channel_id, c.name,
        c.kind, c.archived, c.collected, t.approved_scope, t.enabled, t.checked_at), ';' ORDER BY c.id), ''))
        FROM channels AS c LEFT JOIN collection_targets AS t
          ON t.workspace_id = c.workspace_id AND t.channel_id = c.id
        WHERE c.id = '$ex_uuid'"
}
owner_sql_state=
owner_sql_run() {
    # $1 generated directory, $2 dry.sql or apply.sql, $3 fixed step identifier. psql runs from
    # $1, so \i and the relative \copy names resolve there. Its output is kept out of the log:
    # only fixed forms are printed (fixture_sqlstate=, rollout_diag_sql). Sets owner_sql_state.
    local dir=$1 file=$2 step=$3 rc=0 out
    out=$( (cd "$dir" && "$pg/psql" -X -w -q -v ON_ERROR_STOP=1 -v VERBOSITY=sqlstate \
        -h "$root/socket" -p "$pg_port" -U "$rollout_owner" -d "$rollout_db" \
        -f "$file") 2>&1 ) || rc=$?
    owner_sql_state=$(printf '%s\n' "$out" | awk '
        /(^|: )(ERROR|FATAL):[[:space:]]+[A-Z0-9]{5}$/ && !found { print $NF; found = 1 }
    ')
    printf '%s\n' "$out" | awk '
        /(^|: )(ERROR|FATAL):[[:space:]]+[A-Z0-9]{5}$/ { print "fixture_sqlstate=" $NF }
    '
    if [[ $rc != 0 ]]; then
        printf 'rollout_diag_sql step=%s sqlstate=%s rc=%s\n' "$step" "${owner_sql_state:-none}" "$rc"
    fi
    return "$rc"
}
owner_sql_generate() {
    # $1 variant. The existing row values are the ones read back from the database.
    python3 -I -B "$source_root/tests/owner-sql/synthetic_rollout.py" --root "$owner_sql_root" \
        --variant "$1" --existing-uuid "$ex_uuid" --existing-slack "$ex_slack" >/dev/null
}
counts_delta_ok() {
    # $1 before, $2 after, $3 expected growth of channels and collection_targets. Boundary
    # counts (memberships, membership_sync_state, channel_grants, directory targets,
    # sessions, admissions) must be identical.
    local -a before after
    local i
    IFS='|' read -r -a before <<< "$1"
    IFS='|' read -r -a after <<< "$2"
    [[ ${#before[@]} == 8 && ${#after[@]} == 8 ]] || return 1
    [[ $((after[0] - before[0])) == "$3" && $((after[1] - before[1])) == "$3" ]] || return 1
    for i in 2 3 4 5 6 7; do
        [[ ${after[i]} == "${before[i]}" ]] || return 1
    done
}
expect_abort() {
    # $1 fixed step identifier, $2 generated directory, $3 dry.sql|apply.sql, $4 counts that must
    # remain. Passes only when psql stops with P0001 (a RAISE in the generated SQL) and the counts
    # are unchanged.
    local st=0 ok=false
    owner_sql_run "$2" "$3" "$1" || st=$?
    if [[ $st != 0 && $owner_sql_state == P0001 ]] &&
        [[ -n $4 && "$(owner_sql_counts)" == "$4" ]]; then
        ok=true
    fi
    rollout_step "$1" "$ok"
}
mkdir -m 0700 "$owner_sql_root"
ex_uuid= ex_slack=
existing_row=$(owner_sql_query "SELECT c.id, c.slack_channel_id FROM channels AS c
    JOIN collection_targets AS t ON t.workspace_id = c.workspace_id AND t.channel_id = c.id
    WHERE t.enabled AND t.approved_scope = 'messages' AND c.collected") || existing_row=
if [[ "$existing_row" =~ ^([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\|(C[A-Z0-9]{8,31})$ ]]; then
    ex_uuid=${BASH_REMATCH[1]}
    ex_slack=${BASH_REMATCH[2]}
    rollout_step owner_existing_row_read true
else
    rollout_step owner_existing_row_read false
fi
if [[ -n $ex_uuid ]]; then
    c0=$(owner_sql_counts) || c0=
    d0=$(existing_digest) || d0=
    # (f) --existing-ids omitted: the enabled existing row is staged as new and must abort.
    if owner_sql_generate missing-existing; then
        rollout_step owner_missing_generate true
        expect_abort owner_missing_dry_aborts "$owner_sql_root/missing-existing-out" dry.sql "$c0"
        expect_abort owner_missing_apply_aborts "$owner_sql_root/missing-existing-out" apply.sql "$c0"
    else
        rollout_step owner_missing_generate false
    fi
    # (a)-(d) --existing-ids names the existing row: dry rolls back, apply adds 139 new rows and
    # leaves the existing row unchanged, and a repeat apply adds nothing.
    if owner_sql_generate existing; then
        rollout_step owner_existing_generate true
        c0=$(owner_sql_counts) || c0=
        dry_ok=false
        if owner_sql_run "$owner_sql_root/existing-out" dry.sql owner_existing_dry_rollback &&
            [[ -n $c0 && "$(owner_sql_counts)" == "$c0" && "$(existing_digest)" == "$d0" ]]; then
            dry_ok=true
        fi
        rollout_step owner_existing_dry_rollback "$dry_ok"
        apply_ok=false
        if owner_sql_run "$owner_sql_root/existing-out" apply.sql owner_existing_apply_adds_139 &&
            c1=$(owner_sql_counts) && counts_delta_ok "$c0" "$c1" 139; then
            apply_ok=true
        fi
        rollout_step owner_existing_apply_adds_139 "$apply_ok"
        same_ok=false
        if [[ $apply_ok == true && "$(existing_digest)" == "$d0" ]]; then
            same_ok=true
        fi
        rollout_step owner_existing_row_same "$same_ok"
        reapply_ok=false
        if [[ $apply_ok == true ]] && owner_sql_run "$owner_sql_root/existing-out" apply.sql owner_existing_reapply_idempotent &&
            c2=$(owner_sql_counts) && counts_delta_ok "$c1" "$c2" 0 && [[ "$(existing_digest)" == "$d0" ]]; then
            reapply_ok=true
        fi
        rollout_step owner_existing_reapply_idempotent "$reapply_ok"
        # (e) same existing ID, but the plan gives it a different channel UUID: must abort.
        if owner_sql_generate existing-mismatch; then
            rollout_step owner_existmis_generate true
            expect_abort owner_existmis_dry_aborts "$owner_sql_root/existing-mismatch-out" dry.sql "${c2:-}"
            expect_abort owner_existmis_apply_aborts "$owner_sql_root/existing-mismatch-out" apply.sql "${c2:-}"
        else
            rollout_step owner_existmis_generate false
        fi
    else
        rollout_step owner_existing_generate false
    fi
    # (e) new channel UUIDs moved (no existing row in this scope): must abort.
    if owner_sql_generate id-mismatch; then
        rollout_step owner_idmis_generate true
        expect_abort owner_idmis_dry_aborts "$owner_sql_root/id-mismatch-out" dry.sql "${c2:-}"
        expect_abort owner_idmis_apply_aborts "$owner_sql_root/id-mismatch-out" apply.sql "${c2:-}"
    else
        rollout_step owner_idmis_generate false
    fi
else
    rollout_step owner_missing_generate false
    rollout_step owner_existing_generate false
    rollout_step owner_idmis_generate false
fi
if [[ $rollout_failed == true ]]; then
    suite_failed=true
    failure_phase=${failure_phase:-$phase}
fi
capacity_check
if $suite_failed; then exit 1; fi

# Reuse only this owned cluster, retaining the four DBs. initdb's host-reject
# entries would precede an appended trust rule, so preserve and replace only its
# fresh HBA. No production cluster, role, listener, service or policy is changed.
phase=isolated_public_listener
postgres_stop
cp --no-clobber "$root/pgdata/pg_hba.conf" "$root/evidence/pg-hba-unix.conf"
cat > "$root/pgdata/pg_hba.conf" <<'HBA'
local all all trust
host slacklogger_tde_test slacklogger_owner 127.0.0.1/32 trust
host slacklogger_tde_test slacklogger_app 127.0.0.1/32 trust
host slacklogger_tde_test slacklogger_budget_test 127.0.0.1/32 trust
host all all 0.0.0.0/0 reject
host all all ::/0 reject
HBA
cat >> "$root/pgdata/postgresql.conf" <<'EOF'
listen_addresses = '127.0.0.1'
port = 55435
EOF
pg_port=55435
postgres_start
phase=public_database_profile
psql -d postgres <<'SQL'
CREATE ROLE slacklogger_owner LOGIN SUPERUSER;
CREATE ROLE slacklogger_budget_test LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE NOREPLICATION;
ALTER ROLE slacklogger_app LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE NOREPLICATION;
CREATE DATABASE slacklogger_tde_test OWNER slacklogger_owner TEMPLATE template0;
SQL
psql -d slacklogger_tde_test <<'SQL'
CREATE EXTENSION pg_tde;
CREATE EXTENSION vector;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA public FROM PUBLIC;
DO $$ BEGIN
    IF current_setting('server_version_num')::int NOT BETWEEN 170000 AND 179999
       OR current_setting('listen_addresses') <> '127.0.0.1'
       OR current_setting('port') <> '55435'
       OR current_setting('default_table_access_method') <> 'tde_heap'
       OR current_setting('pg_tde.enforce_encryption') <> 'on'
       OR current_setting('pg_tde.wal_encrypt') <> 'on'
       OR NOT EXISTS (SELECT 1 FROM pg_extension WHERE extname='pg_tde' AND extversion='2.2')
       OR NOT EXISTS (SELECT 1 FROM pg_extension WHERE extname='vector' AND extversion='0.8.6')
       OR EXISTS (SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
           WHERE n.nspname='public' AND c.relkind IN ('r','p','f','m','v','S')) THEN
        RAISE EXCEPTION 'synthetic_public_profile_rejected';
    END IF;
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname IN ('slacklogger_app','slacklogger_budget_test')
           AND (rolsuper OR rolbypassrls OR rolcreatedb OR rolcreaterole OR rolreplication OR NOT rolcanlogin))
       OR pg_has_role('slacklogger_app','slacklogger_owner','MEMBER')
       OR pg_has_role('slacklogger_budget_test','slacklogger_owner','MEMBER')
       OR pg_has_role('slacklogger_budget_test','slacklogger_app','MEMBER') THEN
        RAISE EXCEPTION 'synthetic_public_roles_rejected';
    END IF;
END $$;
SQL
# No production URLs/passwords are read. These synthetic loopback-only values are
# created only after namespace admission; they are never echoed or persisted.
export TEST_DATABASE_URL='postgresql://slacklogger_owner@127.0.0.1:55435/slacklogger_tde_test?sslmode=disable'
export TEST_APP_DATABASE_URL='postgresql://slacklogger_app@127.0.0.1:55435/slacklogger_tde_test?sslmode=disable'
export SLACKLOGGER_D0_ISOLATED_LEDGER_TEST=1
run_suite public_native_ledger public_native_two_channels_partial_resume_atomic_failure_and_metadata_race
if $suite_failed; then exit 1; fi

# Reuse the ledger's migrated synthetic DB and the same nonowner app. The pinned
# test owns its minimum/negative-case grants and retains all checkpoint/data rows.
export SLACKLOGGER_D0_ISOLATED_PUBLIC_COLLECTOR_TEST=1
run_suite public_collector_postgres public_targets_keep_separate_checkpoints_and_reject_retired_or_stale_writers
if $suite_failed; then exit 1; fi
unset SLACKLOGGER_D0_ISOLATED_PUBLIC_COLLECTOR_TEST

# Avatar candidate rules and mention-name resolution: same isolated DB, after the
# collector (which leaves its rows in place). Neither test resets the budget table,
# which the budget step below requires to be empty.
export SLACKLOGGER_D0_ISOLATED_AVATAR_CANDIDATES_TEST=1
run_suite avatar_candidates_postgres workspace_candidate_rules_follow_the_version_three_policy
if $suite_failed; then exit 1; fi
unset SLACKLOGGER_D0_ISOLATED_AVATAR_CANDIDATES_TEST
export SLACKLOGGER_D0_ISOLATED_USER_NAMES_TEST=1
run_suite postgres_store postgres_user_names_come_only_from_authorized_references_with_priority
if $suite_failed; then exit 1; fi
unset SLACKLOGGER_D0_ISOLATED_USER_NAMES_TEST

# Timeline recent-window query: same isolated DB, after the avatar and user-name suites.
# It seeds only its own synthetic workspace/channel/principal rows, never resets tables and
# never writes the budget table, so the empty-budget precondition below still holds.
export SLACKLOGGER_D0_ISOLATED_TIMELINE_WINDOW_TEST=1
run_suite timeline_window_postgres isolated_timeline_window_boundary_contract
if $suite_failed; then exit 1; fi
unset SLACKLOGGER_D0_ISOLATED_TIMELINE_WINDOW_TEST

# Ledger applies the pinned complete migration set (including budget/admissions)
# in an unseeded DB. Keep all its rows; budget requires ONLY an empty budget table.
phase=budget_minimum_grants
psql -d slacklogger_tde_test <<'SQL'
DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_extension WHERE extname='pg_tde' AND extversion='2.2')
       OR EXISTS (SELECT 1 FROM slack_method_budget) THEN
        RAISE EXCEPTION 'synthetic_budget_profile_rejected';
    END IF;
END $$;
GRANT USAGE ON SCHEMA public TO slacklogger_budget_test;
GRANT SELECT(id,slack_team_id,state) ON workspaces TO slacklogger_budget_test;
GRANT SELECT(workspace_id,source_team_id,method,next_allowed_at,blocked)
    ON slack_method_budget TO slacklogger_budget_test;
GRANT INSERT(workspace_id,source_team_id,method,next_allowed_at)
    ON slack_method_budget TO slacklogger_budget_test;
GRANT UPDATE(next_allowed_at,blocked) ON slack_method_budget TO slacklogger_budget_test;
SQL
export SLACKLOGGER_D0_ISOLATED_BUDGET_TEST=1
export SLACKLOGGER_BUDGET_TEST_WORKER_URL='postgresql://slacklogger_budget_test@127.0.0.1:55435/slacklogger_tde_test?sslmode=disable'
run_suite archive_adapters slack_budget::tests::postgres_shared_budget_concurrency_restart_deadlines_and_minimum_grants
if $suite_failed; then exit 1; fi
unset TEST_DATABASE_URL TEST_APP_DATABASE_URL SLACKLOGGER_BUDGET_TEST_WORKER_URL

phase=final_integrity
(cd "$source_root" && sha256sum --check --status source.manifest)
sha256sum --check --status "$root/evidence/binaries.sha256"
capacity_check
success=true
