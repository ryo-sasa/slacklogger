#!/usr/bin/env python3
"""Loopback-only local embedding service for the D0 semantic-search path.

The service deliberately uses only the Python standard library for its HTTP
surface.  ``onnxruntime``, ``tokenizers`` and ``numpy`` are imported lazily
when the model is loaded, so the chunking and protocol tests can run without a
model runtime installed.  The process never fetches a model or sends an
inference request outside the host.
"""

from __future__ import annotations

import argparse
import hashlib
import hmac
import json
import math
import os
import socket
import stat
import threading
import uuid
from concurrent.futures import ThreadPoolExecutor, TimeoutError as FutureTimeout
from dataclasses import dataclass
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path, PurePosixPath
from typing import Any, Iterable, Sequence


HOST = "127.0.0.1"
PORT = 8091
MODEL_NAME = "intfloat/multilingual-e5-small"
MODEL_REVISION = "614241f622f53c4eeff9890bdc4f31cfecc418b3"
MODEL_DIMENSIONS = 384
MODEL_UNIT = "l2"
MODEL_MAX_TOKENS = 512
CHUNK_OVERLAP_TOKENS = 32
MAX_PASSAGE_TOKENS = 65_536
MAX_REQUEST_BYTES = 256 * 1024
MAX_RESPONSE_BYTES = 8 * 1024 * 1024
MAX_BEARER_BYTES = 4096
MAX_INFLIGHT = 2
MAX_CONNECTIONS = 8
INFERENCE_SLOT_WAIT_SECONDS = 0.25
INFERENCE_TIMEOUT_SECONDS = 10.0
REQUEST_SOCKET_TIMEOUT_SECONDS = 15.0
DEFAULT_MODEL_DIR = "/srv/slacklogger/dev/models/multilingual-e5-small/" + MODEL_REVISION
DEFAULT_TOKEN_FILE = "/srv/slacklogger/dev/secrets/embedding.token"
EXPECTED_MANIFEST_PATH = Path(__file__).resolve().parents[2] / "config" / "development-model-manifest.json"


class ServiceError(Exception):
    """An error with a safe client-visible code and HTTP status."""

    def __init__(self, status: int, code: str, message: str) -> None:
        super().__init__(code)
        self.status = status
        self.code = code
        self.message = message


class ConfigurationError(RuntimeError):
    """A local configuration/model loading failure."""


@dataclass(frozen=True)
class ModelSpec:
    name: str = MODEL_NAME
    revision: str = MODEL_REVISION
    dimensions: int = MODEL_DIMENSIONS
    is_fake: bool = False
    unit: str = MODEL_UNIT

    def as_json(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "revision": self.revision,
            "dimensions": self.dimensions,
            "is_fake": self.is_fake,
            "unit": self.unit,
        }


@dataclass(frozen=True)
class TokenChunk:
    """One model input before ONNX inference."""

    index: int
    input_ids: tuple[int, ...]


def _safe_request_id() -> str:
    return str(uuid.uuid4())


def _error(status: int, code: str, message: str) -> ServiceError:
    return ServiceError(status, code, message)


def _kind_prefix(kind: str) -> str:
    if kind == "query":
        return "query: "
    if kind == "passage":
        return "passage: "
    raise _error(400, "invalid_embedding_kind", "The embedding kind is invalid.")


def split_prefixed_ids(full_ids: Sequence[int], prefix_ids: Sequence[int]) -> list[int]:
    """Remove a prefix only after proving its token boundary is stable.

    Tokenizers can merge characters at a boundary.  Silently concatenating a
    separately encoded prefix with content would then change the model input,
    so a model whose prefix is not a stable token boundary is rejected.
    """

    prefix_length = len(prefix_ids)
    if prefix_length == 0 or len(full_ids) < prefix_length or list(full_ids[:prefix_length]) != list(prefix_ids):
        raise ConfigurationError("tokenizer prefix boundary is not stable")
    content = list(full_ids[prefix_length:])
    if not content:
        raise _error(400, "empty_text", "The embedding text must not be empty.")
    return content


