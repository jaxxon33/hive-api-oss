//! The SQL hive-api runs against the relay database. Every statement is read
//! only. Identifiers interpolated into the text (community UUID, owner pubkey,
//! thread roots) are validated by the caller (`assert_uuid`, `assert_hex64`)
//! before they get here, exactly as buzz-ui did: inlining keeps the planner on
//! constants (a bound parameter can flip it to a generic plan).
//!
//! Tables read: `thread_metadata`, `events`, `channels`, `channel_members`,
//! `reactions`, `relay_members`, `workflows`, `workflow_runs`.

/// Planner setting required for the triage query (see [`TRIAGE_FACTS`]).
pub const SET_NESTLOOP_OFF: &str = "SET LOCAL enable_nestloop = off";

/// Sort memory for the triage query. Under the server default (4 MB) its
/// three `DISTINCT ON` sorts (~6 MB each on production, Nov 2026) spill to
/// temp files: ~26 MB written per run, ~12 GB an hour while Hive polls. 32 MB
/// keeps them in memory with headroom for growth; `SET LOCAL` limits it to
/// the triage transaction.
pub const SET_TRIAGE_WORK_MEM: &str = "SET LOCAL work_mem = '32MB'";

/// One JSON row per thread root in unarchived channels.
/// Replies use `thread_metadata` to find their root. An unanswered root has
/// no metadata yet, so use the event itself and its channel until a reply arrives.
///
/// The planner estimates one row for `ev` (the id + created_at join) and
/// picks nested loops over every CTE: minutes on production instead of
/// ~0.2 s with hash joins. Run it in a transaction that did
/// [`SET_NESTLOOP_OFF`] and [`SET_TRIAGE_WORK_MEM`].
pub const TRIAGE_FACTS: &str = r#"
WITH ev AS (
  SELECT COALESCE(tm.channel_id, e.channel_id) AS channel_id, COALESCE(tm.root_event_id, e.id) AS root,
    e.id, e.created_at, e.pubkey, e.tags, e.content
  FROM events e
  LEFT JOIN thread_metadata tm
    ON tm.community_id = e.community_id AND tm.event_id = e.id
   AND tm.event_created_at = e.created_at
  JOIN channels c ON c.community_id = e.community_id AND c.id = COALESCE(tm.channel_id, e.channel_id)
  WHERE e.community_id = '__COMMUNITY__'::uuid
    AND e.kind = 9 AND e.deleted_at IS NULL AND c.archived_at IS NULL AND c.deleted_at IS NULL
    AND (
      (c.channel_type::text <> 'dm' AND c.visibility::text = 'open')
      OR EXISTS (
        SELECT 1 FROM channel_members owner_member
        WHERE owner_member.community_id = c.community_id
          AND owner_member.channel_id = c.id
          AND owner_member.pubkey = decode('__OWNER__', 'hex')
          AND owner_member.removed_at IS NULL
      )
    )
),
agg AS (
  SELECT root, channel_id, count(*) AS n,
    max(created_at) FILTER (WHERE pubkey IN (__OWNERS__)) AS owner_last_at,
    (array_agg(tags ORDER BY created_at DESC, id DESC)
      FILTER (WHERE pubkey IN (__OWNERS__)))[1] AS owner_last_tags
  FROM ev GROUP BY root, channel_id
),
first_ev AS (
  SELECT DISTINCT ON (root) root, created_at, pubkey, left(content, 600) AS content,
    tags @> '[["buzz:workflow","true"]]'::jsonb AS workflow_root
  FROM ev ORDER BY root, created_at ASC, id ASC
),
last_ev AS (
  SELECT DISTINCT ON (root) root, id, created_at, pubkey, left(content, 600) AS content
  FROM ev ORDER BY root, created_at DESC, id DESC
),
-- Latest question/review report after the owner's last post (prefilter; the
-- Rust parser confirms). Keeps an open ask visible under a later "done" report.
ask AS (
  SELECT DISTINCT ON (ev.root) ev.root, ev.id, ev.created_at, right(ev.content, 300) AS tail
  FROM ev JOIN agg ON agg.root = ev.root
  WHERE ev.pubkey NOT IN (__OWNERS__)
    AND __OWNER_MENTION_EV__
    AND ev.created_at > COALESCE(agg.owner_last_at, '-infinity'::timestamptz)
    AND right(ev.content, 300) ~* '(^|\n)[[:space:]*_`]*status[[:space:]]*:[[:space:]*_`]*(question|review)[^\n]*[[:space:]]*$'
  ORDER BY ev.root, ev.created_at DESC, ev.id DESC
),
-- Latest "Status: done" report by someone the owner p-tagged in their latest
-- post (an assignee), after that post. Candidates are filtered first so the
-- join stays small.
done_ev AS (
  SELECT root, created_at, pubkey FROM ev
  WHERE pubkey NOT IN (__OWNERS__)
    AND right(content, 300) ~* '(^|\n)[[:space:]*_`]*status[[:space:]]*:[[:space:]*_`]*done[^\n]*[[:space:]]*$'
),
assignee_done AS (
  SELECT d.root, max(d.created_at) AS created_at
  FROM done_ev d JOIN agg ON agg.root = d.root
  WHERE d.created_at > agg.owner_last_at
    AND agg.owner_last_tags @> jsonb_build_array(jsonb_build_array('p', encode(d.pubkey, 'hex')))
  GROUP BY d.root
),
mention AS (
  SELECT DISTINCT ON (root) root, id, created_at, right(content, 300) AS tail
  FROM ev
  WHERE pubkey NOT IN (__OWNERS__)
    AND __OWNER_MENTION__
  ORDER BY root, created_at DESC, id DESC
)
SELECT json_build_object(
  'rootId', encode(a.root, 'hex'),
  'channelId', c.id::text,
  'channelName', c.name,
  'channelType', c.channel_type::text,
  'peers', CASE WHEN c.channel_type::text = 'dm' THEN (
    SELECT json_agg(encode(m.pubkey, 'hex')) FROM channel_members m
    WHERE m.community_id = c.community_id AND m.channel_id = c.id AND m.removed_at IS NULL
  ) END,
  'rootAt', f.created_at,
  'rootPubkey', encode(f.pubkey, 'hex'),
  'rootContent', f.content,
  'workflowRoot', f.workflow_root,
  'lastId', encode(l.id, 'hex'),
  'lastAt', l.created_at,
  'lastPubkey', encode(l.pubkey, 'hex'),
  'lastContent', l.content,
  'ownerLastAt', a.owner_last_at,
  'mentionLastId', encode(m.id, 'hex'),
  'mentionLastAt', m.created_at,
  'mentionTail', m.tail,
  'askId', encode(k.id, 'hex'),
  'askAt', k.created_at,
  'askTail', k.tail,
  'assignees', (
    SELECT COALESCE(json_agg(DISTINCT t->>1), '[]'::json)
    FROM jsonb_array_elements(COALESCE(a.owner_last_tags, '[]'::jsonb)) t
    WHERE t->>0 = 'p' AND t->>1 NOT IN (__OWNER_TEXTS__)
  ),
  'assigneeDoneAt', d.created_at,
  'count', a.n
)::text
FROM agg a
JOIN channels c ON c.community_id = '__COMMUNITY__'::uuid AND c.id = a.channel_id
JOIN first_ev f ON f.root = a.root
JOIN last_ev l ON l.root = a.root
LEFT JOIN mention m ON m.root = a.root
LEFT JOIN ask k ON k.root = a.root
LEFT JOIN assignee_done d ON d.root = a.root
"#;

