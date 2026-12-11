//! `devctx-supabase` — a Supabase (Postgres + pgvector) backend for the central
//! store's shared memories and project registry.
//!
//! It is selected by the central config's `shared.backend: supabase`. The
//! `Central` type constructs a [`SupabaseStore`] (via [`open_from_env`]) and
//! routes its shared-memory and registry operations to it instead of the local
//! DuckDB store, so a whole team reads and writes one hosted store in real time.
//!
//! Credentials come from the environment, matching how the rest of the project
//! handles HTTP providers (`OPENAI_API_KEY`, `DEVCTX_EMBED_ENDPOINT`, …):
//! - [`ENV_URL`]  — the Supabase project URL (falls back to `shared.url`)
//! - [`ENV_KEY`]  — the API key (anon or service-role)
//! - [`ENV_TEAM`] — the team id (uuid) that scopes every row
//!
//! The SQL that provisions a project is in `migrations/0001_init.sql`.

pub mod client;
pub mod error;
pub mod store;

pub use client::SupabaseClient;
pub use error::{Result, SupabaseError};
pub use store::SupabaseStore;

/// Environment variable naming the Supabase project URL.
pub const ENV_URL: &str = "DEVCTX_SUPABASE_URL";
/// Environment variable carrying the Supabase API key.
pub const ENV_KEY: &str = "DEVCTX_SUPABASE_KEY";
/// Environment variable carrying the team id (uuid) that scopes every row.
pub const ENV_TEAM: &str = "DEVCTX_SUPABASE_TEAM";

/// Build a [`SupabaseStore`] from the environment, using `config_url` as the
/// project URL when [`ENV_URL`] is unset. `fingerprint` and `dimension` describe
/// the pinned embedding model and are resolved by the caller.
pub fn open_from_env(
    config_url: &str,
    fingerprint: String,
    dimension: usize,
) -> Result<SupabaseStore> {
    let url = std::env::var(ENV_URL)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| config_url.to_string());
    let key = std::env::var(ENV_KEY).unwrap_or_default();
    let team = std::env::var(ENV_TEAM).unwrap_or_default();
    SupabaseStore::new(&url, &key, &team, fingerprint, dimension)
}