def build_token_chunks(
    kind: str,
    content_ids: Sequence[int],
    prefix_ids: Sequence[int],
    special_prefix_ids: Sequence[int],
    special_suffix_ids: Sequence[int],
    *,
    max_tokens: int = MODEL_MAX_TOKENS,
    overlap: int = CHUNK_OVERLAP_TOKENS,
    max_passage_tokens: int = MAX_PASSAGE_TOKENS,
) -> list[TokenChunk]:
    """Build complete model inputs and prove that no passage tail is dropped.

    ``content_ids`` must be generated with special tokens disabled.  The E5
    tokenizer's wrapper (normally ``<s> ... </s>``) is supplied separately so
    this function remains independent of the tokenizer package in unit tests.
    """

    if not isinstance(kind, str) or kind not in {"query", "passage"}:
        raise _error(400, "invalid_embedding_kind", "The embedding kind is invalid.")
    if not content_ids:
        raise _error(400, "empty_text", "The embedding text must not be empty.")
    if max_tokens <= 0:
        raise ConfigurationError("invalid model token limit")
    if overlap < 0:
        raise ConfigurationError("invalid chunk overlap")
    if kind == "passage" and len(content_ids) > max_passage_tokens:
        raise _error(400, "passage_too_long", "The passage is too long to embed.")

    fixed = len(special_prefix_ids) + len(prefix_ids) + len(special_suffix_ids)
    capacity = max_tokens - fixed
    if capacity <= 0:
        raise ConfigurationError("model wrapper leaves no content capacity")

    if kind == "query":
        if len(content_ids) > capacity:
            raise _error(400, "query_too_long", "The query is too long to embed.")
        return [
            TokenChunk(
                0,
                tuple(special_prefix_ids) + tuple(prefix_ids) + tuple(content_ids) + tuple(special_suffix_ids),
            )
        ]

    bounded_overlap = min(overlap, max(0, capacity - 1))
    step = capacity - bounded_overlap
    chunks: list[TokenChunk] = []
    start = 0
    while start < len(content_ids):
        end = min(start + capacity, len(content_ids))
        chunks.append(
            TokenChunk(
                len(chunks),
                tuple(special_prefix_ids)
                + tuple(prefix_ids)
                + tuple(content_ids[start:end])
                + tuple(special_suffix_ids),
            )
        )
        if end >= len(content_ids):
            break
        start += step

    # This is an invariant check, not an alternate truncation policy.  A
    # future change to the loop must fail loudly if it ever loses the tail.
    covered: set[int] = set()
    for chunk in chunks:
        body_start = len(special_prefix_ids) + len(prefix_ids)
        body_end = len(chunk.input_ids) - len(special_suffix_ids)
        # Recover the corresponding source range from the ordered index.  The
        # overlap means a set is the useful coverage representation.
        source_start = sum(
            max(0, capacity - bounded_overlap) for _ in range(chunk.index)
        )
        source_end = source_start + (body_end - body_start)
        covered.update(range(source_start, min(source_end, len(content_ids))))
    if covered != set(range(len(content_ids))):
        raise ConfigurationError("passage chunking dropped content")
    if any(len(chunk.input_ids) > max_tokens for chunk in chunks):
        raise ConfigurationError("passage chunk exceeds model token limit")
    return chunks


