#!/usr/bin/env python3
"""Build five editable architecture plates from a shared, offline scene graph.

SVG and draw.io use the same positions, text, icons and edge waypoints. No log
data or network resources are read. Generated outputs stay next to this script.
"""
from __future__ import annotations

import argparse
import base64
import html
import json
import math
import re
import shutil
import struct
import subprocess
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from pathlib import Path

HERE = Path(__file__).resolve().parent
ASSETS = HERE.parent / 'slacklogger-target-architecture' / 'assets' / 'aws'
W, H = 1920, 1200
FONT = 'Hiragino Sans'
INK, MUTED = '#172F40', '#536A79'
TEAL, BLUE, GOLD, RED = '#087F83', '#346EA6', '#AA6B19', '#A84642'
TEAL_BG, BLUE_BG, GOLD_BG = '#EDF7F5', '#EFF5FB', '#FCF6E9'
LINE, BORDER = '#526B7C', '#CCD8DF'

# Original line pictograms: deliberately neutral, not vendor logos.
ICONS = {
    'user': '<circle cx="12" cy="7" r="3"/><path d="M5 21v-3a7 7 0 0 1 14 0v3"/>',
    'chat': '<path d="M3 3h18v13H10l-6 5v-5H3z"/><path d="M7 7h10M7 11h7"/>',
    'folder': '<path d="M2 6V4h8l2 3h10v14H2z"/><path d="M2 10h20"/>',
    'file': '<path d="M5 2h9l5 5v15H5zM14 2v6h5M8 12h8M8 16h8"/>',
    'import': '<path d="M4 3h11l5 5v13H4M15 3v6h5M1 13h12m-4-4 4 4-4 4"/>',
    'sync': '<path d="M20 7A9 9 0 0 0 4 5L2 8m0-5v5h5M4 17a9 9 0 0 0 16 2l2-3m0 5v-5h-5"/>',
    'filter': '<path d="M2 3h20l-8 9v8l-4 2V12z"/>',
    'merge': '<path d="M3 4h5l5 8h8M3 20h5l5-8m4-4 4 4-4 4"/>',
    'db': '<ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M3 5v14c0 4 18 4 18 0V5M3 12c0 4 18 4 18 0"/>',
    'server': '<rect x="3" y="3" width="18" height="7"/><rect x="3" y="14" width="18" height="7"/><path d="M7 6.5h.1M7 17.5h.1M12 6.5h5M12 17.5h5"/>',
    'screen': '<rect x="2" y="3" width="20" height="14"/><path d="M8 22h8M12 17v5M2 7h20"/>',
    'shield': '<path d="m12 2 9 4v6c0 5-5 8-9 10-4-2-9-5-9-10V6zM7 12l3 3 7-7"/>',
    'key': '<circle cx="7" cy="8" r="5"/><path d="m11 12 10 10m-5-5 3-3m-6 0 3-3"/>',
    'vault': '<rect x="2" y="2" width="20" height="20"/><circle cx="12" cy="12" r="5"/><path d="M12 7v10M7 12h10M5 5h1M18 19h1"/>',
    'chip': '<rect x="5" y="5" width="14" height="14"/><rect x="9" y="9" width="6" height="6"/><path d="M8 1v4M16 1v4M8 19v4M16 19v4M1 8h4M1 16h4M19 8h4M19 16h4"/>',
    'clock': '<circle cx="12" cy="12" r="10"/><path d="M12 5v7l5 3"/>',
    'search': '<circle cx="10" cy="10" r="7"/><path d="m15 15 7 7"/>',
    'network': '<circle cx="12" cy="4" r="3"/><circle cx="4" cy="19" r="3"/><circle cx="20" cy="19" r="3"/><path d="m10 7-5 9m9-9 5 9M7 19h10"/>',
    'paperclip': '<path d="m9 17 8-8a3 3 0 0 0-4-4L4 14a5 5 0 0 0 7 7L22 10M7 14l8-8"/>',
    'archive': '<path d="M3 7h18v15H3zM2 2h20v5H2zM9 11h6M12 11v6m-3-3 3 3 3-3"/>',
    'history': '<path d="M3 7a10 10 0 1 1-1 9M1 2v6h6M12 6v6l5 3"/>',
    'check': '<circle cx="12" cy="12" r="10"/><path d="m6 12 4 4 8-8"/>',
    'lock': '<rect x="4" y="10" width="16" height="12"/><path d="M7 10V6a5 5 0 0 1 10 0v4M12 14v4"/>',
    'pause': '<circle cx="12" cy="12" r="10"/><path d="M9 7v10M15 7v10"/>',
    'trash': '<path d="M3 6h18M8 6V2h8v4M5 6l1 16h12l1-16M10 10v8M14 10v8"/>',
    'ticket': '<path d="M2 5h20v5a2 2 0 0 0 0 4v5H2v-5a2 2 0 0 0 0-4zM15 5v3m0 3v2m0 3v3"/>',
    'list': '<path d="M8 5h14M8 12h14M8 19h14M2 5h1M2 12h1M2 19h1"/>',
    'restore': '<path d="M3 5h18v17H3zM7 2h10M7 13l5-5 5 5M12 8v11"/>',
    'power': '<path d="M12 1v11M6 5a10 10 0 1 0 12 0"/>',
    'branch': '<circle cx="6" cy="4" r="2"/><circle cx="18" cy="6" r="2"/><circle cx="6" cy="20" r="2"/><path d="M6 6v12M6 15c0-5 12-2 12-7"/>',
    'audit': '<path d="M4 2h16v20H4zM8 6h8M8 11h8M8 16h5"/>',
}


