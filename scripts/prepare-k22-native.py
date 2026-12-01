#!/usr/bin/env python3
"""Private metadata preparation. Never edits originals or writes a DB."""
import argparse, hashlib, json, os, stat, subprocess, sys, uuid
from pathlib import Path
TEAM='T06QNS223C4';CHANNEL='C073XQXCZU6';LIMIT=16*1024*1024
class Rejected(Exception): pass
def require(value,code):
 if not value: raise Rejected(code)
def sha(data):return hashlib.sha256(data).hexdigest()
def canonical(value):return json.dumps(value,sort_keys=True,ensure_ascii=True,separators=(',',':')).encode()
def digest(value):return sha(canonical(value))
def file_sha(path):
 h=hashlib.sha256()
 with path.open('rb') as f:
  for block in iter(lambda:f.read(1024*1024),b''):h.update(block)
 return h.hexdigest()
def rows(path):
 with path.open() as f:
  for line in f:yield json.loads(line)
def private_out(path):
 require(not path.exists(),'output_exists');path.mkdir(mode=0o700,parents=False)
def write(path,value):
 data=json.dumps(value,ensure_ascii=True,indent=2).encode()+b'\n'
 fd=os.open(path,os.O_WRONLY|os.O_CREAT|os.O_EXCL,0o600)
 with os.fdopen(fd,'wb') as f:f.write(data);f.flush();os.fsync(f.fileno())
def read_original(path,expected):
 p=path.resolve(strict=True);before=p.stat()
 require(stat.S_ISREG(before.st_mode) and before.st_nlink>=1 and before.st_size<=LIMIT,'source_file_rejected')
 fd=os.open(p,os.O_RDONLY|os.O_NOFOLLOW|os.O_NONBLOCK)
 with os.fdopen(fd,'rb') as f: data=f.read(LIMIT+1);after=os.fstat(f.fileno())
 require(len(data)<=LIMIT and sha(data)==expected,'source_sha_mismatch')
 require((before.st_dev,before.st_ino,before.st_size,before.st_mtime_ns,before.st_ctime_ns,before.st_nlink)==(after.st_dev,after.st_ino,after.st_size,after.st_mtime_ns,after.st_ctime_ns,after.st_nlink),'source_changed')
 return p,data,(before.st_dev,before.st_ino,before.st_size,before.st_mtime_ns,before.st_ctime_ns,before.st_nlink)
def uid(domain,value): return str(uuid.UUID(hex=digest([domain,value])[:32]))
def check_observation(row,source,index,record):
 coordinate={'source_sha256':source,'direct_index_0based':index}
 require(row['source_kind']=='daily' and row['source_coordinate']==coordinate,'coordinate_mismatch')
 require(row['observation_id']==digest({'source_kind':'daily','source_coordinate':coordinate}),'observation_id_mismatch')
 require(row['content_sha256']==digest(record),'content_mismatch')
 return {'observation_id':row['observation_id'],'coordinate_sha256':digest(coordinate),'original_ordinal':index,'record_index':index}
