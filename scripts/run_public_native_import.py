#!/usr/bin/env python3
"""Sequential runner for `slacklogger ledger-import-public` (WSL, run after separate approval).

Runs ONE original unit at a time, in batch order then unit_index order. Stops at the first
non-zero exit, timeout or irregular status, and never starts the next unit. Resume reuses the
same runtime attempt IDs; completed units are skipped from the batch status summary.

Input: a verified bundle written by prepare-public-native.py --verify-originals. Its
checksums.json is pinned by --checksums-sha256 (one independent pin for every artifact in the
bundle). The frozen plan is pinned by --plan-sha256. --observed-at must be the same value on
every run of the same attempt; the caller records it privately.

Secrets: DATABASE_URL and CURSOR_SIGNING_KEY are read from the inherited environment only. It is never put in argv,
printed, or stored. Child processes receive an allowlisted environment (no Slack variables), and
only the ledger-status-public and ledger-import-public subcommands. Child stderr is reduced to one fixed diagnostic code from a closed list of known static messages.
Child stdout is parsed for the fixed status and import lines only. Reports contain counts,
indices, exit codes and attempt IDs, never bodies, original paths or connection data.

Exit codes: 0 complete (verified by status), 1 stopped (child failure, timeout, irregular status),
2 inputs rejected before any unit ran.
"""
import argparse
from datetime import datetime
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import uuid

_PREPARE_SPEC = importlib.util.spec_from_file_location(
    'public_native_prepare', Path(__file__).resolve().parent / 'prepare-public-native.py')
prep = importlib.util.module_from_spec(_PREPARE_SPEC)
_PREPARE_SPEC.loader.exec_module(prep)

Rejected = prep.Rejected
require = prep.require

REPOSITORY = Path(__file__).resolve().parent.parent
MODE = 'production-public-import'
WAVE_REFERENCES = prep.MAX_REFS
ENV_ALLOWLIST = ('PATH', 'HOME', 'LANG', 'LC_ALL', 'TZ', 'TMPDIR')
STATUS_PREFIX = 'ledger-status-public: '
IMPORT_LINE = re.compile(r'^ledger-import-public: committed=(true|false) unit_complete=(true|false) '
                         r'records=(\d+) units_run=1$', re.MULTILINE)
STATUS_FIELDS = ['observations', 'success', 'duplicate_skip', 'held', 'failed', 'planned', 'unprocessed',
                 'unregistered', 'receipted_complete_units', 'receipted_partial_units', 'failed_units',
                 'planned_units', 'unprocessed_units', 'complete']


class Stop(Exception):
    """A unit or batch did not complete. The run stops; nothing after it is attempted."""

    def __init__(self, reason, batch=None, unit=None, attempt=None, exit_code=None):
        super().__init__(reason)
        self.reason = reason
        self.batch = batch
        self.unit = unit
        self.attempt = attempt
        self.exit_code = exit_code


class Batch:
    def __init__(self, index, wave_path, wave_sha, reference, manifest, manifest_sha, pin, pin_sha,
                 locators, locators_sha, batch_id, units):
        self.index = index
        self.wave_path = wave_path
        self.wave_sha = wave_sha
        self.reference = reference
        self.manifest = manifest
        self.manifest_sha = manifest_sha
        self.pin = pin
        self.pin_sha = pin_sha
        self.locators = locators
        self.locators_sha = locators_sha
        self.batch_id = batch_id
        self.units = units  # list of (unit_index, attempt_id)


class Context:
    def __init__(self, args, env):
        self.binary = str(args.slacklogger)
        self.plan = str(args.plan)
        self.plan_sha = args.plan_sha256
        self.roots = None
        self.roots_sha = None
        self.observed_at = args.observed_at
        self.env = env
        self.command_timeout = args.command_timeout_seconds
        self.status_timeout = args.status_timeout_seconds
        self.deadline = time.monotonic() + args.run_timeout_seconds
        self.batches = []
        self.accept_held = args.accept_held_units


def canonical_uuid(value):
    try:
        parsed = uuid.UUID(value)
    except (ValueError, TypeError, AttributeError):
        return False
    return parsed.int != 0 and str(parsed) == value


def validate_observed_at(value):
    try:
        parsed = datetime.fromisoformat(value.replace('Z', '+00:00'))
    except (ValueError, AttributeError):
        raise Rejected('observed_at_invalid')
    require(parsed.utcoffset() is not None and parsed.utcoffset().total_seconds() == 0, 'observed_at_not_utc')


