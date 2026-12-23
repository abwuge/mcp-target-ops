# Target Ops

**A policy-gated MCP control plane for local and SSH hosts.**

**English** · [简体中文](README.zh-CN.md)

Target Ops is a self-contained Rust server that lets MCP clients run commands,
manage files, stream background jobs, and open persistent terminals on the
local machine or configured SSH hosts. Every target has its own permissions,
filesystem roots, timeouts, and output limits.

It can run over stdio for local clients or HTTP for remote MCP clients and
ChatGPT. HTTP mode also includes OAuth and ChatGPT file import/export metadata.

> [!CAUTION]
> Target Ops can execute commands and modify files. Keep the local target
> disabled unless it is required, use low-privilege SSH accounts, restrict
> `allowed_roots`, require explicit targets for writes, and never expose HTTP
> mode without authentication and HTTPS.

## MCP protocol

Target Ops supports **MCP 2026-07-28** over both stdio and Streamable HTTP.
Modern clients may call `server/discover`, `tools/list`, or `tools/call`
directly: no `initialize` handshake or protocol session is required.
Modern requests carry protocol version and client capabilities in `params._meta`;
HTTP callers must also provide matching `MCP-Protocol-Version`,
`Mcp-Method`, and (for `tools/call`) `Mcp-Name` headers.
Modern responses include `resultType: "complete"`, with cache hints for
discovery and tool listings. Durable jobs and terminals use explicit IDs rather
than protocol sessions. Existing MCP 2025-06-18 clients can still use the
legacy initialization exchange.

Run `cargo build --locked && python3 tests/mcp_http_smoke.py` to check both
protocol eras on an isolated localhost HTTP instance.

Modern discovery advertises a five-minute private cache hint; the tool
catalog advertises a one-minute private cache hint. Static response bodies are
also memoized per server process, so a short-lived client does not force another
schema construction. The client decides whether to reuse connections or honor
cache hints; the server cannot force it.

## Highlights

- One interface for local and SSH targets: 24 tools
- Persistent OpenSSH workers for remote file operations
- Foreground commands plus cancellable background jobs with live incremental output
- Persistent PTY terminals with live resize support
- Atomic file writes, exact edits, deletion previews, SHA-256 compare-and-swap,
  validated multi-file patches with rollback, and centrally managed expiring file backups
- File-backed secret injection without placing secret values in MCP arguments
- ChatGPT and connector file import/export with bounded transfer sizes
- Allowlisted downstream Streamable HTTP MCP gateway
- Stdio and HTTP transports, static bearer authentication, OAuth 2.0 with PKCE,
  and persistent rotating refresh tokens

## Architecture

```text
MCP / ChatGPT client
        │
        ├── stdio ─────────────────────────────┐
        └── HTTP + bearer or OAuth ────────────┤
                                               ▼
                                           MCP layer
                                               │
                              target resolution and policy checks
                                               │
                   ┌───────────────────────────┴───────────────────────────┐
                   ▼                                                       ▼
             local process                                          OpenSSH worker
         commands / files / PTY                                commands / files / PTY

Configured downstream MCP servers are reached through a separate allowlisted
Streamable HTTP gateway; callers cannot provide arbitrary endpoint URLs.
```

Target resolution follows this order:

1. An explicit `target` argument
2. The process-scoped target selected by `target_select`
3. `server.default_target`

A default target is only a fallback; it is not reported as the active target.
When `require_explicit_target_for_write = true`, active and default targets are
not sufficient for a file mutation—the caller must pass `target` explicitly.

### Architectural boundaries

The refactor deliberately keeps four top-level boundaries because they match
the system's security and dependency model:

- `core` owns configuration invariants, target identity, policy, OAuth state,
  and process-scoped registries. It does not know HTTP routes or remote shell
  syntax.
- `protocol` translates MCP, HTTP, and OAuth requests into the existing
  operation layer. Routing, authorization-page rendering, form decoding, and
  response generation are separate modules.
- `tooling` owns operation semantics and performs target/policy checks before
  reaching a backend. Request/response types and multi-file patch parsing are
  separated from the file-operation implementation.
- `transport` owns OpenSSH process behavior. Persistent worker lifecycle and
  the POSIX remote-file protocol are isolated behind the SSH facade.

The server intentionally remains a small blocking Rust service backed by the
system OpenSSH client. Its workload is bounded operator actions rather than
high-volume web traffic; introducing an async runtime, a generic backend trait
hierarchy, or remote language runtimes would add complexity without improving
the current trust boundary. A future native SSH/SFTP implementation can replace
`transport/ssh` without changing MCP tools or policy semantics.