def _special_wrapper(tokenizer: Any) -> tuple[tuple[int, ...], tuple[int, ...]]:
    """Discover the tokenizer's leading/trailing special token IDs."""

    probe = tokenizer.encode("x", add_special_tokens=True)
    ids = list(probe.ids)
    mask = list(getattr(probe, "special_tokens_mask", []))
    if not ids or len(mask) != len(ids):
        raise ConfigurationError("tokenizer special-token metadata unavailable")
    special_positions = [index for index, value in enumerate(mask) if value]
    if not special_positions:
        raise ConfigurationError("tokenizer has no special-token wrapper")
    first = special_positions[0]
    last = special_positions[-1]
    if first != 0 or last != len(ids) - 1:
        raise ConfigurationError("tokenizer special-token wrapper is not bounded")
    # E5/XLM-R has only a leading and trailing wrapper.  Rejecting an unusual
    # interior form is safer than guessing how to align its attention mask.
    if any(value == 1 for value in mask[first + 1 : last]):
        raise ConfigurationError("tokenizer has interior special tokens")
    return tuple(ids[: first + 1]), tuple(ids[last:])


def _l2_normalize(vector: Iterable[float]) -> list[float]:
    values = [float(value) for value in vector]
    if not values or any(not math.isfinite(value) for value in values):
        raise ServiceError(503, "embedding_unavailable", "The embedding provider is unavailable.")
    norm = math.sqrt(sum(value * value for value in values))
    if not math.isfinite(norm) or norm <= 0.0:
        raise ServiceError(503, "embedding_unavailable", "The embedding provider is unavailable.")
    normalized = [value / norm for value in values]
    if any(not math.isfinite(value) for value in normalized):
        raise ServiceError(503, "embedding_unavailable", "The embedding provider is unavailable.")
    return normalized


def _manifest_entries(manifest: dict[str, Any]) -> dict[str, tuple[int, str]]:
    """Return the trusted path -> (size, SHA-256) manifest projection."""

    files = manifest.get("files")
    entries: Iterable[tuple[str, Any]]
    if isinstance(files, list):
        entries = ((item.get("path"), item) for item in files if isinstance(item, dict))
    elif isinstance(files, dict):
        entries = files.items()
    else:
        raise ConfigurationError("model manifest file list is invalid")
    result: dict[str, tuple[int, str]] = {}
    for path, item in entries:
        if not isinstance(path, str) or not isinstance(item, dict):
            raise ConfigurationError("model manifest entry is invalid")
        relative = PurePosixPath(path)
        if relative.is_absolute() or ".." in relative.parts:
            raise ConfigurationError("model manifest path is invalid")
        size = item.get("bytes", item.get("size"))
        digest = item.get("sha256")
        if not isinstance(size, int) or size < 0 or not isinstance(digest, str) or len(digest) != 64:
            raise ConfigurationError("model manifest digest is invalid")
        try:
            int(digest, 16)
        except ValueError as exc:
            raise ConfigurationError("model manifest digest is invalid") from exc
        result[str(relative)] = (size, digest.lower())
    if not result:
        raise ConfigurationError("model manifest is empty")
    return result


def _read_model_manifest(path: Path) -> tuple[str, str, int, dict[str, tuple[int, str]]]:
    try:
        manifest = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ConfigurationError("model manifest is unavailable") from exc
    if not isinstance(manifest, dict):
        raise ConfigurationError("model manifest is invalid")
    model = manifest.get("model")
    revision = manifest.get("revision")
    dimensions = manifest.get("dimensions", manifest.get("dimension"))
    if not isinstance(model, str) or not isinstance(revision, str) or not isinstance(dimensions, int):
        raise ConfigurationError("model manifest metadata is invalid")
    return model, revision, dimensions, _manifest_entries(manifest)


