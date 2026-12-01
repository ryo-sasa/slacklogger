"""Source/synthetic-output contracts only; never execute the fixture driver.

Parent may run: python3 -m unittest discover -s tests/public-wsl -p 'test_*.py'
No PG, Bao, namespaces, sockets, network, credentials, Cargo or service access.
"""
import ast
import contextlib
import copy
import hashlib
import io
import json
import os
import pathlib
import sys
import re
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "verify-public-wsl.sh"
SOURCE = SCRIPT.read_text(encoding="utf-8")


def aggregate_filter():
    section = SOURCE.split("# BEGIN SAFE_LIBTEST_FILTER:", 1)[1].split(
        "# END SAFE_LIBTEST_FILTER", 1
    )[0]
    return section.split("| awk '", 1)[1].split("\n    '; then", 1)[0]


def pure_driver_function(name):
    """Load only the driver's pure validation function, not its IO/bootstrap."""
    for block in re.findall(r"<<'PY'[^\n]*\n(.*?)\nPY\n", SOURCE, re.DOTALL):
        for node in ast.parse(block).body:
            if isinstance(node, ast.FunctionDef) and node.name == name:
                namespace = {}
                exec(compile(ast.Module(body=[node], type_ignores=[]), str(SCRIPT), "exec"), namespace)
                return namespace[name]
    raise AssertionError("pure fixture function missing")