def prepare(root,out,preflight):
 initial=root/'slacklogger-private-initial-batch-20261004';scope=root/'slacklogger-private-scope-mapping-20261004-v2';catalog=root/'slacklogger-private-catalog-20261004'
 files=[initial/'first-wave-file-manifest.jsonl',initial/'candidate-manifest.jsonl',initial/'batch.json',scope/'consumer-contract.json',scope/'scope-mapping-review-table.jsonl',scope/'source-file-scope-evidence.jsonl',catalog/'source-locators.jsonl']
 snapshots={str(p.relative_to(root)):file_sha(p) for p in files}
 for base in [initial,scope]:
  checks=json.loads((base/'checksums.json').read_text())
  for p in files:
   if p.parent==base and p.name in checks:require(snapshots[str(p.relative_to(root))]==checks[p.name],'metadata_pin_mismatch')
 contract=json.loads((scope/'consumer-contract.json').read_text())
 require(contract['state']=='review_only_not_authorized_configuration','contract_state_changed')
 review=[r for r in rows(scope/'scope-mapping-review-table.jsonl') if r['source_slack_team_id']==TEAM and r['source_slack_channel_id']==CHANNEL]
 require(len(review)==1 and review[0]['source_files']==96 and review[0]['rows']==1777,'scope_accounting_mismatch')
 selected={r['source_sha256']:r for r in rows(scope/'source-file-scope-evidence.jsonl') if r['historical_scope_status']=='unique_historical_scope_evidence' and r['historical_scope_pairs']==[{'slack_team_id':TEAM,'slack_channel_id':CHANNEL}]}
 first={r['source_sha256']:r for r in rows(initial/'first-wave-file-manifest.jsonl') if r['source_sha256'] in selected}
 require(len(selected)==96 and len(first)==96 and sum(r['source_rows'] for r in first.values())==1777,'selected_accounting_mismatch')
 locators={r['source_sha256']:r for r in rows(catalog/'source-locators.jsonl') if r['source_sha256'] in selected}
 require(set(locators)==set(selected),'selected_locator_mismatch')
 candidate={s:[] for s in selected}
 for row in rows(initial/'candidate-manifest.jsonl'):
  source=row['source_coordinate'].get('source_sha256')
  if source in selected:candidate[source].append(row)
 require(sum(map(len,candidate.values()))==1777,'candidate_accounting_mismatch')
 preflight_pin=file_sha(preflight)
 units=[];local=[];reports=[];snap=[];seen=set();revisions=set()
 for index,source in enumerate(sorted(selected),1):
  p,data,meta=read_original(Path(locators[source]['payload_path']),source)
  records=json.loads(data);require(isinstance(records,list) and len(records)==first[source]['source_rows'] and len(records)<=1000,'source_shape_mismatch')
  c=sorted(candidate[source],key=lambda r:r['source_coordinate']['direct_index_0based'])
  require(len(c)==len(records),'candidate_record_count_mismatch')
  observations=[]
  for ordinal,(row,record) in enumerate(zip(c,records)):
   obs=check_observation(row,source,ordinal,record);require(obs['observation_id'] not in seen,'duplicate_observation');seen.add(obs['observation_id']);observations.append(obs)
  result=subprocess.run([str(preflight)],input=data,stdout=subprocess.PIPE,stderr=subprocess.PIPE,timeout=30)
  require(result.returncode==0,'product_parser_preflight_rejected')
  value=json.loads(result.stdout);report=value['report']
  require(value['binding_state']=='synthetic_unapproved_dry_run' and not report['production_approved'] and not report['authorization_verified'] and not report['database_target_verified'] and report['database_writes']==0,'preflight_authority_violation')
  require(report['identity']['source_file_sha256']==source and report['records_seen']==len(records),'preflight_identity_mismatch')
  revisions.add(report['identity']['parser_revision']);reports.append({'source_sha256':source,'records_seen':report['records_seen'],'events_emitted':report['events_emitted'],'records_held':report['records_held'],'format_complete':report['format_complete'],'held_by_reason':report['held_by_reason'],'attachments_unresolved':report['attachments_unresolved']})
  units.append({'unit_id':uid('k22.original.unit.v1',source),'unit_index':index,'original_source_sha256':source,'observations':observations})
  local.append({'unit_index':index,'source_sha256':source,'path':str(p)})
  snap.append({'source_sha256':source,'path':str(p),'metadata':list(meta)})
 require(len(revisions)==1,'parser_revision_mismatch')
 require(file_sha(preflight)==preflight_pin,'preflight_binary_changed')
 for p in files:require(file_sha(p)==snapshots[str(p.relative_to(root))],'metadata_changed')
 for item in snap:
  _,_,meta=read_original(Path(item['path']),item['source_sha256']);require(list(meta)==item['metadata'],'source_final_changed')
 template={'revision':'ledger-native-manifest-v1','source_workspace_slug':'skk-from2024','source_team_id':TEAM,'source_channel_id':CHANNEL,'batch':{'batch_id':uid('k22.initial.batch.v1',snapshots[str((initial/'candidate-manifest.jsonl').relative_to(root))]),'manifest_sha256':snapshots[str((initial/'candidate-manifest.jsonl').relative_to(root))],'manifest_batch_id':str(json.loads((initial/'batch.json').read_text())['batch_id']),'database_target_sha256':None,'workspace_id':None,'channel_id':None,'parser_revision':next(iter(revisions)),'converter_revision':None,'mapping_revision':None,'mapping_evidence_sha256':None,'unit_count':96,'observation_count':1777},'units':units}
 held=sum(r['records_held'] for r in reports)
 summary={'state':'prepared_unapproved_binding','files':96,'observations':1777,'events_emitted':sum(r['events_emitted'] for r in reports),'records_held':held,'all_native_format_complete':all(r['format_complete'] for r in reports),'originals_unchanged':True,'metadata_unchanged':True,'conversion_required':not all(r['format_complete'] for r in reports),'production_approved':False,'database_writes':0,'internal_uuid_binding':None,'source_manifest_sha256':template['batch']['manifest_sha256'],'parser_revision':next(iter(revisions)),'preflight_binary_sha256':preflight_pin,'input_metadata_sha256':snapshots,'required_runtime_fields':['workspace_id','channel_id','principal_id','database_target_sha256','mapping_revision','mapping_evidence_sha256','owner_approval_evidence_sha256','prepared_checksums_sha256','observed_at','runtime_original_paths_by_source_sha256']}
 private_out(out)
 for name,value in [('manifest.template.json',template),('local-locators.private.json',{'revision':'ledger-native-locators-v1','entries':local}),('preflight-reports.json',reports),('source-snapshot.private.json',snap),('summary.json',summary)]:write(out/name,value)
 write(out/'binding.template.json',{'approval_state':'pending','source_team_id':TEAM,'source_channel_id':CHANNEL,'source_manifest_sha256':template['batch']['manifest_sha256'],'workspace_id':None,'channel_id':None,'principal_id':None,'database_target_sha256':None,'mapping_revision':None,'mapping_evidence_sha256':None,'owner_approval_evidence_sha256':None,'prepared_checksums_sha256':None,'observed_at':None,'runtime_original_paths_by_source_sha256':{source:None for source in sorted(selected)}})
 write(out/'checksums.json',{p.name:file_sha(p) for p in out.iterdir() if p.is_file()})
 return {k:summary[k] for k in ['state','files','observations','events_emitted','records_held','all_native_format_complete','originals_unchanged','conversion_required','database_writes']}
