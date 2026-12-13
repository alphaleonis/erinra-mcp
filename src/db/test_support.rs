//! Test helpers shared by the `db` modules and `sync`.

use std::path::Path;

use crate::embedding::MockEmbedder;

use super::{CREATE_METADATA_TABLE, Database, DbConfig, register_sqlite_vec};

/// Creates a database file at schema version 1, with the embedding model of `config` and no
/// memories.
pub(crate) fn create_outdated_database(path: &Path, config: &DbConfig) {
    register_sqlite_vec();
    let mut conn = rusqlite::Connection::open(path).unwrap();
    conn.pragma_update(None, "journal_mode", "wal").unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute_batch(CREATE_METADATA_TABLE).unwrap();
    Database::migration_v1(&tx, config).unwrap();
    tx.execute(
        "INSERT INTO metadata (key, value) VALUES ('schema_version', '1')",
        [],
    )
    .unwrap();
    tx.commit().unwrap();
}

/// Holds the write lock on a second connection, with `pending_sql` uncommitted.
///
/// The second connection commits when `db` first waits for the lock. A statement that fails
/// without waiting therefore never sees the lock released.
pub(crate) fn hold_write_lock_elsewhere(db: &mut Database, pending_sql: &str) {
    let path = db.conn.path().expect("the database must be a file");
    let holder = rusqlite::Connection::open(path).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    holder.execute_batch(pending_sql).unwrap();
    let mut holder = Some(holder);
    db.conn
        .busy_handler(Some(move |_attempt| {
            holder
                .take()
                .is_some_and(|conn| conn.execute_batch("COMMIT").is_ok())
        }))
        .unwrap();
}

/// Re-embeds the database file with another model, on a connection of its own.
pub(crate) fn switch_model_elsewhere(path: &Path, (model, dimensions): (&str, u32)) {
    let config = DbConfig {
        embedding_model: model.into(),
        embedding_dimensions: dimensions,
        ..DbConfig::default()
    };
    let mut other = Database::open_for_reembed(path, &config).unwrap();
    let embedder = MockEmbedder::new(dimensions);
    crate::reembed::reembed(&mut other, &embedder, model, |_, _| {}).unwrap();
}