## Requirements

- Rust stable, including `rustfmt` and `clippy`, when building from source
- The system `ssh` and `scp` executables for SSH targets; `rsync` is used
  preferentially for cross-target file transfers when available
- A POSIX-compatible remote shell and common tools such as `cat`, `mktemp`,
  `mv`, `rm`, `chmod`, `mkdir`, and `stat`
- An HTTPS reverse proxy for remotely exposed HTTP deployments

The repository pins the stable toolchain and required components in
[`rust-toolchain.toml`](rust-toolchain.toml).

## Quick start

### 1. Build

```bash
git clone git@github.com:abwuge/mcp-target-ops.git
cd mcp-target-ops
cargo build --locked --release
```

The binary is written to `target/release/mcp-target-ops`.

### 2. Configure

A separate installer or bootstrap file is not required. On first startup, the single binary creates `~/.config/mcp-target-ops/config.toml` (or the path selected by `MCP_TARGET_OPS_CONFIG` / `--config`) from its built-in template with mode `0600` on Unix. You can also start from the fully annotated example:

```bash
mkdir -p ~/.config/mcp-target-ops
cp examples/config.toml ~/.config/mcp-target-ops/config.toml
```

A minimal SSH target looks like this:

```toml
[server]
default_target = "ssh:dev"

[targets.dev]
kind = "ssh"
host = "dev.example.com"
user = "ubuntu"
identity_file = "/home/me/.ssh/id_ed25519"
extra_args = ["-o", "BatchMode=yes"]

[targets.dev.policy]
allow_exec = true
allow_terminal = true
allow_file_read = true
allow_file_write = true
allow_select_active = true
require_explicit_target_for_write = true
allowed_roots = ["/home/ubuntu/app", "/tmp"]
default_timeout_ms = 30000
max_output_bytes = 200000
```

The section `[targets.dev]` creates the external target ID `ssh:dev`.
`[targets.local]` is reserved for the single local target.

### 3. Run

Stdio is the default transport:

```bash
./target/release/mcp-target-ops \
  --config ~/.config/mcp-target-ops/config.toml
```

For HTTP:

```bash
./target/release/mcp-target-ops \
  --config ~/.config/mcp-target-ops/config.toml \
  --http 127.0.0.1:8765
```

A generic stdio MCP client configuration is:

```json
{
  "mcpServers": {
    "target-ops": {
      "command": "/absolute/path/to/mcp-target-ops",
      "args": [
        "--config",
        "/absolute/path/to/config.toml"
      ]
    }
  }
}
```

Client configuration formats vary; use absolute paths when the client starts
servers outside your interactive shell environment.

## CLI

```text
mcp-target-ops [--config PATH] [--http ADDR]
```

| Option | Meaning |
| --- | --- |
| `-c`, `--config PATH`, `--config=PATH` | TOML configuration path |
| `--http ADDR` | Listen over HTTP instead of stdio |
| `-V`, `--version` | Print the package version |
| `-h`, `--help` | Print usage information |

Without `--config`, Target Ops uses `MCP_TARGET_OPS_CONFIG` when set, otherwise `~/.config/mcp-target-ops/config.toml`. If that selected file does not exist, Target Ops creates it from the built-in deny-by-default template before starting.

## Configuration

The complete annotated example is [`examples/config.toml`](examples/config.toml).

### Configuration lifecycle

At every startup, Target Ops parses the existing TOML, merges any fields newly introduced by the current binary, validates the merged configuration, and then rewrites the document. Existing values, comments, custom targets, and unknown compatibility fields are preserved; newly introduced defaults become visible and editable immediately after an upgrade. Environment-backed secrets are deliberately not materialized into the TOML during this rewrite.

Set the following to keep the file unchanged on disk. Missing fields still receive the current built-in defaults in memory:

```toml
[config]
rewrite_on_start = false
```

Process-wide runtime behavior lives under `[runtime]`:

