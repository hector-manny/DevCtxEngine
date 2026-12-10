//! The Supabase-backed shared store.
//!
//! It stands in for the DuckDB central store when the team shares its `group`
//! and `global` memories (and its project registry) through a hosted Supabase
//! project. The memory semantics are kept identical to the DuckDB path: the same
//! deduplication key and id (reused from `devctx-memory`), the same intro/chunk
//! embedding split, and the same `0.5` intro/chunk blend on recall.
//!
//! Embeddings are computed by the caller's `EmbeddingProvider` (an API provider,
//! so every teammate produces identical vectors) and passed down. Writes go
//! through SQL functions that cast the embedding text to `vector`, because raw
//! PostgREST cannot insert into a `vector` column.

use devctx_chunk::{memory_chunks, MemoryChunkConfig};
use devctx_embed::EmbeddingProvider;
use devctx_memory::{
    identity_project, memory_id, normalize, sha_hex, RecalledMemory, RememberRequest,
    RememberResult, RememberStatus,
};
use devctx_store::{Memory, MemoryStats, ProjectIndexStats, ProjectRecord};
use serde_json::{json, Value};

use crate::client::SupabaseClient;
use crate::error::{Result, SupabaseError};

/// Blend weight for the intro vector vs the best body chunk — mirrors
/// `devctx_memory`'s `BLEND_ALPHA` so recall ranks the same on either backend.
const BLEND_ALPHA: f32 = 0.5;

/// The columns of the `memories` table that map 1:1 to `devctx_store::Memory`.
/// Selected explicitly so the big `embedding`/`fingerprint`/`team_id` columns
/// never come back over the wire and the row deserializes straight into `Memory`.
const MEM_COLS: &str = "id,title,content,memory_type,scope,project,topic_key,tags,author,\
repo,branch,files,revision_count,duplicate_count,normalized_hash,vector_id,session_id,\
created_at,updated_at,deleted_at";

/// A shared store backed by one Supabase project and one team.
pub struct SupabaseStore {
    client: SupabaseClient,
    team: String,
    /// The embedding fingerprint this process would produce. Written with every
    /// row and checked against what the team already stored.
    fingerprint: String,
    dimension: usize,
}

impl SupabaseStore {
    /// Build from the project URL, API key, team id, the active embedding
    /// fingerprint and dimension (the last two resolved by the caller from the
    /// pinned memory model).
    pub fn new(
        url: &str,
        key: &str,
        team: &str,
        fingerprint: String,
        dimension: usize,
    ) -> Result<Self> {
        if url.is_empty() {
            return Err(SupabaseError::NotConfigured("DEVCTX_SUPABASE_URL".into()));
        }
        if key.is_empty() {
            return Err(SupabaseError::NotConfigured("DEVCTX_SUPABASE_KEY".into()));
        }
        if team.is_empty() {
            return Err(SupabaseError::NotConfigured("DEVCTX_SUPABASE_TEAM".into()));
        }
        Ok(Self {
            client: SupabaseClient::new(url, key),
            team: team.to_string(),
            fingerprint,
            dimension,
        })
    }

    /// The vector dimension this store expects.
    pub fn dimension(&self) -> usize {
        self.dimension
    }

    /// Whether the backing project answers.
    pub fn healthy(&self) -> bool {
        self.client.healthy()
    }

    fn eq_team(&self) -> (&'static str, String) {
        ("team_id", format!("eq.{}", self.team))
    }

    // --- memories ---

    /// Guard the silent cross-model mismatch: if the team already stored a
    /// memory, its fingerprint must equal this process's. An empty store adopts
    /// whatever the first writer uses.
    fn ensure_fingerprint(&self) -> Result<()> {
        let rows = self.client.select(
            "memories",
            &[
                ("select", "fingerprint".into()),
                self.eq_team(),
                ("limit", "1".into()),
            ],
        )?;
        if let Some(fp) = rows
            .first()
            .and_then(|r| r.get("fingerprint"))
            .and_then(Value::as_str)
        {
            if !fp.is_empty() && fp != self.fingerprint {
                return Err(SupabaseError::FingerprintMismatch {
                    pinned: fp.to_string(),
                    active: self.fingerprint.clone(),
                });
            }
        }
        Ok(())
    }

