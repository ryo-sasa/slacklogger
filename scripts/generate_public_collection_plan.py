#!/usr/bin/env python3
"""Offline generator for the frozen public collection plan and collector windows v2.

Standard library only. No Slack, database, SSH, WSL, Cargo or network access.
Every value that is not a fixed protocol constant must be supplied explicitly,
either as an argument or in the per-target override file. Nothing is filled in
from a default; an unspecified target field is rejected.

Inputs (each pinned by its own SHA-256 argument):
  --scope           {"slack_channel_ids": ["C...", ...]}   frozen scope, 1..512 IDs
  --channel-map     {"C...": {"channel_id": "<uuid>", "mapping_evidence_hash": "<hex64>"}}
                    keys must equal the scope IDs exactly. Optional "channel_kind": "private"
                    marks a private channel; absent means public. Only a private target gets
                    "channel_kind" in the plan, so a public-only plan keeps its exact bytes.
  --target-overrides (optional) {"targets": {"C...": {enabled, bootstrap_start,
                    observation_start, backfill}}}; keys must be scope IDs; any field
                    not overridden falls back to the matching global argument

Outputs (fresh files only, mode 0600, in an existing owner-0700 directory that is
outside this repository and reached without symlinks):
  public-collection-plan.json          PublicCollectionPlan v1
  public-collector-windows.json        PublicCollectorWindows v2
  schedule-preview.safe.json           reference phase grid, no IDs
  generation-receipt.safe.json         input/output SHA-256s and counts, no IDs

The Rust validators (PublicCollectionPlan::validate, PublicCollectorWindows::validate,
apps/slacklogger/src/public_collector_runtime.rs) remain the authority. This module
mirrors their rules and validates its own output. It does not run the Rust check; no
offline entry point exists for that yet.
"""
import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import sys
import time
import unicodedata
import uuid

REPO_ROOT = Path(__file__).resolve().parents[1]
TOOL_REVISION = 'generate-public-collection-plan-v1'
PLAN_NAME = 'public-collection-plan.json'
WINDOWS_NAME = 'public-collector-windows.json'
PREVIEW_NAME = 'schedule-preview.safe.json'
RECEIPT_NAME = 'generation-receipt.safe.json'

PLAN_VERSION = 1
WINDOWS_VERSION = 2
INTERVAL_SECONDS = 14400
PERIOD_MICROS = INTERVAL_SECONDS * 1_000_000
# 周期 48 時間の版の周期。呼び出し側が引数で指定したときだけ受ける。窓のみの移行の道具は、現行の窓と
# 移行先の窓を、それぞれの版の周期で検査する。
LEGACY_INTERVAL_SECONDS = 172800
SUPPORTED_INTERVAL_SECONDS = (INTERVAL_SECONDS, LEGACY_INTERVAL_SECONDS)
I64_MAX = 2 ** 63 - 1
MAX_TARGETS = 512
MAX_INPUT_BYTES = 2 * 1024 * 1024
MAX_METHOD_INTERVAL_MS = 3_600_000
MAX_IDENTIFIER_CHARS = 256
# SlackMethod::ALL order (crates/archive-core/src/slack_budget.rs). Values are
# positional in method_minimum_intervals_ms; they are never named in the output.
METHOD_NAMES = (
    'auth.test',
    'conversations.list',
    'conversations.info',
    'conversations.members',
    'conversations.history',
    'conversations.replies',
    'users.list',
    'users.info',
)
DATABASE_DOMAIN = 'slacklogger.ledger.database.v1'
SCOPE_KEYS = {'slack_channel_ids'}
OVERRIDE_TARGET_KEYS = {'enabled', 'bootstrap_start', 'observation_start', 'backfill'}
BACKFILL_KEYS = {'oldest', 'latest'}
CHANNEL_MAP_ENTRY_KEYS = {'channel_id', 'mapping_evidence_hash'}
# Optional per entry. Absent means public. Only 'private' changes the plan.
CHANNEL_MAP_OPTIONAL_KEYS = {'channel_kind'}
PLAN_KEYS = {'version', 'database_identity', 'db_logical_hash', 'workspace_id', 'slack_team_id', 'targets'}
PLAN_TARGET_KEYS = {'workspace_id', 'channel_id', 'slack_team_id', 'slack_channel_id', 'mapping_evidence_hash'}
# Optional. Written only for a private (is_private, is_group, is_member) channel. A public
# target omits it, so every public-only plan keeps its exact bytes and SHA-256.
PLAN_TARGET_OPTIONAL_KEYS = {'channel_kind'}
CHANNEL_KIND_PRIVATE = 'private'
CHANNEL_KINDS = {'public', CHANNEL_KIND_PRIVATE}
WINDOWS_KEYS = {
    'version', 'plan_sha256', 'workspace_slug', 'interval_seconds', 'schedule_epoch',
    'minimum_turn_gap_seconds', 'continuation_gap_seconds', 'overlap_seconds',
    'round_interval_seconds', 'max_turns_per_round', 'page_requests_per_turn',
    'turn_timeout_seconds', 'method_minimum_intervals_ms', 'targets',
}
WINDOW_TARGET_KEYS = {'channel_id', 'enabled', 'bootstrap_start', 'observation_start', 'backfill'}

