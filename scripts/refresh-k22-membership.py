#!/usr/bin/env python3
"""Fixed k22 membership refresh. Secrets consumed from private files, never logged."""
import argparse, hashlib, json, os, pathlib, stat, subprocess, time, urllib.error, urllib.parse, urllib.request, uuid
TEAM='T06QNS223C4'; CHANNEL='C073XQXCZU6'; VIEWER='U0BQL2WANKF'; TTL=600
class Unconfirmed(Exception): pass
class RateLimited(Unconfirmed):
 def __init__(self, seconds): self.seconds=seconds
class NoRedirect(urllib.request.HTTPRedirectHandler):
 def redirect_request(self, *args, **kwargs): return None

def private_bytes(path, limit=1048576):
 p=pathlib.Path(path); require(p.is_absolute() and str(p.resolve())==str(p))
 parent=p.parent.stat(); require(parent.st_uid==os.getuid() and stat.S_IMODE(parent.st_mode)==0o700)
 fd=os.open(p,os.O_RDONLY|os.O_NOFOLLOW|os.O_NONBLOCK)
 try:
  a=os.fstat(fd); require(stat.S_ISREG(a.st_mode) and a.st_uid==os.getuid() and stat.S_IMODE(a.st_mode)==0o600 and a.st_nlink==1 and a.st_size<=limit)
  data=os.read(fd,limit+1); b=os.fstat(fd)
  require(len(data)==a.st_size and (a.st_ino,a.st_size,a.st_mtime_ns,a.st_ctime_ns)==(b.st_ino,b.st_size,b.st_mtime_ns,b.st_ctime_ns)); return data
 finally: os.close(fd)
def require(value):
 if not value: raise Unconfirmed()
def config(path,pin):
 raw=private_bytes(path); require(hashlib.sha256(raw).hexdigest()==pin)
 v=json.loads(raw); require(v['revision']=='k22-membership-refresh-v1' and v['team_id']==TEAM and v['slack_channel_id']==CHANNEL and v['slack_user_id']==VIEWER)
 for k in ['principal_id','workspace_id','channel_id']: require(str(uuid.UUID(v[k]))==v[k] and uuid.UUID(v[k]).int>1000)
 require(len(v['database_target_sha256'])==64 and all(c in '0123456789abcdef' for c in v['database_target_sha256']))
 return v
class Slack:
 def __init__(self,token):
  self.token=token; self.http=urllib.request.build_opener(urllib.request.ProxyHandler({}),NoRedirect())
 def call(self,method,query=None):
  req=urllib.request.Request('https://slack.com/api/'+method+'?'+urllib.parse.urlencode(query or {}),headers={'Authorization':'Bearer '+self.token})
  try:
   with self.http.open(req,timeout=30) as r: raw=r.read(1048577); require(len(raw)<=1048576)
  except urllib.error.HTTPError as e:
   if e.code==429:
    s=e.headers.get('Retry-After','300'); raise RateLimited(int(s) if s.isdigit() else 300)
   raise Unconfirmed() from None
  v=json.loads(raw); require(isinstance(v,dict) and v.get('ok') is True); return v

def confirmed_active(call):
 a=call('auth.test'); require(a.get('team_id')==TEAM and a.get('url')=='https://skk-from2024.slack.com/')
 c=call('conversations.info',{'channel':CHANNEL}); require(c.get('context_team_id',TEAM)==TEAM)
 c=c.get('channel',{}); require(c.get('id')==CHANNEL and c.get('team_id',TEAM)==TEAM)
 require(c.get('is_channel') is True and c.get('is_private') is False and c.get('is_im') is False and c.get('is_mpim') is False)
 if c.get('is_archived') is True: return False
 require(c.get('is_archived') is False)
 u=call('users.info',{'user':VIEWER}).get('user',{}); require(u.get('id')==VIEWER and u.get('team_id')==TEAM)
 require(isinstance(u.get('deleted'),bool) and isinstance(u.get('is_bot'),bool))
 if u['deleted'] or u['is_bot']: return False
 cursor=''; seen=set()
 for _ in range(10):
  q={'channel':CHANNEL,'limit':'200'}
  if cursor: q['cursor']=cursor
  m=call('conversations.members',q); require(m.get('context_team_id',TEAM)==TEAM)
  members=m.get('members'); require(isinstance(members,list) and len(members)<=200 and all(isinstance(x,str) for x in members))
  # Require pagination metadata even when the viewer is found: malformed != proof.
  nxt=m.get('response_metadata',{}).get('next_cursor'); require(isinstance(nxt,str) and len(nxt)<=4096 and not any(ord(c)<32 for c in nxt))
  if VIEWER in members: return True
  if not nxt: return False
  require(nxt not in seen); seen.add(nxt); cursor=nxt
 raise Unconfirmed()

def db(v,pgpass,sql):
 # psql consumes existing owner pgpass; no password/token value enters argv/env.
 private_bytes(pgpass,65536) # private owner file only consumed, never emitted
 env={'PATH':'/usr/bin:/bin','LANG':'C','PGHOST':'127.0.0.1','PGPORT':'55434','PGDATABASE':'slacklogger_k22','PGUSER':'slacklogger_owner','PGPASSFILE':str(pgpass),'PGCONNECT_TIMEOUT':'5'}
 p=subprocess.run(['/usr/bin/psql','-X','-w','-q','-t','-A','-v','ON_ERROR_STOP=1'],input=sql,text=True,capture_output=True,env=env,timeout=30)
 require(p.returncode==0); return p.stdout.strip()
