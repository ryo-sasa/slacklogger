#!/usr/bin/env python3
"""Deterministically build and validate the SlackLogger target diagrams.

Only local Python, draw.io desktop CLI, and rsvg-convert are used.  No diagram
service or remote asset URL is loaded at render time.
"""

from __future__ import annotations

import argparse
import html
import json
import math
import re
import shutil
import struct
import subprocess
import sys
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from pathlib import Path
from typing import Iterable


HERE = Path(__file__).resolve().parent
DRAWIO_PATHS = (
    "/Applications/draw.io.app/Contents/MacOS/draw.io",
    "/Applications/diagrams.net.app/Contents/MacOS/draw.io",
)
FONT = "Hiragino Sans"
INK = "#233143"
MUTED = "#566579"
LINE = "#526274"
LIGHT_LINE = "#8290A2"
PAPER = "#FFFFFF"
ZONE = "#F8FAFC"
BLUE = "#EAF2FB"
GREEN = "#EAF4EE"
AMBER = "#FFF5DF"
RED = "#FBECEC"
SLATE = "#F1F4F7"


@dataclass
class Cell:
    id: str
    x: int
    y: int
    w: int
    h: int
    value: str
    kind: str
    fill: str = PAPER
    stroke: str = "#738196"
    color: str = INK
    size: int = 18
    align: str = "center"
    valign: str = "middle"
    bold: bool = False
    dashed: bool = False
    role: str = "vertex"
    note: str = ""


@dataclass
class Edge:
    id: str
    source: str
    target: str
    source_side: str = "east"
    target_side: str = "west"
    color: str = LINE
    width: float = 1.6
    dashed: bool = False
    bidirectional: bool = False
    points: tuple[tuple[int, int], ...] = ()
    note: str = ""


@dataclass
class Page:
    name: str
    slug: str
    width: int
    height: int
    cells: list[Cell] = field(default_factory=list)
    edges: list[Edge] = field(default_factory=list)
    counter: int = 0

    def add(
        self,
        x: int,
        y: int,
        w: int,
        h: int,
        value: str,
        *,
        kind: str = "box",
        fill: str = PAPER,
        stroke: str = "#738196",
        color: str = INK,
        size: int = 18,
        align: str = "center",
        valign: str = "middle",
        bold: bool = False,
        dashed: bool = False,
        role: str = "vertex",
        note: str = "",
    ) -> str:
        self.counter += 1
        cell_id = f"{self.slug}_v{self.counter:03d}"
        self.cells.append(
            Cell(
                cell_id,
                x,
                y,
                w,
                h,
                value,
                kind,
                fill,
                stroke,
                color,
                size,
                align,
                valign,
                bold,
                dashed,
                role=role,
                note=note,
            )
        )
        return cell_id

    def zone(self, x: int, y: int, w: int, h: int, label: str, *, fill: str = ZONE) -> str:
        return self.add(
            x,
            y,
            w,
            h,
            label,
            kind="zone",
            fill=fill,
            stroke="#A8B3C1",
            color="#3B4A5D",
            size=20,
            align="left",
            valign="top",
            bold=True,
            role="container",
        )

    def text(
        self,
        x: int,
        y: int,
        w: int,
        h: int,
        value: str,
        *,
        size: int = 16,
        color: str = MUTED,
        align: str = "left",
        bold: bool = False,
        note: str = "",
    ) -> str:
        return self.add(
            x,
            y,
            w,
            h,
            value,
            kind="text",
            fill="none",
            stroke="none",
            color=color,
            size=size,
            align=align,
            bold=bold,
            role="annotation",
            note=note,
        )

    def aws(
        self,
        x: int,
        y: int,
        stencil_id: str,
        label: str,
        detail: str = "",
        *,
        color: str = "#DD344C",
    ) -> str:
        self.counter += 1
        icon_id = f"{self.slug}_aws{self.counter:03d}"
        self.cells.append(
            Cell(
                icon_id,
                x,
                y,
                78,
                78,
                "",
                "aws",
                fill=color,
                role="aws-icon",
                note=f"mxgraph.aws4.{stencil_id}",
            )
        )
        label_height = 42 if not detail else 62
        self.add(
            x - 71,
            y + 82,
            220,
            label_height,
            label if not detail else f"{label}\n{detail}",
            kind="text",
            fill="none",
            stroke="none",
            color="#39485A",
            size=14,
            align="center",
            bold=True,
            role="annotation",
            note=f"AWS service label for {stencil_id}",
        )
        return icon_id

    def connect(
        self,
        source: str,
        target: str,
        *,
        source_side: str = "east",
        target_side: str = "west",
        color: str = LINE,
        width: float = 1.6,
        dashed: bool = False,
        bidirectional: bool = False,
        points: Iterable[tuple[int, int]] = (),
        note: str = "",
    ) -> str:
        self.counter += 1
        edge_id = f"{self.slug}_e{self.counter:03d}"
        self.edges.append(
            Edge(
                edge_id,
                source,
                target,
                source_side,
                target_side,
                color,
                width,
                dashed,
                bidirectional,
                tuple(points),
                note,
            )
        )
        return edge_id