    /// Store (or update) a shared memory, deduplicating by topic or content —
    /// the Supabase equivalent of `devctx_memory::remember`.
    pub fn remember(
        &self,
        embedder: &dyn EmbeddingProvider,
        req: &RememberRequest,
    ) -> Result<RememberResult> {
        if embedder.dimension() != self.dimension {
            return Err(SupabaseError::BadResponse(format!(
                "embedder dimension {} does not match the team's {}",
                embedder.dimension(),
                self.dimension
            )));
        }
        self.ensure_fingerprint()?;

        let normalized_hash = sha_hex(&normalize(&req.content));
        let project = identity_project(req);

        let existing = if !req.topic_key.is_empty() {
            self.find_by_topic(&project, &req.topic_key)?
        } else {
            self.get_memory(&memory_id(&project, &normalized_hash))?
                .filter(|m| m.deleted_at.is_none())
        };

        // Identical content already present: bump the duplicate counter without
        // re-embedding. Scalar columns only, so a plain PATCH is enough.
        if let Some(ex) = &existing {
            if ex.normalized_hash == normalized_hash {
                let mut m = ex.clone();
                m.duplicate_count += 1;
                m.updated_at = req.now.clone();
                self.client.patch(
                    "memories",
                    &[self.eq_team(), ("id", format!("eq.{}", m.id))],
                    json!({ "duplicate_count": m.duplicate_count, "updated_at": m.updated_at }),
                )?;
                return Ok(RememberResult {
                    memory: m,
                    status: RememberStatus::Duplicate,
                });
            }
        }

        let (id, created_at, revision_count, status) = match &existing {
            Some(ex) => (
                ex.id.clone(),
                ex.created_at.clone(),
                ex.revision_count + 1,
                RememberStatus::Revised,
            ),
            None => (
                memory_id(&project, &normalized_hash),
                req.now.clone(),
                0,
                RememberStatus::Created,
            ),
        };

        let memory = Memory {
            id: id.clone(),
            title: req.title.clone(),
            content: req.content.clone(),
            memory_type: req.memory_type.clone(),
            scope: req.scope.clone(),
            project,
            topic_key: req.topic_key.clone(),
            tags: req.tags.clone(),
            author: req.author.clone(),
            repo: req.repo.clone(),
            branch: req.branch.clone(),
            files: req.files.clone(),
            revision_count,
            duplicate_count: existing.as_ref().map(|e| e.duplicate_count).unwrap_or(0),
            normalized_hash,
            vector_id: id,
            session_id: req.session_id.clone(),
            created_at,
            updated_at: req.now.clone(),
            deleted_at: None,
        };

        // Intro vector (chunk 0) lives on the memory row; the body windows
        // (chunk 1..) become `memory_chunks` rows — the same split the DuckDB
        // path writes into the `vectors` table at levels memory/memory_chunk.
        let chunks = memory_chunks(&memory.title, &memory.content, &MemoryChunkConfig::default());
        let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
        let vectors = embedder.embed(&texts)?;

        let intro_emb = vectors.first().map(|v| vec_literal(v)).unwrap_or_default();
        let chunk_json: Vec<Value> = chunks
            .iter()
            .zip(&vectors)
            .enumerate()
            .skip(1)
            .map(|(idx, (c, v))| {
                json!({ "idx": idx, "text": c.text, "emb": vec_literal(v) })
            })
            .collect();

        let mem_json = serde_json::to_value(&memory)
            .map_err(|e| SupabaseError::BadResponse(e.to_string()))?;
        self.client.rpc(
            "devctx_write_memory",
            json!({
                "team": self.team,
                "mem": mem_json,
                "intro_emb": intro_emb,
                "chunks": Value::Array(chunk_json),
                "fp": self.fingerprint,
            }),
        )?;

        Ok(RememberResult { memory, status })
    }