class FixtureSourceContracts(unittest.TestCase):
    def test_bash_and_embedded_python_parse_without_running_driver(self):
        parsed = subprocess.run(
            ["bash", "-n", str(SCRIPT)], capture_output=True, check=False
        )
        self.assertEqual(parsed.returncode, 0)
        blocks = re.findall(r"<<'PY'[^\n]*\n(.*?)\nPY\n", SOURCE, re.DOTALL)
        self.assertEqual(len(blocks), 3)
        for block in blocks:
            ast.parse(block)

    def test_capacity_requires_producer_policy_value_without_old_floor(self):
        self.assertIn(
            "policy_sha256=${SLACKLOGGER_FIXTURE_POLICY_SHA256-}", SOURCE
        )
        self.assertIn('envelope["policies"]["fixture"]', SOURCE)
        self.assertIn('hashlib.sha256(policy_raw).hexdigest() != policy_sha', SOURCE)
        self.assertIn('minimum_free_kib=$(((runtime_floor_mib + headroom_mib) * 1024))', SOURCE)
        self.assertIn('$policy_admitted || return 1', SOURCE)
        self.assertIn('"$provided_minimum_free_kib" == "$(((runtime_floor_mib + headroom_mib) * 1024))"', SOURCE)
        self.assertIn('"$free" -ge "$minimum_free_kib"', SOURCE)
        self.assertNotRegex(SOURCE, r"\b(?:10485760|11010048)\b")
        self.assertRegex(SOURCE, r"fixture_capacity=refused.*\n.*exit 78")

    def test_host_proof_and_pins_precede_namespace_mutation_and_db(self):
        admission = SOURCE.index('python3 -I - "$root" "$run" "$snapshot" "$runtime_floor_mib"')
        self.assertLess(admission, SOURCE.index("mount --make-rprivate /"))
        self.assertLess(admission, SOURCE.index('"$pg/initdb"'))
        self.assertIn('def proc_stat(path):', SOURCE)
        self.assertIn('proof["snapshot"]', SOURCE)
        self.assertIn("os.O_NOFOLLOW", SOURCE)
        self.assertIn('mode, maximum=None', SOURCE)
        self.assertIn('checksum.hexdigest() != digest', SOURCE)
        self.assertIn('sha256sum --check --status source.manifest', SOURCE)

    def test_eleven_exact_db_tests_run_in_required_order(self):
        calls = re.findall(r"^run_suite (\w+) ([\w:]+)(?: (rollout))?$", SOURCE, re.MULTILINE)
        self.assertEqual(
            calls,
            [
                ("browser_postgres", "signed_oidc_postgres_browser_isolation_and_revocation", ""),
                ("membership_postgres", "complete_membership_publication_api_isolation_and_fencing", ""),
                ("trial_postgres", "trial_provisioning_atomicity_revocation_and_runtime_privileges", ""),
                ("directory_postgres", "directory_registration_freshness_revocation_and_role_boundaries", ""),
                ("directory_postgres", "migration_rollout_from_15_to_19_with_owner_sql_boundaries", "rollout"),
                ("public_native_ledger", "public_native_two_channels_partial_resume_atomic_failure_and_metadata_race", ""),
                ("public_collector_postgres", "public_targets_keep_separate_checkpoints_and_reject_retired_or_stale_writers", ""),
                ("avatar_candidates_postgres", "workspace_candidate_rules_follow_the_version_three_policy", ""),
                ("postgres_store", "postgres_user_names_come_only_from_authorized_references_with_priority", ""),
                ("timeline_window_postgres", "isolated_timeline_window_boundary_contract", ""),
                ("archive_adapters","slack_budget::tests::postgres_shared_budget_concurrency_restart_deadlines_and_minimum_grants", ""),
            ],
        )
        self.assertIn('--ignored --exact "$test_name" --test-threads=1', SOURCE)
        self.assertIn('statuses=( "${PIPESTATUS[@]}" )', SOURCE)
        self.assertLess(SOURCE.index("run_suite directory_postgres"), SOURCE.index("phase=isolated_public_listener"))
        self.assertLess(SOURCE.index("run_suite directory_postgres migration_rollout"), SOURCE.index("phase=owner_sql_rollout"))
        self.assertLess(SOURCE.index("phase=owner_sql_rollout"), SOURCE.index("phase=isolated_public_listener"))
        self.assertLess(SOURCE.index("run_suite public_native_ledger"), SOURCE.index("phase=budget_minimum_grants"))

    def test_rollout_suite_reports_fixed_diagnostic_not_a_second_suite_exit(self):
        self.assertIn('local suite=$1 test_name=$2 report=${3-suite}', SOURCE)
        self.assertIn('if [[ $report == rollout ]]; then', SOURCE)
        self.assertIn("printf 'rollout_diag step=rust_suite ok=true\\n'", SOURCE)
        self.assertIn("printf 'rollout_diag step=rust_suite ok=false\\n'", SOURCE)
        self.assertEqual(SOURCE.count("fixture_suite_exit suite=%s"), 1)
        self.assertIn("rollout.json", SOURCE)
        self.assertIn('export SLACKLOGGER_ROLLOUT_SYNTHETIC=1 SLACKLOGGER_ROLLOUT_FIXTURE="$root/rollout.json"', SOURCE)
        self.assertIn("CREATE ROLE slacklogger_rollout_owner LOGIN SUPERUSER;", SOURCE)
        self.assertIn("CREATE DATABASE slacklogger_rollout_r1 OWNER slacklogger_rollout_owner TEMPLATE template0;", SOURCE)
        self.assertIn("slacklogger_trial_r1 slacklogger_directory_r1 slacklogger_rollout_r1; do", SOURCE)

    OWNER_STEPS = (
        "owner_existing_row_read", "owner_missing_generate", "owner_missing_dry_aborts",
        "owner_missing_apply_aborts", "owner_existing_generate", "owner_existing_dry_rollback",
        "owner_existing_apply_adds_139", "owner_existing_row_same", "owner_existing_reapply_idempotent",
        "owner_existmis_generate", "owner_existmis_dry_aborts", "owner_existmis_apply_aborts",
        "owner_idmis_generate", "owner_idmis_dry_aborts", "owner_idmis_apply_aborts",
    )

    def test_owner_sql_rollout_is_synthetic_ordered_and_checks_every_contract(self):
        block = SOURCE.split("phase=owner_sql_rollout", 1)[1].split("phase=isolated_public_listener", 1)[0]
        self.assertLess(SOURCE.index("run_suite directory_postgres migration_rollout"), SOURCE.index("phase=owner_sql_rollout"))
        self.assertIn('-h "$root/socket" -p "$pg_port" -U "$rollout_owner" -d "$rollout_db"', block)
        self.assertIn('-f "$file"', block)
        self.assertIn("-v ON_ERROR_STOP=1", block)
        # Existing row is read back from the rollout DB, validated, and only then used.
        self.assertIn("WHERE t.enabled AND t.approved_scope = 'messages' AND c.collected", block)
        self.assertIn(r"^([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\|(C[A-Z0-9]{8,31})$", block)
        self.assertIn('--existing-uuid "$ex_uuid" --existing-slack "$ex_slack"', block)
        for variant in ("missing-existing", "existing", "existing-mismatch", "id-mismatch"):
            self.assertIn(f"owner_sql_generate {variant}", block)
        # (a) dry rolls back: counts and existing digest unchanged. (b) apply adds 139 new rows.
        self.assertIn('owner_sql_run "$owner_sql_root/existing-out" dry.sql', block)
        self.assertIn('owner_sql_run "$owner_sql_root/existing-out" apply.sql', block)
        self.assertIn('counts_delta_ok "$c0" "$c1" 139', block)
        # (c) existing row digest unchanged, (d) repeat apply adds nothing.
        self.assertIn('[[ "$(existing_digest)" == "$d0" ]]', block)
        self.assertIn('counts_delta_ok "$c1" "$c2" 0', block)
        # (e)(f) aborts must be a RAISE (P0001) and leave the counts unchanged.
        self.assertIn("if [[ $st != 0 && $owner_sql_state == P0001 ]] &&", block)
        self.assertNotIn("$log", block)
        self.assertNotIn("-v workspace_csv", block)
        self.assertNotIn("-v existing_csv", block)
        self.assertNotIn("-v channels_csv", block)
        self.assertNotIn("-v targets_csv", block)
        # Every psql run names a fixed step, so a failure reports its own rollout_diag_sql line.
        runs = re.findall(r'owner_sql_run "[^"]+" (?:dry|apply)\.sql (\w+)', block)
        self.assertEqual(len(runs), 3)
        for step in runs:
            self.assertIn(step, self.OWNER_STEPS)
        self.assertNotRegex(block, r'owner_sql_run [^\n]*>/dev/null')
        self.assertIn('expect_abort owner_missing_dry_aborts', block)
        self.assertIn('expect_abort owner_missing_apply_aborts', block)
        self.assertIn('expect_abort owner_existmis_dry_aborts', block)
        self.assertIn('expect_abort owner_idmis_apply_aborts', block)
        for step in self.OWNER_STEPS:
            self.assertRegex(block, rf"(?:rollout_step|expect_abort) {step}\b", step)
        self.assertNotIn("owner_generate_normal", block)
        self.assertIn("rollout_failed=true", block)
        # Only fixed step names are printed; counts, output and SQL text never reach stdout.
        self.assertNotRegex(block, re.compile(r"^\s*(?:echo|printf)\s+[^\n]*\$(?:c0|c1|c2|log|rollout_count_sql|ex_uuid|ex_slack)", re.MULTILINE))
        self.assertNotRegex(block, r"\b(?:DROP|TRUNCATE|DELETE FROM|GRANT |REVOKE )\b")
        self.assertNotRegex(block, r"https?://|postgresql://")

    def test_rollout_awk_passes_only_the_fixed_diagnostic_form(self):
        self.assertIn(r"/^rollout_diag step=[a-z0-9_]{1,40} ok=(true|false)$/ { print; next }", SOURCE)
        self.assertIn(
            r"/^rollout_diag_sql step=[a-z0-9_]{1,40} sqlstate=([A-Z0-9]{5}|none) "
            r"rc=(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9][0-9]|[0-9])$/ { print; next }",
            SOURCE,
        )

    def test_psql_sqlstate_awk_matches_prefixed_error_lines_only(self):
        # The -f form ("psql:body.sql:199: ERROR:  P0001") and the stdin form share the
        # "<prefix>: ERROR:  <SQLSTATE>" shape; the -c form has no prefix. Other lines must not match.
        pattern = re.compile(r"(^|: )(ERROR|FATAL):[ \t]+[A-Z0-9]{5}$")
        for line in ("psql:body.sql:199: ERROR:  P0001", "psql:<stdin>:12: ERROR:  42P01",
                     "ERROR:  P0001", "psql:x.sql:1: FATAL:  08006"):
            with self.subTest(line=line):
                self.assertIsNotNone(pattern.search(line))
        for line in ("NOTICE:  text ERROR:  ABCDE", "channel ERROR:  ABCDE", "psql:x.sql:1: ERROR:  abcde",
                     "psql:x.sql:1: ERROR:  P0001 extra", "psql:x.sql:1: ERROR:  P000"):
            with self.subTest(line=line):
                self.assertIsNone(pattern.search(line))
        # Three awk programs use the anchored form: the fixture helper, owner_sql_run's state, and its print.
        self.assertEqual(SOURCE.count("/(^|: )(ERROR|FATAL):[[:space:]]+[A-Z0-9]{5}$/"), 3)
        self.assertNotIn("/^(ERROR|FATAL):", SOURCE)

    def test_collector_uses_same_public_database_without_driver_grants_or_reset(self):
        ledger = SOURCE.index("run_suite public_native_ledger")
        collector = SOURCE.index("run_suite public_collector_postgres")
        budget = SOURCE.index("phase=budget_minimum_grants")
        section = SOURCE[ledger:budget]
        self.assertLess(ledger, collector)
        self.assertLess(collector, budget)
        self.assertIn("export SLACKLOGGER_D0_ISOLATED_PUBLIC_COLLECTOR_TEST=1", section)
        self.assertIn("unset SLACKLOGGER_D0_ISOLATED_PUBLIC_COLLECTOR_TEST", section)
        self.assertNotRegex(section, r"CREATE (?:DATABASE|ROLE)|GRANT |REVOKE |DELETE |TRUNCATE|DROP |export TEST_(?:APP_)?DATABASE_URL")
        self.assertIn('"public_native_ledger", "public_collector_postgres", "avatar_candidates_postgres",\n               "postgres_store", "timeline_window_postgres", "archive_adapters"', SOURCE)

    def test_avatar_and_user_name_suites_use_their_own_gates_after_collector_and_before_budget(self):
        collector_unset = SOURCE.index("unset SLACKLOGGER_D0_ISOLATED_PUBLIC_COLLECTOR_TEST")
        avatar = SOURCE.index("run_suite avatar_candidates_postgres")
        user_names = SOURCE.index("run_suite postgres_store")
        budget = SOURCE.index("phase=budget_minimum_grants")
        self.assertLess(collector_unset, avatar)
        self.assertLess(avatar, user_names)
        self.assertLess(user_names, budget)
        section = SOURCE[collector_unset:budget]
        for gate in ("SLACKLOGGER_D0_ISOLATED_AVATAR_CANDIDATES_TEST", "SLACKLOGGER_D0_ISOLATED_USER_NAMES_TEST",
                     "SLACKLOGGER_D0_ISOLATED_TIMELINE_WINDOW_TEST"):
            self.assertIn("export %s=1" % gate, section)
            self.assertIn("unset %s" % gate, section)
            self.assertLess(section.index("export %s=1" % gate), section.index("unset %s" % gate))
        self.assertIn("run_suite avatar_candidates_postgres workspace_candidate_rules_follow_the_version_three_policy\n", section)
        self.assertIn("run_suite postgres_store postgres_user_names_come_only_from_authorized_references_with_priority\n", section)
        self.assertIn("run_suite timeline_window_postgres isolated_timeline_window_boundary_contract\n", section)
        # The new suites must neither reset the shared DB nor change the admitted connection URLs.
        self.assertNotRegex(section, r"CREATE (?:DATABASE|ROLE)|GRANT |REVOKE |DELETE |TRUNCATE|DROP |export TEST_(?:APP_)?DATABASE_URL|slack_method_budget")
        self.assertEqual(section.count("if $suite_failed; then exit 1; fi"), 3)

    def test_timeline_window_suite_has_its_own_gate_and_matches_the_rust_test(self):
        timeline = SOURCE.index("run_suite timeline_window_postgres")
        self.assertLess(SOURCE.index("run_suite postgres_store"), timeline)
        self.assertLess(timeline, SOURCE.index("phase=budget_minimum_grants"))
        self.assertLess(SOURCE.index("export SLACKLOGGER_D0_ISOLATED_TIMELINE_WINDOW_TEST=1"), timeline)
        self.assertLess(timeline, SOURCE.index("unset SLACKLOGGER_D0_ISOLATED_TIMELINE_WINDOW_TEST"))
        rust = (ROOT / "apps" / "slacklogger" / "tests" / "timeline_window_postgres.rs").read_text(encoding="utf-8")
        self.assertIn('const ISOLATED_GATE: &str = "SLACKLOGGER_D0_ISOLATED_TIMELINE_WINDOW_TEST";', rust)
        self.assertIn('#[path = "support/d0_isolation.rs"]', rust)
        self.assertIn("#[ignore", rust)
        self.assertIn("async fn isolated_timeline_window_boundary_contract()", rust)
        # The timeline suite seeds its own rows and must leave the budget table empty for the budget step.
        self.assertNotIn("slack_method_budget", rust)

    def test_every_target_list_names_the_same_eleven_suites_in_run_order(self):
        expected = ["browser_postgres", "membership_postgres", "trial_postgres", "directory_postgres",
                    "public_native_ledger", "public_collector_postgres", "avatar_candidates_postgres",
                    "postgres_store", "timeline_window_postgres", "archive_adapters"]
        required = re.search(r"^required_targets='([^']+)'", SOURCE, re.MULTILINE).group(1).split()
        cleanup = re.search(r'test_targets="([^"]+)"\.split\(\)', SOURCE).group(1).split()
        policy = re.search(r"    targets = \[(.*?)\]", SOURCE, re.DOTALL).group(1)
        policy = re.findall(r'"([a-z_]+)"', policy)
        required_set = re.search(r"required = \{(.*?)\}", SOURCE, re.DOTALL).group(1)
        required_set = set(re.findall(r'"([a-z_]+)"', required_set))
        self.assertEqual(required, expected)
        self.assertEqual(cleanup, expected)
        self.assertEqual(policy, expected)
        self.assertTrue(set(expected).issubset(required_set))

    def test_one_owned_cluster_and_restricted_loopback_hba(self):
        self.assertEqual(SOURCE.count('"$pg/initdb"'), 1)
        self.assertIn("listen_addresses = ''\nport = 65432", SOURCE)
        self.assertIn("listen_addresses = '127.0.0.1'\nport = 55435", SOURCE)
        hba = SOURCE.split("<<'HBA'\n", 1)[1].split("\nHBA\n", 1)[0]
        self.assertEqual(
            hba.splitlines()[1:4],
            [f"host slacklogger_tde_test {role} 127.0.0.1/32 trust" for role in
             ("slacklogger_owner", "slacklogger_app", "slacklogger_budget_test")],
        )
        self.assertTrue(hba.endswith("host all all 0.0.0.0/0 reject\nhost all all ::/0 reject"))
        self.assertIn('pg-hba-unix.conf', SOURCE)
        self.assertNotIn("DROP DATABASE", SOURCE)
        self.assertNotIn("TRUNCATE", SOURCE)

    def test_budget_grants_are_exact_and_do_not_reset_ledger_evidence(self):
        sql = SOURCE.split("phase=budget_minimum_grants", 1)[1].split("\nSQL\n", 1)[0]
        for grant in (
            "GRANT USAGE ON SCHEMA public TO slacklogger_budget_test;",
            "GRANT SELECT(id,slack_team_id,state) ON workspaces TO slacklogger_budget_test;",
            "GRANT SELECT(workspace_id,source_team_id,method,next_allowed_at,blocked)",
            "GRANT INSERT(workspace_id,source_team_id,method,next_allowed_at)",
            "GRANT UPDATE(next_allowed_at,blocked) ON slack_method_budget TO slacklogger_budget_test;",
        ):
            self.assertIn(grant, sql)
        self.assertIn("EXISTS (SELECT 1 FROM slack_method_budget)", sql)
        self.assertNotRegex(sql, r"GRANT (?:ALL|DELETE|EXECUTE)|GRANT INSERT\([^)]*blocked|GRANT UPDATE\([^)]*(?:workspace_id|source_team_id|method)")
        self.assertNotRegex(sql, r"DELETE FROM|TRUNCATE|DROP TABLE")

    def test_cleanup_identity_namespace_and_original_exit_are_explicit(self):
        self.assertIn('"$(ticks "$pid")" == "$born"', SOURCE)
        self.assertIn('"$(readlink "/proc/$pid/exe")" == "$executable"', SOURCE)
        self.assertIn('"$(stat -c \'%u\' "/proc/$pid")" == 1000', SOURCE)
        self.assertIn('owned_process "$bao_pid" "$bao_ticks" "$bao_exe"', SOURCE)
        self.assertIn('local original_status=$?', SOURCE)
        self.assertIn('fixture_exit original=%s cleanup=%s status=%s', SOURCE)
        self.assertIn('fixture_cleanup=namespace_processes_zero', SOURCE)
        self.assertIn('stream.read(4096) != current_uid_map', SOURCE)
        self.assertIn('fixture_cleanup=temporary_secrets_unmounted', SOURCE)
        self.assertIn('fixture_cleanup=temporary_secrets_empty', SOURCE)
        self.assertIn('found=$(find "$root/secrets" -mindepth 1 -maxdepth 1 -printf x -quit)', SOURCE)
        self.assertIn('capture_postgres || cleanup_status=78', SOURCE)
        self.assertNotRegex(SOURCE, r"\b(?:rm\s|pkill|killall|systemctl|ssh\s|cargo\s)")

    def test_owned_process_history_is_durable_and_matches_producer_shape(self):
        self.assertIn('write_safe_marker process postgres "$pg_generation" "$pg_pid" "$pg_ticks" "$pg_exe"', SOURCE)
        self.assertIn('write_safe_marker process bao 1 "$bao_pid" "$bao_ticks" "$bao_exe"', SOURCE)
        self.assertIn('schema="slacklogger-multichannel-fixture-owned-v1"', SOURCE)
        self.assertIn('processes=processes + [process]', SOURCE)
        self.assertIn('start_ticks=int(born)', SOURCE)
        self.assertIn('pgid=os.getpgid(pid_number), sid=os.getsid(pid_number), exe=executable', SOURCE)
        self.assertIn('os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600', SOURCE)
        self.assertIn('os.link(temporary, path, follow_symlinks=False)', SOURCE)
        self.assertIn('metadata.st_nlink == 1', SOURCE)
        self.assertIn('fixture-{kind}-{generation}.safe.json', SOURCE)

    def test_monitor_term_reaches_tests_without_stopping_provider_first(self):
        self.assertNotIn('timeout --signal=', SOURCE)
        self.assertIn('timeout --foreground --signal=TERM --kill-after=10s 300s "$binary_root/$suite"', SOURCE)
        self.assertIn('setsid "$bao" server -config="$root/secrets/bao.hcl"', SOURCE)
        cleanup = SOURCE.split('cleanup() {', 1)[1].split('\ntrap cleanup EXIT', 1)[0]
        self.assertLess(cleanup.index('"$pg/pg_ctl"'), cleanup.index('kill -TERM "$bao_pid"'))

    def test_cleanup_receipt_requires_real_stop_and_unmounted_empty_directory(self):
        self.assertIn('schema="slacklogger-multichannel-fixture-cleanup-v1"', SOURCE)
        self.assertIn('schema="slacklogger-multichannel-fixture-cleanup-status-v1"', SOURCE)
        self.assertIn('stopped = int(pg_stopped == bao_stopped == namespace_zero == "1")', SOURCE)
        self.assertIn('secrets_empty=int(unmounted == empty == "1")', SOURCE)
        self.assertIn('"$cleanup_receipt" == "$root/evidence/fixture-cleanup.safe.json"', SOURCE)
        self.assertLess(SOURCE.index('if secrets_are_empty; then'), SOURCE.index('write_safe_marker cleanup'))
        self.assertIn('fixture_cleanup=receipt_write_failed', SOURCE)
        self.assertIn('[[ "$cleanup_status" == 0 ]] || status=78', SOURCE)

    def test_urls_are_runtime_synthetic_values_and_only_loopback_curl(self):
        for variable in ("TEST_DATABASE_URL", "TEST_APP_DATABASE_URL", "SLACKLOGGER_BUDGET_TEST_WORKER_URL"):
            self.assertRegex(SOURCE, rf"export {variable}='postgresql://\w+@127\.0\.0\.1:55435/slacklogger_tde_test\?sslmode=disable'")
        self.assertIn('exec 2>/dev/null', SOURCE)
        self.assertIn('*) unset "$name"', SOURCE)
        self.assertNotRegex(SOURCE, r"https?://(?!127\.0\.0\.1:)")