def _verify_model_manifest(model_dir: Path, expected_path: Path = EXPECTED_MANIFEST_PATH) -> None:
    expected_model, expected_revision, expected_dimensions, expected = _read_model_manifest(expected_path)
    if expected_model != MODEL_NAME or expected_revision != MODEL_REVISION or expected_dimensions != MODEL_DIMENSIONS:
        raise ConfigurationError("checked-in model manifest does not match service contract")
    local_manifest_path = model_dir / "manifest.json"
    local_model, local_revision, local_dimensions, local = _read_model_manifest(local_manifest_path)
    if (local_model, local_revision, local_dimensions, local) != (
        expected_model,
        expected_revision,
        expected_dimensions,
        expected,
    ):
        raise ConfigurationError("local model manifest does not match trusted contract")
    for relative, (expected_size, expected_digest) in expected.items():
        file_path = model_dir / Path(relative)
        try:
            metadata = file_path.lstat()
        except OSError as exc:
            raise ConfigurationError("model file is unavailable") from exc
        if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode) or metadata.st_size != expected_size:
            raise ConfigurationError("model file metadata mismatched")
        digest = hashlib.sha256()
        try:
            with file_path.open("rb") as stream:
                for block in iter(lambda: stream.read(1024 * 1024), b""):
                    digest.update(block)
        except OSError as exc:
            raise ConfigurationError("model file is unreadable") from exc
        if digest.hexdigest() != expected_digest:
            raise ConfigurationError("model file digest mismatched")


class EmbeddingEngine:
    """Local tokenizer and ONNX Runtime wrapper."""

    def __init__(self, model_dir: str | os.PathLike[str]) -> None:
        self.model_dir = Path(model_dir)
        _verify_model_manifest(self.model_dir)
        model_path = self.model_dir / "onnx" / "model.onnx"
        tokenizer_path = self.model_dir / "tokenizer.json"
        if not model_path.is_file() or model_path.is_symlink():
            raise ConfigurationError("local ONNX model file is unavailable")
        if not tokenizer_path.is_file() or tokenizer_path.is_symlink():
            raise ConfigurationError("local tokenizer file is unavailable")
        try:
            import numpy as np  # type: ignore[import-not-found]
            import onnxruntime as ort  # type: ignore[import-not-found]
            from tokenizers import Tokenizer  # type: ignore[import-not-found]
        except ImportError as exc:
            raise ConfigurationError("local inference runtime is unavailable") from exc

        self._np = np
        try:
            self._tokenizer = Tokenizer.from_file(str(tokenizer_path))
            options = ort.SessionOptions()
            options.intra_op_num_threads = 2
            options.inter_op_num_threads = 1
            options.execution_mode = ort.ExecutionMode.ORT_SEQUENTIAL
            self._session = ort.InferenceSession(
                str(model_path),
                sess_options=options,
                providers=["CPUExecutionProvider"],
            )
        except Exception as exc:  # do not expose runtime internals to clients
            raise ConfigurationError("local inference model could not be loaded") from exc
        self._special_prefix, self._special_suffix = _special_wrapper(self._tokenizer)
        self._prefixes = {
            # The trailing space is intentionally part of the complete input,
            # but some SentencePiece tokenizers merge that space with the
            # first ASCII token.  Keep only the stable ``query:``/``passage:``
            # token prefix here and obtain the remainder from the full
            # prefixed text in `_encode_content`.
            kind: tuple(self._tokenizer.encode(_kind_prefix(kind).rstrip(), add_special_tokens=False).ids)
            for kind in ("query", "passage")
        }
        # Validate the actual pinned tokenizer at startup.  In particular,
        # SentencePiece may merge a trailing prefix space with an ASCII first
        # word; serving a model with an unchecked boundary would silently
        # change the model-card input.
        for kind, sample in (
            ("query", "日本語の検索語"),
            ("query", "hello world"),
            ("passage", "合成本文"),
            ("passage", "hello world"),
        ):
            try:
                full_ids = self._tokenizer.encode(
                    _kind_prefix(kind) + sample,
                    add_special_tokens=False,
                ).ids
                split_prefixed_ids(full_ids, self._prefixes[kind])
            except Exception as exc:
                raise ConfigurationError("tokenizer prefix contract is invalid") from exc
        self.spec = ModelSpec()
        self._output_index = self._find_output_index()

    def _find_output_index(self) -> int:
        outputs = list(self._session.get_outputs())
        for index, output in enumerate(outputs):
            if output.name == "last_hidden_state":
                return index
        if not outputs:
            raise ConfigurationError("model has no output")
        return 0

    def _encode_content(self, kind: str, text: str) -> list[int]:
        try:
            # Encode the complete prefixed string first.  This preserves the
            # model-card input exactly and lets the boundary helper reject a
            # tokenizer that merges the prefix with the first content token.
            full_ids = self._tokenizer.encode(
                _kind_prefix(kind) + text,
                add_special_tokens=False,
            ).ids
            return split_prefixed_ids(full_ids, self._prefixes[kind])
        except Exception as exc:
            if isinstance(exc, ServiceError):
                raise
            if isinstance(exc, ConfigurationError):
                raise ServiceError(503, "embedding_tokenizer_mismatch", "The embedding tokenizer is unavailable.") from exc
            raise ServiceError(400, "invalid_embedding_text", "The embedding text is invalid.") from exc

    def _infer_chunk(self, chunk: TokenChunk) -> list[float]:
        ids = list(chunk.input_ids)
        np = self._np
        input_ids = np.asarray([ids], dtype=np.int64)
        attention_mask = np.ones((1, len(ids)), dtype=np.int64)
        token_type_ids = np.zeros((1, len(ids)), dtype=np.int64)
        try:
            output = self._session.run(
                None,
                {
                    "input_ids": input_ids,
                    "attention_mask": attention_mask,
                    "token_type_ids": token_type_ids,
                },
            )[self._output_index]
        except Exception as exc:
            raise ServiceError(503, "embedding_unavailable", "The embedding provider is unavailable.") from exc
        if getattr(output, "ndim", None) != 3 or output.shape[0] != 1 or output.shape[1] != len(ids):
            raise ServiceError(503, "embedding_unavailable", "The embedding provider is unavailable.")
        if output.shape[2] != self.spec.dimensions:
            raise ServiceError(503, "embedding_spec_mismatch", "The embedding model specification mismatched.")
        mask = attention_mask[0].astype(np.float32)
        pooled = (output[0] * mask[:, None]).sum(axis=0) / mask.sum()
        return _l2_normalize(pooled.tolist())

    def embed(self, kind: str, text: str) -> list[dict[str, Any]]:
        if not isinstance(kind, str) or kind not in {"query", "passage"}:
            raise _error(400, "invalid_embedding_kind", "The embedding kind is invalid.")
        if not isinstance(text, str):
            raise _error(400, "invalid_embedding_text", "The embedding text is invalid.")
        if not text.strip():
            raise _error(400, "empty_text", "The embedding text must not be empty.")
        content_ids = self._encode_content(kind, text)
        chunks = build_token_chunks(
            kind,
            content_ids,
            self._prefixes[kind],
            self._special_prefix,
            self._special_suffix,
        )
        vectors = []
        for chunk in chunks:
            vectors.append({"index": chunk.index, "vector": self._infer_chunk(chunk)})
        return vectors


