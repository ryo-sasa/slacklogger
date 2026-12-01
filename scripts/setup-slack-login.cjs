"use strict";

// Local credential onboarding only. This script never calls Slack or starts a
// service. Secrets are accepted only through a non-echoing interactive terminal.
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const FILE_NAME = "slack-oidc-client.json";
const DISPLAY_PATH = `~/.config/slacklogger/${FILE_NAME}`;
const MAX_BYTES = 4096;
class SetupError extends Error {
  constructor(code) { super(code); this.code = code; }
}
const fail = (code) => { throw new SetupError(code); };

function ownedDirectory(directory, privateOnly) {
  const stat = fs.lstatSync(directory);
  if (!stat.isDirectory() || stat.isSymbolicLink() || stat.uid !== process.getuid() ||
      (stat.mode & 0o022) !== 0 || (privateOnly && (stat.mode & 0o777) !== 0o700)) {
    fail("unsafe_directory");
  }
}

function credentialPath(home, create = false) {
  if (typeof process.getuid !== "function" || typeof home !== "string" || !path.isAbsolute(home)) {
    fail("unsupported_environment");
  }
  ownedDirectory(home, false);
  const config = path.join(home, ".config");
  const directory = path.join(config, "slacklogger");
  for (const [item, privateOnly] of [[config, false], [directory, true]]) {
    if (create) {
      try { fs.mkdirSync(item, { mode: 0o700 }); }
      catch (error) { if (error.code !== "EEXIST") throw error; }
    }
    ownedDirectory(item, privateOnly);
  }
  return path.join(directory, FILE_NAME);
}

function requireMissing(file) {
  try { fs.lstatSync(file); }
  catch (error) { if (error.code === "ENOENT") return; throw error; }
  fail("already_exists");
}

function validateCredentials(clientId, clientSecret) {
  if (typeof clientId !== "string" || !/^[0-9]{1,32}\.[0-9]{1,32}$/.test(clientId)) {
    fail("invalid_client_id");
  }
  if (typeof clientSecret !== "string" || !/^[\x21-\x7e]{16,512}$/.test(clientSecret) ||
      /^xox[a-z]-/i.test(clientSecret)) {
    fail("invalid_client_secret");
  }
}

function privateFile(stat) {
  return stat.isFile() && stat.uid === process.getuid() && stat.nlink === 1 &&
    (stat.mode & 0o777) === 0o600 && stat.size > 0 && stat.size <= MAX_BYTES;
}

function checkCredentials(home) {
  const file = credentialPath(home);
  const before = fs.lstatSync(file);
  if (before.isSymbolicLink() || !privateFile(before)) fail("unsafe_file");
  const fd = fs.openSync(file, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW);
  const bytes = Buffer.alloc(MAX_BYTES + 1);
  try {
    const opened = fs.fstatSync(fd);
    if (!privateFile(opened) || opened.dev !== before.dev || opened.ino !== before.ino) fail("unsafe_file");
    let length = 0;
    while (length < bytes.length) {
      const read = fs.readSync(fd, bytes, length, bytes.length - length, length);
      if (read === 0) break;
      length += read;
    }
    const after = fs.fstatSync(fd);
    const linked = fs.lstatSync(file);
    if (!privateFile(after) || after.size !== length || after.mtimeMs !== opened.mtimeMs ||
        after.ctimeMs !== opened.ctimeMs || linked.dev !== opened.dev || linked.ino !== opened.ino ||
        linked.isSymbolicLink() || length > MAX_BYTES) fail("unsafe_file");
    let value;
    try { value = JSON.parse(bytes.subarray(0, length).toString("utf8")); }
    catch { fail("invalid_file"); }
    if (!value || Array.isArray(value) || value.version !== 1 ||
        Object.keys(value).sort().join(",") !== "client_id,client_secret,version") fail("invalid_file");
    validateCredentials(value.client_id, value.client_secret);
    return true; // Never return a credential or its digest to the caller.
  } finally {
    bytes.fill(0);
    fs.closeSync(fd);
  }
}

function saveCredentials(home, clientId, clientSecret) {
  validateCredentials(clientId, clientSecret);
  const file = credentialPath(home, true);
  requireMissing(file);
  const bytes = Buffer.from(`${JSON.stringify({ version: 1, client_id: clientId, client_secret: clientSecret })}\n`);
  let fd;
  let identity;
  let complete = false;
  try {
    fd = fs.openSync(file, fs.constants.O_WRONLY | fs.constants.O_CREAT |
      fs.constants.O_EXCL | fs.constants.O_NOFOLLOW, 0o600);
    identity = fs.fstatSync(fd);
    fs.fchmodSync(fd, 0o600);
    fs.writeFileSync(fd, bytes);
    fs.fsyncSync(fd);
    checkCredentials(home);
    complete = true;
  } finally {
    bytes.fill(0);
    if (fd !== undefined) fs.closeSync(fd);
    // Only roll back the newly created file, with its original inode identity.
    // Existing files, other credentials, and directories are never removed.
    if (!complete && identity) {
      try {
        const current = fs.lstatSync(file);
        if (current.dev === identity.dev && current.ino === identity.ino &&
            current.isFile() && !current.isSymbolicLink() && current.nlink === 1) fs.unlinkSync(file);
      } catch { /* The top-level error remains redacted. */ }
    }
  }
}