/// Projects (channels) the owner can open that may have no threads at all:
/// not archived, not deleted, a stream or forum (DMs and workflow channels are
/// not projects), and either open or one the owner is an active member of.
/// The caller adds only those without thread facts.
pub const EMPTY_CHANNEL_CANDIDATES: &str = r#"
SELECT json_build_object(
  'channelId', c.id::text,
  'channelName', c.name,
  'channelType', c.channel_type::text,
  'createdAt', c.created_at
)::text
FROM channels c
WHERE c.community_id = '__COMMUNITY__'::uuid
  AND c.archived_at IS NULL
  AND c.deleted_at IS NULL
  AND c.channel_type::text IN ('stream', 'forum')
  AND (
    (c.channel_type::text <> 'dm' AND c.visibility::text = 'open')
    OR EXISTS (
      SELECT 1 FROM channel_members om
      WHERE om.community_id = c.community_id
        AND om.channel_id = c.id
        AND om.pubkey = decode('__OWNER__', 'hex')
        AND om.removed_at IS NULL
    )
  )
"#;

/// Latest kind-0 profile per pubkey (hex pubkey, content).
pub const PROFILE_LABELS: &str = r#"
SELECT encode(pubkey, 'hex'), content
FROM (
  SELECT DISTINCT ON (pubkey) pubkey, content
  FROM events
  WHERE community_id = '__COMMUNITY__'::uuid
    AND kind = 0
    AND deleted_at IS NULL
  ORDER BY pubkey, created_at DESC, id DESC
) q
"#;

/// Active members of one channel the owner can read: pubkey, role, joined_at
/// as text. A missing, deleted, or unreadable channel yields no rows.
pub const CHANNEL_MEMBERS: &str = r#"
SELECT encode(m.pubkey, 'hex'), m.role::text, m.joined_at::text
FROM channel_members m
JOIN channels c ON c.community_id = m.community_id AND c.id = m.channel_id
WHERE m.community_id = '__COMMUNITY__'::uuid
  AND m.channel_id = '__CHANNEL__'::uuid
  AND m.removed_at IS NULL
  AND c.deleted_at IS NULL
  AND (
    (c.channel_type::text <> 'dm' AND c.visibility::text = 'open')
    OR EXISTS (
      SELECT 1 FROM channel_members owner_member
      WHERE owner_member.community_id = c.community_id
        AND owner_member.channel_id = c.id
        AND owner_member.pubkey = decode('__OWNER__', 'hex')
        AND owner_member.removed_at IS NULL
    )
  )
