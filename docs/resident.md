# Resident setup, MCP and archive sources

## Platforms and installation

### Linux x86_64 release binary

Run `uname -m` to check for `x86_64`.

#### One-command user-local install

The repository provides [`install.sh`](../install.sh) to install the
[`v0.8.53` release](https://github.com/DKotsyuba/agent-memory/releases/tag/v0.8.53)
CLI into `~/.local/bin/agent-memory`:

```sh
curl -fsSL https://raw.githubusercontent.com/DKotsyuba/agent-memory/main/install.sh | bash
```

You can also download `install.sh` first, inspect it, and run `bash install.sh`.
The script:

- downloads [`agent-memory-0.8.53-linux-x86_64.tar.gz`](https://github.com/DKotsyuba/agent-memory/releases/download/v0.8.53/agent-memory-0.8.53-linux-x86_64.tar.gz) over HTTPS (`TLSv1.2+`) into a private temporary directory (`0700`) under `~/.local/bin`;
- verifies the pinned SHA-256 (`df06b33a0ea71c457fb1156b15e36a7ca69dcd6836d39895ff0b34f116e89825`) before extracting only `agent-memory-0.8.53-linux-x86_64/release/agent-memory-x86_64-unknown-linux-gnu`;
- installs only the CLI binary at `~/.local/bin/agent-memory` without `sudo`, without modifying shell profile files, credentials, or running services;
- refuses to overwrite symlinks or a different existing file at `~/.local/bin/agent-memory`, while allowing an identical executable retry to succeed;
- removes its temporary staging directory on exit.

#### Manual download and SHA-256 verification

To download, verify, and install the same release manually without running
`install.sh`:

```sh
(
  set -eu
  work=$(umask 077 && mktemp -d)
  trap 'rm -rf -- "$work"' EXIT
  cd "$work"
  archive=agent-memory-0.8.53-linux-x86_64.tar.gz
  member=agent-memory-0.8.53-linux-x86_64/release/agent-memory-x86_64-unknown-linux-gnu
  curl --disable -fsSL --proto '=https' --tlsv1.2 "https://github.com/DKotsyuba/agent-memory/releases/download/v0.8.53/$archive" -o "$archive"
  printf '%s  %s\n' df06b33a0ea71c457fb1156b15e36a7ca69dcd6836d39895ff0b34f116e89825 "$archive" | sha256sum -c -
  tar -xzf "$archive" --no-same-owner -- "$member"
  install -D -m 0755 "$member" "$HOME/.local/bin/agent-memory"
)
export PATH="$HOME/.local/bin:$PATH"
agent-memory --version
```

The `export PATH="$HOME/.local/bin:$PATH"` line applies only to the current
shell. To use `agent-memory` in future shells, add that line to your shell's
startup file, such as `~/.bashrc` for interactive Bash. An MCP client can
also use the absolute path to the executable. Verify the installed version
with `"$HOME/.local/bin/agent-memory" --version` (expect `agent-memory 0.8.53`).

### Build from source

Linux is the documented deployment and CI platform. To build the CLI from a
source checkout, use Git, the Rust toolchain pinned in
[`rust-toolchain.toml`](../rust-toolchain.toml), and a native C toolchain
for bundled SQLite and the Tree-sitter grammars.

```sh
cargo build --locked --release --bin agent-memory
export PATH="$PWD/target/release:$PATH"
agent-memory --version
```

On Linux with systemd, use the [user unit](../packaging/agent-memory.user.service)
for a private resident or the [system unit](../packaging/agent-memory.service)
for shared access. Adjust the binary and config paths to your installation.
See the [service config template](../packaging/config.toml).

macOS is untested by the repository CI. For a local trial, use Git, a C
toolchain such as Xcode Command Line Tools, and the same Rust build and local
index workflow. For a foreground resident trial use the `serve` command
below with explicit config and a private Unix socket path. The systemd units
are Linux-specific. Run-backed checkpoint verification and parts of
conversation collection and consolidation have Linux-specific code paths.
Use Linux for the documented shared deployment and archive runbooks.

## Configure the resident

The resident serves the project roots listed in the service TOML together with
the projects registered by `init`. Each project keeps its own config, SQLite
index, and archive in its private `.agent-memory/` directory. The resident
keeps vector data warm for concurrent reads and serializes refreshes within
each workspace.

```toml
[service]
workspaces = ["/srv/projects/atlas"]
register_roots = ["/srv/projects"]
refresh_seconds = 30
fetch_seconds = 300
# socket = "/run/agent-memory/memory.sock"
# state_dir = "/var/lib/agent-memory"
```

`register_roots` enables registration. It is empty by default, which disables
registration. A registered root must be an existing directory strictly inside
one of these prefixes, both canonicalized, and the request must name its
canonical path, so a symlink cannot lead outside. The caller's UID must be on
`allowed_uids` or be the service UID, and the caller must own the root or be
able to write it through its group or other permission bits. Registered and
listed roots must not contain each other. The resident persists registrations
in `registrations.json` (mode 0600) in its state directory. That is
`state_dir`, then `$STATE_DIRECTORY` from systemd, then
`$XDG_STATE_HOME/agent-memory`. It loads them at startup with the static
`workspaces`. A registration outside the current `register_roots` is kept but
not served. The socket methods `register` and `unregister` take a `root` and
are not exposed through MCP.

Each refresh reads only refs that are already fetched. `fetch_seconds` (default
300, `0` disables) makes the resident run `git fetch` for every member whose
`base` is a remote-tracking branch such as `origin/main`; a member on `HEAD` is
never fetched. A workspace can override the interval with `fetch_seconds` in its
`.agent-memory/config.toml`. A fetch updates only that member's
`refs/remotes/<remote>/<base>` ref, plus the remote's default branch when it
differs, and never touches a working tree, the index or a local branch. It runs
as the service user, so that user needs read access to the remote (for SSH, an
unencrypted key or agent in its environment; for HTTPS, a credential helper) and
write access to the repository's Git directory. Fetches never prompt: terminal
and askpass prompts are off and SSH runs with `BatchMode=yes`. Hooks and
maintenance are disabled, the repository's own `core.sshCommand` is ignored, a
fetch times out after 60 s, and only the `file`, `git`, `http`, `https` and `ssh`
protocols are allowed. At most four fetches run at once across workspaces, one
per repository, with a random delay of up to a tenth of the interval. A fetch
that moves a ref wakes an ordinary refresh. A repository the service user cannot
fetch (owned by another user, no usable key, unreachable remote) shows its error
in `status` and `memory_status` while refreshes continue from the refs it has:

```text
Fetch every 300s
  agent-run origin/main: updated 2m ago
  agent-mcp origin/main: failed 2m ago: fetch origin/main: exit status: 128: ...
```

```sh
agent-memory --service-config /path/to/service.toml serve
agent-memory --service-config /path/to/service.toml mcp
agent-memory --service-config /path/to/service.toml --workspace agent-mcp refresh
```

Configure `agent-memory mcp` as a stdio MCP server. The five read tools are
`memory_search`, `memory_show`, `memory_pack`, `memory_trace`, and
`memory_status`. Each accepts an optional `workspace`, `cwd`, or continuation
`cursor`. Workspace selection uses an explicit name first, then an unambiguous
MCP root or the caller's working directory. Supply the returned cursor with the
same arguments to continue (a reply with more pages ends in its own last line
`Next cursor: <value>`; pass the value as the
tool's `cursor`). A changed result can invalidate a cursor.
Every reply is compact templated text, errors included (`note_invalid: category: …`).
No `structuredContent` is sent: Claude Code shows it to the model instead of the text.
`agent-memory mcp --structured` adds it (the same data as before) for tools and tests
that parse it. A note write answers with one headline such as
`Added note-72 · decision · active · rev 1` and then only what the author must
act on (labels, anchors, warnings, similar notes). `memory_note_list` answers with
numbered lines like `1. note-63 task · in_progress · p1 · Title (updated 2026-12-10)`
and the continuation line. `memory_status` summarizes the state, last build,
contents, members, warnings and note counts.
Text replies stay within 8 KB.

`memory_search`, `memory_pack`, and `memory_trace` accept an optional
`scope` object, for example `{"repo":"agent-memory","path":"crates/**/*.rs"}`.
Use an exact workspace repository name, a case-sensitive path prefix or glob
relative to the repository root, or both. With both fields, the preference
applies where both match. A path prefix such as `src` also matches `src/api.rs`,
and `src/*.rs` matches only one level of files. Use `**` to match across
directories. Repository names are limited to 128 UTF-8 bytes and paths to 256.
Invalid scopes return an error. Relevant evidence and graph hops elsewhere
remain eligible. Repeat the same scope when using a continuation cursor.

`memory_show` defaults to focused evidence. Supply `query` to select relevant
lines. `full: true` shows the complete requested range as numbered lines page
by page, or searches all of it when `query` is present. An explicit reference
range always limits a full MCP show. Every mode lists at most three navigable
links, and `links: true` lists all links grouped by edge.
`memory_pack` defaults to 6 KiB, or 3 KiB for a single ref, and clamps larger
requests to the 8 KiB MCP ceiling. Explicit refs get first-page slots before
the remaining windows fill the page. `seen` takes refs with line ranges that
were already displayed and skips those lines. Coverage separates substantive
evidence (code, guards, declarations and constants) from a comment- or
import-only lexical match, and names refs already shown or lacking query
evidence. A short ref without evidence gets an exact read as the next step.
Window ranking prefers declarations, guards and constants to nearby comments.
Default packs excerpt unusually long lines. A budget above 6 KiB can continue
the full lines, and every window carries a ref for an exact read.
Copy decorated or bare refs from any tool. Pack headings include the exact
line range and work in show and trace.

MCP search answers in one page of about 3–4.5 KiB. Pass the whole question
and up to three `facets`, each a short subquery string or a
`{query, repo, symbol}` object. Facets are retrieved lexically in the same
snapshot while the question's embedding is in flight, and each reserves one
seed. Overlapping spans of one declaration and its older revisions collapse
into the current copy. The page reuses the pack window selector to show
numbered source lines for the best three distinct refs, or each facet's seed
and one more ref, within about 2.4 KiB of windows. It attaches the constants
and guard callees those lines verifiably use, and shows a typed path with its
call site only when the path connects two relevant facets. Otherwise a verified
cross-layer boundary remains as navigation. Related lines name a declaration
target. The footer lists the evidence already shown, names a facet that no
shown block covers with a targeted search, and suggests one pack of
outstanding refs with the shown spans as `seen`. When an excerpt was cut short, one line points at the nearby lines as
`memory_show <ref> full=true`. A facet `repo` that names no member repository
of the workspace gets one line `<repo> is not indexed in workspace <name>`
before the results.

The socket defaults to `$XDG_RUNTIME_DIR/agent-memory/memory.sock`. With no
runtime directory it uses the user's state directory. By default, the socket
and its directory are private. The version-one API uses a single
newline-delimited JSON request and reply per connection. For example,
`{"version":1,"selection":{"workspace":"agent-mcp"},"method":"status"}`
returns a result page or a safe error code.

For shared access, add these settings to the existing `[service]` section and keep
`workspaces` and `register_roots` set. Substitute the actual local account and group IDs.

```toml
socket_gid = 2000
socket_mode = 0o660
socket_uid = 2001
allowed_uids = [2001, 2002]
```

The system unit uses `RuntimeDirectoryMode=0750` and
`SupplementaryGroups=agent-run`. The resident sets the runtime directory
and socket group from `socket_gid`. Group membership permits a connection.
The kernel peer UID must also be on the allowlist. The service UID always has
access and retains exclusive access to refresh. Starting the semantic duplicate
check (`duplicate_check_start`) is reserved to the service UID and, optionally,
exactly one delegated UID, normally the Hub's operator:
`[service] duplicate_check_uid = 2002`. It must also be listed in `allowed_uids`;
unset (the default), no other peer may start a check. Any other allowed peer gets
`unauthorized` before the request touches any state, and still reads
`duplicate_check`. The service config must be
readable by clients. Keep the embedding key and all workspace state private.
MCP authenticates the resident using `socket_uid` when supplied or the owner
of a protected shared runtime directory. Shared callers select only listed or
registered workspaces and receive an unavailable error when the resident is down. The
service UID can fall back to in-process read-only access; every fallback reply starts with
`Read-only fallback: no agent-memory resident listens at <socket>; …`, and a note write
fails with the same reason instead of a bare refusal.

The MCP front end and the resident exchange their package versions (0.8.11 and later).
When they differ, every MCP reply, errors included, starts with one line naming the
outdated side, for example `agent-memory MCP is outdated (client 0.8.11, service 0.8.12):
restart the MCP server or the session`. A long-lived MCP process started before an
upgrade therefore says so instead of failing quietly. An MCP older than 0.8.11 cannot
compare versions; the resident adds the line to its note write replies. Within socket
protocol version 1, fields are only added where the receiver ignores unknown fields
(requests, method arguments and result pages); the response envelope never changes.

Periodic refresh reads each member's local base and its active branch HEADs (configured and discovered worktrees). It
reads already-fetched refs and relies on the operator or stack to update them. The
`refresh` command queues an immediate check, and `memory_status` reports its
latest result. A failed refresh preserves the earlier committed index. An
existing hybrid index requires the configured embedding credential to refresh.

### Example MCP calls

Register the stdio command `agent-memory mcp` in your MCP client. For a
client outside the project, pass the registered workspace name.

```text
memory_status {"workspace":"atlas"}
memory_search {"workspace":"atlas","query":"Where is CSV export validated?","facets":["request validation","CSV writer"]}
memory_show {"workspace":"atlas","ref":"atlas@HEAD:src/export.rs:20-45","full":true}
```

For `memory_show`, use the reference returned by your search.

## Resident memory

Readers share the decoded vectors for an index generation. After 30 seconds
without an evidence request a reader drops its search session and closes its
index connections. Status polling does not extend the deadline. The next
search can take longer while it loads the current vectors. This does not
regenerate the index or invalidate stored embeddings.

Each workspace caches up to 256 result pages within an estimated 16 MiB
budget. Each reader caches up to 8 MiB of source text. Larger results still
follow the normal response limits. Only one semantic duplicate check computes a
cache miss for a database and corpus at a time. A concurrent caller can
receive a busy response and retry without tying up another reader.

On Linux with glibc the resident asks the allocator to return unused heap
pages after large index and duplicate jobs and when a warm reader expires.
This is best effort. File-backed SQLite pages can still appear in RSS.
Other platforms use their normal allocator behavior.

## Run and Pool archives

Set `broker_socket` under `[run]` to enable conversation ingestion through
Run's read-only operator transcript API. The service account needs read access
to Run metadata and large verified answer artifacts. Memory archives the start brief,
orchestrator messages, agent prose, and digest-verified final answers.
It excludes tool traffic, runtime receipt wrappers, and benchmark runs.
Messages pass through credential redaction before SQLite or embedding.
Previously archived text remains available after Run retention expires.
Run's observer can return incomplete historical transcript rows. Memory
labels those excerpts as retained fragments and reports the coverage gap.

Agent Pool ingestion discovers pools when the observer can prove a seat
belongs to a Run lineage in the workspace. It uses public Run IDs, frozen
managed completion facts, previously verified seat bindings, and Run admission
metadata for the same Pool store. Opaque seats without any of that evidence
remain unlinked. The observer exposes a seat's Run agent only for pools that
are still open, and Run prunes old agent rows, so a pool that closed before
memory first saw its Run lineage cannot be linked automatically; list its ID
under `ids` to archive its records without lineage links. `status` shows the
Pool source line (reachable, pools seen, in scope, linked, and Run seat
admissions that did not match) so an empty link set is explained. The service
account needs a read grant on the observer socket. Set `peer_uid` when the
observer runs under a different UID.

```toml
[pool]
auto = true
socket = "/run/agent-pool/observer.sock"
excluded_ids = []
# peer_uid = 2003
```

With a Run broker configured, automatic Pool discovery is on by default.
Existing `ids` entries still allow explicit Pool selection. Memory archives
leader and member posts, proposals, votes, decisions and frozen completions.
Bridge messages are outside the source set. Run and Pool records and committed
read positions share the index transaction. `forget ID` and
`forget --pool ID` remove excluded archival text and prevent subsequent
collection. A source may retire conversation text without removing it.

Commits recorded in an indexed member's worktree reflog get `produced_by`
links when a unique Run work window matches the reflog time, including
commits made within 45 minutes after a worker finishes. The evidence includes
the observed worktree and branch, exact execution, commit author and time.
Topic and path matches can attach `discussed_in` edges to decision excerpts
from the same conversation. Attribution omits ambiguous windows and missing
reflogs. Use `search "Why was the shared memory socket opened to allowlisted UIDs?"`
to find a decision, then `show` its reference for linked commits and code.
Add `agent-memory` as a member repository and its historical worktree
prefix to `run.workdirs` in older family configs to cover this product's work.

## Release bundle

`cargo xtask package --out NEW_DIRECTORY` builds the version declared in Cargo.toml and verifies the
family bundle under `NEW_DIRECTORY/release/`. The outer directory contains the
user and system unit templates, service configuration, README, and changelog.
Use the [source documentation](index.md) for the full guides. The standalone
bundle copies the top-level README and changelog only.
A package from a modified worktree carries a `LOCAL-BUILD.txt` marker. Its
manifest identifies the base commit. The user unit runs from `~/.local/bin`
with `~/.config/agent-memory/config.toml`. Omit `service.socket`, `socket_gid`, `socket_mode`, `socket_uid`, and
`allowed_uids` in the user configuration for private access in the user runtime directory. The system template uses
`/usr/local/bin`, `/etc/agent-memory/config.toml`, and the service account configured in the unit. The embedding key stays in an external private file.
