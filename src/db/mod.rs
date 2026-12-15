//! Read-only access to the relay database. The relay's schema is the contract;
//! `tests/schema.rs` runs every statement against a database migrated with the
//! relay's own migrations.

pub mod facts_cache;
pub mod load;
pub mod pg;
pub mod sql;

use futures_util::future::BoxFuture;

use crate::error::Res;

pub use facts_cache::FactsCache;

/// Raw rows for the triage payload.
#[derive(Debug, Clone, Default)]
pub struct TriageRows {
    /// One JSON document per thread root.
    pub facts: Vec<String>,
    /// One JSON document per candidate empty project.
    pub empty_channels: Vec<String>,
}

/// A channel member row: `(hex pubkey, role, joined_at text)`.
pub type MemberRow = (String, String, Option<String>);

/// The queries hive-api needs from the relay database. The Postgres
/// implementation is [`pg::PgRelay`]; tests substitute a fake.
pub trait RelayData: Send + Sync {
    /// Lightweight data version rows for connected clients.
    fn change_rows(&self) -> BoxFuture<'_, Res<Vec<String>>>;
    /// Active working-reaction rows scoped to readable channels.
    fn working_rows(&self) -> BoxFuture<'_, Res<Vec<String>>>;

    /// Thread facts and empty-project candidates, in one read-only snapshot.
    fn triage_rows(&self) -> BoxFuture<'_, Res<TriageRows>>;
    /// Latest kind-0 profile per pubkey: `(hex pubkey, content)`.
    fn profile_rows(&self) -> BoxFuture<'_, Res<Vec<(String, String)>>>;
    /// Version rows (JSON) for the given thread roots.
    fn thread_version_rows<'a>(&'a self, roots: &'a [String]) -> BoxFuture<'a, Res<Vec<String>>>;
    /// Event rows (JSON) of one thread, oldest first.
    fn thread_event_rows<'a>(&'a self, root: &'a str) -> BoxFuture<'a, Res<Vec<String>>>;
    /// Event rows around `focus` when that event is older than the newest page.
    /// The default ignores `focus` and returns [`Self::thread_event_rows`].
    fn thread_focus_rows<'a>(&'a self, root: &'a str, _focus: &'a str) -> BoxFuture<'a, Res<Vec<String>>> {
        self.thread_event_rows(root)
    }
    /// Search hits (JSON) in channels the owner can read. `root` limits one thread.
    fn search_rows<'a>(&'a self, _query: &'a str, _root: Option<&'a str>) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Active members of a channel: `(hex pubkey, role, joined_at text)`.
    fn member_rows<'a>(&'a self, channel_id: &'a str) -> BoxFuture<'a, Res<Vec<MemberRow>>>;
    /// Replace the pubkeys counted as the owner in triage (default: ignored).
    fn set_owner_aliases(&self, _aliases: &[String]) -> Res<()> {
        Ok(())
    }
    /// Whether an event of thread `root` mentions blob `sha256` (both hex).
    fn thread_references_blob<'a>(&'a self, root: &'a str, sha256: &'a str) -> BoxFuture<'a, Res<bool>>;
    /// Whether an event of thread `root` links Google Drive file `id`.
    fn thread_references_drive_file<'a>(&'a self, _root: &'a str, _id: &'a str) -> BoxFuture<'a, Res<bool>> {
        Box::pin(async { Ok(false) })
    }
    /// The channel's canvas row (JSON `{readable, content, updatedAt}`);
    /// `None` when the channel does not exist or was deleted.
    fn canvas_row<'a>(&'a self, _channel_id: &'a str) -> BoxFuture<'a, Res<Option<String>>> {
        Box::pin(async { Ok(None) })
    }
    /// Active reaction rows (JSON) on thread `root`, at most `limit`.
    fn reaction_rows<'a>(&'a self, _root: &'a str, _limit: i64) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Relay member rows (JSON `{pubkey, role}`).
    fn relay_member_rows(&self) -> BoxFuture<'_, Res<Vec<String>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// The owner's scheduled workflow rows (JSON, see [`sql::OWNER_ROUTINES`]).
    fn routine_rows(&self) -> BoxFuture<'_, Res<Vec<String>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Per-pubkey counts (JSON `{pubkey, uses}`) of the owner's recent
    /// messages that p-tag it (see [`sql::RECIPIENT_USES`]).
    fn recipient_use_rows(&self) -> BoxFuture<'_, Res<Vec<String>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// One routine's lookup row (JSON, see [`sql::ROUTINE_LOOKUP`]); `id` is a
    /// canonical lowercase UUID.
    fn routine_lookup_row<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Res<Option<String>>> {
        Box::pin(async { Ok(None) })
    }
    /// The DM row (JSON `{channelId, hidden}`) for this participant hash
    /// (hex, from [`load::dm_participant_hash`]).
    fn dm_row<'a>(&'a self, _participant_hash: &'a str) -> BoxFuture<'a, Res<Option<String>>> {
        Box::pin(async { Ok(None) })
    }
    /// Title-lookup rows (JSON from [`sql::TITLE_ACCESS`]) for `caller` and
    /// these thread roots. Empty when none of the roots exist.
    fn title_access_rows<'a>(&'a self, _caller: &'a str, _roots: &'a [String]) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}