def add_page_1() -> Page:
    p = Page("01 全体構成", "p01", 2180, 1370)
    p.zone(420, 375, 1285, 925, "Windows host", fill="#F4F6F8")
    p.zone(455, 475, 1215, 790, "WSL2 / Linux filesystem", fill="#EDF3F8")
    p.zone(1735, 410, 405, 840, "AWS account · key operations", fill="#F7F5FB")

    user = p.add(935, 28, 310, 70, "利用者\n個人アカウント", fill=SLATE, size=20, bold=True)
    browser = p.add(910, 135, 360, 72, "社内端末 / browser", fill=PAPER, size=18)
    route = p.add(
        900,
        245,
        380,
        82,
        "社内限定接続 · HTTPS/TLS\n経路・IdPは未選定",
        fill=BLUE,
        stroke="#7C9BBE",
        size=17,
        bold=True,
    )

    tpm = p.add(
        500,
        428,
        410,
        38,
        "Windows service startup · TPM/CNG",
        fill=AMBER,
        stroke="#C9A34B",
        size=16,
        bold=True,
    )
    ui = p.add(900, 535, 310, 95, "閲覧UI\n機能確認段階", fill=PAPER, size=18, bold=True)
    api = p.add(1270, 535, 325, 95, "Rust Archive API\nread-only · 認可付き", fill=PAPER, size=18, bold=True)
    intake = p.add(
        890,
        690,
        480,
        115,
        "Rust archive process\nCollector / importer / jobs / workers\n同一コードベースの実行モード",
        fill=GREEN,
        stroke="#86A68F",
        size=16,
        bold=True,
    )
    pg = p.add(
        535,
        865,
        570,
        150,
        "PostgreSQL\npg_tde · pg_trgm · pgvector\nmessages / revisions / inbox / jobs / policy\n採用方針 · 保存漏れ試験は未合格",
        fill=PAPER,
        stroke="#7E8C9D",
        size=17,
        bold=True,
    )
    local_model = p.add(
        1135,
        865,
        240,
        105,
        "ローカル embedding\n実モデルでの意味検索",
        fill=GREEN,
        stroke="#86A68F",
        size=16,
        bold=True,
    )
    age = p.add(
        1425,
        1035,
        220,
        100,
        "age encrypted\nattachments / objects",
        fill=PAPER,
        stroke="#7E8C9D",
        size=16,
        bold=True,
    )
    bao = p.add(
        1425,
        865,
        220,
        105,
        "OpenBao\nRaft storage · Auto Unseal",
        fill=AMBER,
        stroke="#C9A34B",
        size=16,
        bold=True,
    )

    slack = p.add(
        28,
        555,
        335,
        105,
        "Slack SaaS\nWeb API history/replies\nEvents / Socket Mode は候補",
        fill=PAPER,
        stroke="#A6AFBA",
        size=17,
        bold=True,
    )
    old = p.add(
        28,
        740,
        335,
        105,
        "過去ログ files\nZIP / JSON / Excel\nlocal staging → scope mapping",
        fill=PAPER,
        stroke="#A6AFBA",
        size=17,
        bold=True,
    )

    iam = p.aws(
        1894,
        485,
        "identity_access_management_iam_roles_anywhere",
        "IAM Roles Anywhere",
        "STS short-term credentials",
    )
    kms = p.aws(
        1894,
        690,
        "key_management_service",
        "AWS Key Management Service",
        "OpenBao Auto Unseal",
    )
    trail = p.aws(
        1894,
        895,
        "cloudtrail",
        "AWS CloudTrail",
        "鍵操作の監査metadata",
        color="#E7157B",
    )
    p.text(
        1770,
        1100,
        330,
        82,
        "Slack本文・添付はAWSへ送らない\nDB・検索・objectはホスト内",
        size=16,
        color="#4E5B6D",
        align="center",
        bold=True,
    )

    p.connect(user, browser, source_side="south", target_side="north", note="user to browser")
    p.connect(browser, route, source_side="south", target_side="north", note="restricted HTTPS/TLS")
    p.connect(route, ui, source_side="south", target_side="north", note="private route to UI")
    p.connect(ui, api, source_side="east", target_side="west", note="same-origin API")
    p.connect(
        api,
        pg,
        source_side="south",
        target_side="south",
        points=((1690, 630), (1690, 1170), (820, 1170)),
        note="authorized read",
    )
    p.connect(slack, intake, source_side="east", target_side="west", points=((390, 607), (390, 748)), note="Slack TLS egress")
    p.connect(old, intake, source_side="east", target_side="west", points=((390, 792), (390, 748)), note="offline input")
    p.connect(
        intake,
        pg,
        source_side="south",
        target_side="north",
        points=((1130, 830), (820, 830)),
        note="atomic ingest / jobs",
    )
    p.connect(
        intake,
        local_model,
        source_side="east",
        target_side="north",
        points=((1410, 748), (1410, 840), (1255, 840)),
        note="local embedding worker",
    )
    p.connect(intake, age, source_side="east", target_side="west", points=((1405, 748), (1405, 1085)), note="encrypt attachment bytes")
    p.connect(
        pg,
        bao,
        source_side="east",
        target_side="west",
        color="#9A7A32",
        points=((1120, 940), (1120, 830), (1400, 830)),
        note="pg_tde → OpenBao key provider (B)",
    )
    p.connect(tpm, iam, source_side="east", target_side="west", points=((1660, 432), (1660, 521)), color="#9A7A32", note="TPM-backed identity")
    p.connect(iam, kms, source_side="east", target_side="east", color="#9A7A32", points=((2050, 521), (2050, 726)), note="temporary AWS credentials")
    p.connect(bao, kms, source_side="east", target_side="west", color="#9A7A32", bidirectional=True, points=((1715, 917), (1715, 726)), note="Auto Unseal only")
    p.connect(kms, trail, source_side="east", target_side="east", color=LIGHT_LINE, dashed=True, points=((2110, 726), (2130, 726), (2130, 931)), note="control-plane audit")
    return p


def add_page_2() -> Page:
    p = Page("02 取得・取込データフロー", "p02", 2140, 1560)

    slack = p.add(
        120,
        110,
        410,
        110,
        "Slack SaaS\nWeb API history/replies\nEvents / Socket Mode は候補",
        fill=PAPER,
        size=18,
        bold=True,
    )
    past = p.add(
        1600,
        110,
        410,
        110,
        "過去ログ原本\nZIP / JSON / Excel\n原本は読取専用",
        fill=PAPER,
        size=18,
        bold=True,
    )
    live = p.add(
        120,
        310,
        410,
        125,
        "live collector / scheduler\n手動history/replies実装あり\n定期poller・Events受信は未実装",
        fill=BLUE,
        stroke="#7C9BBE",
        size=16,
        bold=True,
    )
    staging = p.add(
        1600,
        310,
        410,
        125,
        "制御された local staging\nhash / source provenance\n原本保持は承認policy内",
        fill=AMBER,
        stroke="#C9A34B",
        size=16,
        bold=True,
    )
    live_durable = p.add(
        120,
        520,
        410,
        125,
        "live event inbox\nまず耐久commit → ACK\n重処理は非同期へ",
        fill=PAPER,
        size=17,
        bold=True,
    )
    map_scope = p.add(
        1500,
        520,
        510,
        125,
        "明示 workspace/channel mapping\nSlack ID allowlist · nameから推測しない",
        fill=AMBER,
        stroke="#C9A34B",
        size=17,
        bold=True,
    )
    normalizer = p.add(
        700,
        715,
        650,
        120,
        "parser / normalizer\nworkspace・channel境界を検証\ntsは文字列で保持 · float変換なし",
        fill=GREEN,
        stroke="#86A68F",
        size=17,
        bold=True,
    )
    hold = p.add(
        1570,
        720,
        440,
        115,
        "unknown scope / invalid record\n本文でなく理由metadataのみ保留\nscope・閲覧権を推測しない",
        fill=RED,
        stroke="#C68282",
        size=16,
        bold=True,
    )
    commit = p.add(
        570,
        920,
        1000,
        180,
        "共通 ingest transaction\nkey = workspace + channel + source ts\nsame key + same content → duplicate · 異版 → revision · 古い版 → stale\ninbox processed / messages / revisions / tombstone / jobs / checkpoint / coverage を原子的に確定",
        fill=BLUE,
        stroke="#7C9BBE",
        size=17,
        bold=True,
    )
    pg = p.add(
        140,
        1190,
        520,
        145,
        "PostgreSQL archive\nmessages · revisions · raw inbox\nimport source hash / parser revision / coverage",
        fill=PAPER,
        size=16,
        bold=True,
    )
    workers = p.add(
        810,
        1190,
        520,
        145,
        "durable DB jobs / workers\nattachment · local embedding · retention/purge\nlease / retry / version fence",
        fill=GREEN,
        stroke="#86A68F",
        size=16,
        bold=True,
    )
    objects = p.add(
        1480,
        1190,
        520,
        145,
        "age-encrypted object store\nfile bytes are downloaded only in target design\ncurrent implementation: metadata only",
        fill=PAPER,
        size=16,
        bold=True,
    )
    retention = p.add(
        570,
        1370,
        1000,
        75,
        "削除 / 保持期限 → body・raw・revision・vector・添付をpurge · 最新tombstoneがlate importとrestore後の再公開を防止",
        fill=AMBER,
        stroke="#C9A34B",
        size=15,
        bold=True,
    )

    p.connect(slack, live, source_side="south", target_side="north", note="approved scope only")
    p.connect(past, staging, source_side="south", target_side="north", note="local copy only")
    p.connect(live, live_durable, source_side="south", target_side="north", note="events durable before ACK")
    p.connect(staging, map_scope, source_side="south", target_side="north", note="hash + source format")
    p.connect(live_durable, normalizer, source_side="east", target_side="west", points=((610, 582), (610, 775)), note="inbox replay")
    p.connect(map_scope, normalizer, source_side="west", target_side="east", points=((1435, 582), (1435, 775)), note="validated mapping")
    p.connect(normalizer, hold, source_side="east", target_side="west", color="#B36A6A", dashed=True, note="invalid/unknown branch")
    p.connect(normalizer, commit, source_side="south", target_side="north", note="normalized events")
    p.connect(commit, pg, source_side="southwest", target_side="north", points=((680, 1145), (400, 1145)), note="commit / checkpoint")
    p.connect(commit, workers, source_side="south", target_side="north", note="durable jobs")
    p.connect(workers, objects, source_side="east", target_side="west", note="encrypt then publish")
    p.connect(commit, retention, source_side="south", target_side="north", color="#9A7A32", note="policy-versioned purge")
    p.connect(retention, pg, source_side="west", target_side="west", color="#9A7A32", points=((520, 1407), (80, 1407), (80, 1262)), note="purge/tombstone fence")
    p.connect(retention, objects, source_side="east", target_side="east", color="#9A7A32", points=((1700, 1407), (2070, 1407), (2070, 1262)), note="object deletion")
    return p


