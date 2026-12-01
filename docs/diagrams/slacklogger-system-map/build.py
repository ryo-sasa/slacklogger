#!/usr/bin/env python3
"""One static system/deployment map. Reuse only the v2 drawing primitives."""
import importlib.util
import json
import shutil
import struct
import subprocess
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('diagram_primitives', HERE.parent / 'slacklogger-architecture-v2/build.py')
d = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = d
spec.loader.exec_module(d)
d.W, d.H = 3000, 2400
DATA, AUTH, KEY, BACK, CONTROL = '#087B80', '#7953A2', '#AE6719', '#456B93', '#7A8790'
P = d.Page('system-map', 'SlackLogger システム構成・接続関係図', '', 1)
RELATIONS = []


def text(x, y, w, s, size=21, color=d.INK, bold=False):
    for i, line in enumerate(s.split('\n')):
        P.text(x, y + i*(size+9), w, line, size, color, bold)


def node(x,y,w,h,icon,title,detail,color=DATA,fill='white',small=20):
    ident=P.box(x,y,w,h,fill,d.BORDER,role='card')
    P.icon(icon,x+22,y+23,44,color)
    text(x+84,y+22,w-103,title,25,d.INK,True)
    text(x+23,y+85,w-46,detail,small,d.MUTED)
    return ident


def zone(x,y,w,h,title,subtitle,fill='#F4F8FA',dashed=False):
    ident=P.box(x,y,w,h,fill,'#AFBFCA',dash=dashed,role='zone')
    text(x+22,y+14,w-44,title,26,d.INK,True)
    if subtitle: text(x+22,y+54,w-44,subtitle,18,d.MUTED)
    return ident


def link(source,target,points,label,pos,color=DATA,dash=False,size=18):
    P.edge(points,color,2.5,dash,source=source,target=target)
    text(*pos,label,size,color,True)
    RELATIONS.append({'source':source,'target':target,'label':label.replace('\n',' / '),'color':color})


