#!/usr/bin/env python3
"""iamcal/emoji-data の emoji.json から、画面で使う絵文字の対応表を作る。

  python3 scripts/generate_emoji_data.py <emoji.json> apps/slacklogger/web-ui/emoji-data.js

元データ: https://github.com/iamcal/emoji-data v16.0.0（MIT License、Copyright (c) 2013 Cal Henderson）
emoji.json の SHA-256: 1d602e65be88772bf8cc368ce16b855d719eeddbafe128d471b80203f494d29f
"""

import hashlib
import json
import sys

SOURCE_SHA256 = "1d602e65be88772bf8cc368ce16b855d719eeddbafe128d471b80203f494d29f"
TONES = ["1F3FB", "1F3FC", "1F3FD", "1F3FE", "1F3FF"]


def text(codes):
    return "".join(chr(int(code, 16)) for code in codes)


def toned(codes, tone):
    """肌の色は最初の文字の直後に入り、異体字の指定を置き換える。"""
    rest = codes[2:] if codes[1:2] == ["FE0F"] else codes[1:]
    return [codes[0], tone] + rest


def build(data):
    names, tonable, exceptions = {}, [], {}
    for item in data:
        codes = item["unified"].split("-")
        variations = item.get("skin_variations", {})
        for name in item["short_names"]:
            names[name] = text(codes)
            if all(tone in variations for tone in TONES):
                tonable.append(name)
                for number, tone in enumerate(TONES, 2):
                    expected = variations[tone]["unified"].split("-")
                    if toned(codes, tone) != expected:
                        exceptions["%s::skin-tone-%d" % (name, number)] = text(expected)
    return names, sorted(tonable), exceptions


def render(data):
    names, tonable, exceptions = build(data)
    compact = lambda value: json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True)
    return """"use strict";

// scripts/generate_emoji_data.py の出力。手で編集しない。
// 元データ: iamcal/emoji-data v16.0.0（MIT License、Copyright (c) 2013 Cal Henderson）
(function expose(factory) {
  const emoji = factory();
  if (typeof module !== "undefined" && module.exports) module.exports = emoji;
  else window.SlackEmoji = emoji;
})(function createEmoji() {
  const names = %s;
  const tonable = new Set(%s);
  const exceptions = %s;
  const own = (table, key) => Object.prototype.hasOwnProperty.call(table, key) ? table[key] : null;
  // The Unicode text of a standard Slack emoji name, or null for a custom one.
  function lookup(name) {
    const match = /^([^:]+)(?:::skin-tone-([2-6]))?$/.exec(name);
    if (!match) return null;
    const base = own(names, match[1]);
    if (base === null || !match[2]) return base;
    if (!tonable.has(match[1])) return null;
    const special = own(exceptions, name);
    if (special !== null) return special;
    const points = Array.from(base);
    const tone = String.fromCodePoint(0x1f3fb + Number(match[2]) - 2);
    return [points[0], tone, ...points.slice(points[1] === "\\ufe0f" ? 2 : 1)].join("");
  }
  return Object.freeze({ lookup });
});
""" % (compact(names), compact(tonable), compact(exceptions))


def main(argv):
    raw = open(argv[1], "rb").read()
    if hashlib.sha256(raw).hexdigest() != SOURCE_SHA256:
        print("error=source_sha256_mismatch", file=sys.stderr)
        return 2
    data = json.loads(raw)
    names, tonable, exceptions = build(data)
    with open(argv[2], "w", encoding="utf-8") as handle:
        handle.write(render(data))
    print("names=%d tonable=%d exceptions=%d" % (len(names), len(tonable), len(exceptions)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
