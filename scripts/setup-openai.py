#!/usr/bin/env python3
"""Configure OpenAI embeddings for this checkout and build its local index on macOS."""
import getpass
import http.client
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import warnings

CONFIG = """[embedding]
base_url = "https://api.openai.com/v1"
model = "text-embedding-3-small"
dimensions = 1536
api_key_file = "openai.key"
"""
EXPORT = 'export AGENT_MEMORY_CONFIG="$HOME/.config/agent-memory/config.toml"'


def check_key(key):
    # Use a fixed HTTPS host, without redirects or credentials in process arguments.
    connection = http.client.HTTPSConnection("api.openai.com", timeout=30)
    try:
        connection.request("POST", "/v1/embeddings", json.dumps({
            "model": "text-embedding-3-small", "input": "test"
        }), {"Authorization": "Bearer " + key, "Content-Type": "application/json"})
        response = connection.getresponse()
        if response.status != 200:
            raise SystemExit(f"OpenAI HTTP {response.status}. Check key, access and quota. Key not saved.")
        if not json.load(response).get("data"):
            raise SystemExit("No embedding returned. Key not saved.")
    finally:
        connection.close()


def main():
    if len(sys.argv) != 1:
        raise SystemExit("Run without arguments. Enter the key only at the hidden prompt.")
    os.umask(0o077)
    root = Path(__file__).resolve().parents[1]
    if not (root / ".git").exists():
        root = Path.cwd()
    if not (root / ".git").exists():
        raise SystemExit("Run from a Git checkout or use the script in the repository's scripts directory.")
    cli = shutil.which("agent-memory") or str(Path.home() / ".local/bin/agent-memory")
    subprocess.run([cli, "--version"], check=True)
    folder = Path.home() / ".config/agent-memory"
    config = folder / "config.toml"
    keyfile = folder / "openai.key"
    profile = Path(os.environ.get("ZDOTDIR") or Path.home()) / ".zshrc"
    if folder.is_symlink() or config.is_symlink() or keyfile.is_symlink():
        raise SystemExit("Refusing symlinks in the Agent Memory configuration.")
    if config.exists() and config.read_text() != CONFIG:
        raise SystemExit(f"Existing custom configuration preserved at {config}.")
    lines = profile.read_text().splitlines() if profile.exists() else []
    if EXPORT not in lines and any("AGENT_MEMORY_CONFIG=" in s.lstrip() and
                                   not s.lstrip().startswith("#") for s in lines):
        raise SystemExit(f"Existing AGENT_MEMORY_CONFIG setting preserved in {profile}.")
    print(f"Project: {root}\nThis sends redacted indexing inputs to OpenAI. API charges may apply.")
    if keyfile.exists():
        print(f"A valid new key will replace {keyfile}.")
    warnings.simplefilter("error", getpass.GetPassWarning)
    key = getpass.getpass("OpenAI API key (hidden): ").strip()
    if not key or not key.isascii() or not key.isprintable() or " " in key or len(key) > 4096:
        raise SystemExit("Invalid key format. Nothing saved.")
    check_key(key)
    folder.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(mode="w", dir=folder, delete=False) as tmp:
        tmp.write(key + "\n")
    os.replace(tmp.name, keyfile)
    if not config.exists():
        with config.open("x") as stream:
            stream.write(CONFIG)
    if EXPORT not in lines:
        with profile.open("a") as stream:
            stream.write("\n" + EXPORT + "\n")
    os.environ["AGENT_MEMORY_CONFIG"] = str(config)
    subprocess.run([cli, "init", "--local", "--embeddings", "on"], cwd=root, check=True)
    report = json.loads(subprocess.check_output([cli, "build", "--json"], cwd=root))
    count = report["embedded_chunks"]
    if not count or report["embedding_provider"]["base_url"] != "https://api.openai.com/v1":
        raise SystemExit("OpenAI vectors not confirmed. Check workspace overrides and build diagnostics.")
    print(f"Indexed {count} chunks with OpenAI embeddings. Open a new zsh terminal for future commands.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, http.client.HTTPException, subprocess.CalledProcessError,
            getpass.GetPassWarning, EOFError, ValueError) as exc:
        raise SystemExit(f"Setup failed ({type(exc).__name__}). Check terminal, network and CLI settings.")
    except KeyboardInterrupt:
        raise SystemExit("Cancelled.")
