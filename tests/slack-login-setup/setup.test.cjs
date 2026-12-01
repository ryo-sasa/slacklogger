"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { spawn, spawnSync } = require("node:child_process");
const { test } = require("node:test");
const { credentialPath, saveCredentials, checkCredentials } = require("../../scripts/setup-slack-login.cjs");
const script = path.resolve(__dirname, "../../scripts/setup-slack-login.cjs");
const temporary = process.env.SLACKLOGGER_SETUP_TEST_TMPDIR;
if (!temporary || !path.isAbsolute(temporary)) throw new Error("approved_test_directory_required");
const home = () => fs.mkdtempSync(path.join(temporary, "slack-login-setup-"));
const id = "123456.789012";
const secret = "synthetic-client-secret-1234567890";
const redacted = (output) => {
  assert.equal(output.includes(id), false);
  assert.equal(output.includes(secret), false);
};

test("new credential file is private, validated, and leaves the bot credential intact", () => {
  const root = home();
  const destination = credentialPath(root, true);
  const bot = path.join(path.dirname(destination), "bot.token");
  fs.writeFileSync(bot, "synthetic-existing-bot-token", { mode: 0o600 });
  const before = fs.statSync(bot);
  saveCredentials(root, id, secret);
  assert.equal(checkCredentials(root), true);
  assert.equal(fs.statSync(destination).mode & 0o777, 0o600);
  assert.equal(fs.statSync(path.dirname(destination)).mode & 0o777, 0o700);
  assert.deepEqual(JSON.parse(fs.readFileSync(destination, "utf8")), { version: 1, client_id: id, client_secret: secret });
  assert.equal(fs.readFileSync(bot, "utf8"), "synthetic-existing-bot-token");
  assert.equal(fs.statSync(bot).mtimeMs, before.mtimeMs);
  assert.equal(fs.statSync(bot).ino, before.ino);
});

test("existing file is never replaced, including on subsequent invalid input", () => {
  const root = home();
  saveCredentials(root, id, secret);
  const destination = credentialPath(root);
  const before = fs.readFileSync(destination);
  const inode = fs.statSync(destination).ino;
  assert.throws(() => saveCredentials(root, id, "synthetic-other-secret-1234567890"), { code: "already_exists" });
  assert.throws(() => saveCredentials(root, "A_NOT_A_CLIENT_ID", secret), { code: "invalid_client_id" });
  assert.deepEqual(fs.readFileSync(destination), before);
  assert.equal(fs.statSync(destination).ino, inode);
});

test("failed file flush leaves no partial credential and preserves unrelated files", () => {
  const root = home();
  const destination = credentialPath(root, true);
  const other = path.join(path.dirname(destination), "keep.txt");
  fs.writeFileSync(other, "synthetic-preserved-file", { mode: 0o600 });
  const original = fs.fsyncSync;
  fs.fsyncSync = () => { throw new Error("synthetic_flush_failure"); };
  try { assert.throws(() => saveCredentials(root, id, secret), /synthetic_flush_failure/); }
  finally { fs.fsyncSync = original; }
  assert.equal(fs.existsSync(destination), false);
  assert.equal(fs.readFileSync(other, "utf8"), "synthetic-preserved-file");
});

test("symlink directory and destination are rejected without touching their targets", () => {
  const root = home();
  const elsewhere = home();
  fs.mkdirSync(path.join(root, ".config"), { mode: 0o700 });
  fs.symlinkSync(elsewhere, path.join(root, ".config/slacklogger"));
  assert.throws(() => saveCredentials(root, id, secret), { code: "unsafe_directory" });
  assert.deepEqual(fs.readdirSync(elsewhere), []);
  const otherRoot = home();
  const destination = credentialPath(otherRoot, true);
  const target = path.join(elsewhere, "preserve.json");
  fs.writeFileSync(target, "preserve-synthetic-data", { mode: 0o600 });
  fs.symlinkSync(target, destination);
  assert.throws(() => saveCredentials(otherRoot, id, secret), { code: "already_exists" });
  assert.throws(() => checkCredentials(otherRoot), { code: "unsafe_file" });
  assert.equal(fs.readFileSync(target, "utf8"), "preserve-synthetic-data");
});

