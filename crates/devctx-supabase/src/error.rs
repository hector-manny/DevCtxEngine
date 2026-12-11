//! Errors for the Supabase-backed shared store.

use thiserror::Error;

/// What can go wrong talking to Supabase.
#[derive(Debug, Error)]
pub enum SupabaseError {
    /// A required setting (URL, key, team) was missing from the environment.
    #[error("supabase is not configured: {0}")]
    NotConfigured(String),
    /// The HTTP request failed, or Supabase answered with a non-2xx status.
    #[error("supabase request failed: {0}")]
    Http(String),
    /// The response body was not the JSON shape expected.
    #[error("unexpected supabase response: {0}")]
    BadResponse(String),
    /// Embedding the content/query failed.
    #[error(transparent)]
    Embed(#[from] devctx_embed::EmbedError),
    /// A write was refused because its embedding fingerprint does not match the
    /// team's pinned one — the silent-mismatch guard, surfaced loudly.
    #[error("embedding fingerprint mismatch: team pinned `{pinned}`, this build produces `{active}`; re-embed or align the model before writing")]
    FingerprintMismatch {
        /// The fingerprint the team's store was created with.
        pinned: String,
        /// The fingerprint this process would produce.
        active: String,
    },
}

/// Convenience alias.
pub type Result<T> = std::result::Result<T, SupabaseError>;