| Key | Default | Purpose |
| --- | ---: | --- |
| `max_retained_jobs` | `128` | In-memory background job entries retained by the process |
| `exec_auto_background_after_ms` | `5000` | Promote an adaptive `exec` to a background job after this foreground window |
| `stream_default_max_bytes` | `65536` | Default incremental stream/read chunk bound |
| `stream_max_bytes` | `524288` | Maximum incremental stream/read chunk bound |
| `job_wait_default_timeout_ms` | `60000` | Default server-side `job(action="wait")` window |
| `job_wait_max_timeout_ms` | `120000` | Maximum server-side `job(action="wait")` window |
| `file_transfer_default_max_bytes` | `26214400` | Default `file_import` / `file_export` transfer limit |
| `file_export_link_ttl_secs` | `600` | Default link lifetime; hard maximum is 86400 seconds |
| `file_export_link_single_use` | `false` | Consume a link after the first successful GET; disabled by default to tolerate prefetching |
| `file_download_timeout_ms` | `30000` | Default HTTPS connector-file download timeout |
| `file_backup_default_ttl_secs` | `86400` | Default managed rollback-snapshot lifetime (24 hours) |
| `file_backup_max_ttl_secs` | `2592000` | Maximum requested backup lifetime (30 days hard ceiling) |
| `file_backup_cleanup_interval_secs` | `60` | Background cleanup interval; normal tool traffic also performs throttled cleanup |
| `file_backup_max_file_bytes` | `104857600` | Maximum size of one managed backup |
| `file_backup_store_max_bytes` | `1073741824` | Total managed-backup disk budget; oldest snapshots are evicted first |
| `file_backup_max_entries` | `1024` | Maximum retained snapshot count; also bounds empty/tiny-file backup metadata |
| `terminal_default_rows` | `30` | Default PTY rows |
| `terminal_default_cols` | `120` | Default PTY columns |

Safety/protocol ceilings such as the 100 MiB absolute file-transfer maximum remain compiled hard limits rather than ordinary configuration knobs.

### Server settings

| Key | Default | Purpose |
| --- | --- | --- |
| `name` | `mcp-target-ops` | Name advertised to clients |
| `version` | Package version | Version advertised to clients |
| `default_target` | None | Fallback target ID when no explicit or active target exists |
| `terminal_ring_buffer_bytes` | `524288` | Retained output per terminal session |
| `runtime_dir` | System temp directory + `mcp-target-ops` | Runtime directory created at startup |
| `http_bearer_token` | None | Static bearer token for protected HTTP routes |
| `public_base_url` | None | Exact external HTTPS origin used in OAuth metadata, export links |
| `oauth_enabled` | `false` | Enable the embedded OAuth authorization server |
| `oauth_authorization_password` | None | Optional password gate on the authorization page |
| `oauth_scopes` | `["mcp:tools"]` | Scopes advertised and validated by OAuth |
| `oauth_allow_dynamic_client_registration` | `true` | Enable `/oauth/register` |
| `oauth_authorization_code_ttl_secs` | `600` | Authorization-code lifetime |
| `oauth_access_token_ttl_secs` | `3600` | Access-token lifetime |
| `oauth_refresh_token_ttl_secs` | `2592000` | Refresh-token lifetime |
| `oauth_state_file` | `~/.config/mcp-target-ops/oauth-state.json` | Persistent OAuth clients and tokens |

Deployment-specific values can be supplied by environment variables:

| Variable | Purpose |
| --- | --- |
| `MCP_TARGET_OPS_CONFIG` | Default configuration path |
| `MCP_TARGET_OPS_HTTP_TOKEN` | Static HTTP bearer token |
| `MCP_TARGET_OPS_OAUTH` | Enable OAuth with `1`, `true`, `yes`, or `on` |
| `MCP_TARGET_OPS_PUBLIC_BASE_URL` | External HTTPS origin, without a trailing slash |
| `MCP_TARGET_OPS_OAUTH_PASSWORD` | Authorization-page password |
| `MCP_TARGET_OPS_OAUTH_SCOPES` | Space-separated OAuth scopes |
| `MCP_TARGET_OPS_OAUTH_STATE_FILE` | OAuth state-file path |

### Targets

The local target must be configured as `[targets.local]` with `kind = "local"`.
It is disabled by default. Every other target must use `kind = "ssh"`; a section
named `[targets.<name>]` is exposed as `ssh:<name>`.

Local target fields:

| Key | Purpose |
| --- | --- |
| `enabled` | Make the local target available |
| `shell` | Optional shell program used for commands and terminals |
| `policy` | Per-target permission and limit table |

SSH target fields:

| Key | Purpose |
| --- | --- |
| `enabled` | Make the SSH target available |
| `host` | SSH hostname or address |
| `port` | SSH port, default `22` |
| `user` | Optional SSH username |
| `identity_file` | Optional private-key path passed to OpenSSH |
| `control_master` | Reuse one OpenSSH transport across commands, jobs, terminals, and file workers; default `true` |
| `control_persist_secs` | Keep an idle shared ControlMaster alive for reuse; default `1800` seconds |
| `extra_args` | Additional OpenSSH arguments, such as `BatchMode=yes` |
| `shell` | Optional remote shell program |
| `policy` | Per-target permission and limit table |