ORDER BY
  CASE m.role::text
    WHEN 'owner' THEN 0
    WHEN 'admin' THEN 1
    WHEN 'bot' THEN 2
    WHEN 'member' THEN 3
    ELSE 4
  END,
  m.joined_at
"#;

/// Maximum events returned for one thread.
pub const THREAD_EVENT_LIMIT: i64 = 200;
/// Content is cut at this many characters.
pub const THREAD_CONTENT_CHARS: i64 = 12_000;

/// Latest event and size per requested thread root (`__LIST__` is a
/// comma-separated list of `decode('<hex>', 'hex')`). Roots whose channel is
/// deleted or unreadable by the owner are omitted.
pub const THREAD_VERSIONS: &str = r#"
SELECT json_build_object(
  'root', encode(t.root, 'hex'),
  'lastId', encode(t.last_id, 'hex'),
  'lastAt', t.last_at,
  'n', t.n,
  'clipped', t.clipped
)::text
FROM (
  SELECT CASE WHEN e.id IN (__LIST__) THEN e.id ELSE tm.root_event_id END AS root,
    count(*) AS n,
    bool_or(length(e.content) > __CONTENT_CHARS__) AS clipped,
    (array_agg(e.id ORDER BY e.created_at DESC, e.id DESC))[1] AS last_id,
    max(e.created_at) AS last_at
  FROM events e
  LEFT JOIN thread_metadata tm
    ON tm.community_id = e.community_id AND tm.event_id = e.id
   AND tm.event_created_at = e.created_at
  WHERE e.community_id = '__COMMUNITY__'::uuid
    AND (tm.root_event_id IN (__LIST__) OR e.id IN (__LIST__))
    AND e.kind = 9 AND e.deleted_at IS NULL
  GROUP BY 1
) t
JOIN events root
  ON root.community_id = '__COMMUNITY__'::uuid AND root.id = t.root AND root.deleted_at IS NULL
JOIN channels c
  ON c.community_id = root.community_id AND c.id = root.channel_id AND c.deleted_at IS NULL
WHERE (
    (c.channel_type::text <> 'dm' AND c.visibility::text = 'open')
    OR EXISTS (
      SELECT 1 FROM channel_members owner_member
      WHERE owner_member.community_id = c.community_id
        AND owner_member.channel_id = c.id
        AND owner_member.pubkey = decode('__OWNER__', 'hex')
        AND owner_member.removed_at IS NULL
    )
  )
"#;

/// The newest events of one thread, oldest first.
pub const THREAD_EVENTS: &str = r#"
SELECT json_build_object(
  'id', encode(q.id, 'hex'),
  'pubkey', encode(q.pubkey, 'hex'),
  'replyTo', encode(q.parent_event_id, 'hex'),
  'createdAt', q.created_at,
  'content', left(q.content, __CONTENT_CHARS__),
  'mentionsOwner', q.tags @> '[["p","__OWNER__"]]'::jsonb,
  'clipped', length(q.content) > __CONTENT_CHARS__,
  'imeta', COALESCE((SELECT json_agg(t) FROM jsonb_array_elements(q.tags) t WHERE t->>0 = 'imeta'), '[]'::json),
  'total', q.total
)::text
FROM (
  SELECT e.id, e.pubkey, e.created_at, e.content, e.tags, tm.parent_event_id, count(*) OVER () AS total
  FROM events e
  LEFT JOIN thread_metadata tm
    ON tm.community_id = e.community_id AND tm.event_id = e.id
   AND tm.event_created_at = e.created_at
  WHERE e.community_id = '__COMMUNITY__'::uuid
    AND (tm.root_event_id = decode('__ROOT__', 'hex') OR e.id = decode('__ROOT__', 'hex'))
    AND e.kind = 9 AND e.deleted_at IS NULL
    AND EXISTS (
      SELECT 1
      FROM events root
      JOIN channels c
        ON c.community_id = root.community_id AND c.id = root.channel_id
      WHERE root.community_id = e.community_id
        AND root.id = decode('__ROOT__', 'hex')
        AND root.kind = 9 AND root.deleted_at IS NULL
        AND c.deleted_at IS NULL
        AND (
          (c.channel_type::text <> 'dm' AND c.visibility::text = 'open')
          OR EXISTS (
            SELECT 1 FROM channel_members owner_member
            WHERE owner_member.community_id = c.community_id
              AND owner_member.channel_id = c.id
              AND owner_member.pubkey = decode('__OWNER__', 'hex')
              AND owner_member.removed_at IS NULL
          )
        )
    )
  ORDER BY e.created_at DESC, e.id DESC
  LIMIT __LIMIT__
) q
ORDER BY q.created_at ASC, q.id ASC
"#;