test("check rejects exposed permissions, hardlinks, oversized and corrupt content", () => {
  const root = home();
  saveCredentials(root, id, secret);
  const destination = credentialPath(root);
  fs.chmodSync(destination, 0o644);
  assert.throws(() => checkCredentials(root), { code: "unsafe_file" });
  fs.chmodSync(destination, 0o600);
  fs.linkSync(destination, path.join(path.dirname(destination), "synthetic-hardlink"));
  assert.throws(() => checkCredentials(root), { code: "unsafe_file" });
  const corrupt = home();
  const corruptPath = credentialPath(corrupt, true);
  fs.writeFileSync(corruptPath, `not-json-${secret}`, { mode: 0o600 });
  assert.throws(() => checkCredentials(corrupt), { code: "invalid_file" });
  fs.writeFileSync(corruptPath, "x".repeat(4097));
  assert.throws(() => checkCredentials(corrupt), { code: "unsafe_file" });
});

test("CLI check emits only redacted status, including parser failures", () => {
  const root = home();
  saveCredentials(root, id, secret);
  const result = spawnSync(process.execPath, [script, "--check"], { env: { ...process.env, HOME: root }, encoding: "utf8" });
  assert.equal(result.status, 0);
  assert.match(result.stdout, /OK:/);
  redacted(result.stdout + result.stderr);
  fs.writeFileSync(credentialPath(root), `invalid-json-${secret}`);
  const invalid = spawnSync(process.execPath, [script, "--check"], { env: { ...process.env, HOME: root }, encoding: "utf8" });
  assert.equal(invalid.status, 1);
  redacted(invalid.stdout + invalid.stderr);
  const piped = spawnSync(process.execPath, [script], { env: { ...process.env, HOME: home() }, input: `${id}\n${secret}\n`, encoding: "utf8" });
  assert.equal(piped.status, 1);
  redacted(piped.stdout + piped.stderr);
});

function terminal(root, entries) {
  return new Promise((resolve, reject) => {
    // macOS script(1) requires its own stdin to be a terminal. Ruby's standard
    // PTY module provides an actual terminal without a downloaded dependency.
    const bridge = `
      STDOUT.sync = true
      reader, writer, pid = PTY.spawn(*ARGV)
      Thread.new do
        begin
          loop { writer.write(STDIN.readpartial(4096)); writer.flush }
        rescue EOFError, Errno::EIO, Errno::EPIPE
        end
      end
      begin
        loop { STDOUT.write(reader.readpartial(4096)) }
      rescue EOFError, Errno::EIO
      end
      Process.wait(pid)
      exit($?.exitstatus || 1)
    `;
    const child = spawn("/usr/bin/ruby", ["-rpty", "-e", bridge, process.execPath, script], {
      env: { ...process.env, HOME: root }, stdio: ["pipe", "pipe", "pipe"],
    });
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    let output = "";
    let next = 0;
    const timeout = setTimeout(() => { child.kill("SIGTERM"); reject(new Error("synthetic_terminal_timeout")); }, 8000);
    const read = (data) => {
      output += data.toString("utf8");
      if (next < entries.length && output.includes(entries[next][0])) {
        child.stdin.write(entries[next][1]);
        next++;
      }
    };
    child.stdout.on("data", read);
    child.stderr.on("data", read);
    child.once("error", error => { clearTimeout(timeout); reject(error); });
    child.once("close", code => { clearTimeout(timeout); resolve({ code, output, sent: next }); });
  });
}

test("real macOS terminal input does not echo credentials and saves once", { skip: process.platform !== "darwin" }, async () => {
  const root = home();
  const result = await terminal(root, [["Client ID: ", `${id}\r`], ["Client Secret: ", `${secret}\r`], ["Client Secret（確認のためもう一度）: ", `${secret}\r`]]);
  assert.equal(result.sent, 3);
  assert.match(result.output, /OK: Slackログイン用/);
  redacted(result.output);
  assert.equal(checkCredentials(root), true);
});

test("terminal mismatch and cancellation save no credential file", { skip: process.platform !== "darwin" }, async () => {
  for (const cancelled of [false, true]) {
    const root = home();
    const entries = cancelled ? [["Client ID: ", "\x03"]] : [
      ["Client ID: ", `${id}\r`], ["Client Secret: ", `${secret}\r`],
      ["Client Secret（確認のためもう一度）: ", "synthetic-mismatch-secret-00000000\r"],
    ];
    const result = await terminal(root, entries);
    assert.match(result.output, /ERROR:/);
    redacted(result.output);
    assert.equal(fs.existsSync(credentialPath(root)), false);
  }
});