def icon_uri(name: str, color: str) -> str:
    if name.startswith('aws:'):
        file = {'aws:iam': 'Arch_AWS-Identity-and-Access-Management_64.png',
                'aws:kms': 'Arch_AWS-Key-Management-Service_64.png',
                'aws:trail': 'Arch_AWS-CloudTrail_64.png'}[name]
        return 'data:image/png;base64,' + base64.b64encode((ASSETS / file).read_bytes()).decode()
    svg = (f'<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 24 24">'
           f'<g fill="none" stroke="{color}" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round">'
           f'{ICONS[name]}</g></svg>')
    return 'data:image/svg+xml;base64,' + base64.b64encode(svg.encode()).decode()


@dataclass
class Node:
    id: str
    kind: str
    x: float
    y: float
    w: float
    h: float
    text: str = ''
    fill: str = 'none'
    stroke: str = 'none'
    color: str = INK
    size: int = 20
    bold: bool = False
    align: str = 'left'
    image: str = ''
    dash: bool = False
    role: str = ''


@dataclass
class Edge:
    id: str
    pts: list[tuple[float, float]]
    color: str = TEAL
    width: float = 2.6
    dash: bool = False
    arrow: bool = True
    source: str | None = None
    target: str | None = None


@dataclass
class Page:
    slug: str
    title: str
    subtitle: str
    n: int
    nodes: list[Node] = field(default_factory=list)
    edges: list[Edge] = field(default_factory=list)
    seq: int = 0

    def uid(self):
        self.seq += 1
        return f'{self.slug}-{self.seq}'

    def box(self, x, y, w, h, fill='white', stroke=BORDER, dash=False, role=''):
        ident = self.uid()
        self.nodes.append(Node(ident, 'rect', x, y, w, h, fill=fill, stroke=stroke, dash=dash, role=role))
        return ident

    def text(self, x, y, w, text, size=20, color=INK, bold=False, align='left', h=None):
        ident = self.uid()
        self.nodes.append(Node(ident, 'text', x, y, w, h or size * 1.45, text=text,
                               size=size, color=color, bold=bold, align=align))
        return ident

    def icon(self, name, x, y, size=46, color=TEAL):
        self.nodes.append(Node(self.uid(), 'image', x, y, size, size, image=icon_uri(name, color)))

    def edge(self, pts, color=TEAL, width=2.6, dash=False, arrow=True, source=None, target=None):
        self.edges.append(Edge(self.uid(), pts, color, width, dash, arrow, source, target))

    def line(self, x1, y1, x2, y2, color=BORDER, width=1):
        self.edge([(x1, y1), (x2, y2)], color, width, arrow=False)

    def card(self, x, y, w, h, icon, title, lines=(), color=TEAL, fill='white', tag=None):
        ident = self.box(x, y, w, h, fill, role='card')
        self.box(x, y, 4, h, color, 'none')
        self.icon(icon, x+24, y+25, 42, color)
        # Titles are explicitly broken, never silently shrunk to fit.
        for i, t in enumerate(title.split('\n')):
            self.text(x+84, y+21+i*29, w-104, t, 23, bold=True)
        start = y + max(85, 25 + 29*len(title.split('\n'))+15)
        for i, t in enumerate(lines):
            self.text(x+24, start+i*29, w-48, t, 19, MUTED)
        if tag:
            self.text(x+24, y+h-34, w-48, tag, 15, color, True)
        return ident

    def label(self, x, y, w, main, sub=None, color=TEAL):
        self.text(x, y, w, main, 22, color, True)
        if sub:
            self.text(x, y+34, w, sub, 17, MUTED)

    def base(self):
        self.box(0, 0, W, H, '#FFFFFF', 'none', role='background')
        self.box(64, 42, 46, 5, TEAL, 'none')
        self.text(126, 31, 950, f'SLACKLOGGER   /   TARGET ARCHITECTURE   /   {self.n:02}', 16, MUTED, True)
        self.text(64, 82, 1760, self.title, 37, INK, True, h=56)
        self.text(64, 148, 1750, self.subtitle, 20, MUTED)
        self.line(64, 206, 1856, 206)
        self.line(64, 1134, 1856, 1134)
        self.text(64, 1153, 1350, '完成形の設計図  ·  実装・検証状況は README に分離  ·  2026-09-28', 15, MUTED)
        self.text(1725, 1150, 131, f'{self.n:02} / 05', 20, INK, True, 'right')


