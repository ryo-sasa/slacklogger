import concurrent.futures
import http.client
import json
import os
import socket
import stat
import tempfile
import threading
import time
import unittest
import hashlib
from pathlib import Path

try:
    from server import (
        EmbeddingHTTPServer,
        EmbeddingRequestHandler,
        MAX_CONNECTIONS,
        INFERENCE_SLOT_WAIT_SECONDS,
        MAX_PASSAGE_TOKENS,
        MAX_REQUEST_BYTES,
        ModelSpec,
        MODEL_MAX_TOKENS,
        build_token_chunks,
        load_bearer_token,
        split_prefixed_ids,
        _verify_model_manifest,
    )
except ModuleNotFoundError:  # package-style unittest invocation
    from .server import (
        EmbeddingHTTPServer,
        EmbeddingRequestHandler,
        MAX_CONNECTIONS,
        INFERENCE_SLOT_WAIT_SECONDS,
        MAX_PASSAGE_TOKENS,
        MAX_REQUEST_BYTES,
        ModelSpec,
        MODEL_MAX_TOKENS,
        build_token_chunks,
        load_bearer_token,
        split_prefixed_ids,
        _verify_model_manifest,
    )


class TokenChunkTests(unittest.TestCase):
    def test_query_has_prefix_special_tokens_and_rejects_tail(self):
        chunks = build_token_chunks(
            "query",
            list(range(10)),
            [100, 101],
            [1],
            [2],
        )
        self.assertEqual(len(chunks), 1)
        self.assertEqual(chunks[0].index, 0)
        self.assertEqual(chunks[0].input_ids, (1, 100, 101, *range(10), 2))
        with self.assertRaisesRegex(Exception, "query_too_long"):
            build_token_chunks(
                "query",
                list(range(MODEL_MAX_TOKENS)),
                [],
                [1],
                [2],
            )

    def test_passage_chunks_cover_every_token_with_bounded_overlap(self):
        content = list(range(1000))
        chunks = build_token_chunks(
            "passage",
            content,
            [10, 11],
            [1],
            [2],
            max_tokens=128,
            overlap=17,
        )
        self.assertGreater(len(chunks), 1)
        self.assertEqual([chunk.index for chunk in chunks], list(range(len(chunks))))
        self.assertTrue(all(len(chunk.input_ids) <= 128 for chunk in chunks))
        starts = []
        body_width = 128 - 1 - 2 - 1
        for chunk in chunks:
            body = chunk.input_ids[3:-1]
            starts.append(body[0])
            self.assertEqual(tuple(body), tuple(content[body[0] : body[0] + len(body)]))
        self.assertEqual(starts[0], 0)
        self.assertEqual(chunks[-1].input_ids[3:-1][-1], content[-1])
        self.assertLessEqual(body_width - (starts[1] - starts[0]), 17)

    def test_passage_hard_limit_is_explicit(self):
        with self.assertRaisesRegex(Exception, "passage_too_long"):
            build_token_chunks(
                "passage",
                list(range(MAX_PASSAGE_TOKENS + 1)),
                [],
                [1],
                [2],
            )

    def test_empty_text_and_invalid_kind_are_explicit(self):
        with self.assertRaisesRegex(Exception, "empty_text"):
            build_token_chunks("query", [], [], [1], [2])
        with self.assertRaisesRegex(Exception, "invalid_embedding_kind"):
            build_token_chunks("other", [1], [], [1], [2])

    def test_prefixed_token_boundary_must_be_proven(self):
        self.assertEqual(split_prefixed_ids([7, 8, 9], [7, 8]), [9])
        with self.assertRaisesRegex(Exception, "prefix boundary"):
            split_prefixed_ids([7, 99, 9], [7, 8])


