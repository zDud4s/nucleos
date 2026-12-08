//! The voice session's Admin token (spec §5, D3).
//!
//! Entering voice mode mints one full Admin `api_tokens` row; leaving deletes it. The bearer is
//! held in daemon memory only (the session registry in `supervisor.rs`) and is never put in a
//! response, so the webview never sees it. Rotation: every mint first deletes every earlier
//! `voice-session-*` row, so at most one is alive and a crash's leftover dies on the next entry.
//! `auth::try_resolve` reads `api_tokens` on every request, so a deleted row stops working at once.

use sqlx::SqlitePool;

use crate::auth::{ApiTokenLevel, generate_uuid_v4, mint_api_token};

/// Every voice session token's row name starts with this.
pub const NAME_PREFIX: &str = "voice-session-";

/// A minted session token. `Debug` hides the bearer.
#[derive(Clone)]
pub struct SessionToken {
    /// The `api_tokens.name` row this token is; what `revoke` deletes.
    pub name: String,
    bearer: String,
}

impl std::fmt::Debug for SessionToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionToken")
            .field("name", &self.name)
            .field("bearer", &"<redacted>")
            .finish()
    }
}

impl SessionToken {
    /// The bearer, for the loopback client's `Authorization` header only.
    pub fn bearer(&self) -> &str {
        &self.bearer
    }
}

/// Mints the session's Admin token, revoking every earlier session token first.
pub async fn mint(pool: &SqlitePool) -> Result<SessionToken, sqlx::Error> {
    revoke_all(pool).await?;
    let name = format!("{NAME_PREFIX}{}", generate_uuid_v4());
    let (bearer, secret) = mint_api_token(&name);
    sqlx::query(
        "INSERT INTO api_tokens (name, token, access_level, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(&name)
    .bind(secret)
    .bind(ApiTokenLevel::Admin.as_str())
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    Ok(SessionToken { name, bearer })
}

/// Deletes one session token. `true` when a row was there to delete.
pub async fn revoke(pool: &SqlitePool, name: &str) -> Result<bool, sqlx::Error> {
    let done = sqlx::query("DELETE FROM api_tokens WHERE name = ?")
        .bind(name)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Deletes every voice session token, live or left over. Returns how many went.
pub async fn revoke_all(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let done = sqlx::query("DELETE FROM api_tokens WHERE substr(name, 1, ?) = ?")
        .bind(NAME_PREFIX.len() as i64)
        .bind(NAME_PREFIX)
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}
