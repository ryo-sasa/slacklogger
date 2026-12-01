#!/usr/bin/env python3
"""書庫に入ったファイルの、キーの名前だけを取り出す。値は取り出さない。`k22_file_archive.py keys` が使う。

出力に使うのは次の 3 つだけ。
- キーの名前のうち、リポジトリのコードと文書でもキーの位置にあるものか、環境変数の形の大文字の名前。
- この道具が決めた、秘密らしい区分の語。
- 件数。
キーの位置には、チャンネル名、Slack の ID、`=` を含む値の一部も来る。それ以外の語は名前を出さない。
残る限界：リポジトリでキーに使っている語（random・team など）と同じチャンネル名がキーの位置にあれば、出る。
"""
from __future__ import annotations

import collections
import os
import re
import subprocess

# 語を集める場所。試験の合成の値が入る場所は除く。
VOCABULARY_DIRS = ("apps", "config", "crates", "deploy", "docs", "migrations", "scripts", "services")
NOT_VOCABULARY = {"tests", "test", "fixtures"}

NAME = r"[A-Za-z_][A-Za-z0-9_.-]{0,63}"
# 行の先頭の「名前=」「名前:」。export などの後と、YAML の「- 」の後も。
LINE_KEY = re.compile(r"^\s*(?:(?:export|declare|local|readonly)\s+(?:-[A-Za-z]+\s+)?|-\s+|\$(?:env:|script:|global:)?)?"
                      r"[\"']?(" + NAME + r")[\"']?[ \t]*(?:=(?!=)|:(?![:/\\])|\+=)")
# JSON と辞書の、引用符で囲んだキー。
QUOTED_KEY = re.compile(r"[\"'](" + NAME + r")[\"']\]?[ \t]*(?::(?!:)|=>)")
ENV_LINE = re.compile(r"^\s*Environment\s*=(.*)$")
ENV_NAME = re.compile(r"(?:^|[\s\"'])(" + NAME + r")=")
FLAG = re.compile(r"(?<![^\s\"'=])--(" + NAME + r")")
XML_ELEMENT = re.compile(r"<(" + NAME + r")(?=[\s/>]|$)")
XML_ATTRIBUTE = re.compile(r"\s(" + NAME + r")=[\"']")
# 行の途中の代入と、名前の後に空白と何かが続く形（`requirepass 値`・`-Token 値`）。秘密らしい名前だけを拾う。
# 英文にも当たる。確かめるファイルが増えるだけなので、そのままにする。
INLINE = (re.compile(r"(?<![A-Za-z0-9_.-])(" + NAME + r")[\"']?[ \t]*[:=]"),
          re.compile(r"(?<![A-Za-z0-9_])(" + NAME + r")[\"']?(?=[ \t]+\S)"))
# `private` は入れない。private_key は key で当たり、systemd の PrivateTmp などは秘密でない。
# pass・pw・session は、後に英字が続かないものだけ。passed・sessions などは数えない。
SECRET_WORD = re.compile(r"(?i)password|passwd|passphrase|pwd|secret|token|cookie|credential|bearer|authorization"
                         r"|auth|salt|webhook|conninfo|dsn|key|pass(?![a-z])|pw(?![a-z])|session(?![a-z])")
SECTION = re.compile(r"^\[[^\]]*\]$")
LONG_HEX = re.compile(r"[0-9a-fA-F]{16}")
COMMENT_STARTS = ("#", ";", "//", "<!--")
# 語を集めるときだけ使う。Rust の公開の項目と、環境変数の形の名前。Slack のチャンネル名には大文字を使えない。
RUST_FIELD = re.compile(r"^\s*pub(?:\([a-z:]+\))?\s+(" + NAME + r")\s*:")
ENV_STYLE = re.compile(r"(?<![A-Za-z0-9_])[A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+(?![A-Za-z0-9_])")


class VocabularyError(Exception):
    pass


