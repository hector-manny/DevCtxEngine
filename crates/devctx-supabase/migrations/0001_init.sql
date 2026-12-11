-- DevCtxEngine — Supabase (Postgres + pgvector) schema for team-shared memories.
--
-- Run this once per team, in the Supabase SQL editor (or `supabase db push`).
-- It mirrors the DuckDB `memories`/vectors model used by the local central
-- store, so `remember`/`recall` behave identically against either backend.
--
-- IMPORTANT — the embedding dimension is fixed per team and CANNOT change once
-- rows exist (pgvector columns are fixed-width, and comparing vectors from
-- different models/dimensions is meaningless). Pick it to match the embedding
-- model the whole team pins in the central config:
--     OpenAI text-embedding-3-small -> 1536   (the default below)
--     OpenAI text-embedding-3-large -> 3072
--     Voyage voyage-3 / voyage-code-3 -> 1024
--     Voyage voyage-3-lite           -> 512
-- To use a different one, replace every `vector(1536)` below before running.

create extension if not exists vector;

-- --------------------------------------------------------------------------
-- Team membership. A team is the sharing boundary; every row is scoped to one.
-- --------------------------------------------------------------------------
create table if not exists teams (
    id          uuid primary key default gen_random_uuid(),
    name        text not null,
    created_at  timestamptz not null default now()
);

create table if not exists team_members (
    team_id     uuid not null references teams(id) on delete cascade,
    user_id     uuid not null references auth.users(id) on delete cascade,
    role        text not null default 'member',
    added_at    timestamptz not null default now(),
    primary key (team_id, user_id)
);

-- Membership test reused by every RLS policy below.
create or replace function devctx_is_member(t uuid)
returns boolean language sql stable security definer set search_path = public as $$
    select exists (
        select 1 from team_members
        where team_id = t and user_id = auth.uid()
    );
$$;

-- --------------------------------------------------------------------------
-- Memories. Columns 1:1 with the Rust `devctx_store::Memory` struct (snake_case,
-- no serde renames), plus team_id, the intro embedding, and the fingerprint.
-- --------------------------------------------------------------------------
create table if not exists memories (
    id               text not null,
    team_id          uuid not null references teams(id) on delete cascade,
    title            text not null default '',
    content          text not null default '',
    memory_type      text not null default '',
    scope            text not null default '',
    project          text not null default '',
    topic_key        text not null default '',
    tags             text not null default '',
    author           text not null default '',
    repo             text not null default '',
    branch           text not null default '',
    files            text not null default '',
    revision_count   bigint not null default 0,
    duplicate_count  bigint not null default 0,
    normalized_hash  text not null default '',
    vector_id        text not null default '',
    session_id       text not null default '',
    created_at       text not null default '',
    updated_at       text not null default '',
    deleted_at       text,
    -- Intro ("memory"-level) embedding and the fingerprint it was produced with.
    embedding        vector(1536),
    fingerprint      text not null default '',
    primary key (team_id, id)
);

-- Body-window ("memory_chunk"-level) embeddings, one memory to many.
create table if not exists memory_chunks (
    team_id      uuid not null references teams(id) on delete cascade,
    memory_id    text not null,
    chunk_idx    int not null,
    text         text not null default '',
    embedding    vector(1536),
    fingerprint  text not null default '',
    primary key (team_id, memory_id, chunk_idx),
    foreign key (team_id, memory_id) references memories(team_id, id) on delete cascade
);

-- Project registry, mirroring `devctx_store::ProjectRecord` + team_id.
create table if not exists projects (
    team_id          uuid not null references teams(id) on delete cascade,
    name             text not null,
    path             text not null default '',
    config_path      text not null default '',
    db_path          text not null default '',
    embed_provider   text not null default '',
    embed_model      text not null default '',
    embed_dim        bigint not null default 0,
    description      text not null default '',
    tags             text not null default '',
    last_commit      text not null default '',
    last_branch      text not null default '',
    last_indexed_at  text not null default '',
    file_count       bigint not null default 0,
    symbol_count     bigint not null default 0,
    chunk_count      bigint not null default 0,
    registered_at    text not null default '',
    updated_at       text not null default '',
    active           boolean not null default true,
    primary key (team_id, name)
);

-- --------------------------------------------------------------------------
-- Vector indexes (HNSW, cosine). pgvector's `<=>` is cosine distance; score is
-- `1 - distance`, matching `array_cosine_distance` in the DuckDB path.
-- --------------------------------------------------------------------------
create index if not exists idx_memories_embedding
    on memories using hnsw (embedding vector_cosine_ops);
create index if not exists idx_memory_chunks_embedding
    on memory_chunks using hnsw (embedding vector_cosine_ops);
create index if not exists idx_memories_project on memories (team_id, project);
create index if not exists idx_memories_topic on memories (team_id, project, topic_key);

-- --------------------------------------------------------------------------
-- Similarity search. Returns intro and chunk candidates with a cosine score;
-- the client collapses them per memory and blends
--   score = 0.5*intro + 0.5*max_chunk   (BLEND_ALPHA in devctx-memory).
-- `query_embedding` is text so the caller passes a pgvector literal `[a,b,...]`
-- and we cast once here — robust against PostgREST array coercion quirks.
-- --------------------------------------------------------------------------
create or replace function match_memories(
    query_embedding text,
    team uuid,
    project_key text default null,
    repo_filter text default null,
    match_count int default 40
) returns table (memory_id text, kind text, score real)
language sql stable as $$
    (select m.id, 'intro'::text,
            (1 - (m.embedding <=> query_embedding::vector))::real
     from memories m
     where m.team_id = team
       and m.deleted_at is null
       and m.embedding is not null
       and (project_key is null or m.project = project_key)
       and (repo_filter is null or m.repo = repo_filter)
     order by m.embedding <=> query_embedding::vector
     limit match_count)
    union all
    (select c.memory_id, 'chunk'::text,
            (1 - (c.embedding <=> query_embedding::vector))::real
     from memory_chunks c
     join memories m on m.team_id = c.team_id and m.id = c.memory_id
     where c.team_id = team
       and m.deleted_at is null
       and c.embedding is not null
       and (project_key is null or m.project = project_key)
       and (repo_filter is null or m.repo = repo_filter)
     order by c.embedding <=> query_embedding::vector
     limit match_count);