class PurePolicyContracts(unittest.TestCase):
    def setUp(self):
        self.validate = pure_driver_function("validate_policy")
        self.snapshot = "a" * 64
        self.run = "multi-" + self.snapshot[:12]
        self.value = {
            "manifest": {
                "run": self.run,
                "source_manifest_sha256": self.snapshot,
                "source_remote": "/home/slackdev/projects/slacklogger/verification-" + self.snapshot[:12],
                "fixture_driver": {"path": "scripts/verify-public-wsl.sh", "contract": "multichannel-fixture-v1", "port": 55435},
                "test_targets": [{"name": name} for name in
                                 ("browser_postgres", "membership_postgres", "trial_postgres", "directory_postgres", "public_native_ledger", "public_collector_postgres", "avatar_candidates_postgres", "postgres_store", "timeline_window_postgres", "archive_adapters")],
                "budget": {"runtime_floor_mib": 10624, "headroom_mib": 256},
            },
            "policies": {"fixture": {"schema": "slacklogger-multichannel-budget-policy-v1", "runtime_floor_mib": 10624,
                                      "headroom_mib": 256, "cache_max_mib": 8192}},
        }

    def test_current_explicit_policy_and_retry_binding_are_accepted(self):
        self.validate(self.value, self.run, self.snapshot, "10624", "256")
        retry = copy.deepcopy(self.value)
        retry["manifest"]["run"] += "-r2"
        self.validate(retry, self.run + "-r2", self.snapshot, "10624", "256")

    def test_wrong_snapshot_targets_floor_margin_contract_and_port_rejected(self):
        mutations = [
            ("manifest", "run", "multi-" + "b" * 12),
            ("manifest", "source_manifest_sha256", "b" * 64),
            ("manifest", "source_remote", "/home/slackdev/projects/slacklogger/verification-other"),
            ("fixture_driver", "contract", "old-fixture"),
            ("fixture_driver", "port", 65432),
            ("policy", "runtime_floor_mib", 10623),
            ("policy", "headroom_mib", 128),
            ("policy", "headroom_mib", 257),
            ("policy", "runtime_floor_mib", 10624.0),
            ("policy", "cache_max_mib", 16384),
            ("budget", "runtime_floor_mib", 10625),
            ("manifest", "test_targets", list(reversed(self.value["manifest"]["test_targets"]))),
            ("manifest", "test_targets", [target for target in self.value["manifest"]["test_targets"]
                                          if target["name"] != "public_collector_postgres"]),
            ("manifest", "test_targets", [target for target in self.value["manifest"]["test_targets"]
                                          if target["name"] != "avatar_candidates_postgres"]),
            ("manifest", "test_targets", [target for target in self.value["manifest"]["test_targets"]
                                          if target["name"] != "postgres_store"]),
            ("manifest", "test_targets", [target for target in self.value["manifest"]["test_targets"]
                                          if target["name"] != "timeline_window_postgres"]),
        ]
        for section, key, wrong in mutations:
            with self.subTest(section=section, key=key):
                value = copy.deepcopy(self.value)
                target = {"manifest": value["manifest"], "fixture_driver": value["manifest"]["fixture_driver"],
                          "policy": value["policies"]["fixture"], "budget": value["manifest"]["budget"]}[section]
                target[key] = wrong
                with self.assertRaises(SystemExit) as rejected:
                    self.validate(value, self.run, self.snapshot, "10624", "256")
                self.assertEqual(rejected.exception.code, 78)
        with self.assertRaises(SystemExit):
            self.validate(self.value, self.run, self.snapshot, "10625", "256")

    def test_duplicate_policy_fields_are_rejected_not_last_value_wins(self):
        unique = pure_driver_function("unique_object")
        with self.assertRaises(SystemExit) as rejected:
            json.loads('{"headroom_mib":128,"headroom_mib":256}', object_pairs_hook=unique)
        self.assertEqual(rejected.exception.code, 78)