def build():
    P.box(0,0,d.W,d.H,'white','none',role='background')
    text(60,38,2500,P.title,43,d.INK,True)
    text(60,103,2800,'目標構成｜枠＝配置先・プログラムの境界　矢印＝接続元から接続先への依存・要求（時系列ではない）',22,d.MUTED)
    legends=[(60,DATA,'データ・SQL・ファイル'),(570,AUTH,'認証・資格情報'),(1030,KEY,'暗号鍵の取得・解除'),(1530,BACK,'バックアップ・復元'),(2050,CONTROL,'起動監督・監視')]
    for x,col,label in legends:
        P.edge([(x,177),(x+64,177)],col,2.6,dash=col==CONTROL)
        text(x+82,158,420,label,20,col,True)
    text(2580,158,360,'破線枠：配置未確定',18,d.MUTED)

    host=zone(480,235,1850,1665,'共有PC / Windows host','本文・DB・添付・検索はこの端末側に置く。AWSへ本文を送る構成ではない。')
    wsl=zone(520,340,1250,1520,'WSL2 / Linux filesystem','Rustアプリ・PostgreSQL・ローカルモデル・FileStore・backup', '#EEF4F7')
    aws=zone(2390,300,560,1120,'AWS account','鍵の解除・機械認証・監査', '#FCF6EE')

    browser=node(60,365,340,188,'screen','ブラウザ / UI','個人認証（本番方式は未選定）\n一覧・スレッド・検索\n添付の閲覧',d.BLUE,small=18)
    slack=node(60,675,340,190,'chat','Slack SaaS','Web API：履歴・返信\nEvents受信方式は候補\nSlack tokenで取得',d.BLUE)
    old=node(60,1030,340,190,'folder','過去ログの原本','ZIP / JSON / Excel\nローカルstaging\n出典・明示mapping',d.BLUE)
    text(65,1265,335,'原本は残す。\n不明な対応先・異版は保留。\n単なる本文一致で統合しない。',18,d.MUTED)

    app=zone(550,435,500,775,'SlackLogger / Rust','同じコードベースの実行モード・内部責務', '#FFFFFF')
    api=node(580,550,440,133,'server','Archive API / axum','session・チャンネル認可 / 検索 / 配信',small=17)
    collector=node(580,735,440,133,'sync','Collector','Slack履歴・差分 / cursor / 再試行',small=18)
    importer=node(580,920,440,133,'import','Importer / Ingest','形式変換・版管理 / 冪等更新 / 保留',small=18)
    worker=node(580,1100,440,90,'server','Worker','',small=18)
    text(666,1150,330,'添付・embedding・保持・削除',17,d.MUTED)

    model=node(1210,440,510,170,'network','ローカル埋め込みモデル','EmbeddingProvider / 本文・検索語をvector化\nモデル・revisionを固定し、外部AIへ送信しない',small=18)
    db=node(1160,735,560,445,'db','PostgreSQL + pg_tde','messages / revisions / event_inbox\n権限・membership / jobs / checkpoints\npg_trgm（通常検索） / pgvector（意味検索）\nfiles / object参照 / tombstones（削除記録）',small=20)
    P.box(1185,935,510,1,d.BORDER,'none')
    P.icon('lock',1185,960,35,KEY)
    text(1235,954,455,'pg_tde / 保存時の暗号化',23,KEY,True)
    text(1185,1000,510,'OpenBaoのDB主鍵 → DB内部鍵を保護\nDB内部鍵 → 対象テーブル・索引を暗号化\nPGDATA / WALはLinux側に保存\nWAL暗号化は対応版・設定で有効化',20,d.MUTED)
    objects=node(1160,1310,560,162,'folder','FileStore / 暗号化object','添付・旧原本 / 完全性検証 / ファイル参照\nDB鍵とは別用途の添付鍵（本番形式は未確定）',small=19)

    tpm=node(1850,415,440,270,'chip','Windows TPM / Helper','K01：AWS認証用の非exportable鍵\nK02：OpenBao認証用の別鍵\nCNG・証明書 / aws_signing_helper\ncert login・短命tokenの更新/配布\n認証されたOS境界の受け渡しを検証',AUTH,small=18)
    bao=zone(1850,845,440,490,'OpenBao','端末側の鍵・秘密管理 / P1・P2は未選定', '#FCF5E9',True)
    P.icon('vault',1880,943,43,KEY)
    text(1940,937,320,'暗号化された保存領域',22,KEY,True)
    text(1880,1000,380,'K07：pg_tde主鍵と旧バージョン\nK12：添付用の用途別鍵\nK10：Slack API token\nK11：DB接続資格情報',20,d.MUTED)
    P.line(1880,1135,2260,1135)
    text(1880,1154,380,'KMSで保護される内部鍵階層\ncert auth / policy / 短命Bao token\nDB用tokenは限定一時領域に配布\nWindows配置 or WSL配置を検証',18,d.MUTED)

    roles=node(2430,440,480,185,'aws:iam','IAM Roles Anywhere','CA / Trust Anchor / profile / IAM role\nTPM署名・証明書からAWS STSの短期資格を取得',AUTH,small=18)
    kms=node(2430,870,480,220,'aws:kms','AWS KMS','K04：KMS seal key\nOpenBaoの内部鍵階層を保護\nSlack本文を直接暗号化する鍵ではない\nDBの各SQLごとの復号には使わない',KEY,small=19)
    trail=node(2430,1240,480,142,'aws:trail','AWS CloudTrail','認証・KMS鍵操作の監査（本文は送らない）',d.BLUE,small=18)

    supervisor=node(1850,1420,440,180,'power','Windows起動監督','WSL distro・systemd起動 / readiness\n鍵 → DB → アプリの依存を管理\n解除不能なら停止・再試行',CONTROL,small=18)
    monitor=node(550,1640,500,190,'audit','監視・運用ログ','稼働状態 / 遅延 / token期限 / backup結果\n本文・検索語・資格情報をログへ出さない\n保存先・通知先の本番運用は要確定',CONTROL,small=18)
    backup=node(1160,1640,560,210,'archive','Backup / Restore','N：DB物理・WAL・添付・Bao snapshot\nE：論理export・添付を即時暗号化\nmanifest・最新削除台帳を含める\n復旧用公開鍵のみ本体へ配置',BACK,small=18)
    offsite=node(2410,1680,540,240,'archive','端末外バックアップ保管','N：通常のKMS・Bao鍵を使う復元用\nE：元AWS・元TPMに依存しない復旧用\n保存先製品は未確定 / 故障領域を分ける\nEでは暗号文と復旧秘密を別保管',BACK,small=20)
    restore=node(1850,2070,440,200,'restore','障害時の新規復元先','新しいDB / OpenBao / アプリ\n隔離 → 削除台帳適用 → 整合性検証\n対象scopeを確認してから閲覧再開',BACK,small=18)
    recovery_key=node(2410,2070,540,200,'key','PC外の独立復旧秘密鍵','K15：元PC・OpenBao・AWSに依存しない保管\n復旧時にだけ独立バックアップを解除\n本体には秘密鍵を置かない',KEY,small=19)

    # Requests/data dependencies: no implicit sequential flow between programs.
    link(browser,api,[(400,460),(452,460),(452,615),(580,615)],'HTTPS / 認可付きAPI',(407,630,171),d.BLUE, size=15)
    link(collector,slack,[(580,800),(400,800)],'HTTPS\n履歴・返信取得',(420,737,148),size=17)
    link(importer,old,[(580,990),(455,990),(455,1120),(400,1120)],'原本を読取\nローカルI/O',(425,1160,150),size=17)
    link(app,db,[(1050,845),(1160,845)],'SQLx\nSQL読書き',(1061,774,98),size=17)
    link(app,model,[(1050,530),(1210,530)],'ローカル推論\n本文・検索語',(1062,461,146),size=17)
    link(app,objects,[(1050,1145),(1100,1145),(1100,1390),(1160,1390)],'暗号化保存\n認可後に復号',(930,1273,159),size=17)
    link(app,bao,[(1050,705),(1795,705),(1795,900),(1850,900)],'用途別の秘密取得 / HTTPS・最小権限token（Slack・DB接続・添付鍵）',(1080,673,675),KEY,size=17)
    link(db,bao,[(1720,1040),(1850,1040)],'B / HTTPS\nDB主鍵取得\nBao token提示',(1730,933,119),KEY,size=16)

    link(tpm,roles,[(2290,520),(2430,520)],'TPM署名\nHTTPS認証',(2300,452,126),AUTH,size=17)
    link(roles,bao,[(2670,625),(2670,754),(2160,754),(2160,845)],'A / AWS SDKへ短期資格情報を返す（メモリ利用）',(2190,714,670),AUTH,size=18)
    link(tpm,bao,[(1910,685),(1910,845)],'B / cert login\n短命Bao token\n発行・更新',(1928,748,205),AUTH,size=16)
    link(tpm,db,[(1850,600),(1760,600),(1760,790),(1720,790)],'B / 短命Bao tokenを限定領域へ配布\npg_tdeはsecret_token_pathから読取',(1370,612,380),AUTH,size=17)
    link(bao,kms,[(2290,986),(2430,986)],'A / HTTPS\nAuto Unseal',(2300,917,129),KEY,size=17)
    link(kms,trail,[(2670,1090),(2670,1240)],'KMS操作監査',(2690,1155,213),d.BLUE,size=17)
    link(roles,trail,[(2910,525),(2930,525),(2930,1310),(2910,1310)],'認証監査',(2780,1180,138),d.BLUE,size=17)

    link(supervisor,wsl,[(1850,1510),(1770,1510)],'起動監督',(1745,1528,100),CONTROL,True,size=16)
    link(app,monitor,[(800,1210),(800,1640)],'health・処理状況',(823,1520,250),CONTROL,True,size=18)
    link(backup,db,[(1160,1690),(1130,1690),(1130,1120),(1160,1120)],'DB / WAL取得',(972,1490,149),BACK,size=17)
    link(backup,objects,[(1440,1640),(1440,1472)],'添付を取得',(1460,1540,244),BACK,size=18)
    link(backup,bao,[(1720,1690),(2320,1690),(2320,1250),(2290,1250)],'Bao snapshot / 鍵の版情報を取得',(1880,1645,427),BACK,size=18)
    link(backup,offsite,[(1720,1790),(2410,1790)],'暗号文の世代保存 / N・Eを区別',(1830,1745,560),BACK,size=19)
    link(offsite,restore,[(2530,1920),(2530,1990),(2070,1990),(2070,2070)],'N / Eの対応するバックアップを復元',(2065,1950,590),BACK,size=18)
    link(recovery_key,restore,[(2410,2180),(2290,2180)],'Eの復号\nに使用',(2304,2110,103),KEY,size=17)

    # A diagram key includes what is not claimed, without hiding it in another page.
    P.box(60,1980,1690,304,'#F6F8FA','none')
    text(86,1998,1638,'鍵の関係の読み方',24,d.INK,True)
    text(86,2046,1638,'KMS seal key → OpenBaoの内部鍵階層 → Bao内のDB主鍵 → pg_tde内部鍵 → DB保存データ',23,KEY,True)
    text(86,2096,1625,'添付は別用途の鍵で保護。取得時にアプリが認可・復号。TPM鍵は機械の認証用で、本文の暗号鍵ではありません。',20,d.MUTED)
    text(86,2141,1638,'これは目標構成。継続取得・汎用旧ログimport・AWS統合・無人起動・TDE復旧は未完成／未実証。',20,d.MUTED)
    text(86,2181,1638,'pg_tdeだけでは統計・temp・swap等を保護できません。G05 / F1不合格、R0 NO-GOを維持。',20,d.RED)
    text(86,2221,1638,'独立復旧：Bao snapshotとrecovery sharesだけでは、喪失したKMS鍵を代替できません。',20,d.MUTED)
    text(60,2328,2750,'静的なシステム構成・配置図 / C4 Deployment・Containerの表現を参考に、鍵の依存関係を併記 / 設計 v1.1 / 2026-09-29',17,d.MUTED)
    return P


