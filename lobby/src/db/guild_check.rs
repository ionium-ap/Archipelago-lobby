//! Whether the owners of a room's YAMLs are members of the room's Discord server.
//!
//! The lobby can't see who is in a Discord server, the Discord bot can: it asks for the YAMLs
//! to check (`get_pending_guild_checks`) and sends back what it found
//! (`record_guild_checks`). The room's review tab shows the results.

use std::collections::HashMap;

use chrono::NaiveDateTime;
use diesel::dsl::{now, IntervalDsl};
use diesel::prelude::*;
use diesel::upsert::excluded;
use diesel_async::{AsyncPgConnection, RunQueryDsl};

use crate::db::{RoomId, YamlId};
use crate::error::Result;
use crate::schema::{rooms, yaml_guild_checks, yamls};

/// How long a check is taken as current, after which the YAML is checked again: an uploader
/// can leave the server, or join it, after uploading
pub const GUILD_RECHECK_AFTER_SECONDS: i64 = 60 * 60;

/// How long after a room closed its YAMLs are still checked again. The review goes on until
/// the room is generated, which is usually soon after it closes. A YAML that was never checked
/// for the room's server is checked however long ago the room closed.
pub const GUILD_RECHECK_AFTER_CLOSE_SECONDS: i64 = 7 * 24 * 60 * 60;

/// What the Discord bot found about a YAML's owner
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuildCheckStatus {
    Member,
    NotMember,
    /// A member who hasn't passed the server's membership screening yet
    Pending,
    /// The bot couldn't check: it isn't in the server
    BotNotInGuild,
    /// The bot couldn't check: the room's author isn't in the server, and the bot doesn't
    /// tell anyone who is in a server they aren't in themselves
    AuthorNotInGuild,
}

impl GuildCheckStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            GuildCheckStatus::Member => "member",
            GuildCheckStatus::NotMember => "not_member",
            GuildCheckStatus::Pending => "pending",
            GuildCheckStatus::BotNotInGuild => "bot_not_in_guild",
            GuildCheckStatus::AuthorNotInGuild => "author_not_in_guild",
        }
    }

    pub fn from_db(status: &str) -> Option<Self> {
        match status {
            "member" => Some(GuildCheckStatus::Member),
            "not_member" => Some(GuildCheckStatus::NotMember),
            "pending" => Some(GuildCheckStatus::Pending),
            "bot_not_in_guild" => Some(GuildCheckStatus::BotNotInGuild),
            "author_not_in_guild" => Some(GuildCheckStatus::AuthorNotInGuild),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Queryable, Selectable)]
#[diesel(table_name = yaml_guild_checks)]
pub struct GuildCheck {
    pub yaml_id: YamlId,
    pub room_id: RoomId,
    /// The server the owner was checked against
    pub guild_id: i64,
    /// Who was checked, the YAML's owner at the time
    pub owner_id: i64,
    pub status: String,
    pub checked_at: NaiveDateTime,
}

impl GuildCheck {
    /// The status, if the check is about the room's server and the YAML's owner as they are
    /// now, and has a status the lobby knows
    pub fn current_status(&self, guild_id: i64, owner_id: i64) -> Option<GuildCheckStatus> {
        if self.guild_id != guild_id || self.owner_id != owner_id {
            return None;
        }
        GuildCheckStatus::from_db(&self.status)
    }
}

/// A YAML whose owner the Discord bot is asked to check
#[derive(Debug, Clone, Queryable, serde::Serialize)]
pub struct PendingGuildCheck {
    pub yaml_id: YamlId,
    pub room_id: RoomId,
    pub guild_id: i64,
    pub owner_id: i64,
    /// The room's author, who has to be in the server for the bot to check anyone
    pub room_author_id: i64,
}

/// What the Discord bot found about a YAML's owner, as it sends it
#[derive(Debug, Clone, serde::Deserialize)]
pub struct GuildCheckResult {
    pub yaml_id: YamlId,
    pub guild_id: i64,
    pub owner_id: i64,
    pub status: GuildCheckStatus,
}

#[derive(Insertable)]
#[diesel(table_name = yaml_guild_checks)]
struct NewGuildCheck<'a> {
    yaml_id: YamlId,
    room_id: RoomId,
    guild_id: i64,
    owner_id: i64,
    status: &'a str,
}