class SafeAggregateContracts(unittest.TestCase):
    def filter(self, text):
        return subprocess.run(
            ["awk", aggregate_filter()], input=text, text=True,
            capture_output=True, check=False,
        )

    def test_exact_one_success_preserves_only_safe_aggregate(self):
        aggregate = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 99 filtered out; finished in 0.01s\n"
        result = self.filter("SYNTHETIC_SUPPRESSED_BODY\npostgresql://synthetic.invalid/private\n" + aggregate)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, aggregate)
        self.assertEqual(result.stderr, "")

    def test_zero_skipped_failed_missing_and_duplicate_results_cannot_pass(self):
        for aggregate in (
            "",
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 99 filtered out; finished in 0.01s\n",
            "test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
            "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n" * 2,
        ):
            result = self.filter(aggregate)
            self.assertEqual(result.returncode, 42)
            self.assertEqual(result.stderr, "")


class FixtureErrorTrapContracts(unittest.TestCase):
    """The ERR trap reports the failing line only; runs a tiny synthetic script."""
    TRAP_PREFIX = "trap 'status=$?; fail_line=$LINENO;"
    SAFE_LINE = re.compile(
        r"before|fixture_error=command_failed phase=[a-z_]+ line=[0-9]{1,5} status=[0-9]+"
    )

    def trap_line(self):
        matches = [line for line in SOURCE.splitlines() if line.startswith(self.TRAP_PREFIX)]
        self.assertEqual(len(matches), 1)
        return matches[0]

    def run_failing_script(self, body):
        header = [
            "#!/usr/bin/env bash",
            "set -Eeuo pipefail",
            "exec 2>/dev/null",
            "phase=admission",
            self.trap_line(),
        ]
        lines = header + body
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / "err-trap.sh"
            path.write_text("\n".join(lines) + "\n", encoding="utf-8")
            result = subprocess.run(
                ["bash", str(path)], capture_output=True, text=True, check=False
            )
        failing_line = lines.index("false") + 1
        return result, failing_line

    def test_trap_prints_line_with_phase_and_status_and_no_other_fields(self):
        trap = self.trap_line()
        self.assertIn(
            'printf "fixture_error=command_failed phase=%s line=%s status=%s\\n" '
            '"$phase" "$fail_line" "$status"',
            trap,
        )
        self.assertNotIn("$(", trap)
        self.assertNotIn("stderr", trap)

    def test_failing_command_reports_its_numeric_line_and_admission_status(self):
        result, failing_line = self.run_failing_script(["echo before", "false", "echo after"])
        self.assertEqual(result.returncode, 78)
        self.assertEqual(result.stderr, "")
        self.assertEqual(
            result.stdout.splitlines(),
            [
                "before",
                "fixture_error=command_failed phase=admission line=%d status=1" % failing_line,
            ],
        )

    def test_only_safe_fields_survive_secret_like_stderr_and_body_text(self):
        secret = "postgresql://synthetic.invalid/private"
        body = ["echo \"%s\" >&2" % secret, "echo before", "false"]
        result, _ = self.run_failing_script(body)
        self.assertNotIn(secret, result.stdout + result.stderr)
        self.assertNotIn("synthetic", result.stdout + result.stderr)
        for line in result.stdout.splitlines():
            self.assertIsNotNone(self.SAFE_LINE.fullmatch(line), line)