def hex_sha(value):return isinstance(value,str) and len(value)==64 and all(c in '0123456789abcdef' for c in value)
def read_private(path):
 path=Path(path)
 require(path.is_absolute() and path.resolve(strict=True)==path,'private_path_alias')
 parent=path.parent.stat();require(parent.st_uid==os.geteuid() and stat.S_IMODE(parent.st_mode)==0o700,'private_parent_permissions')
 fd=os.open(path,os.O_RDONLY|os.O_NOFOLLOW|os.O_NONBLOCK)
 with os.fdopen(fd,'rb') as f:
  before=os.fstat(f.fileno());require(stat.S_ISREG(before.st_mode) and before.st_nlink==1 and before.st_uid==os.geteuid() and stat.S_IMODE(before.st_mode)==0o600 and before.st_size<=2*1024*1024,'private_file_rejected')
  data=f.read(2*1024*1024+1);after=os.fstat(f.fileno())
 require(len(data)<=2*1024*1024 and (before.st_size,before.st_mtime_ns,before.st_ctime_ns,before.st_nlink)==(after.st_size,after.st_mtime_ns,after.st_ctime_ns,after.st_nlink),'private_file_changed')
 return data

def actual_uuid(value):
 try:id=uuid.UUID(value)
 except Exception:raise Rejected('binding_uuid_invalid')
 require(id.int>1000 and str(id) not in ['11111111-1111-4111-8111-111111111111','22222222-2222-4222-8222-222222222222'],'binding_uuid_fixture_or_nil')
 return str(id)
