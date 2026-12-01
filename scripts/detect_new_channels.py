#!/usr/bin/env python3
"""Read-only detection of bot-member channels that are not registered yet (offline core).

Standard library only. This file never calls Slack and never writes to the database. The live
job (design in the procedure note) feeds it two inputs: the conversations.list rows (read only)
and the registered channel IDs (a SELECT). Output is counts only; IDs stay in memory.

Shape rules (same as the 2026-10-24 private-channel migration):
  public   is_channel=true, is_group=false, is_private=false
  private  is_channel=true, is_group=false, is_private=true
A candidate is: bot is a member, not archived, not shared (internal, external, org), not the
general channel, the shape above, and not registered under that kind.

Inputs (JSON files, mode 0600, deleted by the caller after use):
  --slack-rows   a JSON list of conversations.list channel objects (public and private rows)
  --registered   {"public": ["C..."], "private": ["C..."]}
Stdout: counts only. --status-out writes the same counts (0600) with a UTC timestamp.
"""
import argparse
import datetime
import json
import os
import sys

KINDS = ('public', 'private')


def shape_kind(row):
    if not row.get('is_channel') or row.get('is_group') or row.get('is_im') or row.get('is_mpim'):
        return None
    if row.get('is_private') is True:
        return 'private'
    if row.get('is_private') is False:
        return 'public'
    return None


def classify(rows, registered):
    """Returns (counts, candidates). candidates is a list of (slack_id, kind), kept in memory only."""
    counts = {'rows': len(rows), 'public_candidates': 0, 'private_candidates': 0, 'not_member': 0,
              'excluded_archived': 0, 'excluded_shared': 0, 'excluded_general': 0, 'unknown_shape': 0,
              'registered_other_kind': 0}
    known = {kind: set(registered.get(kind, [])) for kind in KINDS}
    candidates = []
    for row in rows:
        slack_id = row.get('id')
        if not row.get('is_member'):
            counts['not_member'] += 1
            continue
        if row.get('is_archived'):
            counts['excluded_archived'] += 1
            continue
        if row.get('is_shared') or row.get('is_ext_shared') or row.get('is_org_shared'):
            counts['excluded_shared'] += 1
            continue
        if row.get('is_general'):
            counts['excluded_general'] += 1
            continue
        kind = shape_kind(row)
        if kind is None or not isinstance(slack_id, str):
            counts['unknown_shape'] += 1
            continue
        if slack_id in known[kind]:
            continue
        other = 'private' if kind == 'public' else 'public'
        if slack_id in known[other]:
            counts['registered_other_kind'] += 1
            continue
        counts[kind + '_candidates'] += 1
        candidates.append((slack_id, kind))
    return counts, candidates


def _load(path):
    with open(path, encoding='utf-8') as handle:
        return json.load(handle)


def build_parser():
    parser = argparse.ArgumentParser(description='Count unregistered bot-member channels (read only).')
    parser.add_argument('--slack-rows', required=True)
    parser.add_argument('--registered', required=True)
    parser.add_argument('--status-out')
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    rows = _load(args.slack_rows)
    registered = _load(args.registered)
    if not isinstance(rows, list) or not isinstance(registered, dict):
        print(json.dumps({'rejected': 'input_shape'}))
        return 2
    counts, _ = classify(rows, registered)
    result = dict(counts)
    result['checked_at_utc'] = datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')
    print(json.dumps(result, sort_keys=True))
    if args.status_out:
        fd = os.open(args.status_out, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, 'w', encoding='utf-8') as handle:
            handle.write(json.dumps(result, sort_keys=True) + '\n')
    return 0


if __name__ == '__main__':
    sys.exit(main())