/// Like [`THREAD_EVENTS`], but when `focus` is older than the newest page the
/// window is centered on it. `anchored` is true only in that case. A focus
/// that is already on the newest page, or missing, returns that page.
pub const THREAD_EVENTS_AROUND: &str = r#"
WITH thread AS (
  SELECT e.id, e.pubkey, e.created_at, e.content, e.tags, tm.parent_event_id,
    count(*) OVER () AS total,
    row_number() OVER (ORDER BY e.created_at DESC, e.id DESC) AS rn_desc
  FROM events e
  LEFT JOIN thread_metadata tm
    ON tm.community_id = e.community_id AND tm.event_id = e.id
   AND tm.event_created_at = e.created_at
  WHERE e.community_id = '__COMMUNITY__'::uuid
    AND (tm.root_event_id = decode('__ROOT__', 'hex') OR e.id = decode('__ROOT__', 'hex'))
    AND e.kind = 9 AND e.deleted_at IS NULL
    AND EXISTS (
      SELECT 1
      FROM events root
      JOIN channels c
        ON c.community_id = root.community_id AND c.id = root.channel_id
      WHERE root.community_id = e.community_id
        AND root.id = decode('__ROOT__', 'hex')
        AND root.kind = 9 AND root.deleted_at IS NULL
        AND c.deleted_at IS NULL
        AND (
          (c.channel_type::text <> 'dm' AND c.visibility::text = 'open')
          OR EXISTS (
            SELECT 1 FROM channel_members owner_member
            WHERE owner_member.community_id = c.community_id
              AND owner_member.channel_id = c.id
              AND owner_member.pubkey = decode('__OWNER__', 'hex')
              AND owner_member.removed_at IS NULL
          )
        )
    )
),
focus AS (
  SELECT rn_desc FROM thread WHERE id = decode('__FOCUS__', 'hex')
),
bounds AS (
  SELECT CASE
      WHEN (SELECT rn_desc FROM focus) IS NULL OR (SELECT rn_desc FROM focus) <= __LIMIT__ THEN 1
      ELSE GREATEST(1, (SELECT rn_desc FROM focus) - (__LIMIT__ / 2))
    END AS start_rn,
    CASE
      WHEN (SELECT rn_desc FROM focus) IS NULL OR (SELECT rn_desc FROM focus) <= __LIMIT__ THEN false
      ELSE true
    END AS anchored
)
SELECT json_build_object(
  'id', encode(q.id, 'hex'),
  'pubkey', encode(q.pubkey, 'hex'),
  'replyTo', encode(q.parent_event_id, 'hex'),
  'createdAt', q.created_at,
  'content', left(q.content, __CONTENT_CHARS__),
  'mentionsOwner', q.tags @> '[["p","__OWNER__"]]'::jsonb,
  'clipped', length(q.content) > __CONTENT_CHARS__,
  'imeta', COALESCE((SELECT json_agg(t) FROM jsonb_array_elements(q.tags) t WHERE t->>0 = 'imeta'), '[]'::json),
  'total', q.total,
  'anchored', q.anchored
)::text
FROM (
  SELECT t.id, t.pubkey, t.created_at, t.content, t.tags, t.parent_event_id, t.total, b.anchored
  FROM thread t
  CROSS JOIN bounds b
  WHERE t.rn_desc >= b.start_rn AND t.rn_desc < b.start_rn + __LIMIT__
) q
ORDER BY q.created_at ASC, q.id ASC
"#;

/// Full-text search over kind-9 messages in channels the owner can read
/// (open, or an active membership). `__QUERY__` is a quoted literal.
/// `__ROOT_FILTER__` is `TRUE` or one thread predicate. Newest first
/// (2026-11-10: the latest thread is usually the one wanted), not by rank.
pub const SEARCH_MESSAGES: &str = r#"
SELECT json_build_object(
  'eventId', encode(e.id, 'hex'),
  'rootId', encode(COALESCE(tm.root_event_id, e.id), 'hex'),
  'channelId', c.id::text,
  'channelName', c.name,
  'pubkey', encode(e.pubkey, 'hex'),
  'createdAt', e.created_at,
  'content', CASE
    WHEN char_length(e.content) <= 4000 THEN e.content
    ELSE COALESCE(
      NULLIF(
        ts_headline(
          'simple',
          e.content,
          search_query.query,
          'StartSel=, StopSel=, MaxFragments=1, MaxWords=45, MinWords=20, ShortWord=0'
        ),
        ''
      ),
      left(e.content, 600)
    )
  END,
  'clipped', char_length(e.content) > 4000
)::text
FROM events e
CROSS JOIN LATERAL (
  SELECT websearch_to_tsquery('simple', __QUERY__) AS query
) search_query
LEFT JOIN thread_metadata tm
  ON tm.community_id = e.community_id AND tm.event_id = e.id
 AND tm.event_created_at = e.created_at
JOIN channels c
  ON c.community_id = e.community_id AND c.id = COALESCE(tm.channel_id, e.channel_id)
WHERE e.community_id = '__COMMUNITY__'::uuid
  AND e.kind = 9 AND e.deleted_at IS NULL
  AND e.search_tsv @@ search_query.query
  AND c.archived_at IS NULL AND c.deleted_at IS NULL
  AND (
    (c.channel_type::text <> 'dm' AND c.visibility::text = 'open')
    OR EXISTS (
      SELECT 1 FROM channel_members owner
      WHERE owner.community_id = c.community_id
        AND owner.channel_id = c.id
        AND owner.pubkey = decode('__OWNER__', 'hex')
        AND owner.removed_at IS NULL
    )
  )
  AND (__ROOT_FILTER__)