def load_bearer_token(path: str | os.PathLike[str]) -> str:
    """Load a random bearer token from an off-repository 0600 file."""

    token_path = Path(path)
    try:
        metadata = token_path.lstat()
    except OSError as exc:
        raise ConfigurationError("bearer token file is unavailable") from exc
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
        raise ConfigurationError("bearer token file must be a regular file")
    if os.name == "posix" and stat.S_IMODE(metadata.st_mode) & 0o077:
        raise ConfigurationError("bearer token file permissions are too broad")
    try:
        raw = token_path.read_bytes()
    except OSError as exc:
        raise ConfigurationError("bearer token file is unreadable") from exc
    if raw.endswith(b"\n"):
        raw = raw[:-1]
        if raw.endswith(b"\r"):
            raw = raw[:-1]
    if not raw or len(raw) > MAX_BEARER_BYTES:
        raise ConfigurationError("bearer token has an invalid size")
    try:
        token = raw.decode("ascii")
    except UnicodeDecodeError as exc:
        raise ConfigurationError("bearer token is not ASCII") from exc
    if any(character.isspace() for character in token):
        raise ConfigurationError("bearer token contains whitespace")
    return token


def _send_connection_limit_response(request: socket.socket) -> None:
    """Reject an accepted socket without parsing or logging its request.

    This path runs before a request-handler thread is created, so it must not
    inspect a request target, headers, or body.  A bounded JSON response makes
    the overload condition explicit while the close prevents a client from
    keeping an uncounted connection alive.
    """

    request_id = _safe_request_id()
    body = json.dumps(
        {
            "error": {
                "code": "connection_limit",
                "message": "The embedding service is busy.",
                "request_id": request_id,
            }
        },
        separators=(",", ":"),
    ).encode("utf-8")
    response = (
        b"HTTP/1.1 503 Service Unavailable\r\n"
        b"Content-Type: application/json; charset=utf-8\r\n"
        + f"Content-Length: {len(body)}\r\n".encode("ascii")
        + b"Cache-Control: no-store\r\n"
        + f"X-Request-ID: {request_id}\r\n".encode("ascii")
        + b"Connection: close\r\n"
        + b"\r\n"
        + body
    )
    try:
        # The accept loop calls this before a handler thread exists.  A client
        # that never reads must not block acceptance of later sockets.
        request.settimeout(1.0)
        request.sendall(response)
    except OSError:
        pass
    finally:
        try:
            request.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        request.close()


