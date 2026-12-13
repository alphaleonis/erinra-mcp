//! Test helpers shared by the `ops_*` modules and `sync`.

use super::Database;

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