    /// Recall from one reserved project key (`@global` or `@group:<name>`),
    /// blending intro and best-chunk similarity exactly as the DuckDB path does.
    pub fn recall_in(
        &self,
        embedder: &dyn EmbeddingProvider,
        project_key: &str,
        query: &str,
        repo: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RecalledMemory>> {
        let qvec = embedder.embed_query(query)?;
        let fetch_k = (limit * 8).max(40);
        let resp = self.client.rpc(
            "match_memories",
            json!({
                "query_embedding": vec_literal(&qvec),
                "team": self.team,
                "project_key": project_key,
                "repo_filter": repo,
                "match_count": fetch_k,
            }),
        )?;
        let rows = resp.as_array().cloned().unwrap_or_default();

        // Collapse per memory: intro score and best chunk score.
        let mut intro: std::collections::HashMap<String, f32> = std::collections::HashMap::new();
        let mut best_chunk: std::collections::HashMap<String, f32> =
            std::collections::HashMap::new();
        for row in &rows {
            let id = row.get("memory_id").and_then(Value::as_str).unwrap_or("");
            let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
            let score = row.get("score").and_then(Value::as_f64).unwrap_or(0.0) as f32;
            if id.is_empty() {
                continue;
            }
            let map = if kind == "intro" {
                &mut intro
            } else {
                &mut best_chunk
            };
            let e = map.entry(id.to_string()).or_insert(f32::MIN);
            *e = e.max(score);
        }

        let mut bases: Vec<String> = intro.keys().chain(best_chunk.keys()).cloned().collect();
        bases.sort();
        bases.dedup();
        if bases.is_empty() {
            return Ok(Vec::new());
        }

        let mems = self.memories_by_ids(&bases)?;
        let mut out = Vec::new();
        for m in mems {
            if m.deleted_at.is_some() {
                continue;
            }
            let score = blend(
                intro.get(&m.id).copied(),
                best_chunk.get(&m.id).copied(),
            );
            out.push(RecalledMemory { memory: m, score });
        }
        out.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        out.truncate(limit);
        Ok(out)
    }

    /// Live memories across every shared space (`@global` and every `@group:*`).
    /// `limit` of zero means all of them.
    pub fn shared_memories(&self, limit: usize) -> Result<Vec<Memory>> {
        let mut params = vec![
            ("select", MEM_COLS.to_string()),
            self.eq_team(),
            ("deleted_at", "is.null".into()),
            (
                "or",
                "(project.eq.@global,project.like.@group:*)".into(),
            ),
            ("order", "updated_at.desc".into()),
        ];
        if limit > 0 {
            params.push(("limit", limit.to_string()));
        }
        let rows = self.client.select("memories", &params)?;
        parse_memories(rows)
    }

    /// Counts of live global memories, total and per type.
    pub fn memory_stats(&self) -> Result<MemoryStats> {
        let resp = self.client.rpc(
            "devctx_memory_stats",
            json!({ "team": self.team, "project_key": devctx_memory::GLOBAL_PROJECT }),
        )?;
        let rows = resp.as_array().cloned().unwrap_or_default();
        let mut by_type = Vec::new();
        let mut total = 0i64;
        for r in &rows {
            let t = r
                .get("memory_type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let n = r.get("n").and_then(Value::as_i64).unwrap_or(0);
            total += n;
            by_type.push((t, n));
        }
        Ok(MemoryStats { total, by_type })
    }

    /// Fetch one memory by id (including soft-deleted ones).
    pub fn get_memory(&self, id: &str) -> Result<Option<Memory>> {
        let rows = self.client.select(
            "memories",
            &[
                ("select", MEM_COLS.into()),
                self.eq_team(),
                ("id", format!("eq.{id}")),
                ("limit", "1".into()),
            ],
        )?;
        Ok(parse_memories(rows)?.into_iter().next())
    }

    /// Permanently delete a memory and its chunks (the FK cascades the chunks).
    pub fn forget_memory(&self, id: &str) -> Result<bool> {
        let existed = self.get_memory(id)?.is_some();
        if existed {
            self.client.delete(
                "memories",
                &[self.eq_team(), ("id", format!("eq.{id}"))],
            )?;
        }
        Ok(existed)
    }

    /// Shared memories whose content or `files` field mentions `label`.
    pub fn memories_mentioning(&self, label: &str, limit: usize) -> Result<Vec<Memory>> {
        let needle = format!("*{label}*");
        let rows = self.client.select(
            "memories",
            &[
                ("select", MEM_COLS.into()),
                self.eq_team(),
                ("deleted_at", "is.null".into()),
                (
                    "or",
                    format!("(content.ilike.{needle},files.ilike.{needle})"),
                ),
                ("limit", limit.to_string()),
            ],
        )?;
        parse_memories(rows)
    }

    fn find_by_topic(&self, project: &str, topic: &str) -> Result<Option<Memory>> {
        let rows = self.client.select(
            "memories",
            &[
                ("select", MEM_COLS.into()),
                self.eq_team(),
                ("project", format!("eq.{project}")),
                ("topic_key", format!("eq.{topic}")),
                ("deleted_at", "is.null".into()),
                ("order", "updated_at.desc".into()),
                ("limit", "1".into()),
            ],
        )?;
        Ok(parse_memories(rows)?.into_iter().next())
    }

    fn memories_by_ids(&self, ids: &[String]) -> Result<Vec<Memory>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let list = ids.join(",");
        let rows = self.client.select(
            "memories",
            &[
                ("select", MEM_COLS.into()),
                self.eq_team(),
                ("id", format!("in.({list})")),
            ],
        )?;
        parse_memories(rows)
    }

    // --- project registry ---

    /// Insert or replace a project row (keyed by name within the team).
    pub fn upsert_project(&self, p: &ProjectRecord) -> Result<()> {
        self.client
            .insert("projects", json!([project_to_json(p, &self.team)]), true)?;
        Ok(())
    }

    /// Fetch one project by name.
    pub fn get_project(&self, name: &str) -> Result<Option<ProjectRecord>> {
        let rows = self.client.select(
            "projects",
            &[
                ("select", "*".into()),
                self.eq_team(),
                ("name", format!("eq.{name}")),
                ("limit", "1".into()),
            ],
        )?;
        Ok(rows.first().map(project_from_json))
    }

    /// Fetch one project by its repository path.
    pub fn find_project_by_path(&self, path: &str) -> Result<Option<ProjectRecord>> {
        let rows = self.client.select(
            "projects",
            &[
                ("select", "*".into()),
                self.eq_team(),
                ("path", format!("eq.{path}")),
                ("limit", "1".into()),
            ],
        )?;
        Ok(rows.first().map(project_from_json))
    }

    /// List projects, newest-registered first — active-only unless asked.
    pub fn list_projects(&self, include_inactive: bool) -> Result<Vec<ProjectRecord>> {
        let mut params = vec![
            ("select", "*".to_string()),
            self.eq_team(),
            ("order", "name.asc".into()),
        ];
        if !include_inactive {
            params.push(("active", "eq.true".into()));
        }
        let rows = self.client.select("projects", &params)?;
        Ok(rows.iter().map(project_from_json).collect())
    }

    /// Delete a project row by name. Returns whether one existed.
    pub fn delete_project(&self, name: &str) -> Result<bool> {
        let existed = self.get_project(name)?.is_some();
        if existed {
            self.client.delete(
                "projects",
                &[self.eq_team(), ("name", format!("eq.{name}"))],
            )?;
        }
        Ok(existed)
    }

    /// Hide a project from the default listing, keeping its row.
    pub fn set_project_active(&self, name: &str, active: bool, now: &str) -> Result<bool> {
        let existed = self.get_project(name)?.is_some();
        if existed {
            self.client.patch(
                "projects",
                &[self.eq_team(), ("name", format!("eq.{name}"))],
                json!({ "active": active, "updated_at": now }),
            )?;
        }
        Ok(existed)
    }

    /// Record what an indexing run produced for a project.
    pub fn update_project_index_stats(
        &self,
        name: &str,
        stats: &ProjectIndexStats,
        now: &str,
    ) -> Result<bool> {
        let existed = self.get_project(name)?.is_some();
        if existed {
            self.client.patch(
                "projects",
                &[self.eq_team(), ("name", format!("eq.{name}"))],
                json!({
                    "last_commit": stats.commit,
                    "last_branch": stats.branch,
                    "file_count": stats.files,
                    "symbol_count": stats.symbols,
                    "chunk_count": stats.chunks,
                    "last_indexed_at": now,
                    "updated_at": now,
                }),
            )?;
        }
        Ok(existed)
    }
}

fn blend(intro: Option<f32>, chunk: Option<f32>) -> f32 {
    match (intro, chunk) {
        (Some(i), Some(c)) => BLEND_ALPHA * i + (1.0 - BLEND_ALPHA) * c,
        (Some(i), None) => i,
        (None, Some(c)) => c,
        (None, None) => 0.0,
    }
}

/// Format a vector as a pgvector text literal `[a,b,c]`.
fn vec_literal(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 8 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&x.to_string());
    }
    s.push(']');
    s
}

