# Team-shared memories with Supabase

By default DevCtxEngine's shared memory tiers (`group` and `global`) and its
project registry live in a **per-machine** `central.duckdb`. That is private to
one developer: the only way to move memories to a teammate is
`devctx memories export | import` over JSONL, by hand.

This backend replaces that file with a **hosted Supabase project** (Postgres +
`pgvector`). Every `remember`/`recall` — from the CLI, an MCP client, the TUI or
the web dashboard — then reads and writes one shared store. What one teammate
learns, the others recall; a new teammate inherits the whole context by pointing
at the same project. `local` memories stay in each developer's own DuckDB.

Only the *shared* tiers move. Per-repository indexes (code vectors, call graph,
routes, local memories) are untouched and stay on each machine.

## How it fits

The central store's `Central` type routes its shared-memory and registry
operations to either the local DuckDB store (`shared.backend: local`, the
default) or a `SupabaseStore` (`shared.backend: supabase`). Nothing else changes:
the CLI, MCP `backend.rs` and TUI still talk to the central daemon over local
HTTP, and the daemon routes to Supabase underneath. Embeddings are still computed
by the central embedder — which is why the model must be an **API provider**, so
every teammate produces identical vectors (see below).

```
each dev's devctx  ──HTTP──▶  central daemon ──PostgREST/RPC──▶  Supabase (pgvector)
                                                                  shared by the team
```

## The one hard constraint: one embedding model for the whole team

`pgvector` columns are fixed-width, and cosine similarity between vectors from
different models — or even the same model on a different engine build — is
meaningless (DevCtxEngine already guards this with an *embedding fingerprint*).
So the team must pin **one** embedding model, and it must be an **API provider**
(OpenAI or Voyage) so the vectors are identical byte-for-byte regardless of each
developer's machine. A local model would drift (the fingerprint includes the
`fastembed`/`ort` versions baked into each binary).

Pick the model and its dimension together — the dimension is fixed in the SQL
schema and cannot change once rows exist:

| provider | model | dimension |
|---|---|---|
| OpenAI | `text-embedding-3-small` | 1536 (schema default) |
| OpenAI | `text-embedding-3-large` | 3072 |
| Voyage | `voyage-3` / `voyage-code-3` | 1024 |
| Voyage | `voyage-3-lite` | 512 |

The shared store refuses a write whose fingerprint differs from the one the team
already stored, so a misconfigured machine fails loudly instead of poisoning the
rankings.

## Setup (once per team)

1. **Create a Supabase project** at <https://supabase.com>. Note its project URL
   (`https://xxxx.supabase.co`) and an API key (Settings → API). Use the
   service-role key for a trusted server/daemon, or the anon key with the RLS
   policies below for per-user auth.

2. **Run the schema.** In the SQL editor, paste
   `crates/devctx-supabase/migrations/0001_init.sql` and run it. If your model is
   not 1536-dimensional, replace every `vector(1536)` first. This creates
   `memories`, `memory_chunks`, `projects`, the `match_memories` /
   `devctx_write_memory` / `devctx_memory_stats` functions, HNSW indexes, RLS
   policies and the realtime publication.

3. **Create your team and add members.**
   ```sql
   insert into teams (name) values ('acme') returning id;      -- note the uuid
   insert into team_members (team_id, user_id)
   values ('<team-uuid>', '<auth-user-uuid>');                 -- one per teammate
   ```

4. **Point the central config at Supabase.** In `~/.config/devctx/config.yaml`:
   ```yaml
   memory:
     provider: openai              # or voyage — must be an API provider
     model: text-embedding-3-small # dimension must match the schema
   shared:
     backend: supabase
     url: https://xxxx.supabase.co # or set DEVCTX_SUPABASE_URL instead
   ```

5. **Export the credentials** (per machine — keys never live in the YAML, just
   like `OPENAI_API_KEY`):
   ```bash
   export DEVCTX_SUPABASE_URL=https://xxxx.supabase.co   # optional if set in config
   export DEVCTX_SUPABASE_KEY=<anon-or-service-role-key>
   export DEVCTX_SUPABASE_TEAM=<team-uuid>
   export OPENAI_API_KEY=<key>                           # or VOYAGE_API_KEY
   ```

6. **Verify.** Restart any running central daemon first — it caches config and
   code: `devctx serve --central --stop`. Then:
   ```bash
   devctx remember "we chose Postgres for JSONB" --type decision --scope global
   devctx recall "which database did we pick"       # should return it
   devctx projects list                             # routes through the shared store
   ```
   The central daemon's `GET /status` now carries a `shared` block
   (`{"backend":"supabase","remote":true}`) so you can confirm which backend is
   live.

## Onboarding a new teammate

No code indexing is needed to inherit the shared context. The new member:

1. installs `devctx`,
2. sets the same `shared.backend: supabase` config and the same embedding model,
3. exports `DEVCTX_SUPABASE_URL/KEY/TEAM` and their `OPENAI_API_KEY`, and is added
   to `team_members`,
4. runs `devctx recall "..."` — and gets everything the team has ever recorded.

## Migrating existing local memories into Supabase

If a team already has memories in a local `central.duckdb`, seed them once:

```bash
# On the machine that holds them, with the LOCAL backend still active:
devctx memories export --scope global > global.jsonl
devctx memories export --scope group  > group.jsonl

# Switch shared.backend to supabase, then import (vectors are recomputed with
# the pinned API model — the fingerprints differ from the old local ones):
devctx memories import global.jsonl
devctx memories import group.jsonl
```

Import only ever adds: content already present is skipped, so re-running is safe.

## Real-time

Because every `remember`/`recall` hits the shared store, the team shares live
context immediately through the CLI, MCP clients and the TUI: a memory one
teammate saves is recalled by the others on their next query, with no sync step.

The migration also creates a Supabase Realtime publication on `memories` /
`memory_chunks`, so a dashboard can subscribe to push updates. Wiring the web
dashboard's memories browser to the shared store (it currently shows a project's
local memories) and adding that live refresh is a follow-up — the data layer is
already in place.

## Going back

Set `shared.backend: local` (or remove the `shared:` block) and restart the
daemon. The local `central.duckdb` is untouched and becomes authoritative again.
Nothing in the Supabase project is deleted.

## Security notes

- Row-level security scopes every row to a team via `team_members`; a member can
  only read/write their own team's memories.
- The API key and team id come from the environment, never the committed config.
- Prefer the anon key + RLS for developer machines; reserve the service-role key
  for a trusted, shared daemon.
