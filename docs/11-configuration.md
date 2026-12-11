# Configuration

> 🇪🇸 [Leer en español](es/11-configuracion.md)

There are two config files. The project one describes a repository; the central
one describes this machine.

---

## 1. Project config — `.devctx/config.yaml`

Written by `devctx init` (or `devctx projects add --init`) at the repository
root. Found by walking up from the working directory, so any subdirectory works.

```yaml
project:
  name: myproj                 # the name agents refer to it by
  path: /home/you/code/myproj  # absolute repository root
  group: ''                    # repositories of one product that share memories

state_dir: ''                  # empty => .devctx/state/ inside the repo
language: en                   # en | es — UI and summary language

embeddings:
  provider: local              # local | openai | voyage | custom
  model: minilm-l6             # registry key; see docs/09
  model_dir: ''                # directory of a user-defined ONNX model
  offline: auto                # auto | "true" | "false"

storage:
  db_path: ''                  # empty => {state_dir}/index.duckdb
  hnsw: true                   # approximate vector index (needs the VSS extension)
  metric: cosine               # cosine | ip — ip needs unit-normalized vectors
  fts: false                   # BM25 keyword index (needs the FTS extension)

indexing:
  exclude: []                  # .gitignore-style patterns; see docs/13
  default_excludes: true       # vendored / generated / build-output paths; see below
  include_build: false         # true => index the repository-root /build/ again
  branches: []                 # tracked branches; empty => whatever is checked out

search:
  penalty:                     # how far each kind of file is demoted; 1.0 = not at all
    test: 0.6
    doc: 0.6
    config: 0.6
  centrality_weight: 0         # weight of symbol centrality in hybrid search, 0-1; 0 = off (default)

reranking:
  enabled: false               # opt-in; see docs/08 ADR-15 for the measurements
  model: bge-base              # bge-base | bge-v2-m3 | jina-turbo | custom
  model_dir: ''                # your own ONNX cross-encoder
  pool: 100                    # candidates shown to the cross-encoder

summarization:
  provider: extractive         # extractive | openai | noop
  require_local: true          # block non-local providers
  target_tokens: 200
  model: gpt-4o-mini           # for API providers
```

### Default excludes

Since 0.9 a built-in list is kept out of the index **even when git tracks
it** (`indexing.default_excludes: true`):

| Pattern | Where it applies |
|---|---|
| `/build/`, `/target/` | the **root of the git repository** only — `src/x/build/Builder.java` or a Java package named `target` is code |
| `node_modules/`, `dist/`, `vendor/`, `third_party/`, `bower_components/` | any depth (a monorepo emits one `dist/` per package) |
| `*.min.js`, `*.generated.*` | any depth |

They are `.gitignore` patterns, added **before** `indexing.exclude`, so a line of
yours can override them. Opt-outs, from narrowest to widest:

```yaml
indexing:
  include_build: true            # only /build/ comes back
  default_excludes: false        # the whole built-in list is off
  exclude:
    - "!/target/"                # re-include the root /target/
    - "target/"                  # or: exclude target/ at ANY depth (multi-module Maven)
```

Changing any of these (or upgrading to this release) does not force a full
re-index: the next `devctx index` **reconciles** — it removes the files the set
now excludes, adds the tracked files it no longer excludes, re-embeds nothing
else, and logs how many files each pattern excluded (`the exclude set changed:
N indexed file(s) are now excluded (/build/: 3, …)`). Remember the running
server holds the config it started with: `devctx serve --stop` first (§6).