ORDER BY e.created_at DESC, e.id DESC
LIMIT 100
"#;

/// A single-quoted SQL literal. Quotes are doubled, nulls are dropped, and
/// `__` is collapsed so the text cannot rewrite a [`fill`] token.
pub fn sql_quote(raw: &str) -> String {
    let mut out = String::from("'");
    let mut prev_underscore = false;
    for ch in raw.chars().take(200) {
        if ch == '\0' {
            continue;
        }
        if ch == '_' && prev_underscore {
            continue;
        }
        prev_underscore = ch == '_';
        if ch == '\'' {
            out.push('\'');
        }
        out.push(ch);
    }
    out.push('\'');
    out
}

/// Whether any live kind-9 event of a thread mentions a blob hash, in its
/// content (Markdown image or bare URL) or its tags (`imeta`). The thread's
/// root channel must be one the owner can read.
pub const THREAD_REFERENCES_BLOB: &str = r#"
SELECT EXISTS (
  SELECT 1
  FROM events e
  LEFT JOIN thread_metadata tm
    ON tm.community_id = e.community_id AND tm.event_id = e.id
   AND tm.event_created_at = e.created_at
  WHERE e.community_id = '__COMMUNITY__'::uuid
    AND (tm.root_event_id = decode('__ROOT__', 'hex') OR e.id = decode('__ROOT__', 'hex'))
    AND e.kind = 9 AND e.deleted_at IS NULL
    AND (strpos(e.content, '__SHA__') > 0 OR strpos(e.tags::text, '__SHA__') > 0)
    AND EXISTS (
      SELECT 1
      FROM events root
      JOIN channels c
        ON c.community_id = root.community_id AND c.id = root.channel_id
      WHERE root.community_id = e.community_id
        AND root.id = decode('__ROOT__', 'hex')
        AND root.kind = 9 AND root.deleted_at IS NULL
        AND c.deleted_at IS NULL
        AND (
          (c.channel_type::text <> 'dm' AND c.visibility::text = 'open')
          OR EXISTS (
            SELECT 1 FROM channel_members owner_member
            WHERE owner_member.community_id = c.community_id
              AND owner_member.channel_id = c.id
              AND owner_member.pubkey = decode('__OWNER__', 'hex')
              AND owner_member.removed_at IS NULL
          )
        )
    )
)::text
"#;

/// Channel facts for one caller's title lookup.
///
/// `__LIST__` is a comma-separated list of `decode('<64 hex>', 'hex')`.
/// `__CALLER__` is that caller's pubkey, 64 hex. One JSON row per requested
/// id that is itself a live kind-9 event in a channel that has not been
/// deleted. The id is matched only as `events.id`. Replies are not followed
/// through `thread_metadata`: a newer reply in another channel (an open
/// channel answering a private or DM root) must not replace the root's
/// channel. Unknown ids and deleted channels produce no row. `member` is an
/// active `channel_members` row. `relayMember` is a `relay_members` row. The
/// caller decides which of those may see a title; this query does not hide
/// rows the caller cannot read.
pub const TITLE_ACCESS: &str = r#"
SELECT json_build_object(
  'rootId', encode(e.id, 'hex'),
  'channelId', c.id::text,
  'channelType', c.channel_type::text,
  'visibility', c.visibility::text,
  'member', EXISTS (
    SELECT 1 FROM channel_members m
    WHERE m.community_id = c.community_id AND m.channel_id = c.id
      AND m.pubkey = decode('__CALLER__', 'hex') AND m.removed_at IS NULL
  ),
  'relayMember', EXISTS (
    SELECT 1 FROM relay_members rm
    WHERE rm.community_id = c.community_id AND lower(rm.pubkey) = '__CALLER__'
  )
)::text
FROM events e
JOIN channels c ON c.community_id = e.community_id AND c.id = e.channel_id
  AND c.deleted_at IS NULL
WHERE e.community_id = '__COMMUNITY__'::uuid
  AND e.id IN (__LIST__)
  AND e.kind = 9
  AND e.deleted_at IS NULL
"#;

/// Substitute `__NAME__` tokens.
pub fn fill(template: &str, pairs: &[(&str, &str)]) -> String {
    pairs.iter().fold(template.to_string(), |sql, (name, value)| sql.replace(&format!("__{name}__"), value))
}

/// Active agent turns, located by thread metadata rather than just channel.
/// Use the reaction time so a new turn on an old thread still appears.
pub const WORKING_AGENTS: &str = r#"
SELECT json_build_object(
    'channelId', c.id::text,
    'rootId', encode(COALESCE(tm.root_event_id, e.id), 'hex'),
    'pubkey', encode(r.pubkey, 'hex'),
    'expiresAt', max(r.created_at) + interval '1 hour'
)::text
FROM reactions r
JOIN events e ON e.community_id = r.community_id AND e.id = r.event_id
    AND e.created_at = r.event_created_at
LEFT JOIN thread_metadata tm ON tm.community_id = e.community_id AND tm.event_id = e.id
    AND tm.event_created_at = e.created_at