class EmbeddingHTTPServer(ThreadingHTTPServer):
    daemon_threads = True
    # Allow an explicitly supervised stop/start to reclaim the loopback
    # listener while a just-closed connection is in TIME_WAIT.  This only
    # enables SO_REUSEADDR; SO_REUSEPORT is intentionally never enabled, so a
    # second process cannot share the service port with the running instance.
    allow_reuse_address = True
    allow_reuse_port = False
    request_queue_size = MAX_CONNECTIONS

    def __init__(
        self,
        token: str,
        engine: EmbeddingEngine,
        *,
        address: tuple[str, int] | None = None,
    ) -> None:
        super().__init__(address or (HOST, PORT), EmbeddingRequestHandler)
        self.token = token
        self.engine = engine
        # ``ThreadingMixIn`` otherwise creates one handler thread for every
        # accepted socket.  This semaphore is acquired before thread creation,
        # so the total number of active handler threads remains bounded even
        # when clients stop sending headers or bodies.
        self.connection_slots = threading.BoundedSemaphore(MAX_CONNECTIONS)
        self.inference_slots = threading.BoundedSemaphore(MAX_INFLIGHT)
        self.inference_pool = ThreadPoolExecutor(max_workers=MAX_INFLIGHT, thread_name_prefix="embedding")

    def process_request(self, request: socket.socket, client_address: Any) -> None:
        if not self.connection_slots.acquire(blocking=False):
            _send_connection_limit_response(request)
            return
        try:
            super().process_request(request, client_address)
        except BaseException:
            # If the mixin cannot create the worker thread, its worker finally
            # block will not run and the slot must be returned here.
            self.connection_slots.release()
            raise

    def process_request_thread(self, request: socket.socket, client_address: Any) -> None:
        try:
            super().process_request_thread(request, client_address)
        finally:
            self.connection_slots.release()

    def server_close(self) -> None:
        pool = getattr(self, "inference_pool", None)
        if pool is not None:
            pool.shutdown(wait=False, cancel_futures=True)
        super().server_close()


class EmbeddingRequestHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server: EmbeddingHTTPServer

    # BaseHTTPRequestHandler's default logger includes the request target.
    # Keep it silent so paths, query strings and accidental headers do not
    # become operational logs.
    def log_message(self, _format: str, *_args: Any) -> None:
        return

    def setup(self) -> None:
        super().setup()
        self.connection.settimeout(REQUEST_SOCKET_TIMEOUT_SECONDS)

    def _send_json(self, status: int, payload: dict[str, Any], request_id: str) -> None:
        try:
            body = json.dumps(payload, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8")
        except (TypeError, ValueError):
            status = 500
            body = b'{"error":{"code":"internal_error","message":"The embedding service failed.","request_id":"' + request_id.encode("ascii") + b'"}}'
        if len(body) > MAX_RESPONSE_BYTES:
            status = 500
            body = b'{"error":{"code":"internal_error","message":"The embedding response is too large.","request_id":"' + request_id.encode("ascii") + b'"}}'
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Request-ID", request_id)
            if self.close_connection:
                self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            return

    def _error_response(self, error: ServiceError, request_id: str) -> None:
        self._send_json(
            error.status,
            {"error": {"code": error.code, "message": error.message, "request_id": request_id}},
            request_id,
        )

    def _authorized(self, request_id: str) -> bool:
        authorization_values = self.headers.get_all("Authorization", [])
        header = authorization_values[0] if len(authorization_values) == 1 else None
        supplied = ""
        if header is not None and header.startswith("Bearer "):
            supplied = header[7:]
        try:
            supplied_bytes = supplied.encode("ascii")
            expected_bytes = self.server.token.encode("ascii")
        except UnicodeEncodeError:
            supplied_bytes = b""
            expected_bytes = b"__invalid_token_configuration__"
        if not supplied or len(supplied_bytes) > MAX_BEARER_BYTES or not hmac.compare_digest(
            supplied_bytes, expected_bytes
        ):
            self.close_connection = True
            self._error_response(
                _error(401, "authentication_required", "Authentication is required."),
                request_id,
            )
            return False
        return True

    def _content_length(self, request_id: str) -> int | None:
        if self.headers.get("Transfer-Encoding") is not None:
            self.close_connection = True
            self._error_response(
                _error(400, "invalid_request_framing", "The request framing is invalid."),
                request_id,
            )
            return None
        content_lengths = self.headers.get_all("Content-Length", [])
        if len(content_lengths) > 1:
            self.close_connection = True
            self._error_response(
                _error(400, "invalid_request_framing", "The request framing is invalid."),
                request_id,
            )
            return None
        raw = content_lengths[0] if content_lengths else None
        if raw is None:
            self.close_connection = True
            self._error_response(
                _error(411, "content_length_required", "Content-Length is required."),
                request_id,
            )
            return None
        try:
            if not raw.isascii() or not raw.isdigit():
                raise ValueError
            length = int(raw, 10)
        except ValueError:
            self.close_connection = True
            self._error_response(
                _error(400, "invalid_content_length", "The request is invalid."),
                request_id,
            )
            return None
        if length < 0:
            self.close_connection = True
            self._error_response(
                _error(400, "invalid_content_length", "The request is invalid."),
                request_id,
            )
            return None
        if length > MAX_REQUEST_BYTES:
            self.close_connection = True
            self._error_response(
                _error(413, "request_too_large", "The request body is too large."),
                request_id,
            )
            return None
        return length

    def _read_json(self, request_id: str) -> dict[str, Any] | None:
        length = self._content_length(request_id)
        if length is None:
            return None
        try:
            raw = self.rfile.read(length)
        except (TimeoutError, OSError):
            self.close_connection = True
            self._error_response(
                _error(408, "request_timeout", "The request timed out."),
                request_id,
            )
            return None
        if len(raw) != length:
            self.close_connection = True
            self._error_response(
                _error(400, "invalid_request_body", "The request body is invalid."),
                request_id,
            )
            return None
        try:
            value = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError, RecursionError):
            self._error_response(
                _error(400, "invalid_json", "The request body is invalid JSON."),
                request_id,
            )
            return None
        if not isinstance(value, dict):
            self._error_response(
                _error(400, "invalid_request_body", "The request body is invalid."),
                request_id,
            )
            return None
        return value

    def send_error(self, code: int, _message: str | None = None, _explain: str | None = None) -> None:
        # BaseHTTPRequestHandler otherwise emits an HTML body and logs the
        # parser's request details. Keep protocol errors in the same bounded
        # JSON envelope as application errors.
        status = 405 if code in {405, 501} else code
        wire_code = "method_not_allowed" if code in {405, 501} else "invalid_request"
        request_id = _safe_request_id()
        self.close_connection = True
        self._send_json(
            status,
            {
                "error": {
                    "code": wire_code,
                    "message": "The request is invalid." if status != 405 else "The HTTP method is not allowed.",
                    "request_id": request_id,
                }
            },
            request_id,
        )

    def do_GET(self) -> None:
        request_id = _safe_request_id()
        if not self._authorized(request_id):
            return
        if self.path != "/health":
            self.close_connection = True
            self._error_response(_error(404, "not_found", "The requested endpoint was not found."), request_id)
            return
        self._send_json(
            200,
            {"ok": True, "spec": self.server.engine.spec.as_json(), "request_id": request_id},
            request_id,
        )

    def do_POST(self) -> None:
        request_id = _safe_request_id()
        if not self._authorized(request_id):
            return
        if self.path != "/embed":
            self.close_connection = True
            self._error_response(_error(404, "not_found", "The requested endpoint was not found."), request_id)
            return
        value = self._read_json(request_id)
        if value is None:
            return
        kind = value.get("kind")
        text = value.get("text")
        if not isinstance(kind, str) or kind not in {"query", "passage"}:
            self._error_response(_error(400, "invalid_embedding_kind", "The embedding kind is invalid."), request_id)
            return
        if not isinstance(text, str):
            self._error_response(_error(400, "invalid_embedding_text", "The embedding text is invalid."), request_id)
            return

        if not self.server.inference_slots.acquire(timeout=INFERENCE_SLOT_WAIT_SECONDS):
            # A short bounded wait absorbs a small burst without creating an
            # unbounded queue.  Do not leave a client on a persistent
            # connection while the provider is saturated.
            self.close_connection = True
            self._error_response(_error(503, "embedding_busy", "The embedding service is busy."), request_id)
            return
        future = self.server.inference_pool.submit(self.server.engine.embed, kind, text)
        try:
            chunks = future.result(timeout=INFERENCE_TIMEOUT_SECONDS)
        except FutureTimeout:
            # Keep the slot occupied until the already-running inference has
            # actually stopped; otherwise repeated timeouts could exceed the
            # CPU/concurrency budget.
            future.add_done_callback(lambda _future: self.server.inference_slots.release())
            self._error_response(_error(504, "embedding_timeout", "The embedding service timed out."), request_id)
            return
        except ServiceError as error:
            self.server.inference_slots.release()
            self._error_response(error, request_id)
            return
        except Exception:
            self.server.inference_slots.release()
            self._error_response(_error(503, "embedding_unavailable", "The embedding provider is unavailable."), request_id)
            return
        else:
            self.server.inference_slots.release()
        self._send_json(
            200,
            {
                "spec": self.server.engine.spec.as_json(),
                "kind": kind,
                "chunks": chunks,
                "request_id": request_id,
            },
            request_id,
        )


def _parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Run the local SlackLogger embedding service.")
    parser.add_argument("--model-dir", default=DEFAULT_MODEL_DIR)
    parser.add_argument("--token-file", default=DEFAULT_TOKEN_FILE)
    return parser.parse_args()


def main() -> int:
    args = _parse_args()
    try:
        token = load_bearer_token(args.token_file)
        engine = EmbeddingEngine(args.model_dir)
        server = EmbeddingHTTPServer(token, engine)
    except ConfigurationError:
        # Keep startup failures terse and free of local paths/model/runtime
        # details.  The operator can inspect process exit status and service
        # supervision logs without receiving a request body or secret.
        return 78
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        return 0
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