/// Deserialize a batch of `memories` rows (each a `Memory`-shaped object).
fn parse_memories(rows: Vec<Value>) -> Result<Vec<Memory>> {
    rows.into_iter()
        .map(|r| serde_json::from_value::<Memory>(r).map_err(|e| SupabaseError::BadResponse(e.to_string())))
        .collect()
}

/// `ProjectRecord` has no serde derive, so map it to/from JSON by hand — the keys
/// are the `projects` table columns plus `team_id`.
fn project_to_json(p: &ProjectRecord, team: &str) -> Value {
    json!({
        "team_id": team,
        "name": p.name,
        "path": p.path,
        "config_path": p.config_path,
        "db_path": p.db_path,
        "embed_provider": p.embed_provider,
        "embed_model": p.embed_model,
        "embed_dim": p.embed_dim,
        "description": p.description,
        "tags": p.tags,
        "last_commit": p.last_commit,
        "last_branch": p.last_branch,
        "last_indexed_at": p.last_indexed_at,
        "file_count": p.file_count,
        "symbol_count": p.symbol_count,
        "chunk_count": p.chunk_count,
        "registered_at": p.registered_at,
        "updated_at": p.updated_at,
        "active": p.active,
    })
}

fn project_from_json(v: &Value) -> ProjectRecord {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let i = |k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0);
    ProjectRecord {
        name: s("name"),
        path: s("path"),
        config_path: s("config_path"),
        db_path: s("db_path"),
        embed_provider: s("embed_provider"),
        embed_model: s("embed_model"),
        embed_dim: i("embed_dim"),
        description: s("description"),
        tags: s("tags"),
        last_commit: s("last_commit"),
        last_branch: s("last_branch"),
        last_indexed_at: s("last_indexed_at"),
        file_count: i("file_count"),
        symbol_count: i("symbol_count"),
        chunk_count: i("chunk_count"),
        registered_at: s("registered_at"),
        updated_at: s("updated_at"),
        active: v.get("active").and_then(Value::as_bool).unwrap_or(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vec_literal_formats_a_pgvector() {
        assert_eq!(vec_literal(&[1.0, 2.5, -3.0]), "[1,2.5,-3]");
        assert_eq!(vec_literal(&[]), "[]");
    }

    #[test]
    fn blend_matches_the_duckdb_formula() {
        assert_eq!(blend(Some(1.0), Some(0.0)), 0.5);
        assert_eq!(blend(Some(0.8), None), 0.8);
        assert_eq!(blend(None, Some(0.4)), 0.4);
        assert_eq!(blend(None, None), 0.0);
    }

    #[test]
    fn project_round_trips_through_json() {
        let p = ProjectRecord {
            name: "api".into(),
            path: "/code/api".into(),
            embed_dim: 1536,
            file_count: 42,
            active: true,
            ..Default::default()
        };
        let back = project_from_json(&project_to_json(&p, "team-1"));
        assert_eq!(back.name, "api");
        assert_eq!(back.path, "/code/api");
        assert_eq!(back.embed_dim, 1536);
        assert_eq!(back.file_count, 42);
        assert!(back.active);
    }

    #[test]
    fn a_memory_row_deserializes_into_memory() {
        let row = json!({
            "id": "mem_x", "title": "t", "content": "c", "memory_type": "insight",
            "scope": "global", "project": "@global", "topic_key": "", "tags": "",
            "author": "", "repo": "api", "branch": "", "files": "",
            "revision_count": 0, "duplicate_count": 1, "normalized_hash": "h",
            "vector_id": "mem_x", "session_id": "", "created_at": "1", "updated_at": "2",
            "deleted_at": null
        });
        let mems = parse_memories(vec![row]).unwrap();
        assert_eq!(mems.len(), 1);
        assert_eq!(mems[0].id, "mem_x");
        assert_eq!(mems[0].duplicate_count, 1);
        assert!(mems[0].deleted_at.is_none());
    }
}