class AdmissionHelpers:
    """Shared synthetic-admission helpers (no tests here)."""

    TARGETS = ["browser_postgres", "membership_postgres", "trial_postgres", "directory_postgres",
               "public_native_ledger", "public_collector_postgres", "avatar_candidates_postgres",
               "postgres_store", "timeline_window_postgres", "archive_adapters"]

    def admission_python(self):
        match = re.search(r"python3 -I - \"\$root\".*? <<'PY' \|\| exit \$\?\n(.*?)\nPY\n", SOURCE, re.DOTALL)
        self.assertIsNotNone(match)
        return match.group(1)

    def helper_source(self):
        return self.admission_python().split("def main():", 1)[0]

    def make_root(self, directory, pid, envelope=None):
        snapshot = "a" * 64
        run = "multi-" + snapshot[:12]
        if envelope is None:
            envelope = {
                "manifest": {
                    "run": run,
                    "source_manifest_sha256": snapshot,
                    "source_remote": "/home/slackdev/projects/slacklogger/verification-" + snapshot[:12],
                    "fixture_driver": {"path": "scripts/verify-public-wsl.sh",
                                       "contract": "multichannel-fixture-v1", "port": 55435},
                    "test_targets": [{"name": name} for name in self.TARGETS],
                    "budget": {"runtime_floor_mib": 10624, "headroom_mib": 256},
                },
                "policies": {"fixture": {"schema": "slacklogger-multichannel-budget-policy-v1",
                                         "runtime_floor_mib": 10624, "headroom_mib": 256,
                                         "cache_max_mib": 8192}},
            }
        frozen = json.dumps(envelope).encode("utf-8")
        frozen_path = pathlib.Path(directory) / "frozen-runtime.json"
        frozen_path.write_bytes(frozen)
        os.chmod(frozen_path, 0o600)
        evidence = pathlib.Path(directory) / "evidence"
        bin_dir = pathlib.Path(directory) / "bin"
        evidence.mkdir(exist_ok=True)
        bin_dir.mkdir(exist_ok=True)
        manifest = []
        for name in ["witness"] + self.TARGETS:
            content = ("synthetic " + name).encode("ascii")
            path = bin_dir / name
            path.write_bytes(content)
            os.chmod(path, 0o500)
            manifest.append("%s  %s\n" % (hashlib.sha256(content).hexdigest(), path))
        binaries = evidence / "binaries.sha256"
        binaries.write_text("".join(manifest), encoding="ascii")
        os.chmod(binaries, 0o600)
        proof = "\n".join([
            "version=2", "run=" + run, "snapshot=" + snapshot, "uid=%d" % os.getuid(),
            "pid=%d" % pid, "socket=" + str(pathlib.Path(directory) / "witness.sock"),
            "net_dev=1", "net_ino=1", "mnt_dev=1", "mnt_ino=1",
        ]) + "\n"
        proof_path = pathlib.Path(directory) / "proof"
        proof_path.write_text(proof, encoding="ascii")
        os.chmod(proof_path, 0o600)
        return hashlib.sha256(frozen).hexdigest(), run, snapshot

    def run_admission(self, directory, pid=None, envelope=None):
        script = pathlib.Path(directory) / "admission.py"
        script.write_text(self.admission_python().replace("1000", str(os.getuid())), encoding="utf-8")
        policy_sha, run, snapshot = self.make_root(directory, pid if pid is not None else 2147483646, envelope)
        return subprocess.run(
            [sys.executable, "-I", str(script), str(directory), run, snapshot, "10624", "256", policy_sha],
            capture_output=True, text=True, check=False,
        )



class AdmissionRefusalContracts(AdmissionHelpers, unittest.TestCase):
    """Admission Python block run on synthetic input.

    The block hard-codes uid 1000 (the production owner). Tests replace that
    literal with the current uid, the only change, so ownership checks still run
    on Mac. Nothing here touches a real witness, namespace or database.
    """
    def test_stopped_witness_refuses_with_dedicated_safe_line(self):
        # A pid that does not exist models the witness having already stopped.
        with tempfile.TemporaryDirectory() as directory:
            result = self.run_admission(directory, pid=2147483646)
        self.assertEqual(result.returncode, 78)
        self.assertEqual(result.stdout, "fixture_error=admission_witness_stopped\n")
        self.assertEqual(result.stderr, "")

    @unittest.skipUnless(os.path.isdir("/proc/self"), "live-witness branch needs Linux /proc")
    def test_live_witness_still_runs_strict_checks_and_is_not_reported_stopped(self):
        sleeper = subprocess.Popen(["sleep", "30"])
        try:
            with tempfile.TemporaryDirectory() as directory:
                result = self.run_admission(directory, pid=sleeper.pid)
        finally:
            sleeper.kill()
            sleeper.wait()
        # The live process is not bin/witness, so the exe identity check refuses it.
        self.assertEqual(result.returncode, 78)
        self.assertNotIn("admission_witness", result.stdout)

    def test_proc_helpers_map_vanished_and_uninspectable_witness_to_fixed_codes(self):
        namespace = {"sys": sys, "os": os}
        exec(compile(self.helper_source(), "admission-helpers", "exec"), namespace)
        with contextlib.redirect_stdout(io.StringIO()) as captured, self.assertRaises(SystemExit) as stopped:
            namespace["proc_stat"]("/nonexistent-witness-path/xyz")
        self.assertEqual(stopped.exception.code, 78)
        self.assertEqual(captured.getvalue(), "fixture_error=admission_witness_stopped\n")
        if os.geteuid() == 0:
            self.skipTest("root bypasses the permission-denied case")
        with tempfile.TemporaryDirectory() as directory:
            locked = pathlib.Path(directory) / "locked"
            locked.mkdir()
            (locked / "status").write_text("x", encoding="utf-8")
            os.chmod(locked, 0o000)
            try:
                with contextlib.redirect_stdout(io.StringIO()) as captured, \
                        self.assertRaises(SystemExit) as unverified:
                    namespace["proc_read"](str(locked / "status"))
            finally:
                os.chmod(locked, 0o700)
        self.assertEqual(unverified.exception.code, 78)
        self.assertEqual(captured.getvalue(), "fixture_error=admission_witness_unverified\n")

    def test_unexpected_python_exception_gets_dedicated_code_without_message(self):
        envelope = {"manifest": {}}  # missing "policies" raises KeyError inside the block
        with tempfile.TemporaryDirectory() as directory:
            result = self.run_admission(directory, envelope=envelope)
        self.assertEqual(result.returncode, 79)
        self.assertEqual(result.stdout, "fixture_error=admission_python_exception type=KeyError\n")
        self.assertNotIn("policies", result.stdout + result.stderr)

    def test_bash_mismatch_reports_item_name_and_never_the_value(self):
        function = re.search(r"admission_mismatch\(\) \{\n.*?\n\}\n", SOURCE, re.DOTALL)
        self.assertIsNotNone(function)
        self.assertIn("admission_mismatch fixture_port", SOURCE)
        secret = "synthetic-secret-value"
        script = "\n".join([
            "#!/usr/bin/env bash", "set -Eeuo pipefail", "exec 2>/dev/null",
            function.group(0),
            "fixture_port=%s" % secret,
            '[[ "$fixture_port" == 55435 ]] || admission_mismatch fixture_port',
            "echo after",
        ]) + "\n"
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / "mismatch.sh"
            path.write_text(script, encoding="utf-8")
            result = subprocess.run(["bash", str(path)], capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 78)
        self.assertEqual(result.stdout, "fixture_error=admission_mismatch item=fixture_port\n")
        self.assertNotIn(secret, result.stdout + result.stderr)


RUNTIME = ROOT / ".local-notes" / "multichannel-wsl-runtime.py"