def overview():
    p = Page('01-overview', '新しいログも、過去のログも、ひとつの検索先へ。',
             'Slackから集め、共有PCに保存し、許可された人がブラウザで読む。これがSlackLoggerの中心です。', 1)
    p.base()
    # Physical boundary is kept behind the product flow, not nested over labels.
    p.box(418, 270, 1438, 600, '#F4F8FA', '#D7E2E8', role='zone')
    p.text(442, 281, 990, '共有PC  /  Windows上のWSL2で、取り込み・保存・検索を実行', 17, MUTED, True)
    p.label(64, 325, 315, '入力元', '新着と既存アーカイブ')
    p.label(452, 325, 356, '集める', '同じ取り込みルールへ')
    p.label(932, 325, 330, '残す', '投稿・履歴・添付を保存')
    p.label(1388, 325, 420, '探して読む', '個人の閲覧権限で絞り込む')
    slack = p.card(64, 426, 300, 152, 'chat', 'Slack', ['新着・編集・返信', '取得対象のチャンネル'], BLUE)
    files = p.card(64, 647, 300, 152, 'folder', '過去ログ', ['ZIP / JSON / Excel', 'Drive等から持ち込んだ原本'], BLUE)
    collect = p.card(452, 426, 356, 152, 'sync', '継続取得', ['履歴の補完・差分の再取得', '取得位置を記録して再開'])
    ingest = p.card(452, 647, 356, 152, 'import', '過去ログの取り込み', ['形式変換・出典を記録', '対応先と重複を確認'])
    store = p.card(932, 491, 330, 239, 'db', 'アーカイブDB', ['PostgreSQL + pg_tde', '投稿 / 編集履歴 / 取得状態', '通常検索 / ベクトル索引', '閲覧権限 / ジョブ状態'])
    view = p.card(1388, 491, 420, 239, 'screen', 'SlackLogger', ['認可付きAPIを通して表示', 'チャンネル一覧・スレッド', 'キーワード検索・意味検索', '添付の閲覧・ダウンロード'])
    p.icon('user', 1690, 227, 38, BLUE)
    p.text(1738, 228, 116, '利用者', 19, BLUE, True)
    p.edge([(1709, 270), (1709, 308), (1830, 308), (1830, 461), (1598, 461), (1598, 491)], BLUE, source=None, target=view)
    p.text(1485, 421, 280, '社内限定接続・個人認証', 16, BLUE, align='center')
    for sy, a, b in [(502, slack, collect), (723, files, ingest)]:
        p.edge([(364, sy), (452, sy)], source=a, target=b)
    p.edge([(808, 502), (866, 502), (866, 610), (932, 610)], source=collect, target=store)
    p.edge([(808, 723), (866, 723), (866, 610)], arrow=False, source=ingest)
    p.text(815, 742, 110, '共通処理へ', 14, TEAL, align='center')
    p.edge([(1262, 610), (1388, 610)], source=store, target=view)
    p.text(1272, 574, 105, '認可後に取得', 14, TEAL, align='center')
    p.icon('paperclip', 935, 772, 34, TEAL)
    p.text(981, 766, 279, '暗号化した添付ファイル', 18, INK, True)
    p.text(981, 795, 279, '実データは同じ共有PC内', 16, MUTED)
    p.edge([(1097, 730), (1097, 754)], dash=True)
    p.text(1388, 777, 423, '本文や添付を、外部AIへ送らない。', 19, INK, True)
    p.text(1388, 808, 423, '意味検索の埋め込みもローカル生成。', 17, MUTED)
    p.card(64, 922, 860, 163, 'aws:kms', '再起動しても、自動で使える状態へ',
           ['TPMで機械認証 → AWS KMSでOpenBaoを解除 → DB・取得処理を起動',
            '鍵の仕組みは取得・検索の主経路と分ける。詳細は04。'], GOLD, GOLD_BG)
    p.card(956, 922, 900, 163, 'archive', '故障時は、別保管のバックアップから戻す',
           ['DB・添付・鍵の対応関係を保ち、復元後に照合してから閲覧再開。',
            '通常復旧と、AWS・元端末を失った場合の独立復旧は別系統。詳細は05。'], BLUE, BLUE_BG)
    return p