JOIN channels c ON c.community_id = e.community_id AND c.id = COALESCE(tm.channel_id, e.channel_id)
-- DMs list agents as plain members, so any non-owner DM member counts.
JOIN channel_members bot ON bot.community_id = c.community_id AND bot.channel_id = c.id
    AND bot.pubkey = r.pubkey AND bot.removed_at IS NULL
    AND (bot.role = 'bot' OR (c.channel_type::text = 'dm' AND bot.pubkey <> decode('__OWNER__', 'hex')))
WHERE r.community_id = '__COMMUNITY__'::uuid
    AND r.emoji = '💬' AND r.removed_at IS NULL
    AND r.created_at > now() - interval '1 hour'
    AND e.kind = 9 AND e.deleted_at IS NULL
    AND c.archived_at IS NULL AND c.deleted_at IS NULL
    AND ((c.channel_type::text <> 'dm' AND c.visibility::text = 'open') OR EXISTS (
        SELECT 1 FROM channel_members owner
        WHERE owner.community_id = c.community_id AND owner.channel_id = c.id
          AND owner.pubkey = decode('__OWNER__', 'hex') AND owner.removed_at IS NULL
    ))
GROUP BY c.id, COALESCE(tm.root_event_id, e.id), r.pubkey
ORDER BY c.id, COALESCE(tm.root_event_id, e.id), r.pubkey;
"#;

/// Small per-project version rows. No contents/profiles or triage classification.
pub const CHANGE_ROWS: &str = r#"
WITH ev AS (
  SELECT e.community_id, COALESCE(tm.channel_id, e.channel_id) AS channel_id, e.id, e.created_at
  FROM events e
  LEFT JOIN thread_metadata tm ON tm.community_id = e.community_id AND tm.event_id = e.id
    AND tm.event_created_at = e.created_at
  WHERE e.community_id = '__COMMUNITY__'::uuid AND e.kind = 9 AND e.deleted_at IS NULL
)
SELECT json_build_object('channel', c.id::text, 'name', c.name,
  'archived', c.archived_at, 'deleted', c.deleted_at,
  'count', count(e.id), 'last', max(e.created_at))::text
FROM channels c
LEFT JOIN ev e ON e.community_id = c.community_id AND e.channel_id = c.id
WHERE c.community_id = '__COMMUNITY__'::uuid
  AND ((c.channel_type::text <> 'dm' AND c.visibility::text = 'open') OR EXISTS (
    SELECT 1 FROM channel_members owner_member
    WHERE owner_member.community_id = c.community_id AND owner_member.channel_id = c.id
      AND owner_member.pubkey = decode('__OWNER__', 'hex') AND owner_member.removed_at IS NULL))
GROUP BY c.id, c.name, c.archived_at, c.deleted_at ORDER BY c.id
"#;

/// The channel's latest canvas (kind 40100, which the relay stores with the
/// channel id), plus whether the owner may read the channel (open, or an
/// active owner membership). No row: the channel does not exist or was
/// deleted. Archived channels stay readable.
pub const CHANNEL_CANVAS: &str = r#"
SELECT json_build_object(
  'readable', ((c.channel_type::text <> 'dm' AND c.visibility::text = 'open') OR EXISTS (
    SELECT 1 FROM channel_members owner_member
    WHERE owner_member.community_id = c.community_id AND owner_member.channel_id = c.id
      AND owner_member.pubkey = decode('__OWNER__', 'hex') AND owner_member.removed_at IS NULL)),
  'content', cv.content,
  'updatedAt', cv.created_at
)::text
FROM channels c
LEFT JOIN LATERAL (
  SELECT e.content, e.created_at FROM events e
  WHERE e.community_id = c.community_id AND e.channel_id = c.id
    AND e.kind = 40100 AND e.deleted_at IS NULL
  ORDER BY e.created_at DESC, e.id DESC
  LIMIT 1
) cv ON TRUE
WHERE c.community_id = '__COMMUNITY__'::uuid AND c.id = '__CHANNEL__'::uuid
  AND c.deleted_at IS NULL
"#;

/// Most reactions returned for one thread.
pub const THREAD_REACTION_LIMIT: i64 = 1000;

/// Active reactions on the kind-9 messages of one thread (same thread rule as
/// [`THREAD_EVENTS`]), in undeleted channels the owner can read. `__LIMIT__`
/// is [`THREAD_REACTION_LIMIT`] + 1 so the caller can tell the list was cut.
pub const THREAD_REACTIONS: &str = r#"
WITH thread AS (
  SELECT e.id, e.created_at, COALESCE(tm.channel_id, e.channel_id) AS channel_id
  FROM events e
  LEFT JOIN thread_metadata tm
    ON tm.community_id = e.community_id AND tm.event_id = e.id
   AND tm.event_created_at = e.created_at
  WHERE e.community_id = '__COMMUNITY__'::uuid
    AND (tm.root_event_id = decode('__ROOT__', 'hex') OR e.id = decode('__ROOT__', 'hex'))
    AND e.kind = 9 AND e.deleted_at IS NULL
)
SELECT json_build_object(
  'eventId', encode(r.event_id, 'hex'),
  'pubkey', encode(r.pubkey, 'hex'),
  'emoji', r.emoji,
  'reactionEventId', encode(r.reaction_event_id, 'hex')
)::text
FROM thread t
JOIN channels c ON c.community_id = '__COMMUNITY__'::uuid AND c.id = t.channel_id
JOIN reactions r ON r.community_id = c.community_id AND r.event_id = t.id
  AND r.event_created_at = t.created_at