def child_environment(environ):
    require(bool(environ.get('DATABASE_URL')), 'database_url_missing')
    require(bool(environ.get('CURSOR_SIGNING_KEY')), 'cursor_signing_key_missing')
    env = {key: environ[key] for key in ENV_ALLOWLIST if key in environ}
    env['DATABASE_URL'] = environ['DATABASE_URL']
    env['CURSOR_SIGNING_KEY'] = environ['CURSOR_SIGNING_KEY']
    env['SLACKLOGGER_MODE'] = MODE
    return env


def load_bundle(bundle, checksums_sha, plan_sha):
    bundle = Path(bundle)
    require(bundle.is_absolute() and bundle.resolve(strict=True) == bundle, 'bundle_path_noncanonical')
    require(not bundle.is_relative_to(REPOSITORY), 'bundle_inside_checkout')
    checksums_bytes = prep.read_file(bundle / 'checksums.json', prep.METADATA_LIMIT, True)
    require(prep.hex_sha(checksums_sha) and prep.sha(checksums_bytes) == checksums_sha,
            'checksums_pin_mismatch')
    checksums = prep.parse_json(checksums_bytes)
    require(isinstance(checksums, dict) and all(prep.hex_sha(v) for v in checksums.values()), 'checksums_invalid')

    def artifact(name):
        require(name in checksums and Path(name).name == name, 'artifact_missing_from_checksums')
        data = prep.read_file(bundle / name, prep.METADATA_LIMIT, True)
        require(prep.sha(data) == checksums[name], 'artifact_checksum_mismatch')
        return data

    runtime = prep.parse_json(artifact('runtime-metadata.json'))
    require(runtime.get('revision') == 'public-native-runtime-metadata-v1'
            and runtime.get('runtime_admission_pending') is True
            and isinstance(runtime.get('batches'), list) and runtime['batches'], 'runtime_metadata_invalid')
    artifact('roots.json')
    context_roots = (str(bundle / 'roots.json'), checksums['roots.json'])
    waves = {}
    batches = []
    for position, item in enumerate(runtime['batches'], 1):
        require(isinstance(item, dict) and canonical_uuid(item.get('batch_id', '')), 'runtime_batch_invalid')
        wave_number = (position - 1) // WAVE_REFERENCES + 1
        reference = (position - 1) % WAVE_REFERENCES + 1
        wave_name = f'wave-{wave_number:04d}.json'
        if wave_name not in waves:
            wave_data = artifact(wave_name)
            wave = prep.parse_json(wave_data)
            require(wave.get('revision') == 'public-native-import-wave-v1'
                    and wave.get('collection_plan_sha256') == plan_sha, 'wave_plan_mismatch')
            waves[wave_name] = (wave, checksums[wave_name])
        wave, wave_sha = waves[wave_name]
        require(reference <= len(wave['batches']), 'wave_reference_missing')
        ref = wave['batches'][reference - 1]
        manifest_name, pin_name, locators_name = item['manifest'], item['pin'], item['locators']
        for name in [manifest_name, pin_name, locators_name]:
            artifact(name)
        require(ref.get('reference_index') == reference and ref.get('batch_id') == item['batch_id']
                and ref.get('manifest_sha256') == checksums[manifest_name]
                and ref.get('pin_sha256') == checksums[pin_name]
                and ref.get('locators_sha256') == checksums[locators_name], 'wave_runtime_mismatch')
        units = []
        for expected, unit in enumerate(item['units'], 1):
            require(unit.get('unit_index') == expected and canonical_uuid(unit.get('attempt_id', '')),
                    'runtime_unit_invalid')
            units.append((expected, unit['attempt_id']))
        require(len(units) == ref.get('unit_count'), 'unit_count_mismatch')
        batches.append(Batch(position, str(bundle / wave_name), wave_sha, reference,
                             str(bundle / manifest_name), checksums[manifest_name],
                             str(bundle / pin_name), checksums[pin_name],
                             str(bundle / locators_name), checksums[locators_name],
                             item['batch_id'], units))
    return batches, context_roots


def common_arguments(context, batch):
    roots, roots_sha = context.roots
    return ['--plan', context.plan, '--plan-sha256', context.plan_sha,
            '--wave', batch.wave_path, '--wave-sha256', batch.wave_sha, '--reference-index', str(batch.reference),
            '--manifest', batch.manifest, '--manifest-sha256', batch.manifest_sha,
            '--pin', batch.pin, '--pin-sha256', batch.pin_sha,
            '--locators', batch.locators, '--locators-sha256', batch.locators_sha,
            '--roots', str(roots), '--roots-sha256', roots_sha]


# Closed list of the child's static error messages. Anything else is reported as 'other'; raw
# stderr is never stored or printed.
DIAGNOSTICS = (
    ('public native import admission rejected', 'admission_rejected'),
    ('another bounded public import unit is active', 'unit_lock_busy'),
    ('public ledger unit failed', 'ledger_unit_failed'),
    ('unit receipt may be committed', 'receipt_may_be_committed'),
    ('public unit receipt is partial', 'receipt_partial'),
    ('database operation failed', 'database_failed'),
)
LAST_DIAGNOSTIC = ['none']


