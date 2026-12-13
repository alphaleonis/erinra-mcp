//! SQLite schema, queries, and migrations (rusqlite + FTS5 + sqlite-vec).

pub mod error;
mod helpers;
mod ops_core;
mod ops_search;
mod ops_sync;
mod search;
#[cfg(test)]
pub(crate) mod test_support;
pub mod types;

use std::path::Path;
use std::sync::Once;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior};

use error::{DbError, DbResult};

/// Current schema version. Increment when adding migrations.
const SCHEMA_VERSION: u32 = 3;

const CREATE_METADATA_TABLE: &str = "CREATE TABLE IF NOT EXISTS metadata (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);";

/// The time between two attempts to switch a busy database to WAL mode.
const WAL_RETRY_INTERVAL: Duration = Duration::from_millis(5);

static SQLITE_VEC_INIT: Once = Once::new();

/// Register the sqlite-vec extension as an auto-extension.
/// Safe to call multiple times — only registers once.
fn register_sqlite_vec() {
    SQLITE_VEC_INIT.call_once(|| {
        // SAFETY: sqlite3_vec_init conforms to the sqlite3_auto_extension callback
        // signature (fn(*mut sqlite3, *mut *mut c_char, *const sqlite3_api_routines) -> c_int).
        // sqlite3_auto_extension is process-global: once registered, the extension
        // loads into ALL subsequent connections in this process.
        unsafe {
            #[allow(clippy::missing_transmute_annotations)]
            rusqlite::ffi::sqlite3_auto_extension(Some(std::mem::transmute(
                sqlite_vec::sqlite3_vec_init as *const (),
            )));
        }
    });
}

/// Configuration for database initialization.
pub struct DbConfig {
    /// SQLite busy timeout in milliseconds.
    pub busy_timeout_ms: u32,
    /// Number of dimensions in the embedding vectors.
    pub embedding_dimensions: u32,
    /// Name of the embedding model (e.g. "NomicEmbedTextV15Q").
    pub embedding_model: String,
    /// Maximum content size in bytes (enforced on store/update/merge).
    pub max_content_size: usize,
}

impl Default for DbConfig {
    fn default() -> Self {
        Self {
            busy_timeout_ms: crate::config::DatabaseConfig::default().busy_timeout,
            embedding_dimensions: 768, // model-dependent; overridden at runtime
            embedding_model: crate::config::EmbeddingConfig::default().model,
            max_content_size: crate::config::StoreConfig::default().max_content_size,
        }
    }
}

/// An embedding model, as the database records it.
struct EmbeddingModel {
    name: String,
    dimensions: u32,
}

/// Manages the SQLite database connection and schema.
pub struct Database {
    conn: Connection,
    /// The model whose embeddings this process stores and searches with, or None when the database
    /// was opened without one.
    embedding_model: Option<EmbeddingModel>,
    /// Maximum content size in bytes (enforced on store/update/merge).
    max_content_size: usize,
}

impl Database {
    /// Open (or create) a database at the given path.
    ///
    /// Verifies that the stored embedding config matches the provided config —
    /// callers must have loaded the embedder to supply correct dimensions.
    pub fn open(path: &Path, config: &DbConfig) -> Result<Self> {
        let db = Self::init(Self::connect(path)?, config)?;
        db.verify_embedding_config(config)?;
        Ok(db)
    }

    fn connect(path: &Path) -> Result<Connection> {
        register_sqlite_vec();
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open database at {}", path.display()))?;
        Self::restrict_file_permissions(path)?;
        Ok(conn)
    }

    /// Open an in-memory database (for testing).
    #[cfg(test)]
    pub fn open_in_memory(config: &DbConfig) -> Result<Self> {
        register_sqlite_vec();
        let conn = Connection::open_in_memory()?;
        let db = Self::init(conn, config)?;
        db.verify_embedding_config(config)?;
        Ok(db)
    }

