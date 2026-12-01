#!/usr/bin/env node
'use strict';
// 用途: 展開前のWSLホスト状態を、読み取り専用で取得して証跡ファイルへ保存する（Mac側から実行）。
// 使い方:
//   SL_WSL_HOST=<ssh設定のホスト別名> SL_EVIDENCE_DIR=<Git外の0700ディレクトリ> SL_PG_HOME=<PostgreSQLのインストール先> \
//     SL_UNITS="<unit名> <unit名>" SL_CACHE_ROOTS="<キャッシュのルート>" node scripts/ops/rollout-preflight.cjs
// 環境変数:
//   SL_WSL_HOST        * ssh設定のホスト別名（~/.ssh/config に定義されていること）
//   SL_EVIDENCE_DIR    * 証跡の保存先（リポジトリの外、または Git対象外。0700）
//   SL_PG_HOME         * PostgreSQLのインストール先（SL_PG_HOME を WSL側で参照する）
//   SL_UNITS             確認する system unit（空白区切り）
//   SL_CACHE_ROOTS       キャッシュのルート（空白区切り）
//   SL_WINDOWS_MOUNT, SL_LINUX_FREE_PATH, SL_RUSTC は scripts/ops/rollout-preflight.sh の説明を参照
// 出力: 証跡ファイル wsl-preflight.safe.json（0600。上書きしない）と、同じ内容のJSON（標準出力）。
// 注意: WSL側には何もインストールしない。許可したキー以外の出力、長い値、制御文字を含む行は拒否する。
//       スクリプト本体（rollout-preflight.sh）は標準入力で送られ、WSL側に残らない。
const fs = require('node:fs');
const path = require('node:path');
const { execFileSync } = require('node:child_process');

const REQUIRED = ['SL_WSL_HOST', 'SL_EVIDENCE_DIR', 'SL_PG_HOME'];
// WSL側へ渡す設定（ホスト別名と証跡の保存先は、Mac側だけで使う）
const REMOTE_KEYS = ['SL_PG_HOME', 'SL_WINDOWS_MOUNT', 'SL_LINUX_FREE_PATH', 'SL_RUSTC', 'SL_CACHE_ROOTS', 'SL_UNITS'];

function shellQuote(value) {
  return `'${String(value).replace(/'/g, `'\\''`)}'`;
}

try {
  for (const key of REQUIRED) {
    if (!process.env[key]) throw new Error('missing_config');
  }
  const evidence = process.env.SL_EVIDENCE_DIR;
  const header = REMOTE_KEYS
    .filter((key) => process.env[key] !== undefined && process.env[key] !== '')
    .map((key) => {
      const value = process.env[key];
      if (/[\r\n\0]/.test(value)) throw new Error('bad_config');
      return `export ${key}=${shellQuote(value)}`;
    })
    .join('\n');
  const script = fs.readFileSync(path.join(__dirname, 'rollout-preflight.sh'), 'utf8');

  const output = execFileSync('/usr/bin/ssh', ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10',
    '-o', 'ConnectionAttempts=1', '-o', 'StrictHostKeyChecking=yes', '-o', 'LogLevel=ERROR',
    process.env.SL_WSL_HOST, 'bash', '-s'], {
    input: `${header}\n${script}`,
    encoding: 'utf8',
    stdio: ['pipe', 'pipe', 'pipe'],
    timeout: 60000,
  });

  const allowed = new Set(['uid', 'kernel', 'architecture', 'windows_free_bytes', 'linux_free_bytes',
    'memory_available_kib', 'rust_version', 'postgres_version', 'tde_library_present',
    'vector_library_present', 'cloudflared_path', 'node_path', 'sudo_noninteractive',
    'cache_metadata', 'cache_allocated_kib', 'cache_slot', 'ActiveState', 'SubState', 'MainPID',
    'NRestarts', 'build_processes']);
  const safe = { observedAt: new Date().toISOString(), values: {}, caches: [], units: [] };
  let current = safe.values;
  for (const line of output.trim().split('\n')) {
    const index = line.indexOf('=');
    const key = line.slice(0, index);
    const value = line.slice(index + 1);
    if (index < 1 || value.length > 256 || /[\r\0]/.test(value)) throw new Error('bad_line');
    if (key === 'cache_root') {
      current = { path: value };
      safe.caches.push(current);
    } else if (key === 'unit') {
      current = { name: value };
      safe.units.push(current);
    } else if (allowed.has(key)) {
      if (key === 'cache_slot') (current.slots ??= []).push(value);
      else if (key === 'build_processes') safe.values[key] = value;
      else current[key] = value;
    } else {
      throw new Error('unexpected_key');
    }
  }
  if (safe.values.kernel !== 'Linux' || safe.values.uid === '0') throw new Error('unexpected_host');

  const file = path.join(evidence, 'wsl-preflight.safe.json');
  fs.writeFileSync(file, JSON.stringify(safe, null, 2) + '\n', { flag: 'wx', mode: 0o600 });
  console.log(JSON.stringify({ evidence: file, ...safe }));
} catch {
  console.error('rollout_readonly_preflight_failed');
  process.exitCode = 1;
}