def ingestion():
    p = Page('02-ingestion', '入口はふたつ。保存するルールは、ひとつ。',
             '継続取得と過去ログを同じ更新処理へ渡し、重複・逆順・中断があっても履歴を壊さない。', 2)
    p.base()
    for x, text, sub in [(64,'入力','対象と出典を固定'),(418,'取得・変換','元の情報を失わず解析'),
                         (772,'正規化','投稿の識別を揃える'),(1126,'整合した更新','DBの1トランザクション'),
                         (1480,'保存・後処理','検索と閲覧へつなぐ')]:
        p.label(x, 245, 328, text, sub)
    s = p.card(64, 346, 300, 162, 'chat', 'Slack API', ['履歴・スレッド返信', '指定した対象・時間範囲'], BLUE)
    f = p.card(64, 594, 300, 162, 'folder', '旧ログの原本', ['JSON / ZIP / Excel', '原本は残して読み取る'], BLUE)
    c = p.card(418, 346, 300, 162, 'sync', 'Collector', ['定期取得・範囲を重ねて補完', '429待機 / cursor再開'])
    i = p.card(418, 594, 300, 162, 'import', 'Importer', ['形式別parser・出典hash', '明示した対応表を使う'])
    n = p.card(772, 467, 300, 230, 'filter', '共通イベント', ['workspace / channel', '投稿tsは文字列のまま', '編集・削除・返信を区別', '未知の形式は保留'])
    tx = p.card(1126, 467, 300, 230, 'merge', '取り込み確定', ['受信イベント＋投稿更新', '履歴＋次のジョブを作成', 'checkpointも同時に確定', '失敗ならまとめて戻す'])
    db = p.card(1480, 467, 376, 230, 'db', 'DB・検索索引', ['投稿とスレッド / revisions', '取得記録 / inbox / jobs', '保持・削除の状態', '認可ポリシー'])
    p.edge([(364,427),(418,427)], source=s,target=c)
    p.edge([(364,675),(418,675)], source=f,target=i)
    p.edge([(718,427),(744,427),(744,582),(772,582)],source=c,target=n)
    p.edge([(718,675),(744,675),(744,582)],source=i,arrow=False)
    p.edge([(1072,582),(1126,582)],source=n,target=tx)
    p.edge([(1426,582),(1480,582)],source=tx,target=db)
    p.icon('pause', 425, 802, 32, GOLD)
    p.text(470, 796, 570, '不明な対応先・形式は、取り込まず保留', 18, GOLD, True)
    p.text(470, 826, 580, '元ファイル・理由を残し、対応表を確認して再処理。', 17, MUTED)
    p.edge([(568,756),(568,778),(440,778),(440,797)], GOLD, dash=True, source=i)
    p.icon('server', 1490, 763, 32, TEAL)
    p.text(1535, 756, 316, 'Workerで重い処理を後から実行', 17, INK, True)
    p.text(1535, 788, 318, '添付取得・暗号化 / embedding生成', 16, MUTED)
    p.text(1535, 816, 318, '再試行 / 保持期限 / 添付削除の確認', 16, MUTED)
    p.edge([(1668,697),(1668,736)], dash=True, source=db)
    p.card(64, 926, 552, 170, 'check', '同じ投稿を、二重に増やさない',
           ['同一キー・同一内容の再送は冪等に処理。', '見た目の本文だけで別投稿をまとめない。'], TEAL, TEAL_BG)
    p.card(652, 926, 552, 170, 'history', '古いログで、編集を巻き戻さない',
           ['取得した時刻ではなく、元の版を比較する。', '異なる版・情報量は失わず記録する。'], BLUE, BLUE_BG)
    p.card(1240, 926, 616, 170, 'trash', '削除した投稿を、再登場させない',
           ['tombstoneで遅い取り込みを拒否する。', '添付・索引も削除し、完了確認まで追跡する。'], GOLD, GOLD_BG)
    p.text(64, 865, 1750, 'Events / Socket Modeは受信方式の候補。履歴の再取得だけで、Slack上の削除をすべて検知できるとは扱わない。', 17, MUTED)
    return p


def access():
    p = Page('03-access-search', '「誰が読むか」を確かめてから、ログを返す。',
             '収集できる範囲と、利用者が閲覧できる範囲は別。DB・添付への直接アクセスを利用者へ開かない。', 3)
    p.base()
    xs = [64, 520, 976, 1432]
    args = [
        ('user','利用者・ブラウザ',['社内限定の接続経路', 'チャンネル・期間・検索語'], BLUE),
        ('ticket','本人の確認',['個人認証 → 有効なsession', 'IdP・本番の接続方式は未選定'], BLUE),
        ('shield','閲覧できる範囲を決定',['現在のmembershipと収集許可', 'チャンネル・保持方針を照合'], TEAL),
        ('server','Archive API',['許可範囲で取得・検索', '各経路で同じ認可を適用'], TEAL),
    ]
    ids=[]
    for x, (ic,t,ls,col) in zip(xs,args):
        ids.append(p.card(x, 300, 380 if x != 1432 else 424, 178, ic,t,ls,col))
    for j in range(3):
        p.edge([(xs[j]+380,389),(xs[j+1],389)], BLUE if j<2 else TEAL, source=ids[j], target=ids[j+1])
    p.text(64, 243, 1600, '認証・認可  /  毎回のリクエストで確認', 21, TEAL, True)
    # Fan-out is one explicit, shared bus with no card/label intersections.
    p.edge([(1644,478),(1644,536),(339,536)], arrow=False, source=ids[-1])
    for cx in [339, 939, 1539]:
        p.edge([(cx,536),(cx,592)])
    p.card(64, 592, 550, 300, 'list', '一覧・スレッド',
           ['チャンネルのタイムライン', '親投稿と返信・添付参照', '',
            'PostgreSQLの正本を読む', '削除済み・範囲外の投稿は返さない'], TEAL)
    p.card(664, 592, 550, 300, 'search', 'キーワード・意味検索',
           ['文字列検索：通常索引 / pg_trgm', '意味検索：pgvector + ローカルモデル', '',
            '候補取得から結果返却まで認可', 'モデル未準備は503、別方式へ黙って代替しない'], BLUE)
    p.card(1264, 592, 592, 300, 'paperclip', '添付の取得',
           ['投稿への閲覧権と、添付状態を確認', '暗号化objectを必要なときだけ復号', '',
            '完全性を検証して利用者へ配信', '本番の暗号形式は確定前 / D0ではage検証'], GOLD)
    p.box(64, 945, 1792, 149, '#F4F8FA', 'none')
    p.icon('shield', 90, 973, 42, TEAL)
    p.text(156, 966, 725, '権限が変わったら、以前の結果を引き継がない', 22, INK, True)
    p.text(156, 1006, 740, 'policy世代と署名cursorを照合。失効時は409で再検索。', 18, MUTED)
    p.text(156, 1037, 740, '利用者切替・logoutでは、表示とcursorを破棄する。', 18, MUTED)
    p.icon('lock', 1038, 973, 42, BLUE)
    p.text(1104, 966, 725, '収集用Slack token ≠ 利用者のsession', 22, INK, True)
    p.text(1104, 1006, 725, 'APIが検証したprincipalを使い、入力user_idを信用しない。', 18, MUTED)
    p.text(1104, 1037, 725, '認可なしは401、範囲外の資源は404で拒否する。', 18, MUTED)
    return p


