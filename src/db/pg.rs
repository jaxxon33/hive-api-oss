//! The Postgres implementation of [`RelayData`].

use futures_util::future::BoxFuture;
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::AssertSqlSafe;
use sqlx::Row;

use super::sql::{self, fill};
use super::{FactsCache, MemberRow, RelayData, TriageRows};
use crate::error::{Error, Res};
use crate::hex_id::{assert_hex64, assert_hex_pubkey, assert_uuid};

/// Postgres-backed relay reader. Sessions are read-only, in UTC (so
/// timestamps render exactly as buzz-ui's `psql` showed them on a UTC server)
/// and capped at 30 s per statement, like buzz-ui's exec timeout.
#[derive(Clone)]
pub struct PgRelay {
    pool: PgPool,
    community: String,
    owner: String,
    /// Other pubkeys that post as the owner (e.g. an Apple TV's own key).
    aliases: std::sync::Arc<std::sync::RwLock<Vec<String>>>,
    /// Profile rows, reused briefly: every triage, thread and agent read needs
    /// them and names rarely change.
    profiles: std::sync::Arc<FactsCache<Vec<(String, String)>>>,
}

/// How long profile names may be reused.
const PROFILES_TTL_MS: i64 = 30_000;

impl PgRelay {
    /// Connect to the relay database.
    pub async fn connect(database_url: &str, community: &str, owner: &str) -> Res<Self> {
        Self::connect_with_aliases(database_url, community, owner, &[]).await
    }