OpenSSH remains responsible for host-key verification, agents, jump hosts,
Kerberos, and other client behavior. Put those settings in your normal SSH
configuration or in carefully reviewed `extra_args`.

### Target policy

All capabilities are denied unless explicitly enabled.

| Key | Default | Purpose |
| --- | --- | --- |
| `allow_exec` | `false` | Permit foreground and background commands |
| `allow_terminal` | `false` | Permit persistent PTY sessions |
| `allow_file_read` | `false` | Permit file and directory reads |
| `allow_file_write` | `false` | Permit mutations, imports, moves, chmod, and mkdir |
| `allow_select_active` | `false` | Permit `target_select` for this target |
| `require_explicit_target_for_write` | `true` | Reject mutations resolved through active/default target state |
| `allowed_roots` | Empty | Absolute path roots available to file tools |
| `default_timeout_ms` | `30000` | Default command and remote-operation timeout |
| `max_output_bytes` | `200000` | Default command output bound |

An empty `allowed_roots` list refuses all file access even when file read or
write permission is enabled.

### Downstream MCP gateway

Target Ops can initialize and call explicitly configured Streamable HTTP MCP
servers. The preferred layout keeps endpoint credentials in a dedicated
mode-`0600` file:

```toml
# ~/.config/mcp-target-ops/config.toml
[mcp_servers.memory]
enabled = true
description = "Search personal memories and notes"
config_file = "/home/me/.config/mcp-target-ops/mcp/memory.toml"
timeout_ms = 20000
max_response_bytes = 1048576
```

```toml
# ~/.config/mcp-target-ops/mcp/memory.toml
url = "https://memory.example.com/mcp"

[headers]
Authorization = "Bearer replace-me"
```

On Unix, credential files readable by group or others are rejected. Redirects
are disabled, so headers are never forwarded to a redirect destination.
`mcp_server_list` returns safe metadata only; URLs and secret values are not
exposed. Inline URLs and file-backed URL/header references remain available for
advanced deployments; see the example configuration.

At connection time, `initialize.instructions` lists **enabled** downstream MCP
servers and their optional `description` fields. The schemas of `mcp_tools_list`
and `mcp_tool_call` also enumerate those enabled server names, so clients that
do not forward initialization instructions can still show the inventory without
a tool call. Descriptions are administrator-supplied, single-line summaries (up
to 200 characters). Discovery does not contact downstream endpoints; full tool
schemas are fetched only when `mcp_tools_list(server)` is called. Disabled
servers are not advertised or callable. The top-level tool count stays at 24.

The inventory is derived from the configuration loaded at process startup.
After adding, disabling, or renaming a server, restart Target Ops and refresh
the MCP tool list in the client (or reconnect if the client caches metadata).
No live `tools/list_changed` notification is emitted.

## Tool catalog

Target Ops publishes 24 tools.

| Area | Tools |
| --- | --- |
| Server | `server_info` |
| Targets | `target_list`, `target_current`, `target_select`, `target_connect`, `target_disconnect` |
| Downstream MCP | `mcp_server_list`, `mcp_tools_list`, `mcp_tool_call` |
| Commands and jobs | `exec`, `job` |
| Files and directories | `read`, `file_edit`, `write`, `file_delete`, `file_import`, `file_export`, `file_transfer`, `file_backup`, `file_restore` |
| Terminals | `terminal_open`, `terminal_send`, `terminal_read`, `terminal_close` |

Every tool declares an object `outputSchema`, returns successful data through
`structuredContent`, and includes standard MCP annotations. When OAuth is
enabled, tool descriptors also advertise the configured OAuth scopes.

### Commands and background jobs

The 24 advertised MCP tools include **two process interfaces**:

- `exec`: `command` for one shell command, or `commands` (1–32 strings or detailed objects)
  for independent commands. `mode=sequential|parallel` controls batch scheduling.
  `yield_time_ms` is the foreground wait window; a longer operation is returned
  as a job or batch group, not killed. `timeout_ms` is the actual process deadline
  (applied per command for batches). Default foreground wait comes from
  `runtime.exec_auto_background_after_ms`. Batch groups preserve child indices,
  independent errors, and allow cancellation.
- `job`: pass the `job_id` returned by `exec` and
  `action=status|read|wait|cancel`. `read` is the default; `wait` uses
  the optional `wait_ms`, bounded by the configured maximum. Single jobs
  retain incremental output sequence cursors. Batch groups report per-item
  progress and output while running.