WHERE r.removed_at IS NULL AND c.deleted_at IS NULL
  AND ((c.channel_type::text <> 'dm' AND c.visibility::text = 'open') OR EXISTS (
    SELECT 1 FROM channel_members owner_member
    WHERE owner_member.community_id = c.community_id AND owner_member.channel_id = c.id
      AND owner_member.pubkey = decode('__OWNER__', 'hex') AND owner_member.removed_at IS NULL))
ORDER BY r.created_at ASC, r.event_id, r.pubkey, r.emoji
LIMIT __LIMIT__
"#;

/// Relay members (the NIP-43 list `buzz-admin list-members` prints):
/// `{pubkey, role}`, owners and admins first.
pub const RELAY_MEMBERS: &str = r#"
SELECT json_build_object('pubkey', lower(m.pubkey), 'role', m.role)::text
FROM relay_members m
WHERE m.community_id = '__COMMUNITY__'::uuid
ORDER BY CASE m.role WHEN 'owner' THEN 0 WHEN 'admin' THEN 1 ELSE 2 END, m.created_at, m.pubkey
"#;

/// The DM the relay's own DM open would return: same `participant_hash`
/// (`__HASH__`, from [`crate::db::load::dm_participant_hash`]), type `dm`,
/// not deleted. `hidden` is true when the owner hid it (kind 41012); only a
/// kind-41010 open clears that, so the client must still publish one.
pub const DM_BY_PARTICIPANTS: &str = r#"
SELECT json_build_object(
  'channelId', c.id::text,
  'hidden', COALESCE((
    SELECT m.hidden_at IS NOT NULL FROM channel_members m
    WHERE m.community_id = c.community_id AND m.channel_id = c.id
      AND m.pubkey = decode('__OWNER__', 'hex') AND m.removed_at IS NULL
  ), false)
)::text
FROM channels c
WHERE c.community_id = '__COMMUNITY__'::uuid
  AND c.participant_hash = decode('__HASH__', 'hex')
  AND c.channel_type::text = 'dm'
  AND c.deleted_at IS NULL
LIMIT 1
"#;

/// One routine id, looked up exactly (the listing is not a lookup): `live` when
/// an owner-signed workflow with this id exists, `signed` when the owner (or an
/// alias) ever signed a definition for it, including a deleted one, and `taken`
/// when someone else's workflow holds the id. Apps creating a routine from an
/// agent's card use it to write at most once and never over a later edit.
pub const ROUTINE_LOOKUP: &str = r#"
SELECT json_build_object(
  'live', EXISTS (SELECT 1 FROM workflows w WHERE w.community_id = '__COMMUNITY__'::uuid
    AND w.id = '__ID__'::uuid AND w.owner_pubkey IN (__OWNERS__) AND w.status::text <> 'archived'),
  'taken', EXISTS (SELECT 1 FROM workflows w WHERE w.community_id = '__COMMUNITY__'::uuid
    AND w.id = '__ID__'::uuid AND w.owner_pubkey NOT IN (__OWNERS__)),
  'signed', EXISTS (SELECT 1 FROM events e WHERE e.community_id = '__COMMUNITY__'::uuid
    AND e.kind = 30620 AND e.d_tag = '__ID__' AND e.pubkey IN (__OWNERS__))
)::text
"#;