def validate_manifest_units(manifest):
 require(manifest['revision']=='ledger-native-manifest-v1' and manifest['source_workspace_slug']=='skk-from2024' and manifest['source_team_id']==TEAM and manifest['source_channel_id']==CHANNEL,'template_scope_invalid')
 batch=manifest['batch'];require(batch['unit_count']==96 and batch['observation_count']==1777 and batch['converter_revision'] is None,'template_count_invalid')
 ids=set();coordinates=set();sources=set();count=0
 require(len(manifest['units'])==96,'template_units_invalid')
 for index,unit in enumerate(manifest['units'],1):
  source=unit['original_source_sha256'];require(hex_sha(source) and unit['unit_index']==index and unit['unit_id']==uid('k22.original.unit.v1',source) and unit['unit_id'] not in ids and 1<=len(unit['observations'])<=1000,'template_unit_invalid');ids.add(unit['unit_id']);sources.add(source)
  for ordinal,obs in enumerate(unit['observations']):
   require(obs['original_ordinal']==ordinal and obs['record_index']==ordinal,'template_ordinal_invalid')
   coordinate={'source_sha256':source,'direct_index_0based':ordinal}
   require(obs['coordinate_sha256']==digest(coordinate) and obs['observation_id']==digest({'source_kind':'daily','source_coordinate':coordinate}) and obs['observation_id'] not in coordinates,'template_coordinate_invalid');coordinates.add(obs['observation_id']);count+=1
 require(count==1777 and len(sources)==96,'template_coverage_invalid')
 return sources