`search.penalty` is explained in
[Search](03-core-concepts/search.md#file-kind-and-the-penalty); a factor above
`1.0` is warned about when the config loads. `search.centrality_weight` (hybrid
search and `build_context` only, never vector search) is explained in
[Search](03-core-concepts/search.md#centrality-hybrid-only-opt-in); a value
outside `[0, 1]`, or not a number, is bounded and warned about.

**Where the database ends up.** `storage.db_path` wins; then
`{state_dir}/index.duckdb`; then `.devctx/state/index.duckdb` under the project
path. `devctx init` leaves both empty, so the index lives inside the repository —
and writes `.devctx/.gitignore` with `state/` so it is not committed. The config
beside it *is* worth tracking.

**Changing the embedding model** changes the vector width, which is fixed when
the database is created. Indexing detects the mismatch and re-indexes from
scratch rather than corrupting the store.

## 2. Central config — `~/.config/devctx/config.yaml`

Machine-wide. Written with defaults the first time anything touches the central
store. Full reference in [The Central Store §6](12-central-store.md#6-configuration).

```yaml
memory:
  provider: local
  model: minilm-l6       # pins the global memory vector space — a constraint,
                         # not a default: it cannot vary per project
defaults:                # what `projects add --init` writes into a new project
  embeddings:
    provider: local
    model: minilm-l6
  reranking:
    enabled: false      # opt-in; see ADR-15 for the measurements
    model: bge-base
reindex:
  every_seconds: 0       # background sweep; 0 = off
```

**Precedence** for anything both files can express:

```
.devctx/config.yaml  ›  central defaults  ›  built-in defaults
```

The central `defaults` are a starting point, copied into a project's config when
it is created. Editing them later does not change existing projects — edit the
project's own config, then `devctx projects refresh <name>` to update the
registry's copy.

## 3. Environment variables

| Variable | Effect |
|---|---|
| `DEVCTX_HOME` | Relocates the central store *and* config under one directory. Primarily for tests and CI. |
| `DEVCTX_MODEL_CACHE` | Where downloaded models are cached. Default: `{data dir}/models`. |
| `DEVCTX_NO_AUTOSERVE` | Never auto-spawn a server; commands open the store directly. |
| `DEVCTX_API_TOKEN` | Bearer token required by `serve` / `api` on every route except `/health`. |
| `DEVCTX_MODEL_DIR` | Directory of a user-defined ONNX model. `embeddings.model_dir` wins over it. |
| `DEVCTX_EMBED_ENDPOINT` | Base URL for the `custom` embedding provider. |
| `DEVCTX_EMBED_DIMENSION` | Vector width for the `custom` provider, which has no registry entry. |
| `DEVCTX_EMBED_MAX_CHARS` | Characters per text fed to the encoder. Default `4096`; `0` disables. Lower it (e.g. `2048`) on a tight machine — it attacks batch padding, which is where the memory spike comes from. |
| `DEVCTX_EMBED_BATCH_SIZE` | Texts per encoder batch. Default `8` (was `32` before 0.8.5); batches run one after another, so peak memory scales with this. `0` or unparsable falls back to the default. |
| `DEVCTX_DB_MEMORY_LIMIT` | DuckDB per-process memory budget, any DuckDB size literal. Default `2GB`. |
| `DEVCTX_DB_THREADS` | DuckDB worker threads. Default `4`. |
| `DEVCTX_NO_AUTO_COMPACT` | Never compact by itself after the `devctx index --full` that upgrades a 0.9 index; the compaction stays owed (`status` says so) until `devctx compact`. Without a terminal it never runs by itself anyway. |
| `DEVCTX_MODEL_IDLE_SECS` | How long an unused model is kept loaded, in project servers and in the central daemon (which drops its embedder and reloads it on the next `remember` / `recall`). Default `300`; `0` keeps it for the life of the process. The adjacency `repo_map` caches is released on the same schedule. |
| `DEVCTX_MODEL_STALL_SECS` | Seconds with no growth of the model cache before a model download is declared stuck and fails (the model is then refused until the server restarts). Default `120`; `0` disables the guard. |
| `DEVCTX_INDEX_STALL_SECS` | How long an index run may go without reaching a new file and still keep the server from its idle exit. Default `900`. |
| `DEVCTX_SHUTDOWN_GRACE_SECS` | Grace a stopping server gives itself before the watchdog ends it. Default and maximum `3` — it can only be lowered, so `serve --stop` never SIGKILLs mid-checkpoint. |
| `DEVCTX_VANISH_POLL_MS` | How often a server checks that its project directory still exists. Default `10000`. |
| `DEVCTX_MAX_OUTPUT_TOKENS` | Output budget of the tools that answer lists or text: a whole-file `read_file` with no line range, `search`, `search_project`, `recall`, `memory_context`, `plan_status`, `search_routes`, `memories_by_*`, `get_references`, `impact_analysis` (half per direction), `traverse` and `skeleton`, and the largest `budget` `repo_map` takes; what does not fit is counted in `omitted`. Default `8000`; `0` disables. Read by the process that answers: set it on the server (`devctx serve`), not only on the MCP client. |
| `DEVCTX_DAEMON_TIMEOUT_SECS` | How long an MCP session waits for a routed call to the shared daemon before giving up. Default `120`. `index_repo` stays on a fixed 1800s regardless of this, since indexing a large repository can legitimately run for many minutes. |
| `DEVCTX_NO_UPDATE_CHECK` | Opt out of the background release check. |
| `DEVCTX_LANG` | Language of the grouped `--help` summary (`en` / `es`). |
| `OPENAI_API_KEY` / `VOYAGE_API_KEY` | Credentials for the API embedding providers. |

### Installer-only

Read by `install.sh` / `install.ps1`, not by the binary — they apply before
`devctx` exists.

| Variable | Effect |
|---|---|
| `DEVCTX_BIN_DIR` | Where to install. Default `~/.local/bin` (Linux/macOS), `%LOCALAPPDATA%\devctx\bin` (Windows). |
| `DEVCTX_VERSION` | Install a specific tag. Without it, the latest release. |
| `DEVCTX_REPO` | Repository to download from. Default `hector-manny/DevCtxEngine`; override to use your own. |

### Why the database limits exist

DuckDB defaults to 80% of system memory. That is correct for one process on one
box and wrong here, because every project gets its own store: three servers on a
16 GB laptop is 38 GB of intent, and the kernel's OOM killer arrives long before
DuckDB feels any pressure.

Worse, that killer does not pick the greedy process — it picks the highest
`oom_score`, which on a systemd session is usually the user's own desktop
services. The visible symptom is a dead panel and closed windows, not a slow
query. A modest per-process budget costs a spill to disk on the largest queries
and buys a machine that stays usable.

`DEVCTX_UPDATE_AVAILABLE` also exists, but is set *by* the CLI for its own
subprocesses rather than by you.

`$XDG_DATA_HOME` and `$XDG_CONFIG_HOME` are honoured when set.

## 4. Registering with an AI client

```bash
devctx mcp configure --client claude-code --scope project
devctx mcp configure --client cursor --scope global
devctx mcp configure --client claude-desktop --scope global
devctx mcp configure --client claude-code --remove
devctx mcp configure --client cursor --show      # print without writing
```

| Client | Project scope | Global scope |
|---|---|---|
| `claude-code` | `.mcp.json` | `~/.claude.json` |
| `cursor` | `.cursor/mcp.json` | `~/.cursor/mcp.json` |
| `claude-desktop` | — | `claude_desktop_config.json` |

The entry is written into `mcpServers` alongside whatever is already there.
`--env KEY=VALUE` (repeatable) adds environment entries.

Project-scoped files land in the repository — check whether you want them
committed before doing so.

## 5. Server mode

DuckDB allows one writing process per database file, so `devctx serve` becomes
the sole owner of a project's store and every other command routes to it over
HTTP — the CLI, the TUI, the web dashboard and the MCP (which never opens the
database itself). It is spawned automatically on first use with `--idle 900`
(15 minutes), and writes its stderr to `serve.log` next to the database; start
failures quote the tail of that file.

```bash
devctx serve                 # foreground, this project
devctx serve --idle 600      # exit after 600 s with no request (0 = never)
devctx serve --stop          # SIGTERM, waits for the real exit; see below
devctx serve --central       # the central store instead; see docs/12
DEVCTX_NO_AUTOSERVE=1 devctx search "…"    # open the store directly instead
```

`--stop` only signals a process it can verify is this project's devctx server
(Linux: pidfd + `/proc`; macOS: `ps` + `lsof`; **Windows: unsupported**), cancels
a running index, waits for the final checkpoint (up to 65 s while an index winds
down) and removes `serve.json` only once the process is gone. If another process
holds the database, commands fail within about two seconds naming its PID. Full
lifecycle in [MCP integration](03-core-concepts/mcp-integration.md#lifecycle-and-reliability).

Because the server holds the loaded code, **a rebuilt binary does not take effect
until the running server is restarted** — `devctx serve --stop` before testing a
change.

## 6. Changing the config while a server is running

**A running server holds the config it started with.** `serve` takes a
`ProjectConfig` by value at startup and keeps it for the life of the process;
nothing re-reads the file. Since `devctx index` routes to that server, editing
`.devctx/config.yaml` and re-indexing **does nothing, and says nothing** — the
run succeeds with the old settings.

Measured on a real repository: adding two generated SQL dumps to
`indexing.exclude` and re-indexing produced byte-identical counts (216 files,
3,253 chunks). After stopping the server first, the same run gave 214 files and
2,002 chunks — 1,251 chunks of noise gone, and not one symbol lost, because the
excluded files were `INSERT` statements that declared nothing.

So after editing the config:

```bash
devctx serve --stop     # checkpoints, then exits
devctx index --full     # spawns a fresh server that reads the new config
```

`devctx projects refresh <name>` updates the **registry's** copy of the config.
It does not restart a running server, so it does not help here either.

## 7. Quick recap

| Want to… | Do |
|---|---|
| Change a project's model | Edit `embeddings.model`, then `devctx index --full` |
| Keep files out of the index | `.gitignore`, or `indexing.exclude` for tracked files |
| Move the index out of the repo | Set `state_dir` (or `storage.db_path`) |
| Move models off the system disk | `DEVCTX_MODEL_CACHE` |
| See what a project is configured with | `devctx projects show <name>` |
| Share a lesson between projects | `devctx remember … --scope global` |