def startup():
    p = Page('04-startup-keys', '再起動後は、鍵を解除してからDBを起動する。',
             'AWS KMSを使う既定方針を維持。OpenBaoの自動解除［A］と、DBの鍵取得［B］は別の認証経路です。', 4)
    p.base()
    p.label(64, 240, 1660, '起動の依存順序', '鍵・DBのreadinessが揃うまで、取得と閲覧は開始しない')
    top=[]
    for x, ic, title, subtitle in [
        (64,'power','Windows起動','ログインに依存しない監督'),
        (430,'server','必要サービス起動','WSL2 / OpenBaoの起動監督'),
        (796,'vault','OpenBao解除','経路A：Auto Unseal'),
        (1162,'db','PostgreSQL起動','経路B：認証して鍵を取得'),
        (1528,'check','SlackLogger開始','Collector / Worker / API')]:
        top.append(p.card(x, 320, 328, 128, ic,title,[subtitle], GOLD))
    for j in range(4):
        p.edge([(64+j*366+328,384),(64+(j+1)*366,384)], GOLD, source=top[j],target=top[j+1])
    p.label(64, 483, 1730, 'A  /  AWSでOpenBaoを自動解除する',
            '矢印は認証・解除の論理順序。通常のSQLごとにAWSへ復号を依頼する構成ではない。', GOLD)
    p.box(410, 562, 1000, 222, GOLD_BG, '#E6D6B3', role='zone')
    p.text(430, 571, 700, 'AWS  /  認証・鍵管理', 16, GOLD, True)
    p.icon('aws:trail', 1196, 570, 24)
    p.text(1230, 571, 160, 'CloudTrailで監査', 15, GOLD)
    a1 = p.card(64, 608, 292, 162, 'chip', 'Windows TPM', ['非exportableな認証鍵', 'CNG / 署名helper'], GOLD)
    a2 = p.card(430, 608, 288, 162, 'aws:iam', 'IAM Roles\nAnywhere', ['証明書を検証'], GOLD)
    a3 = p.card(756, 608, 290, 162, 'ticket', 'AWS STS', ['短期資格情報を発行', 'SDKのメモリで利用'], GOLD)
    a4 = p.card(1084, 608, 306, 162, 'aws:kms', 'AWS KMS', ['seal keyで解除を支援', '対象の鍵だけ利用を許可'], GOLD)
    a5 = p.card(1478, 608, 378, 162, 'vault', 'OpenBao', ['Auto Unseal → Unsealed', 'データ用の鍵を利用可能に'], GOLD)
    for start,end,s,t in [(356,430,a1,a2),(718,756,a2,a3),(1046,1084,a3,a4),(1390,1478,a4,a5)]:
        p.edge([(start,689),(end,689)], GOLD, source=s,target=t)
    p.label(64, 820, 1750, 'B  /  pg_tdeが、認証してデータ用の鍵を取得する',
            'AWSの認証鍵とは用途を分離。短命tokenの更新と、許可された鍵パスへのアクセスを管理する。', TEAL)
    b=[]
    for x,ic,title,ls,w in [
        (64,'chip','Bao認証用のTPM鍵',['AWS認証用とは別の鍵'],380),
        (520,'shield','OpenBao cert auth',['証明書を検証して認証'],380),
        (976,'ticket','短命Bao token',['最小権限で払い出し・更新'],380),
        (1432,'db','pg_tde → OpenBao',['対応する鍵を取得してDBを開く'],424)]:
        b.append(p.card(x,907,w,134,ic,title,ls,TEAL))
    for j in range(3):
        p.edge([(64+j*456+380,974),(64+(j+1)*456,974)],TEAL,source=b[j],target=b[j+1])
    p.text(64, 1070, 1792, 'OpenBaoの配置はWindows側 / WSL側を検証して決定。TPMとのOS境界は未実証。解除不能なら停止・再試行し、平文へ代替しない。', 17, MUTED)
    return p