def load_runtime():
    import importlib.util
    spec = importlib.util.spec_from_file_location("multichannel_runtime_under_test", RUNTIME)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class DriverWitnessChecksWithoutPtrace(AdmissionHelpers, unittest.TestCase):
    """Driver admission reads status/stat/cmdline/socket only, never exe or ns."""

    def fake_proc(self, directory, pid, uid, cmdline, status_uid=None, mode=0o644):
        proc = pathlib.Path(directory) / "proc"
        entry = proc / str(pid)
        entry.mkdir(parents=True)
        uid_value = uid if status_uid is None else status_uid
        (entry / "status").write_text("Name:\twitness\nUid:\t%d\t%d\t%d\t%d\n" % ((uid_value,) * 4),
                                      encoding="ascii")
        rest = ["S"] + ["0"] * 18 + ["123456"]
        (entry / "stat").write_text("%d (witness) %s\n" % (pid, " ".join(rest)), encoding="ascii")
        (entry / "cmdline").write_bytes(cmdline.encode("utf-8") + b"\0--flag\0")
        os.chmod(entry / "status", mode)
        return proc

    def run_with_fake_proc(self, directory, proc, pid):
        script = pathlib.Path(directory) / "admission-fake.py"
        code = self.admission_python().replace("1000", str(os.getuid())).replace("/proc/", str(proc) + "/")
        script.write_text(code, encoding="utf-8")
        policy_sha, run, snapshot = self.make_root(directory, pid)
        return subprocess.run(
            [sys.executable, "-I", str(script), str(directory), run, snapshot, "10624", "256", policy_sha],
            capture_output=True, text=True, check=False,
        )

    def socket_root(self):
        # Short path: AF_UNIX socket paths are limited to about 100 bytes on macOS.
        directory = tempfile.mkdtemp(prefix="pw", dir="/tmp")
        import socket as socket_module
        server = socket_module.socket(socket_module.AF_UNIX, socket_module.SOCK_STREAM)
        server.bind(os.path.join(directory, "witness.sock"))
        os.chmod(os.path.join(directory, "witness.sock"), 0o600)
        self.addCleanup(server.close)
        self.addCleanup(lambda: __import__("shutil").rmtree(directory, ignore_errors=True))
        return directory

    def test_admission_passes_with_non_ptrace_identity_and_never_reads_exe_or_ns(self):
        directory = self.socket_root()
        pid = 4242
        cmdline = str(pathlib.Path(directory) / "bin" / "witness")
        with tempfile.TemporaryDirectory(dir="/tmp") as fake:
            proc = self.fake_proc(fake, pid, os.getuid(), cmdline)
            # No exe or ns entries exist: any read of them would fail as "stopped".
            result = self.run_with_fake_proc(directory, proc, pid)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "")

    def test_wrong_argv0_or_uid_is_refused_without_naming_values(self):
        directory = self.socket_root()
        pid = 4243
        with tempfile.TemporaryDirectory(dir="/tmp") as fake:
            proc = self.fake_proc(fake, pid, os.getuid(), "/elsewhere/not-the-witness")
            result = self.run_with_fake_proc(directory, proc, pid)
        self.assertEqual(result.returncode, 78)
        self.assertNotIn("elsewhere", result.stdout + result.stderr)

    def test_unreadable_status_is_refused_with_unverified_code_not_a_crash(self):
        directory = self.socket_root()
        pid = 4244
        cmdline = str(pathlib.Path(directory) / "bin" / "witness")
        with tempfile.TemporaryDirectory(dir="/tmp") as fake:
            proc = self.fake_proc(fake, pid, os.getuid(), cmdline, mode=0o000)
            try:
                result = self.run_with_fake_proc(directory, proc, pid)
            finally:
                os.chmod(proc / str(pid) / "status", 0o644)
        if os.geteuid() == 0:
            self.skipTest("root reads mode 000 files")
        self.assertEqual(result.returncode, 78)
        self.assertEqual(result.stdout, "fixture_error=admission_witness_unverified\n")

    def test_driver_admission_block_has_no_exe_or_namespace_reads(self):
        block = self.admission_python()
        self.assertNotIn("/exe", block)
        self.assertNotIn("/ns/", block)
        self.assertNotIn("proc_readlink", block)
        self.assertIn("in-band", block)


class WitnessPreflightContracts(unittest.TestCase):
    """Runtime-side identity check. Uses a fake /proc tree; Linux is not required."""

    def setUp(self):
        if not RUNTIME.exists():
            self.skipTest("local runtime helper is not present in this checkout")
        self.runtime = load_runtime()
        self.tmp = tempfile.mkdtemp(prefix="wp", dir="/tmp")
        self.addCleanup(lambda: __import__("shutil").rmtree(self.tmp, ignore_errors=True))
        self.root = pathlib.Path(self.tmp) / "root"
        self.proc = pathlib.Path(self.tmp) / "proc"
        self.pid = 4242
        self.born = 123456
        (self.proc / "self" / "ns").mkdir(parents=True)
        (self.proc / str(self.pid) / "ns").mkdir(parents=True)
        for kind in ("net", "mnt", "user"):
            (self.proc / "self" / "ns" / kind).write_text(kind, encoding="ascii")
        os.symlink(str(self.root / "bin" / "witness"), str(self.proc / str(self.pid) / "exe"))
        for kind in ("net", "mnt", "user"):
            os.link(self.proc / "self" / "ns" / kind, self.proc / str(self.pid) / "ns" / kind)

    def other_file(self, name):
        path = pathlib.Path(self.tmp) / name
        path.write_text(name, encoding="ascii")
        return path

    def replace_ns(self, kind, source):
        target = self.proc / str(self.pid) / "ns" / kind
        target.unlink()
        os.link(source, target)

    def preflight(self):
        mine = {kind: os.stat(self.proc / "self" / "ns" / kind) for kind in ("net", "mnt")}
        reader = lambda pid: (self.born, pid, pid, "S")
        return self.runtime.witness_preflight(
            self.pid, self.born, self.root, mine["net"], mine["mnt"],
            proc=str(self.proc), stat_reader=reader,
        )

    def test_matching_witness_passes_silently(self):
        with contextlib.redirect_stdout(io.StringIO()) as captured:
            self.preflight()
        self.assertEqual(captured.getvalue(), "")

    def test_each_mismatch_prints_only_its_fixed_item(self):
        cases = []
        os.unlink(self.proc / str(self.pid) / "exe")
        os.symlink("/elsewhere/not-witness", str(self.proc / str(self.pid) / "exe"))
        cases.append(("exe", None))
        os.unlink(self.proc / str(self.pid) / "exe")
        os.symlink(str(self.root / "bin" / "witness"), str(self.proc / str(self.pid) / "exe"))
        cases.append(("ns_net", ("net", self.other_file("other-net"))))
        cases.append(("ns_mnt", ("mnt", self.other_file("other-mnt"))))
        cases.append(("ns_user", ("user", self.other_file("other-user"))))
        for item, swap in cases:
            with self.subTest(item=item):
                if item == "exe":
                    os.unlink(self.proc / str(self.pid) / "exe")
                    os.symlink("/elsewhere/not-witness", str(self.proc / str(self.pid) / "exe"))
                else:
                    kind, source = swap
                    self.replace_ns(kind, source)
                with contextlib.redirect_stdout(io.StringIO()) as captured, \
                        self.assertRaises(self.runtime.Rejected) as rejected:
                    self.preflight()
                self.assertEqual(str(rejected.exception), "witness_preflight_mismatch")
                self.assertEqual(captured.getvalue(), "fixture_error=witness_preflight_mismatch item=%s\n" % item)
                self.assertNotIn("elsewhere", captured.getvalue())
                self.assertNotIn(str(self.tmp), captured.getvalue())
                # Restore the matching state for the next case.
                if item == "exe":
                    os.unlink(self.proc / str(self.pid) / "exe")
                    os.symlink(str(self.root / "bin" / "witness"), str(self.proc / str(self.pid) / "exe"))
                else:
                    self.replace_ns(kind, self.proc / "self" / "ns" / kind)

    def test_spawn_time_identity_mismatch_is_rejected_without_a_safe_line(self):
        reader = lambda pid: (self.born + 1, pid, pid, "S")
        mine = {kind: os.stat(self.proc / "self" / "ns" / kind) for kind in ("net", "mnt")}
        with contextlib.redirect_stdout(io.StringIO()) as captured, \
                self.assertRaises(self.runtime.Rejected) as rejected:
            self.runtime.witness_preflight(self.pid, self.born, self.root, mine["net"], mine["mnt"],
                                           proc=str(self.proc), stat_reader=reader)
        self.assertEqual(str(rejected.exception), "witness_identity")
        self.assertEqual(captured.getvalue(), "")

    def test_runtime_runs_preflight_after_spawn_and_before_proof_is_written(self):
        text = RUNTIME.read_text(encoding="utf-8")
        call = text.index("witness_preflight(witness.pid, witness_id[0], root, net, mount)")
        self.assertLess(call, text.index("(root / 'proof').write_text(proof)"))
        self.assertLess(text.index("witness = subprocess.Popen([str(root / 'bin/witness')"), call)
        self.assertLess(call, text.index("supervised(guard, 'fixture', ['unshare'"))

    def test_preflight_item_is_on_the_exact_allowlist(self):
        ok = "fixture_error=witness_preflight_mismatch item=ns_user"
        self.assertEqual(self.runtime.safe_test_line("fixture", ok), ok)
        self.assertIsNone(self.runtime.safe_test_line("fixture", "fixture_error=witness_preflight_mismatch item=pid"))
        self.assertIsNone(self.runtime.safe_test_line("fixture", ok + " path=/x"))