_HEX64 = re.compile(r'[0-9a-f]{64}')
_SLACK_BODY = re.compile(r'[A-Z0-9]+')
_TS = re.compile(r'(0|[1-9][0-9]*)\.([0-9]{6})')
_DIGITS = re.compile(r'[0-9]+')

MISSING = object()


class Rejected(Exception):
    """Carries a short, identifier-free rejection code."""


def require(condition, code):
    if not condition:
        raise Rejected(code)


def canonical_json(value):
    return json.dumps(value, sort_keys=True, ensure_ascii=True, separators=(',', ':'),
                      allow_nan=False).encode('ascii')


def sha256_hex(data):
    return hashlib.sha256(data).hexdigest()


def database_logical_hash(identity):
    # Same formula as scripts/prepare-public-native.py and the Rust runtime.
    return sha256_hex(canonical_json([DATABASE_DOMAIN, identity]))


def encode_document(doc):
    return (json.dumps(doc, sort_keys=True, indent=2, ensure_ascii=True, allow_nan=False) + '\n').encode('ascii')


def is_hex64(value):
    return type(value) is str and _HEX64.fullmatch(value) is not None


def canonical_uuid(value):
    require(type(value) is str, 'uuid_invalid')
    try:
        parsed = uuid.UUID(value)
    except ValueError:
        raise Rejected('uuid_invalid') from None
    require(str(parsed) == value and parsed.int != 0, 'uuid_invalid')
    return value


def is_slack_id(value, prefix):
    return (type(value) is str and _SLACK_BODY.fullmatch(value) is not None
            and 9 <= len(value) <= 32 and value[0] == prefix)


def require_slack_id(value, prefix, code):
    require(is_slack_id(value, prefix), code)


def validate_workspace_slug(value):
    require(type(value) is str and 1 <= len(value) <= MAX_IDENTIFIER_CHARS, 'workspace_slug_invalid')
    require(value == value.strip() and not any(
        ch == '\0' or ch.isspace() or unicodedata.category(ch) == 'Cc' for ch in value),
        'workspace_slug_invalid')


def parse_ts(value):
    """Slack timestamp: decimal seconds without leading zeros, then exactly six digits."""
    require(type(value) is str, 'slack_ts_invalid')
    match = _TS.fullmatch(value)
    require(match is not None, 'slack_ts_invalid')
    micros = int(match.group(1)) * 1_000_000 + int(match.group(2))
    require(micros <= I64_MAX, 'slack_ts_invalid')
    return micros


def format_ts(micros):
    return f'{micros // 1_000_000}.{micros % 1_000_000:06d}'


def int_in(value, low, high, code):
    require(type(value) is int and low <= value <= high, code)