def recovery():
    p = Page('05-recovery', '「再起動」と「データの復元」を、分けて備える。',
             'AWS・元の鍵が使える場合と、失われた場合で必要なバックアップが異なります。復元後は確認してから再公開。', 5)
    p.base()
    p.label(64, 237, 1770, '通常の再起動  /  データはそのまま', '壊れていないDBを起動し直す。バックアップを毎回戻すわけではない。', TEAL)
    first=[]
    for x,ic,t,ls in [
        (64,'power','電源復帰・OS再起動',['起動監督が必要サービスを立ち上げる']),
        (692,'vault','AWS / OpenBaoで鍵を利用可能に',['経路Aで解除、経路BでDBの鍵を取得']),
        (1320,'sync','取得・閲覧を再開',['commit済みの取得位置から続きを処理'])]:
        first.append(p.card(x,312,536,139,ic,t,ls,TEAL,TEAL_BG))
    for j in range(2):
        p.edge([(64+j*628+536,381),(64+(j+1)*628,381)],source=first[j],target=first[j+1])
    p.label(64, 492, 1770, 'N  /  PC・SSD故障からの通常復元', '通常のAWS / OpenBao鍵が使える。整合した物理バックアップを別の端末へ戻す。', BLUE)
    second=[]
    for x,ic,t,ls in [
        (64,'archive','通常バックアップ',['DB + 必要なWAL', '暗号化添付 + manifest', 'Bao snapshot + 鍵の版情報']),
        (520,'server','新しい復元先を準備',['互換版のDB / OpenBao', '認証・鍵の利用経路を復旧', '元PCとは別の故障領域']),
        (976,'restore','鍵とデータを合わせて復元',['物理データ + WALを復元', '鍵の版・添付参照を照合', '削除台帳を再適用']),
        (1432,'shield','隔離 → 確認 → 閲覧再開',['整合性・認可・添付を検証', '対象scopeを明示確認', '確認前には公開しない'])]:
        second.append(p.card(x,570,380 if x!=1432 else 424,205,ic,t,ls,BLUE))
    for j in range(3):
        p.edge([(64+j*456+380,672),(64+(j+1)*456,672)],BLUE,source=second[j],target=second[j+1])
    p.label(64, 815, 1780, 'E  /  AWSの鍵・元TPMを失った場合の独立復旧', '通常系に依存しない秘密鍵とバックアップを、あらかじめ別保管する設計。', GOLD)
    third=[]
    for x,ic,t,ls in [
        (64,'lock','独立復旧バックアップ',['論理export・添付を即時暗号化', '本体には復旧用の公開鍵だけ', 'AWS依存のない別保管先へ']),
        (520,'key','別保管の復旧秘密鍵',['元PC / 元Bao / 元AWSに', '依存せず取り出せる経路', '保管・利用の責任者を定める']),
        (976,'db','新しい鍵で再構築',['新しいDB / OpenBaoを用意', '論理データ・添付を戻す', '元のTDE鍵に依存しない方式']),
        (1432,'check','照合してから閲覧再開',['最新の削除・保持方針を反映', '認可・索引・添付を検証', '独立DRは未実証'])]:
        third.append(p.card(x,889,380 if x!=1432 else 424,209,ic,t,ls,GOLD,GOLD_BG))
    for j in range(3):
        p.edge([(64+j*456+380,994),(64+(j+1)*456,994)],GOLD,source=third[j],target=third[j+1])
    return p


def esc(s):
    return html.escape(str(s), quote=True)


def svg(page: Page) -> str:
    parts=[f'<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{W}px" height="{H}px" viewBox="0 0 {W} {H}" role="img">',
           f'<title>{esc(page.title)}</title><desc>{esc(page.subtitle)}</desc>',
           '<defs>']
    for color in sorted({e.color for e in page.edges}):
        parts.append(f'<marker id="arrow{color[1:]}" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="8" markerHeight="8" orient="auto-start-reverse" markerUnits="userSpaceOnUse"><path d="M0 0L10 5L0 10Z" fill="{color}"/></marker>')
    parts.append('</defs>')
    # Draw zones, then links, then cards and their typography.
    for n in page.nodes:
        if n.role in ('background','zone'):
            parts.append(svg_node(n))
    for e in page.edges:
        d='M'+' L'.join(f'{x},{y}' for x,y in e.pts)
        end=f' marker-end="url(#arrow{e.color[1:]})"' if e.arrow else ''
        dash=' stroke-dasharray="6 5"' if e.dash else ''
        parts.append(f'<path d="{d}" stroke="{e.color}" stroke-width="{e.width}" fill="none" stroke-linejoin="miter"{end}{dash}/>')
    for n in page.nodes:
        if n.role not in ('background','zone'):
            parts.append(svg_node(n))
    return '\n'.join(parts+['</svg>'])


