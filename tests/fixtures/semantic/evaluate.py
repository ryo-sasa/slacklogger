#!/usr/bin/env python3
"""Measure the local embedding service on the synthetic Japanese fixture.

The passage score is the cosine similarity between the query vector and the
L2-normalized mean of all passage-chunk vectors.  This is an evaluation
aggregation only; production storage may persist each ordered chunk separately.
"""

from __future__ import annotations

import argparse
import ipaddress
import json
import math
import os
import stat
import sys
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


ROOT = Path(__file__).resolve().parents[3]
DEFAULT_URL = "http://127.0.0.1:8091"
DEFAULT_TOKEN_FILE = "/srv/slacklogger/dev/secrets/embedding.token"
MAX_RESPONSE_BYTES = 8 * 1024 * 1024
DIMENSIONS = 384


class EvaluationError(RuntimeError):
    pass


class RejectRedirects(HTTPRedirectHandler):
    def redirect_request(self, *_args, **_kwargs):  # type: ignore[no-untyped-def]
        raise EvaluationError("redirect rejected")


def load_token(path: str) -> str:
    token_path = Path(path)
    metadata = token_path.lstat()
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
        raise EvaluationError("token file is not a regular file")
    if os.name == "posix" and stat.S_IMODE(metadata.st_mode) & 0o077:
        raise EvaluationError("token file permissions are too broad")
    raw = token_path.read_bytes()
    if raw.endswith(b"\n"):
        raw = raw[:-1]
        if raw.endswith(b"\r"):
            raw = raw[:-1]
    token = raw.decode("ascii")
    if not token or len(token) > 4096 or any(character.isspace() for character in token):
        raise EvaluationError("token is invalid")
    return token


def validate_url(raw: str) -> str:
    parsed = urlsplit(raw)
    if parsed.scheme != "http" or parsed.username or parsed.password or parsed.query or parsed.fragment:
        raise EvaluationError("evaluation URL must be plain HTTP loopback")
    if not parsed.hostname:
        raise EvaluationError("evaluation URL has no host")
    try:
        address = ipaddress.ip_address(parsed.hostname)
    except ValueError as exc:
        raise EvaluationError("evaluation URL host must be numeric loopback") from exc
    if not address.is_loopback:
        raise EvaluationError("evaluation URL host must be loopback")
    return raw.rstrip("/") + "/embed"


