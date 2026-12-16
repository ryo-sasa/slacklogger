#!/usr/bin/env bash
# Slack の bot token と Sign in with Slack の Client ID・Client Secret を、利用者 slacklogger の
# 0600 のファイルに保存する。入力は画面に出さない。cursor の署名鍵もここで作る。
#   sudo -u slacklogger deploy/workspace-vm/save-secrets.sh
set -euo pipefail
umask 077
SECRETS=/var/lib/slacklogger/secrets
[[ -d $SECRETS && -O $SECRETS ]] || { echo "save-secrets: $SECRETS がありません（setup-db.sh を先に実行）" >&2; exit 1; }

save_new() { # path value
  if [[ -e $1 ]]; then echo "save-secrets: $1 は既にあります。作り直すときは消してから実行してください" >&2; return 0; fi
  printf '%s\n' "$2" > "$1"
  chmod 0600 "$1"
  echo "save-secrets: $1 を保存しました"
}

if [[ ! -e $SECRETS/slack-bot-token ]]; then
  read -r -s -p 'Bot User OAuth Token（xoxb-…）: ' bot; echo
  [[ $bot == xoxb-* ]] || { echo "save-secrets: xoxb- で始まる token を入れてください" >&2; exit 1; }
  save_new "$SECRETS/slack-bot-token" "$bot"
  unset bot
fi
if [[ ! -e $SECRETS/slack-oidc-client.json ]]; then
  read -r -p 'Client ID: ' client_id
  read -r -s -p 'Client Secret: ' client_secret; echo
  [[ -n $client_id && -n $client_secret ]] || { echo "save-secrets: 空の値は保存しません" >&2; exit 1; }
  save_new "$SECRETS/slack-oidc-client.json" "$(printf '%s\n%s\n' "$client_id" "$client_secret" | python3 -c 'import json,sys; i, s = sys.stdin.read().splitlines()[:2]; print(json.dumps({"version": 1, "client_id": i, "client_secret": s}))')"
  unset client_secret
fi
[[ -e $SECRETS/cursor.key ]] || save_new "$SECRETS/cursor.key" "$(openssl rand -hex 32)"