def repository_vocabulary(repositories) -> set:
    """git が追跡するコードと文書で、キーの位置にある名前と、環境変数の形の名前。説明の文の語は入れない。"""
    words: set = set()
    for repository in repositories:
        done = subprocess.run(["git", "-C", str(repository), "ls-files", "-z", "--", *VOCABULARY_DIRS],
                              capture_output=True)
        if done.returncode != 0:
            raise VocabularyError("vocabulary_not_a_repository")
        for relative in done.stdout.decode("utf-8", "surrogateescape").split("\0"):
            if not relative or NOT_VOCABULARY.intersection(relative.split("/")):
                continue
            try:
                with open(os.path.join(str(repository), relative), "rb") as fh:
                    data = fh.read()
            except OSError:
                continue
            if b"\0" in data:
                continue
            text = data.decode("utf-8", "replace")
            words.update(ENV_STYLE.findall(text))
            for line in text.split("\n"):
                found = names_in(line, relative.endswith(".xml")) + RUST_FIELD.findall(line)
                words.update(word.rstrip(".-") for word in found)
    if not words:
        raise VocabularyError("vocabulary_empty")
    return words


def decode(data: bytes) -> tuple:
    """(本文, 文字コードの印)。Windows のタスクの XML などは UTF-16。"""
    if data[:2] in (b"\xff\xfe", b"\xfe\xff"):
        return data.decode("utf-16", "replace"), "utf-16"
    return data.decode("utf-8-sig", "replace"), None


def names_in(line: str, is_xml: bool) -> list:
    """キーの位置にある名前。"""
    found = []
    first = LINE_KEY.match(line)
    if first:
        found.append(first.group(1))
    found += QUOTED_KEY.findall(line)
    environment = ENV_LINE.match(line)
    if environment:
        found += ENV_NAME.findall(environment.group(1))
    found += FLAG.findall(line)
    if is_xml:
        found += XML_ELEMENT.findall(line) + XML_ATTRIBUTE.findall(line)
    return found


def describe(name: str, data: bytes, vocabulary: set, is_identifier) -> dict:
    """1 ファイルの行数とキーの名前。is_identifier は、Slack の ID と UUID を見分ける。"""
    text, encoding = decode(data)
    lines = text.split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    is_xml = name.lower().endswith(".xml") or text.lstrip().startswith("<")
    names: set = set()
    inline: set = set()
    unkeyed = 0
    for line in lines:
        stripped = line.strip()
        for pattern in INLINE:
            inline.update(found for found in pattern.findall(line) if SECRET_WORD.search(found))
        # コメントの中は、秘密らしい名前だけを上の行で拾う。
        if not stripped or stripped.startswith(COMMENT_STARTS):
            continue
        here = names_in(line, is_xml)
        names.update(here)
        if not here and not SECTION.match(stripped) and any(c.isalnum() for c in stripped):
            unkeyed += 1

    def visible(word):
        word = word.rstrip(".-")
        return word in vocabulary and not is_identifier(word) and not LONG_HEX.search(word)

    everything = {word.rstrip(".-") for word in names | inline}
    shown = {word for word in everything if visible(word)}
    hidden = everything - shown
    # ID の形の名前の中も探す。`DBPASSWORD1` のような名前も ID の形になる。出るのは区分の語だけ。
    hidden_words: collections.Counter = collections.Counter()
    for word in hidden:
        hidden_words.update({match.lower() for match in SECRET_WORD.findall(word)})
    # 区分ごとの、秘密らしい名前の数。名前を出すものと出さないものの合計。
    secret_words = collections.Counter(hidden_words)
    for word in shown:
        secret_words.update({match.lower() for match in SECRET_WORD.findall(word)})
    return {"lines": len(lines), "unkeyed": unkeyed, "keys": sorted(shown),
            "secret_words": dict(sorted(secret_words.items())),
            "secretish": sorted(word for word in shown if SECRET_WORD.search(word)),
            "hidden": len(hidden), "hidden_secretish": dict(sorted(hidden_words.items())),
            "encoding": encoding, "nul": "\0" in text}
