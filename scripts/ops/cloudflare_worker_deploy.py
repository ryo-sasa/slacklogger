#!/usr/bin/env python3
"""用途: NixOS から本番の Cloudflare Worker を照合・dry-run・反映・確認する。手順は docs/ops/worker-ui-deploy-runbook.md §3.5。

実行（Node は nix shell で用意する。--check-files は Node も不要）:
  nix shell nixpkgs#nodejs_22 -c python3 -B scripts/ops/cloudflare_worker_deploy.py <モード> ...

モード（1 つだけ指定する）:
  --check-files  置き場の権限・形式と設定の sha256 を調べる。通信しない
  --dry-run      書庫の照合、npm ci、wrangler の dry-run。トークンを読まず、Cloudflare に接続しない
  --status       配信中の版が --expect-version と同じかを確かめる（読み取り）
  --deploy       版の確認 → dry-run → 反映 → 版と応答の確認（反映のたびに利用者の承認が要る）
  --rollback     --expect-version の版から --to-version の版へ戻す（利用者の承認が要る）

秘密の扱い: トークンとアカウント ID は置き場のファイルから読み、wrangler の子プロセスの環境変数にだけ渡す。
wrangler の出力は表示も保存もしない（メールアドレス、公開 URL、アカウント ID が出るため）。
表示するのは合否、版の先頭 8 文字、指紋、HTTP の状態と、失敗したときの伏せ字にした末尾の行だけ。
失敗しても自動では戻さず、戻し方を表示して止まる。
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import urllib.error
import urllib.request
from pathlib import Path, PurePosixPath

DEFAULT_SECRETS_DIR = Path.home() / ".config" / "slacklogger-cloudflare"
TOKEN_FILE = "api-token"
ACCOUNT_FILE = "account-id"
CONFIG_FILE = "wrangler.local.trial.toml"
CONFIG_SHA256_PREFIX = "5c55a41e31da"
WRANGLER_VERSION = "4.153.0"
DEPLOY_VAR = "PRIVATE_PROXY_ENABLED:true"
BINDING_NAMES = ("RUST_WEB", "ASSETS", "PUBLIC_ORIGIN", "PRIVATE_PROXY_ENABLED", "PRIVATE_ORIGIN")
WEB_UI = "apps/slacklogger/web-ui"
WORKER_DIR = "deploy/cloudflare"
BUNDLE_FILES = frozenset(
    [f"{WEB_UI}/{n}" for n in (".assetsignore", "app.js", "emoji-data.js", "favicon.svg", "index.html", "robots.txt", "slack-mrkdwn.js", "style.css")]
    + [f"{WORKER_DIR}/{n}" for n in ("package-lock.json", "package.json", "worker.mjs")]
)
# 戻し先の版に無いことがある経路。戻した後の確認では 404 も合格にする。
ROUTES_ADDED_LATER = frozenset({"/emoji-data.js", "/favicon.svg"})
ROUTES = (
    ("/", "index.html"),
    ("/app.js", "app.js"),
    ("/style.css", "style.css"),
    ("/slack-mrkdwn.js", "slack-mrkdwn.js"),
    ("/emoji-data.js", "emoji-data.js"),
    ("/robots.txt", "robots.txt"),
    ("/favicon.svg", "favicon.svg"),
)
_ZERO = "00000000-0000-0000-0000-000000000001"
STATUSES = (
    ("/auth/slack/config", 200, "ログインの設定"),
    ("/api/v1/me", 401, "未ログインの API"),
    (f"/api/v1/workspaces/{_ZERO}/files/{_ZERO}/content", 401, "未ログインの添付"),
)
CHECK_ATTEMPTS = 2
CHECK_WAIT_SECONDS = 60


class Stop(Exception):
    """ここで止める。メッセージは表示してよい内容だけにする。"""


def say(text: str) -> None:
    print(text, flush=True)


def plain(text: str) -> str:
    """色の制御文字を除く（NO_COLOR を指定しても wrangler が付けることがある）。"""
    return re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", text)


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


# --- 置き場の検査 ---

def check_private(path: Path, mode: int, *, directory: bool = False) -> None:
    label = path.name
    try:
        info = os.lstat(path)
    except FileNotFoundError:
        raise Stop(f"{label}: ありません") from None
    if not (stat.S_ISDIR if directory else stat.S_ISREG)(info.st_mode):
        raise Stop(f"{label}: {'ディレクトリ' if directory else '通常のファイル'}ではありません（symlink は不可）")
    if info.st_uid != os.getuid():
        raise Stop(f"{label}: 所有者が実行ユーザーではありません")
    if stat.S_IMODE(info.st_mode) != mode:
        raise Stop(f"{label}: 権限を {mode:o} にしてください（今は {stat.S_IMODE(info.st_mode):o}）")


def read_value(directory: Path, name: str, pattern: str) -> str:
    check_private(directory, 0o700, directory=True)
    check_private(directory / name, 0o600)
    text = (directory / name).read_bytes().decode("ascii", errors="replace")
    value = text[:-1] if text.endswith("\n") else text
    if not re.fullmatch(pattern, value):
        raise Stop(f"{name}: 形式が違います（中身は表示しません）")
    return value


def read_credentials(directory: Path) -> dict[str, str]:
    return {
        "CLOUDFLARE_API_TOKEN": read_value(directory, TOKEN_FILE, r"[A-Za-z0-9_-]{30,200}"),
        "CLOUDFLARE_ACCOUNT_ID": read_value(directory, ACCOUNT_FILE, r"[0-9a-f]{32}"),
    }


def load_config(directory: Path, expected_prefix: str) -> tuple[Path, dict]:
    check_private(directory, 0o700, directory=True)
    path = directory / CONFIG_FILE
    check_private(path, 0o600)
    if not re.fullmatch(r"[0-9a-f]{12,64}", expected_prefix) or not sha256_file(path).startswith(expected_prefix):
        raise Stop(f"{CONFIG_FILE}: sha256 が期待の値と違います")
    config = tomllib.loads(path.read_text(encoding="utf-8"))
    # [build] はトークンを持つプロセスから任意のコマンドを実行できるので受け付けない
    if "build" in config or "env" in config:
        raise Stop(f"{CONFIG_FILE}: [build] と [env] は使えません")
    if config.get("main") != "worker.mjs" or config.get("assets", {}).get("directory") != f"../../{WEB_UI}":
        raise Stop(f"{CONFIG_FILE}: main か assets の場所が想定と違います")
    if [v.get("binding") for v in config.get("vpc_services", [])] != ["RUST_WEB"]:
        raise Stop(f"{CONFIG_FILE}: VPC Service のバインディングが想定と違います")
    if not str(config.get("vars", {}).get("PUBLIC_ORIGIN", "")).startswith("https://"):
        raise Stop(f"{CONFIG_FILE}: PUBLIC_ORIGIN が https ではありません")
    return path, config


# --- 書庫 ---

def extract_bundle(archive: Path, expected_sha256: str, destination: Path) -> Path:
    data_hash = sha256_file(archive)
    if data_hash != expected_sha256:
        raise Stop("書庫の sha256 が違います")
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        tops = set()
        for member in members:
            parts = PurePosixPath(member.name).parts
            if not (member.isdir() or member.isreg()) or not parts or member.name.startswith("/") or ".." in parts:
                raise Stop("書庫に想定外の項目があります")
            tops.add(parts[0])
        if len(tops) != 1:
            raise Stop("書庫の最上位が 1 つではありません")
        tar.extractall(destination, filter="data")
    root = destination / tops.pop()
    listed: dict[str, str] = {}
    try:
        for line in (root / "SHA256SUMS").read_text(encoding="utf-8").splitlines():
            digest, name = line.split(None, 1)
            listed[name.lstrip("*")] = digest
    except (OSError, ValueError):
        raise Stop("SHA256SUMS を読めません") from None
    actual = {p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_file()} - {"SHA256SUMS"}
    if actual != BUNDLE_FILES or set(listed) != BUNDLE_FILES:
        raise Stop("書庫のファイルの一覧が想定の 9 個と違います")
    if any(sha256_file(root / name) != digest for name, digest in listed.items()):
        raise Stop("書庫の中のファイルの sha256 が違います")
    return root


# --- 子プロセス ---

def base_env(home: Path) -> dict[str, str]:
    """親の環境変数は引き継がない。HOME も作業用にして、手元の認証や設定を読ませない。"""
    env = {name: os.environ[name] for name in ("PATH", "LANG", "SSL_CERT_FILE", "NIX_SSL_CERT_FILE") if name in os.environ}
    env.update(
        HOME=str(home),
        XDG_CONFIG_HOME=str(home / "config"),
        XDG_CACHE_HOME=str(home / "cache"),
        CI="true",
        FORCE_COLOR="0",
        NO_COLOR="1",
        WRANGLER_SEND_METRICS="false",
        WRANGLER_SEND_ERROR_REPORTS="false",
        WRANGLER_WRITE_LOGS="false",
        WRANGLER_LOG_SANITIZE="true",
        CLOUDFLARE_LOAD_DEV_VARS_FROM_DOT_ENV="false",
    )
    return env


def redact(text: str, secrets: list[str]) -> str:
    text = plain(text)
    for secret in sorted((s for s in secrets if s), key=len, reverse=True):
        text = text.replace(secret, "<伏せ字>")
    for pattern in (
        r"[A-Za-z][A-Za-z0-9+.-]*://\S+",
        r"[\w.+-]+@[\w-]+(?:\.[\w-]+)+",
        r"(?:[\w-]+\.)+(?:workers\.dev|cloudflare\.com|internal|invalid)\b",
        r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}",
        r"(?<![A-Za-z0-9_-])(?=[A-Za-z0-9_-]*\d)[A-Za-z0-9_-]{24,}",
    ):
        text = re.sub(pattern, "<伏せ字>", text)
    return text


class Wrangler:
    def __init__(self, node: str, root: Path, home: Path, config: Path, hidden: list[str]):
        self.node = node
        self.cwd = root / WORKER_DIR
        self.home = home
        self.config = config.name
        self.hidden = hidden
        self.credentials: dict[str, str] = {}

    def authenticate(self, credentials: dict[str, str]) -> None:
        self.credentials = credentials
        self.hidden.extend(credentials.values())

    def argv(self, *args: str) -> list[str]:
        return [self.node, "node_modules/wrangler/bin/wrangler.js", *args]

    def deploy_args(self, *, dry_run: bool) -> list[str]:
        args = ["deploy", "--config", self.config, "--var", DEPLOY_VAR]
        if dry_run:
            args += ["--dry-run", "--outdir", "../../dryrun"]
        return args

    def run(self, args: list[str], *, auth: bool, timeout: int = 600) -> subprocess.CompletedProcess:
        env = base_env(self.home)
        if auth:
            env.update(self.credentials)
        try:
            result = subprocess.run(self.argv(*args), cwd=self.cwd, env=env, stdin=subprocess.DEVNULL,
                                    capture_output=True, text=True, errors="replace", timeout=timeout)
        except subprocess.TimeoutExpired:
            raise Stop(f"wrangler {args[0]} が {timeout} 秒で終わりません") from None
        result.stdout, result.stderr = plain(result.stdout), plain(result.stderr)
        return result

    def failure_tail(self, result: subprocess.CompletedProcess) -> str:
        lines = [l for l in redact(result.stdout + "\n" + result.stderr, self.hidden).splitlines() if l.strip()]
        return "\n".join("  | " + line for line in lines[-20:])

    def checked(self, args: list[str], *, auth: bool, label: str) -> subprocess.CompletedProcess:
        result = self.run(args, auth=auth)
        if result.returncode != 0:
            say(self.failure_tail(result))
            raise Stop(f"{label}が失敗しました（終了コード {result.returncode}）")
        return result

    def json_output(self, args: list[str], label: str):
        result = self.checked([*args, "--config", self.config, "--json"], auth=True, label=label)
        try:
            return json.loads(result.stdout)
        except ValueError:
            raise Stop(f"{label}の出力を JSON として読めません") from None

    def current_version(self) -> str:
        data = self.json_output(["deployments", "status"], "配信中の版の確認")
        try:
            versions = [(str(v["version_id"]), v["percentage"]) for v in data["versions"]]
        except (KeyError, TypeError):
            raise Stop("配信中の版の出力の形が想定と違います") from None
        if len(versions) != 1 or versions[0][1] != 100:
            raise Stop("配信中の版が 1 つ（100%）ではありません")
        return versions[0][0]

    def find_version(self, prefix: str) -> str:
        data = self.json_output(["deployments", "list"], "版の一覧の取得")
        try:
            found = {str(v["version_id"]) for d in data for v in d["versions"] if str(v["version_id"]).startswith(prefix)}
        except (KeyError, TypeError):
            raise Stop("版の一覧の出力の形が想定と違います") from None
        if len(found) != 1:
            raise Stop(f"戻し先の版が一覧で 1 つに決まりません（{len(found)} 件）")
        return found.pop()


def require_version(wrangler: Wrangler, expected: str) -> str:
    current = wrangler.current_version()
    if not current.startswith(expected):
        raise Stop(f"配信中の版は {current[:8]} で、期待の {expected[:8]} と違います")
    say(f"OK 配信中の版 {current[:8]}")
    return current


def install(npm: str, node: str, wrangler: Wrangler) -> None:
    env = base_env(wrangler.home)
    result = subprocess.run([npm, "ci", "--ignore-scripts", "--no-audit", "--no-fund"], cwd=wrangler.cwd, env=env,
                            stdin=subprocess.DEVNULL, capture_output=True, text=True, errors="replace", timeout=600)
    if result.returncode != 0:
        say(wrangler.failure_tail(result))
        raise Stop("npm ci が失敗しました")
    version = wrangler.checked(["--version"], auth=False, label="wrangler の版の確認").stdout.strip()
    if version != WRANGLER_VERSION:
        raise Stop(f"wrangler の版が {WRANGLER_VERSION} ではありません")
    say(f"OK npm ci、wrangler {WRANGLER_VERSION}")


def dry_run(wrangler: Wrangler, asset_count: int) -> None:
    result = wrangler.checked(wrangler.deploy_args(dry_run=True), auth=False, label="dry-run")
    output = result.stdout + result.stderr
    wanted = [f"Read {asset_count} files from the assets directory", "--dry-run: exiting now.", *BINDING_NAMES]
    missing = [text for text in wanted if text not in output]
    if missing:
        say(wrangler.failure_tail(result))
        raise Stop("dry-run の出力に無いもの: " + ", ".join(missing))
    say(f"OK dry-run（assets {asset_count} ファイル、バインディングと変数 {len(BINDING_NAMES)} 個）")


# --- 公開側の確認 ---

class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def http_get(url: str) -> tuple[int, bytes]:
    opener = urllib.request.build_opener(_NoRedirect)
    request = urllib.request.Request(url, headers={"User-Agent": "deploy-check/1.0"})
    try:
        with opener.open(request, timeout=30) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()
    except (OSError, ValueError):
        return 0, b""


def check_public(origin: str, expected: dict[str, str] | None, get=http_get) -> bool:
    """expected が無い場合（戻した後）は、指紋を表示するだけで合否に含めない。"""
    ok = True
    for route, name in ROUTES:
        status, body = get(origin + route)
        digest = hashlib.sha256(body).hexdigest()
        if expected is None:
            good = status == 200 or (status == 404 and route in ROUTES_ADDED_LATER)
            say(f"{'OK' if good else 'NG'} {route} {status} {digest[:12]}")
        else:
            good = status == 200 and digest == expected[name]
            say(f"{'OK' if good else 'NG'} {route} {status} {digest[:12]}（期待 {expected[name][:12]}）")
        ok &= good
    for route, want, label in STATUSES:
        status, _ = get(origin + route)
        say(f"{'OK' if status == want else 'NG'} {label} {status}（期待 {want}）")
        ok &= status == want
    return ok


def check_public_with_retry(origin: str, expected: dict[str, str] | None) -> bool:
    for attempt in range(CHECK_ATTEMPTS):
        if check_public(origin, expected, http_get):
            return True
        if attempt + 1 < CHECK_ATTEMPTS:
            say(f"{CHECK_WAIT_SECONDS} 秒待ってもう一度確かめます")
            time.sleep(CHECK_WAIT_SECONDS)
    return False


def rollback_help(args, previous: str, current: str) -> str:
    return (
        "戻し方（利用者の承認を得てから実行する）:\n"
        "  nix shell nixpkgs#nodejs_22 -c python3 -B scripts/ops/cloudflare_worker_deploy.py --rollback"
        f" --bundle {args.bundle} --bundle-sha256 {args.bundle_sha256}"
        f" --expect-version {current[:8]} --to-version {previous[:8]}"
    )


def deploy(args, wrangler: Wrangler, origin: str, expected: dict[str, str], asset_count: int) -> None:
    previous = require_version(wrangler, args.expect_version)
    dry_run(wrangler, asset_count)
    say("反映します")
    try:
        result = wrangler.run(wrangler.deploy_args(dry_run=False), auth=True)
        found = re.search(r"Current Version ID:\s*([0-9a-f]{8}-[0-9a-f-]{27})", result.stdout)
        if result.returncode != 0 or not found:
            say(wrangler.failure_tail(result))
            raise Stop(f"反映の成功を確認できません（終了コード {result.returncode}）")
        new = found.group(1)
        say(f"反映した版 {new[:8]}（戻し先 {previous[:8]}）")
        require_version(wrangler, new)
        if not check_public_with_retry(origin, expected):
            raise Stop("公開側の確認が不合格です")
    except Stop:
        # 途中で失敗しても版が切り替わっていることがあるので、今の版を調べてから戻し方を出す
        try:
            now = wrangler.current_version()
        except Stop:
            say("今の版を確認できません。--status で確かめてください")
            say(rollback_help(args, previous, "<今の版>"))
        else:
            if now == previous:
                say(f"配信中の版は {previous[:8]} のままです")
            else:
                say(rollback_help(args, previous, now))
        raise
    say("OK 反映と確認が終わりました。画面の確認は利用者が行います")


def rollback(args, wrangler: Wrangler, origin: str) -> None:
    require_version(wrangler, args.expect_version)
    target = wrangler.find_version(args.to_version)
    wrangler.checked(["rollback", target, "--config", wrangler.config, "--message", "rollback", "--yes"],
                     auth=True, label="rollback ")
    require_version(wrangler, target)
    if not check_public_with_retry(origin, None):
        raise Stop("戻した後の応答の確認が不合格です")
    say("OK 戻しました。指紋は戻し先の版の記録と比べてください")


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0], allow_abbrev=False)
    mode = parser.add_mutually_exclusive_group(required=True)
    for name in ("check-files", "dry-run", "status", "deploy", "rollback"):
        mode.add_argument(f"--{name}", dest="mode", action="store_const", const=name)
    parser.add_argument("--bundle", type=Path, help="Worker の書庫（.tar.gz）")
    parser.add_argument("--bundle-sha256", help="書庫の sha256（64 桁）")
    parser.add_argument("--expect-version", help="今の配信中の版の先頭 8 文字以上")
    parser.add_argument("--to-version", help="--rollback の戻し先の版の先頭 8 文字以上")
    parser.add_argument("--secrets-dir", type=Path, default=DEFAULT_SECRETS_DIR)
    parser.add_argument("--config-sha256", default=CONFIG_SHA256_PREFIX, help="本番用の設定の sha256（先頭 12 桁以上）")
    args = parser.parse_args(argv)
    required = [] if args.mode == "check-files" else ["bundle", "bundle_sha256"]
    if args.mode in ("status", "deploy", "rollback"):
        required.append("expect_version")
    if args.mode == "rollback":
        required.append("to_version")
    for name in required:
        if getattr(args, name) is None:
            parser.error(f"--{args.mode} には --{name.replace('_', '-')} が要ります")
    for name in ("expect_version", "to_version"):
        value = getattr(args, name)
        if value is not None and not re.fullmatch(r"[0-9a-f]{8}[0-9a-f-]{0,28}", value):
            parser.error(f"--{name.replace('_', '-')} は版の ID の先頭 8 文字以上にします")
    return args


def run(args: argparse.Namespace) -> None:
    secrets_dir = args.secrets_dir
    config_path, config = load_config(secrets_dir, args.config_sha256)
    say(f"OK 本番用の設定 {sha256_file(config_path)[:12]}")
    if args.mode == "check-files":
        read_credentials(secrets_dir)
        say("OK 置き場の権限と、トークン・アカウント ID の形式")
        return
    # 反映や確認で使う前に、置き場の不備を先に見つける
    credentials = None if args.mode == "dry-run" else read_credentials(secrets_dir)
    node, npm = shutil.which("node"), shutil.which("npm")
    if not node or not npm:
        raise Stop("node と npm がありません。nix shell nixpkgs#nodejs_22 -c で実行してください")
    with tempfile.TemporaryDirectory(prefix="worker-deploy-") as temporary:
        work = Path(temporary)
        home = work / "home"
        home.mkdir(mode=0o700)
        (work / "bundle").mkdir()
        root = extract_bundle(args.bundle, args.bundle_sha256, work / "bundle")
        say(f"OK 書庫の照合（{len(BUNDLE_FILES)} ファイル）")
        local_config = root / WORKER_DIR / CONFIG_FILE
        shutil.copyfile(config_path, local_config)
        os.chmod(local_config, 0o600)
        values = config.get("vars", {})
        hidden = [str(values.get(k, "")) for k in ("PUBLIC_ORIGIN", "PRIVATE_ORIGIN")]
        hidden += [str(v.get("service_id", "")) for v in config.get("vpc_services", [])]
        wrangler = Wrangler(node, root, home, local_config, hidden)
        install(npm, node, wrangler)
        asset_count = sum(1 for name in BUNDLE_FILES if name.startswith(WEB_UI + "/"))
        if args.mode == "dry-run":
            dry_run(wrangler, asset_count)
            return
        wrangler.authenticate(credentials)
        origin = values["PUBLIC_ORIGIN"].rstrip("/")
        if args.mode == "status":
            require_version(wrangler, args.expect_version)
        elif args.mode == "deploy":
            expected = {name: sha256_file(root / WEB_UI / name) for _, name in ROUTES}
            deploy(args, wrangler, origin, expected, asset_count)
        else:
            rollback(args, wrangler, origin)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        run(args)
    except Stop as error:
        say(f"停止: {error}")
        return 1
    except Exception as error:  # 例外の本文にはパス以外の値が入りうるので、種類だけを出す
        say(f"停止: 想定外の失敗（{type(error).__name__}）")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