Job ownership follows the authenticated OAuth authorization grant (or a static
bearer credential), not the transient MCP session. Reconnecting or refreshing
an OAuth access token does not lose access to that grant's in-memory jobs.
Other grants cannot query those jobs, and `server_info.job_ids` lists only
jobs owned by the caller. A service restart still clears in-memory jobs.
Completed single-command jobs can appear in `completed_jobs` on the next
ordinary tool response in the same conversation. Clients that omit
`params._meta.threadId` can retrieve results by calling `job` with the job ID.

```json
{"target":"local","commands":["git status --short","git log -1"],"mode":"parallel","yield_time_ms":5000}
```

`read` supports exact file/line-range reads (including multi-file requests) and
structured recursive searches with `pattern`, `regex`, `case_sensitive`,
`glob`, `exclude`, `context_lines`, and output limits. Search delegates to
ripgrep on the selected host rather than reimplementing a slower search engine;
ripgrep must be installed on targets used for search.

`write` handles either full `content` (atomic file replacement) or a
`patch` (unified diff, including multi-file validation/rollback), never both.
`file_edit` retains exact text replacement and SHA-256 compare-and-swap.
`file_restore` lists managed backups when `backup_id` is omitted and
restores a selected snapshot otherwise. `terminal_send` accepts optional
`rows` and `cols` together to resize a live PTY.

**Compact MCP results:** `file_edit` returns `changed`, `written`, and a
short `revision`: the first seven hexadecimal digits of SHA-256 (28 bits).
Both `write` and file content `read` also return this revision, enabling
guarded follow-up edits through `expected_revision` without another read.
A revision contains exactly seven lowercase hexadecimal characters.

Other operations omit echoed diffs, full old/new hashes, and deleted contents.
Request `include_diff=true` or `include_sha256=true` for details;
`file_delete` supports `include_content=true`. A dry run includes its
computed diff when available. Audit records still contain full operation
details for the Dashboard.

Both command tools accept `secret_env`. A value may come from a text file or a
dot-selected scalar in TOML or JSON:

```json
{
  "target": "local",
  "command": "./client",
  "secret_env": {
    "SERVICE_AUTH": {
      "path": "/home/me/service.toml",
      "format": "toml",
      "key": "client.headers.Authorization"
    }
  }
}
```

The secret source must pass normal file-read policy. Its value is resolved
inside Target Ops and does not appear in the MCP request, but the launched
command can still reveal it by printing or transmitting its environment.

### File safety and patching

- `read` supports a single `path` or up to 32 independent `files[]` reads, including 1-based UTF-8 line ranges. Successful reads include the seven-character `revision` for guarded changes.
- `write` creates or atomically replaces a file using `content`, or applies a unified `patch` (single or multi-file). Replacing a file requires `expected_revision` or `overwrite=true`.
- `file_edit` performs exact text replacements; `file_delete` rejects directories. Both accept `expected_revision` to reject stale edits. Dry runs are supported where applicable.
- Existing Unix permissions are preserved unless explicitly replaced. A multi-file patch validates paths and text before writing and rolls back earlier writes when a later write fails.
- `file_transfer` copies regular files between targets using rsync or scp. Two SSH targets transfer directly. Omit `files` for a single file.

To copy selected files, give both base directories and 1–64 distinct relative paths. The tool creates missing destination directories and preserves the tree. It copies in order and tries the last successful SSH route first. The default time budget scales with file count up to the transfer limit. An explicit `timeout_ms` covers the whole batch. Each file is committed separately. On failure, the error names the failed file and reports how many earlier files were copied. Retry with the remaining paths.

```json
{
  "source_target": "ssh:compute",
  "source_path": "/tmp/results",
  "destination_target": "ssh:desktop",
  "destination_path": "/tmp/report",
  "files": ["up/height.pdf", "up/summary.csv", "down/vertices.pdf"],
  "timeout_ms": 60000
}
```

### Managed rollback snapshots

Use `file_backup` whenever a temporary safety copy is needed before an edit,
configuration change, service restart, migration, or other risky operation.
Models should not create adjacent `.bak`, `.old`, timestamped, or similarly
ad-hoc copies with `cp`/`mv`: the `exec` tool description explicitly points
backup workflows to the managed tool instead.

Managed snapshots are stored centrally under `server.runtime_dir/file-backups/`
rather than beside the source file. A snapshot records the target, original path,
SHA-256, byte size, Unix mode when available, creation/expiry timestamps, and an
optional short note. `file_backup` defaults to a 24-hour TTL; callers may request
a different TTL up to the configured maximum (30 days by default). On Unix the
backup directories are mode 0700 and payload/metadata files are mode 0600.

