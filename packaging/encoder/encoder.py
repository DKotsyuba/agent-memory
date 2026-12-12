"""Local-only multilingual E5 encoder. The system service provides one listening Unix socket."""
from concurrent.futures import ThreadPoolExecutor
import threading
import select
import hashlib
import json
import os
from pathlib import Path
import socket
import sys

import numpy as np
import onnxruntime as ort
from tokenizers import Tokenizer

MODEL = "multilingual-e5-small-q8-v1"
LIMIT = 4 * 1024 * 1024
CHECKSUMS = {
    "tokenizer.json": "0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39",
    "model_quantized.onnx": "f80102d3f2a1229f387d3c81909990d8945513e347b0eab049f7de3c6f98c193",
}


class Encoder:
    """Load verified data files without remote model code or network access."""

    def __init__(self, base: Path):
        for name, expected in CHECKSUMS.items():
            with (base / name).open("rb") as stream:
                if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
                    raise ValueError("unexpected encoder checksum")
        self.tokenizer = Tokenizer.from_file(str(base / "tokenizer.json"))
        opts = ort.SessionOptions()
        opts.intra_op_num_threads = 3
        opts.inter_op_num_threads = 1
        opts.add_session_config_entry("session.intra_op.allow_spinning", "0")
        self.session = ort.InferenceSession(str(base / "model_quantized.onnx"), opts,
                                            providers=["CPUExecutionProvider"])

    def encode(self, request, disconnected=lambda: False):
        """Pool masked token outputs, including later windows of long messages."""
        texts = request["texts"]
        kind = request["kind"]
        if (request["model"] != MODEL or kind not in ("passage", "query")
                or not isinstance(texts, list) or not 1 <= len(texts) <= 32):
            raise ValueError("invalid batch")
        vectors = np.zeros((len(texts), 384), dtype=np.float64)
        prefix = self.tokenizer.encode(kind + ": ", add_special_tokens=False).ids
        spans = []
        for i, text in enumerate(texts):
            if not isinstance(text, str) or not text.strip():
                raise ValueError("invalid text")
            ids = self.tokenizer.encode(text, add_special_tokens=False).ids
            for start in range(0, len(ids), 480):
                spans.append((i, [0, *prefix, *ids[start:start + 480], 2]))
        spans.sort(key=lambda pair: len(pair[1]))
        for pos in range(0, len(spans), 8):
            if disconnected():
                raise ConnectionAbortedError
            batch = spans[pos:pos + 8]
            tokens = np.ones((len(batch), len(batch[-1][1])), dtype=np.int64)
            mask = np.zeros_like(tokens)
            for i, (_, ids) in enumerate(batch):
                tokens[i, :len(ids)] = ids
                mask[i, :len(ids)] = 1
            hidden, = self.session.run(["last_hidden_state"], {
                "input_ids": tokens, "attention_mask": mask, "token_type_ids": np.zeros_like(tokens)})
            for i, (target, ids) in enumerate(batch):
                vectors[target] += hidden[i, :len(ids)].sum(axis=0)
        return (vectors / np.linalg.norm(vectors, axis=1, keepdims=True)).tolist()


def serve():
    """Only serve the systemd socket. Never log inputs or retain a request history."""
    if os.environ.get("LISTEN_PID") != str(os.getpid()) or os.environ.get("LISTEN_FDS") != "1":
        sys.exit("a systemd listening socket is required")
    model = Encoder(Path(__file__).parent)
    listener = socket.socket(fileno=3)
    slots = threading.BoundedSemaphore(4)

    def respond(connection):
        """Keep a slow indexing batch from blocking a query. Stop abandoned work."""
        try:
            with connection:
                connection.settimeout(8)
                with connection.makefile("rb") as stream:
                    data = stream.readline(LIMIT + 1)
                if len(data) > LIMIT or not data.endswith(b"\n"):
                    return
                def disconnected():
                    return bool(select.select([connection], [], [], 0)[0])
                reply = {"ok": True, "result": model.encode(json.loads(data), disconnected)}
                connection.sendall(json.dumps(reply, allow_nan=False).encode() + b"\n")
        except (OSError, KeyError, TypeError, ValueError, RuntimeError, RecursionError):
            pass
        finally:
            slots.release()

    with ThreadPoolExecutor(max_workers=4) as workers:
        while True:
            connection, _ = listener.accept()
            if slots.acquire(blocking=False):
                workers.submit(respond, connection)
            else:
                connection.close()


if __name__ == "__main__":
    serve()