def guard(v):
 p,w,c=(v[k] for k in ['principal_id','workspace_id','channel_id'])
 return f"""current_database()='slacklogger_k22' AND current_user='slacklogger_owner'
 AND EXISTS(SELECT 1 FROM principals WHERE id='{p}' AND status='enabled')
 AND EXISTS(SELECT 1 FROM workspaces WHERE id='{w}' AND slack_team_id='{TEAM}' AND state='enabled')
 AND EXISTS(SELECT 1 FROM channels c JOIN collection_targets ct ON ct.channel_id=c.id AND ct.workspace_id=c.workspace_id WHERE c.id='{c}' AND c.workspace_id='{w}' AND c.slack_channel_id='{CHANNEL}' AND c.collected AND ct.enabled AND ct.approved_scope='messages')
 AND EXISTS(SELECT 1 FROM slack_identity_links WHERE principal_id='{p}' AND workspace_id='{w}' AND slack_user_id='{VIEWER}' AND verified_at IS NOT NULL)
 AND NOT EXISTS(SELECT 1 FROM slack_identity_links WHERE principal_id='{p}' AND (workspace_id<>'{w}' OR slack_user_id<>'{VIEWER}'))"""
def update(v,pgpass,active,started):
 # Lock only existing fixed membership; assert scope and logical database identity again in transaction.
 raw=db(v,pgpass,'SELECT identity_id FROM ingestion_ledger_database_identity WHERE singleton;')
 identity=str(uuid.UUID(raw)); require(hashlib.sha256(json.dumps(['slacklogger.ledger.database.v1',identity],separators=(',',':')).encode()).hexdigest()==v['database_target_sha256'])
 require(not active or time.time()<started+TTL)
 p,w,c=(v[k] for k in ['principal_id','workspace_id','channel_id']); state='active' if active is True else ('inactive' if active is False else 'unknown')
 expiry=started+TTL if active else started
 sql=f"""BEGIN;
 DO $$ BEGIN IF NOT ({guard(v)}) OR NOT EXISTS(SELECT 1 FROM ingestion_ledger_database_identity WHERE singleton AND identity_id='{identity}') THEN RAISE EXCEPTION 'rejected'; END IF; END $$;
 UPDATE memberships SET state='{state}', checked_at=to_timestamp({started:.6f}), fresh_until=to_timestamp({expiry:.6f}), generation=generation+1, source='slack-k22-owner-refresh'
 WHERE workspace_id='{w}' AND channel_id='{c}' AND slack_user_id='{VIEWER}' AND checked_at<=to_timestamp({started:.6f});
 DO $$ BEGIN IF NOT EXISTS(SELECT 1 FROM memberships WHERE workspace_id='{w}' AND channel_id='{c}' AND slack_user_id='{VIEWER}' AND source='slack-k22-owner-refresh' AND checked_at=to_timestamp({started:.6f}) AND state='{state}') THEN RAISE EXCEPTION 'rejected'; END IF; END $$;
 COMMIT;"""
 db(v,pgpass,sql)
def write_state(path,value):
 p=pathlib.Path(path); require(str(p.parent.resolve())==str(p.parent) and stat.S_IMODE(p.parent.stat().st_mode)==0o700 and p.parent.stat().st_uid==os.getuid())
 tmp=p.with_name(p.name+'.pending'); fd=os.open(tmp,os.O_WRONLY|os.O_CREAT|os.O_EXCL|os.O_NOFOLLOW,0o600)
 with os.fdopen(fd,'w') as f: json.dump(value,f); f.flush(); os.fsync(f.fileno())
 os.replace(tmp,p)
def run(a):
 import fcntl
 v=config(a.config,a.config_sha256); state=pathlib.Path(a.state)
 require(state.is_absolute() and str(state.parent.resolve())==str(state.parent))
 require(stat.S_IMODE(state.parent.stat().st_mode)==0o700 and state.parent.stat().st_uid==os.getuid())
 lock=os.open(str(state)+'.lock',os.O_RDWR|os.O_CREAT|os.O_NOFOLLOW,0o600)
 try:
  fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
  previous=json.loads(private_bytes(state)) if state.exists() else {}; now=time.time()
  if now<previous.get('next_attempt_epoch',0): return 75
  started=now
  try:
   token=private_bytes(a.token_file,4096).decode().strip(); require(token and token.isascii() and not any(c.isspace() for c in token))
   active=confirmed_active(Slack(token).call); update(v,a.pgpass_file,active,started)
   write_state(state,{'next_attempt_epoch':time.time()+120,'failures':0}); return 0 if active else 78
  except Exception as e:
   # Unknown evidence invalidates the existing fixed row immediately when DB is reachable.
   # This never extends freshness, including old seed-demo thirty-day rows.
   try: update(v,a.pgpass_file,None,started)
   except Exception: pass
   failures=min(int(previous.get('failures',0))+1,5)
   delay=max(120,e.seconds) if isinstance(e,RateLimited) else min(120*2**(failures-1),1800)
   write_state(state,{'next_attempt_epoch':time.time()+delay,'failures':failures}); return 75
 finally: os.close(lock)
def main():
 p=argparse.ArgumentParser();
 for name in ['config','config-sha256','token-file','pgpass-file','state']: p.add_argument('--'+name,required=True)
 try: return run(p.parse_args())
 except Exception: return 78
if __name__=='__main__': raise SystemExit(main())