def add_page_3() -> Page:
    p = Page("03 閲覧・検索・認可", "p03", 2160, 1410)
    p.zone(60, 65, 2040, 1260, "Archive host · private data plane", fill="#F6F8FA")

    user = p.add(900, 95, 340, 72, "利用者\n個人principal", fill=SLATE, size=19, bold=True)
    idp = p.add(
        95,
        255,
        420,
        110,
        "会社IdP / OIDC等\n具体IdPは未選定",
        fill=AMBER,
        stroke="#C9A34B",
        size=18,
        bold=True,
        dashed=True,
    )
    browser = p.add(850, 250, 440, 82, "Browser UI\nTLS · no direct DB access", fill=PAPER, size=18, bold=True)
    principal = p.add(
        95,
        465,
        420,
        140,
        "検証済み issuer + subject\n→ principal / session\n本人の有効性・失効を毎回確認",
        fill=BLUE,
        stroke="#7C9BBE",
        size=16,
        bold=True,
    )
    api = p.add(850, 420, 440, 105, "Archive API\nAuthContextはサーバーが生成", fill=PAPER, size=18, bold=True)
    policy = p.add(
        650,
        620,
        850,
        150,
        "現在の認可scope\nprincipal · workspace · channel membership · collection target · archive policy\nauthz/policy epoch · disabled/stale/unknown は拒否",
        fill=GREEN,
        stroke="#86A68F",
        size=17,
        bold=True,
    )
    cursor = p.add(
        95,
        690,
        420,
        120,
        "opaque keyset cursor\nprincipal / filter / policy epoch / expiryに束縛\n認可そのものにはしない",
        fill=PAPER,
        size=16,
        bold=True,
    )
    timeline = p.add(95, 930, 420, 115, "timeline / thread\n認可後に本文・返信を返す", fill=PAPER, size=17, bold=True)
    literal = p.add(600, 930, 420, 115, "literal search\nPostgreSQL + pg_trgm", fill=PAPER, size=17, bold=True)
    semantic = p.add(
        1110,
        930,
        430,
        115,
        "semantic search\nlocal model → pgvector exact\nversion / model revision一致",
        fill=GREEN,
        stroke="#86A68F",
        size=16,
        bold=True,
    )
    files = p.add(
        1570,
        930,
        420,
        115,
        "attachment endpoint\nvisible message referenceを検証",
        fill=PAPER,
        size=17,
        bold=True,
    )
    database = p.add(
        530,
        1130,
        910,
        120,
        "PostgreSQL (local)\n検索・件数・snippet・thread・cursor対象をscopeで絞ってから結果を生成",
        fill=BLUE,
        stroke="#7C9BBE",
        size=17,
        bold=True,
    )
    age = p.add(
        1570,
        1130,
        420,
        120,
        "age object store\n認可後decrypt → verify\n再度session / membershipを確認",
        fill=AMBER,
        stroke="#C9A34B",
        size=16,
        bold=True,
    )
    p.text(
        600,
        1260,
        1390,
        52,
        "message body / attachment / embeddingはホスト内。AWSや外部modelへ送らない。",
        size=16,
        color="#4E5B6D",
        align="center",
        bold=True,
    )
    p.text(
        95,
        1260,
        460,
        58,
        "D0 token-fileは開発用。\n本番IdP認証とは別。",
        size=15,
        color="#6B7685",
        align="left",
    )

    p.connect(user, browser, source_side="south", target_side="north", note="person to UI")
    p.connect(idp, principal, source_side="south", target_side="north", note="verified identity")
    p.connect(browser, api, source_side="south", target_side="north", note="HTTPS/TLS request")
    p.connect(api, policy, source_side="south", target_side="north", note="authenticate and evaluate")
    p.connect(principal, policy, source_side="east", target_side="west", points=((565, 535), (565, 695)), note="server-verified principal")
    p.connect(policy, cursor, source_side="west", target_side="east", points=((585, 695), (585, 750)), color=LIGHT_LINE, dashed=True, note="cursor binding")
    p.connect(policy, timeline, source_side="southwest", target_side="north", points=((760, 815), (300, 815)), note="authorized read")
    p.connect(policy, literal, source_side="south", target_side="north", points=((850, 875),), note="scope first")
    p.connect(policy, semantic, source_side="southeast", target_side="north", points=((1415, 815), (1325, 815)), note="scope first")
    p.connect(policy, files, source_side="east", target_side="north", points=((1540, 695), (1780, 695)), note="file visibility check")
    p.connect(timeline, database, source_side="south", target_side="northwest", points=((300, 1080), (420, 1080)), note="timeline/thread")
    p.connect(literal, database, source_side="south", target_side="north", note="literal SQL")
    p.connect(semantic, database, source_side="south", target_side="northeast", points=((1325, 1080), (1550, 1080)), note="filtered vector query")
    p.connect(files, age, source_side="south", target_side="north", note="authorize then local decrypt")
    p.connect(age, files, source_side="northwest", target_side="southeast", color="#9A7A32", dashed=True, bidirectional=True, points=((1515, 1120), (1515, 1070)), note="verified bytes")
    return p