RESULTS = ("Ok", "StaleAttempt", "Unavailable", "Configuration", "ScopeRejected",
           "Incomplete", "RateLimited", "Deferred", "Blocked")


class DirectoryDiagAllowlist(unittest.TestCase):
    """Exact three-form directory diagnostic lines; nothing broader is admitted."""

    def setUp(self):
        if not RUNTIME.exists():
            self.skipTest("local runtime helper is not present in this checkout")
        self.runtime = load_runtime()

    def accepted(self, line):
        return self.runtime.safe_test_line("fixture", line) == line

    def rejected(self, line, mode="fixture"):
        return self.runtime.safe_test_line(mode, line) is None

    def test_accepts_each_fixed_form_for_every_mutation_and_result(self):
        for mutation in "0123456":
            for result in RESULTS:
                self.assertTrue(self.accepted("directory_diag mutation=%s result=%s" % (mutation, result)))
                self.assertTrue(self.accepted("directory_diag_commit mutation=%s result=%s" % (mutation, result)))
            for value in ("true", "false"):
                self.assertTrue(self.accepted("directory_diag_validate mutation=%s ok=%s" % (mutation, value)))

    def test_rejects_unknown_result_word(self):
        self.assertTrue(self.rejected("directory_diag mutation=1 result=Failed"))
        self.assertTrue(self.rejected("directory_diag_commit mutation=1 result=Success"))

    def test_rejects_two_digit_or_out_of_range_mutation(self):
        for bad in ("7", "9", "10", "12", "01", ""):
            self.assertTrue(self.rejected("directory_diag mutation=%s result=Ok" % bad), bad)
            self.assertTrue(self.rejected("directory_diag_validate mutation=%s ok=true" % bad), bad)

    def test_rejects_extra_fields_and_reordered_fields(self):
        self.assertTrue(self.rejected("directory_diag mutation=1 result=Ok extra=1"))
        self.assertTrue(self.rejected("directory_diag_validate mutation=1 ok=true result=Ok"))
        self.assertTrue(self.rejected("directory_diag result=Ok mutation=1"))
        self.assertTrue(self.rejected(" directory_diag mutation=1 result=Ok"))

    def test_rejects_case_variants(self):
        self.assertTrue(self.rejected("directory_diag mutation=1 result=ok"))
        self.assertTrue(self.rejected("directory_diag mutation=1 result=OK"))
        self.assertTrue(self.rejected("directory_diag_validate mutation=1 ok=TRUE"))
        self.assertTrue(self.rejected("Directory_diag mutation=1 result=Ok"))

    def test_rejects_urls_connection_strings_and_long_text(self):
        self.assertTrue(self.rejected("directory_diag mutation=1 result=Ok postgresql://u:p@h/db"))
        self.assertTrue(self.rejected("directory_diag_commit mutation=1 result=Ok http://synthetic.invalid"))
        self.assertTrue(self.rejected("directory_diag mutation=1 result=" + "O" * 300))

    def test_other_modes_never_admit_these_lines(self):
        line = "directory_diag mutation=1 result=Ok"
        self.assertTrue(self.rejected(line, mode="libtest"))
        self.assertTrue(self.rejected(line, mode="silent"))
        self.assertTrue(self.rejected(line, mode="cargo"))

    def test_driver_suite_filter_and_command_pass_these_lines_through(self):
        section = SOURCE.split("# BEGIN SAFE_LIBTEST_FILTER:", 1)[1].split("# END SAFE_LIBTEST_FILTER", 1)[0]
        self.assertIn("directory_diag", section)
        self.assertRegex(SOURCE, r'--ignored --exact "\$test_name" --test-threads=1 --nocapture 2>&1 \| awk \'')


class DirectoryDiagAwkFilter(unittest.TestCase):
    """Runs the real per-suite awk program (not a copy) on synthetic test output."""
    SUMMARY = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n"
    RESULTS = ("Ok", "StaleAttempt", "Unavailable", "Configuration", "ScopeRejected",
               "Incomplete", "RateLimited", "Deferred", "Blocked")

    def run_filter(self, text):
        return subprocess.run(["awk", aggregate_filter()], input=text, text=True,
                              capture_output=True, check=False)

    def test_fixed_forms_pass_in_order_for_every_mutation_and_result(self):
        lines = []
        for mutation in "0123456":
            for result in self.RESULTS:
                lines.append("directory_diag mutation=%s result=%s\n" % (mutation, result))
                lines.append("directory_diag_commit mutation=%s result=%s\n" % (mutation, result))
            for value in ("true", "false"):
                lines.append("directory_diag_validate mutation=%s ok=%s\n" % (mutation, value))
        result = self.run_filter("".join(lines) + self.SUMMARY)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "".join(lines) + self.SUMMARY)
        self.assertEqual(result.stderr, "")

    def test_rejected_shapes_never_reach_stdout_and_summary_still_counts(self):
        bad = [
            "directory_diag mutation=1 result=Failed",
            "directory_diag mutation=12 result=Ok",
            "directory_diag mutation=7 result=Ok",
            "directory_diag mutation=01 result=Ok",
            "directory_diag mutation= result=Ok",
            "directory_diag mutation=1 result=Ok extra=1",
            "directory_diag result=Ok mutation=1",
            "directory_diag mutation=1 result=ok",
            "directory_diag mutation=1 result=OK",
            "Directory_diag mutation=1 result=Ok",
            " directory_diag mutation=1 result=Ok",
            "directory_diag_validate mutation=1 ok=TRUE",
            "directory_diag_validate mutation=1 result=Ok",
            "directory_diag_validate mutation=1 ok=true password=synthetic",
            "directory_diag_commit mutation=1 ok=true",
            "directory_diag_commit mutation=1 result=Success",
            "directory_diag mutation=1 result=Ok postgresql://u:synthetic@h/db",
            "directory_diag_commit mutation=1 result=Ok http://synthetic.invalid",
            "directory_diag mutation=1 result=" + "O" * 300,
        ]
        for line in bad:
            with self.subTest(line=line[:40]):
                result = self.run_filter(line + "\n" + self.SUMMARY)
                self.assertEqual(result.returncode, 0)
                self.assertEqual(result.stdout, self.SUMMARY)
                self.assertNotIn("synthetic", result.stdout)

    def test_test_bodies_panics_and_stderr_text_are_dropped(self):
        noise = [
            "running 1 test\n",
            "stdout body postgresql://synthetic.invalid/private\n",
            "assertion `left == right` failed: synthetic\n",
            "test directory_x ... ok\n",
        ]
        result = self.run_filter("".join(noise) + self.SUMMARY)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, self.SUMMARY)

    def test_diagnostic_line_is_kept_only_with_exactly_one_summary(self):
        line = "directory_diag mutation=1 result=Ok\n"
        failed = self.run_filter(line)
        self.assertEqual(failed.returncode, 42)
        doubled = self.run_filter(line + self.SUMMARY + self.SUMMARY)
        self.assertEqual(doubled.returncode, 42)

    def test_suite_command_has_no_tee_or_extra_capture_before_the_filter(self):
        section = SOURCE.split("# BEGIN SAFE_LIBTEST_FILTER:", 1)[1].split("# END SAFE_LIBTEST_FILTER", 1)[0]
        self.assertNotRegex(section, r"\btee\b")
        self.assertNotIn("exec ", section)
        command = [line for line in section.splitlines() if "--nocapture" in line]
        self.assertEqual(len(command), 1)
        self.assertEqual(command[0].count("2>&1"), 1)
        self.assertEqual(command[0].count("|"), 1)
        self.assertNotIn("> ", command[0])