def post_embed(opener, endpoint: str, token: str, kind: str, text: str) -> dict:
    payload = json.dumps({"kind": kind, "text": text}, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    request = Request(
        endpoint,
        data=payload,
        headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
        method="POST",
    )
    try:
        with opener.open(request, timeout=20) as response:
            body = response.read(MAX_RESPONSE_BYTES + 1)
            if len(body) > MAX_RESPONSE_BYTES:
                raise EvaluationError("embedding response too large")
    except HTTPError as exc:
        raise EvaluationError(f"embedding request returned HTTP {exc.code}") from None
    except URLError as exc:
        raise EvaluationError("embedding service is unavailable") from exc
    try:
        result = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise EvaluationError("embedding response is invalid JSON") from exc
    if not isinstance(result, dict):
        raise EvaluationError("embedding response is not an object")
    return result


def normalize(vector: list[float]) -> list[float]:
    if len(vector) != DIMENSIONS or any(not math.isfinite(value) for value in vector):
        raise EvaluationError("embedding dimension or finite-value check failed")
    norm = math.sqrt(sum(value * value for value in vector))
    if not math.isfinite(norm) or norm <= 0:
        raise EvaluationError("embedding norm check failed")
    return [value / norm for value in vector]


def decode_vector(result: dict, expected_kind: str) -> list[float]:
    spec = result.get("spec")
    if not isinstance(spec, dict) or spec.get("dimensions") != DIMENSIONS or spec.get("is_fake") is not False or spec.get("unit") != "l2":
        raise EvaluationError("embedding model specification mismatch")
    if result.get("kind") != expected_kind:
        raise EvaluationError("embedding kind mismatch")
    chunks = result.get("chunks")
    if not isinstance(chunks, list) or not chunks:
        raise EvaluationError("embedding chunks missing")
    vectors: list[list[float]] = []
    for index, chunk in enumerate(chunks):
        if not isinstance(chunk, dict) or chunk.get("index") != index or not isinstance(chunk.get("vector"), list):
            raise EvaluationError("embedding chunk ordering mismatch")
        vectors.append(normalize([float(value) for value in chunk["vector"]]))
    if expected_kind == "query" and len(vectors) != 1:
        raise EvaluationError("query unexpectedly returned multiple chunks")
    if len(vectors) == 1:
        return vectors[0]
    mean = [sum(vector[index] for vector in vectors) / len(vectors) for index in range(DIMENSIONS)]
    return normalize(mean)


def dot(left: list[float], right: list[float]) -> float:
    return sum(a * b for a, b in zip(left, right, strict=True))


def run(url: str, token_file: str, messages_path: Path, queries_path: Path, top_k: int) -> dict:
    endpoint = validate_url(url)
    token = load_token(token_file)
    messages = json.loads(messages_path.read_text(encoding="utf-8"))
    queries = json.loads(queries_path.read_text(encoding="utf-8"))
    if not isinstance(messages, list) or not isinstance(queries, list) or not messages or not queries:
        raise EvaluationError("fixture must contain messages and queries")
    opener = build_opener(ProxyHandler({}), RejectRedirects())
    passage_vectors: dict[str, list[float]] = {}
    for message in messages:
        if not isinstance(message, dict) or not isinstance(message.get("id"), str) or not isinstance(message.get("text"), str):
            raise EvaluationError("invalid message fixture")
        result = post_embed(opener, endpoint, token, "passage", message["text"])
        passage_vectors[message["id"]] = decode_vector(result, "passage")

    rows = []
    reciprocal_ranks = []
    hits = 0
    for query in queries:
        if not isinstance(query, dict) or not isinstance(query.get("id"), str) or not isinstance(query.get("text"), str):
            raise EvaluationError("invalid query fixture")
        expected = query.get("expected_ids")
        if not isinstance(expected, list) or not all(isinstance(value, str) for value in expected):
            raise EvaluationError("invalid expected IDs")
        query_vector = decode_vector(post_embed(opener, endpoint, token, "query", query["text"]), "query")
        ranked = sorted(
            ((message_id, dot(query_vector, vector)) for message_id, vector in passage_vectors.items()),
            key=lambda item: (-item[1], item[0]),
        )
        top = ranked[:top_k]
        top_ids = [message_id for message_id, _score in top]
        rank = next((index + 1 for index, message_id in enumerate(top_ids) if message_id in expected), None)
        if rank is not None:
            reciprocal_ranks.append(1.0 / rank)
        hits += int(any(message_id in expected for message_id in top_ids))
        rows.append(
            {
                "query_id": query["id"],
                "expected_ids": expected,
                "top_ids": top_ids,
                "top_scores": [round(score, 6) for _message_id, score in top],
                "first_expected_rank": rank,
            }
        )
    return {
        "messages": len(messages),
        "queries": len(queries),
        "top_k": top_k,
        "hit_rate": hits / len(queries),
        "mrr": sum(reciprocal_ranks) / len(queries),
        "results": rows,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", default=DEFAULT_URL)
    parser.add_argument("--token-file", default=DEFAULT_TOKEN_FILE)
    parser.add_argument("--messages", type=Path, default=Path(__file__).with_name("messages.json"))
    parser.add_argument("--queries", type=Path, default=Path(__file__).with_name("queries.json"))
    parser.add_argument("--top-k", type=int, default=5)
    args = parser.parse_args()
    if args.top_k <= 0:
        parser.error("--top-k must be positive")
    try:
        report = run(args.url, args.token_file, args.messages, args.queries, args.top_k)
    except (EvaluationError, OSError, ValueError) as exc:
        print(f"evaluation failed: {exc}", file=sys.stderr)
        return 2
    print(json.dumps(report, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