def add_page_4() -> Page:
    p = Page("04 起動・鍵管理経路 A/B", "p04", 2360, 1440)
    p.zone(45, 65, 525, 1285, "Windows host", fill="#F7F6F2")
    p.zone(610, 65, 950, 1285, "WSL2 / Linux runtime", fill="#F2F6FA")
    p.zone(1610, 65, 710, 1285, "AWS account", fill="#F7F5FB")

    boot = p.add(
        95,
        155,
        425,
        92,
        "Windows boot / service supervisor\nサインイン前の起動目標 · 未検証",
        fill=AMBER,
        stroke="#C9A34B",
        size=17,
        bold=True,
    )
    tpm = p.add(
        95,
        345,
        425,
        105,
        "TPM 2.0 / CNG\nnon-exportable machine identity\n試験鍵生成・通常export拒否の記録のみ",
        fill=PAPER,
        stroke="#A18B57",
        size=16,
        bold=True,
    )
    helper = p.add(
        95,
        550,
        425,
        130,
        "Windows TPM auth helper\nA: Roles Anywhere署名\nB: OpenBao cert login / renew\nWindows↔WSL IPCは要検証",
        fill=PAPER,
        stroke="#A18B57",
        size=16,
        bold=True,
    )
    runtime = p.add(
        680,
        155,
        810,
        100,
        "WSL2 distro → systemd readiness\nDB / API / collectorはreadiness依存順に起動",
        fill=BLUE,
        stroke="#7C9BBE",
        size=18,
        bold=True,
    )
    bao = p.add(
        1060,
        405,
        390,
        130,
        "OpenBao (WSL2 target placement)\nindependent Raft storage\nsealed → AWS KMS Auto Unseal (A)",
        fill=AMBER,
        stroke="#C9A34B",
        size=16,
        bold=True,
    )
    token = p.add(
        680,
        650,
        310,
        105,
        "short-lived Bao token\nprotected bridge / atomic renew\nno log / no plaintext fallback",
        fill=AMBER,
        stroke="#C9A34B",
        size=15,
        bold=True,
        dashed=True,
    )
    pg = p.add(
        1040,
        800,
        410,
        145,
        "PostgreSQL + pg_tde\nB: authenticated OpenBao key provider\nDB starts only after key readiness",
        fill=PAPER,
        size=16,
        bold=True,
    )
    apps = p.add(
        875,
        1090,
        575,
        110,
        "API / workers → collector\nstart after DB + application secrets readiness",
        fill=GREEN,
        stroke="#86A68F",
        size=17,
        bold=True,
    )
    failclosed = p.add(
        95,
        940,
        425,
        155,
        "sealed / token missing / readiness false\nAPI・DB・collector stay closed\nbounded retry + secret-free alert",
        fill=RED,
        stroke="#C68282",
        size=16,
        bold=True,
    )

    iam = p.aws(
        1720,
        240,
        "identity_access_management_iam_roles_anywhere",
        "IAM Roles Anywhere",
        "Trust Anchor / role",
    )
    kms = p.aws(
        1985,
        455,
        "key_management_service",
        "AWS Key Management Service",
        "seal/unseal operations",
    )
    trail = p.aws(
        1985,
        740,
        "cloudtrail",
        "AWS CloudTrail",
        "key-control audit metadata",
        color="#E7157B",
    )
    sts = p.aws(
        1682,
        610,
        "sts",
        "AWS Security Token Service",
        "short-term credentials · A",
    )
    p.text(
        1665,
        1065,
        600,
        100,
        "A and B are separate. KMS is not called for every SQL/key read.\nNo long-term AWS access key is stored on the host.",
        size=16,
        color="#4E5B6D",
        align="center",
        bold=True,
    )

    p.connect(boot, runtime, source_side="east", target_side="west", note="start WSL at boot")
    p.connect(boot, tpm, source_side="south", target_side="north", color="#9A7A32", note="TPM available")
    p.connect(tpm, helper, source_side="south", target_side="north", color="#9A7A32", note="sign / cert login")
    p.connect(runtime, bao, source_side="south", target_side="north", points=((1085, 300), (1255, 300)), note="OpenBao starts sealed")
    p.connect(helper, iam, source_side="east", target_side="west", color="#9A7A32", points=((1560, 615), (1560, 276)), note="TPM-signed trust")
    p.connect(
        iam,
        sts,
        source_side="east",
        target_side="east",
        color="#9A7A32",
        points=((1900, 276), (1900, 649)),
        note="Roles Anywhere issue",
    )
    p.connect(
        sts,
        kms,
        source_side="east",
        target_side="east",
        color="#9A7A32",
        points=((2160, 649), (2160, 491)),
        note="short-term credential",
    )
    p.connect(kms, bao, source_side="west", target_side="east", color="#9A7A32", bidirectional=True, points=((1950, 495), (1580, 495)), note="A · Auto Unseal")
    p.connect(
        kms,
        trail,
        source_side="east",
        target_side="east",
        color=LIGHT_LINE,
        dashed=True,
        points=((2115, 491), (2115, 776)),
        note="CloudTrail event",
    )
    p.connect(helper, bao, source_side="east", target_side="west", color="#9A7A32", points=((750, 615), (750, 470)), note="B · cert auth / renew")
    p.connect(bao, token, source_side="west", target_side="north", color="#9A7A32", points=((1030, 470), (835, 470)), note="scoped, short-lived token")
    p.connect(token, pg, source_side="east", target_side="west", color="#9A7A32", note="B · authenticated token")
    p.connect(pg, bao, source_side="north", target_side="south", color="#9A7A32", bidirectional=True, points=((1445, 770), (1490, 770), (1490, 555), (1255, 555)), note="pg_tde key provider; not KMS")
    p.connect(pg, apps, source_side="south", target_side="north", note="DB readiness")
    p.connect(failclosed, pg, source_side="east", target_side="west", color="#B36A6A", dashed=True, points=((560, 1017), (560, 870), (1035, 870)), note="fail closed")
    return p


