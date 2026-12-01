"""`pc06_keep_check.py` が ssh の標準入力で渡す、06PC で動く側。直接は実行しない。読み取りだけ。

呼び出し元が `CONFIG = {'roots': [...]}` を足す。項目ごとに JSON の 1 行を出す：[種類, 権限, 値, パス]。
種類は d（ディレクトリ）・f（ファイル。値は SHA-256）・l（symlink。値は参照先の SHA-256）・o（ほか）。
"""
import hashlib
import json
import os
import socket
import stat
import sys

HOME = '/home/slackdev'
HOST = 'SEISAKUHP-06'


def entry(path, relative):
    info = os.lstat(path)
    mode = '%o' % stat.S_IMODE(info.st_mode)
    if stat.S_ISLNK(info.st_mode):
        target = os.readlink(path).encode('utf-8', 'surrogateescape')
        return ['l', '-', hashlib.sha256(target).hexdigest(), relative]
    if stat.S_ISDIR(info.st_mode):
        return ['d', mode, '-', relative]
    if not stat.S_ISREG(info.st_mode):
        return ['o', mode, '-', relative]
    digest = hashlib.sha256()
    with open(path, 'rb') as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b''):
            digest.update(chunk)
    return ['f', mode, digest.hexdigest(), relative]


def main(config):
    prefix = os.environ.get('PC06_KEEP_PREFIX', '')
    # ホスト名の置き換えは試験だけ。PREFIX が無ければ読まない。
    host = (os.environ.get('PC06_KEEP_HOSTNAME') if prefix else None) or socket.gethostname()
    if host.upper() != HOST:
        print('ERR|host_mismatch', file=sys.stderr)
        return 3
    count = 0
    try:
        for root in config['roots']:
            top = prefix + HOME + '/' + root
            # 起点が無いときは何も出さない。基準の項目が「消えた」になる。
            if not os.path.lexists(top):
                continue
            stack = [(top, root)]
            while stack:
                path, relative = stack.pop()
                row = entry(path, relative)
                print(json.dumps(row))
                count += 1
                if row[0] == 'd':
                    with os.scandir(path) as it:
                        stack.extend((child.path, relative + '/' + child.name) for child in it)
    except OSError:
        # 読めないものがあると、同じかどうかを決められない。
        print('ERR|unreadable', file=sys.stderr)
        return 1
    print(json.dumps(['DONE', count]))
    return 0


if __name__ == '__main__':
    sys.exit(main(globals().get('CONFIG') or {}))