    /// Connect, counting `aliases` as the owner in triage.
    pub async fn connect_with_aliases(
        database_url: &str,
        community: &str,
        owner: &str,
        aliases: &[String],
    ) -> Res<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(6)
            .after_connect(|conn, _meta| {
                Box::pin(async move {
                    sqlx::query("SET TIME ZONE 'UTC'").execute(&mut *conn).await?;
                    sqlx::query("SET default_transaction_read_only = on").execute(&mut *conn).await?;
                    Ok(())
                })
            })
            .connect(database_url)
            .await?;
        Self::new(pool, community, owner)?.with_aliases(aliases)
    }

    /// Wrap an existing pool (the integration tests do).
    pub fn new(pool: PgPool, community: &str, owner: &str) -> Res<Self> {
        Ok(Self {
            pool,
            community: assert_uuid(community)?,
            owner: assert_hex_pubkey(owner)?,
            aliases: Default::default(),
            profiles: std::sync::Arc::new(FactsCache::new(PROFILES_TTL_MS)),
        })
    }

    /// Count these pubkeys as the owner in triage (posts, mentions, assignees).
    pub fn with_aliases(self, aliases: &[String]) -> Res<Self> {
        self.replace_aliases(aliases)?;
        Ok(self)
    }

    fn replace_aliases(&self, aliases: &[String]) -> Res<()> {
        let mut checked = aliases.iter().map(|a| assert_hex_pubkey(a)).collect::<Res<Vec<_>>>()?;
        checked.retain(|a| *a != self.owner);
        checked.sort();
        checked.dedup();
        *self.aliases.write().map_err(|_| crate::error::Error::new("alias lock poisoned"))? = checked;
        Ok(())
    }

    fn owners(&self) -> Vec<String> {
        let aliases = self.aliases.read().map(|a| a.clone()).unwrap_or_default();
        std::iter::once(self.owner.clone()).chain(aliases).collect()
    }

    /// Substitute the owner tokens: `__OWNER__` (the owner alone) and the
    /// owner-plus-aliases forms used by the triage facts.
    fn fill_owners(&self, sql: String) -> String {
        let owners = self.owners();
        let decoded = owners.iter().map(|o| format!("decode('{o}', 'hex')")).collect::<Vec<_>>().join(", ");
        let texts = owners.iter().map(|o| format!("'{o}'")).collect::<Vec<_>>().join(", ");
        let mention = |column: &str| {
            let p_terms: Vec<String> =
                owners.iter().map(|o| format!("{column} @> '[[\"p\",\"{o}\"]]'::jsonb")).collect();
            let wf_terms: Vec<String> =
                owners.iter().map(|o| format!("{column} @> '[[\"buzz:workflow-mention\",\"{o}\"]]'::jsonb")).collect();
            format!(
                "((NOT ({column} @> '[[\"buzz:workflow\",\"true\"]]'::jsonb) AND ({})) OR ({}))",
                p_terms.join(" OR "),
                wf_terms.join(" OR ")
            )
        };
        fill(
            &sql,
            &[
                ("OWNERS", &decoded),
                ("OWNER_TEXTS", &texts),
                ("OWNER_MENTION_EV", &mention("ev.tags")),
                ("OWNER_MENTION", &mention("tags")),
            ],
        )
    }

    /// Run statements in one read-only transaction. `triage` adds the triage
    /// query's planner and sort-memory settings.
    async fn read(&self, statements: &[String], triage: bool) -> Res<Vec<Vec<sqlx::postgres::PgRow>>> {
        self.run(statements, triage, false).await
    }

    /// [`Self::read`] for statements whose text never changes while the server
    /// runs. They are prepared once per connection, so Postgres keeps the plan:
    /// planning these over the partitioned events table costs more than
    /// running most of them. Statements that embed a thread, channel or search
    /// term must use [`Self::read`], or they would fill the statement cache.
    async fn read_prepared(&self, statements: &[String], triage: bool) -> Res<Vec<Vec<sqlx::postgres::PgRow>>> {
        self.run(statements, triage, true).await
    }

    async fn run(&self, statements: &[String], triage: bool, prepared: bool) -> Res<Vec<Vec<sqlx::postgres::PgRow>>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY").execute(&mut *tx).await?;
        sqlx::query("SET LOCAL statement_timeout = 30000").execute(&mut *tx).await?;
        if triage {
            sqlx::query(sql::SET_NESTLOOP_OFF).execute(&mut *tx).await?;
            sqlx::query(sql::SET_TRIAGE_WORK_MEM).execute(&mut *tx).await?;
        }
        let mut out = Vec::new();
        for statement in statements {
            // Audited: every statement is a constant template whose only
            // interpolated values passed assert_uuid / assert_hex64.
            out.push(if prepared {
                sqlx::query(AssertSqlSafe(statement.clone())).persistent(true).fetch_all(&mut *tx).await?
            } else {
                sqlx::raw_sql(AssertSqlSafe(statement.as_str())).fetch_all(&mut *tx).await?
            });
        }
        tx.rollback().await?;
        Ok(out)
    }

    /// Resolve the core relay columns and SELECT grants without fetching messages.
    /// Use the same role, search path, read-only transaction and timeout as normal reads.
    pub async fn verify_schema(&self) -> Res<()> {
        const CHECK: &str = r#"
SELECT e.community_id, e.id, e.channel_id, e.created_at, e.pubkey, e.kind, e.tags,
       e.content, e.deleted_at, e.search_tsv, e.d_tag,
       tm.community_id, tm.event_id, tm.event_created_at, tm.channel_id,
       tm.root_event_id, tm.parent_event_id,
       c.community_id, c.id, c.name, c.channel_type, c.visibility, c.created_at,
       c.archived_at, c.deleted_at, c.participant_hash
FROM events e, thread_metadata tm, channels c
WHERE FALSE
"#;
        self.read(&[CHECK.to_owned()], false).await?;
        Ok(())
    }

    /// The underlying pool (the integration tests use it to prove writes fail).
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The settings the triage read runs under: `enable_nestloop`,
    /// `transaction_read_only`, `TimeZone`, the statement timeout and `work_mem`.
    pub async fn probe_settings(&self) -> Res<Vec<String>> {
        let statements: Vec<String> = [
            "SHOW enable_nestloop",
            "SHOW transaction_read_only",
            "SHOW TimeZone",
            "SHOW statement_timeout",
            "SHOW work_mem",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let sets = self.read(&statements, true).await?;
        sets.iter().flatten().map(|row| Ok(row.try_get::<String, _>(0)?)).collect()
    }

    fn fill_common(&self, template: &str) -> String {
        self.fill_owners(fill(template, &[("COMMUNITY", &self.community), ("OWNER", &self.owner)]))
    }
}

fn text_rows(rows: &[sqlx::postgres::PgRow]) -> Res<Vec<String>> {
    rows.iter().map(|row| Ok(row.try_get::<String, _>(0)?)).collect()
}