class TokenFileTests(unittest.TestCase):
    def test_token_requires_private_regular_file(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "token"
            path.write_text("test-token\n", encoding="ascii")
            os.chmod(path, stat.S_IRUSR | stat.S_IWUSR)
            self.assertEqual(load_bearer_token(path), "test-token")
            os.chmod(path, stat.S_IRUSR | stat.S_IWUSR | stat.S_IRGRP)
            with self.assertRaisesRegex(Exception, "permissions"):
                load_bearer_token(path)

    def test_model_manifest_checks_size_and_digest(self):
        with tempfile.TemporaryDirectory() as directory:
            model_dir = Path(directory) / "model"
            model_dir.mkdir()
            artifact = model_dir / "onnx"
            artifact.mkdir()
            model_file = artifact / "model.onnx"
            model_file.write_bytes(b"synthetic-model")
            digest = hashlib.sha256(model_file.read_bytes()).hexdigest()
            manifest = {
                "model": "intfloat/multilingual-e5-small",
                "revision": "614241f622f53c4eeff9890bdc4f31cfecc418b3",
                "dimensions": 384,
                "files": [{"path": "onnx/model.onnx", "bytes": model_file.stat().st_size, "sha256": digest}],
            }
            expected = Path(directory) / "expected.json"
            expected.write_text(json.dumps(manifest), encoding="utf-8")
            (model_dir / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
            _verify_model_manifest(model_dir, expected)
            model_file.write_bytes(b"tampered")
            with self.assertRaisesRegex(Exception, "metadata|digest"):
                _verify_model_manifest(model_dir, expected)

    def test_token_rejects_symlink(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "token"
            target = Path(directory) / "target"
            target.write_text("test-token", encoding="ascii")
            os.chmod(target, stat.S_IRUSR | stat.S_IWUSR)
            path.symlink_to(target)
            with self.assertRaisesRegex(Exception, "regular file"):
                load_bearer_token(path)


class RealTokenizerContractTests(unittest.TestCase):
    def test_pinned_tokenizer_keeps_prefix_boundary_for_japanese_and_ascii(self):
        model_dir = Path(
            os.environ.get(
                "SLACKLOGGER_EMBEDDING_MODEL_DIR",
                "/srv/slacklogger/dev/models/multilingual-e5-small/614241f622f53c4eeff9890bdc4f31cfecc418b3",
            )
        )
        tokenizer_path = model_dir / "tokenizer.json"
        if not tokenizer_path.is_file():
            self.skipTest("pinned model tokenizer is not available")
        try:
            from tokenizers import Tokenizer
        except ImportError:
            self.skipTest("tokenizers runtime is not installed")
        tokenizer = Tokenizer.from_file(str(tokenizer_path))
        for prefix, text in (
            ("query: ", "日本語の検索語"),
            ("query: ", "hello world"),
            ("passage: ", "合成本文"),
            ("passage: ", "hello world"),
        ):
            prefix_ids = tokenizer.encode(prefix.rstrip(), add_special_tokens=False).ids
            full_ids = tokenizer.encode(prefix + text, add_special_tokens=False).ids
            self.assertEqual(full_ids[: len(prefix_ids)], prefix_ids)
            self.assertEqual(split_prefixed_ids(full_ids, prefix_ids), full_ids[len(prefix_ids) :])


class _FakeEngine:
    spec = ModelSpec()

    def embed(self, _kind, _text):
        return [{"index": 0, "vector": [1.0] + [0.0] * (self.spec.dimensions - 1)}]


class _BlockingEngine:
    spec = ModelSpec()

    def __init__(self):
        self.started = threading.Event()
        self.release = threading.Event()
        self._lock = threading.Lock()
        self.active = 0
        self.max_active = 0

    def embed(self, _kind, _text):
        with self._lock:
            self.active += 1
            self.max_active = max(self.max_active, self.active)
            self.started.set()
        try:
            if not self.release.wait(timeout=3):
                raise AssertionError("blocking engine release was not signalled")
            return [{"index": 0, "vector": [1.0] + [0.0] * (self.spec.dimensions - 1)}]
        finally:
            with self._lock:
                self.active -= 1


class HTTPContractTests(unittest.TestCase):
    def setUp(self):
        try:
            self.server = EmbeddingHTTPServer(
                "test-token",
                _FakeEngine(),
                address=("127.0.0.1", 0),
            )
        except PermissionError as exc:
            self.skipTest(f"loopback bind is unavailable in this sandbox: {exc}")
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.connection = http.client.HTTPConnection("127.0.0.1", self.server.server_port, timeout=3)

    def tearDown(self):
        self.connection.close()
        self.server.shutdown()
        self.server.server_close()
        self.server.inference_pool.shutdown(wait=True)

    def request(self, method, path, body=None, headers=None):
        self.connection.request(method, path, body=body, headers=headers or {})
        response = self.connection.getresponse()
        raw = response.read()
        return response, raw, json.loads(raw.decode("utf-8"))

    def test_authentication_and_correlation_id_are_safe(self):
        response, _raw, payload = self.request("GET", "/health")
        self.assertEqual(response.status, 401)
        self.assertEqual(payload["error"]["code"], "authentication_required")
        self.assertEqual(response.getheader("X-Request-ID"), payload["error"]["request_id"])

        response, _raw, payload = self.request(
            "GET", "/health", headers={"Authorization": "Bearer é"}
        )
        self.assertEqual(response.status, 401)
        self.assertEqual(payload["error"]["code"], "authentication_required")

        response, _raw, payload = self.request(
            "POST",
            "/embed",
            body=b"{bad",
            headers={"Authorization": "Bearer test-token", "Content-Type": "application/json"},
        )
        self.assertEqual(response.status, 400)
        self.assertEqual(payload["error"]["code"], "invalid_json")
        self.assertNotIn("bad", json.dumps(payload))

        bad_kind = json.dumps({"kind": [], "text": "合成"}, ensure_ascii=False).encode("utf-8")
        response, _raw, payload = self.request(
            "POST",
            "/embed",
            body=bad_kind,
            headers={"Authorization": "Bearer test-token", "Content-Type": "application/json"},
        )
        self.assertEqual(response.status, 400)
        self.assertEqual(payload["error"]["code"], "invalid_embedding_kind")

    def test_embed_success_and_oversize_are_json(self):
        body = json.dumps({"kind": "query", "text": "合成"}, ensure_ascii=False).encode("utf-8")
        response, _raw, payload = self.request(
            "POST",
            "/embed",
            body=body,
            headers={"Authorization": "Bearer test-token", "Content-Type": "application/json"},
        )
        self.assertEqual(response.status, 200)
        self.assertEqual(payload["kind"], "query")
        self.assertEqual(len(payload["chunks"][0]["vector"]), 384)
        self.assertEqual(response.getheader("X-Request-ID"), payload["request_id"])

        oversized = b"x" * (MAX_REQUEST_BYTES + 1)
        response, _raw, payload = self.request(
            "POST",
            "/embed",
            body=oversized,
            headers={"Authorization": "Bearer test-token", "Content-Type": "application/json"},
        )
        self.assertEqual(response.status, 413)
        self.assertEqual(payload["error"]["code"], "request_too_large")

    def test_unsupported_method_does_not_emit_html(self):
        response, raw, payload = self.request("PUT", "/embed")
        self.assertEqual(response.status, 405)
        self.assertEqual(response.getheader("Content-Type"), "application/json; charset=utf-8")
        self.assertTrue(raw.startswith(b"{"))
        self.assertEqual(payload["error"]["code"], "method_not_allowed")

    def test_connection_limit_returns_bounded_json_and_closes(self):
        held = []
        overloaded = None
        try:
            # Stop each handler in BaseHTTPRequestHandler's request-line read.
            # These sockets therefore occupy connection slots without sending
            # a body, request target, token, or loggable request metadata.
            for _ in range(MAX_CONNECTIONS):
                connection = socket.create_connection(
                    ("127.0.0.1", self.server.server_port),
                    timeout=3,
                )
                connection.settimeout(3)
                connection.sendall(b"GET /health HTTP/1.1")
                held.append(connection)
            deadline = time.monotonic() + 3
            while self.server.connection_slots._value and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertEqual(self.server.connection_slots._value, 0)

            overloaded = socket.create_connection(
                ("127.0.0.1", self.server.server_port),
                timeout=3,
            )
            overloaded.settimeout(3)
            overloaded.sendall(
                b"GET /health HTTP/1.1\r\n"
                b"Host: 127.0.0.1\r\n"
                b"\r\n"
            )
            raw = b""
            while b"\r\n\r\n" not in raw:
                part = overloaded.recv(4096)
                if not part:
                    break
                raw += part
            head, separator, body = raw.partition(b"\r\n\r\n")
            self.assertEqual(separator, b"\r\n\r\n")
            headers = head.decode("ascii").split("\r\n")
            content_length = next(
                int(line.split(":", 1)[1].strip())
                for line in headers
                if line.lower().startswith("content-length:")
            )
            while len(body) < content_length:
                part = overloaded.recv(4096)
                if not part:
                    break
                body += part
            raw = head + separator + body
            self.assertIn(b"503 Service Unavailable", raw)
            self.assertNotIn(b"test-token", raw)
            self.assertIn("Connection: close", headers)
            self.assertTrue(any(line.startswith("X-Request-ID: ") for line in headers))
            payload = json.loads(body.decode("utf-8"))
            self.assertEqual(payload["error"]["code"], "connection_limit")
            request_id = payload["error"]["request_id"]
            self.assertIn(f"X-Request-ID: {request_id}", headers)
        finally:
            if overloaded is not None:
                overloaded.close()
            for connection in held:
                connection.close()

    def test_server_restarts_immediately_after_a_graceful_close(self):
        # Exercise the same close/rebind sequence used by the supervised
        # service.  The request creates a real connection before the first
        # listener is closed, which is the state that previously left 8091
        # unavailable during an immediate restart.
        first = EmbeddingHTTPServer(
            "test-token",
            _FakeEngine(),
            address=("127.0.0.1", 0),
        )
        port = first.server_port
        self.assertTrue(first.allow_reuse_address)
        self.assertFalse(first.allow_reuse_port)
        with self.assertRaises(OSError):
            EmbeddingHTTPServer(
                "test-token",
                _FakeEngine(),
                address=("127.0.0.1", port),
            )
        thread = threading.Thread(target=first.serve_forever, daemon=True)
        thread.start()
        connection = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
        try:
            connection.request(
                "GET",
                "/health",
                headers={"Authorization": "Bearer test-token", "Connection": "close"},
            )
            response = connection.getresponse()
            self.assertEqual(response.status, 200)
            response.read()
        finally:
            connection.close()
            first.shutdown()
            first.server_close()
            thread.join(timeout=3)
            first.inference_pool.shutdown(wait=True)
        self.assertFalse(thread.is_alive())

        restarted = None
        try:
            restarted = EmbeddingHTTPServer(
                "test-token",
                _FakeEngine(),
                address=("127.0.0.1", port),
            )
            self.assertTrue(restarted.allow_reuse_address)
            self.assertFalse(restarted.allow_reuse_port)
        finally:
            if restarted is not None:
                restarted.server_close()
                restarted.inference_pool.shutdown(wait=True)

    def test_inference_busy_wait_is_bounded_and_execution_is_capped(self):
        engine = _BlockingEngine()
        self.server.engine = engine
        body = json.dumps({"kind": "query", "text": "合成"}, ensure_ascii=False).encode("utf-8")
        headers = {
            "Authorization": "Bearer test-token",
            "Content-Type": "application/json",
        }

        def request_once():
            connection = http.client.HTTPConnection(
                "127.0.0.1", self.server.server_port, timeout=3
            )
            try:
                connection.request("POST", "/embed", body=body, headers=headers)
                response = connection.getresponse()
                payload = json.loads(response.read().decode("utf-8"))
                return response.status, response.getheader("Connection"), payload
            finally:
                connection.close()

        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as executor:
            first = [executor.submit(request_once) for _ in range(2)]
            self.assertTrue(engine.started.wait(timeout=3))
            deadline = time.monotonic() + 3
            while engine.active < 2 and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertEqual(engine.active, 2)
            self.assertLessEqual(INFERENCE_SLOT_WAIT_SECONDS, 0.25)

            busy = [executor.submit(request_once) for _ in range(2)]
            busy_results = [future.result(timeout=3) for future in busy]
            for status, connection, payload in busy_results:
                self.assertEqual(status, 503)
                self.assertEqual(connection, "close")
                self.assertEqual(payload["error"]["code"], "embedding_busy")
            self.assertLessEqual(engine.max_active, 2)

            engine.release.set()
            first_results = [future.result(timeout=3) for future in first]
            for status, _connection, payload in first_results:
                self.assertEqual(status, 200)
                self.assertEqual(payload["kind"], "query")
            self.assertLessEqual(engine.max_active, 2)


if __name__ == "__main__":
    unittest.main()