`file_restore` without a `backup_id` lists still-valid snapshots. It returns the newest 100 matches by
default, accepts `limit` up to 200, and reports `total_matches` plus `truncated`.
`file_restore` restores either to
the original path or an explicit destination and verifies backup integrity first.
Restoring over an existing file requires `expected_revision` or explicit
`overwrite=true`; the original mode is reapplied where supported.

Expired snapshots are made unavailable by backup operations immediately and are
physically removed at server startup, by a background cleanup worker (every 60
seconds by default), and opportunistically during normal tool traffic. Cleanup
enforces both `file_backup_store_max_bytes` and
`file_backup_max_entries`; if either budget would be exceeded, the oldest
snapshots are evicted first even when their TTL has not yet elapsed. No manual
backup-directory housekeeping is required.

### Terminals

`terminal_open` starts a persistent PTY and binds it permanently to the resolved
target. `terminal_read` is incremental, `terminal_send` writes input, and
`terminal_resize` resizes the live PTY. Sessions use bounded ring buffers and
remain process-local.

### ChatGPT file integration

`file_import` accepts a ChatGPT or connector file parameter after runtime
rewriting to a mounted local path or HTTPS file reference. It writes through the
normal atomic/CAS policy. HTTPS redirects are disabled.

> [!WARNING]
> `file_export` may require mandatory front-end review/approval. If the user is
> away from the client, the approval can time out and terminate an in-progress
> model run. Models should avoid `file_export` during substantive reasoning
> unless it is necessary, and should prefer using it only after the main work is
> complete—especially for expensive Pro-tier model runs.

`file_export` defaults to `delivery = "link"`. After the normal target read-policy
check, the server stages a private copy under `runtime_dir/downloads/`, assigns a
cryptographically random 256-bit opaque token, and returns a URL under
`/downloads/<token>` instead of an MCP file attachment. The default lifetime is
10 minutes; `link_ttl_secs` may override it up to 24 hours. Links are reusable by
default so browser or host prefetching does not consume them, while `single_use =
true` makes the first successful GET consume the token. On Unix the staging
directory is mode 0700 and staged files are mode 0600. Expired tokens are
rejected, and staged exports are purged whenever the service starts.

Link delivery requires `server.public_base_url`; HTTPS is required except for
localhost testing. Treat the opaque download URL as short-lived sensitive data.

Both import and export use `runtime.file_transfer_default_max_bytes` (25 MiB by
default) and retain a compiled 100 MiB hard maximum.

## HTTP mode

Bind the Rust server to localhost and publish it through an HTTPS reverse proxy.
If neither static bearer authentication nor OAuth is configured, protected
routes are open; this is suitable only for a trusted local environment.

Static bearer authentication:

```bash
MCP_TARGET_OPS_HTTP_TOKEN='replace-me' \
  ./target/release/mcp-target-ops --http 127.0.0.1:8765
```

Clients send:

```text
Authorization: Bearer <token>
```

Static bearer authentication and OAuth may be enabled together; either valid
token type authorizes a protected request.

### MCP Activity Dashboard

Read-only monitoring is served at `GET /dashboard`, with query data at
`GET /dashboard/api`. The self-contained UI shows call volume, top tools,
success/failure rates, average and P95 latency, client and session groups,
individual calls with their actual shell commands, working directories, inputs and output summaries. Filter by hour window,
client, session, tool, outcome or command/argument text search; refresh automatically every 15 seconds,
or page through older calls. No frontend build tooling is required.

```toml
[activity]
enabled = true
retention_days = 30
max_calls = 100000
# database_path = "/home/me/.local/state/mcp-target-ops/calls.sqlite3"
```

The indexed SQLite WAL database defaults to
`$XDG_STATE_HOME/mcp-target-ops/calls.sqlite3`, or
`~/.local/state/mcp-target-ops/calls.sqlite3` if XDG_STATE_HOME is unset.
Unlike the ephemeral `server.runtime_dir`, this location survives reboot.
The retention window and row limit are configurable; old events cannot be
retroactively recovered. On Unix, the state directory has mode `0700`
and the DB file `0600`. Use the SQLite backup API or take a stopped-server
backup with its WAL files included.

For a single-user installation, the Dashboard **reuses the existing OAuth
consent password** (`server.oauth_authorization_password`, or
`MCP_TARGET_OPS_OAUTH_PASSWORD`) when `server.oauth_enabled = true`.
No username or additional Dashboard password is needed. Visit
`https://your-domain/dashboard` to see a password-only login page that
**reuses the OAuth consent page stylesheet**. Both use neutral light/dark colors.