    /// Open an existing database for read-only inspection.
    ///
    /// Skips both embedding config verification and schema migrations.
    /// Used by CLI commands (e.g. `status`) that don't load the embedder
    /// and should not modify the database. Storing or searching embeddings fails.
    pub fn open_unverified(path: &Path, config: &DbConfig) -> Result<Self> {
        let conn = Self::connect(path)?;
        Self::configure_connection(&conn, config)?;
        Ok(Self {
            conn,
            embedding_model: None,
            max_content_size: config.max_content_size,
        })
    }

    /// Open an existing database to replace its embeddings, see [`crate::reembed`].
    ///
    /// Applies schema migrations, but does not compare the recorded embedding model with the one
    /// in `config`, which is the model to switch to.
    pub fn open_for_reembed(path: &Path, config: &DbConfig) -> Result<Self> {
        Self::init(Self::connect(path)?, config)
    }

    /// Set restrictive permissions (owner-only read/write) on the database file.
    #[cfg(unix)]
    fn restrict_file_permissions(path: &Path) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to set permissions on {}", path.display()))
    }

    #[cfg(not(unix))]
    fn restrict_file_permissions(_path: &Path) -> Result<()> {
        Ok(())
    }

    /// Sets WAL mode, the busy timeout and foreign key checks.
    ///
    /// The switch to WAL mode can fail at once while another connection uses the database,
    /// whatever `busy_timeout` says. The loop therefore does the waiting, for up to that time.
    fn configure_connection(conn: &Connection, config: &DbConfig) -> rusqlite::Result<()> {
        let deadline = Instant::now() + Duration::from_millis(config.busy_timeout_ms.into());
        // An attempt that waits itself could end long after the deadline.
        conn.busy_timeout(Duration::ZERO)?;
        while let Err(e) = conn.pragma_update(None, "journal_mode", "wal") {
            let is_busy = e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy);
            if !is_busy || Instant::now() >= deadline {
                return Err(e);
            }
            std::thread::sleep(WAL_RETRY_INTERVAL);
        }
        conn.pragma_update(None, "busy_timeout", config.busy_timeout_ms)?;
        conn.pragma_update(None, "foreign_keys", "ON")
    }

    fn init(conn: Connection, config: &DbConfig) -> Result<Self> {
        Self::configure_connection(&conn, config)?;
        let db = Self {
            conn,
            embedding_model: Some(EmbeddingModel {
                name: config.embedding_model.clone(),
                dimensions: config.embedding_dimensions,
            }),
            max_content_size: config.max_content_size,
        };
        db.migrate(config)?;
        Ok(db)
    }

    /// Returns a reference to the underlying connection.
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Starts a transaction for a write operation. It takes the write lock at once, and waits up to
    /// `busy_timeout` for it.
    ///
    /// A deferred transaction that has already read does not wait: its first write fails while
    /// another connection holds the lock. The `write_lock` tests in `ops_core` cover this.
    pub(crate) fn write_transaction(&self) -> rusqlite::Result<Transaction<'_>> {
        Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
    }

    /// Maximum content size in bytes.
    pub(crate) fn max_content_size(&self) -> usize {
        self.max_content_size
    }

    /// Get a metadata value by key.
    pub fn get_metadata(&self, key: &str) -> Result<Option<String>> {
        let value = self
            .conn
            .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(value)
    }

    /// Set a metadata value.
    pub fn set_metadata(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
            rusqlite::params![key, value],
        )?;
        Ok(())
    }

    /// Recreate the vec0 virtual table with new dimensions.
    /// Drops all existing embeddings — the caller must re-insert them.
    pub(crate) fn recreate_vec_table(&self, new_dims: u32) -> Result<()> {
        self.conn
            .execute("DROP TABLE IF EXISTS memory_embeddings", [])?;
        self.conn.execute(
            &format!(
                "CREATE VIRTUAL TABLE memory_embeddings USING vec0(
                    memory_id TEXT PRIMARY KEY,
                    embedding float[{new_dims}] distance_metric=cosine
                )"
            ),
            [],
        )?;
        Ok(())
    }

    /// Apply schema migrations up to SCHEMA_VERSION, each in its own transaction.
    ///
    /// It takes no write lock when the schema is up to date, so the database then opens while
    /// another connection holds that lock.
    fn migrate(&self, config: &DbConfig) -> Result<()> {
        // Bootstrap the metadata table (must exist before we can check schema version).
        self.conn.execute_batch(CREATE_METADATA_TABLE)?;

        while self.schema_version()? < SCHEMA_VERSION {
            let tx = self.write_transaction()?;
            // Another connection can apply migrations until this one holds the write lock.
            let version = self.schema_version()? + 1;
            if version > SCHEMA_VERSION {
                break;
            }
            match version {
                1 => Self::migration_v1(&tx, config)?,
                2 => Self::migration_v2(&tx)?,
                3 => Self::migration_v3(&tx)?,
                _ => bail!("unknown schema version: {version}"),
            }
            tx.execute(
                "INSERT OR REPLACE INTO metadata (key, value) VALUES ('schema_version', ?1)",
                [version.to_string()],
            )?;
            tx.commit()?;
        }

        Ok(())
    }

    fn schema_version(&self) -> Result<u32> {
        let version: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM metadata WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match version {
            Some(v) => Ok(v
                .parse::<u32>()
                .context("corrupted schema_version in metadata")?),
            None => Ok(0),
        }
    }

    fn migration_v1(tx: &rusqlite::Transaction, config: &DbConfig) -> Result<()> {
        tx.execute_batch(
            "-- Core memories table.
            -- IMPORTANT: Must NOT use WITHOUT ROWID. FTS5 external content table uses
            -- implicit rowid. VACUUM may reassign rowids — avoid VACUUM or rebuild
            -- FTS index after.
            CREATE TABLE memories (
                id TEXT PRIMARY KEY,
                content TEXT NOT NULL,
                type TEXT,
                embedding BLOB,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                archived_at TEXT,
                last_accessed_at TEXT,
                access_count INTEGER NOT NULL DEFAULT 0
            );

            -- Project associations (many-to-many)
            CREATE TABLE memory_projects (
                memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
                project TEXT NOT NULL,
                PRIMARY KEY (memory_id, project)
            );
            CREATE INDEX idx_memory_projects_project ON memory_projects(project);

            -- Tags (many-to-many)
            CREATE TABLE tags (
                memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
                tag TEXT NOT NULL,
                PRIMARY KEY (memory_id, tag)
            );
            CREATE INDEX idx_tags_tag ON tags(tag);

            -- Links between memories
            CREATE TABLE links (
                id TEXT PRIMARY KEY,
                source_id TEXT NOT NULL REFERENCES memories(id) ON DELETE RESTRICT,
                target_id TEXT NOT NULL REFERENCES memories(id) ON DELETE RESTRICT,
                relation TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
            );
            CREATE INDEX idx_links_source ON links(source_id);
            CREATE INDEX idx_links_target ON links(target_id);

            -- Tombstones for sync convergence
            CREATE TABLE tombstones (
                entity_type TEXT NOT NULL,
                entity_id TEXT NOT NULL,
                action TEXT NOT NULL,
                timestamp TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                PRIMARY KEY (entity_type, entity_id)
            );

            -- FTS5 full-text search index on memory content (external content table)
            CREATE VIRTUAL TABLE memories_fts USING fts5(
                content,
                content='memories',
                content_rowid='rowid'
            );

            -- Triggers to keep FTS5 index in sync with memories table
            CREATE TRIGGER memories_fts_insert AFTER INSERT ON memories BEGIN
                INSERT INTO memories_fts(rowid, content) VALUES (new.rowid, new.content);
            END;

            CREATE TRIGGER memories_fts_delete AFTER DELETE ON memories BEGIN
                INSERT INTO memories_fts(memories_fts, rowid, content)
                    VALUES ('delete', old.rowid, old.content);
            END;

            -- vec0 virtual tables are not covered by FK CASCADE, so clean up
            -- orphaned embeddings explicitly via trigger.
            CREATE TRIGGER memories_embeddings_delete AFTER DELETE ON memories BEGIN
                DELETE FROM memory_embeddings WHERE memory_id = old.id;
            END;

            CREATE TRIGGER memories_fts_update AFTER UPDATE OF content ON memories BEGIN
                INSERT INTO memories_fts(memories_fts, rowid, content)
                    VALUES ('delete', old.rowid, old.content);
                INSERT INTO memories_fts(rowid, content) VALUES (new.rowid, new.content);
            END;",
        )?;

        // vec0 virtual table for vector search — dimension is configurable per embedding model.
        // Cosine distance matches the design doc's "cosine similarity" search strategy.
        // Safety: embedding_dimensions is u32, so format! can only produce digits here.
        tx.execute(
            &format!(
                "CREATE VIRTUAL TABLE memory_embeddings USING vec0(
                    memory_id TEXT PRIMARY KEY,
                    embedding float[{dim}] distance_metric=cosine
                )",
                dim = config.embedding_dimensions
            ),
            [],
        )?;

        // Store embedding configuration in metadata for mismatch detection on startup.
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES ('embedding_model', ?1)",
            [&config.embedding_model],
        )?;
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES ('embedding_dimensions', ?1)",
            [config.embedding_dimensions.to_string()],
        )?;

        Ok(())
    }

    /// Add unique constraint on links to prevent duplicate (source, target, relation) triples.
    fn migration_v2(tx: &rusqlite::Transaction) -> Result<()> {
        tx.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_links_unique \
             ON links(source_id, target_id, relation);",
        )?;
        Ok(())
    }

    /// Derive the `memory_embeddings` vec0 index from `memories.embedding` via triggers.
    ///
    /// `memories.embedding` (BLOB) is the single source of truth; the vec0 index is a
    /// derived secondary store. These triggers keep it in lockstep so application code
    /// writes ONLY the BLOB column (matching the existing FTS5/delete-trigger pattern).
    /// The BLOB and vec0 hold the SAME little-endian f32 bytes, so `new.embedding` copies
    /// straight across with no re-encode.
    ///
    /// No data backfill is needed: the BLOB column already holds every embedding and the
    /// vec0 table is already populated. These triggers govern only future writes.
    /// `CREATE TRIGGER IF NOT EXISTS` is idempotent on existing databases.
    fn migration_v3(tx: &rusqlite::Transaction) -> Result<()> {
        tx.execute_batch(
            "-- vec0 is DERIVED from memories.embedding. App code writes ONLY the BLOB
             -- column; these triggers keep memory_embeddings in lockstep. (Deletion is
             -- already trigger-driven via memories_embeddings_delete from migration_v1.)
             CREATE TRIGGER IF NOT EXISTS memories_embeddings_insert
                 AFTER INSERT ON memories
                 WHEN new.embedding IS NOT NULL BEGIN
                 INSERT INTO memory_embeddings (memory_id, embedding)
                     VALUES (new.id, new.embedding);
             END;

             CREATE TRIGGER IF NOT EXISTS memories_embeddings_update
                 AFTER UPDATE OF embedding ON memories BEGIN
                 DELETE FROM memory_embeddings WHERE memory_id = old.id;
                 INSERT INTO memory_embeddings (memory_id, embedding)
                     SELECT new.id, new.embedding WHERE new.embedding IS NOT NULL;
             END;",
        )?;
        Ok(())
    }

    /// Verify that the stored embedding config matches the provided config.
    /// Refuses to start if there's a mismatch (vectors from different models are incomparable).
    fn verify_embedding_config(&self, config: &DbConfig) -> Result<()> {
        let (stored_model, stored_dims) = self.recorded_embedding_model()?;
        if let Some(stored_model) = stored_model
            && stored_model != config.embedding_model
        {
            bail!(
                "embedding model mismatch: database uses '{}' but config specifies '{}'. \
                     Run `erinra reembed --model {}` to re-embed with the new model.",
                stored_model,
                config.embedding_model,
                config.embedding_model
            );
        }
        if let Some(stored) = stored_dims
            && stored != config.embedding_dimensions
        {
            bail!(
                "embedding dimensions mismatch: database uses {} but config specifies {}",
                stored,
                config.embedding_dimensions
            );
        }
        Ok(())
    }

    /// Checks that the database still records the model that this process uses.
    ///
    /// Call it first in each transaction that stores an embedding or searches with one, because
    /// another process can replace all embeddings at any time before the transaction.
    ///
    /// # Errors
    ///
    /// - `EmbeddingModelChanged` when the recorded name or dimensions differ. A value that is not
    ///   recorded does not count as different.
    /// - `Internal` when the database was opened without a model.
    pub(crate) fn check_embedding_model(&self) -> DbResult<()> {
        let used = self
            .embedding_model
            .as_ref()
            .context("the database was opened without an embedding model")?;
        let (name, dimensions) = self.recorded_embedding_model()?;
        if name.is_some_and(|name| name != used.name)
            || dimensions.is_some_and(|dimensions| dimensions != used.dimensions)
        {
            return Err(DbError::EmbeddingModelChanged);
        }
        Ok(())
    }

    /// Returns the recorded name and dimensions of the embedding model, each None when missing.
    fn recorded_embedding_model(&self) -> Result<(Option<String>, Option<u32>)> {
        let dimensions = self
            .get_metadata("embedding_dimensions")?
            .map(|dimensions| dimensions.parse())
            .transpose()
            .context("invalid embedding_dimensions in metadata")?;
        Ok((self.get_metadata("embedding_model")?, dimensions))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> DbConfig {
        DbConfig::default()
    }

    #[test]
    fn open_in_memory_sets_schema_version() {
        let db = Database::open_in_memory(&test_config()).unwrap();
        assert_eq!(db.schema_version().unwrap(), 3);
    }

    #[test]
    fn all_tables_created() {
        let db = Database::open_in_memory(&test_config()).unwrap();
        let tables: Vec<String> = db
            .conn()
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();

        for expected in [
            "memories",
            "memory_projects",
            "tags",
            "links",
            "tombstones",
            "metadata",
        ] {
            assert!(
                tables.contains(&expected.to_string()),
                "missing table: {expected}"
            );
        }
    }

    #[test]
    fn fts5_index_created() {
        let db = Database::open_in_memory(&test_config()).unwrap();
        let count: u32 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'memories_fts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn vec0_table_created() {
        let db = Database::open_in_memory(&test_config()).unwrap();
        let count: u32 = db
            .conn()
            .query_row("SELECT count(*) FROM memory_embeddings", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn embedding_metadata_stored() {
        let db = Database::open_in_memory(&test_config()).unwrap();
        assert_eq!(
            db.get_metadata("embedding_model").unwrap().as_deref(),
            Some("NomicEmbedTextV15Q")
        );
        assert_eq!(
            db.get_metadata("embedding_dimensions").unwrap().as_deref(),
            Some("768")
        );
    }

    #[test]
    fn embedding_model_mismatch_rejected() {
        let db = Database::open_in_memory(&test_config()).unwrap();
        let bad_config = DbConfig {
            embedding_model: "DifferentModel".to_string(),
            ..DbConfig::default()
        };
        let err = db.verify_embedding_config(&bad_config).unwrap_err();
        assert!(err.to_string().contains("embedding model mismatch"));
    }

    #[test]
    fn embedding_dimensions_mismatch_rejected() {
        let db = Database::open_in_memory(&test_config()).unwrap();
        let bad_config = DbConfig {
            embedding_dimensions: 384,
            ..DbConfig::default()
        };
        let err = db.verify_embedding_config(&bad_config).unwrap_err();
        assert!(err.to_string().contains("embedding dimensions mismatch"));
    }

    #[test]
    fn migration_is_idempotent() {
        let config = test_config();
        let db = Database::open_in_memory(&config).unwrap();
        assert_eq!(db.schema_version().unwrap(), 3);
        // Running migrate again should be a no-op.
        db.migrate(&config).unwrap();
        assert_eq!(db.schema_version().unwrap(), 3);
    }

    #[test]
    fn metadata_get_set_overwrite() {
        let db = Database::open_in_memory(&test_config()).unwrap();
        db.set_metadata("test_key", "value1").unwrap();
        assert_eq!(
            db.get_metadata("test_key").unwrap().as_deref(),
            Some("value1")
        );
        db.set_metadata("test_key", "value2").unwrap();
        assert_eq!(
            db.get_metadata("test_key").unwrap().as_deref(),
            Some("value2")
        );
    }

    #[test]
    fn metadata_missing_key_returns_none() {
        let db = Database::open_in_memory(&test_config()).unwrap();
        assert_eq!(db.get_metadata("nonexistent").unwrap(), None);
    }

    #[test]
    fn fts5_triggers_sync_content() {
        let db = Database::open_in_memory(&test_config()).unwrap();
        let conn = db.conn();

        // Insert a memory.
        conn.execute(
            "INSERT INTO memories (id, content) VALUES ('m1', 'hello world rust programming')",
            [],
        )
        .unwrap();

        // FTS should find it by keyword.
        let count: u32 = conn
            .query_row(
                "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'rust'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        // Update content — old term should vanish, new term should appear.
        conn.execute(
            "UPDATE memories SET content = 'hello world python programming' WHERE id = 'm1'",
            [],
        )
        .unwrap();

        let rust_count: u32 = conn
            .query_row(
                "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'rust'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rust_count, 0);

        let python_count: u32 = conn
            .query_row(
                "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'python'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(python_count, 1);

        // Delete the memory — FTS should be empty.
        conn.execute("DELETE FROM memories WHERE id = 'm1'", [])
            .unwrap();

        let count: u32 = conn
            .query_row(
                "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'python'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn vec0_insert_and_query() {
        let db = Database::open_in_memory(&test_config()).unwrap();
        let conn = db.conn();

        conn.execute(
            "INSERT INTO memories (id, content) VALUES ('m1', 'test memory')",
            [],
        )
        .unwrap();

        // Create a 768-dim vector.
        let mut embedding = vec![0.0f32; 768];
        embedding[0] = 1.0;
        let bytes: Vec<u8> = embedding.iter().flat_map(|v| v.to_le_bytes()).collect();

        conn.execute(
            "INSERT INTO memory_embeddings (memory_id, embedding) VALUES (?1, ?2)",
            rusqlite::params!["m1", bytes],
        )
        .unwrap();

        let count: u32 = conn
            .query_row("SELECT count(*) FROM memory_embeddings", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);

        // KNN query should return it.
        let query_bytes: Vec<u8> = embedding.iter().flat_map(|v| v.to_le_bytes()).collect();
        let (id, distance): (String, f32) = conn
            .query_row(
                "SELECT memory_id, distance FROM memory_embeddings
                 WHERE embedding MATCH ?1
                 ORDER BY distance ASC LIMIT 1",
                rusqlite::params![query_bytes],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(id, "m1");
        assert!(distance < 0.001, "self-match distance should be ~0");
    }

    #[test]
    fn foreign_keys_enforced() {
        let db = Database::open_in_memory(&test_config()).unwrap();
        let err = db
            .conn()
            .execute(
                "INSERT INTO tags (memory_id, tag) VALUES ('nonexistent', 'test')",
                [],
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("FOREIGN KEY constraint failed"),
            "expected FK violation, got: {err}"
        );
    }

    #[test]
    fn file_based_db_uses_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.sqlite");
        let db = Database::open(&db_path, &test_config()).unwrap();
        let mode: String = db
            .conn()
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    #[cfg(unix)]
    fn file_based_db_has_restricted_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.sqlite");
        let _db = Database::open(&db_path, &test_config()).unwrap();
        let mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "database file should be owner-only (0600), got {mode:o}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn open_unverified_has_restricted_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.sqlite");
        // Create the DB first so open_unverified has a file to open.
        let _db = Database::open(&db_path, &test_config()).unwrap();
        drop(_db);
        let _db = Database::open_unverified(&db_path, &test_config()).unwrap();
        let mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "database file should be owner-only (0600), got {mode:o}"
        );
    }

    // ── Opening while other connections use the database ─────────────

    fn config_with_busy_timeout(busy_timeout_ms: u32) -> DbConfig {
        DbConfig {
            busy_timeout_ms,
            ..DbConfig::default()
        }
    }

    /// Returns the name and SQL of every schema object, which includes the triggers and indexes.
    fn schema(db: &Database) -> Vec<(String, Option<String>)> {
        db.conn()
            .prepare("SELECT name, sql FROM sqlite_master ORDER BY name")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Opens the database on eight connections at once, and checks the schema that each one sees.
    /// Returns the errors of the connections that failed.
    fn open_concurrently(path: &Path) -> Vec<String> {
        const CONNECTIONS: usize = 8;
        let expected = schema(&Database::open_in_memory(&test_config()).unwrap());
        let barrier = std::sync::Barrier::new(CONNECTIONS);
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..CONNECTIONS)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        let db = Database::open(path, &test_config())?;
                        anyhow::ensure!(
                            db.schema_version()? == SCHEMA_VERSION && schema(&db) == expected,
                            "opened with an incomplete schema at version {}",
                            db.schema_version()?
                        );
                        Ok(())
                    })
                })
                .collect();
            threads
                .into_iter()
                .filter_map(|thread| thread.join().unwrap().err())
                .map(|e| format!("{e:#}"))
                .collect()
        })
    }

    // Both races depend on timing, so each test repeats its round. The race on an outdated database
    // is rarer, so its test needs more rounds.

    #[test]
    fn concurrent_open_of_new_database() {
        for round in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let errors = open_concurrently(&dir.path().join("test.sqlite"));
            assert!(errors.is_empty(), "round {round}: {errors:?}");
        }
    }

    #[test]
    fn concurrent_open_of_outdated_database() {
        for round in 0..40 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.sqlite");
            test_support::create_outdated_database(&path, &test_config());
            let errors = open_concurrently(&path);
            assert!(errors.is_empty(), "round {round}: {errors:?}");
        }
    }

    #[test]
    fn open_waits_for_the_wal_switch() {
        for open in [Database::open, Database::open_unverified] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.sqlite");
            let holder = Connection::open(&path).unwrap();
            holder.execute_batch("BEGIN IMMEDIATE").unwrap();
            std::thread::scope(|scope| {
                let opened = scope.spawn(|| open(&path, &config_with_busy_timeout(10_000)));
                std::thread::sleep(Duration::from_millis(100));
                holder.execute_batch("COMMIT").unwrap();

                let db = opened.join().unwrap().unwrap();
                let mode: String = db
                    .conn()
                    .pragma_query_value(None, "journal_mode", |row| row.get(0))
                    .unwrap();
                assert_eq!(mode, "wal");
            });
        }
    }

    #[test]
    fn open_gives_up_on_the_wal_switch_after_busy_timeout() {
        // With EXCLUSIVE, SQLite itself can wait in the switch. With IMMEDIATE, it cannot.
        for begin in ["BEGIN IMMEDIATE", "BEGIN EXCLUSIVE"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.sqlite");
            let holder = Connection::open(&path).unwrap();
            holder.execute_batch(begin).unwrap();

            let start = Instant::now();
            let result = Database::open(&path, &config_with_busy_timeout(300));
            let waited = start.elapsed();

            let error = result.err().expect("the database is locked");
            let code = error
                .downcast_ref::<rusqlite::Error>()
                .and_then(|e| e.sqlite_error_code());
            assert_eq!(code, Some(ErrorCode::DatabaseBusy), "{begin}: {error:#}");
            assert!(
                (Duration::from_millis(300)..Duration::from_secs(3)).contains(&waited),
                "{begin}: waited {waited:?}"
            );
        }
    }

    #[test]
    fn open_fails_without_a_retry_when_the_file_is_no_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        std::fs::write(
            &path,
            "not a database, but longer than the header ".repeat(100),
        )
        .unwrap();

        let start = Instant::now();
        let result = Database::open(&path, &config_with_busy_timeout(10_000));

        assert!(result.is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn open_while_locked_works_when_schema_is_current_or_newer() {
        for version in [SCHEMA_VERSION, SCHEMA_VERSION + 1] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.sqlite");
            let db = Database::open(&path, &test_config()).unwrap();
            db.set_metadata("schema_version", &version.to_string())
                .unwrap();
            let holder = Connection::open(&path).unwrap();
            holder.execute_batch("BEGIN IMMEDIATE").unwrap();

            let db = Database::open(&path, &config_with_busy_timeout(100)).unwrap();
            assert_eq!(db.schema_version().unwrap(), version);
        }
    }
}
