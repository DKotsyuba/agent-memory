# Offline conversation encoder

The optional Linux service uses CPU ONNX Runtime with the
[quantized multilingual E5 small model](https://huggingface.co/Xenova/multilingual-e5-small/tree/761b726dd34fb83930e26aab4e9ac3899aa1fa78)
derived from [multilingual-e5-small](https://huggingface.co/intfloat/multilingual-e5-small).
Weights are not bundled. Review the upstream licenses and the dependency lock
before provisioning.

Use a root-controlled CPython 3.14 environment at
`/opt/agent-memory-encoder/venv` and install the locked requirements with
`--require-hashes --only-binary=:all:`. Install `encoder.py`, `tokenizer.json`
and `onnx/model_quantized.onnx` together under `/opt/agent-memory-encoder`
using their basenames. Keep all files root-owned, readable by the service,
and not writable by other users. Startup verifies both model hashes.

Install both units in the system unit directory. The archive must be in the
private `memory-archive` group. Enable and start the socket unit. Only the
socket activation process needs to own the socket as root. The model runs
under a dynamic unprivileged user without external network access.

Add this table to the archive server TOML and restart the archive:

```toml
[embedding]
base_url = "unix:///run/agent-memory-encoder/encoder.sock"
host = "localhost"
model = "multilingual-e5-small-q8-v1"
dimensions = 384
```

Removing the table disables encoding and search. Use the authorized
`clear_vectors` operation to purge persisted vectors after disabling indexing.