After login the browser receives a 12-hour HttpOnly, SameSite=Strict Cookie
(Secure with HTTPS). Only a hashed session identifier and bound verifier are
persisted in SQLite, not the raw cookie. Login survives process restarts and
password rotation invalidates older sessions. Logout immediately revokes access.
This is not cross-page SSO: the password must be entered once per new browser session.

For optional separation, `MCP_TARGET_OPS_DASHBOARD_PASSWORD` or
`activity.dashboard_password` **overrides** the OAuth consent password.
If neither is set, the Dashboard is disabled (404); an unprotected OAuth
authorization endpoint does not silently open the Dashboard. Keep the management
endpoint behind HTTPS and preferably a reverse-proxy access restriction;
never put the password in a URL or shell history. The Dashboard never accepts
MCP Bearer/OAuth access tokens as credentials, and Dashboard authentication
never grants permission to operate a target.

Select a conversation in the Dashboard to filter its calls. Tool calls that
carry `params._meta.threadId` are grouped within the same credential or OAuth
grant. Existing records keep their original groups.

- Calls without a thread ID are grouped by the MCP session, credential, or
  stdio process. Unauthenticated HTTP calls share an anonymous group.
- Client name uses `initialize.clientInfo` if supplied, then registered
  OAuth client metadata, then `User-Agent`; these values can be self-declared.

**Command audit (enabled by default):** every new MCP `tools/call` stores
the actual shell command(s) for `exec`,
the working directory, input arguments, and the tool's structured result
(including stdout/stderr, exit status and job IDs where available). Other file,
terminal, and downstream MCP tools also retain their bounded request/response
details. The call table shows a command/operation preview and supports
content search; select a row to load the full recorded details through the
password-protected `GET /dashboard/api/call?id=...` endpoint. Older records
remain visible but cannot reconstruct command text that was never stored.

**Storage and security:** command text is kept verbatim up to 128 KiB; input
fields and result fields have a 48 KiB per-string ceiling and a 128 KiB
per-payload ceiling. Truncation is clearly marked. Explicit credential fields
such as `password`, `api_key`, or `access_token` are redacted in JSON,
but text inside a shell command or ordinary file content is *not* redacted.
Never pass secrets in shell command strings if you do not want them logged.
Authorization headers, OAuth login bodies, and MCP access tokens are not
recorded by the audit collector. Keep the SQLite database private (0700
directory / 0600 file), protect the Dashboard behind HTTPS, and adjust
retention to fit local disk capacity. Operational jobs, backups and OAuth state
retain their original persistence mechanisms.

### OAuth for remote MCP and ChatGPT

```toml
[server]
oauth_enabled = true
public_base_url = "https://mcp.example.com"
oauth_scopes = ["mcp:tools"]
oauth_authorization_password = "replace-me"
oauth_allow_dynamic_client_registration = true
oauth_authorization_code_ttl_secs = 600
oauth_access_token_ttl_secs = 3600
oauth_refresh_token_ttl_secs = 2592000
oauth_state_file = "/home/me/.config/mcp-target-ops/oauth-state.json"
```

The embedded server supports:

- OAuth protected-resource and authorization-server metadata
- Public dynamic client registration
- Authorization code flow with mandatory PKCE S256
- HTTPS redirect URIs and HTTP loopback redirect URIs
- Optional password-gated, responsive authorization page with light/dark mode,
  registered-client details, explicit approval, and cancellation
- Opaque access tokens
- Refresh-token rotation bound to client, resource, and scope

Clients, access tokens, and refresh tokens are persisted atomically in the OAuth
state file. On Unix, the file must have mode `0600`. Authorization codes remain
short-lived and memory-only. A successful refresh returns a replacement refresh
token and invalidates the previous token. Because client and token state is
persistent, a previously authorized ChatGPT connection can normally refresh
after a service restart without asking for the authorization password again.
Deleting the state file intentionally revokes the persisted authorization
state.

### HTTP endpoints