def add_page_5() -> Page:
    p = Page("05 再起動・通常復元・独立DR", "p05", 2260, 1420)
    p.zone(55, 70, 650, 1260, "通常再起動 · same host", fill="#F5F8FA")
    p.zone(755, 70, 700, 1260, "通常backup / restore", fill="#F5F8FA")
    p.zone(1505, 70, 700, 1260, "KMS / TPM独立復旧", fill="#FBF7F1")

    # Lane 1: the existing host resumes with the original TPM and AWS seal key.
    n1 = p.add(110, 175, 540, 95, "Windows / WSL2 restart\noriginal TPM and device available", fill=PAPER, size=17, bold=True)
    iam = p.aws(
        290,
        315,
        "identity_access_management_iam_roles_anywhere",
        "IAM Roles Anywhere",
        "Trust Anchor / role",
    )
    sts = p.aws(290, 465, "sts", "AWS STS", "short-term credentials")
    kms = p.aws(290, 630, "key_management_service", "AWS KMS", "same seal key")
    b1 = p.add(110, 810, 540, 105, "OpenBao Auto Unseal → B token renewal\nno manual unseal", fill=AMBER, stroke="#C9A34B", size=16, bold=True)
    db1 = p.add(110, 965, 540, 105, "PostgreSQL / WAL / age objects ready\nonly after keys and readiness checks", fill=BLUE, stroke="#7C9BBE", size=16, bold=True)
    app1 = p.add(110, 1115, 540, 95, "API / worker / collection resumes\nif dependencies are healthy", fill=GREEN, stroke="#86A68F", size=16, bold=True)
    fail1 = p.add(110, 1230, 540, 80, "Network/KMS unavailable → sealed, retry, fail closed", fill=RED, stroke="#C68282", size=15, bold=True)

    # Lane 2: operational recovery retains the original AWS/OpenBao/TDE key path.
    backup = p.add(
        805,
        165,
        600,
        205,
        "整合した通常backup\nPostgreSQL physical backup + required WAL\nOpenBao snapshot / matching TDE key versions\nencrypted attachment objects + manifest\n最新 deletion ledger は別入力",
        fill=BLUE,
        stroke="#7C9BBE",
        size=16,
        bold=True,
    )
    store = p.add(
        870,
        420,
        470,
        95,
        "shared PC外のbackup保管\n製品・保管先は未選定",
        fill=PAPER,
        size=16,
        bold=True,
    )
    restore = p.add(
        805,
        575,
        600,
        110,
        "通常restore\n元AWS KMS / OpenBao / TDE key versionが必要",
        fill=AMBER,
        stroke="#C9A34B",
        size=16,
        bold=True,
    )
    quarantine = p.add(
        805,
        765,
        600,
        100,
        "quarantine · serving disabled",
        fill=RED,
        stroke="#C68282",
        size=17,
        bold=True,
    )
    verify = p.add(
        805,
        930,
        600,
        125,
        "verify DB/WAL/object integrity\napply latest deletion ledger / retention policy",
        fill=PAPER,
        size=16,
        bold=True,
    )
    review = p.add(
        805,
        1120,
        600,
        95,
        "explicit scope review → approved API scope only",
        fill=GREEN,
        stroke="#86A68F",
        size=16,
        bold=True,
    )

    # Lane 3: the independent stream is a proposal, not a proven DR path.
    independent = p.add(
        1555,
        165,
        600,
        205,
        "独立復旧stream · design proposal\nlogical DB export + attachment stream\npublic-key encryption before ordinary file write\nnever place independent private key on host",
        fill=AMBER,
        stroke="#C9A34B",
        size=16,
        bold=True,
        dashed=True,
    )
    offsite = p.add(
        1615,
        425,
        480,
        100,
        "共有PC・AWS外の別保管領域\nproduct / operator未選定",
        fill=PAPER,
        size=16,
        bold=True,
        dashed=True,
    )
    private = p.add(
        1615,
        585,
        480,
        95,
        "offline independent recovery secret\nindependent of runtime KMS / TPM",
        fill=AMBER,
        stroke="#C9A34B",
        size=15,
        bold=True,
    )
    fresh = p.add(
        1555,
        745,
        600,
        110,
        "new PostgreSQL / OpenBao key hierarchy\nrestore from independent encrypted stream",
        fill=BLUE,
        stroke="#7C9BBE",
        size=16,
        bold=True,
    )
    quarantine_e = p.add(
        1555,
        915,
        600,
        95,
        "quarantine · serving disabled",
        fill=RED,
        stroke="#C68282",
        size=17,
        bold=True,
    )
    review_e = p.add(
        1555,
        1070,
        600,
        145,
        "verify integrity + apply latest deletion ledger\nexplicit scope review\nthen expose only approved scope",
        fill=GREEN,
        stroke="#86A68F",
        size=16,
        bold=True,
    )
    p.text(
        790,
        1240,
        680,
        75,
        "KMS喪失時、OpenBao snapshot + recovery shares\nだけではAuto Unseal/データ復旧不可。",
        size=16,
        color="#7C3333",
        align="center",
        bold=True,
    )
    p.text(
        1555,
        1240,
        600,
        60,
        "独立DRの実装・restore・再公開は未統合／未実証。",
        size=15,
        color="#6B7685",
        align="center",
    )

    p.connect(n1, iam, source_side="south", target_side="north", color="#9A7A32", note="same TPM key")
    p.connect(
        iam,
        sts,
        source_side="east",
        target_side="east",
        color="#9A7A32",
        points=((455, 351), (455, 504)),
        note="temporary role session",
    )
    p.connect(
        sts,
        kms,
        source_side="east",
        target_side="east",
        color="#9A7A32",
        points=((455, 504), (455, 669)),
        note="temporary credentials",
    )
    p.connect(
        kms,
        b1,
        source_side="east",
        target_side="east",
        color="#9A7A32",
        points=((455, 669), (455, 770), (680, 770), (680, 862)),
        note="Auto Unseal",
    )
    p.connect(b1, db1, source_side="south", target_side="north", note="Bao key provider")
    p.connect(db1, app1, source_side="south", target_side="north", note="readiness")
    p.connect(n1, fail1, source_side="east", target_side="east", color="#B36A6A", dashed=True, points=((675, 220), (685, 220), (685, 1270), (650, 1270)), note="fail-closed recovery")

    p.connect(backup, store, source_side="south", target_side="north", note="encrypted, consistent set")
    p.connect(store, restore, source_side="south", target_side="north", note="requires original keys")
    p.connect(restore, quarantine, source_side="south", target_side="north", note="restore isolated")
    p.connect(quarantine, verify, source_side="south", target_side="north", note="no serving yet")
    p.connect(verify, review, source_side="south", target_side="north", note="latest deletion state")

    p.connect(independent, offsite, source_side="south", target_side="north", color="#9A7A32", dashed=True, note="encrypted stream")
    p.connect(private, fresh, source_side="south", target_side="north", color="#9A7A32", note="independent decryption")
    p.connect(
        offsite,
        fresh,
        source_side="east",
        target_side="east",
        color="#9A7A32",
        dashed=True,
        points=((2180, 475), (2180, 800)),
        note="KMS-independent input",
    )
    p.connect(fresh, quarantine_e, source_side="south", target_side="north", note="no auto publish")
    p.connect(quarantine_e, review_e, source_side="south", target_side="north", note="verify before review")
    return p


PAGES = [add_page_1(), add_page_2(), add_page_3(), add_page_4(), add_page_5()]


