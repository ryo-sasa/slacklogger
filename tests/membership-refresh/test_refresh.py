import importlib.util,pathlib,unittest,unittest.mock as mock,uuid,hashlib,json,tempfile
ROOT=pathlib.Path(__file__).resolve().parents[2]
spec=importlib.util.spec_from_file_location('refresh',ROOT/'scripts/refresh-k22-membership.py');m=importlib.util.module_from_spec(spec);spec.loader.exec_module(m)
def replies():
 return {'auth.test':{'team_id':m.TEAM,'url':'https://skk-from2024.slack.com/'},'conversations.info':{'channel':{'id':m.CHANNEL,'is_channel':True,'is_private':False,'is_im':False,'is_mpim':False,'is_archived':False}},'users.info':{'user':{'id':m.VIEWER,'team_id':m.TEAM,'deleted':False,'is_bot':False}},'conversations.members':{'members':[m.VIEWER],'response_metadata':{'next_cursor':''}}}
class Refresh(unittest.TestCase):
 def test_confirmed_active(self): self.assertTrue(m.confirmed_active(lambda name,q=None:replies()[name]))
 def test_removed_after_full_pagination(self):
  r=replies();pages=[{'members':['synthetic-other'],'response_metadata':{'next_cursor':'next'}},{'members':[],'response_metadata':{'next_cursor':''}}]
  self.assertFalse(m.confirmed_active(lambda name,q=None: pages.pop(0) if name=='conversations.members' else r[name]))
 def test_deleted_and_bot_and_archived(self):
  for method,field in [('users.info','deleted'),('users.info','is_bot'),('conversations.info','is_archived')]:
   r=replies();r[method]['user' if method=='users.info' else 'channel'][field]=True
   self.assertFalse(m.confirmed_active(lambda name,q=None:r[name]))
 def test_wrong_identity_and_team_and_channel(self):
  for method,field in [('users.info','id'),('users.info','team_id'),('conversations.info','id')]:
   r=replies();r[method]['user' if method=='users.info' else 'channel'][field]='wrong'
   with self.assertRaises(m.Unconfirmed):m.confirmed_active(lambda name,q=None:r[name])
 def test_missing_user_flags_unconfirmed(self):
  r=replies();del r['users.info']['user']['deleted']
  with self.assertRaises(m.Unconfirmed):m.confirmed_active(lambda name,q=None:r[name])
 def test_missing_cursor_and_repeated_cursor_unconfirmed(self):
  for page in [{'members':[m.VIEWER]},{'members':[],'response_metadata':{'next_cursor':'same'}}]:
   r=replies();r['conversations.members']=page
   with self.assertRaises(m.Unconfirmed):m.confirmed_active(lambda name,q=None:r[name])
 def test_page_bound_unconfirmed_not_removed(self):
  r=replies();count=[0]
  def call(name,q=None):
   if name=='conversations.members':
    count[0]+=1;return {'members':[],'response_metadata':{'next_cursor':str(count[0])}}
   return r[name]
  with self.assertRaises(m.Unconfirmed):m.confirmed_active(call)
  self.assertEqual(count[0],10)
 def test_db_update_fixed_only_and_short_ttl(self):
  identity=str(uuid.UUID(int=123456));v={k:str(uuid.UUID(int=10000+i)) for i,k in enumerate(['principal_id','workspace_id','channel_id'])};v['database_target_sha256']=hashlib.sha256(json.dumps(['slacklogger.ledger.database.v1',identity],separators=(',',':')).encode()).hexdigest();queries=[]
  def db(v,p,sql):queries.append(sql);return identity if len(queries)==1 else ''
  with mock.patch.object(m,'db',db),mock.patch.object(m.time,'time',return_value=1100):m.update(v,'unused',True,1000)
  self.assertIn('to_timestamp(1600.000000)',queries[-1]);self.assertIn("slack_user_id='U0BQL2WANKF'",queries[-1]);self.assertNotIn('INSERT',queries[-1]);self.assertNotIn('GRANT',queries[-1])
  queries.clear()
  with mock.patch.object(m,'db',db),mock.patch.object(m.time,'time',return_value=1100):m.update(v,'unused',False,1000)
  self.assertIn("state='inactive'",queries[-1]);self.assertIn('fresh_until=to_timestamp(1000.000000)',queries[-1])
  queries.clear()
  with mock.patch.object(m,'db',db),mock.patch.object(m.time,'time',return_value=1100):m.update(v,'unused',None,1000)
  self.assertIn("state='unknown'",queries[-1]);self.assertIn('fresh_until=to_timestamp(1000.000000)',queries[-1])
 def test_stale_confirmation_and_wrong_db_never_update(self):
  v={'database_target_sha256':'0'*64}
  with mock.patch.object(m,'db',return_value=str(uuid.UUID(int=123456))) as db:
   with self.assertRaises(m.Unconfirmed):m.update(v,'unused',True,1000)
   self.assertEqual(db.call_count,1)
 def test_429_backoff_no_freshness_write(self):
  root=pathlib.Path(tempfile.mkdtemp(prefix='k22-refresh-synthetic-')).resolve();root.chmod(0o700)
  class Args:config='unused';config_sha256='unused';state=str(root/'state.json');token_file='unused';pgpass_file='unused'
  with mock.patch.object(m,'config',return_value={}),mock.patch.object(m,'private_bytes',return_value=b'synthetic-token'),mock.patch.object(m.Slack,'call',side_effect=m.RateLimited(900)),mock.patch.object(m,'update') as update,mock.patch.object(m,'write_state') as state,mock.patch.object(m.time,'time',return_value=1000):
   self.assertEqual(m.run(Args),75);self.assertIsNone(update.call_args.args[2]);self.assertEqual(state.call_args.args[1]['next_attempt_epoch'],1900)
 def test_expired_success_proof_never_updates(self):
  identity=str(uuid.UUID(int=123456));v={'database_target_sha256':hashlib.sha256(json.dumps(['slacklogger.ledger.database.v1',identity],separators=(',',':')).encode()).hexdigest()}
  with mock.patch.object(m,'db',return_value=identity) as db,mock.patch.object(m.time,'time',return_value=1600):
   with self.assertRaises(m.Unconfirmed):m.update(v,'unused',True,1000)
   self.assertEqual(db.call_count,1)
 def test_backoff_suppresses_even_api_request(self):
  root=pathlib.Path(tempfile.mkdtemp(prefix='k22-refresh-synthetic-')).resolve();root.chmod(0o700);state=root/'state.json';state.write_text('{}');state.chmod(0o600)
  class Args:config='unused';config_sha256='unused';token_file='unused';pgpass_file='unused'
  Args.state=str(state)
  with mock.patch.object(m,'config',return_value={}),mock.patch.object(m,'private_bytes',return_value=b'{"next_attempt_epoch":1900}'),mock.patch.object(m.Slack,'call') as api,mock.patch.object(m,'update') as update,mock.patch.object(m.time,'time',return_value=1000):
   self.assertEqual(m.run(Args),75);api.assert_not_called();update.assert_not_called()
if __name__=='__main__':unittest.main()