impl RelayData for PgRelay {
    fn change_rows(&self) -> BoxFuture<'_, Res<Vec<String>>> {
        Box::pin(async move {
            let sets = self.read_prepared(&[self.fill_common(sql::CHANGE_ROWS)], false).await?;
            text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())
        })
    }
    fn working_rows(&self) -> BoxFuture<'_, Res<Vec<String>>> {
        Box::pin(async move {
            let sets = self.read_prepared(&[self.fill_common(sql::WORKING_AGENTS)], false).await?;
            text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())
        })
    }

    fn set_owner_aliases(&self, aliases: &[String]) -> Res<()> {
        self.replace_aliases(aliases)
    }

    fn triage_rows(&self) -> BoxFuture<'_, Res<TriageRows>> {
        Box::pin(async move {
            let statements = [self.fill_common(sql::TRIAGE_FACTS), self.fill_common(sql::EMPTY_CHANNEL_CANDIDATES)];
            let sets = self.read_prepared(&statements, true).await?;
            let mut iter = sets.iter();
            let facts = iter.next().map(|rows| text_rows(rows)).transpose()?.unwrap_or_default();
            let empty = iter.next().map(|rows| text_rows(rows)).transpose()?.unwrap_or_default();
            Ok(TriageRows { facts, empty_channels: empty })
        })
    }

    fn profile_rows(&self) -> BoxFuture<'_, Res<Vec<(String, String)>>> {
        Box::pin(async move {
            let load = || async {
                let sets = self.read_prepared(&[self.fill_common(sql::PROFILE_LABELS)], false).await?;
                let mut out = Vec::new();
                for row in sets.iter().flatten() {
                    out.push((row.try_get::<String, _>(0)?, row.try_get::<String, _>(1)?));
                }
                Ok::<_, Error>(out)
            };
            Ok(self.profiles.get(crate::jstime::now_ms, load).await?.value)
        })
    }

    fn thread_version_rows<'a>(&'a self, roots: &'a [String]) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async move {
            let mut decoded = Vec::new();
            for root in roots {
                decoded.push(format!("decode('{}', 'hex')", assert_hex64(root, "root id")?));
            }
            if decoded.is_empty() {
                return Ok(Vec::new());
            }
            let statement = fill(
                sql::THREAD_VERSIONS,
                &[
                    ("COMMUNITY", &self.community),
                    ("OWNER", &self.owner),
                    ("LIST", &decoded.join(", ")),
                    ("CONTENT_CHARS", &sql::THREAD_CONTENT_CHARS.to_string()),
                ],
            );
            let sets = self.read(&[statement], false).await?;
            text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())
        })
    }

    fn thread_event_rows<'a>(&'a self, root: &'a str) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async move {
            let root = assert_hex64(root, "root id")?;
            let statement = fill(
                sql::THREAD_EVENTS,
                &[
                    ("COMMUNITY", &self.community),
                    ("OWNER", &self.owner),
                    ("ROOT", &root),
                    ("CONTENT_CHARS", &sql::THREAD_CONTENT_CHARS.to_string()),
                    ("LIMIT", &sql::THREAD_EVENT_LIMIT.to_string()),
                ],
            );
            let sets = self.read(&[statement], false).await?;
            text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())
        })
    }

    fn thread_focus_rows<'a>(&'a self, root: &'a str, focus: &'a str) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async move {
            let root = assert_hex64(root, "root id")?;
            let focus = assert_hex64(focus, "focus id")?;
            let statement = fill(
                sql::THREAD_EVENTS_AROUND,
                &[
                    ("COMMUNITY", &self.community),
                    ("OWNER", &self.owner),
                    ("ROOT", &root),
                    ("FOCUS", &focus),
                    ("CONTENT_CHARS", &sql::THREAD_CONTENT_CHARS.to_string()),
                    ("LIMIT", &sql::THREAD_EVENT_LIMIT.to_string()),
                ],
            );
            let sets = self.read(&[statement], false).await?;
            text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())
        })
    }

    fn search_rows<'a>(&'a self, query: &'a str, root: Option<&'a str>) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async move {
            let root_filter = match root {
                Some(root) => {
                    let root = assert_hex64(root, "root id")?;
                    format!("tm.root_event_id = decode('{root}', 'hex') OR e.id = decode('{root}', 'hex')")
                }
                None => "TRUE".to_string(),
            };
            let statement = fill(
                sql::SEARCH_MESSAGES,
                &[
                    ("COMMUNITY", &self.community),
                    ("OWNER", &self.owner),
                    ("QUERY", &sql::sql_quote(query)),
                    ("ROOT_FILTER", &root_filter),
                ],
            );
            let sets = self.read(&[statement], false).await?;
            text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())
        })
    }

    fn member_rows<'a>(&'a self, channel_id: &'a str) -> BoxFuture<'a, Res<Vec<MemberRow>>> {
        Box::pin(async move {
            let channel = assert_uuid(channel_id)?;
            let statement = fill(
                sql::CHANNEL_MEMBERS,
                &[("COMMUNITY", &self.community), ("OWNER", &self.owner), ("CHANNEL", &channel)],
            );
            let sets = self.read(&[statement], false).await?;
            let mut out = Vec::new();
            for row in sets.iter().flatten() {
                out.push((
                    row.try_get::<String, _>(0)?,
                    row.try_get::<String, _>(1)?,
                    row.try_get::<Option<String>, _>(2)?,
                ));
            }
            Ok(out)
        })
    }

    fn thread_references_blob<'a>(&'a self, root: &'a str, sha256: &'a str) -> BoxFuture<'a, Res<bool>> {
        Box::pin(async move {
            let root = assert_hex64(root, "root id")?;
            let sha = assert_hex64(sha256, "blob hash")?;
            let statement = fill(
                sql::THREAD_REFERENCES_BLOB,
                &[("COMMUNITY", &self.community), ("OWNER", &self.owner), ("ROOT", &root), ("SHA", &sha)],
            );
            let sets = self.read(&[statement], false).await?;
            let rows = text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())?;
            Ok(rows.first().map(String::as_str) == Some("true"))
        })
    }

    fn thread_references_drive_file<'a>(&'a self, root: &'a str, id: &'a str) -> BoxFuture<'a, Res<bool>> {
        Box::pin(async move {
            let root = assert_hex64(root, "root id")?;
            // Goes into the SQL text, so hold it to Drive's id alphabet here too.
            if id.len() < 20 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
                return Err(Error::new("invalid Drive file id"));
            }
            let statement = fill(
                sql::THREAD_REFERENCES_BLOB,
                &[("COMMUNITY", &self.community), ("OWNER", &self.owner), ("ROOT", &root), ("SHA", id)],
            );
            let sets = self.read(&[statement], false).await?;
            let rows = text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())?;
            Ok(rows.first().map(String::as_str) == Some("true"))
        })
    }

    fn canvas_row<'a>(&'a self, channel_id: &'a str) -> BoxFuture<'a, Res<Option<String>>> {
        Box::pin(async move {
            let channel = assert_uuid(channel_id)?;
            let statement = fill(
                sql::CHANNEL_CANVAS,
                &[("COMMUNITY", &self.community), ("OWNER", &self.owner), ("CHANNEL", &channel)],
            );
            let sets = self.read(&[statement], false).await?;
            Ok(text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())?.into_iter().next())
        })
    }

    fn reaction_rows<'a>(&'a self, root: &'a str, limit: i64) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async move {
            let root = assert_hex64(root, "root id")?;
            let limit = limit.clamp(1, sql::THREAD_REACTION_LIMIT + 1).to_string();
            let statement = fill(
                sql::THREAD_REACTIONS,
                &[("COMMUNITY", &self.community), ("OWNER", &self.owner), ("ROOT", &root), ("LIMIT", &limit)],
            );
            let sets = self.read(&[statement], false).await?;
            text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())
        })
    }

    fn relay_member_rows(&self) -> BoxFuture<'_, Res<Vec<String>>> {
        Box::pin(async move {
            let statement = fill(sql::RELAY_MEMBERS, &[("COMMUNITY", &self.community)]);
            let sets = self.read(&[statement], false).await?;
            text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())
        })
    }

    fn routine_rows(&self) -> BoxFuture<'_, Res<Vec<String>>> {
        Box::pin(async move {
            let sets = self.read(&[self.fill_common(sql::OWNER_ROUTINES)], false).await?;
            text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())
        })
    }

    fn recipient_use_rows(&self) -> BoxFuture<'_, Res<Vec<String>>> {
        Box::pin(async move {
            let sets = self.read(&[self.fill_common(sql::RECIPIENT_USES)], false).await?;
            text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())
        })
    }

    fn title_access_rows<'a>(&'a self, caller: &'a str, roots: &'a [String]) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async move {
            let caller = assert_hex64(caller, "caller")?;
            let mut decoded = Vec::new();
            for root in roots {
                decoded.push(format!("decode('{}', 'hex')", assert_hex64(root, "root id")?));
            }
            if decoded.is_empty() {
                return Ok(Vec::new());
            }
            let statement = fill(
                sql::TITLE_ACCESS,
                &[("COMMUNITY", &self.community), ("CALLER", &caller), ("LIST", &decoded.join(", "))],
            );
            let sets = self.read(&[statement], false).await?;
            text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())
        })
    }

    fn routine_lookup_row<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Res<Option<String>>> {
        Box::pin(async move {
            // Only a canonical UUID is ever spliced into the statement.
            let id = super::load::canonical_uuid(id).ok_or_else(|| "invalid routine id".to_string())?;
            let statement = self.fill_owners(fill(sql::ROUTINE_LOOKUP, &[("COMMUNITY", &self.community), ("ID", &id)]));
            let sets = self.read(&[statement], false).await?;
            Ok(text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())?.into_iter().next())
        })
    }

    fn dm_row<'a>(&'a self, participant_hash: &'a str) -> BoxFuture<'a, Res<Option<String>>> {
        Box::pin(async move {
            let hash = assert_hex64(participant_hash, "participant hash")?;
            let statement = fill(
                sql::DM_BY_PARTICIPANTS,
                &[("COMMUNITY", &self.community), ("OWNER", &self.owner), ("HASH", &hash)],
            );
            let sets = self.read(&[statement], false).await?;
            Ok(text_rows(sets.first().map(Vec::as_slice).unwrap_or_default())?.into_iter().next())
        })
    }
}