/// Owner routines: scheduled workflows (kind 30620) the owner (or an owner
/// alias) signed, one JSON row each, newest first. `revision` is the current
/// definition event id, which a signed update must name (`expected-revision`).
/// `lastRun` is the newest run; `replies` counts thread replies to the message
/// that run posted and `replyAuthors` lists who wrote them, so a run counts as
/// answered only when the agent it was sent to replied. `stepId` is the id of
/// the step that run executed, copied by the relay from the definition it
/// actually ran; Hive writes `ask_<first 60 hex of the agent>` there.
pub const OWNER_ROUTINES: &str = r#"
SELECT json_build_object(
  'id', w.id::text,
  'name', w.name,
  'ownerPubkey', encode(w.owner_pubkey, 'hex'),
  'channelId', w.channel_id::text,
  'channelName', c.name,
  'definition', w.definition,
  'enabled', w.enabled AND w.status::text = 'active',
  'createdAt', w.created_at,
  'updatedAt', w.updated_at,
  'revision', (
    SELECT encode(e.id, 'hex') FROM events e
    WHERE e.community_id = w.community_id AND e.kind = 30620
      AND e.d_tag = w.id::text AND e.pubkey = w.owner_pubkey AND e.deleted_at IS NULL
    ORDER BY e.created_at DESC, e.id DESC LIMIT 1),
  'lastRun', (
    SELECT json_build_object(
      'status', r.status::text,
      'startedAt', r.started_at,
      'completedAt', r.completed_at,
      'error', r.error_message,
      'messageId', r.message_id,
      'replies', CASE WHEN r.message_id ~ '^[0-9a-f]{64}$' THEN (
        SELECT count(*) FROM thread_metadata tm
        WHERE tm.community_id = w.community_id
          AND tm.root_event_id = decode(r.message_id, 'hex')
          AND tm.event_id <> tm.root_event_id) END,
      'replyAuthors', CASE WHEN r.message_id ~ '^[0-9a-f]{64}$' THEN (
        SELECT COALESCE(json_agg(DISTINCT encode(e.pubkey, 'hex')), '[]'::json)
        FROM thread_metadata tm
        JOIN events e ON e.community_id = tm.community_id AND e.id = tm.event_id
          AND e.created_at = tm.event_created_at AND e.deleted_at IS NULL
        WHERE tm.community_id = w.community_id
          AND tm.root_event_id = decode(r.message_id, 'hex')
          AND tm.event_id <> tm.root_event_id) END,
      'stepId', r.step_id)
    FROM (
      SELECT wr.status, wr.started_at, wr.completed_at, wr.error_message,
        wr.execution_trace -> 0 ->> 'step_id' AS step_id,
        wr.execution_trace -> 0 -> 'output' ->> 'event_id' AS message_id
      FROM workflow_runs wr
      WHERE wr.community_id = w.community_id AND wr.workflow_id = w.id
      ORDER BY wr.created_at DESC, wr.id DESC LIMIT 1) r)
)::text
FROM workflows w
LEFT JOIN channels c ON c.community_id = w.community_id AND c.id = w.channel_id
WHERE w.community_id = '__COMMUNITY__'::uuid
  AND w.owner_pubkey IN (__OWNERS__)
  AND w.status::text <> 'archived'
  AND w.definition -> 'trigger' ->> 'on' = 'schedule'
ORDER BY w.created_at DESC, w.id
LIMIT 200
"#;

/// How many of the owner's messages in the last 30 days p-tag each pubkey,
/// one JSON row `{pubkey, uses}` per pubkey. Sorts agent tiles by use on every
/// device.
pub const RECIPIENT_USES: &str = r#"
SELECT json_build_object('pubkey', lower(t->>1), 'uses', count(DISTINCT e.id))::text
FROM events e
CROSS JOIN LATERAL jsonb_array_elements(CASE WHEN jsonb_typeof(e.tags) = 'array' THEN e.tags ELSE '[]'::jsonb END) t
WHERE e.community_id = '__COMMUNITY__'::uuid
  AND e.kind = 9 AND e.deleted_at IS NULL
  AND e.pubkey IN (__OWNERS__)
  AND e.created_at > now() - interval '30 days'
  AND jsonb_typeof(t) = 'array' AND t->>0 = 'p'
  AND lower(t->>1) NOT IN (__OWNER_TEXTS__)
GROUP BY lower(t->>1)
"#;

#[cfg(test)]
mod tests {
    use super::sql_quote;

    #[test]
    fn title_access_matches_the_root_event_only() {
        let sql = super::TITLE_ACCESS;
        assert!(sql.contains("e.id IN (__LIST__)"));
        assert!(!sql.contains("thread_metadata"), "a reply must not rehome the root");
        assert!(!sql.contains("root_event_id"));
    }

    #[test]
    fn sql_quote_doubles_quotes_and_drops_tokens() {
        assert_eq!(sql_quote("it's"), "'it''s'");
        assert_eq!(sql_quote("a__b"), "'a_b'");
        assert_eq!(sql_quote("ok\0x"), "'okx'");
        assert_eq!(sql_quote(""), "''");
    }

    #[test]
    fn owner_reads_require_an_open_or_membered_channel() {
        for (name, sql) in [
            ("TRIAGE_FACTS", super::TRIAGE_FACTS),
            ("CHANNEL_MEMBERS", super::CHANNEL_MEMBERS),
            ("THREAD_VERSIONS", super::THREAD_VERSIONS),
            ("THREAD_EVENTS", super::THREAD_EVENTS),
            ("THREAD_EVENTS_AROUND", super::THREAD_EVENTS_AROUND),
            ("THREAD_REFERENCES_BLOB", super::THREAD_REFERENCES_BLOB),
            ("SEARCH_MESSAGES", super::SEARCH_MESSAGES),
            ("THREAD_REACTIONS", super::THREAD_REACTIONS),
        ] {
            assert!(
                sql.contains("c.channel_type::text <> 'dm' AND c.visibility::text = 'open'"),
                "{name} must allow open non-DM channels only"
            );
            assert!(sql.contains("decode('__OWNER__', 'hex')"), "{name} must check owner membership");
            assert!(sql.contains("removed_at IS NULL"), "{name} must ignore removed memberships");
        }
        assert!(super::TRIAGE_FACTS.contains("c.deleted_at IS NULL"));
        assert!(super::THREAD_EVENTS.contains("root.channel_id"));
        assert!(super::THREAD_EVENTS_AROUND.contains("root.channel_id"));
    }
}