def materialize(prepared,binding_path,binding_sha,out):
 binding_bytes=read_private(binding_path)
 require(hex_sha(binding_sha) and sha(binding_bytes)==binding_sha,'binding_pin_mismatch')
 binding=json.loads(binding_bytes)
 checks_bytes=read_private(prepared/'checksums.json')
 require(hex_sha(binding.get('prepared_checksums_sha256')) and sha(checks_bytes)==binding['prepared_checksums_sha256'],'prepared_external_pin_mismatch')
 checks=json.loads(checks_bytes)
 expected={'manifest.template.json','local-locators.private.json','preflight-reports.json','source-snapshot.private.json','summary.json','binding.template.json'}
 require(set(checks)==expected and all(hex_sha(v) for v in checks.values()),'prepared_checksum_set_invalid')
 snapshots={name:read_private(prepared/name) for name in expected}
 for name,data in snapshots.items():require(sha(data)==checks[name],'prepared_artifact_changed')
 summary=json.loads(snapshots['summary.json']);require(summary['all_native_format_complete'] and summary['records_held']==0 and summary['database_writes']==0 and not summary['production_approved'],'prepared_not_native')
 manifest=json.loads(snapshots['manifest.template.json']);sources=validate_manifest_units(manifest)
 require(manifest['batch']['parser_revision']==summary['parser_revision'] and manifest['batch']['manifest_sha256']==summary['source_manifest_sha256'] and hex_sha(summary['source_manifest_sha256']),'prepared_summary_pin_mismatch')
 required={'approval_state','source_team_id','source_channel_id','source_manifest_sha256','workspace_id','channel_id','principal_id','database_target_sha256','mapping_revision','mapping_evidence_sha256','owner_approval_evidence_sha256','prepared_checksums_sha256','observed_at','runtime_original_paths_by_source_sha256'}
 require(set(binding)==required,'binding_fields_invalid')
 require(binding['approval_state']=='approved_by_owner_and_db_operator' and binding['source_team_id']==TEAM and binding['source_channel_id']==CHANNEL and binding['source_manifest_sha256']==manifest['batch']['manifest_sha256'],'binding_authority_or_scope_invalid')
 for field in ['database_target_sha256','mapping_evidence_sha256','owner_approval_evidence_sha256']:require(hex_sha(binding[field]),'binding_evidence_missing')
 for field in ['workspace_id','channel_id','principal_id']:binding[field]=actual_uuid(binding[field])
 require(binding['workspace_id']!=binding['channel_id'] and binding['principal_id'] not in [binding['workspace_id'],binding['channel_id']],'binding_uuid_collision')
 revision=binding['mapping_revision'];require(isinstance(revision,str) and 1<=len(revision)<=128 and revision.isascii() and all(c.isalnum() or c in '._-' for c in revision),'binding_revision_invalid')
 from datetime import datetime
 try: observed=datetime.fromisoformat(binding['observed_at'].replace('Z','+00:00'))
 except Exception:raise Rejected('binding_observed_at_invalid')
 require(observed.utcoffset() is not None and observed.utcoffset().total_seconds()==0,'binding_observed_at_not_utc')
 paths=binding['runtime_original_paths_by_source_sha256'];require(isinstance(paths,dict) and set(paths)==sources,'runtime_path_coverage_invalid')
 for path in paths.values():require(isinstance(path,str) and Path(path).is_absolute() and '..' not in Path(path).parts and '\x00' not in path,'runtime_path_invalid')
 for field in ['workspace_id','channel_id','database_target_sha256','mapping_revision','mapping_evidence_sha256']:manifest['batch'][field]=binding[field]
 # Batch metadata ID binds the supplied DB/mapping revision; observations and
 # original unit IDs remain unchanged across materialization/reprocessing.
 manifest['batch']['batch_id']=uid('k22.bound.initial.batch.v1',{k:manifest['batch'][k] for k in ['manifest_sha256','workspace_id','channel_id','database_target_sha256','parser_revision','mapping_revision','mapping_evidence_sha256']})
 private_out(out);write(out/'manifest.json',manifest)
 pin={'source_manifest_sha256':manifest['batch']['manifest_sha256'],'source_team_id':TEAM,'workspace_id':binding['workspace_id'],'channel_id':binding['channel_id'],'database_target_sha256':binding['database_target_sha256'],'mapping_revision':binding['mapping_revision'],'mapping_evidence_sha256':binding['mapping_evidence_sha256'],'approved_source_sha256':sorted(sources)}
 write(out/'pin.json',pin);write(out/'locators.json',{'revision':'ledger-native-locators-v1','entries':[{'unit_index':u['unit_index'],'source_sha256':u['original_source_sha256'],'path':paths[u['original_source_sha256']]} for u in manifest['units']]})
 write(out/'runtime-metadata.json',{'production_approved_by_this_tool':False,'database_verified_by_this_tool':False,'binding_file_sha256':binding_sha,'prepared_checksums_sha256':binding['prepared_checksums_sha256'],'owner_approval_evidence_sha256':binding['owner_approval_evidence_sha256'],'batch_id':manifest['batch']['batch_id'],'observed_at':binding['observed_at'],'SLACKLOGGER_K22_PRINCIPAL_ID':binding['principal_id'],'SLACKLOGGER_K22_WORKSPACE_ID':binding['workspace_id'],'SLACKLOGGER_K22_CHANNEL_ID':binding['channel_id'],'SLACKLOGGER_K22_DATABASE_TARGET_SHA256':binding['database_target_sha256'],'runtime_original_path_verification':'required_by_CLI_at_execution','units':[{'unit_index':u['unit_index'],'attempt_id':uid('k22.initial.attempt.v1',{'batch_id':manifest['batch']['batch_id'],'unit_id':u['unit_id']})} for u in manifest['units']]})
 write(out/'checksums.json',{p.name:file_sha(p) for p in out.iterdir() if p.is_file()})
 return {'state':'materialized_operator_binding_runtime_admission_pending','files':96,'observations':1777,'database_writes':0}

def main():
 parser=argparse.ArgumentParser();parser.add_argument('--catalog-root',type=Path);parser.add_argument('--out',type=Path,required=True);parser.add_argument('--preflight-binary',type=Path);parser.add_argument('--prepared-dir',type=Path);parser.add_argument('--binding',type=Path);parser.add_argument('--binding-sha256');a=parser.parse_args()
 try:
  if a.prepared_dir:
   require(a.binding is not None and a.binding_sha256 is not None,'binding_arguments_required');result=materialize(a.prepared_dir,a.binding,a.binding_sha256,a.out)
  else:
   require(a.catalog_root is not None and a.preflight_binary is not None,'preparation_arguments_required');result=prepare(a.catalog_root,a.out,a.preflight_binary)
  print(json.dumps(result))
 except Exception as error:
  print('k22 preparation rejected: '+(str(error) if isinstance(error,Rejected) else 'private_input_or_process_error'),file=sys.stderr);return 1
 return 0
if __name__=='__main__':sys.exit(main())