def xml_escape(value: str) -> str:
    return html.escape(value, quote=True)


def cell_style(cell: Cell) -> str:
    base = (
        f"fontFamily={FONT};fontSize={cell.size};fontColor={cell.color};"
        f"align={cell.align};verticalAlign={cell.valign};whiteSpace=wrap;html=1;"
        "shadow=0;glass=0;"
    )
    if cell.kind == "aws":
        points = "[[0,0,0],[0.25,0,0],[0.5,0,0],[0.75,0,0],[1,0,0],[0,1,0],[0.25,1,0],[0.5,1,0],[0.75,1,0],[1,1,0],[0,0.25,0],[0,0.5,0],[0,0.75,0],[1,0.25,0],[1,0.5,0],[1,0.75,0]]"
        return (
            "sketch=0;outlineConnect=0;"
            f"points={points};fontColor=#232F3E;fillColor={cell.fill};"
            "strokeColor=#FFFFFF;dashed=0;verticalLabelPosition=bottom;"
            "verticalAlign=top;align=center;html=1;fontSize=12;fontStyle=0;aspect=fixed;"
            f"shape=mxgraph.aws4.resourceIcon;resIcon={cell.note};"
        )
    if cell.kind == "zone":
        return (
            "rounded=0;whiteSpace=wrap;html=1;verticalAlign=top;align=left;"
            "spacingTop=12;spacingLeft=14;" + base +
            f"fillColor={cell.fill};strokeColor={cell.stroke};strokeWidth=1.4;"
            + ("fontStyle=1;" if cell.bold else "")
        )
    if cell.kind == "text":
        return (
            "text;strokeColor=none;fillColor=none;" + base
            + ("fontStyle=1;" if cell.bold else "")
        )
    return (
        "rounded=0;whiteSpace=wrap;html=1;spacing=9;" + base
        + f"fillColor={cell.fill};strokeColor={cell.stroke};strokeWidth=1.35;"
        + ("dashed=1;dashPattern=6 4;" if cell.dashed else "")
        + ("fontStyle=1;" if cell.bold else "")
    )


SIDE_PORT = {
    "west": ("exitX=0", "exitY=0.5"),
    "east": ("exitX=1", "exitY=0.5"),
    "north": ("exitX=0.5", "exitY=0"),
    "south": ("exitX=0.5", "exitY=1"),
    "northwest": ("exitX=0", "exitY=0"),
    "northeast": ("exitX=1", "exitY=0"),
    "southwest": ("exitX=0", "exitY=1"),
    "southeast": ("exitX=1", "exitY=1"),
}
TARGET_PORT = {
    "west": ("entryX=0", "entryY=0.5"),
    "east": ("entryX=1", "entryY=0.5"),
    "north": ("entryX=0.5", "entryY=0"),
    "south": ("entryX=0.5", "entryY=1"),
    "northwest": ("entryX=0", "entryY=0"),
    "northeast": ("entryX=1", "entryY=0"),
    "southwest": ("entryX=0", "entryY=1"),
    "southeast": ("entryX=1", "entryY=1"),
}


def edge_style(edge: Edge) -> str:
    source_port = ";".join(SIDE_PORT[edge.source_side])
    target_port = ";".join(TARGET_PORT[edge.target_side])
    style = (
        "edgeStyle=orthogonalEdgeStyle;rounded=0;orthogonalLoop=1;jettySize=auto;"
        "html=1;"
        f"strokeColor={edge.color};strokeWidth={edge.width};"
        "endArrow=block;endFill=1;"
        f"fontFamily={FONT};fontSize=14;fontColor={MUTED};"
        f"{source_port};{target_port};"
    )
    if edge.bidirectional:
        style += "startArrow=block;startFill=1;"
    if edge.dashed:
        style += "dashed=1;dashPattern=6 4;"
    return style


def page_xml(page: Page) -> ET.Element:
    diagram = ET.Element("diagram", {"id": page.slug, "name": page.name})
    model = ET.SubElement(
        diagram,
        "mxGraphModel",
        {
            "dx": str(page.width),
            "dy": str(page.height),
            "grid": "1",
            "gridSize": "10",
            "guides": "1",
            "tooltips": "1",
            "connect": "1",
            "arrows": "1",
            "fold": "1",
            "page": "1",
            "pageScale": "1",
            "pageWidth": str(page.width),
            "pageHeight": str(page.height),
            "math": "0",
            "shadow": "0",
        },
    )
    root = ET.SubElement(model, "root")
    ET.SubElement(root, "mxCell", {"id": "0"})
    ET.SubElement(root, "mxCell", {"id": "1", "parent": "0"})

    # Backdrops render first, then orthogonal connectors, then foreground nodes.
    ordered_cells = [c for c in page.cells if c.role == "container"]
    ordered_edges = page.edges
    foreground = [c for c in page.cells if c.role != "container"]

    def emit_cell(c: Cell) -> None:
        attributes = {"id": c.id, "value": "", "style": cell_style(c), "vertex": "1", "parent": "1"}
        if c.kind != "aws":
            attributes["value"] = "<div>" + "<br/>".join(xml_escape(line) for line in c.value.split("\n")) + "</div>"
        cell = ET.SubElement(root, "mxCell", attributes)
        ET.SubElement(
            cell,
            "mxGeometry",
            {"x": str(c.x), "y": str(c.y), "width": str(c.w), "height": str(c.h), "as": "geometry"},
        )

    for c in ordered_cells:
        emit_cell(c)
    for e in ordered_edges:
        edge = ET.SubElement(
            root,
            "mxCell",
            {
                "id": e.id,
                "value": "",
                "style": edge_style(e),
                "edge": "1",
                "parent": "1",
                "source": e.source,
                "target": e.target,
            },
        )
        geometry = ET.SubElement(edge, "mxGeometry", {"relative": "1", "as": "geometry"})
        if e.points:
            points = ET.SubElement(geometry, "Array", {"as": "points"})
            for x, y in e.points:
                ET.SubElement(points, "mxPoint", {"x": str(x), "y": str(y)})
    for c in foreground:
        emit_cell(c)
    return diagram


def write_drawio(path: Path) -> None:
    root = ET.Element(
        "mxfile",
        {
            "host": "app.diagrams.net",
            "modified": "2026-09-28T00:00:00.000Z",
            "agent": "SlackLogger deterministic architecture diagram generator",
            "version": "31.1.5",
            "type": "device",
        },
    )
    for page in PAGES:
        root.append(page_xml(page))
    tree = ET.ElementTree(root)
    ET.indent(tree, space="  ")
    path.write_bytes(b'<?xml version="1.0" encoding="UTF-8"?>\n' + ET.tostring(root, encoding="utf-8"))


