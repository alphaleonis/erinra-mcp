//! JSONL export/import and filesystem-based sync.

pub mod background;

use std::io::{BufRead, BufReader, Read, Write};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::db::types::{
    EntityType, ImportAction, ImportMemoryParams, Link, ReconcileDecision, Tombstone,
};

// ── Sync record types ────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "record_type", rename_all = "snake_case")]
pub enum SyncRecord {
    Memory(MemoryRecord),
    Link(Link),
    Tombstone(Tombstone),
}

/// Sync wire format for memories. Separate from `db::types::Memory` because
/// the wire format excludes local-only fields (last_accessed_at, access_count,
/// truncated) that are not synced between machines.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: String,
    pub content: String,
    #[serde(rename = "type")]
    pub memory_type: Option<String>,
    pub projects: Vec<String>,
    pub tags: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
    pub archived_at: Option<String>,
}

// ── Export/Import options and stats ──────────────────────────────────

#[derive(Default)]
pub struct ExportOptions {
    /// The timestamp after which a memory must have been updated to be exported, or None to export
    /// every memory. It does not filter links and tombstones.
    pub since: Option<String>,
}

#[derive(Debug, Default)]
pub struct ImportStats {
    pub memories_inserted: usize,
    pub memories_updated: usize,
    pub memories_skipped: usize,
    pub links_inserted: usize,
    pub links_skipped: usize,
    pub tombstones_applied: usize,
    pub tombstones_skipped: usize,
}

// ── Export ───────────────────────────────────────────────────────────

/// Export memories, links, and tombstones to a JSONL writer.
/// Returns the number of records written.
///
/// The export always includes every link, because a link's `created_at` does not say when the link
/// arrived on this machine.
pub fn export(db: &Database, writer: &mut dyn Write, opts: &ExportOptions) -> Result<usize> {
    // Without one snapshot, the file could hold a replaced link's tombstone but not its replacement.
    let _snapshot = db.conn().unchecked_transaction()?;
    let mut count = 0;

    // Export memories.
    let memories = db.export_memories(opts.since.as_deref())?;
    for m in &memories {
        let record = SyncRecord::Memory(MemoryRecord {
            id: m.id.clone(),
            content: m.content.clone(),
            memory_type: m.memory_type.clone(),
            projects: m.projects.clone(),
            tags: m.tags.clone(),
            created_at: m.created_at.clone(),
            updated_at: m.updated_at.clone(),
            archived_at: m.archived_at.clone(),
        });
        serde_json::to_writer(&mut *writer, &record)?;
        writer.write_all(b"\n")?;
        count += 1;
    }

    // Export links.
    let links = db.export_links()?;
    for l in &links {
        let record = SyncRecord::Link(l.clone());
        serde_json::to_writer(&mut *writer, &record)?;
        writer.write_all(b"\n")?;
        count += 1;
    }

    // Export tombstones.
    let tombstones = db.export_tombstones()?;
    for t in &tombstones {
        let record = SyncRecord::Tombstone(t.clone());
        serde_json::to_writer(&mut *writer, &record)?;
        writer.write_all(b"\n")?;
        count += 1;
    }

    Ok(count)
}

// ── Import ──────────────────────────────────────────────────────────