| Endpoint | Access and purpose |
| --- | --- |
| `GET /` | Public service summary and endpoint discovery |
| `GET /health` | Public health status |
| `GET /favicon.ico` | Public application icon |
| `GET /downloads/<token>` | Temporary `file_export` download addressed by its opaque token |
| `POST /mcp` | MCP JSON-RPC; protected when auth is configured |
| `DELETE /mcp` | Acknowledge MCP session close; protected when auth is configured |
| `/.well-known/oauth-protected-resource` | OAuth resource metadata when OAuth is enabled |
| `/.well-known/oauth-authorization-server` | OAuth authorization metadata when enabled |
| `GET|POST /oauth/authorize` | Authorization page, approval, and denial |
| `POST /oauth/token` | Authorization-code and refresh-token exchange |
| `POST /oauth/register` | Dynamic client registration when enabled |
| `GET /dashboard` | Shared-style password-only login; read-only Dashboard after login |
| `POST /dashboard/login` | Validates the existing OAuth password and issues a browser-only cookie |
| `POST /dashboard/logout` | Invalidates the active Dashboard cookie |
| `GET /dashboard/api` | Read-only activity data requiring the Dashboard session cookie |
| `GET /dashboard/api/call?id=<id>` | Full persisted command, parameters, and tool response for a call |

Bearer authentication represents one shared service identity. It is not a
multi-user authorization system and does not add per-user target permissions.

## Security model

Target Ops layers several controls rather than treating authentication as the
only boundary:

1. Targets must exist and be enabled.
2. Each operation class must be enabled by target policy.
3. File paths must remain within configured roots.
4. Writes require an explicit target by default.
5. Existing-file replacements can use SHA-256 compare-and-swap.
6. Command time, retained output, file transfer, and downstream responses are
   bounded.
7. Downstream MCP endpoints are configured server-side and redirects are
   disabled.
8. Remote HTTP deployments should use HTTPS and bearer/OAuth authentication.

Use a dedicated service account and a separate low-privilege account for each
remote environment. Review OpenSSH options and host keys outside Target Ops.
Do not place secrets directly in commands or logs, and remember that any
permitted command can act with the operating-system privileges of its account.

## Docker and CI

The included multi-stage [`Dockerfile`](Dockerfile) builds the release binary
and installs `openssh-client` in a Debian runtime image:

```bash
docker build -t mcp-target-ops .
```

Mount configuration, SSH material, and any writable OAuth state directory
explicitly for the deployment. Do not bake credentials into the image.

GitHub Actions includes:

- `CI`: formatting, tests, and Clippy
- `Linux binaries`: x86_64 and aarch64 GNU release artifacts
- `Docker images`: manually triggered multi-architecture GHCR publishing

## Development

```bash
cargo fmt --all -- --check
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
```

Source layout:

```text
assets/
  oauth-authorize.html   OAuth authorization page

src/core/
  config.rs              configuration types, defaults, and loading
  config/validation.rs   configuration invariants and target validation
  oauth.rs               persistent OAuth state and token rotation
  policy.rs              target permission and path enforcement
  state.rs               process-scoped registries and target resolution

src/protocol/
  html.rs                shared HTML escaping
  http/mod.rs            HTTP routing and public endpoint discovery
  http/auth.rs           bearer-token authorization
  http/form.rs           URL-encoded form/query codec
  http/oauth.rs          OAuth metadata, registration, authorization, tokens
  http/response.rs       HTTP responses, redirects, CORS, and security headers
  oauth_page.rs          authorization-page rendering
  mcp.rs                 MCP JSON-RPC over stdio and HTTP

src/tooling/
  tools/catalog.rs       tool descriptors and input schemas
  tools/dispatch.rs      tool dispatch and target connection operations
  tools/schema.rs        output schemas
  exec.rs, job.rs        foreground and background commands
  fs.rs                  policy-aware file-operation semantics
  fs/backend.rs          local/SSH byte I/O and atomic local writes
  fs/types.rs            file request and response types
  fs/patch_format.rs     multi-file unified-diff parsing and path checks
  file_bridge.rs         ChatGPT and connector transfer bridge
  file_transfer.rs       direct cross-target rsync/scp transfer
  terminal.rs            persistent PTY sessions
  mcp_client.rs          allowlisted downstream MCP client
  secret.rs              file-backed secret resolution

src/transport/
  ssh/mod.rs             SSH facade and command/PTY construction
  ssh/session.rs         persistent OpenSSH worker lifecycle
  ssh/files.rs           POSIX remote-file protocol
```

## Known constraints

- Active target, jobs, terminals, and authorization codes are process-local.
  OAuth clients and tokens are persistent when a state file is configured.
- SSH support intentionally depends on the system OpenSSH client and a
  POSIX-like remote environment.
- Multi-file patches modify existing UTF-8 files only; create/delete/rename
  sections are rejected.
- The embedded OAuth server is designed for a private service deployment, not
  as a full identity provider with user accounts and administrative revocation.

## License

[MIT](LICENSE)