class RolloutDiagAllowlist(unittest.TestCase):
    """Only the fixed rollout_diag form; the runtime allowlist and the driver must agree."""

    def setUp(self):
        if not RUNTIME.exists():
            self.skipTest("local runtime helper is not present in this checkout")
        self.runtime = load_runtime()

    def test_accepts_fixed_form_and_rejects_variants(self):
        for step in ("fresh_fixture", "owner_dry_rollback", "rust_suite", "a" * 40):
            for value in ("true", "false"):
                line = "rollout_diag step=%s ok=%s" % (step, value)
                self.assertEqual(self.runtime.safe_test_line("fixture", line), line)
        for bad in (
            "rollout_diag step=Bad ok=true",
            "rollout_diag step=x ok=yes",
            "rollout_diag step=%s ok=true" % ("a" * 41),
            "rollout_diag step=x ok=true extra=1",
            "rollout_diag ok=true step=x",
            " rollout_diag step=x ok=true",
            "rollout_diag step=x ok=true postgresql://u:p@h/db",
        ):
            self.assertIsNone(self.runtime.safe_test_line("fixture", bad), bad)
        self.assertIsNone(self.runtime.safe_test_line("libtest", "rollout_diag step=x ok=true"))

    def test_accepts_sql_diagnostic_form_and_rejects_variants(self):
        good = []
        for step in ("owner_existing_dry_rollback", "owner_missing_apply_aborts"):
            for state in ("P0001", "42P01", "08006", "none"):
                for rc in ("1", "3", "42", "100", "255"):
                    good.append("rollout_diag_sql step=%s sqlstate=%s rc=%s" % (step, state, rc))
        for line in good:
            with self.subTest(line=line):
                self.assertEqual(self.runtime.safe_test_line("fixture", line), line)
        for bad in (
            "rollout_diag_sql step=Bad sqlstate=P0001 rc=3",
            "rollout_diag_sql step=x sqlstate=p0001 rc=3",
            "rollout_diag_sql step=x sqlstate=P000 rc=3",
            "rollout_diag_sql step=x sqlstate=P00012 rc=3",
            "rollout_diag_sql step=x sqlstate=P0001 rc=256",
            "rollout_diag_sql step=x sqlstate=P0001 rc=999",
            "rollout_diag_sql step=x sqlstate=P0001 rc=-1",
            "rollout_diag_sql step=x sqlstate=P0001 rc=",
            "rollout_diag_sql step=x sqlstate=P0001",
            "rollout_diag_sql step=x sqlstate=P0001 rc=3 extra=1",
            "rollout_diag_sql step=x sqlstate=P0001 rc=3 postgresql://u:p@h/db",
            "rollout_diag_sql step=x sqlstate=P0001 rc=3 channel=C0123456789",
            "rollout_diag_sql sqlstate=P0001 step=x rc=3",
            " rollout_diag_sql step=x sqlstate=P0001 rc=3",
            "rollout_diag_sql step=x sqlstate=P0001 rc=3 ",
            "rollout_diag_sql step=x sqlstate=none rc=3 detail=ERROR",
        ):
            with self.subTest(line=bad[:60]):
                self.assertIsNone(self.runtime.safe_test_line("fixture", bad), bad)
        self.assertIsNone(self.runtime.safe_test_line("libtest", "rollout_diag_sql step=x sqlstate=P0001 rc=3"))

    def test_every_driver_step_name_is_on_the_runtime_allowlist(self):
        names = set(re.findall(r"(?:rollout_step|expect_abort) (\w+) ", SOURCE)) | {"rust_suite"}
        # The exact owner-SQL step set, so a renamed or dropped step is caught here too.
        self.assertEqual(
            {n for n in names if n.startswith("owner_")},
            set(FixtureSourceContracts.OWNER_STEPS),
        )
        self.assertGreaterEqual(len(names), 16)
        for name in sorted(names):
            with self.subTest(step=name):
                line = "rollout_diag step=%s ok=true" % name
                self.assertEqual(self.runtime.safe_test_line("fixture", line), line)


class RustRolloutStepNames(unittest.TestCase):
    """Every Rust rollout step name must fit the fixed, allowlisted diagnostic form."""

    def test_every_step_name_in_the_rust_rollout_fits_the_fixed_form(self):
        rust = (ROOT / "apps" / "slacklogger" / "tests" / "directory_postgres.rs").read_text(encoding="utf-8")
        names = re.findall(r'\bstep\(\s*"([^"]+)"', rust)
        self.assertGreaterEqual(len(names), 15)
        for name in names:
            with self.subTest(step=name):
                self.assertRegex(name, r"^[a-z0-9_]{1,40}$")


class RolloutDiagAwkFilter(unittest.TestCase):
    """Runs the real per-suite awk program on synthetic output."""
    SUMMARY = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n"

    def run_filter(self, text):
        return subprocess.run(["awk", aggregate_filter()], input=text, text=True,
                              capture_output=True, check=False)

    def test_fixed_forms_pass_in_order(self):
        good = "rollout_diag step=fresh_fixture ok=true\nrollout_diag step=rust_suite ok=false\n"
        result = self.run_filter(good + self.SUMMARY)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, good + self.SUMMARY)

    def test_sql_diagnostic_fixed_forms_pass_and_variants_do_not(self):
        good = ("rollout_diag_sql step=owner_existing_dry_rollback sqlstate=P0001 rc=3\n"
                "rollout_diag_sql step=owner_missing_apply_aborts sqlstate=none rc=1\n")
        result = self.run_filter(good + self.SUMMARY)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, good + self.SUMMARY)
        for line in (
            "rollout_diag_sql step=x sqlstate=P0001 rc=256",
            "rollout_diag_sql step=x sqlstate=P0001 rc=3 extra=1",
            "rollout_diag_sql step=x sqlstate=p0001 rc=3",
            "rollout_diag_sql step=x sqlstate=P0001",
            "rollout_diag_sql step=x sqlstate=P0001 rc=3 postgresql://synthetic.invalid/private",
        ):
            with self.subTest(line=line[:60]):
                result = self.run_filter(line + "\n" + self.SUMMARY)
                self.assertEqual(result.returncode, 0)
                self.assertEqual(result.stdout, self.SUMMARY)

    def test_variants_never_reach_stdout(self):
        bad = [
            "rollout_diag step=Bad ok=true",
            "rollout_diag step=x ok=yes",
            "rollout_diag step=x ok=true extra=1",
            "rollout_diag ok=true step=x",
            " rollout_diag step=x ok=true",
            "rollout_diag step=x ok=true postgresql://synthetic.invalid/private",
        ]
        for line in bad:
            with self.subTest(line=line[:40]):
                result = self.run_filter(line + "\n" + self.SUMMARY)
                self.assertEqual(result.returncode, 0)
                self.assertEqual(result.stdout, self.SUMMARY)


if __name__ == "__main__":
    unittest.main()
