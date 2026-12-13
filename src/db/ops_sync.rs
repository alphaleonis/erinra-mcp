//! Sync operations: JSONL export/import, tombstones, and conflict resolution.
//!
//! Write operations start with [`Database::write_transaction`], whose docs give the reason.

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension};

use super::Database;
use super::error::{DbError, DbResult};
use super::helpers::*;
use super::types::*;

impl Database {
    // ── tombstones ───────────────────────────────────────────────────────

    /// Create a tombstone entry directly (used in tests).
    /// Production import uses `apply_tombstone` and `import_links`, which handle conflict resolution.
    #[cfg(test)]
    pub fn create_tombstone(
        &self,
        entity_type: EntityType,
        entity_id: &str,
        action: TombstoneAction,
    ) -> DbResult<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO tombstones (entity_type, entity_id, action) \
             VALUES (?1, ?2, ?3)",
            rusqlite::params![entity_type.as_str(), entity_id, action.as_str()],
        )?;
        Ok(())
    }

    // ── sync export/import ─────────────────────────────────────────────

    /// Export all memories (including archived), sorted by created_at ASC, id ASC.
    /// If `since` is provided, only memories with updated_at > since are returned.
    pub fn export_memories(&self, since: Option<&str>) -> DbResult<Vec<Memory>> {
        let conn = self.conn();

        let (sql, params): (String, Vec<Value>) = if let Some(ts) = since {
            (
                "SELECT id, content, type, created_at, updated_at, archived_at, \
                        last_accessed_at, access_count \
                 FROM memories WHERE updated_at > ?1 \
                 ORDER BY created_at ASC, id ASC"
                    .to_string(),
                vec![Value::Text(ts.to_string())],
            )
        } else {
            (
                "SELECT id, content, type, created_at, updated_at, archived_at, \
                        last_accessed_at, access_count \
                 FROM memories ORDER BY created_at ASC, id ASC"
                    .to_string(),
                vec![],
            )
        };

        let mut stmt = conn.prepare(&sql)?;
        let mut memories: Vec<Memory> = stmt
            .query_map(rusqlite::params_from_iter(&params), map_memory_row)?
            .collect::<Result<_, _>>()?;

        let ids: Vec<String> = memories.iter().map(|m| m.id.clone()).collect();
        let id_refs: Vec<&str> = ids.iter().map(|s| s.as_str()).collect();
        fill_projects_and_tags(conn, &mut memories, &id_refs)?;

        Ok(memories)
    }

    /// Export all links, sorted by created_at ASC, id ASC.
    pub fn export_links(&self) -> DbResult<Vec<Link>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, source_id, target_id, relation, created_at \
             FROM links ORDER BY created_at ASC, id ASC",
        )?;
        let links: Vec<Link> = stmt.query_map([], map_link)?.collect::<Result<_, _>>()?;
        Ok(links)
    }

    /// Export all tombstones, whatever their age, sorted by timestamp ASC, entity_id ASC.
    pub fn export_tombstones(&self) -> DbResult<Vec<Tombstone>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT entity_type, entity_id, action, timestamp \
             FROM tombstones ORDER BY timestamp ASC, entity_id ASC",
        )?;
        let rows: Vec<Tombstone> = stmt
            .query_map([], |row| {
                Ok(Tombstone {
                    entity_type: row.get(0)?,
                    entity_id: row.get(1)?,
                    action: row.get(2)?,
                    timestamp: row.get(3)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// Read-only reconciliation: decide Insert/Update/Skip based on timestamp comparison.
    pub fn reconcile_memory(
        &self,
        id: &str,
        remote_updated_at: &str,
    ) -> DbResult<ReconcileDecision> {
        let existing: Option<String> = self
            .conn()
            .query_row(
                "SELECT updated_at FROM memories WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;

        match existing {
            None => Ok(ReconcileDecision::Insert),
            Some(local_ts) if local_ts.as_str() >= remote_updated_at => Ok(ReconcileDecision::Skip),
            Some(_) => Ok(ReconcileDecision::Update),
        }
    }

    /// Import a memory via upsert: insert if new, update if remote is newer, skip otherwise.
    /// Returns the action taken.
    pub fn import_memory(&self, params: &ImportMemoryParams) -> DbResult<ImportAction> {
        let ImportMemoryParams {
            id,
            content,
            memory_type,
            projects,
            tags,
            created_at,
            updated_at,
            archived_at,
            embedding,
        } = params;

        // Safety net: enforce limit regardless of caller (MCP, import, etc.).
        let max = self.max_content_size();
        if content.len() > max {
            return Err(DbError::ContentTooLarge {
                actual: content.len(),
                max,
            });
        }

        let emb_bytes = embedding_to_bytes(embedding);
        let tx = self.write_transaction()?;
        self.check_embedding_model()?;

        // Only a decision made under the write lock takes account of every edit made before it.
        let action = match self.reconcile_memory(id, updated_at)? {
            ReconcileDecision::Skip => return Ok(ImportAction::Skipped),
            ReconcileDecision::Insert => {
                tx.execute(
                    "INSERT INTO memories (id, content, type, created_at, updated_at, archived_at, embedding) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![id, content, memory_type, created_at, updated_at, archived_at, emb_bytes],
                )?;
                ImportAction::Inserted
            }
            ReconcileDecision::Update => {
                tx.execute(
                    "UPDATE memories SET content = ?1, type = ?2, \
                     updated_at = ?3, archived_at = ?4, \
                     embedding = ?5 WHERE id = ?6",
                    rusqlite::params![content, memory_type, updated_at, archived_at, emb_bytes, id],
                )?;
                tx.execute("DELETE FROM memory_projects WHERE memory_id = ?1", [id])?;
                tx.execute("DELETE FROM tags WHERE memory_id = ?1", [id])?;
                ImportAction::Updated
            }
        };

        insert_projects(&tx, id, projects)?;
        insert_tags(&tx, id, tags)?;

        // The triggers from migration_v3 derive the vec0 index from the embedding BLOB, so it needs
        // no write here.

        follow_local_tombstone(&tx, id)?;
        tx.commit()?;
        Ok(action)
    }

    /// Apply a file's link tombstones, then import its links.
    ///
    /// All of it is one transaction, so a deleted link and its replacement change together for
    /// other connections, and a failure leaves both as they were.
    ///
    /// A link is skipped when its ID already exists, when one of its memories does not, or when this
    /// machine has a `deleted` tombstone for it. `insert_link` holds the rules for a link that
    /// conflicts with a local one.
    pub fn import_links(
        &self,
        tombstones: &[Tombstone],
        links: &[Link],
    ) -> DbResult<LinkImportCounts> {
        let read = self.conn().unchecked_transaction()?;
        let tx = if link_import_writes(&read, tombstones, links)? {
            read.finish()?;
            self.write_transaction()?
        } else {
            // In the snapshot of the check, `insert_link` skips every link, so it writes nothing.
            read
        };

        let mut counts = LinkImportCounts::default();
        for tombstone in tombstones {
            counts.tombstones_applied += usize::from(follow_newest_tombstone(&tx, tombstone)?);
        }
        for link in links {
            counts.links_inserted += usize::from(insert_link(&tx, link)?);
        }
        tx.commit()?;
        Ok(counts)
    }

    /// Apply a tombstone: archive, unarchive or delete the entity, and record the tombstone.
    /// Returns whether the entity changed.
    ///
    /// `follow_newest_tombstone` holds the rules. An import passes link tombstones to
    /// `import_links` instead.
    pub fn apply_tombstone(&self, tombstone: &Tombstone) -> DbResult<bool> {
        let tx = self.write_transaction()?;
        let changed = follow_newest_tombstone(&tx, tombstone)?;
        tx.commit()?;
        Ok(changed)
    }
}

fn link_exists(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM links WHERE id = ?1)",
        [id],
        |row| row.get(0),
    )
}

fn memory_exists(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM memories WHERE id = ?1)",
        [id],
        |row| row.get(0),
    )
}