function readHidden(label) {
  return new Promise((resolve, reject) => {
    const bytes = [];
    process.stdout.write(label);
    const finish = (error) => {
      process.stdin.removeListener("data", onData);
      process.stdout.write("\n");
      const value = error ? undefined : Buffer.from(bytes).toString("ascii");
      bytes.fill(0);
      if (error) reject(new SetupError(error)); else resolve(value);
    };
    const onData = (chunk) => {
      for (let i = 0; i < chunk.length; i++) {
        const byte = chunk[i];
        if (byte === 3 || byte === 4 || byte === 27) return finish("cancelled");
        if (byte === 10 || byte === 13) {
          if (chunk.subarray(i).some(value => value !== 10 && value !== 13)) return finish("single_line_required");
          return finish();
        }
        if (byte === 8 || byte === 127) bytes.pop();
        else if (byte === 21) bytes.length = 0;
        else if (byte < 0x20 || byte > 0x7e || bytes.length >= 512) return finish("invalid_input");
        else bytes.push(byte);
      }
    };
    process.stdin.on("data", onData);
  });
}

async function main(args) {
  if (args.length === 1 && args[0] === "--check") {
    checkCredentials(os.homedir());
    process.stdout.write("OK: 設定ファイルの形式・所有者・権限0600を確認しました（値は非表示）。\n");
    process.stdout.write(`保存先: ${DISPLAY_PATH}\n`);
    return;
  }
  if (args.length !== 0) fail("usage");
  if (!process.stdin.isTTY || !process.stdout.isTTY) fail("terminal_required");
  requireMissing(credentialPath(os.homedir(), true));
  process.stdout.write("Slackの Basic Information → App Credentials を開いてください。\n入力は表示されません。値を1つずつ貼り付けてEnterを押してください。\n");
  const wasRaw = Boolean(process.stdin.isRaw);
  const restore = () => { process.stdin.setRawMode(wasRaw); process.stdin.pause(); };
  const signals = new Map([["SIGINT", 130], ["SIGTERM", 143], ["SIGHUP", 129]].map(([signal, code]) => [signal, () => { restore(); process.exit(code); }]));
  for (const [signal, handler] of signals) process.once(signal, handler);
  process.stdin.setRawMode(true);
  process.stdin.resume();
  try {
    const id = await readHidden("Client ID: ");
    if (!/^[0-9]{1,32}\.[0-9]{1,32}$/.test(id)) fail("invalid_client_id");
    const secret = await readHidden("Client Secret: ");
    validateCredentials(id, secret);
    const confirmation = await readHidden("Client Secret（確認のためもう一度）: ");
    if (secret !== confirmation) fail("secret_mismatch");
    saveCredentials(os.homedir(), id, secret);
  } finally {
    restore();
    for (const [signal, handler] of signals) process.removeListener(signal, handler);
  }
  process.stdout.write("OK: Slackログイン用の設定を保存しました。\n");
  process.stdout.write(`保存先: ${DISPLAY_PATH}\n`);
}

const ERRORS = {
  already_exists: "設定ファイルが既にあります。上書きせず終了しました。--checkで確認してください。",
  invalid_client_id: "Client IDの形式が違います。App CredentialsのClient IDを確認してください。",
  invalid_client_secret: "Client Secretの形式が違います。Bot tokenやSigning SecretではなくClient Secretを確認してください。",
  secret_mismatch: "Client Secretの2回の入力が一致しません。保存していません。",
  terminal_required: "Macのターミナルで直接実行してください。値を引数やパイプで渡さないでください。",
  unsafe_directory: "保存先ディレクトリの所有者・権限・リンク状態を確認してください。",
  unsafe_file: "設定ファイルの所有者・権限・リンク状態を確認してください。",
  invalid_file: "設定ファイルの形式を確認できません。内容は表示しません。",
  cancelled: "入力を中止しました。保存していません。",
  single_line_required: "値を1つずつ、改行を含めず入力してください。保存していません。",
  invalid_input: "入力形式を確認してください。保存していません。",
  unsupported_environment: "この環境では設定できません。Macのターミナルで実行してください。",
  usage: "使い方: node scripts/setup-slack-login.cjs [--check]",
};
if (require.main === module) {
  main(process.argv.slice(2)).catch(error => {
    process.stderr.write(`ERROR: ${error instanceof SetupError ? (ERRORS[error.code] || "設定を確認できませんでした。") : "設定ファイルにアクセスできませんでした。値は表示しません。"}\n`);
    process.exitCode = 1;
  });
}

module.exports = { credentialPath, saveCredentials, checkCredentials, SetupError };