def svg_node(n):
    if n.kind=='rect':
        dash=' stroke-dasharray="6 5"' if n.dash else ''
        return f'<rect x="{n.x}" y="{n.y}" width="{n.w}" height="{n.h}" fill="{n.fill}" stroke="{n.stroke}" stroke-width="1.3"{dash}/>'
    if n.kind=='image':
        return f'<image x="{n.x}" y="{n.y}" width="{n.w}" height="{n.h}" xlink:href="{n.image}"/>'
    anchor={'left':'start','center':'middle','right':'end'}[n.align]
    x=n.x+({'left':0,'center':n.w/2,'right':n.w}[n.align])
    return (f'<text x="{x}" y="{n.y+n.size}" font-family="{FONT},Noto Sans CJK JP,sans-serif" font-size="{n.size}" '
            f'font-weight="{600 if n.bold else 400}" text-anchor="{anchor}" fill="{n.color}">{esc(n.text)}</text>')


def drawio(pages):
    doc=ET.Element('mxfile',host='Electron',version='31.1.5',type='device')
    for p in pages:
        dia=ET.SubElement(doc,'diagram',id=p.slug,name=f'{p.n:02} {p.title}')
        model=ET.SubElement(dia,'mxGraphModel',dx=str(W),dy=str(H),grid='1',gridSize='8',guides='1',
                            tooltips='1',connect='1',arrows='1',fold='1',page='1',pageScale='1',
                            pageWidth=str(W),pageHeight=str(H),math='0',shadow='0',background='#ffffff')
        root=ET.SubElement(model,'root')
        ET.SubElement(root,'mxCell',id='0')
        ET.SubElement(root,'mxCell',id='1',parent='0')
        ordered=[n for n in p.nodes if n.role in ('background','zone')]+p.edges+[n for n in p.nodes if n.role not in ('background','zone')]
        index={n.id:n for n in p.nodes}
        for item in ordered:
            if isinstance(item, Edge):
                e=item
                style=f'edgeStyle=segmentEdgeStyle;rounded=0;html=0;strokeColor={e.color};strokeWidth={e.width};endArrow={"block" if e.arrow else "none"};endFill=1;endSize=7;jumpStyle=none;'
                if e.dash: style+='dashed=1;dashPattern=6 5;'
                attrs=dict(id=e.id,style=style,edge='1',parent='1')
                for kind, pid, pt in [('source',e.source,e.pts[0]),('target',e.target,e.pts[-1])]:
                    if pid:
                        n=index[pid]
                        a=(pt[0]-n.x)/n.w; b=(pt[1]-n.y)/n.h
                        if not (-.001<=a<=1.001 and -.001<=b<=1.001):
                            raise ValueError('edge does not meet card: '+e.id)
                        prefix='exit' if kind=='source' else 'entry'
                        attrs[kind]=pid
                        style+=f'{prefix}X={a};{prefix}Y={b};{prefix}Dx=0;{prefix}Dy=0;{prefix}Perimeter=0;'
                attrs['style']=style
                c=ET.SubElement(root,'mxCell',**attrs)
                g=ET.SubElement(c,'mxGeometry',relative='1',attrib={'as':'geometry'})
                for pt,key in [(e.pts[0],'sourcePoint'),(e.pts[-1],'targetPoint')]:
                    ET.SubElement(g,'mxPoint',x=str(pt[0]),y=str(pt[1]),attrib={'as':key})
                if len(e.pts)>2:
                    arr=ET.SubElement(g,'Array',attrib={'as':'points'})
                    for x,y in e.pts[1:-1]: ET.SubElement(arr,'mxPoint',x=str(x),y=str(y))
            else:
                n=item
                common=f'rounded=0;html=0;shadow=0;fontFamily={FONT};'
                if n.kind=='rect':
                    style=common+f'fillColor={n.fill};strokeColor={n.stroke};strokeWidth=1.3;'
                    if n.dash: style+='dashed=1;'
                elif n.kind=='image':
                    # mxGraph's data-URI grammar intentionally omits the ;base64 token.
                    style=common+'shape=image;imageAspect=0;aspect=fixed;image='+n.image.replace(';base64,',',')+';'
                else:
                    style=common+f'text;strokeColor=none;fillColor=none;whiteSpace=nowrap;overflow=visible;align={n.align};verticalAlign=top;spacing=0;spacingTop=0;fontSize={n.size};fontColor={n.color};fontStyle={1 if n.bold else 0};'
                c=ET.SubElement(root,'mxCell',id=n.id,value=n.text,style=style,vertex='1',parent='1')
                ET.SubElement(c,'mxGeometry',x=str(n.x),y=str(n.y),width=str(n.w),height=str(n.h),attrib={'as':'geometry'})
    ET.indent(doc,space='  ')
    return ET.tostring(doc,encoding='utf-8',xml_declaration=True)


def intersects(a, b, n, margin=3):
    x1,y1=a; x2,y2=b
    left,right=n.x+margin,n.x+n.w-margin
    top,bottom=n.y+margin,n.y+n.h-margin
    if y1==y2: return top<y1<bottom and max(min(x1,x2),left)<min(max(x1,x2),right)
    if x1==x2: return left<x1<right and max(min(y1,y2),top)<min(max(y1,y2),bottom)
    raise ValueError('non-orthogonal segment')