def validate_design(pages: list[Page]) -> None:
    if len(pages) != 5:
        raise ValueError(f"expected 5 pages, got {len(pages)}")
    for page in pages:
        cell_ids = {c.id for c in page.cells}
        edge_ids = {e.id for e in page.edges}
        if len(cell_ids) != len(page.cells) or len(edge_ids) != len(page.edges) or cell_ids & edge_ids:
            raise ValueError(f"duplicate mxCell id in {page.name}")
        by_id = {c.id: c for c in page.cells}
        foreground = [c for c in page.cells if c.role != "container"]
        for c in page.cells:
            if c.x < 0 or c.y < 0 or c.w <= 0 or c.h <= 0 or c.x + c.w > page.width or c.y + c.h > page.height:
                raise ValueError(f"cell outside page: {page.name}:{c.id} ({c.note})")
        for i, a in enumerate(foreground):
            for b in foreground[i + 1 :]:
                if a.x < b.x + b.w and a.x + a.w > b.x and a.y < b.y + b.h and a.y + a.h > b.y:
                    raise ValueError(f"visual node overlap in {page.name}: {a.id} and {b.id}")
        for edge in page.edges:
            if edge.source not in by_id or edge.target not in by_id:
                raise ValueError(f"dangling edge endpoint in {page.name}: {edge.id}")
            if edge.source == edge.target:
                raise ValueError(f"self edge in {page.name}: {edge.id}")
            if edge.source_side not in SIDE_PORT or edge.target_side not in TARGET_PORT:
                raise ValueError(f"invalid connector port in {page.name}: {edge.id}")
        if page.slug in ("p01", "p04", "p05") and not any(c.kind == "aws" for c in page.cells):
            raise ValueError(f"AWS official service icons missing from {page.name}")


def validate_xml(path: Path) -> None:
    tree = ET.parse(path)
    root = tree.getroot()
    diagrams = root.findall("diagram")
    if len(diagrams) != 5:
        raise ValueError(f"draw.io page count is {len(diagrams)}, expected 5")
    for diagram, design in zip(diagrams, PAGES, strict=True):
        model = diagram.find("mxGraphModel")
        if model is None:
            raise ValueError(f"missing mxGraphModel: {diagram.get('name')}")
        width = int(model.get("pageWidth", "0"))
        height = int(model.get("pageHeight", "0"))
        if width != design.width or height != design.height:
            raise ValueError(f"page dimension mismatch: {diagram.get('name')}")
        cells = model.findall("./root/mxCell")
        ids = [cell.get("id") for cell in cells]
        if len(ids) != len(set(ids)):
            raise ValueError(f"duplicate XML mxCell ids in {diagram.get('name')}")
        by_id = {cell.get("id"): cell for cell in cells}
        for cell in cells:
            if cell.get("edge") == "1":
                if cell.get("source") not in by_id or cell.get("target") not in by_id:
                    raise ValueError(f"unconnected XML edge: {diagram.get('name')}:{cell.get('id')}")
                style = cell.get("style", "")
                if "orthogonalEdgeStyle" not in style or "rounded=0" not in style:
                    raise ValueError(f"connector is not orthogonal/square: {cell.get('id')}")
                if not all(key in style for key in ("exitX=", "exitY=", "entryX=", "entryY=")):
                    raise ValueError(f"connector lacks explicit edge-center endpoints: {cell.get('id')}")
                geometry = cell.find("mxGeometry")
                if geometry is None:
                    raise ValueError(f"edge has no geometry: {cell.get('id')}")
                for point in geometry.findall("./Array/mxPoint"):
                    x, y = float(point.get("x", "nan")), float(point.get("y", "nan"))
                    if not math.isfinite(x) or not math.isfinite(y) or not (0 <= x <= width and 0 <= y <= height):
                        raise ValueError(f"edge waypoint outside page: {diagram.get('name')}:{cell.get('id')}")
            elif cell.get("vertex") == "1" and cell.get("id") not in ("0", "1"):
                geom = cell.find("mxGeometry")
                if geom is None:
                    raise ValueError(f"missing vertex geometry: {cell.get('id')}")
                x, y, w, h = (float(geom.get(k, "nan")) for k in ("x", "y", "width", "height"))
                if not all(math.isfinite(n) for n in (x, y, w, h)) or x < 0 or y < 0 or w <= 0 or h <= 0 or x + w > width or y + h > height:
                    raise ValueError(f"invalid vertex geometry: {diagram.get('name')}:{cell.get('id')}")
                image_style = cell.get("style", "")
                if "shape=mxgraph.aws4.resourceIcon" in image_style:
                    if "resIcon=mxgraph.aws4." not in image_style:
                        raise ValueError(f"AWS4 service shape has no verified resIcon: {cell.get('id')}")
                    if "strokeColor=#FFFFFF" not in image_style or "points=[[" not in image_style:
                        raise ValueError(f"AWS4 service shape lacks official glyph/connection anchors: {cell.get('id')}")


def find_drawio(explicit: str | None) -> str:
    if explicit:
        candidate = Path(explicit)
        if not candidate.is_file():
            raise FileNotFoundError(f"draw.io CLI does not exist: {candidate}")
        return str(candidate)
    found = shutil.which("drawio")
    if found:
        return found
    for candidate in DRAWIO_PATHS:
        if Path(candidate).is_file():
            return candidate
    raise FileNotFoundError("draw.io desktop CLI not found; install is intentionally not attempted")


def validate_local_aws4_stencils(drawio: str) -> None:
    executable = Path(drawio).resolve()
    if len(executable.parents) < 3:
        raise ValueError(f"cannot locate the installed draw.io app bundle: {executable}")
    archive = executable.parents[2] / "Contents" / "Resources" / "app.asar"
    if not archive.is_file():
        raise FileNotFoundError(f"cannot verify built-in AWS4 stencils: {archive}")
    packed = archive.read_bytes()
    json_size = int.from_bytes(packed[12:16], "little")
    app_index = json.loads(packed[16 : 16 + json_size])
    found: list[dict[str, object]] = []

    def walk(prefix: str, entries: dict[str, object]) -> None:
        for name, entry in entries.items():
            if not isinstance(entry, dict):
                continue
            current = f"{prefix}/{name}".strip("/")
            if current.endswith("/stencils/aws4.xml"):
                found.append(entry)
            children = entry.get("files")
            if isinstance(children, dict):
                walk(current, children)

    walk("", app_index["files"])
    if len(found) != 1:
        raise ValueError(f"expected one local AWS4 stencil library, found {len(found)}")
    record = found[0]
    start = 16 + json_size + int(record["offset"])
    stencil_xml = ET.fromstring(packed[start : start + int(record["size"])])
    actual = {
        re.sub(r"[^a-z0-9]+", "_", shape.get("name", "").lower()).strip("_")
        for shape in stencil_xml.iter()
        if shape.tag.rsplit("}", 1)[-1] == "shape"
    }
    requested = {
        cell.note.removeprefix("mxgraph.aws4.")
        for page in PAGES
        for cell in page.cells
        if cell.kind == "aws"
    }
    missing = sorted(requested - actual)
    if missing:
        raise ValueError("unknown AWS4 stencil names in installed draw.io: " + ", ".join(missing))


