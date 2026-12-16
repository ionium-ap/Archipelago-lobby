//! Tokens that tools, such as apps and scripts on the user's computer, log in with, see
//! `views/auth.rs`.
//!
//! A token is `aplobby_` followed by 32 random bytes in base64url. Only its SHA-256 is stored: the
//! token is long and random, so a slow hash isn't needed. A token stops working once it hasn't
//! been used for [`API_TOKEN_UNUSED_DAYS`] days.

use base64::Engine;
use chrono::NaiveDateTime;
use diesel::dsl::{now, IntervalDsl};
use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::Result;
use crate::schema::api_tokens;

pub const API_TOKEN_PREFIX: &str = "aplobby_";
pub const API_TOKEN_UNUSED_DAYS: i32 = 90;
/// Longest label a tool can give its login, such as "Generator on my-laptop"
pub const API_TOKEN_MAX_LABEL: usize = 64;

#[derive(Queryable, Selectable, Debug)]
#[diesel(table_name = api_tokens)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct ApiToken {
    pub id: Uuid,
    pub label: String,
    pub created_at: NaiveDateTime,
    pub last_used_at: NaiveDateTime,
}

impl ApiToken {
    /// When the token stops working unless it's used before then
    pub fn expires_at(&self) -> NaiveDateTime {
        self.last_used_at + chrono::Duration::days(API_TOKEN_UNUSED_DAYS.into())
    }
}

#[derive(Insertable)]
#[diesel(table_name = api_tokens)]
struct NewApiToken<'a> {
    user_id: i64,
    token_hash: &'a [u8],
    label: &'a str,
}

/// A new random token, and the hash to store for it
pub fn generate_api_token() -> Result<(String, Vec<u8>)> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("No randomness available: {e}"))?;
    let token = format!(
        "{API_TOKEN_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    );
    let hash = hash_api_token(&token);
    Ok((token, hash))
}

pub fn hash_api_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// Creates a token for the user, and returns it. It can't be read back later.
#[tracing::instrument(skip(conn))]
pub async fn create_api_token(
    user_id: i64,
    label: &str,
    conn: &mut AsyncPgConnection,
) -> Result<String> {
    let (token, hash) = generate_api_token()?;

    // Expired tokens can't be used any more, so this is a good time to forget them
    diesel::delete(
        api_tokens::table
            .filter(api_tokens::user_id.eq(user_id))
            .filter(api_tokens::last_used_at.lt(now - API_TOKEN_UNUSED_DAYS.days())),
    )
    .execute(conn)
    .await?;

    diesel::insert_into(api_tokens::table)
        .values(NewApiToken {
            user_id,
            token_hash: &hash,
            label,
        })
        .execute(conn)
        .await?;

    Ok(token)
}

/// How old a token's `last_used_at` gets before a use of it is written down. A tool polling the
/// lobby every few seconds would otherwise write the token's row on each request.
const LAST_USED_REFRESH_MINUTES: i32 = 1;

/// The user a token belongs to, if it's one that still works. Using it keeps it working for
/// another [`API_TOKEN_UNUSED_DAYS`] days, counted from its last use to within
/// [`LAST_USED_REFRESH_MINUTES`].
#[tracing::instrument(skip_all)]
pub async fn use_api_token(token: &str, conn: &mut AsyncPgConnection) -> Result<Option<i64>> {
    if !token.starts_with(API_TOKEN_PREFIX) {
        return Ok(None);
    }

    let last_used_is_stale = api_tokens::last_used_at.lt(now - LAST_USED_REFRESH_MINUTES.minutes());
    let Some((id, user_id, stale)) = api_tokens::table
        .filter(api_tokens::token_hash.eq(hash_api_token(token)))
        .filter(api_tokens::last_used_at.gt(now - API_TOKEN_UNUSED_DAYS.days()))
        .select((api_tokens::id, api_tokens::user_id, last_used_is_stale))
        .get_result::<(Uuid, i64, bool)>(conn)
        .await
        .optional()?
    else {
        return Ok(None);
    };

    if stale {
        // Checked again, so that of the requests that arrive together, only one writes
        diesel::update(api_tokens::table.find(id).filter(last_used_is_stale))
            .set(api_tokens::last_used_at.eq(now))
            .execute(conn)
            .await?;
    }

    Ok(Some(user_id))
}

/// The user's tokens that still work, most recently used first
#[tracing::instrument(skip(conn))]
pub async fn list_api_tokens(user_id: i64, conn: &mut AsyncPgConnection) -> Result<Vec<ApiToken>> {
    Ok(api_tokens::table
        .filter(api_tokens::user_id.eq(user_id))
        .filter(api_tokens::last_used_at.gt(now - API_TOKEN_UNUSED_DAYS.days()))
        .order(api_tokens::last_used_at.desc())
        .select(ApiToken::as_select())
        .load(conn)
        .await?)
}

/// Revokes one of the user's tokens. Returns whether there was one to revoke.
#[tracing::instrument(skip(conn))]
pub async fn revoke_api_token(
    user_id: i64,
    token_id: Uuid,
    conn: &mut AsyncPgConnection,
) -> Result<bool> {
    let deleted = diesel::delete(
        api_tokens::table
            .filter(api_tokens::id.eq(token_id))
            .filter(api_tokens::user_id.eq(user_id)),
    )
    .execute(conn)
    .await?;

    Ok(deleted > 0)
}

/// Revokes the token itself, for a tool logging out. Returns whether there was one to revoke.
#[tracing::instrument(skip_all)]
pub async fn revoke_api_token_by_value(token: &str, conn: &mut AsyncPgConnection) -> Result<bool> {
    let deleted =
        diesel::delete(api_tokens::table.filter(api_tokens::token_hash.eq(hash_api_token(token))))
            .execute(conn)
            .await?;

    Ok(deleted > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generated_tokens() {
        let (token, hash) = generate_api_token().unwrap();
        assert!(token.starts_with(API_TOKEN_PREFIX));
        // 32 bytes in base64url without padding
        assert_eq!(token.len(), API_TOKEN_PREFIX.len() + 43);
        assert!(token[API_TOKEN_PREFIX.len()..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_eq!(hash, hash_api_token(&token));
        assert_eq!(hash.len(), 32);

        let (other, other_hash) = generate_api_token().unwrap();
        assert_ne!(token, other);
        assert_ne!(hash, other_hash);
    }
}