$$;

-- --------------------------------------------------------------------------
-- Write path. Raw PostgREST cannot insert into a `vector` column (no implicit
-- text->vector cast), so writes go through these functions, which take the
-- embedding as text and cast `::vector` internally. The whole memory write is
-- one transaction: the intro row plus a full replacement of its chunks.
-- `mem` is the JSON of a `devctx_store::Memory` (snake_case keys) and MUST
-- already carry the team's `fingerprint`; `chunks` is `[{idx,text,emb}, ...]`
-- (each chunk's fingerprint column is filled from the `fp` parameter).
-- --------------------------------------------------------------------------
create or replace function devctx_write_memory(
    team uuid, mem jsonb, intro_emb text, chunks jsonb, fp text
) returns void language plpgsql security invoker as $$
begin
    if not devctx_is_member(team) then
        raise exception 'not a member of team %', team;
    end if;
    delete from memory_chunks where team_id = team and memory_id = (mem->>'id');
    insert into memories (
        team_id, id, title, content, memory_type, scope, project, topic_key, tags,
        author, repo, branch, files, revision_count, duplicate_count, normalized_hash,
        vector_id, session_id, created_at, updated_at, deleted_at, embedding, fingerprint
    ) values (
        team, mem->>'id', coalesce(mem->>'title',''), coalesce(mem->>'content',''),
        coalesce(mem->>'memory_type',''), coalesce(mem->>'scope',''),
        coalesce(mem->>'project',''), coalesce(mem->>'topic_key',''), coalesce(mem->>'tags',''),
        coalesce(mem->>'author',''), coalesce(mem->>'repo',''), coalesce(mem->>'branch',''),
        coalesce(mem->>'files',''), coalesce((mem->>'revision_count')::bigint,0),
        coalesce((mem->>'duplicate_count')::bigint,0), coalesce(mem->>'normalized_hash',''),
        coalesce(mem->>'vector_id',''), coalesce(mem->>'session_id',''),
        coalesce(mem->>'created_at',''), coalesce(mem->>'updated_at',''), mem->>'deleted_at',
        case when intro_emb = '' then null else intro_emb::vector end, fp
    )
    on conflict (team_id, id) do update set
        title=excluded.title, content=excluded.content, memory_type=excluded.memory_type,
        scope=excluded.scope, project=excluded.project, topic_key=excluded.topic_key,
        tags=excluded.tags, author=excluded.author, repo=excluded.repo, branch=excluded.branch,
        files=excluded.files, revision_count=excluded.revision_count,
        duplicate_count=excluded.duplicate_count, normalized_hash=excluded.normalized_hash,
        vector_id=excluded.vector_id, session_id=excluded.session_id,
        created_at=excluded.created_at, updated_at=excluded.updated_at,
        deleted_at=excluded.deleted_at, embedding=excluded.embedding, fingerprint=excluded.fingerprint;

    insert into memory_chunks (team_id, memory_id, chunk_idx, text, embedding, fingerprint)
    select team, mem->>'id', (c->>'idx')::int, coalesce(c->>'text',''),
           case when coalesce(c->>'emb','') = '' then null else (c->>'emb')::vector end,
           fp
    from jsonb_array_elements(chunks) as c;
end $$;

-- Counts of live memories under one reserved project key (e.g. `@global`).
create or replace function devctx_memory_stats(team uuid, project_key text)
returns table (memory_type text, n bigint)
language sql stable as $$
    select memory_type, count(*)::bigint
    from memories
    where team_id = team and deleted_at is null and project = project_key
    group by memory_type
    order by count(*) desc;
$$;

-- --------------------------------------------------------------------------
-- Row-level security: a member sees and writes only their team's rows.
-- --------------------------------------------------------------------------
alter table memories      enable row level security;
alter table memory_chunks enable row level security;
alter table projects      enable row level security;
alter table teams         enable row level security;
alter table team_members  enable row level security;

create policy memories_rw on memories
    using (devctx_is_member(team_id)) with check (devctx_is_member(team_id));
create policy memory_chunks_rw on memory_chunks
    using (devctx_is_member(team_id)) with check (devctx_is_member(team_id));
create policy projects_rw on projects
    using (devctx_is_member(team_id)) with check (devctx_is_member(team_id));
create policy teams_read on teams
    for select using (devctx_is_member(id));
create policy team_members_read on team_members
    for select using (devctx_is_member(team_id));

-- --------------------------------------------------------------------------
-- Realtime: publish memory changes so a connected dashboard can refresh by push
-- (the polling/SSE path does not need this, but it is harmless and future-proof).
-- --------------------------------------------------------------------------
do $$
begin
    if not exists (select 1 from pg_publication where pubname = 'supabase_realtime') then
        create publication supabase_realtime;
    end if;
end $$;
alter publication supabase_realtime add table memories;
alter publication supabase_realtime add table memory_chunks;