def validate(pages):
    stats=[]
    for p in pages:
        assert len({n.id for n in p.nodes}|{e.id for e in p.edges})==len(p.nodes)+len(p.edges)
        for n in p.nodes:
            assert n.w>0 and n.h>0 and 0<=n.x<=W-n.w and 0<=n.y<=H-n.h, (p.slug,n.id)
        collisions=[]
        for e in p.edges:
            for a,b in zip(e.pts,e.pts[1:]):
                assert a[0]==b[0] or a[1]==b[1],(p.slug,e.id,a,b)
                for n in p.nodes:
                    if n.role=='card' and n.id not in (e.source,e.target) and intersects(a,b,n):
                        collisions.append((e.id,n.id))
        if collisions: raise ValueError(f'{p.slug}: paths cross unrelated cards: {collisions}')
        stats.append(dict(page=p.slug,nodes=len(p.nodes),edges=len(p.edges),unrelated_card_crossings=0))
    return stats


def check_typography(pages):
    """Measure Japanese glyphs with the installed browser, never a remote font."""
    from playwright.sync_api import sync_playwright
    issues=[]
    with sync_playwright() as pw:
        browser=pw.chromium.launch(executable_path='/Applications/Google Chrome.app/Contents/MacOS/Google Chrome', headless=True)
        tab=browser.new_page()
        tab.route('**/*',lambda route: route.abort())
        for p in pages:
            tab.set_content(svg(p))
            measured=tab.locator('text').evaluate_all('(items)=>items.map(e=>{const b=e.getBBox();return {x:b.x,y:b.y,w:b.width,h:b.height}})')
            labels=[n for n in p.nodes if n.kind=='text']
            assert len(measured)==len(labels)
            for n,b in zip(labels,measured):
                if b['w']>n.w+1 or b['x']<0 or b['x']+b['w']>W or b['y']+b['h']>H:
                    issues.append(dict(page=p.slug,id=n.id,text=n.text,actual=round(b['w'],1),space=n.w))
                glyphs=Node(n.id,'text',b['x'],b['y'],b['w'],b['h'])
                for e in p.edges:
                    if any(intersects(a,z,glyphs,1) for a,z in zip(e.pts,e.pts[1:])):
                        issues.append(dict(page=p.slug,id=n.id,text=n.text,edge_crossing=e.id))
        browser.close()
    print(json.dumps({'typography_overflows':issues},ensure_ascii=False,indent=2))
    if issues: raise ValueError('Text exceeds its space or intersects an edge; edit before publishing')


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--render', action='store_true')
    parser.add_argument('--drawio-preview', action='store_true', help='also export editable document via local draw.io')
    parser.add_argument('--check-typography', action='store_true')
    args=parser.parse_args()
    pages=[overview(),ingestion(),access(),startup(),recovery()]
    stats=validate(pages)
    if args.check_typography: check_typography(pages)
    out=HERE/'slacklogger-architecture.drawio'
    out.write_bytes(drawio(pages))
    parsed=ET.parse(out).getroot()
    assert len(parsed.findall('diagram'))==5
    for p in pages:
        path=HERE/(p.slug+'.svg')
        path.write_text(svg(p),encoding='utf-8')
        r=ET.parse(path).getroot()
        assert r.get('viewBox')==f'0 0 {W} {H}'
        if args.render:
            raster=shutil.which('rsvg-convert')
            if not raster: raise RuntimeError('rsvg-convert is required; nothing will be installed')
            png=path.with_suffix('.png')
            subprocess.run([raster,'--width','2400','--output',str(png),str(path)],check=True,timeout=90)
            header=png.read_bytes()[:24]
            assert header[:8]==b'\x89PNG\r\n\x1a\n'
            assert struct.unpack('>II',header[16:24])==(2400,1500)
    if args.drawio_preview:
        exe='/Applications/draw.io.app/Contents/MacOS/draw.io'
        for p in pages:
            target=HERE/(p.slug+'-drawio.png')
            result=subprocess.run([exe,'--export',str(out),'--output',str(target),'--format','png',
                                   '--page-index',str(p.n),'--size','page','--theme','light','--scale','1.25'],
                                  capture_output=True,timeout=120)
            if result.returncode or not target.exists(): raise RuntimeError('draw.io export failed: '+p.slug)
    (HERE/'validation.json').write_text(json.dumps({'canvas':[W,H],'pages':stats,'rendered':args.render,
        'drawio_preview_exported':args.drawio_preview,'browser_typography_verified':args.check_typography,
        'external_asset_urls':0},indent=2)+'\n',encoding='utf-8')
    print('Built 5 architecture pages; XML / geometry / paths validated.')
    if args.render: print('Rendered 5 SVG pages to 2400x1500 PNG.')
    if args.drawio_preview: print('Exported all 5 editable pages using local draw.io desktop.')


if __name__=='__main__':
    main()