def classify_stderr(raw):
    text = raw.decode('utf-8', 'replace')
    for phrase, code in DIAGNOSTICS:
        if phrase in text:
            return code
    return 'other' if text.strip() else 'none'


def run_child(context, subcommand, arguments, timeout):
    require(timeout >= 1, 'timeout_invalid')
    LAST_DIAGNOSTIC[0] = 'none'
    try:
        result = subprocess.run([context.binary, subcommand, *arguments], env=context.env,
                                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                timeout=timeout, check=False)
    except subprocess.TimeoutExpired:
        return None, ''
    LAST_DIAGNOSTIC[0] = classify_stderr(result.stderr)
    return result.returncode, result.stdout.decode('utf-8', 'replace')


def remaining(context):
    left = context.deadline - time.monotonic()
    if left <= 0:
        raise Stop('run_deadline_exceeded')
    return left


def batch_status(context, batch):
    code, out = run_child(context, 'ledger-status-public', common_arguments(context, batch),
                          min(context.status_timeout, remaining(context)))
    if code is None:
        raise Stop('status_timeout', batch.index)
    line = next((l for l in out.splitlines() if l.startswith(STATUS_PREFIX)), None)
    if line is None:
        raise Stop('status_unparsed', batch.index, exit_code=code)
    try:
        summary = json.loads(line[len(STATUS_PREFIX):])
    except ValueError:
        raise Stop('status_unparsed', batch.index, exit_code=code)
    if not isinstance(summary, dict) or any(field not in summary for field in STATUS_FIELDS):
        raise Stop('status_unparsed', batch.index, exit_code=code)
    if summary['complete'] is not (code == 0):
        raise Stop('status_inconsistent', batch.index, exit_code=code)
    return summary


def resume_point(context, batch, summary):
    if summary['complete']:
        return len(batch.units)
    if summary['failed_units'] or (summary['receipted_partial_units'] and not context.accept_held):
        # Terminal failure needs an explicit new attempt; a partial receipt needs review.
        raise Stop('status_requires_reconciliation', batch.index)
    done = summary['receipted_complete_units']
    if context.accept_held:
        # Held units keep their committed partial receipt for review and are never re-run. Runs are
        # sequential, so receipted units are the contiguous prefix. Units are registered lazily, so
        # the status counts only registered units: nothing registered may be pending.
        done += summary['receipted_partial_units']
        # A batch with no receipt yet reports every declared unit as unprocessed; that is the normal
        # start state and is handled like a plain run.
        if summary['planned_units'] or done > len(batch.units) or (done and summary['unprocessed_units']):
            raise Stop('status_irregular', batch.index)
    if not (isinstance(done, int) and 0 <= done <= len(batch.units)):
        raise Stop('status_irregular', batch.index)
    return done


def run_unit(context, batch, unit_index, attempt):
    arguments = common_arguments(context, batch) + [
        '--unit-index', str(unit_index), '--attempt-id', attempt, '--observed-at', context.observed_at]
    code, out = run_child(context, 'ledger-import-public', arguments,
                          min(context.command_timeout, remaining(context)))
    if code is None:
        raise Stop('unit_timeout', batch.index, unit_index, attempt)
    match = IMPORT_LINE.search(out)
    if code != 0:
        # A committed partial receipt (held observations) is accepted only when explicitly allowed.
        if (context.accept_held and match is not None and match.group(1) == 'true'
                and match.group(2) == 'false' and LAST_DIAGNOSTIC[0] == 'receipt_partial'):
            return int(match.group(3)), True
        raise Stop('unit_failed', batch.index, unit_index, attempt, exit_code=code)
    if match is None or match.group(1) != 'true' or match.group(2) != 'true':
        raise Stop('unit_output_unexpected', batch.index, unit_index, attempt, exit_code=code)
    return int(match.group(3)), False


def emit(line):
    print(line, flush=True)