def phase_first(epoch, index, count, backfill, period_micros=PERIOD_MICROS):
    """Mirror of PhaseGrid::new: epoch + PERIOD*index/count (+ half a slot for backfill)."""
    offset = period_micros * index // count
    separation = (period_micros // count) // 2 if backfill else 0
    first = epoch + offset + separation
    require(first <= I64_MAX, 'schedule_overflow')
    return first


def _no_duplicate_keys(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, 'duplicate_json_key')
        result[key] = value
    return result


def _reject_nonfinite(_):
    raise Rejected('nonfinite_json')


def parse_json(data):
    try:
        return json.loads(data.decode('utf-8'), object_pairs_hook=_no_duplicate_keys,
                          parse_constant=_reject_nonfinite)
    except Rejected:
        raise
    except (UnicodeDecodeError, ValueError, RecursionError):
        raise Rejected('json_invalid') from None


def read_pinned_input(path_text, expected_sha256):
    require(type(path_text) is str and os.path.isabs(path_text), 'input_path_invalid')
    require(is_hex64(expected_sha256), 'input_sha256_invalid')
    fd = os.open(path_text, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    try:
        before = os.fstat(fd)
        require(stat.S_ISREG(before.st_mode) and 0 < before.st_size <= MAX_INPUT_BYTES, 'input_file_invalid')
        with os.fdopen(fd, 'rb', closefd=False) as handle:
            data = handle.read(MAX_INPUT_BYTES + 1)
        after = os.fstat(fd)
    finally:
        os.close(fd)
    require(len(data) == before.st_size
            and (before.st_size, before.st_mtime_ns, before.st_ino)
            == (after.st_size, after.st_mtime_ns, after.st_ino), 'input_file_changed')
    require(sha256_hex(data) == expected_sha256, 'input_sha256_mismatch')
    return data


def parse_scope(data):
    doc = parse_json(data)
    require(type(doc) is dict and set(doc) == SCOPE_KEYS, 'scope_fields')
    ids = doc['slack_channel_ids']
    require(type(ids) is list and 1 <= len(ids) <= MAX_TARGETS, 'scope_count_invalid')
    for slack_id in ids:
        require_slack_id(slack_id, 'C', 'scope_channel_id_invalid')
    require(len(set(ids)) == len(ids), 'scope_duplicate_channel')
    return sorted(ids)


def parse_channel_map(data, scope_ids):
    """Returns {slack_id: (channel_id, evidence_hash, channel_kind)}."""
    doc = parse_json(data)
    require(type(doc) is dict, 'channel_map_invalid')
    require(not set(scope_ids) - set(doc), 'channel_map_missing_channel')
    require(not set(doc) - set(scope_ids), 'channel_map_extra_channel')
    result = {}
    seen_channels = set()
    for slack_id in scope_ids:
        entry = doc[slack_id]
        require(type(entry) is dict
                and CHANNEL_MAP_ENTRY_KEYS <= set(entry) <= CHANNEL_MAP_ENTRY_KEYS | CHANNEL_MAP_OPTIONAL_KEYS,
                'channel_map_entry_fields')
        channel_id = canonical_uuid(entry['channel_id'])
        require(channel_id not in seen_channels, 'channel_map_duplicate_channel_id')
        seen_channels.add(channel_id)
        require(is_hex64(entry['mapping_evidence_hash']), 'mapping_evidence_hash_invalid')
        kind = entry.get('channel_kind', 'public')
        require(kind in CHANNEL_KINDS, 'channel_map_kind_invalid')
        result[slack_id] = (channel_id, entry['mapping_evidence_hash'], kind)
    return result


def parse_overrides(data, scope_ids):
    doc = parse_json(data)
    require(type(doc) is dict and set(doc) == {'targets'}, 'overrides_fields')
    targets = doc['targets']
    require(type(targets) is dict, 'overrides_fields')
    require(set(targets) <= set(scope_ids), 'overrides_extra_channel')
    for entry in targets.values():
        require(type(entry) is dict and set(entry) <= OVERRIDE_TARGET_KEYS, 'overrides_entry_fields')
        if 'enabled' in entry:
            require(type(entry['enabled']) is bool, 'overrides_enabled_invalid')
        if 'bootstrap_start' in entry:
            parse_ts(entry['bootstrap_start'])
        if 'observation_start' in entry and entry['observation_start'] is not None:
            parse_ts(entry['observation_start'])
        if 'backfill' in entry and entry['backfill'] is not None:
            window = entry['backfill']
            require(type(window) is dict and set(window) == BACKFILL_KEYS, 'overrides_backfill_fields')
            parse_ts(window['oldest'])
            parse_ts(window['latest'])
    return targets


def resolve_target(slack_id, args, overrides):
    entry = overrides.get(slack_id, {})

    def pick(key, global_value):
        if key in entry:
            return entry[key]
        require(global_value is not MISSING, 'target_field_missing')
        return global_value

    enabled = pick('enabled', args.enabled)
    bootstrap_start = pick('bootstrap_start', args.bootstrap_start)
    observation_start = pick('observation_start', args.observation_start)
    if 'backfill' in entry:
        backfill = entry['backfill']
    else:
        oldest, latest = args.backfill_oldest, args.backfill_latest
        require(oldest is not MISSING and latest is not MISSING, 'target_field_missing')
        require((oldest is None) == (latest is None), 'backfill_pair_invalid')
        backfill = None if oldest is None else {'oldest': oldest, 'latest': latest}
    return {
        'enabled': enabled,
        'bootstrap_start': bootstrap_start,
        'observation_start': observation_start,
        'backfill': backfill,
    }


def validate_plan_document(doc):
    """Mirror of PublicCollectionPlan::validate plus deny_unknown_fields. Returns the target list."""
    require(type(doc) is dict and set(doc) == PLAN_KEYS, 'plan_fields')
    require(type(doc['version']) is int and doc['version'] == PLAN_VERSION, 'plan_version')
    canonical_uuid(doc['database_identity'])
    canonical_uuid(doc['workspace_id'])
    require_slack_id(doc['slack_team_id'], 'T', 'plan_team_invalid')
    require(is_hex64(doc['db_logical_hash']), 'plan_hash_invalid')
    require(doc['db_logical_hash'] == database_logical_hash(doc['database_identity']),
            'database_identity_hash_mismatch')
    targets = doc['targets']
    require(type(targets) is list and 1 <= len(targets) <= MAX_TARGETS, 'plan_target_count')
    internal, external = set(), set()
    for target in targets:
        require(type(target) is dict
                and PLAN_TARGET_KEYS <= set(target) <= PLAN_TARGET_KEYS | PLAN_TARGET_OPTIONAL_KEYS,
                'plan_target_fields')
        if 'channel_kind' in target:
            # Canonical form: a public target never carries the key.
            require(target['channel_kind'] == CHANNEL_KIND_PRIVATE, 'plan_target_kind_invalid')
        canonical_uuid(target['workspace_id'])
        canonical_uuid(target['channel_id'])
        require_slack_id(target['slack_team_id'], 'T', 'plan_target_invalid')
        require_slack_id(target['slack_channel_id'], 'C', 'plan_target_invalid')
        require(is_hex64(target['mapping_evidence_hash']), 'plan_target_invalid')
        require(target['workspace_id'] == doc['workspace_id']
                and target['slack_team_id'] == doc['slack_team_id'], 'plan_scope_mismatch')
        require(target['channel_id'] not in internal and target['slack_channel_id'] not in external,
                'plan_duplicate_target')
        internal.add(target['channel_id'])
        external.add(target['slack_channel_id'])
    return targets


def validate_windows_document(doc, plan_doc, plan_sha256, now_micros, interval_seconds=INTERVAL_SECONDS):
    """Mirror of PublicCollectorWindows::validate for the offline-checkable rules.

    The runtime's validate_time_bounds (against wall clock at startup) is checked here
    against generation time; passing now implies it passes later.
    """
    require(interval_seconds in SUPPORTED_INTERVAL_SECONDS, 'windows_interval_unsupported')
    require(type(doc) is dict and set(doc) == WINDOWS_KEYS, 'windows_fields')
    targets = plan_doc['targets']
    count = len(targets)
    require(type(doc['version']) is int and doc['version'] == WINDOWS_VERSION, 'windows_version')
    require(is_hex64(plan_sha256) and doc['plan_sha256'] == plan_sha256, 'windows_plan_sha_mismatch')
    validate_workspace_slug(doc['workspace_slug'])
    require(type(doc['interval_seconds']) is int and doc['interval_seconds'] == interval_seconds,
            'windows_interval')
    int_in(doc['overlap_seconds'], 1, 3600, 'windows_overlap_range')
    int_in(doc['round_interval_seconds'], 5, 60, 'windows_round_interval_range')
    int_in(doc['minimum_turn_gap_seconds'], 10, 3600, 'windows_turn_gap_range')
    require(doc['minimum_turn_gap_seconds'] <= interval_seconds // count, 'windows_turn_gap_exceeds_period')
    int_in(doc['continuation_gap_seconds'], doc['minimum_turn_gap_seconds'], 3600,
           'windows_continuation_gap_range')
    int_in(doc['max_turns_per_round'], 1, 1, 'windows_max_turns')
    int_in(doc['page_requests_per_turn'], 1, 10, 'windows_page_requests')
    int_in(doc['turn_timeout_seconds'], 1, 180, 'windows_turn_timeout_range')
    methods = doc['method_minimum_intervals_ms']
    require(type(methods) is list and len(methods) == len(METHOD_NAMES), 'windows_method_count')
    for value in methods:
        int_in(value, 1, MAX_METHOD_INTERVAL_MS, 'windows_method_interval_range')
    epoch = parse_ts(doc['schedule_epoch'])
    period_micros = interval_seconds * 1_000_000
    for index in range(count):
        phase_first(epoch, index, count, False, period_micros)
        phase_first(epoch, index, count, True, period_micros)

    plan_channels = {target['channel_id'] for target in targets}
    windows = doc['targets']
    require(type(windows) is list and len(windows) == count, 'windows_target_count')
    seen = set()
    for window in windows:
        require(type(window) is dict and set(window) == WINDOW_TARGET_KEYS, 'windows_target_fields')
        channel_id = canonical_uuid(window['channel_id'])
        require(channel_id in plan_channels and channel_id not in seen, 'windows_target_binding')
        seen.add(channel_id)
        require(type(window['enabled']) is bool, 'windows_enabled_invalid')
        bootstrap = parse_ts(window['bootstrap_start'])
        observation = None if window['observation_start'] is None else parse_ts(window['observation_start'])
        backfill = window['backfill']
        require(observation is not None or backfill is not None, 'windows_no_lane')
        require(observation is None or observation >= bootstrap, 'windows_observation_before_bootstrap')
        latest = None
        if backfill is not None:
            require(type(backfill) is dict and set(backfill) == BACKFILL_KEYS, 'windows_backfill_fields')
            oldest = parse_ts(backfill['oldest'])
            latest = parse_ts(backfill['latest'])
            require(oldest >= bootstrap, 'windows_backfill_before_bootstrap')
            require(oldest < latest, 'windows_backfill_order')
            require(observation is None or observation <= latest, 'windows_observation_after_backfill')
        require(bootstrap < now_micros, 'windows_time_bound')
        require(observation is None or observation < now_micros, 'windows_time_bound')
        require(latest is None or latest <= now_micros, 'windows_time_bound')
    require(seen == plan_channels, 'windows_target_coverage')
    return windows


def schedule_preview(epoch, count, turn_gap_seconds):
    observation = [phase_first(epoch, i, count, False) - epoch for i in range(count)]
    backfill = [phase_first(epoch, i, count, True) - epoch for i in range(count)]
    require(len(set(observation)) == count and len(set(backfill)) == count
            and len(set(observation + backfill)) == 2 * count, 'schedule_collision')

    def cyclic_gaps(values):
        ordered = sorted(values)
        if len(ordered) == 1:
            return [PERIOD_MICROS]
        return [b - a for a, b in zip(ordered, ordered[1:])] + [ordered[0] + PERIOD_MICROS - ordered[-1]]

    observation_gaps = cyclic_gaps(observation)
    all_gaps = cyclic_gaps(observation + backfill)
    return {
        'schema': 'public-collector-schedule-preview-safe-v1',
        'reference_only': True,
        'authority': 'runtime PhaseGrid in apps/slacklogger/src/public_collector_schedule.rs',
        'target_count': count,
        'period_seconds': INTERVAL_SECONDS,
        'observation_gap_seconds': {
            'min': format_ts(min(observation_gaps)),
            'max': format_ts(max(observation_gaps)),
        },
        'all_lane_min_gap_seconds': format_ts(min(all_gaps)),
        'turn_gap_seconds': turn_gap_seconds,
        'all_lane_gap_below_turn_gap': min(all_gaps) < turn_gap_seconds * 1_000_000,
        'slots': [
            {
                'index': index,
                'observation_first_slot': format_ts(epoch + observation[index]),
                'backfill_first_slot': format_ts(epoch + backfill[index]),
            }
            for index in range(count)
        ],
    }


def check_output_directory(path_text):
    require(type(path_text) is str and os.path.isabs(path_text), 'output_dir_invalid')
    repo = str(REPO_ROOT)
    require(not (path_text == repo or path_text.startswith(repo + os.sep)), 'output_inside_repository')
    real = os.path.realpath(path_text)
    require(real == path_text, 'output_dir_symlink_or_noncanonical')
    try:
        info = os.lstat(path_text)
    except OSError:
        raise Rejected('output_dir_missing') from None
    require(stat.S_ISDIR(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o700
            and info.st_uid == os.geteuid(), 'output_dir_permissions')


def write_outputs(out_dir, outputs):
    for name in outputs:
        require(not os.path.lexists(os.path.join(out_dir, name)), 'output_exists')
    created = []
    try:
        for name, data in outputs.items():
            path = os.path.join(out_dir, name)
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
            with os.fdopen(fd, 'wb') as handle:
                created.append(path)
                os.fchmod(handle.fileno(), 0o600)
                handle.write(data)
                handle.flush()
                os.fsync(handle.fileno())
    except BaseException:
        for path in created:
            try:
                os.unlink(path)
            except OSError:
                pass
        raise
    for name, data in outputs.items():
        path = os.path.join(out_dir, name)
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
        try:
            info = os.fstat(fd)
            require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and stat.S_IMODE(info.st_mode) == 0o600
                    and info.st_uid == os.geteuid(), 'readback_permissions')
            with os.fdopen(fd, 'rb', closefd=False) as handle:
                require(handle.read(len(data) + 1) == data, 'readback_mismatch')
        finally:
            os.close(fd)


def generate(args):
    now_micros = time.time_ns() // 1000
    check_output_directory(args.out_dir)

    scope_ids = parse_scope(read_pinned_input(args.scope, args.scope_sha256))
    scope_sha = args.scope_sha256
    channel_map = parse_channel_map(read_pinned_input(args.channel_map, args.channel_map_sha256), scope_ids)

    overrides, override_sha = {}, None
    if args.target_overrides is not None:
        require(args.target_overrides_sha256 is not None, 'input_sha256_required')
        override_bytes = read_pinned_input(args.target_overrides, args.target_overrides_sha256)
        overrides = parse_overrides(override_bytes, scope_ids)
        override_sha = sha256_hex(override_bytes)
    else:
        require(args.target_overrides_sha256 is None, 'input_sha256_without_input')

    database_identity = canonical_uuid(args.database_identity)
    workspace_id = canonical_uuid(args.workspace_id)
    team = args.slack_team_id
    require_slack_id(team, 'T', 'slack_team_invalid')
    validate_workspace_slug(args.workspace_slug)

    plan_targets, window_targets = [], []
    enabled_count = 0
    for slack_id in scope_ids:
        channel_id, evidence, kind = channel_map[slack_id]
        plan_target = {
            'workspace_id': workspace_id,
            'channel_id': channel_id,
            'slack_team_id': team,
            'slack_channel_id': slack_id,
            'mapping_evidence_hash': evidence,
        }
        if kind == CHANNEL_KIND_PRIVATE:
            plan_target['channel_kind'] = CHANNEL_KIND_PRIVATE
        plan_targets.append(plan_target)
        resolved = resolve_target(slack_id, args, overrides)
        require(type(resolved['enabled']) is bool, 'windows_enabled_invalid')
        enabled_count += int(resolved['enabled'])
        window_targets.append({'channel_id': channel_id, **resolved})

    plan_doc = {
        'version': PLAN_VERSION,
        'database_identity': database_identity,
        'db_logical_hash': database_logical_hash(database_identity),
        'workspace_id': workspace_id,
        'slack_team_id': team,
        'targets': plan_targets,
    }
    validate_plan_document(plan_doc)
    plan_bytes = encode_document(plan_doc)
    plan_sha = sha256_hex(plan_bytes)

    windows_doc = {
        'version': WINDOWS_VERSION,
        'plan_sha256': plan_sha,
        'workspace_slug': args.workspace_slug,
        'interval_seconds': INTERVAL_SECONDS,
        'schedule_epoch': args.schedule_epoch,
        'minimum_turn_gap_seconds': args.minimum_turn_gap_seconds,
        'continuation_gap_seconds': args.continuation_gap_seconds,
        'overlap_seconds': args.overlap_seconds,
        'round_interval_seconds': args.round_interval_seconds,
        'max_turns_per_round': args.max_turns_per_round,
        'page_requests_per_turn': args.page_requests_per_turn,
        'turn_timeout_seconds': args.turn_timeout_seconds,
        'method_minimum_intervals_ms': list(args.method_minimum_intervals_ms),
        'targets': window_targets,
    }
    # Self-validation runs on the exact bytes that will be written.
    windows_bytes = encode_document(windows_doc)
    windows_sha = sha256_hex(windows_bytes)
    validate_windows_document(json.loads(windows_bytes), json.loads(plan_bytes), plan_sha, now_micros)

    epoch = parse_ts(args.schedule_epoch)
    preview_bytes = encode_document(schedule_preview(epoch, len(scope_ids), args.minimum_turn_gap_seconds))
    preview_sha = sha256_hex(preview_bytes)

    write_outputs(args.out_dir, {PLAN_NAME: plan_bytes, WINDOWS_NAME: windows_bytes, PREVIEW_NAME: preview_bytes})
    receipt = {
        'schema': 'public-collection-generation-receipt-safe-v1',
        'tool_revision': TOOL_REVISION,
        'generated_at_utc': datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ'),
        'input_sha256': {
            'scope': scope_sha,
            'channel_map': args.channel_map_sha256,
            'target_overrides': override_sha,
        },
        'counts': {
            'scope_channels': len(scope_ids),
            'enabled_targets': enabled_count,
            'overridden_targets': len(overrides),
        },
        'outputs_sha256': {
            PLAN_NAME: plan_sha,
            WINDOWS_NAME: windows_sha,
            PREVIEW_NAME: preview_sha,
        },
        'plan_sha256': plan_sha,
        'windows_sha256': windows_sha,
        'validation': {
            'plan': 'passed',
            'windows': 'passed',
            'readback': 'passed',
            'rust_validate': 'not_run',
        },
    }
    receipt_bytes = encode_document(receipt)
    write_outputs(args.out_dir, {RECEIPT_NAME: receipt_bytes})
    return receipt


def _uint(value):
    if _DIGITS.fullmatch(value) is None:
        raise argparse.ArgumentTypeError('integer_invalid')
    return int(value)


def _uuid(value):
    try:
        return canonical_uuid(value)
    except Rejected:
        raise argparse.ArgumentTypeError('uuid_invalid') from None


def _team(value):
    if not is_slack_id(value, 'T'):
        raise argparse.ArgumentTypeError('slack_team_invalid')
    return value


def _ts(value):
    try:
        parse_ts(value)
    except Rejected:
        raise argparse.ArgumentTypeError('slack_ts_invalid') from None
    return value


def _ts_or_null(value):
    return None if value == 'null' else _ts(value)


def _bool(value):
    if value not in ('true', 'false'):
        raise argparse.ArgumentTypeError('bool_invalid')
    return value == 'true'


def _method_intervals(value):
    parts = value.split(',')
    if len(parts) != len(METHOD_NAMES) or any(_DIGITS.fullmatch(p) is None for p in parts):
        raise argparse.ArgumentTypeError('method_intervals_invalid')
    values = [int(p) for p in parts]
    if any(not 1 <= v <= MAX_METHOD_INTERVAL_MS for v in values):
        raise argparse.ArgumentTypeError('method_interval_out_of_range')
    return values


def build_parser():
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=(
            'method_minimum_intervals_ms is 8 comma-separated integers in SlackMethod::ALL order: '
            + ', '.join(METHOD_NAMES) + '.\n'
            'Global --enabled/--bootstrap-start/--observation-start/--backfill-* apply to every target '
            'unless the matching field is overridden in --target-overrides. A field with neither is rejected. '
            'Use the literal null for observation_start and for both backfill bounds to disable that lane.'
        ),
    )
    required = {
        '--scope': dict(type=str, help='absolute path to the frozen scope JSON'),
        '--scope-sha256': dict(type=str, help='SHA-256 of the scope file'),
        '--channel-map': dict(type=str, help='absolute path to the channel mapping JSON'),
        '--channel-map-sha256': dict(type=str, help='SHA-256 of the channel mapping file'),
        '--database-identity': dict(type=_uuid, help='ledger database identity UUID'),
        '--workspace-id': dict(type=_uuid, help='workspace UUID'),
        '--slack-team-id': dict(type=_team, help='Slack team ID (T...)'),
        '--workspace-slug': dict(type=str, help='workspace slug used by the Slack API config'),
        '--schedule-epoch': dict(type=_ts, help='schedule epoch, Slack timestamp (sec.6digits)'),
        '--minimum-turn-gap-seconds': dict(type=_uint, help='10..3600 and <= 14400 // target count'),
        '--continuation-gap-seconds': dict(type=_uint, help='>= minimum turn gap, <= 3600'),
        '--overlap-seconds': dict(type=_uint, help='1..3600'),
        '--round-interval-seconds': dict(type=_uint, help='5..60'),
        '--max-turns-per-round': dict(type=_uint, help='must be 1'),
        '--page-requests-per-turn': dict(type=_uint, help='1..10'),
        '--turn-timeout-seconds': dict(type=_uint, help='1..180'),
        '--method-minimum-intervals-ms': dict(type=_method_intervals, help='8 comma-separated values'),
        '--out-dir': dict(type=str, help='existing owner-0700 absolute directory outside the repository'),
    }
    for flag, options in required.items():
        parser.add_argument(flag, required=True, **options)
    parser.add_argument('--target-overrides', type=str, default=None)
    parser.add_argument('--target-overrides-sha256', type=str, default=None)
    parser.add_argument('--enabled', type=_bool, default=MISSING, help='true or false for every target')
    parser.add_argument('--bootstrap-start', type=_ts, default=MISSING)
    parser.add_argument('--observation-start', type=_ts_or_null, default=MISSING)
    parser.add_argument('--backfill-oldest', type=_ts_or_null, default=MISSING)
    parser.add_argument('--backfill-latest', type=_ts_or_null, default=MISSING)
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        receipt = generate(args)
    except Rejected as error:
        print(f'public collection plan generation rejected: {error.args[0]}', file=sys.stderr)
        return 2
    except (OSError, ValueError, TypeError, KeyError, OverflowError, RecursionError):
        print('public collection plan generation rejected: input_or_filesystem', file=sys.stderr)
        return 2
    print(json.dumps({
        'counts': receipt['counts'],
        'plan_sha256': receipt['plan_sha256'],
        'windows_sha256': receipt['windows_sha256'],
        'validation': receipt['validation'],
    }, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
