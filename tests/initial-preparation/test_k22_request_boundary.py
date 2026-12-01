"""Synthetic execution of the production admission SQL; no PostgreSQL connection."""
import pathlib, re, sqlite3, unittest
import http.client, http.server, threading
ROOT = pathlib.Path(__file__).resolve().parents[2]
SOURCE = (ROOT / "apps/slacklogger/src/api.rs").read_text()
SQL = re.search(r'async fn k22_viewer_allowed.*?"(SELECT EXISTS .*?)",', SOURCE, re.S).group(1)
SQL = SQL.replace("clock_timestamp()", "100")
# SQLite numbered parameters preserve PostgreSQL's exact parameter numbering.
SQL = re.sub(r"\$(\d+)", r"?\1", SQL)
RUNTIME = (ROOT / "apps/slacklogger/src/production_readiness.rs").read_text()
READINESS = re.search(r'sqlx::query_scalar\(\s*"(SELECT EXISTS .*?)",', RUNTIME, re.S).group(1)
# SQLite has no schema-qualified functions; the policy function is stubbed below.
READINESS = READINESS.replace("public.channel_kind_admitted(", "channel_kind_admitted(")
READINESS = re.sub(r"\$(\d+)", r"?\1", READINESS.replace("clock_timestamp()", "100"))
class Boundary(unittest.TestCase):
    def setUp(self):
        self.db = sqlite3.connect(":memory:", check_same_thread=False)
        self.db.create_function('current_database',0,lambda:'slacklogger_k22')
        self.db.create_function('current_user',0,lambda:'slacklogger_app')
        self.db.create_function('pg_has_role',3,lambda *args:False)
        # Private channels are disabled by default (migration 0022).
        self.db.create_function('channel_kind_admitted',2,lambda workspace,kind:kind=='public')
        self.db.executescript("""
        CREATE TABLE principals(id,status);
        CREATE TABLE sessions(principal_id,revoked_at,expires_at);
        CREATE TABLE pg_roles(rolname,rolsuper,rolbypassrls,rolcreaterole,rolcreatedb);
        INSERT INTO principals VALUES('p','enabled'),('other','disabled');
        CREATE TABLE slack_identity_links(principal_id,workspace_id,slack_user_id,verified_at);
        CREATE TABLE workspaces(id,slack_team_id,state);
        CREATE TABLE slack_users(workspace_id,slack_user_id,deleted,bot_id);
        CREATE TABLE channels(id,workspace_id,slack_channel_id,archived,collected,kind);
        CREATE TABLE collection_targets(workspace_id,channel_id,enabled,approved_scope);
        CREATE TABLE channel_grants(principal_id,channel_id,expires_at);
        CREATE TABLE memberships(workspace_id,channel_id,slack_user_id,state,fresh_until);
        INSERT INTO workspaces VALUES('w','T06QNS223C4','enabled');
        INSERT INTO slack_users VALUES('w','U0BQL2WANKF',0,NULL);
        INSERT INTO slack_identity_links VALUES('p','w','U0BQL2WANKF',1);
        INSERT INTO channels VALUES('c','w','C073XQXCZU6',0,1,'public');
        INSERT INTO collection_targets VALUES('w','c',1,'messages');
        INSERT INTO channel_grants VALUES('p','c',NULL);
        INSERT INTO memberships VALUES('w','c','U0BQL2WANKF','active',101);
        """)
    def allowed(self):
        return bool(self.db.execute(SQL, ('p','U0BQL2WANKF','T06QNS223C4','C073XQXCZU6','w','c')).fetchone()[0])
    def test_baseline(self): self.assertTrue(self.allowed())
    def test_identity_and_grant_reassignment_rejected(self):
        self.db.execute("UPDATE slack_identity_links SET principal_id='other'")
        self.db.execute("UPDATE channel_grants SET principal_id='other'")
        self.assertFalse(self.allowed())
    def test_expiry_boundary_rejected(self):
        self.db.execute('UPDATE memberships SET fresh_until=100')
        self.assertFalse(self.allowed())
    def test_inactive_membership_rejected(self):
        self.db.execute("UPDATE memberships SET state='left'")
        self.assertFalse(self.allowed())
    def test_recreated_channel_uuid_rejected(self):
        for table, field in [('channels','id'),('collection_targets','channel_id'),('channel_grants','channel_id'),('memberships','channel_id')]:
            self.db.execute(f"UPDATE {table} SET {field}='other'")
        self.assertFalse(self.allowed())
    def ready(self):
        # The strict (API) entry point binds collector=false as $7.
        return bool(self.db.execute(READINESS, ('p','w','c','T06QNS223C4','C073XQXCZU6','U0BQL2WANKF',False)).fetchone()[0])
    def test_readiness_baseline(self): self.assertTrue(self.ready())
    def test_grant_missing_rejected_every_request_and_startup(self):
        self.db.execute('DELETE FROM channel_grants')
        self.assertFalse(self.allowed());self.assertFalse(self.ready())
    def test_grant_reassigned_disabled_rejected(self):
        self.db.execute("UPDATE channel_grants SET principal_id='other'")
        self.assertFalse(self.allowed());self.assertFalse(self.ready())
    def test_grant_reassigned_enabled_rejected(self):
        self.db.execute("UPDATE channel_grants SET principal_id='other'")
        self.db.execute("UPDATE principals SET status='enabled' WHERE id='other'")
        self.assertFalse(self.allowed());self.assertFalse(self.ready())
    def test_grant_expired_exact_boundary_rejected(self):
        self.db.execute('UPDATE channel_grants SET expires_at=100')
        self.assertFalse(self.allowed());self.assertFalse(self.ready())
    def test_grant_finite_fresh_accepted(self):
        self.db.execute('UPDATE channel_grants SET expires_at=101')
        self.assertTrue(self.allowed());self.assertTrue(self.ready())
    def test_pinned_principal_disabled_rejected(self):
        self.db.execute("UPDATE principals SET status='disabled' WHERE id='p'")
        self.assertFalse(self.allowed());self.assertFalse(self.ready())
    def test_synthetic_http_all_three_routes_grant_boundary(self):
        # Deliberately synthetic HTTP adapter executing actual production SQL in SQLite.
        # This does not substitute for Rust/Axum/PostgreSQL deployed HTTP proof.
        outer=self
        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(200 if outer.allowed() else 401);self.end_headers()
            def log_message(self,*args):pass
        server=http.server.HTTPServer(('127.0.0.1',0),Handler)
        worker=threading.Thread(target=server.serve_forever,daemon=True);worker.start()
        try:
            for mutation,expected in [(None,200),('DELETE FROM channel_grants',401),("INSERT INTO channel_grants VALUES('other','c',NULL)",401),("UPDATE channel_grants SET principal_id='p',expires_at=100",401),("UPDATE channel_grants SET expires_at=101",200)]:
                if mutation:self.db.execute(mutation)
                for route in ['/me','/workspaces/w/status','/workspaces/w/channels/c/messages']:
                    conn=http.client.HTTPConnection('127.0.0.1',server.server_port,timeout=2)
                    conn.request('GET',route);self.assertEqual(conn.getresponse().status,expected);conn.close()
        finally:server.shutdown();server.server_close();worker.join(timeout=2)
    def test_nonbody_and_body_routes_share_boundary(self):
        router = SOURCE.split('fn build_router(',1)[1].split('async fn authenticate(',1)[0]
        for route in ['/me','/workspaces/{workspace_id}/channels/{channel_id}/messages','/workspaces/{workspace_id}/status']:
            self.assertIn(route, router)
        self.assertIn('(store.clone(), k22_scope)', router)
        self.assertIn('match k22_viewer_allowed(&store, scope).await', SOURCE)
if __name__ == '__main__': unittest.main()