def check_exported_svg(path: Path, page: Page) -> None:
    if "Text is not SVG - cannot display" in path.read_text(encoding="utf-8"):
        raise ValueError(f"draw.io SVG fallback footer was not removed: {path.name}")
    root = ET.parse(path).getroot()
    if root.tag.rsplit("}", 1)[-1] != "svg":
        raise ValueError(f"export is not SVG: {path.name}")
    viewbox = root.get("viewBox")
    if not viewbox:
        raise ValueError(f"SVG has no viewBox: {path.name}")
    values = [float(part) for part in viewbox.replace(",", " ").split()]
    if len(values) != 4 or not all(math.isfinite(value) for value in values) or values[2] <= 0 or values[3] <= 0:
        raise ValueError(f"invalid SVG viewBox: {path.name}: {viewbox}")
    if values[0] > 0 or values[1] > 0 or values[0] + values[2] < page.width or values[1] + values[3] < page.height:
        raise ValueError(f"SVG viewBox truncates the page geometry: {path.name} {viewbox}")
    for dimension in ("width", "height"):
        value = root.get(dimension, "")
        if not value or not any(unit in value for unit in ("px", "pt", "in", "cm", "mm")):
            raise ValueError(f"SVG {dimension} has no explicit units: {path.name}")
    for cell in (cell for cell in page.cells if cell.kind == "aws"):
        group = next(
            (element for element in root.iter() if element.get("data-cell-id") == cell.id),
            None,
        )
        if group is None:
            raise ValueError(f"AWS4 service icon is absent from SVG: {page.name}:{cell.note}")
        glyphs = [
            element
            for element in group.iter()
            if element.tag.rsplit("}", 1)[-1] in ("path", "rect", "polygon", "ellipse")
        ]
        if len(glyphs) < 2:
            raise ValueError(f"AWS4 service icon did not render its stencil glyph: {page.name}:{cell.note}")
    for element in root.iter():
        href = element.get("href") or element.get("{http://www.w3.org/1999/xlink}href")
        if href and href.startswith(("http:", "https:", "file:")):
            raise ValueError(f"SVG contains an external resource/link: {path.name}")
    text_nodes = [element.text or "" for element in root.iter() if element.tag.rsplit("}", 1)[-1] == "text"]
    if not text_nodes:
        raise ValueError(f"SVG contains no rendered text: {path.name}")
    all_text = "".join(text_nodes)
    if "�" in all_text or "□" in all_text:
        raise ValueError(f"Japanese text substitution glyph found in {path.name}")


def remove_drawio_svg_hint(path: Path) -> None:
    """Remove draw.io's stock SVG footer and external DTD declaration."""
    source = path.read_text(encoding="utf-8")
    source, doctype_count = re.subn(
        r'<!DOCTYPE svg PUBLIC "[^"]*" "[^"]*">',
        "",
        source,
    )
    if doctype_count != 1:
        raise ValueError(f"unexpected draw.io SVG doctype in {path.name}")
    marker = "Text is not SVG - cannot display"
    if marker in source:
        footer = re.compile(
            r'<switch><g requiredFeatures="http://www\.w3\.org/TR/SVG11/feature#Extensibility"/>'
            r'<a transform="translate\(0,-5\)" xlink:href="https://www\.drawio\.com/doc/faq/svg-export-text-problems" target="_blank">'
            r'<text[^>]*>Text is not SVG - cannot display</text></a></switch>'
        )
        source, count = footer.subn("", source)
        if count != 1:
            raise ValueError(f"unexpected draw.io SVG footer format in {path.name}")
    path.write_text(source, encoding="utf-8")


def render(path: Path, drawio: str) -> None:
    raster = shutil.which("rsvg-convert")
    if not raster:
        raise FileNotFoundError("rsvg-convert not found; no renderer will be installed")
    for index, page in enumerate(PAGES, start=1):
        # Stable human-facing output names are deliberately declared, not inferred from page labels.
        svg = HERE / OUTPUTS[index - 1][1]
        png = HERE / OUTPUTS[index - 1][2]
        command = [
            drawio,
            "--export",
            str(path),
            "--output",
            str(svg),
            "--format",
            "svg",
            "--page-index",
            str(index),
            "--size",
            "page",
            "--theme",
            "light",
            "--embed-svg-images",
            "--embed-svg-fonts",
            "false",
        ]
        subprocess.run(command, check=True, timeout=120, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        remove_drawio_svg_hint(svg)
        check_exported_svg(svg, page)
        subprocess.run(
            [raster, "--background-color", "white", "--width", "2200", "--output", str(png), str(svg)],
            check=True,
            timeout=120,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        if not png.is_file() or png.stat().st_size < 10_000:
            raise ValueError(f"PNG export is missing or unexpectedly small: {png.name}")
        header = png.read_bytes()[:24]
        if len(header) != 24 or header[:8] != b"\x89PNG\r\n\x1a\n":
            raise ValueError(f"invalid PNG signature: {png.name}")
        pixel_width, pixel_height = struct.unpack(">II", header[16:24])
        expected_height = round(2200 * page.height / page.width)
        if pixel_width != 2200 or abs(pixel_height - expected_height) > 1:
            raise ValueError(f"unexpected PNG dimensions for {page.name}: {pixel_width}x{pixel_height}")


OUTPUTS = [
    ("overview", "page-01-overview.svg", "page-01-overview.png"),
    ("ingestion", "page-02-ingestion.svg", "page-02-ingestion.png"),
    ("access-search", "page-03-access-search.svg", "page-03-access-search.png"),
    ("startup-keys", "page-04-startup-keys.svg", "page-04-startup-keys.png"),
    ("backup-dr", "page-05-backup-dr.svg", "page-05-backup-dr.png"),
]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--drawio", help="path to the installed draw.io desktop CLI")
    parser.add_argument("--xml-only", action="store_true", help="build and validate the editable XML without rendering")
    parser.add_argument("--force", action="store_true", help="replace only this diagram folder's generated outputs")
    args = parser.parse_args()

    out = HERE / "slacklogger-target-architecture.drawio"
    outputs = [out] + [HERE / name for _, svg, png in OUTPUTS for name in (svg, png)]
    if not args.force:
        existing = [file.name for file in outputs if file.exists()]
        if existing:
            raise FileExistsError("refusing to overwrite existing artifacts without --force: " + ", ".join(existing))
    validate_design(PAGES)
    write_drawio(out)
    validate_xml(out)
    if not args.xml_only:
        drawio = find_drawio(args.drawio)
        validate_local_aws4_stencils(drawio)
        render(out, drawio)
    print(f"validated {len(PAGES)} pages: {out}")
    if not args.xml_only:
        for _, svg, png in OUTPUTS:
            print(f"rendered {svg} and {png}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:  # concise, secret-free renderer diagnostics
        print(f"diagram generation failed: {type(error).__name__}: {error}", file=sys.stderr)
        raise SystemExit(1)