/// The YAMLs to check, at most `limit`: those of the rooms with a Discord server that have no
/// check for the room's server and the YAML's owner as they are now, and then those whose
/// check is older than `GUILD_RECHECK_AFTER_SECONDS`, in rooms that closed less than
/// `GUILD_RECHECK_AFTER_CLOSE_SECONDS` ago. The ones never checked come first, then the oldest
/// checks. YAMLs without a known owner are left out.
#[tracing::instrument(skip(conn))]
pub async fn get_pending_guild_checks(
    limit: i64,
    conn: &mut AsyncPgConnection,
) -> Result<Vec<PendingGuildCheck>> {
    let never_checked = yaml_guild_checks::yaml_id.nullable().is_null();
    let other_guild = yaml_guild_checks::guild_id
        .nullable()
        .ne(rooms::discord_guild_id);
    let other_owner = yaml_guild_checks::owner_id
        .nullable()
        .ne(yamls::owner_id.nullable());
    let stale = yaml_guild_checks::checked_at
        .nullable()
        .lt(now.nullable() - GUILD_RECHECK_AFTER_SECONDS.seconds())
        .and(rooms::close_date.gt(now - GUILD_RECHECK_AFTER_CLOSE_SECONDS.seconds()));

    Ok(yamls::table
        .inner_join(rooms::table)
        .left_join(yaml_guild_checks::table.on(yaml_guild_checks::yaml_id.eq(yamls::id)))
        .filter(rooms::discord_guild_id.is_not_null())
        .filter(yamls::owner_id.gt(0))
        .filter(never_checked.or(other_guild).or(other_owner).or(stale))
        .order_by((
            yaml_guild_checks::checked_at.nullable().asc().nulls_first(),
            yamls::id.asc(),
        ))
        .limit(limit)
        .select((
            yamls::id,
            yamls::room_id,
            rooms::discord_guild_id.assume_not_null(),
            yamls::owner_id,
            rooms::author_id,
        ))
        .load(conn)
        .await?)
}

/// Stores what the Discord bot found, in place of earlier checks of the same YAMLs. Results
/// for YAMLs that are gone are left out, as are all but the last result for a YAML. Returns
/// how many were stored.
#[tracing::instrument(skip(results, conn), fields(results = results.len()))]
pub async fn record_guild_checks(
    results: &[GuildCheckResult],
    conn: &mut AsyncPgConnection,
) -> Result<usize> {
    let mut last_by_yaml = HashMap::new();
    for result in results {
        last_by_yaml.insert(result.yaml_id, result);
    }

    let rooms_by_yaml: HashMap<YamlId, RoomId> = yamls::table
        .filter(yamls::id.eq_any(last_by_yaml.keys().copied().collect::<Vec<_>>()))
        .select((yamls::id, yamls::room_id))
        .load::<(YamlId, RoomId)>(conn)
        .await?
        .into_iter()
        .collect();

    let checks = last_by_yaml
        .values()
        .filter_map(|result| {
            Some(NewGuildCheck {
                yaml_id: result.yaml_id,
                room_id: *rooms_by_yaml.get(&result.yaml_id)?,
                guild_id: result.guild_id,
                owner_id: result.owner_id,
                status: result.status.as_str(),
            })
        })
        .collect::<Vec<_>>();
    if checks.is_empty() {
        return Ok(0);
    }

    Ok(diesel::insert_into(yaml_guild_checks::table)
        .values(&checks)
        .on_conflict(yaml_guild_checks::yaml_id)
        .do_update()
        .set((
            yaml_guild_checks::room_id.eq(excluded(yaml_guild_checks::room_id)),
            yaml_guild_checks::guild_id.eq(excluded(yaml_guild_checks::guild_id)),
            yaml_guild_checks::owner_id.eq(excluded(yaml_guild_checks::owner_id)),
            yaml_guild_checks::status.eq(excluded(yaml_guild_checks::status)),
            yaml_guild_checks::checked_at.eq(now),
        ))
        .execute(conn)
        .await?)
}

/// The checks of the room's YAMLs, whichever server and owner they're about
#[tracing::instrument(skip(conn))]
pub async fn get_guild_checks(
    room_id: RoomId,
    conn: &mut AsyncPgConnection,
) -> Result<Vec<GuildCheck>> {
    Ok(yaml_guild_checks::table
        .filter(yaml_guild_checks::room_id.eq(room_id))
        .select(GuildCheck::as_select())
        .get_results(conn)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUSES: [GuildCheckStatus; 5] = [
        GuildCheckStatus::Member,
        GuildCheckStatus::NotMember,
        GuildCheckStatus::Pending,
        GuildCheckStatus::BotNotInGuild,
        GuildCheckStatus::AuthorNotInGuild,
    ];

    #[test]
    fn test_status_names_roundtrip() {
        for status in STATUSES {
            assert_eq!(GuildCheckStatus::from_db(status.as_str()), Some(status));
            // The bot sends the names the database has
            let json = serde_json::to_string(&status).unwrap();
            assert_eq!(json, format!("\"{}\"", status.as_str()));
            assert_eq!(
                serde_json::from_str::<GuildCheckStatus>(&json).unwrap(),
                status
            );
        }
        assert_eq!(GuildCheckStatus::from_db("nope"), None);
    }

    #[test]
    fn test_check_counts_for_its_server_and_owner_only() {
        let check = GuildCheck {
            yaml_id: serde_json::from_str("\"00000000-0000-0000-0000-000000000001\"").unwrap(),
            room_id: serde_json::from_str("\"00000000-0000-0000-0000-0000000000a1\"").unwrap(),
            guild_id: 111,
            owner_id: 20,
            status: "not_member".to_string(),
            checked_at: chrono::Utc::now().naive_utc(),
        };
        assert_eq!(
            check.current_status(111, 20),
            Some(GuildCheckStatus::NotMember)
        );
        assert_eq!(check.current_status(222, 20), None);
        assert_eq!(check.current_status(111, 30), None);

        let unknown = GuildCheck {
            status: "something_newer".to_string(),
            ..check
        };
        assert_eq!(unknown.current_status(111, 20), None);
    }
}