def run(context):
    statuses = [batch_status(context, batch) for batch in context.batches]
    total_units = sum(len(batch.units) for batch in context.batches)
    if all(summary['complete'] for summary in statuses):
        emit(f'public-native-import: already_complete batches={len(context.batches)} units={total_units}')
        return 0
    emit(f'public-native-import: start batches={len(context.batches)} units={total_units} '
         f'observed_at={context.observed_at}')
    committed = 0
    held_units = 0
    for batch, summary in zip(context.batches, statuses):
        start = resume_point(context, batch, summary)
        for unit_index, attempt in batch.units[start:]:
            records, held = run_unit(context, batch, unit_index, attempt)
            committed += 1
            held_units += held
            emit(f'public-native-import: unit_committed batch={batch.index} unit_index={unit_index} '
                 f'attempt_id={attempt} records={records} held={str(held).lower()}')
        final = batch_status(context, batch)
        if not final['complete']:
            # With held units accepted, the batch is finished once every unit has a receipt.
            receipted = final['receipted_complete_units'] + final['receipted_partial_units']
            if not (context.accept_held and receipted == len(batch.units) and not final['failed_units']
                    and not final['planned_units'] and not final['unprocessed_units']):
                raise Stop('batch_incomplete_after_units', batch.index)
            emit(f'public-native-import: batch_complete_with_held batch={batch.index} '
                 f'units={len(batch.units)} held_units={final["receipted_partial_units"]} '
                 f'held_observations={final["held"]}')
            continue
        emit(f'public-native-import: batch_complete batch={batch.index} units={len(batch.units)}')
    emit(f'public-native-import: complete batches={len(context.batches)} units_committed={committed} '
         f'held_units_this_run={held_units}')
    return 0


def status_only(context):
    complete = True
    for batch in context.batches:
        summary = batch_status(context, batch)
        complete = complete and summary['complete']
        emit(f'public-native-import: status batch={batch.index} complete={str(summary["complete"]).lower()} '
             f'receipted_complete_units={summary["receipted_complete_units"]} '
             f'units={len(batch.units)} failed_units={summary["failed_units"]} '
             f'planned_units={summary["planned_units"]}')
    return 0 if complete else 1


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--bundle', type=Path, required=True,
                        help='Verified prepare-public-native output directory (absolute, outside checkout).')
    parser.add_argument('--checksums-sha256', required=True, help='Independent pin of bundle/checksums.json.')
    parser.add_argument('--plan', type=Path, required=True)
    parser.add_argument('--plan-sha256', required=True)
    parser.add_argument('--slacklogger', type=Path, required=True,
                        help='Absolute path to the built slacklogger executable.')
    parser.add_argument('--observed-at', required=True, help='RFC3339 UTC; identical on every resume.')
    parser.add_argument('--command-timeout-seconds', type=int, default=900)
    parser.add_argument('--status-timeout-seconds', type=int, default=120)
    parser.add_argument('--run-timeout-seconds', type=int, default=14400)
    parser.add_argument('--accept-held-units', action='store_true',
                        help='Continue past units whose committed receipt is partial only because of held '
                             'observations; the held records stay in the ledger for review.')
    parser.add_argument('--status-only', action='store_true',
                        help='Read batch status only; never runs an import.')
    args = parser.parse_args(argv)
    require(1 <= args.command_timeout_seconds <= 3600 and 1 <= args.status_timeout_seconds <= 600
            and 1 <= args.run_timeout_seconds <= 86400, 'timeout_bounds')
    require(args.plan.is_absolute() and args.slacklogger.is_absolute(), 'path_not_absolute')
    require(os.access(args.slacklogger, os.X_OK) and args.slacklogger.is_file(), 'slacklogger_not_executable')
    validate_observed_at(args.observed_at)
    return args


def main(argv=None):
    try:
        args = parse_args(sys.argv[1:] if argv is None else argv)
        env = child_environment(os.environ)
        context = Context(args, env)
        plan_bytes = prep.read_file(args.plan, prep.METADATA_LIMIT, True)
        require(prep.sha(plan_bytes) == args.plan_sha256, 'plan_pin_mismatch')
        prep.validate_plan(prep.parse_json(plan_bytes))
        context.batches, context.roots = load_bundle(args.bundle, args.checksums_sha256, args.plan_sha256)
    except Rejected as error:
        print(f'public-native import rejected: {error}', file=sys.stderr)
        return 2
    except (OSError, ValueError, TypeError, KeyError, AttributeError):
        print('public-native import rejected: input_or_filesystem', file=sys.stderr)
        return 2
    try:
        return status_only(context) if args.status_only else run(context)
    except Stop as stop:
        fields = [f'reason={stop.reason}']
        if stop.batch is not None:
            fields.append(f'batch={stop.batch}')
        if stop.unit is not None:
            fields.append(f'unit_index={stop.unit}')
        if stop.attempt is not None:
            fields.append(f'attempt_id={stop.attempt}')
        if stop.exit_code is not None:
            fields.append(f'exit_code={stop.exit_code}')
            fields.append(f'child_diagnostic={LAST_DIAGNOSTIC[0]}')
        emit('public-native-import: STOPPED ' + ' '.join(fields))
        if stop.attempt is not None:
            emit('public-native-import: resume with the same bundle, pins and observed_at; '
                 'the same attempt_id is reused after DB status is checked')
        return 1


if __name__ == '__main__':
    sys.exit(main())