/// Import memories, links, and tombstones from a JSONL reader.
/// Expects plain-text JSONL — callers must handle gzip decompression if needed.
/// See `background::import_from_file` for a file-based wrapper with auto-detection.
///
/// Uses a multi-phase pipeline to enable batch embedding (significantly faster than
/// per-record embedding). Phase 1 reconciliation filters skips before the expensive
/// embedding step. Phase 3 calls import_memory(), which decides again under the write lock,
/// so a newer edit that another process commits in the meantime is kept. The embedding of
/// the skipped memory is then wasted.
///
/// The import applies the file's link tombstones before its links, so a link that the file deletes
/// never competes with its replacement. `Database::import_links` does both in one transaction.
pub fn import<F>(db: &Database, embed_batch: F, reader: &mut dyn Read) -> Result<ImportStats>
where
    F: Fn(&[&str]) -> Result<Vec<Vec<f32>>>,
{
    let mut stats = ImportStats::default();
    let buf_reader = BufReader::new(reader);
    let mut pending_memories: Vec<MemoryRecord> = Vec::new();
    let mut deferred_links: Vec<Link> = Vec::new();
    let mut link_tombstones: Vec<Tombstone> = Vec::new();
    let mut memory_tombstones: Vec<Tombstone> = Vec::new();

    // Phase 1: Parse + reconcile (collect all records, defer writes)
    // The later phases write the records by type, whatever their order in the file.
    for (line_num, line_result) in buf_reader.lines().enumerate() {
        let line = line_result.with_context(|| format!("failed to read line {}", line_num + 1))?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let record: SyncRecord = serde_json::from_str(line)
            .with_context(|| format!("invalid JSON on line {}", line_num + 1))?;

        match record {
            SyncRecord::Memory(m) => {
                let max = db.max_content_size();
                if m.content.len() > max {
                    tracing::warn!(
                        id = m.id,
                        actual = m.content.len(),
                        max,
                        "skipping oversized memory during import"
                    );
                    stats.memories_skipped += 1;
                    continue;
                }
                let decision = db.reconcile_memory(&m.id, &m.updated_at)?;
                match decision {
                    ReconcileDecision::Skip => stats.memories_skipped += 1,
                    _ => pending_memories.push(m),
                }
            }
            SyncRecord::Link(l) => deferred_links.push(l),
            SyncRecord::Tombstone(t) => match t.entity_type {
                EntityType::Link => link_tombstones.push(t),
                EntityType::Memory => memory_tombstones.push(t),
            },
        }
    }

    // Phase 2: Batch embed
    if !pending_memories.is_empty() {
        // import_memory() checks this again, but only after the expensive embedding step.
        db.check_embedding_model()?;
        let texts: Vec<&str> = pending_memories
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        let embeddings = embed_batch(&texts)?;
        anyhow::ensure!(
            embeddings.len() == texts.len(),
            "embed_batch returned {} embeddings for {} inputs",
            embeddings.len(),
            texts.len()
        );

        // Phase 3: Write memories
        for (m, embedding) in pending_memories.iter().zip(embeddings) {
            let projects: Vec<&str> = m.projects.iter().map(|s| s.as_str()).collect();
            let tags: Vec<&str> = m.tags.iter().map(|s| s.as_str()).collect();

            let action = db.import_memory(&ImportMemoryParams {
                id: &m.id,
                content: &m.content,
                memory_type: m.memory_type.as_deref(),
                projects: &projects,
                tags: &tags,
                created_at: &m.created_at,
                updated_at: &m.updated_at,
                archived_at: m.archived_at.as_deref(),
                embedding: &embedding,
            })?;

            match action {
                ImportAction::Inserted => stats.memories_inserted += 1,
                ImportAction::Updated => stats.memories_updated += 1,
                ImportAction::Skipped => stats.memories_skipped += 1,
            }
        }
    }

    // Phase 4: Apply link tombstones and write links (after memories exist)
    let counts = db.import_links(&link_tombstones, &deferred_links)?;
    stats.tombstones_applied += counts.tombstones_applied;
    stats.tombstones_skipped += link_tombstones.len() - counts.tombstones_applied;
    stats.links_inserted += counts.links_inserted;
    stats.links_skipped += deferred_links.len() - counts.links_inserted;

    // Phase 5: Apply memory tombstones (after memories exist)
    for t in &memory_tombstones {
        if db.apply_tombstone(t)? {
            stats.tombstones_applied += 1;
        } else {
            stats.tombstones_skipped += 1;
        }
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::DbConfig;
    use crate::db::test_support::{hold_write_lock_elsewhere, switch_model_elsewhere};
    use crate::db::types::{StoreParams, TombstoneAction};
    use crate::embedding::{Embedder, MockEmbedder};

    fn test_db() -> Database {
        Database::open_in_memory(&DbConfig::default()).unwrap()
    }

    fn mock_embedder() -> MockEmbedder {
        MockEmbedder::new(768)
    }

    fn test_embedding(embedder: &MockEmbedder, text: &str) -> Vec<f32> {
        embedder.embed_one(text).unwrap()
    }

    #[test]
    fn import_with_closure_embeds_and_stores_correctly() {
        let db_a = test_db();
        let emb = mock_embedder();
        let embedding = test_embedding(&emb, "closures are great");

        let id = db_a
            .store(&StoreParams {
                content: "closures are great",
                memory_type: Some("fact"),
                projects: &["test"],
                tags: &["rust"],
                links: &[],
                embedding: &embedding,
            })
            .unwrap();

        // Export from DB A
        let mut buf = Vec::new();
        let opts = ExportOptions::default();
        export(&db_a, &mut buf, &opts).unwrap();

        // Import into fresh DB B using closure syntax
        let db_b = test_db();
        let stats = import(
            &db_b,
            |texts| emb.embed_documents(texts),
            &mut buf.as_slice(),
        )
        .unwrap();
        assert_eq!(stats.memories_inserted, 1);

        // Verify the memory exists with correct content
        let results = db_b.get(&[&id]).unwrap();
        assert_eq!(results.len(), 1);
        let m = &results[0].memory;
        assert_eq!(m.content, "closures are great");
        assert_eq!(m.memory_type.as_deref(), Some("fact"));
        assert_eq!(m.projects, vec!["test"]);
    }

    #[test]
    fn import_keeps_newer_concurrent_edit_and_counts_the_row_as_skipped() {
        let row = |content: &str, updated_at: &str| {
            serde_json::to_vec(&SyncRecord::Memory(MemoryRecord {
                id: "m1".into(),
                content: content.into(),
                memory_type: None,
                projects: vec![],
                tags: vec![],
                created_at: "2026-01-01T00:00:00.000Z".into(),
                updated_at: updated_at.into(),
                archived_at: None,
            }))
            .unwrap()
        };
        let emb = mock_embedder();
        let import_row = |db: &Database, row: Vec<u8>| {
            import(db, |texts| emb.embed_documents(texts), &mut row.as_slice()).unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let mut db = Database::open(&dir.path().join("db.sqlite"), &DbConfig::default()).unwrap();
        import_row(&db, row("original", "2026-01-01T00:00:00.000Z"));
        hold_write_lock_elsewhere(
            &mut db,
            "UPDATE memories SET content = 'edited here', \
             updated_at = '2026-03-01T00:00:00.000Z' WHERE id = 'm1'",
        );

        let stats = import_row(&db, row("edited on a peer", "2026-02-01T00:00:00.000Z"));

        let memory = &db.get(&["m1"]).unwrap()[0].memory;
        assert_eq!(memory.content, "edited here");
        assert_eq!(memory.updated_at, "2026-03-01T00:00:00.000Z");
        assert_eq!((stats.memories_updated, stats.memories_skipped), (0, 1));
    }

    #[test]
    fn model_changed_import_fails_without_embedding_or_writing() {
        let emb = mock_embedder();
        let db_peer = test_db();
        store_endpoints(&db_peer, &emb);
        let file = export_file(&db_peer);
        for model in [("same-dimensions", 768), ("other-dimensions", 384)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("db.sqlite");
            let db = Database::open(&path, &DbConfig::default()).unwrap();
            switch_model_elsewhere(&path, model);

            let result = import(
                &db,
                |_| panic!("the import embedded memories"),
                &mut file.as_slice(),
            );

            let error = result.unwrap_err().to_string();
            assert!(error.contains("restart Erinra"), "{error}");
            assert!(db.export_memories(None).unwrap().is_empty());
        }
    }

    #[test]
    fn model_changed_import_still_takes_links_and_archives() {
        let emb = mock_embedder();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let db = Database::open(&path, &DbConfig::default()).unwrap();
        let db_peer = test_db();
        let [source, target] = store_endpoints(&db_peer, &emb);
        sync_into(&db_peer, &db, &emb);
        db_peer.link(&source, &target, "related_to").unwrap();
        db_peer.archive(&target).unwrap();
        switch_model_elsewhere(&path, ("same-dimensions", 768));

        let stats = import_file(&db, &emb, &export_file(&db_peer));

        assert_eq!((stats.links_inserted, stats.tombstones_applied), (1, 1));
    }

    #[test]
    fn import_closure_error_propagates_as_import_failure() {
        let db_a = test_db();
        let emb = mock_embedder();
        let embedding = test_embedding(&emb, "will fail on import");

        db_a.store(&StoreParams {
            content: "will fail on import",
            memory_type: None,
            projects: &[],
            tags: &[],
            links: &[],
            embedding: &embedding,
        })
        .unwrap();

        // Export from DB A
        let mut buf = Vec::new();
        let opts = ExportOptions::default();
        export(&db_a, &mut buf, &opts).unwrap();

        // Import with a closure that always fails
        let db_b = test_db();
        let result = import(
            &db_b,
            |_texts| Err(anyhow::anyhow!("embedding service unavailable")),
            &mut buf.as_slice(),
        );

        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("embedding service unavailable"),
            "error message should contain the closure's error, got: {err_msg}"
        );
    }

    #[test]
    fn import_closure_receives_exact_memory_content() {
        use std::sync::{Arc, Mutex};

        let db_a = test_db();
        let emb = mock_embedder();
        let embedding = test_embedding(&emb, "exact content check");

        db_a.store(&StoreParams {
            content: "exact content check",
            memory_type: None,
            projects: &[],
            tags: &[],
            links: &[],
            embedding: &embedding,
        })
        .unwrap();

        let mut buf = Vec::new();
        let opts = ExportOptions::default();
        export(&db_a, &mut buf, &opts).unwrap();

        // Capture what the batch closure receives
        let captured: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = captured.clone();

        let db_b = test_db();
        import(
            &db_b,
            |texts| {
                captured_clone
                    .lock()
                    .unwrap()
                    .push(texts.iter().map(|t| t.to_string()).collect());
                emb.embed_documents(texts)
            },
            &mut buf.as_slice(),
        )
        .unwrap();

        let batches = captured.lock().unwrap();
        assert_eq!(batches.len(), 1, "should be called once with one batch");
        assert_eq!(batches[0].len(), 1);
        assert_eq!(
            batches[0][0], "exact content check",
            "batch closure should receive the raw content string"
        );
    }

    #[test]
    fn batch_import_embeds_only_pending_memories() {
        use std::sync::{Arc, Mutex};

        let db_a = test_db();
        let emb = mock_embedder();

        // Store two memories in DB A.
        let _id1 = db_a
            .store(&StoreParams {
                content: "memory one",
                memory_type: Some("fact"),
                projects: &["proj"],
                tags: &["a"],
                links: &[],
                embedding: &test_embedding(&emb, "memory one"),
            })
            .unwrap();
        let _id2 = db_a
            .store(&StoreParams {
                content: "memory two",
                memory_type: Some("note"),
                projects: &["proj"],
                tags: &["b"],
                links: &[],
                embedding: &test_embedding(&emb, "memory two"),
            })
            .unwrap();

        // Export from DB A.
        let mut buf = Vec::new();
        let opts = ExportOptions::default();
        export(&db_a, &mut buf, &opts).unwrap();

        // In DB B, pre-populate memory one with a NEWER timestamp (will be skipped on import).
        let db_b = test_db();
        let emb_pre = test_embedding(&emb, "memory one");
        db_b.import_memory(&ImportMemoryParams {
            id: &_id1,
            content: "memory one",
            memory_type: Some("fact"),
            projects: &["proj"],
            tags: &["a"],
            created_at: "2099-01-01T00:00:00.000000Z",
            updated_at: "2099-01-01T00:00:00.000000Z",
            archived_at: None,
            embedding: &emb_pre,
        })
        .unwrap();

        // Import with a capturing closure.
        let captured: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = captured.clone();

        let stats = import(
            &db_b,
            |texts| {
                captured_clone
                    .lock()
                    .unwrap()
                    .push(texts.iter().map(|t| t.to_string()).collect());
                emb.embed_documents(texts)
            },
            &mut buf.as_slice(),
        )
        .unwrap();

        // Verify stats: one skipped (memory one), one inserted (memory two).
        assert_eq!(stats.memories_skipped, 1);
        assert_eq!(stats.memories_inserted, 1);

        // Verify batch closure was called once with only memory two's content.
        let batches = captured.lock().unwrap();
        assert_eq!(
            batches.len(),
            1,
            "embed_batch should be called exactly once"
        );
        assert_eq!(
            batches[0].len(),
            1,
            "batch should contain only the non-skipped memory"
        );
        assert_eq!(batches[0][0], "memory two");
    }

    #[test]
    fn sync_record_link_uses_db_link_type() {
        use crate::db::types::Link;

        // Construct a SyncRecord::Link using the db::types::Link directly.
        let link = Link {
            id: "link-001".into(),
            source_id: "mem-aaa".into(),
            target_id: "mem-bbb".into(),
            relation: "related_to".into(),
            created_at: "2025-01-15T10:00:00Z".into(),
            content: None,
        };
        let record = SyncRecord::Link(link);

        // Serialize and verify wire format.
        let json_str = serde_json::to_string(&record).unwrap();
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(json["record_type"], "link");
        assert_eq!(json["id"], "link-001");
        assert_eq!(json["source_id"], "mem-aaa");
        assert_eq!(json["target_id"], "mem-bbb");
        assert_eq!(json["relation"], "related_to");
        assert_eq!(json["created_at"], "2025-01-15T10:00:00Z");

        // Verify round-trip deserialization.
        let deserialized: SyncRecord = serde_json::from_str(&json_str).unwrap();
        assert!(matches!(deserialized, SyncRecord::Link(_)));
        if let SyncRecord::Link(l) = deserialized {
            assert_eq!(l.id, "link-001");
            assert_eq!(l.source_id, "mem-aaa");
        }
    }

    #[test]
    fn sync_record_tombstone_uses_db_tombstone_type() {
        use crate::db::types::{EntityType, Tombstone, TombstoneAction};

        // Construct a SyncRecord::Tombstone using the db::types::Tombstone directly.
        let tombstone = Tombstone {
            entity_type: EntityType::Memory,
            entity_id: "mem-123".into(),
            action: TombstoneAction::Archived,
            timestamp: "2025-06-01T12:00:00Z".into(),
        };
        let record = SyncRecord::Tombstone(tombstone);

        // Serialize and verify wire format matches the expected JSONL shape.
        let json_str = serde_json::to_string(&record).unwrap();
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(json["record_type"], "tombstone");
        assert_eq!(json["entity_type"], "memory");
        assert_eq!(json["entity_id"], "mem-123");
        assert_eq!(json["action"], "archived");
        assert_eq!(json["timestamp"], "2025-06-01T12:00:00Z");

        // Verify round-trip deserialization.
        let deserialized: SyncRecord = serde_json::from_str(&json_str).unwrap();
        assert!(matches!(deserialized, SyncRecord::Tombstone(_)));
        if let SyncRecord::Tombstone(t) = deserialized {
            assert_eq!(t.entity_type, EntityType::Memory);
            assert_eq!(t.entity_id, "mem-123");
        }
    }

    #[test]
    fn export_import_round_trip_single_memory() {
        let db_a = test_db();
        let emb = mock_embedder();
        let embedding = test_embedding(&emb, "Rust error handling uses Result<T, E>");

        let id = db_a
            .store(&StoreParams {
                content: "Rust error handling uses Result<T, E>",
                memory_type: Some("pattern"),
                projects: &["erinra"],
                tags: &["rust", "errors"],
                links: &[],
                embedding: &embedding,
            })
            .unwrap();

        // Export from DB A
        let mut buf = Vec::new();
        let opts = ExportOptions::default();
        let count = export(&db_a, &mut buf, &opts).unwrap();
        assert!(count >= 1, "should export at least 1 record");

        // Import into fresh DB B
        let db_b = test_db();
        let stats = import(
            &db_b,
            |texts| emb.embed_documents(texts),
            &mut buf.as_slice(),
        )
        .unwrap();
        assert_eq!(stats.memories_inserted, 1);

        // Verify the memory exists in DB B with matching fields
        let results = db_b.get(&[&id]).unwrap();
        assert_eq!(results.len(), 1);
        let m = &results[0].memory;
        assert_eq!(m.content, "Rust error handling uses Result<T, E>");
        assert_eq!(m.memory_type.as_deref(), Some("pattern"));
        assert_eq!(m.projects, vec!["erinra"]);
        assert_eq!(m.tags, vec!["errors", "rust"]); // tags are sorted by DB
        assert!(m.archived_at.is_none());
    }

    #[test]
    fn export_all_record_types_stable_order() {
        let db = test_db();
        let emb = mock_embedder();

        // Store two memories.
        let id1 = db
            .store(&StoreParams {
                content: "first memory",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "first memory"),
            })
            .unwrap();

        let id2 = db
            .store(&StoreParams {
                content: "second memory",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[(&id1, "related_to")],
                embedding: &test_embedding(&emb, "second memory"),
            })
            .unwrap();

        // Archive first memory (creates a tombstone).
        db.archive(&id1).unwrap();

        // Export.
        let mut buf = Vec::new();
        let opts = ExportOptions::default();
        export(&db, &mut buf, &opts).unwrap();

        // Parse all records.
        let output = String::from_utf8(buf).unwrap();
        let records: Vec<SyncRecord> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        // Should have: 2 memories, 1 link, 1 tombstone = 4 records.
        assert_eq!(records.len(), 4);

        // Memories come first, then links, then tombstones.
        assert!(matches!(&records[0], SyncRecord::Memory(_)));
        assert!(matches!(&records[1], SyncRecord::Memory(_)));
        assert!(matches!(&records[2], SyncRecord::Link(_)));
        assert!(matches!(&records[3], SyncRecord::Tombstone(_)));

        // Memories are sorted by created_at ASC, id ASC. When timestamps
        // tie (common in fast tests), order depends on UUID sort.
        let mem0 = match &records[0] {
            SyncRecord::Memory(m) => m,
            _ => panic!("expected memory record"),
        };
        let mem1 = match &records[1] {
            SyncRecord::Memory(m) => m,
            _ => panic!("expected memory record"),
        };
        let ids: std::collections::HashSet<&str> =
            [mem0.id.as_str(), mem1.id.as_str()].into_iter().collect();
        assert!(ids.contains(id1.as_str()));
        assert!(ids.contains(id2.as_str()));

        // The archived memory (id1) should have archived_at set.
        let archived = if mem0.id == id1 { mem0 } else { mem1 };
        assert!(
            archived.archived_at.is_some(),
            "archived memory should have archived_at"
        );

        // Link should reference the correct source/target.
        if let SyncRecord::Link(l) = &records[2] {
            assert_eq!(l.source_id, id2);
            assert_eq!(l.target_id, id1);
            assert_eq!(l.relation, "related_to");
        } else {
            panic!("expected link record");
        }

        // Tombstone for the archived memory.
        if let SyncRecord::Tombstone(t) = &records[3] {
            assert_eq!(t.entity_type, crate::db::types::EntityType::Memory);
            assert_eq!(t.entity_id, id1);
            assert_eq!(t.action, crate::db::types::TombstoneAction::Archived);
        } else {
            panic!("expected tombstone record");
        }
    }

    #[test]
    fn incremental_export_filters_by_since() {
        let db = test_db();
        let emb = mock_embedder();

        // Store first memory.
        let _id1 = db
            .store(&StoreParams {
                content: "old memory",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "old memory"),
            })
            .unwrap();

        // Capture a timestamp between the two stores.
        // We can read the first memory's updated_at to use as the boundary.
        let results = db.get(&[&_id1]).unwrap();
        let boundary = results[0].memory.updated_at.clone();

        // Store second memory (will be after boundary).
        // Need a slight delay to ensure different timestamps - use a manual approach.
        // Since SQLite uses strftime with microseconds, consecutive inserts might get
        // the same timestamp. Let's just set the since to a timestamp before any stores
        // and verify, then set to boundary and check only the second appears.
        let _id2 = db
            .store(&StoreParams {
                content: "new memory",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "new memory"),
            })
            .unwrap();

        // Full export: should have 2 memories.
        let mut buf_full = Vec::new();
        let full_opts = ExportOptions::default();
        let full_count = export(&db, &mut buf_full, &full_opts).unwrap();
        assert_eq!(full_count, 2);

        // Incremental export since boundary: should only include memories updated after boundary.
        let mut buf_incr = Vec::new();
        let incr_opts = ExportOptions {
            since: Some(boundary.clone()),
        };
        let incr_count = export(&db, &mut buf_incr, &incr_opts).unwrap();

        let output = String::from_utf8(buf_incr).unwrap();
        let records: Vec<SyncRecord> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        // The incremental export should include the second memory but not the first
        // (assuming they got different timestamps). If same timestamp, both are excluded
        // since we use > not >=.
        // Check that at most 1 memory is in the incremental export.
        let memory_records: Vec<&MemoryRecord> = records
            .iter()
            .filter_map(|r| {
                if let SyncRecord::Memory(m) = r {
                    Some(m)
                } else {
                    None
                }
            })
            .collect();

        // At minimum, verify that the incremental count <= full count.
        assert!(
            incr_count <= full_count,
            "incremental export should return fewer records than full"
        );

        // If the second memory has a different timestamp, it should appear.
        // If timestamps are the same, neither should appear (> not >=).
        for m in &memory_records {
            assert_ne!(
                m.id, _id1,
                "old memory should not appear in incremental export if it has older timestamp"
            );
        }
    }

    #[test]
    fn import_conflict_resolution_newer_wins_older_skipped() {
        let db = test_db();
        let emb = mock_embedder();

        // Store a memory with known content.
        let embedding = test_embedding(&emb, "original content");
        let id = db
            .store(&StoreParams {
                content: "original content",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &embedding,
            })
            .unwrap();

        // Get the local memory's updated_at.
        let local = db.get(&[&id]).unwrap();
        let _local_ts = &local[0].memory.updated_at;

        // Case 1: Import with a NEWER timestamp — should update.
        let newer_ts = "2099-01-01T00:00:00.000000Z";
        let jsonl_newer = format!(
            r#"{{"record_type":"memory","id":"{}","content":"updated remotely","type":null,"projects":[],"tags":[],"created_at":"2020-01-01T00:00:00.000000Z","updated_at":"{}","archived_at":null}}"#,
            id, newer_ts
        );
        let jsonl_newer = jsonl_newer + "\n";

        let stats = import(
            &db,
            |texts| emb.embed_documents(texts),
            &mut jsonl_newer.as_bytes(),
        )
        .unwrap();
        assert_eq!(stats.memories_updated, 1);
        assert_eq!(stats.memories_skipped, 0);

        // Verify content was updated.
        let updated = db.get(&[&id]).unwrap();
        assert_eq!(updated[0].memory.content, "updated remotely");

        // Case 2: Import with an OLDER timestamp — should skip.
        let older_ts = "2000-01-01T00:00:00.000000Z";
        let jsonl_older = format!(
            r#"{{"record_type":"memory","id":"{}","content":"old version","type":null,"projects":[],"tags":[],"created_at":"2020-01-01T00:00:00.000000Z","updated_at":"{}","archived_at":null}}"#,
            id, older_ts
        );
        let jsonl_older = jsonl_older + "\n";

        let stats2 = import(
            &db,
            |texts| emb.embed_documents(texts),
            &mut jsonl_older.as_bytes(),
        )
        .unwrap();
        assert_eq!(stats2.memories_skipped, 1);
        assert_eq!(stats2.memories_updated, 0);

        // Content should still be the newer version.
        let still_updated = db.get(&[&id]).unwrap();
        assert_eq!(still_updated[0].memory.content, "updated remotely");

        // Case 3: Import with SAME timestamp (tie) — local wins, should skip.
        let jsonl_tie = format!(
            r#"{{"record_type":"memory","id":"{}","content":"tie version","type":null,"projects":[],"tags":[],"created_at":"2020-01-01T00:00:00.000000Z","updated_at":"{}","archived_at":null}}"#,
            id,
            newer_ts // same as what's in DB after case 1
        );
        let jsonl_tie = jsonl_tie + "\n";

        let stats3 = import(
            &db,
            |texts| emb.embed_documents(texts),
            &mut jsonl_tie.as_bytes(),
        )
        .unwrap();
        assert_eq!(stats3.memories_skipped, 1);

        // Content should not have changed.
        let unchanged = db.get(&[&id]).unwrap();
        assert_eq!(unchanged[0].memory.content, "updated remotely");
    }

    #[test]
    fn import_tombstone_archives_active_memory() {
        let db = test_db();
        let emb = mock_embedder();

        // Store an active memory.
        let id = db
            .store(&StoreParams {
                content: "will be archived by tombstone",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "will be archived by tombstone"),
            })
            .unwrap();

        // Verify it's active.
        let before = db.get(&[&id]).unwrap();
        assert!(before[0].memory.archived_at.is_none());

        // Import a tombstone for this memory.
        let ts = "2099-01-01T00:00:00.000000Z";
        let jsonl = format!(
            r#"{{"record_type":"tombstone","entity_type":"memory","entity_id":"{}","action":"archived","timestamp":"{}"}}"#,
            id, ts
        );
        let jsonl = jsonl + "\n";

        let stats = import(
            &db,
            |texts| emb.embed_documents(texts),
            &mut jsonl.as_bytes(),
        )
        .unwrap();
        assert_eq!(stats.tombstones_applied, 1);

        // Verify the memory is now archived.
        let after = db.get(&[&id]).unwrap();
        assert!(after[0].memory.archived_at.is_some());

        // Import same tombstone again — should be skipped (already archived).
        let stats2 = import(
            &db,
            |texts| emb.embed_documents(texts),
            &mut jsonl.as_bytes(),
        )
        .unwrap();
        assert_eq!(stats2.tombstones_skipped, 1);
        assert_eq!(stats2.tombstones_applied, 0);
    }

    /// Export `from` in full and import the result into `to`.
    fn sync_into(from: &Database, to: &Database, emb: &MockEmbedder) -> ImportStats {
        import_file(to, emb, &export_file(from))
    }

    fn export_file(db: &Database) -> Vec<u8> {
        let mut file = Vec::new();
        export(db, &mut file, &ExportOptions::default()).unwrap();
        file
    }

    fn import_file(db: &Database, emb: &MockEmbedder, mut file: &[u8]) -> ImportStats {
        import(db, |texts| emb.embed_documents(texts), &mut file).unwrap()
    }

    fn local_tombstone_action(db: &Database, id: &str) -> TombstoneAction {
        db.export_tombstones()
            .unwrap()
            .into_iter()
            .find(|t| t.entity_id == id)
            .unwrap()
            .action
    }

    #[test]
    fn stale_archived_tombstone_does_not_undo_later_unarchive() {
        let emb = mock_embedder();
        let (db_a, db_b) = (test_db(), test_db());
        let id = db_a
            .store(&StoreParams {
                content: "archived, then restored",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "archived, then restored"),
            })
            .unwrap();
        sync_into(&db_a, &db_b, &emb);
        db_a.archive(&id).unwrap();
        sync_into(&db_a, &db_b, &emb);

        // B's file holds the archived tombstone from before A's unarchive.
        let mut buf_b = Vec::new();
        export(&db_b, &mut buf_b, &ExportOptions::default()).unwrap();
        db_a.unarchive(&id).unwrap();

        let stats = import(
            &db_a,
            |texts| emb.embed_documents(texts),
            &mut buf_b.as_slice(),
        )
        .unwrap();

        assert_eq!(stats.tombstones_applied, 0);
        assert_eq!(stats.tombstones_skipped, 1);
        assert!(db_a.get(&[&id]).unwrap()[0].memory.archived_at.is_none());
        assert_eq!(
            local_tombstone_action(&db_a, &id),
            TombstoneAction::Unarchived
        );
    }

    #[test]
    fn stale_unarchived_tombstone_does_not_undo_later_archive() {
        let emb = mock_embedder();
        let (db_a, db_b) = (test_db(), test_db());
        let id = db_a
            .store(&StoreParams {
                content: "restored, then archived again",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "restored, then archived again"),
            })
            .unwrap();
        db_a.archive(&id).unwrap();
        sync_into(&db_a, &db_b, &emb);
        db_a.unarchive(&id).unwrap();
        sync_into(&db_a, &db_b, &emb);

        // B's file holds the unarchived tombstone from before A's second archive.
        let mut buf_b = Vec::new();
        export(&db_b, &mut buf_b, &ExportOptions::default()).unwrap();
        db_a.archive(&id).unwrap();

        let stats = import(
            &db_a,
            |texts| emb.embed_documents(texts),
            &mut buf_b.as_slice(),
        )
        .unwrap();

        assert_eq!(stats.tombstones_applied, 0);
        assert_eq!(stats.tombstones_skipped, 1);
        assert!(db_a.get(&[&id]).unwrap()[0].memory.archived_at.is_some());
        assert_eq!(
            local_tombstone_action(&db_a, &id),
            TombstoneAction::Archived
        );
    }

    #[test]
    fn outdated_row_rule_lets_real_unarchive_in_same_file_apply() {
        let emb = mock_embedder();
        let (db_a, db_c) = (test_db(), test_db());
        let id = db_a
            .store(&StoreParams {
                content: "archived on A, restored on C",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "archived on A, restored on C"),
            })
            .unwrap();
        db_a.archive(&id).unwrap();
        sync_into(&db_a, &db_c, &emb);
        db_c.unarchive(&id).unwrap();
        for sql in [
            "UPDATE memories SET content = 'edited on C', \
             updated_at = '2099-01-01T00:00:00.000Z' WHERE id = ?1",
            "UPDATE tombstones SET timestamp = '2099-01-01T00:00:00.000Z' WHERE entity_id = ?1",
        ] {
            assert_eq!(db_c.conn().execute(sql, [&id]).unwrap(), 1);
        }

        let stats = sync_into(&db_c, &db_a, &emb);

        assert_eq!(stats.memories_updated, 1);
        let memory = &db_a.get(&[&id]).unwrap()[0].memory;
        assert_eq!(memory.content, "edited on C");
        assert!(memory.archived_at.is_none());
        assert_eq!(
            local_tombstone_action(&db_a, &id),
            TombstoneAction::Unarchived
        );
    }

    #[test]
    fn resent_archived_tombstone_archives_memory_left_active() {
        let emb = mock_embedder();
        let (db_a, db_b) = (test_db(), test_db());
        let id = db_a
            .store(&StoreParams {
                content: "archived on A",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "archived on A"),
            })
            .unwrap();
        sync_into(&db_a, &db_b, &emb);
        db_a.archive(&id).unwrap();
        sync_into(&db_a, &db_b, &emb);
        // A's row contradicts its own tombstone, a state that an import does not write.
        db_a.conn()
            .execute(
                "UPDATE memories SET archived_at = NULL, \
                 updated_at = '2099-01-01T00:00:00.000Z' WHERE id = ?1",
                [&id],
            )
            .unwrap();
        assert!(db_a.get(&[&id]).unwrap()[0].memory.archived_at.is_none());

        let stats = sync_into(&db_b, &db_a, &emb);

        assert_eq!(stats.tombstones_applied, 1);
        assert!(db_a.get(&[&id]).unwrap()[0].memory.archived_at.is_some());
    }

    #[test]
    fn resent_deleted_tombstone_removes_link_left_in_place() {
        let emb = mock_embedder();
        let (db_a, db_b) = (test_db(), test_db());
        let [source, target] = store_endpoints(&db_a, &emb);
        let link = db_a.link(&source, &target, "related_to").unwrap();
        sync_into(&db_a, &db_b, &emb);
        db_a.unlink_by_id(&link.id).unwrap();
        sync_into(&db_a, &db_b, &emb);
        // A holds a link that its own tombstone says is deleted, a state that an import does not
        // write.
        db_a.conn()
            .execute(
                "INSERT INTO links (id, source_id, target_id, relation, created_at) \
                 VALUES (?1, ?2, ?3, 'related_to', ?4)",
                [&link.id, &source, &target, &link.created_at],
            )
            .unwrap();
        assert_eq!(link_ids(&db_a), [link.id.as_str()]);

        let stats = sync_into(&db_b, &db_a, &emb);

        assert_eq!(stats.tombstones_applied, 1);
        assert!(link_ids(&db_a).is_empty());
    }

    /// Store two memories, to be linked by the test.
    fn store_endpoints(db: &Database, emb: &MockEmbedder) -> [String; 2] {
        ["link source", "link target"].map(|content| {
            db.store(&StoreParams {
                content,
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(emb, content),
            })
            .unwrap()
        })
    }

    /// Pin a link's `created_at`, so that a test decides which of two links is newer.
    fn set_link_created_at(db: &Database, id: &str, created_at: &str) {
        let updated = db
            .conn()
            .execute(
                "UPDATE links SET created_at = ?1 WHERE id = ?2",
                [created_at, id],
            )
            .unwrap();
        assert_eq!(updated, 1);
    }

    fn link_ids(db: &Database) -> Vec<String> {
        let links = db.export_links().unwrap();
        links.into_iter().map(|l| l.id).collect()
    }

    #[test]
    fn outdated_link_does_not_restore_link_deleted_locally() {
        let emb = mock_embedder();
        let (db_a, db_c) = (test_db(), test_db());
        let [source, target] = store_endpoints(&db_a, &emb);
        let link = db_a.link(&source, &target, "related_to").unwrap();
        sync_into(&db_a, &db_c, &emb);
        db_a.unlink_by_id(&link.id).unwrap();

        let stats = sync_into(&db_c, &db_a, &emb);

        assert_eq!(stats.links_inserted, 0);
        assert_eq!(stats.links_skipped, 1);
        assert!(link_ids(&db_a).is_empty());
    }

    #[test]
    fn same_link_deleted_and_recreated_reaches_machine_with_old_link() {
        let emb = mock_embedder();
        let (db_a, db_c) = (test_db(), test_db());
        let [source, target] = store_endpoints(&db_a, &emb);
        let old = db_a.link(&source, &target, "related_to").unwrap();
        set_link_created_at(&db_a, &old.id, "2026-01-01T00:00:00.000Z");
        sync_into(&db_a, &db_c, &emb);

        db_a.unlink_by_id(&old.id).unwrap();
        let recreated = db_a.link(&source, &target, "related_to").unwrap();
        let stats = sync_into(&db_a, &db_c, &emb);

        assert_eq!(stats.links_inserted, 1);
        assert_eq!(link_ids(&db_c), [recreated.id]);
    }

    /// Link two memories on C, delete and recreate the link on A, and sync both ways. Each link is
    /// given as its pinned ID and `created_at`. Returns the IDs of the links on A and on C.
    fn recreate_link_and_sync(deleted: [&str; 2], recreated: [&str; 2]) -> [Vec<String>; 2] {
        let emb = mock_embedder();
        let (db_a, db_c) = (test_db(), test_db());
        let [source, target] = store_endpoints(&db_c, &emb);
        let link_as = |db: &Database, [id, created_at]: [&str; 2]| {
            let link = db.link(&source, &target, "related_to").unwrap();
            set_link_created_at(db, &link.id, created_at);
            db.conn()
                .execute("UPDATE links SET id = ?1 WHERE id = ?2", [id, &link.id])
                .unwrap();
        };
        link_as(&db_c, deleted);
        sync_into(&db_c, &db_a, &emb);

        db_a.unlink_by_id(deleted[0]).unwrap();
        link_as(&db_a, recreated);
        sync_into(&db_a, &db_c, &emb);
        sync_into(&db_c, &db_a, &emb);

        [link_ids(&db_a), link_ids(&db_c)]
    }

    #[test]
    fn recreated_link_with_earlier_created_at_than_deleted_one_survives_on_both_machines() {
        let links = recreate_link_and_sync(
            ["deleted", "2026-01-02T00:00:00.000Z"],
            ["recreated", "2026-01-01T00:00:00.000Z"],
        );

        assert_eq!(links, [["recreated"], ["recreated"]]);
    }

    #[test]
    fn recreated_link_with_same_created_at_as_deleted_one_survives_whichever_id_is_lower() {
        let created_at = "2026-01-01T00:00:00.000Z";
        for (deleted, recreated) in [("id-2", "id-1"), ("id-1", "id-2")] {
            let links = recreate_link_and_sync([deleted, created_at], [recreated, created_at]);

            assert_eq!(links, [[recreated], [recreated]], "deleted {deleted}");
        }
    }

    #[test]
    fn export_replaced_link_with_since_after_the_winning_link_leaves_peer_with_it() {
        let emb = mock_embedder();
        let (db_a, db_peer) = (test_db(), test_db());
        let [source, target] = store_endpoints(&db_a, &emb);
        sync_into(&db_a, &db_peer, &emb);
        let losing = db_peer.link(&source, &target, "related_to").unwrap();
        let winning = db_a.link(&source, &target, "related_to").unwrap();
        set_link_created_at(&db_peer, &losing.id, "2026-01-01T00:00:00.000Z");
        set_link_created_at(&db_a, &winning.id, "2026-01-02T00:00:00.000Z");
        sync_into(&db_peer, &db_a, &emb);

        let mut file = Vec::new();
        let opts = ExportOptions {
            since: Some("2099-01-01T00:00:00.000Z".into()),
        };
        export(&db_a, &mut file, &opts).unwrap();
        let stats = import_file(&db_peer, &emb, &file);

        assert_eq!(link_ids(&db_peer), [winning.id]);
        assert_eq!(stats.memories_skipped, 0, "the file holds no memories");
    }

    /// Collects an export in memory, and runs `on_first_link` once, when the first link record is
    /// written.
    struct InterruptedExport<F: FnOnce()> {
        file: Vec<u8>,
        on_first_link: Option<F>,
    }

    impl<F: FnOnce()> Write for InterruptedExport<F> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.file.extend_from_slice(bytes);
            if String::from_utf8_lossy(&self.file).contains(r#""record_type":"link""#)
                && let Some(interrupt) = self.on_first_link.take()
            {
                interrupt();
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn export_replaced_link_by_another_connection_midway_leaves_peer_with_one_link() {
        let emb = mock_embedder();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let db = Database::open(&path, &DbConfig::default()).unwrap();
        let other_connection = Database::open(&path, &DbConfig::default()).unwrap();
        let (db_peer, db_c) = (test_db(), test_db());
        let [source, target] = store_endpoints(&db, &emb);
        sync_into(&db, &db_c, &emb);
        let losing = db.link(&source, &target, "related_to").unwrap();
        let winning = db_c.link(&source, &target, "related_to").unwrap();
        set_link_created_at(&db, &losing.id, "2026-01-01T00:00:00.000Z");
        set_link_created_at(&db_c, &winning.id, "2026-01-02T00:00:00.000Z");
        sync_into(&db, &db_peer, &emb);

        let mut writer = InterruptedExport {
            file: Vec::new(),
            on_first_link: Some(|| {
                sync_into(&db_c, &other_connection, &emb);
            }),
        };
        export(&db, &mut writer, &ExportOptions::default()).unwrap();
        import_file(&db_peer, &emb, &writer.file);

        assert_eq!(link_ids(&db), [winning.id], "replaced during the export");
        assert_eq!(link_ids(&db_peer).len(), 1);
    }

    #[test]
    fn export_ignores_write_lock_elsewhere_and_leaves_no_transaction_open() {
        let emb = mock_embedder();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let db = Database::open(&path, &DbConfig::default()).unwrap();
        store_endpoints(&db, &emb);
        let holder = rusqlite::Connection::open(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        db.conn().busy_timeout(std::time::Duration::ZERO).unwrap();

        let count = export(&db, &mut Vec::new(), &ExportOptions::default()).unwrap();
        assert_eq!(count, 2);
        assert!(db.conn().is_autocommit(), "after a successful export");

        let mut too_small: &mut [u8] = &mut [0; 10];
        assert!(export(&db, &mut too_small, &ExportOptions::default()).is_err());
        assert!(db.conn().is_autocommit(), "after a failed write");
    }

    /// The import fails when it inserts the recreated link, so the second connection sees what the
    /// import had committed by then.
    #[test]
    fn recreated_link_import_never_commits_deletion_without_replacement() {
        let emb = mock_embedder();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let db = Database::open(&path, &DbConfig::default()).unwrap();
        let other_connection = Database::open(&path, &DbConfig::default()).unwrap();
        let (db_a, db_peer) = (test_db(), test_db());
        let [source, target] = store_endpoints(&db_a, &emb);
        let old = db_a.link(&source, &target, "related_to").unwrap();
        sync_into(&db_a, &db, &emb);
        sync_into(&db_a, &db_peer, &emb);
        db_a.unlink_by_id(&old.id).unwrap();
        let recreated = db_a.link(&source, &target, "related_to").unwrap();
        let file = export_file(&db_a);
        db.conn()
            .execute_batch(
                "CREATE TEMP TRIGGER reject_links BEFORE INSERT ON main.links \
                 BEGIN SELECT RAISE(ABORT, 'links rejected'); END",
            )
            .unwrap();

        let result = import(
            &db,
            |texts| emb.embed_documents(texts),
            &mut file.as_slice(),
        );
        assert!(result.unwrap_err().to_string().contains("links rejected"));
        sync_into(&other_connection, &db_peer, &emb);

        assert!(db.conn().is_autocommit(), "a transaction is still open");
        assert_eq!(link_ids(&other_connection), [old.id.as_str()]);
        assert_eq!(link_ids(&db_peer), [old.id.as_str()]);

        db.conn()
            .execute_batch("DROP TRIGGER reject_links")
            .unwrap();
        import_file(&db, &emb, &file);
        assert_eq!(link_ids(&db), [recreated.id], "after a retry");
    }

    #[test]
    fn import_counts_link_tombstones_for_unknown_links_as_skipped() {
        let emb = mock_embedder();
        let (db_a, db_c) = (test_db(), test_db());
        let [source, target] = store_endpoints(&db_a, &emb);
        let synced = db_a.link(&source, &target, "related_to").unwrap();
        sync_into(&db_a, &db_c, &emb);
        let never_synced = ["supports", "caused_by"]
            .map(|relation| db_a.link(&source, &target, relation).unwrap());
        for link in never_synced.iter().chain([&synced]) {
            db_a.unlink_by_id(&link.id).unwrap();
        }

        let stats = sync_into(&db_a, &db_c, &emb);

        assert_eq!((stats.tombstones_applied, stats.tombstones_skipped), (1, 2));
    }

    #[test]
    fn link_and_its_tombstone_in_same_file_leave_link_deleted() {
        let emb = mock_embedder();
        let (db_a, db_with_link) = (test_db(), test_db());
        let [source, target] = store_endpoints(&db_a, &emb);
        let link = db_a.link(&source, &target, "related_to").unwrap();
        sync_into(&db_a, &db_with_link, &emb);
        let mut file = export_file(&db_a);
        db_a.unlink_by_id(&link.id).unwrap();
        file.extend(export_file(&db_a));

        for (case, db) in [("has the link", db_with_link), ("is empty", test_db())] {
            import_file(&db, &emb, &file);

            assert!(link_ids(&db).is_empty(), "database that {case}");
            assert_eq!(
                local_tombstone_action(&db, &link.id),
                TombstoneAction::Deleted,
                "database that {case}"
            );
        }
    }

    #[test]
    fn same_link_created_on_both_machines_ends_up_under_one_id() {
        let emb = mock_embedder();
        let (db_a, db_c) = (test_db(), test_db());
        let [source, target] = store_endpoints(&db_a, &emb);
        sync_into(&db_a, &db_c, &emb);
        let older = db_a.link(&source, &target, "related_to").unwrap();
        let newer = db_c.link(&source, &target, "related_to").unwrap();
        set_link_created_at(&db_a, &older.id, "2026-01-01T00:00:00.000Z");
        set_link_created_at(&db_c, &newer.id, "2026-01-02T00:00:00.000Z");

        let stats = sync_into(&db_a, &db_c, &emb);
        assert_eq!(stats.links_inserted, 0);
        assert_eq!(stats.links_skipped, 1);
        sync_into(&db_c, &db_a, &emb);

        assert_eq!(link_ids(&db_a), [newer.id.clone()]);
        assert_eq!(link_ids(&db_c), [newer.id]);
    }

    #[test]
    fn same_link_from_two_machines_resolves_alike_in_either_import_order() {
        let emb = mock_embedder();
        let (db_a, db_b) = (test_db(), test_db());
        let [source, target] = store_endpoints(&db_a, &emb);
        sync_into(&db_a, &db_b, &emb);
        let older = db_a.link(&source, &target, "related_to").unwrap();
        let newer = db_b.link(&source, &target, "related_to").unwrap();
        set_link_created_at(&db_a, &older.id, "2026-01-01T00:00:00.000Z");
        set_link_created_at(&db_b, &newer.id, "2026-01-02T00:00:00.000Z");

        for order in [[&db_a, &db_b], [&db_b, &db_a]] {
            let db_c = test_db();
            for peer in order {
                sync_into(peer, &db_c, &emb);
            }
            assert_eq!(link_ids(&db_c), [newer.id.as_str()]);
            assert_eq!(
                local_tombstone_action(&db_c, &older.id),
                TombstoneAction::Deleted
            );
        }
    }

    // Each of these lies more than 90 days in the past.
    const T_OLD_CREATED: &str = "2020-01-01T00:00:00.000Z";
    const T_OLD_ARCHIVE: &str = "2020-01-02T00:00:00.000Z";
    const T_OLD_UNARCHIVE: &str = "2020-01-03T00:00:00.000Z";
    const T_OLD_UNLINK: &str = "2020-01-04T00:00:00.000Z";

    /// Store one memory whose timestamps are `T_OLD_CREATED`, and return its ID.
    fn store_old_memory(db: &Database, emb: &MockEmbedder) -> String {
        let id = db
            .store(&StoreParams {
                content: "an old memory",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(emb, "an old memory"),
            })
            .unwrap();
        pin_time(
            db,
            "UPDATE memories SET created_at = ?1, updated_at = ?1",
            T_OLD_CREATED,
        );
        id
    }

    /// Run an update that sets one row's timestamps to `ts`.
    fn pin_time(db: &Database, sql: &str, ts: &str) {
        assert_eq!(db.conn().execute(sql, [ts]).unwrap(), 1);
    }

    fn archive_at(db: &Database, id: &str, ts: &str) {
        db.archive(id).unwrap();
        pin_time(db, "UPDATE memories SET archived_at = ?1", ts);
        pin_time(db, "UPDATE tombstones SET timestamp = ?1", ts);
    }

    fn unarchive_at(db: &Database, id: &str, ts: &str) {
        db.unarchive(id).unwrap();
        pin_time(db, "UPDATE memories SET updated_at = ?1", ts);
        pin_time(db, "UPDATE tombstones SET timestamp = ?1", ts);
    }

    #[test]
    fn old_tombstone_in_retired_machines_file_does_not_undo_later_unarchive() {
        let emb = mock_embedder();
        let (db_a, db_retired) = (test_db(), test_db());
        let id = store_old_memory(&db_a, &emb);
        sync_into(&db_a, &db_retired, &emb);
        archive_at(&db_retired, &id, T_OLD_ARCHIVE);
        let retired_file = export_file(&db_retired);
        import_file(&db_a, &emb, &retired_file);
        unarchive_at(&db_a, &id, T_OLD_UNARCHIVE);
        let file_a = export_file(&db_a);

        for (order, files) in [
            ("retired first", [&retired_file, &file_a]),
            ("retired last", [&file_a, &retired_file]),
        ] {
            let db_c = test_db();
            for file in files {
                import_file(&db_c, &emb, file);
            }
            let memory = &db_c.get(&[&id]).unwrap()[0].memory;
            assert!(memory.archived_at.is_none(), "{order}");
            assert_eq!(
                local_tombstone_action(&db_c, &id),
                TombstoneAction::Unarchived,
                "{order}"
            );
        }
    }

    #[test]
    fn old_tombstone_keeps_retired_machines_file_from_restoring_deleted_link() {
        let emb = mock_embedder();
        let (db_a, db_retired) = (test_db(), test_db());
        let [source, target] = store_endpoints(&db_a, &emb);
        let link = db_a.link(&source, &target, "related_to").unwrap();
        set_link_created_at(&db_a, &link.id, T_OLD_CREATED);
        sync_into(&db_a, &db_retired, &emb);
        let retired_file = export_file(&db_retired);
        db_a.unlink_by_id(&link.id).unwrap();
        pin_time(&db_a, "UPDATE tombstones SET timestamp = ?1", T_OLD_UNLINK);
        let file_a = export_file(&db_a);

        import_file(&db_a, &emb, &retired_file);
        assert!(link_ids(&db_a).is_empty(), "machine that deleted the link");

        for (order, files) in [
            ("retired first", [&retired_file, &file_a]),
            ("retired last", [&file_a, &retired_file]),
        ] {
            let db_c = test_db();
            for file in files {
                import_file(&db_c, &emb, file);
            }
            assert!(link_ids(&db_c).is_empty(), "{order}");
        }
    }

    #[test]
    fn old_tombstone_brings_archive_to_machine_that_was_offline() {
        let emb = mock_embedder();
        let (db_a, db_offline) = (test_db(), test_db());
        let id = store_old_memory(&db_a, &emb);
        sync_into(&db_a, &db_offline, &emb);
        archive_at(&db_a, &id, T_OLD_ARCHIVE);

        let stats = sync_into(&db_a, &db_offline, &emb);

        // The import skips the row, because an archive does not change its `updated_at`.
        assert_eq!(stats.memories_skipped, 1);
        assert_eq!(stats.tombstones_applied, 1);
        let memory = &db_offline.get(&[&id]).unwrap()[0].memory;
        assert_eq!(memory.updated_at, T_OLD_CREATED);
        assert_eq!(memory.archived_at.as_deref(), Some(T_OLD_ARCHIVE));
    }

    #[test]
    fn machines_converge_on_newest_edit_when_tombstone_repair_unarchives() {
        // The pinned times lie in the future, after the `updated_at` that `store` sets.
        const T_ARCHIVE: &str = "2099-01-01T00:00:00.000Z";
        const T_UNARCHIVE: &str = "2099-01-02T00:00:00.000Z";
        const T_EDIT: &str = "2099-01-03T00:00:00.000Z";
        let emb = mock_embedder();
        let (db_a, db_b, db_c) = (test_db(), test_db(), test_db());
        let id = db_a
            .store(&StoreParams {
                content: "original",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[],
                embedding: &test_embedding(&emb, "original"),
            })
            .unwrap();
        sync_into(&db_a, &db_b, &emb);
        sync_into(&db_a, &db_c, &emb);
        let exec = |db: &Database, sql: &str, ts: &str| {
            assert_eq!(db.conn().execute(sql, [ts, id.as_str()]).unwrap(), 1);
        };
        let pin_tombstone = "UPDATE tombstones SET timestamp = ?1 WHERE entity_id = ?2";

        db_a.archive(&id).unwrap();
        exec(
            &db_a,
            "UPDATE memories SET archived_at = ?1 WHERE id = ?2",
            T_ARCHIVE,
        );
        exec(&db_a, pin_tombstone, T_ARCHIVE);
        let mut outdated_a = Vec::new();
        export(&db_a, &mut outdated_a, &ExportOptions::default()).unwrap();

        db_a.unarchive(&id).unwrap();
        exec(
            &db_a,
            "UPDATE memories SET updated_at = ?1 WHERE id = ?2",
            T_UNARCHIVE,
        );
        exec(&db_a, pin_tombstone, T_UNARCHIVE);
        sync_into(&db_a, &db_b, &emb);

        exec(
            &db_c,
            "UPDATE memories SET content = 'edited on C', updated_at = ?1 WHERE id = ?2",
            T_EDIT,
        );
        import(
            &db_c,
            |texts| emb.embed_documents(texts),
            &mut outdated_a.as_slice(),
        )
        .unwrap();
        sync_into(&db_c, &db_a, &emb);

        let machines = [("A", &db_a), ("B", &db_b), ("C", &db_c)];
        for _ in 0..3 {
            for (from_name, from) in machines {
                for (to_name, to) in machines {
                    if from_name != to_name {
                        sync_into(from, to, &emb);
                    }
                }
            }
        }

        for (name, db) in machines {
            let memory = &db.get(&[&id]).unwrap()[0].memory;
            assert_eq!(memory.content, "edited on C", "machine {name}");
            assert_eq!(memory.updated_at, T_EDIT, "machine {name}");
            assert!(memory.archived_at.is_none(), "machine {name}");
        }
    }

    #[test]
    fn gzip_round_trip() {
        use flate2::Compression;
        use flate2::read::GzDecoder;
        use flate2::write::GzEncoder;

        let db_a = test_db();
        let emb = mock_embedder();

        let id = db_a
            .store(&StoreParams {
                content: "gzip test memory",
                memory_type: Some("note"),
                projects: &["test-proj"],
                tags: &["gzip"],
                links: &[],
                embedding: &test_embedding(&emb, "gzip test memory"),
            })
            .unwrap();

        // Export with gzip compression.
        let mut compressed = Vec::new();
        {
            let mut gz_writer = GzEncoder::new(&mut compressed, Compression::default());
            let opts = ExportOptions::default();
            let count = export(&db_a, &mut gz_writer, &opts).unwrap();
            assert_eq!(count, 1);
            gz_writer.finish().unwrap();
        }

        // Compressed data should not be valid UTF-8 (it's binary).
        assert!(String::from_utf8(compressed.clone()).is_err());

        // Import with gzip decompression.
        let db_b = test_db();
        let mut gz_reader = GzDecoder::new(compressed.as_slice());
        let stats = import(&db_b, |texts| emb.embed_documents(texts), &mut gz_reader).unwrap();
        assert_eq!(stats.memories_inserted, 1);

        // Verify data integrity.
        let results = db_b.get(&[&id]).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].memory.content, "gzip test memory");
        assert_eq!(results[0].memory.memory_type.as_deref(), Some("note"));
        assert_eq!(results[0].memory.projects, vec!["test-proj"]);
    }

    #[test]
    fn full_round_trip_all_record_types_with_consolidated_types() {
        let db_a = test_db();
        let emb = mock_embedder();

        // Create two memories with a link between them.
        let id1 = db_a
            .store(&StoreParams {
                content: "first memory for consolidation test",
                memory_type: Some("note"),
                projects: &["proj-x"],
                tags: &["tag-a", "tag-b"],
                links: &[],
                embedding: &test_embedding(&emb, "first memory for consolidation test"),
            })
            .unwrap();
        let id2 = db_a
            .store(&StoreParams {
                content: "second memory for consolidation test",
                memory_type: None,
                projects: &[],
                tags: &[],
                links: &[(&id1, "related_to")],
                embedding: &test_embedding(&emb, "second memory for consolidation test"),
            })
            .unwrap();

        // Archive first memory to create a tombstone.
        db_a.archive(&id1).unwrap();

        // Export all records from DB A.
        let mut buf = Vec::new();
        let opts = ExportOptions::default();
        let count = export(&db_a, &mut buf, &opts).unwrap();
        // 2 memories + 1 link + 1 tombstone = 4 records.
        assert_eq!(count, 4, "should export 4 records");

        // Parse and verify the wire format uses consolidated types.
        let output = String::from_utf8(buf.clone()).unwrap();
        let records: Vec<SyncRecord> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 4);

        // Verify SyncRecord::Link contains Link (not LinkRecord).
        if let SyncRecord::Link(l) = &records[2] {
            assert_eq!(l.source_id, id2);
            assert_eq!(l.target_id, id1);
            assert_eq!(l.relation, "related_to");
        } else {
            panic!("expected link record at index 2");
        }

        // Verify SyncRecord::Tombstone contains Tombstone (not TombstoneRecord).
        if let SyncRecord::Tombstone(t) = &records[3] {
            assert_eq!(t.entity_type, crate::db::types::EntityType::Memory);
            assert_eq!(t.entity_id, id1);
            assert_eq!(t.action, crate::db::types::TombstoneAction::Archived);
        } else {
            panic!("expected tombstone record at index 3");
        }

        // Import into fresh DB B.
        let db_b = test_db();
        let stats = import(
            &db_b,
            |texts| emb.embed_documents(texts),
            &mut buf.as_slice(),
        )
        .unwrap();
        assert_eq!(stats.memories_inserted, 2);
        assert_eq!(stats.links_inserted, 1);
        assert_eq!(stats.tombstones_applied, 0); // memory already imported as archived

        // Verify the archived memory round-tripped correctly.
        let m1 = db_b.get(&[&id1]).unwrap();
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0].memory.content, "first memory for consolidation test");
        assert_eq!(m1[0].memory.memory_type.as_deref(), Some("note"));
        assert!(m1[0].memory.archived_at.is_some(), "should be archived");
        assert_eq!(m1[0].memory.projects, vec!["proj-x"]);
        assert_eq!(m1[0].memory.tags, vec!["tag-a", "tag-b"]);

        // Verify second memory and link.
        let m2 = db_b.get(&[&id2]).unwrap();
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].memory.content, "second memory for consolidation test");
        assert!(m2[0].memory.archived_at.is_none());
        assert_eq!(m2[0].outgoing_links.len(), 1);
        assert_eq!(m2[0].outgoing_links[0].target_id, id1);
    }

    #[test]
    fn import_errors_on_embedding_count_mismatch() {
        let db_a = test_db();
        let emb = mock_embedder();

        // Store 2 memories in DB A.
        db_a.store(&StoreParams {
            content: "memory alpha",
            memory_type: None,
            projects: &[],
            tags: &[],
            links: &[],
            embedding: &test_embedding(&emb, "memory alpha"),
        })
        .unwrap();
        db_a.store(&StoreParams {
            content: "memory beta",
            memory_type: None,
            projects: &[],
            tags: &[],
            links: &[],
            embedding: &test_embedding(&emb, "memory beta"),
        })
        .unwrap();

        // Export from DB A.
        let mut buf = Vec::new();
        let opts = ExportOptions::default();
        export(&db_a, &mut buf, &opts).unwrap();

        // Import into fresh DB B with a closure that returns fewer embeddings than inputs.
        let db_b = test_db();
        let result = import(
            &db_b,
            |_texts| Ok(vec![vec![0.0; 768]]), // Returns 1 embedding for 2 inputs
            &mut buf.as_slice(),
        );

        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("embeddings"),
            "error should mention embeddings, got: {err_msg}"
        );
    }
}
