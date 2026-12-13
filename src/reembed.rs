//! Replaces every stored embedding with one from another model.

use std::collections::HashMap;

use anyhow::{Context, Result, ensure};

use crate::db::Database;
use crate::embedding::Embedder;

const BATCH_SIZE: usize = 100;

/// Replaces the embedding of every memory, archived ones included, with one from `embedder`, and
/// records `model_name` as the database's model. Returns the number of memories.
///
/// It embeds without a lock, so other processes can use the database in the meantime. It repeats
/// this for the memories that they add or edit, until it finds no new text. Only a text that
/// arrives after that is embedded under the write lock.
///
/// `on_progress` gets the number of memories embedded so far and their total, without those
/// embedded under the lock. Neither number ever falls. A memory counts again when an edit gives it
/// a new text.
///
/// # Errors
///
/// Any error leaves the index, the embeddings and the recorded model as they were.
pub fn reembed(
    db: &mut Database,
    embedder: &dyn Embedder,
    model_name: &str,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<usize> {
    let mut embeddings = HashMap::new();
    let mut embedded = 0;
    loop {
        let memories = db.memory_texts()?;
        let in_pass = embed_missing(embedder, &memories, &mut embeddings, |done, total| {
            on_progress(embedded + done, embedded + total);
        })?;
        if in_pass == 0 {
            break;
        }
        embedded += in_pass;
    }

    let count = db.replace_embeddings(model_name, embedder.dimensions(), |current| {
        embed_missing(embedder, current, &mut embeddings, |_, _| {})?;
        Ok(embeddings)
    })?;
    Ok(count)
}

/// Adds the embedding of each text that `embeddings`, which is keyed by text, does not hold yet.
/// Returns the number of memories with such a text.
fn embed_missing(
    embedder: &dyn Embedder,
    memories: &[(String, String)],
    embeddings: &mut HashMap<String, Vec<f32>>,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<usize> {
    let missing: Vec<&str> = memories
        .iter()
        .map(|(_, content)| content.as_str())
        .filter(|content| !embeddings.contains_key(*content))
        .collect();
    let mut done = 0;
    for texts in missing.chunks(BATCH_SIZE) {
        let batch = embedder
            .embed_documents(texts)
            .context("embedding failed")?;
        ensure!(
            batch.len() == texts.len(),
            "the embedder returned {} embeddings for {} texts",
            batch.len(),
            texts.len()
        );
        embeddings.extend(texts.iter().map(|text| text.to_string()).zip(batch));
        done += texts.len();
        on_progress(done, missing.len());
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::db::DbConfig;
    use crate::db::test_support::{create_outdated_database, hold_write_lock_elsewhere};
    use crate::db::types::{FieldUpdate, SearchParams, StoreParams, UpdateParams};
    use crate::embedding::MockEmbedder;

    const OLD: Model = Model("old", 8);
    const SAME_DIMS: Model = Model("same-dims", 8);
    const OTHER_DIMS: Model = Model("other-dims", 16);

    /// The name and dimensions of a model whose embeddings differ from those of every other model.
    #[derive(Clone, Copy)]
    struct Model(&'static str, u32);

    impl Model {
        fn config(self) -> DbConfig {
            DbConfig {
                embedding_model: self.0.into(),
                embedding_dimensions: self.1,
                ..DbConfig::default()
            }
        }

        fn embed(self, text: &str) -> Vec<f32> {
            let text = format!("{}: {text}", self.0);
            MockEmbedder::new(self.1).embed_one(&text).unwrap()
        }
    }

    impl Embedder for Model {
        fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
            anyhow::ensure!(!texts.contains(&"rejected"), "text rejected");
            Ok(texts.iter().map(|text| self.embed(text)).collect())
        }

        fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
            Ok(self.embed(query))
        }

        fn dimensions(&self) -> u32 {
            self.1
        }
    }

    /// Calls `then` once, at the end of its first call with the text `trigger`.
    struct Interrupted<F> {
        model: Model,
        trigger: &'static str,
        then: Mutex<Option<F>>,
    }

    impl<F: FnOnce() + Send> Embedder for Interrupted<F> {
        fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
            let embeddings = self.model.embed_documents(texts)?;
            if texts.contains(&self.trigger)
                && let Some(then) = self.then.lock().unwrap().take()
            {
                then();
            }
            Ok(embeddings)
        }

        fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
            self.model.embed_query(query)
        }

        fn dimensions(&self) -> u32 {
            self.model.dimensions()
        }
    }

    /// A database file that holds memories embedded with the model `OLD`.
    struct TestDb {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    impl TestDb {
        fn new(contents: &[&str]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("db.sqlite");
            let db = Database::open(&path, &OLD.config()).unwrap();
            for content in contents {
                store(&db, OLD, content);
            }
            Self { _dir: dir, path }
        }

        /// Opens the database as a process that still uses the model `OLD`.
        fn open_old(&self) -> Database {
            Database::open(&self.path, &OLD.config()).unwrap()
        }

        fn open_for_reembed(&self, model: Model) -> Database {
            Database::open_for_reembed(&self.path, &model.config()).unwrap()
        }

        /// Re-embeds with `model`, while another connection does `then` after the text `trigger`
        /// was embedded.
        fn reembed_interrupted(
            &self,
            model: Model,
            trigger: &'static str,
            then: impl FnOnce(&Database) + Send,
        ) -> Result<usize> {
            let other = self.open_old();
            let embedder = Interrupted {
                model,
                trigger,
                then: Mutex::new(Some(move || then(&other))),
            };
            let mut db = self.open_for_reembed(model);
            let result = reembed(&mut db, &embedder, model.0, |_, _| {});
            assert!(
                embedder.then.lock().unwrap().is_none(),
                "the run was not interrupted"
            );
            assert!(db.conn().is_autocommit(), "a transaction is still open");
            result
        }
    }

    fn store(db: &Database, model: Model, content: &str) -> String {
        db.store(&StoreParams {
            content,
            memory_type: None,
            projects: &[],
            tags: &[],
            links: &[],
            embedding: &model.embed(content),
        })
        .unwrap()
    }

    fn update_content(db: &Database, model: Model, id: &str, content: &str) {
        db.update(
            id,
            &UpdateParams {
                content: Some(content),
                memory_type: FieldUpdate::NoChange,
                projects: None,
                tags: None,
                embedding: Some(&model.embed(content)),
            },
        )
        .unwrap();
    }

    fn id_of(db: &Database, content: &str) -> String {
        let sql = "SELECT id FROM memories WHERE content = ?1";
        db.conn()
            .query_row(sql, [content], |row| row.get(0))
            .unwrap()
    }

    /// Everything a re-embed writes, and the fields of a memory that it must not write.
    #[derive(Debug, PartialEq)]
    struct State {
        /// `(id, content, updated_at, archived_at, embedding)`
        memories: Vec<(String, String, String, Option<String>, Vec<u8>)>,
        /// `(memory_id, embedding)`
        index: Vec<(String, Vec<u8>)>,
        index_sql: String,
        metadata: Vec<(String, String)>,
    }

    impl State {
        fn of(path: &Path) -> Self {
            let conn = rusqlite::Connection::open(path).unwrap();
            let mut memories = conn
                .prepare("SELECT id, content, updated_at, archived_at, embedding FROM memories ORDER BY id")
                .unwrap();
            let mut index = conn
                .prepare("SELECT memory_id, embedding FROM memory_embeddings ORDER BY memory_id")
                .unwrap();
            let mut metadata = conn
                .prepare("SELECT key, value FROM metadata ORDER BY key")
                .unwrap();
            Self {
                memories: memories
                    .query_map([], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    })
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap(),
                index: index
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap(),
                index_sql: conn
                    .query_row(
                        "SELECT sql FROM sqlite_master WHERE name = 'memory_embeddings'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap(),
                metadata: metadata
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap(),
            }
        }

        fn contents(&self) -> Vec<&str> {
            let mut contents: Vec<&str> = self.memories.iter().map(|m| m.1.as_str()).collect();
            contents.sort();
            contents
        }
    }

    /// Asserts that `model` is recorded, and that its embedding of each memory's current text is in
    /// both the memory and the index.
    fn assert_embedded_with(path: &Path, model: Model) {
        let state = State::of(path);
        let expected: Vec<(String, Vec<u8>)> = state
            .memories
            .iter()
            .map(|(id, content, ..)| {
                let embedding = model.embed(content);
                let bytes = embedding.iter().flat_map(|v| v.to_le_bytes()).collect();
                (id.clone(), bytes)
            })
            .collect();
        let stored: Vec<(String, Vec<u8>)> = state
            .memories
            .iter()
            .map(|m| (m.0.clone(), m.4.clone()))
            .collect();
        assert!(stored == expected, "the memories have other embeddings");
        assert!(state.index == expected, "the index has other embeddings");

        // `open` compares the recorded model with the config.
        let db = Database::open(path, &model.config()).unwrap();
        for (id, content, _, archived_at, _) in &state.memories {
            let similar = db
                .find_similar(&model.embed(content), 1, &[], None)
                .unwrap();
            let found = similar.first().map(|(memory, _)| memory.id.as_str());
            assert!(found == Some(id) || archived_at.is_some(), "{content}");
        }
    }

    fn reembed_with(db: &TestDb, model: Model) -> usize {
        let mut handle = db.open_for_reembed(model);
        reembed(&mut handle, &model, model.0, |_, _| {}).unwrap()
    }

    #[test]
    fn replaces_only_embeddings() {
        for model in [SAME_DIMS, OTHER_DIMS] {
            let db = TestDb::new(&["one", "two", "three"]);
            let before = State::of(&db.path);

            assert_eq!(reembed_with(&db, model), 3);

            assert_embedded_with(&db.path, model);
            let fields = |state: State| -> Vec<_> {
                let memories = state.memories.into_iter();
                memories.map(|m| (m.0, m.1, m.2, m.3)).collect()
            };
            assert_eq!(fields(State::of(&db.path)), fields(before));
        }
    }

    #[test]
    fn memory_edited_during_the_run() {
        for model in [SAME_DIMS, OTHER_DIMS] {
            let db = TestDb::new(&["edited", "other"]);

            db.reembed_interrupted(model, "edited", |other| {
                update_content(other, OLD, &id_of(other, "edited"), "new text");
            })
            .unwrap();

            assert_eq!(State::of(&db.path).contents(), ["new text", "other"]);
            assert_embedded_with(&db.path, model);
        }
    }

    #[test]
    fn memory_edited_while_the_run_waits_for_the_write_lock() {
        let db = TestDb::new(&["edited", "other"]);
        let mut handle = db.open_for_reembed(SAME_DIMS);
        hold_write_lock_elsewhere(
            &mut handle,
            "UPDATE memories SET content = 'new text' WHERE content = 'edited'",
        );

        reembed(&mut handle, &SAME_DIMS, SAME_DIMS.0, |_, _| {}).unwrap();

        assert_eq!(State::of(&db.path).contents(), ["new text", "other"]);
        assert_embedded_with(&db.path, SAME_DIMS);
    }

    #[test]
    fn memory_added_during_the_run() {
        for model in [SAME_DIMS, OTHER_DIMS] {
            let db = TestDb::new(&["one"]);

            let count = db.reembed_interrupted(model, "one", |other| {
                store(other, OLD, "added");
            });

            assert_eq!(count.unwrap(), 2);
            assert_embedded_with(&db.path, model);
        }
    }

    #[test]
    fn embeds_without_write_lock_while_memories_arrive() {
        /// Adds a memory in each of its first three calls, if another connection can write then.
        struct Busy {
            other: Mutex<Database>,
            could_write: Mutex<Vec<bool>>,
        }
        impl Embedder for Busy {
            fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
                let other = self.other.lock().unwrap();
                let mut could_write = self.could_write.lock().unwrap();
                let can_write = other.conn().execute_batch("BEGIN IMMEDIATE; ROLLBACK");
                could_write.push(can_write.is_ok());
                if can_write.is_ok() && could_write.len() <= 3 {
                    store(&other, OLD, &format!("added {}", could_write.len()));
                }
                SAME_DIMS.embed_documents(texts)
            }
            fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
                SAME_DIMS.embed_query(query)
            }
            fn dimensions(&self) -> u32 {
                SAME_DIMS.dimensions()
            }
        }
        let db = TestDb::new(&["one"]);
        let other = db.open_old();
        other.conn().busy_timeout(Duration::ZERO).unwrap();
        let embedder = Busy {
            other: Mutex::new(other),
            could_write: Mutex::default(),
        };

        let mut handle = db.open_for_reembed(SAME_DIMS);
        let count = reembed(&mut handle, &embedder, SAME_DIMS.0, |_, _| {}).unwrap();

        assert_eq!(*embedder.could_write.lock().unwrap(), [true; 4]);
        assert_eq!(count, 4);
        assert_embedded_with(&db.path, SAME_DIMS);
    }

    /// The memory is in the first batch, and the run is interrupted in the first or the second one.
    #[test]
    fn memory_archived_during_the_run() {
        let contents: Vec<String> = (0..BATCH_SIZE + 2).map(|i| format!("memory {i}")).collect();
        let contents: Vec<&str> = contents.iter().map(String::as_str).collect();
        for trigger in ["memory 0", "memory 101"] {
            let db = TestDb::new(&contents);

            let count = db.reembed_interrupted(SAME_DIMS, trigger, |other| {
                other.archive(&id_of(other, "memory 5")).unwrap();
            });

            assert_eq!(count.unwrap(), contents.len());
            assert_embedded_with(&db.path, SAME_DIMS);
        }
    }

    #[test]
    fn memory_deleted_during_the_run() {
        let db = TestDb::new(&["deleted", "other"]);

        let count = db.reembed_interrupted(OTHER_DIMS, "deleted", |other| {
            let sql = "DELETE FROM memories WHERE content = 'deleted'";
            other.conn().execute(sql, []).unwrap();
        });

        assert_eq!(count.unwrap(), 1);
        assert_eq!(State::of(&db.path).contents(), ["other"]);
        assert_embedded_with(&db.path, OTHER_DIMS);
    }

    #[test]
    fn memory_archived_before_the_run_is_found_after_unarchive() {
        for model in [SAME_DIMS, OTHER_DIMS] {
            let db = TestDb::new(&["archived", "other"]);
            let id = id_of(&db.open_old(), "archived");
            db.open_old().archive(&id).unwrap();

            reembed_with(&db, model);

            let handle = Database::open(&db.path, &model.config()).unwrap();
            handle.unarchive(&id).unwrap();
            let found = handle
                .search(&SearchParams {
                    query: "no keyword matches this",
                    query_embedding: &model.embed("archived"),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(found.results[0].memory.id, id);
            assert_embedded_with(&db.path, model);
        }
    }

    #[test]
    fn failed_run_changes_nothing_when_embedding_fails_before_the_write() {
        let contents: Vec<String> = (0..BATCH_SIZE).map(|i| format!("memory {i}")).collect();
        let mut contents: Vec<&str> = contents.iter().map(String::as_str).collect();
        contents.push("rejected");
        for model in [SAME_DIMS, OTHER_DIMS] {
            let db = TestDb::new(&contents);
            let before = State::of(&db.path);

            let mut handle = db.open_for_reembed(model);
            let result = reembed(&mut handle, &model, model.0, |_, _| {});

            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains("text rejected"), "{error}");
            assert!(State::of(&db.path) == before, "{}", model.0);
        }
    }

    /// The trigger rejects the last value that a run records, so the index and the embeddings are
    /// already replaced when the run fails.
    #[test]
    fn failed_run_changes_nothing_when_the_last_write_fails() {
        for model in [SAME_DIMS, OTHER_DIMS] {
            let db = TestDb::new(&["one", "two"]);
            let before = State::of(&db.path);
            let mut handle = db.open_for_reembed(model);
            handle
                .conn()
                .execute_batch(
                    "CREATE TEMP TRIGGER reject_dimensions BEFORE INSERT ON main.metadata \
                     WHEN new.key = 'embedding_dimensions' \
                     BEGIN SELECT RAISE(ABORT, 'dimensions rejected'); END",
                )
                .unwrap();

            let result = reembed(&mut handle, &model, model.0, |_, _| {});

            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains("dimensions rejected"), "{error}");
            assert!(handle.conn().is_autocommit(), "a transaction is still open");
            assert!(State::of(&db.path) == before, "{}", model.0);
            assert_embedded_with(&db.path, OLD);
        }
    }

    #[test]
    fn failed_run_keeps_only_the_edit_whose_embedding_fails() {
        let db = TestDb::new(&["edited", "other"]);
        let path = db.path.clone();
        let mut after_edit = None;

        let result = db.reembed_interrupted(OTHER_DIMS, "edited", |other| {
            update_content(other, OLD, &id_of(other, "edited"), "rejected");
            after_edit = Some(State::of(&path));
        });

        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("text rejected"), "{error}");
        assert!(Some(State::of(&db.path)) == after_edit);
        assert_embedded_with(&db.path, OLD);
    }

    #[test]
    fn failed_run_keeps_only_the_edit_made_while_it_waits_for_the_write_lock() {
        for model in [SAME_DIMS, OTHER_DIMS] {
            let db = TestDb::new(&["edited", "other"]);
            let mut expected = State::of(&db.path);
            let mut memories = expected.memories.iter_mut();
            memories.find(|m| m.1 == "edited").unwrap().1 = "rejected".into();
            let mut handle = db.open_for_reembed(model);
            hold_write_lock_elsewhere(
                &mut handle,
                "UPDATE memories SET content = 'rejected' WHERE content = 'edited'",
            );

            let result = reembed(&mut handle, &model, model.0, |_, _| {});

            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains("text rejected"), "{error}");
            assert!(handle.conn().is_autocommit(), "a transaction is still open");
            assert!(State::of(&db.path) == expected, "{}", model.0);
        }
    }

    #[test]
    fn failed_run_changes_nothing_when_an_embedding_is_missing() {
        struct OneShort(Model);
        impl Embedder for OneShort {
            fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
                self.0.embed_documents(&texts[1..])
            }
            fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
                self.0.embed_query(query)
            }
            fn dimensions(&self) -> u32 {
                self.0.dimensions()
            }
        }
        let db = TestDb::new(&["one", "two"]);
        let before = State::of(&db.path);

        let mut handle = db.open_for_reembed(SAME_DIMS);
        let result = reembed(&mut handle, &OneShort(SAME_DIMS), SAME_DIMS.0, |_, _| {});

        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("1 embeddings for 2 texts"), "{error}");
        assert!(State::of(&db.path) == before);
    }

    #[test]
    fn database_with_outdated_schema() {
        for model in [SAME_DIMS, OTHER_DIMS] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("db.sqlite");
            create_outdated_database(&path, &OLD.config());
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute_batch("INSERT INTO memories (id, content) VALUES ('m1', 'one')")
                .unwrap();

            let mut handle = Database::open_for_reembed(&path, &model.config()).unwrap();
            assert_eq!(reembed(&mut handle, &model, model.0, |_, _| {}).unwrap(), 1);

            store(
                &Database::open(&path, &model.config()).unwrap(),
                model,
                "two",
            );
            assert_embedded_with(&path, model);
        }
    }

    /// The index has other dimensions than the recorded model, as after a run of Erinra v0.3.0 or
    /// earlier that stopped before its end.
    #[test]
    fn index_that_does_not_fit_the_recorded_model_is_repaired() {
        let db = TestDb::new(&["one", "two"]);
        let handle = db.open_for_reembed(OTHER_DIMS);
        handle.recreate_vec_table(OTHER_DIMS.1).unwrap();

        reembed_with(&db, OLD);

        assert_embedded_with(&db.path, OLD);
    }

    #[test]
    fn empty_database() {
        let db = TestDb::new(&[]);

        assert_eq!(reembed_with(&db, OTHER_DIMS), 0);

        store(
            &Database::open(&db.path, &OTHER_DIMS.config()).unwrap(),
            OTHER_DIMS,
            "one",
        );
        assert_embedded_with(&db.path, OTHER_DIMS);
    }

    #[test]
    fn progress_is_reported_after_each_batch() {
        let contents: Vec<String> = (0..BATCH_SIZE + 2).map(|i| format!("memory {i}")).collect();
        let db = TestDb::new(&contents.iter().map(String::as_str).collect::<Vec<_>>());
        let mut progress = Vec::new();

        let mut handle = db.open_for_reembed(SAME_DIMS);
        reembed(&mut handle, &SAME_DIMS, SAME_DIMS.0, |done, total| {
            progress.push((done, total));
        })
        .unwrap();

        assert_eq!(progress, [(100, 102), (102, 102)]);
    }

    /// Two memories share a text, and the edit brings back a text that is already embedded.
    #[test]
    fn progress_is_reported_across_passes() {
        let db = TestDb::new(&["same", "same", "edited"]);
        let other = db.open_old();
        let embedder = Interrupted {
            model: SAME_DIMS,
            trigger: "edited",
            then: Mutex::new(Some(move || {
                update_content(&other, OLD, &id_of(&other, "edited"), "same");
                for i in 0..BATCH_SIZE + 2 {
                    store(&other, OLD, &format!("added {i}"));
                }
            })),
        };
        let mut progress = Vec::new();

        let mut handle = db.open_for_reembed(SAME_DIMS);
        reembed(&mut handle, &embedder, SAME_DIMS.0, |done, total| {
            progress.push((done, total));
        })
        .unwrap();

        assert_eq!(progress, [(3, 3), (103, 105), (105, 105)]);
    }
}