def main():
    page=build()
    stats=d.validate([page])
    d.check_typography([page])
    out=HERE/'slacklogger-system-map.drawio'
    out.write_bytes(d.drawio([page]))
    svg=HERE/'slacklogger-system-map.svg'
    svg.write_text(d.svg(page),encoding='utf-8')
    assert len(ET.parse(out).getroot().findall('diagram'))==1
    raster=shutil.which('rsvg-convert') or '/opt/homebrew/bin/rsvg-convert'
    for width,name in [(3600,'slacklogger-system-map.png'),(1800,'slacklogger-system-map-preview.png')]:
        output=HERE/name
        subprocess.run([raster,'--width',str(width),'--output',str(output),str(svg)],check=True,timeout=120)
        assert struct.unpack('>II',output.read_bytes()[16:24])==(width,round(width*d.H/d.W))
    result=subprocess.run(['/Applications/draw.io.app/Contents/MacOS/draw.io','--export',str(out),
        '--output',str(HERE/'drawio-check.png'),'--format','png','--page-index','1','--size','page',
        '--theme','light','--scale','1'],capture_output=True,timeout=120)
    if result.returncode: raise RuntimeError('draw.io export failed')
    assert (HERE/'drawio-check.png').exists()
    (HERE/'validation.json').write_text(json.dumps({'pages':stats,'page_count':1,'relationships':RELATIONS,
        'typography_and_line_crossings':'pass','drawio_export':'pass','external_assets':False},ensure_ascii=False,indent=2)+'\n',encoding='utf-8')
    print(f'Validated and rendered ONE system map: {len(RELATIONS)} labeled relationships.')


if __name__=='__main__':
    main()
