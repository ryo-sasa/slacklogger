"""Synthetic only. No actual export, credentials, DB or network access."""
import importlib.util,json,tempfile,unittest
from pathlib import Path
MODULE=Path(__file__).resolve().parents[2]/'scripts/prepare-k22-native.py'
spec=importlib.util.spec_from_file_location('prepare_k22',MODULE);m=importlib.util.module_from_spec(spec);spec.loader.exec_module(m)
class PreparationTests(unittest.TestCase):
 def fixture(self):
  root=Path(tempfile.mkdtemp(prefix='slacklogger-k22-binding-synthetic-')).resolve();root.chmod(0o700)
  prepared=root/'prepared';m.private_out(prepared)
  sources=sorted(m.digest(['synthetic-original',i]) for i in range(96));units=[]
  for i,source in enumerate(sources,1):
   observations=[]
   for j in range(67 if i==96 else 18):
    coord={'source_sha256':source,'direct_index_0based':j}
    observations.append({'observation_id':m.digest({'source_kind':'daily','source_coordinate':coord}),'coordinate_sha256':m.digest(coord),'original_ordinal':j,'record_index':j})
   units.append({'unit_id':m.uid('k22.original.unit.v1',source),'unit_index':i,'original_source_sha256':source,'observations':observations})
  manifest={'revision':'ledger-native-manifest-v1','source_workspace_slug':'skk-from2024','source_team_id':m.TEAM,'source_channel_id':m.CHANNEL,'batch':{'batch_id':m.uid('synthetic-batch','test'),'manifest_sha256':'a'*64,'manifest_batch_id':'synthetic-test','database_target_sha256':None,'workspace_id':None,'channel_id':None,'parser_revision':'synthetic-parser-v1','converter_revision':None,'mapping_revision':None,'mapping_evidence_sha256':None,'unit_count':96,'observation_count':1777},'units':units}
  summary={'all_native_format_complete':True,'records_held':0,'database_writes':0,'production_approved':False,'parser_revision':'synthetic-parser-v1','source_manifest_sha256':'a'*64}
  for name,value in [('manifest.template.json',manifest),('summary.json',summary),('local-locators.private.json',{}),('preflight-reports.json',[]),('source-snapshot.private.json',[]),('binding.template.json',{})]:m.write(prepared/name,value)
  m.write(prepared/'checksums.json',{p.name:m.file_sha(p) for p in prepared.iterdir()})
  binding={'approval_state':'approved_by_owner_and_db_operator','source_team_id':m.TEAM,'source_channel_id':m.CHANNEL,'source_manifest_sha256':'a'*64,'workspace_id':'00000000-0000-0000-0000-000000010001','channel_id':'00000000-0000-0000-0000-000000010002','principal_id':'00000000-0000-0000-0000-000000010003','database_target_sha256':'b'*64,'mapping_revision':'synthetic-mapping-v1','mapping_evidence_sha256':'c'*64,'owner_approval_evidence_sha256':'d'*64,'prepared_checksums_sha256':m.file_sha(prepared/'checksums.json'),'observed_at':'2026-10-05T00:00:00Z','runtime_original_paths_by_source_sha256':{s:'/synthetic/'+s+'.json' for s in sources}}
  p=root/'binding.json';m.write(p,binding)
  return root,prepared,p,manifest,binding
 def overwrite(self,p,value):p.write_text(json.dumps(value));p.chmod(0o600)
 def refresh(self,prepared):self.overwrite(prepared/'checksums.json',{p.name:m.file_sha(p) for p in prepared.iterdir() if p.name!='checksums.json'})
 def test_content_coordinate_and_observation_identity_tampering(self):
  source='a'*64;record={'type':'message','text':'synthetic'};coord={'source_sha256':source,'direct_index_0based':0}
  row={'source_kind':'daily','source_coordinate':coord,'observation_id':m.digest({'source_kind':'daily','source_coordinate':coord}),'content_sha256':m.digest(record)}
  self.assertEqual(m.check_observation(row,source,0,record)['record_index'],0)
  for key in ['observation_id','content_sha256']:
   bad=dict(row);bad[key]='b'*64
   with self.assertRaises(m.Rejected):m.check_observation(bad,source,0,record)
  with self.assertRaises(m.Rejected):m.check_observation(row,source,1,record)
 def test_materialization_preserves_lineage_and_is_idempotent(self):
  root,prepared,p,manifest,binding=self.fixture()
  for name in ['first','second']:m.materialize(prepared,p,m.file_sha(p),root/name)
  for name in ['manifest.json','pin.json','locators.json','runtime-metadata.json']:self.assertEqual((root/'first'/name).read_bytes(),(root/'second'/name).read_bytes())
  result=json.loads((root/'first'/'manifest.json').read_text());self.assertEqual(result['units'],manifest['units'])
  runtime=json.loads((root/'first'/'runtime-metadata.json').read_text());self.assertFalse(runtime['production_approved_by_this_tool']);self.assertFalse(runtime['database_verified_by_this_tool'])
 def test_missing_checksum_and_tampered_unit_identity_fail(self):
  root,prepared,p,manifest,binding=self.fixture();checks=json.loads((prepared/'checksums.json').read_text());del checks['manifest.template.json'];self.overwrite(prepared/'checksums.json',checks)
  with self.assertRaises(m.Rejected):m.materialize(prepared,p,m.file_sha(p),root/'missing')
  manifest['units'][0]['unit_id']=m.uid('altered','synthetic');self.overwrite(prepared/'manifest.template.json',manifest);self.refresh(prepared)
  binding['prepared_checksums_sha256']=m.file_sha(prepared/'checksums.json');self.overwrite(p,binding)
  with self.assertRaises(m.Rejected):m.materialize(prepared,p,m.file_sha(p),root/'tampered')
 def test_pending_binding_fixture_ids_wrong_pin_and_paths_fail(self):
  root,prepared,p,manifest,binding=self.fixture()
  for key,value in [('approval_state','pending'),('workspace_id',None),('channel_id','00000000-0000-0000-0000-000000000002'),('source_team_id','T_OTHER'),('mapping_evidence_sha256',None),('prepared_checksums_sha256','e'*64),('runtime_original_paths_by_source_sha256',{})]:
   bad=dict(binding);bad[key]=value;self.overwrite(p,bad)
   with self.assertRaises((m.Rejected,TypeError)):m.materialize(prepared,p,m.file_sha(p),root/('rejected-'+key))
  self.overwrite(p,binding)
  with self.assertRaises(m.Rejected):m.materialize(prepared,p,'f'*64,root/'wrong-pin')
if __name__=='__main__':unittest.main()