/// Returns whether `import_links` needs the write lock. A file with no tombstones and no new links
/// does not, so its import does not wait for other connections.
fn link_import_writes(
    conn: &Connection,
    tombstones: &[Tombstone],
    links: &[Link],
) -> rusqlite::Result<bool> {
    if !tombstones.is_empty() {
        return Ok(true);
    }
    for link in links {
        if !link_exists(conn, &link.id)?
            && memory_exists(conn, &link.source_id)?
            && memory_exists(conn, &link.target_id)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Inserts an imported link, unless one of the reasons that `import_links` gives to skip it applies.
/// Returns whether it was inserted.
///
/// A local link with the same source, target and relation but another ID conflicts with the
/// incoming link. The link with the later `created_at` wins, and the higher ID wins a tie, so
/// every machine keeps the same one. The losing ID gets a `deleted` tombstone, which also
/// removes that link on machines that have not seen the conflict.
fn insert_link(conn: &Connection, link: &Link) -> rusqlite::Result<bool> {
    if link_exists(conn, &link.id)? {
        return Ok(false);
    }

    let source_exists = memory_exists(conn, &link.source_id)?;
    let target_exists = memory_exists(conn, &link.target_id)?;
    if !source_exists || !target_exists {
        tracing::warn!(
            link_id = link.id,
            source_id = link.source_id,
            target_id = link.target_id,
            source_exists,
            target_exists,
            "link import skipped: one or both endpoint memories do not exist"
        );
        return Ok(false);
    }

    // A recreated link gets a new ID, so a deleted ID is never valid again.
    if local_tombstone(conn, EntityType::Link, &link.id)?.is_some() {
        return Ok(false);
    }

    let local: Option<(String, String)> = conn
        .query_row(
            "SELECT id, created_at FROM links \
             WHERE source_id = ?1 AND target_id = ?2 AND relation = ?3",
            [&link.source_id, &link.target_id, &link.relation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((local_id, local_created_at)) = local {
        let incoming_wins = (&link.created_at, &link.id) > (&local_created_at, &local_id);
        let losing_id = if incoming_wins { &local_id } else { &link.id };
        conn.execute(
            "INSERT INTO tombstones (entity_type, entity_id, action) \
             VALUES ('link', ?1, 'deleted') ON CONFLICT DO NOTHING",
            [losing_id],
        )?;
        if !incoming_wins {
            return Ok(false);
        }
        conn.execute("DELETE FROM links WHERE id = ?1", [&local_id])?;
    }

    conn.execute(
        "INSERT INTO links (id, source_id, target_id, relation, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        [
            &link.id,
            &link.source_id,
            &link.target_id,
            &link.relation,
            &link.created_at,
        ],
    )?;
    Ok(true)
}

/// Brings the entity in line with the newer of the incoming and the local tombstone, and records
/// the incoming one when it wins. Returns whether the entity changed.
///
/// A local tombstone for the same entity that is as new or newer wins, the same tie rule
/// as `reconcile_memory`. `set_archive_state` holds the rules for a memory.
fn follow_newest_tombstone(conn: &Connection, tombstone: &Tombstone) -> rusqlite::Result<bool> {
    let entity_id = tombstone.entity_id.as_str();

    let local = local_tombstone(conn, tombstone.entity_type, entity_id)?;
    let (action, timestamp, incoming_wins) = match local {
        Some((action, ts)) if ts.as_str() >= tombstone.timestamp.as_str() => (action, ts, false),
        _ => (tombstone.action, tombstone.timestamp.clone(), true),
    };

    let changed = match tombstone.entity_type {
        EntityType::Memory => set_archive_state(conn, entity_id, action, &timestamp)?,
        EntityType::Link => conn.execute("DELETE FROM links WHERE id = ?1", [entity_id])? > 0,
    };

    if incoming_wins {
        conn.execute(
            "INSERT OR REPLACE INTO tombstones (entity_type, entity_id, action, timestamp) \
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                tombstone.entity_type.as_str(),
                entity_id,
                action.as_str(),
                timestamp
            ],
        )?;
    }
    Ok(changed)
}

/// Returns the action and timestamp of this machine's tombstone for the entity, or None when it
/// has no tombstone.
fn local_tombstone(
    conn: &Connection,
    entity_type: EntityType,
    entity_id: &str,
) -> rusqlite::Result<Option<(TombstoneAction, String)>> {
    conn.query_row(
        "SELECT action, timestamp FROM tombstones WHERE entity_type = ?1 AND entity_id = ?2",
        [entity_type.as_str(), entity_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

/// Archives or unarchives a memory as its winning tombstone says. Returns whether the memory
/// changed.
///
/// A memory archived after the winning `unarchived` tombstone stays archived, because an imported
/// row can bring an archive without its tombstone. Erinra v0.3.0 and earlier delete old tombstones,
/// so a peer's file can hold such a row.
fn set_archive_state(
    conn: &Connection,
    id: &str,
    action: TombstoneAction,
    timestamp: &str,
) -> rusqlite::Result<bool> {
    let archived_at: Option<Option<String>> = conn
        .query_row(
            "SELECT archived_at FROM memories WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;

    match (action, archived_at) {
        (TombstoneAction::Archived, Some(None)) => {
            conn.execute(
                "UPDATE memories SET archived_at = ?1 WHERE id = ?2",
                [timestamp, id],
            )?;
            Ok(true)
        }
        (TombstoneAction::Unarchived, Some(Some(at))) if at.as_str() <= timestamp => {
            // MAX keeps a newer edit's time, which later imports are compared against.
            conn.execute(
                "UPDATE memories SET archived_at = NULL, \
                 updated_at = MAX(updated_at, ?1) WHERE id = ?2",
                [timestamp, id],
            )?;
            Ok(true)
        }
        // Already in that state, archived after the winning tombstone, or not present.
        _ => Ok(false),
    }
}

/// Brings an imported row's archive state in line with this machine's tombstone for the memory.
///
/// The edit in the row can come from a machine that has not seen the local archive or unarchive.
fn follow_local_tombstone(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    if let Some((action, timestamp)) = local_tombstone(conn, EntityType::Memory, id)? {
        set_archive_state(conn, id, action, &timestamp)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::DbConfig;
    use crate::db::test_support::hold_write_lock_elsewhere;
    use crate::embedding::{Embedder, MockEmbedder};

    fn test_db() -> Database {
        Database::open_in_memory(&DbConfig::default()).unwrap()
    }

    fn mock_embedder() -> MockEmbedder {
        MockEmbedder::new(768)
    }

    fn test_embedding(embedder: &MockEmbedder, text: &str) -> Vec<f32> {
        embedder.embed_documents(&[text]).unwrap().remove(0)
    }

    fn small_content_db() -> Database {
        let config = DbConfig {
            max_content_size: 20,
            ..DbConfig::default()
        };
        Database::open_in_memory(&config).unwrap()
    }

    #[test]
    fn apply_tombstone_link_nonexistent_returns_false() {
        let db = test_db();

        // Apply tombstone for a link that doesn't exist — should return false (not applied).
        let tombstone = Tombstone {
            entity_type: EntityType::Link,
            entity_id: "nonexistent-link-id".into(),
            action: TombstoneAction::Deleted,
            timestamp: "2026-01-01T00:00:00.000000Z".into(),
        };
        let applied = db.apply_tombstone(&tombstone).unwrap();
        assert!(
            !applied,
            "tombstone for nonexistent link should return false"
        );
    }

    #[test]
    fn apply_tombstone_link_idempotent() {
        let db = test_db();
        let emb = mock_embedder();

        // Create two memories and a link between them.
        let id1 = db
            .store(&StoreParams {
                content: "source",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "source"),
            })
            .unwrap();
        let id2 = db
            .store(&StoreParams {
                content: "target",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "target"),
            })
            .unwrap();
        let link = db.link(&id1, &id2, "related_to").unwrap();

        // First application should return true (link was deleted).
        let tombstone = Tombstone {
            entity_type: EntityType::Link,
            entity_id: link.id.clone(),
            action: TombstoneAction::Deleted,
            timestamp: "2026-01-01T00:00:00.000000Z".into(),
        };
        let applied = db.apply_tombstone(&tombstone).unwrap();
        assert!(applied, "first tombstone application should return true");

        // Second application should return false (link already gone).
        let applied2 = db.apply_tombstone(&tombstone).unwrap();
        assert!(
            !applied2,
            "second tombstone application should return false"
        );
    }

    #[test]
    fn apply_tombstone_accepts_tombstone_struct() {
        let db = test_db();
        let emb = mock_embedder();

        // Create a memory.
        let id = db
            .store(&StoreParams {
                content: "to be archived via struct",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "to be archived via struct"),
            })
            .unwrap();

        // Apply tombstone using Tombstone struct.
        let tombstone = Tombstone {
            entity_type: EntityType::Memory,
            entity_id: id.clone(),
            action: TombstoneAction::Archived,
            timestamp: "2026-01-01T00:00:00.000000Z".into(),
        };
        let applied = db.apply_tombstone(&tombstone).unwrap();
        assert!(applied, "should archive active memory");

        // Verify the memory is archived.
        let results = db.get(&[&id]).unwrap();
        assert!(results[0].memory.archived_at.is_some());

        // Second application should return false.
        let applied2 = db.apply_tombstone(&tombstone).unwrap();
        assert!(!applied2, "already archived should return false");
    }

    const T_CREATED: &str = "2026-01-01T00:00:00.000Z";
    const T_OLDER: &str = "2026-02-01T00:00:00.000Z";
    const T_LOCAL: &str = "2026-03-01T00:00:00.000Z";
    const T_NEWER: &str = "2026-04-01T00:00:00.000Z";
    const T_NEWEST: &str = "2026-05-01T00:00:00.000Z";

    fn seed_memory(db: &Database, id: &str, updated_at: &str, archived_at: Option<&str>) {
        import_row(db, id, "pinned timestamps", updated_at, archived_at);
    }

    fn import_row(
        db: &Database,
        id: &str,
        content: &str,
        updated_at: &str,
        archived_at: Option<&str>,
    ) -> ImportAction {
        db.import_memory(&ImportMemoryParams {
            id,
            content,
            memory_type: None,
            projects: &[],
            tags: &[],
            created_at: T_CREATED,
            updated_at,
            archived_at,
            embedding: &test_embedding(&mock_embedder(), content),
        })
        .unwrap()
    }

    /// Record a local tombstone at `T_LOCAL`.
    fn seed_tombstone(db: &Database, entity_type: EntityType, id: &str, action: TombstoneAction) {
        db.conn()
            .execute(
                "INSERT OR REPLACE INTO tombstones (entity_type, entity_id, action, timestamp) \
                 VALUES (?1, ?2, ?3, ?4)",
                [entity_type.as_str(), id, action.as_str(), T_LOCAL],
            )
            .unwrap();
    }

    fn tombstone_row(
        db: &Database,
        entity_type: EntityType,
        id: &str,
    ) -> (TombstoneAction, String) {
        db.conn()
            .query_row(
                "SELECT action, timestamp FROM tombstones WHERE entity_type = ?1 AND entity_id = ?2",
                [entity_type.as_str(), id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    fn incoming(entity_type: EntityType, id: &str, action: TombstoneAction, ts: &str) -> Tombstone {
        Tombstone {
            entity_type,
            entity_id: id.into(),
            action,
            timestamp: ts.into(),
        }
    }

    /// The memory's archive state either matches the local tombstone at `T_LOCAL` or contradicts
    /// it.
    #[test]
    fn apply_tombstone_memory_against_local_tombstone() {
        use TombstoneAction::{Archived, Unarchived};
        // (local action, memory archived, incoming action, incoming timestamp,
        //  expect applied, expect archived afterwards)
        let cases = [
            (Archived, true, Unarchived, T_OLDER, false, true),
            (Archived, false, Unarchived, T_OLDER, true, true),
            (Archived, true, Archived, T_LOCAL, false, true),
            (Archived, false, Archived, T_LOCAL, true, true),
            (Archived, true, Unarchived, T_LOCAL, false, true),
            (Archived, true, Unarchived, T_NEWER, true, false),
            (Archived, false, Unarchived, T_NEWER, false, false),
            (Unarchived, false, Archived, T_OLDER, false, false),
            (Unarchived, true, Archived, T_OLDER, true, false),
            (Unarchived, false, Unarchived, T_LOCAL, false, false),
            (Unarchived, true, Unarchived, T_LOCAL, true, false),
            (Unarchived, false, Archived, T_LOCAL, false, false),
            (Unarchived, false, Archived, T_NEWER, true, true),
            (Unarchived, true, Archived, T_NEWER, false, true),
        ];
        for (i, &(local, archived, action, ts, want_applied, want_archived)) in
            cases.iter().enumerate()
        {
            let case = format!(
                "case {i}: local {local:?}, archived {archived}, incoming {action:?} at {ts}"
            );
            let db = test_db();
            let id = format!("m{i}");
            seed_memory(&db, &id, T_CREATED, archived.then_some(T_CREATED));
            seed_tombstone(&db, EntityType::Memory, &id, local);

            let applied = db
                .apply_tombstone(&incoming(EntityType::Memory, &id, action, ts))
                .unwrap();

            assert_eq!(applied, want_applied, "{case}");
            let memory = &db.get(&[&id]).unwrap()[0].memory;
            assert_eq!(memory.archived_at.is_some(), want_archived, "{case}");
            let want_row = if ts > T_LOCAL {
                (action, ts)
            } else {
                (local, T_LOCAL)
            };
            assert_eq!(
                tombstone_row(&db, EntityType::Memory, &id),
                (want_row.0, want_row.1.to_string()),
                "{case}"
            );
        }
    }

    #[test]
    fn apply_tombstone_unarchive_never_moves_updated_at_back() {
        use TombstoneAction::{Archived, Unarchived};
        // (incoming action, incoming timestamp, updated_at before, expected updated_at)
        let cases = [
            // The local `unarchived` tombstone at `T_LOCAL` wins.
            (Archived, T_OLDER, T_OLDER, T_LOCAL),
            (Archived, T_OLDER, T_LOCAL, T_LOCAL),
            (Archived, T_OLDER, T_NEWER, T_NEWER),
            // The incoming `unarchived` tombstone at `T_NEWER` wins.
            (Unarchived, T_NEWER, T_LOCAL, T_NEWER),
            (Unarchived, T_NEWER, T_NEWER, T_NEWER),
            (Unarchived, T_NEWER, T_NEWEST, T_NEWEST),
        ];
        for (action, ts, updated_at, want_updated_at) in cases {
            let case = format!("incoming {action:?} at {ts}, updated_at {updated_at}");
            let db = test_db();
            seed_memory(&db, "m1", updated_at, Some(T_CREATED));
            seed_tombstone(&db, EntityType::Memory, "m1", Unarchived);

            let applied = db
                .apply_tombstone(&incoming(EntityType::Memory, "m1", action, ts))
                .unwrap();

            assert!(applied, "{case}");
            let memory = &db.get(&["m1"]).unwrap()[0].memory;
            assert!(memory.archived_at.is_none(), "{case}");
            assert_eq!(memory.updated_at, want_updated_at, "{case}");
        }
    }

    /// The memory's `archived_at` can be newer than every tombstone this machine has, as
    /// `set_archive_state` explains.
    #[test]
    fn apply_tombstone_unarchive_against_archived_at() {
        use TombstoneAction::{Archived, Unarchived};
        // (incoming action, incoming timestamp, archived_at, expect unarchived)
        let cases = [
            (Archived, T_OLDER, T_OLDER, true),
            (Archived, T_OLDER, T_LOCAL, true),
            (Archived, T_OLDER, T_NEWER, false),
            (Unarchived, T_LOCAL, T_NEWER, false),
            (Unarchived, T_NEWER, T_LOCAL, true),
            (Unarchived, T_NEWER, T_NEWER, true),
            (Unarchived, T_NEWER, T_NEWEST, false),
        ];
        for (action, ts, archived_at, want_unarchived) in cases {
            let case = format!("incoming {action:?} at {ts}, archived_at {archived_at}");
            let db = test_db();
            seed_memory(&db, "m1", T_CREATED, Some(archived_at));
            seed_tombstone(&db, EntityType::Memory, "m1", Unarchived);

            let applied = db
                .apply_tombstone(&incoming(EntityType::Memory, "m1", action, ts))
                .unwrap();

            assert_eq!(applied, want_unarchived, "{case}");
            let memory = &db.get(&["m1"]).unwrap()[0].memory;
            let want_archived_at = (!want_unarchived).then_some(archived_at);
            assert_eq!(memory.archived_at.as_deref(), want_archived_at, "{case}");
            let want_ts = if ts > T_LOCAL { ts } else { T_LOCAL };
            assert_eq!(
                tombstone_row(&db, EntityType::Memory, "m1"),
                (Unarchived, want_ts.to_string()),
                "{case}"
            );
        }
    }

    #[test]
    fn outdated_row_keeps_local_archive_and_brings_new_content() {
        let db = test_db();
        seed_memory(&db, "m1", T_CREATED, Some(T_LOCAL));
        seed_tombstone(&db, EntityType::Memory, "m1", TombstoneAction::Archived);

        let action = import_row(&db, "m1", "edited on a peer", T_NEWER, None);

        assert_eq!(action, ImportAction::Updated);
        let memory = &db.get(&["m1"]).unwrap()[0].memory;
        assert_eq!(memory.content, "edited on a peer");
        assert_eq!(memory.updated_at, T_NEWER);
        assert_eq!(memory.archived_at.as_deref(), Some(T_LOCAL));
        assert_eq!(
            tombstone_row(&db, EntityType::Memory, "m1"),
            (TombstoneAction::Archived, T_LOCAL.to_string())
        );
    }

    #[test]
    fn outdated_row_archives_only_when_newer_than_local_unarchive() {
        // (archived_at in the row, expected archived_at)
        let cases = [(T_OLDER, None), (T_LOCAL, None), (T_NEWER, Some(T_NEWER))];
        for (archived_at, want_archived_at) in cases {
            let case = format!("row archived at {archived_at}");
            let db = test_db();
            seed_memory(&db, "m1", T_LOCAL, None);
            seed_tombstone(&db, EntityType::Memory, "m1", TombstoneAction::Unarchived);

            let action = import_row(&db, "m1", "edited on a peer", T_NEWEST, Some(archived_at));

            assert_eq!(action, ImportAction::Updated, "{case}");
            let memory = &db.get(&["m1"]).unwrap()[0].memory;
            assert_eq!(memory.content, "edited on a peer", "{case}");
            assert_eq!(memory.updated_at, T_NEWEST, "{case}");
            assert_eq!(memory.archived_at.as_deref(), want_archived_at, "{case}");
        }
    }

    /// A tombstone can arrive before the row, because importing it does not need the memory.
    #[test]
    fn outdated_row_inserted_after_its_tombstone_follows_it() {
        use TombstoneAction::{Archived, Unarchived};
        // (local action, archived_at in the row, expected archived_at, expected updated_at)
        let cases = [
            (Archived, None, Some(T_LOCAL), T_OLDER),
            (Unarchived, Some(T_OLDER), None, T_LOCAL),
            (Unarchived, Some(T_NEWER), Some(T_NEWER), T_OLDER),
        ];
        for (local, archived_at, want_archived_at, want_updated_at) in cases {
            let case = format!("local {local:?}, row archived at {archived_at:?}");
            let db = test_db();
            seed_tombstone(&db, EntityType::Memory, "m1", local);

            let action = import_row(&db, "m1", "from a peer", T_OLDER, archived_at);

            assert_eq!(action, ImportAction::Inserted, "{case}");
            let memory = &db.get(&["m1"]).unwrap()[0].memory;
            assert_eq!(memory.archived_at.as_deref(), want_archived_at, "{case}");
            assert_eq!(memory.updated_at, want_updated_at, "{case}");
        }
    }

    /// The link is either gone, as its local `deleted` tombstone at `T_LOCAL` says, or still
    /// present.
    #[test]
    fn apply_tombstone_link_against_local_tombstone() {
        let emb = mock_embedder();
        // (link present, incoming timestamp, expect applied)
        let cases = [
            (false, T_OLDER, false),
            (true, T_OLDER, true),
            (false, T_LOCAL, false),
            (true, T_LOCAL, true),
            (false, T_NEWER, false),
            (true, T_NEWER, true),
        ];
        for (i, &(present, ts, want_applied)) in cases.iter().enumerate() {
            let case = format!("case {i}: link present {present}, incoming at {ts}");
            let db = test_db();
            let mut ids = Vec::new();
            for content in ["link source", "link target"] {
                ids.push(
                    db.store(&StoreParams {
                        content,
                        memory_type: None,
                        projects: &[],
                        tags: &[],
                        links: &[],
                        embedding: &test_embedding(&emb, content),
                    })
                    .unwrap(),
                );
            }
            let link = db.link(&ids[0], &ids[1], "related_to").unwrap();
            if !present {
                db.conn()
                    .execute("DELETE FROM links WHERE id = ?1", [&link.id])
                    .unwrap();
            }
            seed_tombstone(&db, EntityType::Link, &link.id, TombstoneAction::Deleted);

            let applied = db
                .apply_tombstone(&incoming(
                    EntityType::Link,
                    &link.id,
                    TombstoneAction::Deleted,
                    ts,
                ))
                .unwrap();

            assert_eq!(applied, want_applied, "{case}");
            assert!(db.export_links().unwrap().is_empty(), "{case}");
            let want_ts = if ts > T_LOCAL { ts } else { T_LOCAL };
            assert_eq!(
                tombstone_row(&db, EntityType::Link, &link.id),
                (TombstoneAction::Deleted, want_ts.to_string()),
                "{case}"
            );
        }
    }

    fn link_between(id: &str, source: &str, target: &str, created_at: &str) -> Link {
        Link {
            id: id.into(),
            source_id: source.into(),
            target_id: target.into(),
            relation: "related_to".into(),
            created_at: created_at.into(),
            content: None,
        }
    }

    fn seed_link(db: &Database, id: &str, created_at: &str) -> ImportAction {
        import_one_link(db, link_between(id, "source", "target", created_at))
    }

    fn import_one_link(db: &Database, link: Link) -> ImportAction {
        match db.import_links(&[], &[link]).unwrap().links_inserted {
            0 => ImportAction::Skipped,
            _ => ImportAction::Inserted,
        }
    }

    #[test]
    fn import_link_same_link_tie_goes_to_higher_id() {
        use ImportAction::{Inserted, Skipped};
        // (local id, incoming id, expected action)
        let cases = [("l1", "l2", Inserted), ("l2", "l1", Skipped)];
        for (local, incoming, want) in cases {
            let db = test_db();
            seed_memory(&db, "source", T_CREATED, None);
            seed_memory(&db, "target", T_CREATED, None);
            seed_link(&db, local, T_LOCAL);

            let action = seed_link(&db, incoming, T_LOCAL);

            assert_eq!(action, want, "local {local}, incoming {incoming}");
            let links = db.export_links().unwrap();
            let ids: Vec<&str> = links.iter().map(|l| l.id.as_str()).collect();
            assert_eq!(ids, ["l2"], "local {local}, incoming {incoming}");
        }
    }

    #[test]
    fn import_link_same_link_loser_gets_deleted_tombstone() {
        // (local created_at, incoming created_at, losing id, loser already has a tombstone)
        let cases = [
            (T_OLDER, T_NEWER, "local", false),
            (T_OLDER, T_NEWER, "local", true),
            (T_NEWER, T_OLDER, "incoming", false),
            (T_NEWER, T_OLDER, "incoming", true),
        ];
        for (local_at, incoming_at, loser, has_tombstone) in cases {
            let case = format!("{loser} link loses, has tombstone: {has_tombstone}");
            let db = test_db();
            seed_memory(&db, "source", T_CREATED, None);
            seed_memory(&db, "target", T_CREATED, None);
            seed_link(&db, "local", local_at);
            if has_tombstone {
                seed_tombstone(&db, EntityType::Link, loser, TombstoneAction::Deleted);
            }
            let before: String = db
                .conn()
                .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')", [], |row| {
                    row.get(0)
                })
                .unwrap();

            seed_link(&db, "incoming", incoming_at);

            let (action, timestamp) = tombstone_row(&db, EntityType::Link, loser);
            assert_eq!(action, TombstoneAction::Deleted, "{case}");
            if has_tombstone {
                assert_eq!(timestamp, T_LOCAL, "{case}");
            } else {
                assert!(timestamp >= before, "{case}: {timestamp} < {before}");
            }
            assert_eq!(db.export_tombstones().unwrap().len(), 1, "{case}");
        }
    }

    /// Each case starts with the memories `source` and `target`, and the link `l1` between them.
    #[test]
    fn import_links_boundary_cases() {
        let l1 = || link_between("l1", "source", "target", T_LOCAL);
        let older_l2 = || link_between("l2", "source", "target", T_OLDER);
        let new = || link_between("new", "target", "source", T_LOCAL);
        let no_memory = || link_between("no memory", "source", "missing", T_LOCAL);
        // (case, IDs of the tombstones, links, tombstones applied, links inserted,
        //  IDs of the links afterwards)
        let cases = [
            ("neither", vec![], vec![], 0, 0, vec!["l1"]),
            ("only a tombstone", vec!["l1"], vec![], 1, 0, vec![]),
            ("unknown tombstone", vec!["other"], vec![], 0, 0, vec!["l1"]),
            (
                "only links",
                vec![],
                vec![l1(), new()],
                0,
                1,
                vec!["l1", "new"],
            ),
            (
                "missing memory",
                vec![],
                vec![no_memory(), new()],
                0,
                1,
                vec!["l1", "new"],
            ),
            (
                "local link and its tombstone",
                vec!["l1"],
                vec![l1()],
                1,
                0,
                vec![],
            ),
            (
                "new link and its tombstone",
                vec!["new"],
                vec![new()],
                0,
                0,
                vec!["l1"],
            ),
            (
                "older replacement",
                vec!["l1"],
                vec![older_l2()],
                1,
                1,
                vec!["l2"],
            ),
            (
                "one ID for two links",
                vec![],
                vec![new(), link_between("new", "source", "source", T_LOCAL)],
                0,
                1,
                vec!["l1", "new"],
            ),
        ];
        for (case, deleted, links, tombstones_applied, links_inserted, want_ids) in cases {
            let db = test_db();
            seed_memory(&db, "source", T_CREATED, None);
            seed_memory(&db, "target", T_CREATED, None);
            seed_link(&db, "l1", T_LOCAL);
            let tombstones: Vec<Tombstone> = deleted
                .iter()
                .map(|id| incoming(EntityType::Link, id, TombstoneAction::Deleted, T_NEWER))
                .collect();

            let counts = db.import_links(&tombstones, &links).unwrap();

            let want_counts = LinkImportCounts {
                tombstones_applied,
                links_inserted,
            };
            assert_eq!(counts, want_counts, "{case}");
            let links = db.export_links().unwrap();
            let ids: Vec<&str> = links.iter().map(|l| l.id.as_str()).collect();
            assert_eq!(ids, want_ids, "{case}");
            let recorded = db.export_tombstones().unwrap();
            let recorded: Vec<&str> = recorded.iter().map(|t| t.entity_id.as_str()).collect();
            assert_eq!(recorded, deleted, "{case}");
        }
    }

    #[test]
    fn outdated_link_does_not_replace_live_link() {
        let db = test_db();
        seed_memory(&db, "source", T_CREATED, None);
        seed_memory(&db, "target", T_CREATED, None);
        seed_link(&db, "live", T_OLDER);
        seed_tombstone(&db, EntityType::Link, "deleted", TombstoneAction::Deleted);

        let action = seed_link(&db, "deleted", T_NEWER);

        assert_eq!(action, ImportAction::Skipped);
        let links = db.export_links().unwrap();
        let ids: Vec<&str> = links.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(ids, ["live"]);
        assert_eq!(db.export_tombstones().unwrap().len(), 1);
    }

    /// Open a file-backed database with the memories `source` and `target`, then hold its write
    /// lock as `hold_write_lock_elsewhere` does.
    fn db_with_write_lock_held_elsewhere(dir: &tempfile::TempDir, pending_sql: &str) -> Database {
        let mut db = Database::open(&dir.path().join("db.sqlite"), &DbConfig::default()).unwrap();
        seed_memory(&db, "source", T_CREATED, None);
        seed_memory(&db, "target", T_CREATED, None);
        hold_write_lock_elsewhere(&mut db, pending_sql);
        db
    }

    #[test]
    fn import_memory_accepts_concurrent_edit_that_inserts_it_first() {
        use ImportAction::{Skipped, Updated};
        // (updated_at of the row inserted first, expected action, expected content)
        let cases = [
            (T_OLDER, Updated, "incoming"),
            (T_LOCAL, Skipped, "inserted first"),
            (T_NEWER, Skipped, "inserted first"),
        ];
        for (updated_at, want_action, want_content) in cases {
            let dir = tempfile::tempdir().unwrap();
            let insert = format!(
                "INSERT INTO memories (id, content, updated_at) \
                 VALUES ('m1', 'inserted first', '{updated_at}')"
            );
            let db = db_with_write_lock_held_elsewhere(&dir, &insert);

            let action = import_row(&db, "m1", "incoming", T_LOCAL, None);

            assert_eq!(action, want_action, "inserted at {updated_at}");
            assert!(db.conn().is_autocommit(), "a transaction is still open");
            let memory = &db.get(&["m1"]).unwrap()[0].memory;
            assert_eq!(memory.content, want_content, "inserted at {updated_at}");
        }
    }

    #[test]
    fn import_link_waits_for_write_lock_of_another_connection() {
        let dir = tempfile::tempdir().unwrap();
        let db = db_with_write_lock_held_elsewhere(&dir, "");

        let action = seed_link(&db, "l1", T_LOCAL);

        assert_eq!(action, ImportAction::Inserted);
        assert_eq!(db.export_links().unwrap().len(), 1);
    }

    #[test]
    fn import_links_takes_link_whose_memory_arrives_while_waiting_for_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let insert = "INSERT INTO memories (id, content) VALUES ('late', 'added elsewhere')";
        let db = db_with_write_lock_held_elsewhere(&dir, insert);
        let tombstone = incoming(
            EntityType::Link,
            "unrelated",
            TombstoneAction::Deleted,
            T_LOCAL,
        );

        let counts = db
            .import_links(
                &[tombstone],
                &[link_between("l1", "source", "late", T_LOCAL)],
            )
            .unwrap();

        assert_eq!(counts.links_inserted, 1);
        assert_eq!(db.export_links().unwrap()[0].target_id, "late");
    }

    #[test]
    fn import_link_skips_link_that_another_connection_imports_first() {
        let dir = tempfile::tempdir().unwrap();
        let insert = format!(
            "INSERT INTO links (id, source_id, target_id, relation, created_at) \
             VALUES ('l1', 'source', 'target', 'related_to', '{T_LOCAL}')"
        );
        let db = db_with_write_lock_held_elsewhere(&dir, &insert);

        let action = seed_link(&db, "l1", T_LOCAL);

        assert_eq!(action, ImportAction::Skipped);
        assert!(db.conn().is_autocommit(), "a transaction is still open");
        assert_eq!(db.export_links().unwrap().len(), 1);
        assert!(db.export_tombstones().unwrap().is_empty());
    }

    #[test]
    fn outdated_link_skipped_when_another_connection_deletes_it_first() {
        let dir = tempfile::tempdir().unwrap();
        let pending = "INSERT INTO tombstones (entity_type, entity_id, action) \
                       VALUES ('link', 'l1', 'deleted')";
        let db = db_with_write_lock_held_elsewhere(&dir, pending);

        let action = seed_link(&db, "l1", T_LOCAL);

        assert_eq!(action, ImportAction::Skipped);
        assert!(db.conn().is_autocommit(), "a transaction is still open");
        assert!(db.export_links().unwrap().is_empty());
    }

    #[test]
    fn import_link_skips_without_waiting_for_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let db = Database::open(&path, &DbConfig::default()).unwrap();
        seed_memory(&db, "source", T_CREATED, None);
        seed_memory(&db, "target", T_CREATED, None);
        seed_link(&db, "l1", T_LOCAL);
        let holder = rusqlite::Connection::open(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        db.conn().busy_timeout(std::time::Duration::ZERO).unwrap();

        // (id, source, target)
        let cases = [
            ("l1", "source", "target"),
            ("l2", "missing", "target"),
            ("l3", "source", "missing"),
        ];
        for (id, source, target) in cases {
            let action = import_one_link(&db, link_between(id, source, target, T_NEWER));
            assert_eq!(action, ImportAction::Skipped, "{id}");
            assert!(db.conn().is_autocommit(), "{id} left a transaction open");
        }
        let counts = db.import_links(&[], &[]).unwrap();
        assert_eq!(counts, LinkImportCounts::default());
        assert_eq!(db.export_links().unwrap().len(), 1);
        assert!(db.export_tombstones().unwrap().is_empty());
    }

    #[test]
    fn export_tombstones_returns_tombstone_structs() {
        let db = test_db();

        // Create a tombstone directly.
        db.create_tombstone(EntityType::Memory, "mem-abc", TombstoneAction::Archived)
            .unwrap();

        // Export and verify we get Tombstone structs with correct fields.
        let tombstones: Vec<Tombstone> = db.export_tombstones().unwrap();
        assert_eq!(tombstones.len(), 1);
        assert_eq!(tombstones[0].entity_type, EntityType::Memory);
        assert_eq!(tombstones[0].entity_id, "mem-abc");
        assert_eq!(tombstones[0].action, TombstoneAction::Archived);
        assert!(
            !tombstones[0].timestamp.is_empty(),
            "timestamp should be set"
        );
    }

    #[test]
    fn import_memory_accepts_params_struct() {
        let db = test_db();
        let emb = mock_embedder();
        let embedding = test_embedding(&emb, "imported via struct");

        let params = ImportMemoryParams {
            id: "import-struct-1",
            content: "imported via struct",
            memory_type: Some("note"),
            projects: &["proj-a"],
            tags: &["rust"],
            created_at: "2026-01-01T00:00:00.000000Z",
            updated_at: "2026-01-01T00:00:00.000000Z",
            archived_at: None,
            embedding: &embedding,
        };
        let action = db.import_memory(&params).unwrap();
        assert_eq!(action, ImportAction::Inserted);

        // Verify the memory was stored correctly.
        let results = db.get(&["import-struct-1"]).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].memory.content, "imported via struct");
        assert_eq!(results[0].memory.memory_type.as_deref(), Some("note"));
        assert_eq!(results[0].memory.projects, vec!["proj-a"]);
        assert_eq!(results[0].memory.tags, vec!["rust"]);
    }

    #[test]
    fn import_memory_rejects_oversized_content() {
        let db = small_content_db();
        let emb = mock_embedder();
        let big = "x".repeat(21);
        let embedding = test_embedding(&emb, &big);

        let params = ImportMemoryParams {
            id: "import-id-1",
            content: &big,
            memory_type: None,
            projects: &[],
            tags: &[],
            created_at: "2026-01-01T00:00:00.000000Z",
            updated_at: "2026-01-01T00:00:00.000000Z",
            archived_at: None,
            embedding: &embedding,
        };
        let err = db.import_memory(&params).unwrap_err();
        assert!(matches!(
            err,
            DbError::ContentTooLarge {
                actual: 21,
                max: 20
            }
        ));
    }

    #[test]
    fn reconcile_memory_returns_insert_for_unknown_id() {
        let db = test_db();
        let decision = db
            .reconcile_memory("nonexistent-id", "2026-01-01T00:00:00.000000Z")
            .unwrap();
        assert_eq!(decision, ReconcileDecision::Insert);
    }

    #[test]
    fn reconcile_memory_returns_update_when_remote_is_newer() {
        let db = test_db();
        let emb = mock_embedder();
        let embedding = test_embedding(&emb, "existing memory");

        db.import_memory(&ImportMemoryParams {
            id: "rec-1",
            content: "existing memory",
            memory_type: None,
            projects: &[],
            tags: &[],
            created_at: "2026-01-01T00:00:00.000000Z",
            updated_at: "2026-01-01T00:00:00.000000Z",
            archived_at: None,
            embedding: &embedding,
        })
        .unwrap();

        let decision = db
            .reconcile_memory("rec-1", "2026-06-01T00:00:00.000000Z")
            .unwrap();
        assert_eq!(decision, ReconcileDecision::Update);
    }

    #[test]
    fn reconcile_memory_returns_skip_when_local_is_newer() {
        let db = test_db();
        let emb = mock_embedder();
        let embedding = test_embedding(&emb, "newer local");

        db.import_memory(&ImportMemoryParams {
            id: "rec-2",
            content: "newer local",
            memory_type: None,
            projects: &[],
            tags: &[],
            created_at: "2026-01-01T00:00:00.000000Z",
            updated_at: "2026-06-01T00:00:00.000000Z",
            archived_at: None,
            embedding: &embedding,
        })
        .unwrap();

        let decision = db
            .reconcile_memory("rec-2", "2026-01-01T00:00:00.000000Z")
            .unwrap();
        assert_eq!(decision, ReconcileDecision::Skip);
    }

    #[test]
    fn import_memory_updates_existing_memory() {
        let db = test_db();
        let emb = mock_embedder();
        let embedding_old = test_embedding(&emb, "old content");

        // Insert an existing memory first.
        db.import_memory(&ImportMemoryParams {
            id: "write-2",
            content: "old content",
            memory_type: Some("note"),
            projects: &["proj-a"],
            tags: &["old"],
            created_at: "2026-01-01T00:00:00.000000Z",
            updated_at: "2026-01-01T00:00:00.000000Z",
            archived_at: None,
            embedding: &embedding_old,
        })
        .unwrap();

        // Now import a newer version.
        let embedding_new = test_embedding(&emb, "updated content");
        let action = db
            .import_memory(&ImportMemoryParams {
                id: "write-2",
                content: "updated content",
                memory_type: Some("pattern"),
                projects: &["proj-b"],
                tags: &["new"],
                created_at: "2026-01-01T00:00:00.000000Z",
                updated_at: "2026-06-01T00:00:00.000000Z",
                archived_at: None,
                embedding: &embedding_new,
            })
            .unwrap();

        assert_eq!(action, ImportAction::Updated);

        let results = db.get(&["write-2"]).unwrap();
        assert_eq!(results.len(), 1);
        let m = &results[0].memory;
        assert_eq!(m.content, "updated content");
        assert_eq!(m.memory_type.as_deref(), Some("pattern"));
        assert_eq!(m.projects, vec!["proj-b"]);
        assert_eq!(m.tags, vec!["new"]);
    }

    #[test]
    fn reconcile_memory_returns_skip_on_timestamp_tie() {
        let db = test_db();
        let emb = mock_embedder();
        let embedding = test_embedding(&emb, "tie breaker");

        db.import_memory(&ImportMemoryParams {
            id: "rec-3",
            content: "tie breaker",
            memory_type: None,
            projects: &[],
            tags: &[],
            created_at: "2026-01-01T00:00:00.000000Z",
            updated_at: "2026-03-15T12:00:00.000000Z",
            archived_at: None,
            embedding: &embedding,
        })
        .unwrap();

        let decision = db
            .reconcile_memory("rec-3", "2026-03-15T12:00:00.000000Z")
            .unwrap();
        assert_eq!(decision, ReconcileDecision::Skip);
    }

    #[test]
    fn unarchive_tombstone_exports_and_applies_correctly() {
        let db = test_db();
        let emb = mock_embedder();

        // Store and archive a memory.
        let id = db
            .store(&StoreParams {
                content: "will be archived then unarchived",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "will be archived then unarchived"),
            })
            .unwrap();
        db.archive(&id).unwrap();

        // Unarchive it — this writes an 'unarchived' tombstone.
        db.unarchive(&id).unwrap();

        // Export tombstones — this must NOT fail even though the action is 'unarchived'.
        let tombstones = db.export_tombstones().unwrap();
        assert_eq!(tombstones.len(), 1);
        assert_eq!(tombstones[0].entity_id, id);
        assert_eq!(tombstones[0].action, TombstoneAction::Unarchived);

        // Now test that apply_tombstone handles the Unarchived action:
        // create a fresh DB, store and archive the same memory, then apply the tombstone.
        let db2 = test_db();
        let emb2 = mock_embedder();
        let embedding = test_embedding(&emb2, "will be archived then unarchived");
        db2.import_memory(&ImportMemoryParams {
            id: &id,
            content: "will be archived then unarchived",
            memory_type: None,
            projects: &[],
            tags: &[],
            created_at: "2026-01-01T00:00:00.000000Z",
            updated_at: "2026-01-01T00:00:00.000000Z",
            archived_at: Some("2026-01-02T00:00:00.000000Z"),
            embedding: &embedding,
        })
        .unwrap();

        // Memory should be archived.
        let results = db2.get(&[&id]).unwrap();
        assert!(results[0].memory.archived_at.is_some());

        // Apply the unarchive tombstone.
        let applied = db2.apply_tombstone(&tombstones[0]).unwrap();
        assert!(applied, "unarchive tombstone should be applied");

        // Memory should now be unarchived.
        let results = db2.get(&[&id]).unwrap();
        assert!(
            results[0].memory.archived_at.is_none(),
            "archived_at should be cleared after applying unarchive tombstone"
        );
    }

    // ── embedding-storage invariant on import paths (erin-mgre) ──────────

    /// Read the raw embedding BLOB for a memory id.
    fn blob_for(db: &Database, id: &str) -> Option<Vec<u8>> {
        db.conn()
            .query_row(
                "SELECT embedding FROM memories WHERE id = ?1",
                [id],
                |row| row.get::<_, Option<Vec<u8>>>(0),
            )
            .unwrap()
    }

    /// Count vec0 rows for a memory id.
    fn vec_count(db: &Database, id: &str) -> i64 {
        db.conn()
            .query_row(
                "SELECT count(*) FROM memory_embeddings WHERE memory_id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// Nearest neighbour id for a KNN MATCH (None if empty).
    fn knn_nearest(db: &Database, embedding: &[f32]) -> Option<String> {
        let bytes = embedding_to_bytes(embedding);
        db.conn()
            .query_row(
                "SELECT memory_id FROM memory_embeddings \
                 WHERE embedding MATCH ?1 ORDER BY distance ASC LIMIT 1",
                rusqlite::params![bytes],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
    }

    /// Assert BLOB == expected LE bytes, exactly one vec0 row, and self KNN match.
    fn assert_stores_agree(db: &Database, id: &str, embedding: &[f32]) {
        let expected = embedding_to_bytes(embedding);
        assert_eq!(
            blob_for(db, id).as_deref(),
            Some(expected.as_slice()),
            "memories.embedding BLOB should hold the expected LE bytes"
        );
        assert_eq!(
            vec_count(db, id),
            1,
            "memory_embeddings should have exactly one row for {id}"
        );
        assert_eq!(
            knn_nearest(db, embedding).as_deref(),
            Some(id),
            "KNN MATCH should return {id} as nearest neighbour of its own vector"
        );
    }

    #[test]
    fn stores_agree_after_import_insert() {
        let db = test_db();
        let emb = mock_embedder();
        let embedding = test_embedding(&emb, "imported insert");

        let action = db
            .import_memory(&ImportMemoryParams {
                id: "imp-ins-1",
                content: "imported insert",
                memory_type: None,
                projects: &[],
                tags: &[],
                created_at: "2026-01-01T00:00:00.000000Z",
                updated_at: "2026-01-01T00:00:00.000000Z",
                archived_at: None,
                embedding: &embedding,
            })
            .unwrap();
        assert_eq!(action, ImportAction::Inserted);

        assert_stores_agree(&db, "imp-ins-1", &embedding);
    }

    #[test]
    fn stores_agree_after_import_update() {
        let db = test_db();
        let emb = mock_embedder();

        // Insert an existing memory.
        db.import_memory(&ImportMemoryParams {
            id: "imp-upd-1",
            content: "old content",
            memory_type: None,
            projects: &[],
            tags: &[],
            created_at: "2026-01-01T00:00:00.000000Z",
            updated_at: "2026-01-01T00:00:00.000000Z",
            archived_at: None,
            embedding: &test_embedding(&emb, "old content"),
        })
        .unwrap();

        // Import a newer version — drives the Update path with a new embedding.
        let new_embedding = test_embedding(&emb, "newer content body");
        let action = db
            .import_memory(&ImportMemoryParams {
                id: "imp-upd-1",
                content: "newer content body",
                memory_type: None,
                projects: &[],
                tags: &[],
                created_at: "2026-01-01T00:00:00.000000Z",
                updated_at: "2026-06-01T00:00:00.000000Z",
                archived_at: None,
                embedding: &new_embedding,
            })
            .unwrap();
        assert_eq!(action, ImportAction::Updated);

        assert_stores_agree(&db, "imp-upd-1", &new_embedding);
    }

    #[test]
    fn export_import_roundtrip_rehydrates_vec_index() {
        // Source DB: store a memory with a known embedding.
        let src = test_db();
        let emb = mock_embedder();
        let embedding = test_embedding(&emb, "round trip subject");
        let id = src
            .store(&StoreParams {
                content: "round trip subject",
                memory_type: Some("fact"),
                projects: &["proj"],
                tags: &["tag"],
                links: &[],
                embedding: &embedding,
            })
            .unwrap();

        // Export carries the embedding via the memories.embedding BLOB.
        let exported = src.export_memories(None).unwrap();
        let exported = exported.iter().find(|m| m.id == id).unwrap();

        // Fresh destination DB: import the exported memory. The BLOB travels with the
        // row and the insert trigger must rehydrate the vec0 index.
        let dst = test_db();
        let action = dst
            .import_memory(&ImportMemoryParams {
                id: &exported.id,
                content: &exported.content,
                memory_type: exported.memory_type.as_deref(),
                projects: &exported
                    .projects
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>(),
                tags: &exported.tags.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                created_at: &exported.created_at,
                updated_at: &exported.updated_at,
                archived_at: exported.archived_at.as_deref(),
                embedding: &embedding,
            })
            .unwrap();
        assert_eq!(action, ImportAction::Inserted);

        // Both stores agree in the destination, and a KNN MATCH finds the imported row.
        assert_stores_agree(&dst, &id, &embedding);

        // End-to-end: a vector search in the fresh DB returns the imported memory.
        let query_embedding = emb.embed_query("round trip subject").unwrap();
        let results = dst
            .search(&SearchParams {
                query: "round trip subject",
                query_embedding: &query_embedding,
                ..Default::default()
            })
            .unwrap()
            .results;
        assert!(
            results.iter().any(|h| h.memory.id == id),
            "imported memory should be findable via search after round-trip"
        );
    }

    #[test]
    fn link_supersedes_archive_converges_through_sync() {
        let src = test_db();
        let emb = mock_embedder();
        let mut ids = Vec::new();
        for content in ["old deploy notes", "new deploy notes"] {
            ids.push(
                src.store(&StoreParams {
                    content,
                    memory_type: None,
                    projects: &[],
                    tags: &[],
                    links: &[],
                    embedding: &test_embedding(&emb, content),
                })
                .unwrap(),
            );
        }
        let (old, new) = (&ids[0], &ids[1]);

        let dst = test_db();
        let import_all_memories = |memories: &[Memory]| {
            for m in memories {
                dst.import_memory(&ImportMemoryParams {
                    id: &m.id,
                    content: &m.content,
                    memory_type: m.memory_type.as_deref(),
                    projects: &[],
                    tags: &[],
                    created_at: &m.created_at,
                    updated_at: &m.updated_at,
                    archived_at: m.archived_at.as_deref(),
                    embedding: &test_embedding(&emb, &m.content),
                })
                .unwrap();
            }
        };
        import_all_memories(&src.export_memories(None).unwrap());
        assert!(dst.get(&[old]).unwrap()[0].memory.archived_at.is_none());

        src.link(new, old, "supersedes").unwrap();

        // Archiving leaves updated_at unchanged, so the memory import skips the row and the
        // tombstone carries the archive.
        import_all_memories(&src.export_memories(None).unwrap());
        dst.import_links(&[], &src.export_links().unwrap()).unwrap();
        for tombstone in src.export_tombstones().unwrap() {
            dst.apply_tombstone(&tombstone).unwrap();
        }

        let fetched = dst.get(&[old]).unwrap();
        assert!(fetched[0].memory.archived_at.is_some());
        assert_eq!(fetched[0].incoming_links.len(), 1);
        assert_eq!(fetched[0].incoming_links[0].relation, "supersedes");
        assert!(dst.get(&[new]).unwrap()[0].memory.archived_at.is_none());
    }
}
