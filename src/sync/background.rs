//! Background sync: periodic export, filesystem watching/polling for import,
//! restore_on_start, export_on_exit, and graceful shutdown integration.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::config::{SyncConfig, SyncFormat};
use crate::db::Database;
use crate::embedding::Embedder;
use crate::sync::ExportOptions;

/// The time between two retries of failed imports when watching, and between two polls when the
/// watcher cannot start.
const RETRY_INTERVAL_SECS: u64 = 60;

/// Resolve filename template: replaces {hostname}, {os}, {platform}, {distro}, {user}
/// with system values. Sanitizes result for safe filenames.
pub fn resolve_filename(template: &str) -> String {
    let mut result = template.to_string();

    if result.contains("{hostname}") {
        let hostname = gethostname::gethostname().to_string_lossy().to_string();
        result = result.replace("{hostname}", &hostname);
    }

    if result.contains("{os}") {
        result = result.replace("{os}", std::env::consts::OS);
    }

    if result.contains("{platform}") {
        let platform = detect_platform();
        result = result.replace("{platform}", &platform);
    }

    if result.contains("{distro}") {
        let distro = detect_distro();
        result = result.replace("{distro}", &distro);
    }

    if result.contains("{user}") {
        let user = whoami::username().unwrap_or_else(|_| "unknown".into());
        result = result.replace("{user}", &user);
    }

    sanitize_filename(&result)
}

/// Return the name of this machine's own export file in the sync directory.
pub fn export_filename(config: &SyncConfig) -> String {
    format!("{}.{}", resolve_filename(&config.filename), config.format)
}

/// Replace characters that are unsafe for filenames across all platforms.
fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | ':' | '<' | '>' | '"' | '|' | '?' | '*' => '_',
            _ => c,
        })
        .collect()
}

/// Serialize the database to bytes (DB read only, no file I/O).
pub fn export_to_bytes(db: &Database, options: &ExportOptions) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    super::export(db, &mut buf, options)?;
    Ok(buf)
}

/// Write bytes to a file atomically (temp write + rename), but only if content changed.
/// Returns true if the file was actually updated (new or content changed).
/// Cleans up the temp file on failure.
pub fn write_atomic_if_changed(export_path: &Path, new_bytes: &[u8]) -> Result<bool> {
    use anyhow::Context;

    let parent = export_path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create sync directory: {}", parent.display()))?;

    // Compare with existing file to avoid unnecessary writes.
    if export_path.exists()
        && let Ok(existing) = std::fs::read(export_path)
        && existing == new_bytes
    {
        return Ok(false);
    }

    // Write to a temp dotfile in the same directory (same filesystem for atomic rename).
    let tmp_path = parent.join(format!(".erinra-export-{}.tmp", std::process::id()));

    std::fs::write(&tmp_path, new_bytes)
        .with_context(|| format!("failed to write temp export: {}", tmp_path.display()))?;

    let result = std::fs::rename(&tmp_path, export_path);
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result.with_context(|| {
        format!(
            "failed to rename {} to {}",
            tmp_path.display(),
            export_path.display()
        )
    })?;

    Ok(true)
}

/// Write serialized records to an export file if its content changed, and return whether it did.
///
/// It compresses the records for the `.gz` formats. Call it without the database lock, because
/// compression and the write take time.
pub fn write_export(export_path: &Path, format: &SyncFormat, records: Vec<u8>) -> Result<bool> {
    use anyhow::Context;

    let bytes = if format.is_gzip() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, &records)
            .and_then(|()| gz.finish())
            .context("failed to compress export")?
    } else {
        records
    };
    write_atomic_if_changed(export_path, &bytes)
}

/// This machine's own export file, as one run of background sync writes it.
///
/// It holds the resolved path, because the hostname in the filename can change during a run.
#[derive(Clone)]
struct OwnExport {
    path: PathBuf,
    format: SyncFormat,
}

impl OwnExport {
    /// Export the database to the file.
    fn write(&self, db: &Mutex<Database>) -> Result<()> {
        let records = {
            let db = db.lock().expect("db mutex poisoned");
            export_to_bytes(&db, &ExportOptions::default())?
        };
        write_export(&self.path, &self.format, records)?;
        Ok(())
    }
}

/// Atomic export: serialize DB to bytes, then write atomically if changed.
/// Returns true if the file was actually updated (new or content changed).
#[cfg(test)]
pub fn atomic_export(db: &Database, export_path: &Path, options: &ExportOptions) -> Result<bool> {
    let new_bytes = export_to_bytes(db, options)?;
    write_atomic_if_changed(export_path, &new_bytes)
}

/// List peer export files in sync_dir (excludes own_filename and dotfiles).
pub fn list_peer_files(sync_dir: &Path, own_filename: &str) -> Result<Vec<std::path::PathBuf>> {
    use anyhow::Context;

    let mut peers = Vec::new();
    let entries = std::fs::read_dir(sync_dir)
        .with_context(|| format!("failed to read sync directory: {}", sync_dir.display()))?;

    for entry in entries {
        let entry = entry?;
        let path = entry.path();

        // Skip directories
        if path.is_dir() {
            continue;
        }

        let file_name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };

        // Skip dotfiles (temp files, hidden files)
        if file_name.starts_with('.') {
            continue;
        }

        // Skip own export file
        if file_name == own_filename {
            continue;
        }

        peers.push(path);
    }

    Ok(peers)
}

/// The result of importing every peer file in the sync directory.
#[derive(Debug)]
pub struct RestoreOutcome {
    /// The combined counts of the files that imported completely.
    pub stats: super::ImportStats,
    pub failed: Vec<FailedPeer>,
}

impl RestoreOutcome {
    /// Return an error that names every failed peer file, or `Ok` when none failed.
    pub fn ensure_complete(&self) -> Result<()> {
        if self.failed.is_empty() {
            return Ok(());
        }
        let mut lines: Vec<String> = self
            .failed
            .iter()
            .map(|f| format!("{}: {:#}", f.path.display(), f.error))
            .collect();
        // `read_dir` returns files in no fixed order.
        lines.sort();
        anyhow::bail!("failed to import peer files:\n  {}", lines.join("\n  "))
    }
}

/// A peer file that could not be opened or imported.
#[derive(Debug)]
pub struct FailedPeer {
    pub path: PathBuf,
    pub error: anyhow::Error,
}

/// The sync failures that remain unresolved, each with what was last logged for it.
#[derive(Debug, Default, Clone)]
pub struct PeerFailures {
    files: HashMap<PathBuf, FileFailure>,
    /// The message of the last failure to list the sync directory, or `None` after a success.
    listing: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct FileFailure {
    /// The file's modification time before the import, or `None` when it could not be read.
    modified: Option<SystemTime>,
    message: String,
}

impl PeerFailures {
    /// Record a failed import, and return whether to log it as an error.
    ///
    /// A failure with the modification time and message of the file's last failure is a repeat.
    fn record_file(
        &mut self,
        path: &Path,
        modified: Option<SystemTime>,
        error: &anyhow::Error,
    ) -> bool {
        let failure = FileFailure {
            modified,
            message: format!("{error:#}"),
        };
        if self.files.get(path) == Some(&failure) {
            return false;
        }
        self.files.insert(path.to_path_buf(), failure);
        true
    }

    /// List the peer files, or log the failure and return `None` when that fails.
    ///
    /// A success drops the failures of files that are no longer in the sync directory.
    fn list_peers(&mut self, sync_dir: &Path, own_filename: &str) -> Option<Vec<PathBuf>> {
        match list_peer_files(sync_dir, own_filename) {
            Ok(peers) => {
                self.listing = None;
                self.files.retain(|path, _| peers.contains(path));
                Some(peers)
            }
            Err(e) => {
                let message = format!("failed to list peer files: {e:#}");
                log_failure(self.listing.as_ref() != Some(&message), &message);
                self.listing = Some(message);
                None
            }
        }
    }

    /// Return when to retry the failures, or `None` when nothing failed.
    fn next_retry(&self) -> Option<Instant> {
        let failed = self.listing.is_some() || !self.files.is_empty();
        failed.then(|| Instant::now() + Duration::from_secs(RETRY_INTERVAL_SECS))
    }
}

/// Import all peer exports.
///
/// A peer file that cannot be opened or imported is logged and skipped, and the outcome names it.
///
/// # Errors
///
/// Fails when the sync directory cannot be read.
pub fn restore_from_peers(
    db: &Database,
    embedder: &dyn Embedder,
    sync_dir: &Path,
    own_filename: &str,
) -> Result<RestoreOutcome> {
    let peers = list_peer_files(sync_dir, own_filename)?;
    let failures = &mut PeerFailures::default();
    Ok(import_peer_files(db, embedder, peers, failures))
}

/// Import all peer exports before background sync starts, and return what it has to retry.
///
/// It does nothing when the sync directory does not exist. Failures are logged.
pub fn restore_on_start(
    db: &Database,
    embedder: &dyn Embedder,
    config: &SyncConfig,
) -> PeerFailures {
    let mut failures = PeerFailures::default();
    if !config.sync_dir.exists() {
        tracing::debug!(
            sync_dir = %config.sync_dir.display(),
            "restore_on_start skipped: sync directory does not exist yet"
        );
        return failures;
    }

    if let Some(peers) = failures.list_peers(&config.sync_dir, &export_filename(config)) {
        let outcome = import_peer_files(db, embedder, peers, &mut failures);
        tracing::info!(
            inserted = outcome.stats.memories_inserted,
            updated = outcome.stats.memories_updated,
            failed_files = outcome.failed.len(),
            "restore_on_start complete"
        );
    }
    failures
}

/// Starts background sync for a server process, or returns None when sync is disabled.
///
/// With `restore_on_start`, it imports the peer files before it returns.
pub async fn start_if_enabled(
    db: Arc<Mutex<Database>>,
    embedder: Arc<dyn Embedder>,
    config: &SyncConfig,
) -> Result<Option<SyncHandle>> {
    if !config.enabled {
        tracing::debug!("background sync disabled");
        return Ok(None);
    }
    let failures = if config.restore_on_start {
        let db = db.lock().expect("db mutex poisoned");
        restore_on_start(&db, embedder.as_ref(), config)
    } else {
        PeerFailures::default()
    };
    let handle = SyncHandle::start(db, embedder, config.clone(), failures)
        .await
        .context("failed to start background sync")?;
    Ok(Some(handle))
}

/// Import the given peer files, and update `failures` with the result of each.
fn import_peer_files(
    db: &Database,
    embedder: &dyn Embedder,
    peers: Vec<PathBuf>,
    failures: &mut PeerFailures,
) -> RestoreOutcome {
    let mut combined = super::ImportStats::default();
    let mut failed = Vec::new();

    for path in peers {
        match import_peer_file(db, embedder, &path, modified_time(&path), failures) {
            Ok(stats) => {
                combined.memories_inserted += stats.memories_inserted;
                combined.memories_updated += stats.memories_updated;
                combined.memories_skipped += stats.memories_skipped;
                combined.links_inserted += stats.links_inserted;
                combined.links_skipped += stats.links_skipped;
                combined.tombstones_applied += stats.tombstones_applied;
                combined.tombstones_skipped += stats.tombstones_skipped;
            }
            Err(error) => failed.push(FailedPeer { path, error }),
        }
    }

    RestoreOutcome {
        stats: combined,
        failed,
    }
}

/// Handle for the background sync task. Drop triggers shutdown.
pub struct SyncHandle {
    shutdown_tx: broadcast::Sender<()>,
    export_handle: JoinHandle<()>,
    import_handle: Option<JoinHandle<()>>,
    own_export: OwnExport,
    export_on_exit: bool,
    db: Arc<Mutex<Database>>,
}

impl SyncHandle {
    /// Start background sync (periodic export + watcher/poller for import).
    /// First export fires immediately.
    ///
    /// `failures` holds what [`restore_on_start`] could not import, so that it is retried.
    pub async fn start(
        db: Arc<Mutex<Database>>,
        embedder: Arc<dyn Embedder>,
        config: SyncConfig,
        failures: PeerFailures,
    ) -> Result<Self> {
        let (shutdown_tx, _) = broadcast::channel(1);

        let export_filename = export_filename(&config);
        let sync_dir = config.sync_dir;
        let own_export = OwnExport {
            path: sync_dir.join(&export_filename),
            format: config.format,
        };

        // -- Export task --
        let export_db = db.clone();
        let task_export = own_export.clone();
        let export_interval = config.export_interval;
        let mut export_shutdown_rx = shutdown_tx.subscribe();

        let export_handle = tokio::spawn(async move {
            // Immediate first export
            if let Err(e) = task_export.write(&export_db) {
                tracing::error!("sync export failed: {e:#}");
            }

            // Periodic export loop
            let mut interval =
                tokio::time::interval(std::time::Duration::from_secs(export_interval));
            // Consume the first immediate tick (we already exported above).
            interval.tick().await;

            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        if let Err(e) = task_export.write(&export_db) {
                            tracing::error!("sync export failed: {e:#}");
                        }
                    }
                    _ = export_shutdown_rx.recv() => {
                        break;
                    }
                }
            }
        });

        // -- Import task (notify watcher or polling fallback) --
        let import_handle = if config.poll_interval > 0 {
            // Polling mode: check for changes at regular intervals
            Some(Self::start_poll_import(
                db.clone(),
                embedder.clone(),
                sync_dir.clone(),
                export_filename.clone(),
                config.poll_interval,
                failures,
                shutdown_tx.subscribe(),
            ))
        } else {
            // Watcher mode: use notify for filesystem events with debounce
            match Self::start_watch_import(
                db.clone(),
                embedder.clone(),
                sync_dir.clone(),
                export_filename.clone(),
                failures.clone(),
                shutdown_tx.subscribe(),
            ) {
                Ok(handle) => Some(handle),
                Err(e) => {
                    tracing::warn!(
                        "filesystem watcher failed, falling back to {RETRY_INTERVAL_SECS}s polling: {e:#}"
                    );
                    Some(Self::start_poll_import(
                        db.clone(),
                        embedder.clone(),
                        sync_dir.clone(),
                        export_filename.clone(),
                        RETRY_INTERVAL_SECS,
                        failures,
                        shutdown_tx.subscribe(),
                    ))
                }
            }
        };

        Ok(Self {
            shutdown_tx,
            export_handle,
            import_handle,
            own_export,
            export_on_exit: config.export_on_exit,
            db,
        })
    }

    /// Graceful shutdown: stop tasks, run final export if export_on_exit=true.
    pub async fn shutdown(self) -> Result<()> {
        // Signal shutdown to all tasks
        let _ = self.shutdown_tx.send(());

        // Wait for background tasks to finish
        let _ = self.export_handle.await;
        if let Some(handle) = self.import_handle {
            let _ = handle.await;
        }

        // Final export if configured (best-effort)
        if self.export_on_exit
            && let Err(e) = self.own_export.write(&self.db)
        {
            tracing::warn!("export_on_exit failed: {e:#}");
        }

        Ok(())
    }

    /// Start polling-based import task.
    fn start_poll_import(
        db: Arc<Mutex<Database>>,
        embedder: Arc<dyn Embedder>,
        sync_dir: PathBuf,
        own_filename: String,
        poll_interval: u64,
        mut failures: PeerFailures,
        mut shutdown_rx: broadcast::Receiver<()>,
    ) -> JoinHandle<()> {
        // The modification time that each peer file had before its last successful import.
        let mut imported: HashMap<PathBuf, SystemTime> = HashMap::new();

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(poll_interval));

            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let peers = failures.list_peers(&sync_dir, &own_filename);
                        for peer_path in peers.unwrap_or_default() {
                            let modified = modified_time(&peer_path);
                            if modified.is_some() && imported.get(&peer_path) == modified.as_ref() {
                                continue;
                            }
                            let db = db.lock().expect("db mutex poisoned");
                            let result = import_peer_file(
                                &db,
                                embedder.as_ref(),
                                &peer_path,
                                modified,
                                &mut failures,
                            );
                            if let (Ok(_), Some(modified)) = (result, modified) {
                                imported.insert(peer_path, modified);
                            }
                        }
                        // A poll that waits for a write lock holds the database mutex, so leave a
                        // full interval in which other work can use it.
                        interval.reset();
                    }
                    _ = shutdown_rx.recv() => {
                        break;
                    }
                }
            }
        })
    }

    /// Start notify-based watcher import task.
    fn start_watch_import(
        db: Arc<Mutex<Database>>,
        embedder: Arc<dyn Embedder>,
        sync_dir: PathBuf,
        own_filename: String,
        mut failures: PeerFailures,
        mut shutdown_rx: broadcast::Receiver<()>,
    ) -> Result<JoinHandle<()>> {
        use notify::Watcher;

        let (tx, mut rx) = tokio::sync::mpsc::channel(64);

        // Create a debounced watcher (2-second debounce)
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if let Ok(event) = res {
                    // Only react to create/modify events
                    match event.kind {
                        notify::EventKind::Create(_) | notify::EventKind::Modify(_) => {
                            let _ = tx.blocking_send(event);
                        }
                        _ => {}
                    }
                }
            })?;

        watcher.watch(&sync_dir, notify::RecursiveMode::NonRecursive)?;

        let handle = tokio::spawn(async move {
            // Keep watcher alive for the duration of this task
            let _watcher = watcher;
            let mut debounce_timer: Option<Instant> = None;
            let mut retry_timer = failures.next_retry();
            let debounce_duration = std::time::Duration::from_secs(2);

            loop {
                tokio::select! {
                    Some(event) = rx.recv() => {
                        // Check if any of the changed paths are peer files
                        let is_peer = event.paths.iter().any(|p| {
                            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                                !name.starts_with('.') && name != own_filename
                            } else {
                                false
                            }
                        });

                        if is_peer {
                            debounce_timer = Some(Instant::now() + debounce_duration);
                        }
                    }
                    _ = sleep_until_set(debounce_timer) => {
                        debounce_timer = None;

                        if let Some(peers) = failures.list_peers(&sync_dir, &own_filename) {
                            let db = db.lock().expect("db mutex poisoned");
                            import_peer_files(&db, embedder.as_ref(), peers, &mut failures);
                        }
                        retry_timer = failures.next_retry();
                    }
                    _ = sleep_until_set(retry_timer) => {
                        // After a failed listing, any file can hold changes that were not imported.
                        let import_all = failures.listing.is_some();
                        if let Some(mut peers) = failures.list_peers(&sync_dir, &own_filename) {
                            peers.retain(|path| import_all || failures.files.contains_key(path));
                            let db = db.lock().expect("db mutex poisoned");
                            import_peer_files(&db, embedder.as_ref(), peers, &mut failures);
                        }
                        retry_timer = failures.next_retry();
                    }
                    _ = shutdown_rx.recv() => {
                        break;
                    }
                }
            }
        });

        Ok(handle)
    }
}

/// Wait until the deadline, or forever when none is set.
async fn sleep_until_set(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Import from an open file, auto-detecting gzip compression by magic number.
fn import_from_file(
    db: &Database,
    embedder: &dyn Embedder,
    file: std::fs::File,
) -> Result<super::ImportStats> {
    use std::io::{Read, Seek, SeekFrom};

    let mut buf_reader = std::io::BufReader::new(file);
    let is_gzip = {
        let mut magic = [0u8; 2];
        let n = buf_reader.read(&mut magic)?;
        buf_reader.seek(SeekFrom::Start(0))?;
        n == 2 && magic[0] == 0x1f && magic[1] == 0x8b
    };

    if is_gzip {
        let mut gz = flate2::read::GzDecoder::new(buf_reader);
        super::import(db, |texts| embedder.embed_documents(texts), &mut gz)
    } else {
        super::import(db, |texts| embedder.embed_documents(texts), &mut buf_reader)
    }
}

/// Log a new failure as an error, and a repeat at debug level.
fn log_failure(is_new: bool, message: &str) {
    if is_new {
        tracing::error!("{message}");
    } else {
        tracing::debug!("{message}");
    }
}

/// Return the file's modification time, or `None` when it cannot be read.
fn modified_time(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Import a single peer export file. It logs the result, so callers do not log a failure again.
///
/// `modified` is the file's modification time from before this call, so that a change during the
/// import counts as a change of the file.
fn import_peer_file(
    db: &Database,
    embedder: &dyn Embedder,
    peer_path: &Path,
    modified: Option<SystemTime>,
    failures: &mut PeerFailures,
) -> Result<super::ImportStats> {
    use anyhow::Context;

    let result = std::fs::File::open(peer_path)
        .context("failed to open file")
        .and_then(|file| import_from_file(db, embedder, file));

    match &result {
        Ok(stats) => {
            failures.files.remove(peer_path);
            tracing::info!(
                peer = %peer_path.display(),
                inserted = stats.memories_inserted,
                updated = stats.memories_updated,
                skipped = stats.memories_skipped,
                "imported peer export"
            );
        }
        Err(e) => {
            let is_new = failures.record_file(peer_path, modified, e);
            log_failure(
                is_new,
                &format!("failed to import {}: {e:#}", peer_path.display()),
            );
        }
    }
    result
}

/// Detect platform: returns "wsl" under WSL, otherwise falls back to OS.
fn detect_platform() -> String {
    // Check for WSL by looking at /proc/version
    #[cfg(target_os = "linux")]
    {
        if let Ok(version) = std::fs::read_to_string("/proc/version") {
            let lower = version.to_lowercase();
            if lower.contains("microsoft") || lower.contains("wsl") {
                return "wsl".to_string();
            }
        }
    }
    std::env::consts::OS.to_string()
}

/// Detect Linux distro ID, falling back to OS name.
fn detect_distro() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(contents) = std::fs::read_to_string("/etc/os-release") {
            for line in contents.lines() {
                if let Some(id) = line.strip_prefix("ID=") {
                    return id.trim_matches('"').to_string();
                }
            }
        }
    }
    std::env::consts::OS.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_filename_replaces_hostname() {
        let result = resolve_filename("{hostname}");
        let expected = gethostname::gethostname().to_string_lossy().to_string();
        assert_eq!(result, expected);
    }

    #[test]
    fn resolve_filename_replaces_os() {
        let result = resolve_filename("{os}");
        assert!(!result.is_empty());
        // On Linux, should be "linux"
        #[cfg(target_os = "linux")]
        assert_eq!(result, "linux");
    }

    #[test]
    fn resolve_filename_replaces_user() {
        let result = resolve_filename("{user}");
        assert!(!result.is_empty());
        // Should match the actual user
        let expected = whoami::username().unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn resolve_filename_replaces_multiple_variables() {
        let result = resolve_filename("{hostname}-{os}");
        let hostname = gethostname::gethostname().to_string_lossy().to_string();
        let os = std::env::consts::OS;
        assert_eq!(result, format!("{hostname}-{os}"));
    }

    #[test]
    fn resolve_filename_preserves_literal_text() {
        let result = resolve_filename("my-machine");
        assert_eq!(result, "my-machine");
    }

    #[test]
    fn resolve_filename_sanitizes_slashes_and_nul() {
        // Template literals pass through sanitization too
        let result = resolve_filename("foo/bar\\baz\0qux");
        assert_eq!(result, "foo_bar_baz_qux");
    }

    #[test]
    fn resolve_filename_sanitizes_dangerous_chars() {
        let result = resolve_filename("a:b<c>d");
        assert_eq!(result, "a_b_c_d");
    }

    // ── atomic_export tests ──────────────────────────────────────────

    fn test_db() -> Database {
        Database::open_in_memory(&crate::db::DbConfig::default()).unwrap()
    }

    fn mock_embedder() -> crate::embedding::MockEmbedder {
        crate::embedding::MockEmbedder::new(768)
    }

    use crate::embedding::Embedder;

    fn store_test_memory(db: &Database, content: &str) -> String {
        let emb = mock_embedder();
        let embedding = emb.embed_documents(&[content]).unwrap().remove(0);
        db.store(&crate::db::types::StoreParams {
            content,
            memory_type: None,
            projects: &[],
            tags: &[],
            links: &[],
            embedding: &embedding,
        })
        .unwrap()
    }

    #[test]
    fn atomic_export_creates_file_and_returns_true() {
        let db = test_db();
        store_test_memory(&db, "test memory for atomic export");

        let dir = tempfile::tempdir().unwrap();
        let export_path = dir.path().join("test-export.jsonl");
        let opts = ExportOptions::default();

        let changed = atomic_export(&db, &export_path, &opts).unwrap();
        assert!(changed, "first export should return true (file created)");
        assert!(export_path.exists(), "export file should exist");

        // File should contain the exported memory
        let contents = std::fs::read_to_string(&export_path).unwrap();
        assert!(
            contents.contains("test memory for atomic export"),
            "export file should contain the memory"
        );
    }

    #[test]
    fn atomic_export_returns_true_when_content_changed() {
        let db = test_db();
        store_test_memory(&db, "first memory");

        let dir = tempfile::tempdir().unwrap();
        let export_path = dir.path().join("test-export.jsonl");
        let opts = ExportOptions::default();

        // First export
        let first = atomic_export(&db, &export_path, &opts).unwrap();
        assert!(first, "first export should return true");

        // Add new data
        store_test_memory(&db, "second memory");

        // Second export with changed data
        let second = atomic_export(&db, &export_path, &opts).unwrap();
        assert!(second, "export with new data should return true");

        // Verify the file contains both memories
        let contents = std::fs::read_to_string(&export_path).unwrap();
        assert!(contents.contains("first memory"));
        assert!(contents.contains("second memory"));
    }

    #[test]
    fn atomic_export_returns_false_when_unchanged() {
        let db = test_db();
        store_test_memory(&db, "unchanged memory");

        let dir = tempfile::tempdir().unwrap();
        let export_path = dir.path().join("test-export.jsonl");
        let opts = ExportOptions::default();

        // First export
        let first = atomic_export(&db, &export_path, &opts).unwrap();
        assert!(first, "first export should return true");

        // Second export with same data
        let second = atomic_export(&db, &export_path, &opts).unwrap();
        assert!(
            !second,
            "second export with unchanged data should return false"
        );
    }

    // ── restore_from_peers tests ──────────────────────────────────────

    #[test]
    fn restore_from_peers_imports_all_peer_exports() {
        let emb = mock_embedder();

        // Machine A: create a DB, store a memory, export
        let db_a = test_db();
        store_test_memory(&db_a, "memory from machine A");
        let dir = tempfile::tempdir().unwrap();
        let sync_dir = dir.path();
        let opts = ExportOptions::default();
        atomic_export(&db_a, &sync_dir.join("machine-a.jsonl"), &opts).unwrap();

        // Machine B: create a DB, store a memory, export
        let db_b = test_db();
        store_test_memory(&db_b, "memory from machine B");
        atomic_export(&db_b, &sync_dir.join("machine-b.jsonl"), &opts).unwrap();

        // Machine C (our machine): fresh DB, restore from peers
        let db_c = test_db();
        let outcome = restore_from_peers(&db_c, &emb, sync_dir, "machine-c.jsonl").unwrap();

        assert_eq!(
            outcome.stats.memories_inserted, 2,
            "should import both peers' memories"
        );
        assert!(outcome.failed.is_empty());
    }

    #[test]
    fn failed_peer_does_not_stop_import_of_other_peers() {
        let emb = mock_embedder();
        let dir = tempfile::tempdir().unwrap();
        let sync_dir = dir.path();
        let opts = ExportOptions::default();
        for name in ["a.jsonl", "c.jsonl"] {
            let peer = test_db();
            store_test_memory(&peer, name);
            atomic_export(&peer, &sync_dir.join(name), &opts).unwrap();
        }
        let damaged = sync_dir.join("b.jsonl");
        std::fs::write(&damaged, "{\"type\":\"memo").unwrap();

        let db = test_db();
        let outcome = restore_from_peers(&db, &emb, sync_dir, "own.jsonl").unwrap();

        assert_eq!(outcome.stats.memories_inserted, 2);
        assert_eq!(db.count_active_memories().unwrap(), 2);
        assert_eq!(outcome.failed.len(), 1);
        assert_eq!(outcome.failed[0].path, damaged);
        let error = format!("{:#}", outcome.failed[0].error);
        assert!(error.contains("invalid JSON on line 1"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn failed_peer_that_cannot_be_opened_is_named_in_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let dangling = dir.path().join("dangling.jsonl");
        std::os::unix::fs::symlink(dir.path().join("missing"), &dangling).unwrap();

        let outcome =
            restore_from_peers(&test_db(), &mock_embedder(), dir.path(), "own.jsonl").unwrap();

        assert_eq!(outcome.failed.len(), 1);
        assert_eq!(outcome.failed[0].path, dangling);
    }

    #[test]
    fn failed_peer_makes_sync_result_an_error_naming_the_file() {
        let failed = |name: &str, error: &'static str| FailedPeer {
            path: Path::new("sync").join(name),
            error: anyhow::anyhow!(error).context("outer"),
        };
        let mut outcome = RestoreOutcome {
            stats: crate::sync::ImportStats::default(),
            failed: vec![],
        };
        assert!(outcome.ensure_complete().is_ok());

        outcome.failed = vec![failed("b.jsonl", "cause b"), failed("a.jsonl", "cause a")];
        let message = format!("{:#}", outcome.ensure_complete().unwrap_err());
        for expected in ["a.jsonl: outer: cause a", "b.jsonl: outer: cause b"] {
            assert!(message.contains(expected), "{message}");
        }

        outcome.failed.reverse();
        let reversed = format!("{:#}", outcome.ensure_complete().unwrap_err());
        assert_eq!(message, reversed);
    }

    // ── list_peer_files tests ──────────────────────────────────────────

    #[test]
    fn list_peer_files_finds_peers_excludes_own_and_dotfiles() {
        let dir = tempfile::tempdir().unwrap();
        let sync_dir = dir.path();

        // Create own file, peer files, and dotfiles
        std::fs::write(sync_dir.join("my-machine.jsonl.gz"), b"own").unwrap();
        std::fs::write(sync_dir.join("workstation.jsonl.gz"), b"peer1").unwrap();
        std::fs::write(sync_dir.join("laptop.jsonl.gz"), b"peer2").unwrap();
        std::fs::write(sync_dir.join(".erinra-export-12345.tmp"), b"temp").unwrap();
        std::fs::write(sync_dir.join(".hidden"), b"hidden").unwrap();

        let peers = list_peer_files(sync_dir, "my-machine.jsonl.gz").unwrap();

        // Should find exactly the two peer files
        let names: Vec<String> = peers
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"workstation.jsonl.gz".to_string()));
        assert!(names.contains(&"laptop.jsonl.gz".to_string()));
    }

    #[test]
    fn list_peer_files_empty_dir_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let peers = list_peer_files(dir.path(), "my-machine.jsonl.gz").unwrap();
        assert!(peers.is_empty());
    }

    // ── SyncHandle tests ─────────────────────────────────────────────

    fn test_sync_config(sync_dir: &Path) -> crate::config::SyncConfig {
        crate::config::SyncConfig {
            enabled: true, // tests need sync enabled
            sync_dir: sync_dir.to_path_buf(),
            filename: "test-machine".to_string(),
            format: crate::config::SyncFormat::Jsonl,
            export_interval: 3600, // large default; tests override as needed
            poll_interval: 0,
            restore_on_start: false,
            export_on_exit: false,
            tombstone_retention_days: None,
        }
    }

    #[tokio::test]
    async fn sync_handle_exports_immediately_on_start() {
        let db = test_db();
        store_test_memory(&db, "sync handle test memory");

        let dir = tempfile::tempdir().unwrap();
        let config = test_sync_config(dir.path());
        let export_path = dir.path().join("test-machine.jsonl");

        let db = Arc::new(Mutex::new(db));
        let emb: Arc<dyn Embedder> = Arc::new(mock_embedder());

        let handle = SyncHandle::start(db, emb, config, PeerFailures::default())
            .await
            .unwrap();

        // Give the background task a moment to run the immediate export
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        assert!(
            export_path.exists(),
            "export file should be created immediately on start"
        );
        let contents = std::fs::read_to_string(&export_path).unwrap();
        assert!(contents.contains("sync handle test memory"));

        handle.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn sync_handle_runs_periodic_exports() {
        let db = test_db();
        store_test_memory(&db, "initial memory");

        let dir = tempfile::tempdir().unwrap();
        let mut config = test_sync_config(dir.path());
        config.export_interval = 5; // 5 seconds for test
        let export_path = dir.path().join("test-machine.jsonl");

        let db = Arc::new(Mutex::new(db));
        let emb: Arc<dyn Embedder> = Arc::new(mock_embedder());

        let handle = SyncHandle::start(db.clone(), emb, config, PeerFailures::default())
            .await
            .unwrap();

        // Advance past first immediate export + yield
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(export_path.exists(), "immediate export should have run");
        let initial_content = std::fs::read(&export_path).unwrap();

        // Add new memory via the shared db
        {
            let db_lock = db.lock().expect("db mutex poisoned");
            store_test_memory(&db_lock, "periodic memory");
        }

        // Advance time past the export interval
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;

        // The file should have been updated with the new memory
        let updated_content = std::fs::read(&export_path).unwrap();
        assert_ne!(
            initial_content, updated_content,
            "periodic export should update the file"
        );
        let contents = String::from_utf8(updated_content).unwrap();
        assert!(contents.contains("periodic memory"));

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn start_if_enabled_starts_nothing_when_sync_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_sync_config(dir.path());
        config.enabled = false;
        config.restore_on_start = true;

        let handle = start_if_enabled(
            Arc::new(Mutex::new(test_db())),
            Arc::new(mock_embedder()),
            &config,
        )
        .await
        .unwrap();

        assert!(handle.is_none());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn start_if_enabled_restores_peers_before_it_returns() {
        let dir = tempfile::tempdir().unwrap();
        let peer = test_db();
        store_test_memory(&peer, "peer memory");
        let records = export_to_bytes(&peer, &ExportOptions::default()).unwrap();
        std::fs::write(dir.path().join("peer.jsonl"), records).unwrap();
        let mut config = test_sync_config(dir.path());
        config.restore_on_start = true;
        let db = Arc::new(Mutex::new(test_db()));

        let handle = start_if_enabled(db.clone(), Arc::new(mock_embedder()), &config)
            .await
            .unwrap()
            .expect("sync is enabled");

        let local = export_to_bytes(&db.lock().unwrap(), &ExportOptions::default()).unwrap();
        assert!(String::from_utf8(local).unwrap().contains("peer memory"));
        handle.shutdown().await.unwrap();
    }

    const GZIP_FORMATS: [SyncFormat; 2] = [SyncFormat::JsonlGz, SyncFormat::JsonGz];

    /// Start background sync for a database with one memory, and wait until the startup export ran.
    async fn start_sync_with_memory(
        config: &SyncConfig,
        content: &str,
    ) -> (SyncHandle, Arc<Mutex<Database>>) {
        let db = test_db();
        store_test_memory(&db, content);
        let db = Arc::new(Mutex::new(db));
        let handle = SyncHandle::start(
            db.clone(),
            Arc::new(mock_embedder()),
            config.clone(),
            PeerFailures::default(),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        (handle, db)
    }

    fn read_gzip(path: &Path) -> String {
        let file = std::fs::File::open(path).unwrap();
        std::io::read_to_string(flate2::read::GzDecoder::new(file))
            .unwrap_or_else(|e| panic!("{} should be gzip: {e}", path.display()))
    }

    #[tokio::test(start_paused = true)]
    async fn compressed_export_at_startup() {
        for format in GZIP_FORMATS {
            let dir = tempfile::tempdir().unwrap();
            let mut config = test_sync_config(dir.path());
            config.format = format;

            let (handle, _db) = start_sync_with_memory(&config, "startup memory").await;

            let exported = read_gzip(&dir.path().join(export_filename(&config)));
            assert!(exported.contains("startup memory"), "{exported}");
            handle.shutdown().await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn compressed_export_after_interval() {
        for format in GZIP_FORMATS {
            let dir = tempfile::tempdir().unwrap();
            let mut config = test_sync_config(dir.path());
            config.format = format;
            config.export_interval = 5;

            let (handle, db) = start_sync_with_memory(&config, "startup memory").await;
            store_test_memory(&db.lock().unwrap(), "periodic memory");
            tokio::time::sleep(Duration::from_secs(6)).await;

            let exported = read_gzip(&dir.path().join(export_filename(&config)));
            assert!(exported.contains("periodic memory"), "{exported}");
            handle.shutdown().await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn compressed_export_on_exit() {
        for format in GZIP_FORMATS {
            let dir = tempfile::tempdir().unwrap();
            let mut config = test_sync_config(dir.path());
            config.format = format;
            config.export_on_exit = true;

            let (handle, db) = start_sync_with_memory(&config, "startup memory").await;
            store_test_memory(&db.lock().unwrap(), "exit memory");
            handle.shutdown().await.unwrap();

            let exported = read_gzip(&dir.path().join(export_filename(&config)));
            assert!(exported.contains("exit memory"), "{exported}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn compressed_export_of_same_data_leaves_file_untouched() {
        for format in GZIP_FORMATS {
            let dir = tempfile::tempdir().unwrap();
            let mut config = test_sync_config(dir.path());
            config.format = format;
            config.export_interval = 5;
            let export_path = dir.path().join(export_filename(&config));

            let (handle, db) = start_sync_with_memory(&config, "memory").await;
            let written = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
            set_modified(&export_path, written);

            tokio::time::sleep(Duration::from_secs(6)).await;
            assert_eq!(modified_time(&export_path), Some(written), "after interval");

            // `erinra sync` writes the same file through the same function.
            let records = export_to_bytes(&db.lock().unwrap(), &ExportOptions::default()).unwrap();
            assert!(!write_export(&export_path, &config.format, records).unwrap());
            assert_eq!(modified_time(&export_path), Some(written), "after sync");
            handle.shutdown().await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn plain_export_for_formats_without_gz() {
        for format in [SyncFormat::Jsonl, SyncFormat::Json] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = test_sync_config(dir.path());
            config.format = format;
            config.export_interval = 5;
            config.export_on_exit = true;
            let export_path = dir.path().join(export_filename(&config));
            let read_export = || std::fs::read_to_string(&export_path).unwrap();

            let (handle, db) = start_sync_with_memory(&config, "startup memory").await;
            assert!(read_export().contains("startup memory"));

            store_test_memory(&db.lock().unwrap(), "periodic memory");
            tokio::time::sleep(Duration::from_secs(6)).await;
            assert!(read_export().contains("periodic memory"));

            store_test_memory(&db.lock().unwrap(), "exit memory");
            handle.shutdown().await.unwrap();
            assert!(read_export().contains("exit memory"));
        }
    }

    #[tokio::test]
    async fn sync_handle_imports_when_peer_file_appears() {
        let db = test_db();
        store_test_memory(&db, "local memory");

        let dir = tempfile::tempdir().unwrap();
        let mut config = test_sync_config(dir.path());
        // Use polling for reliable test behavior
        config.poll_interval = 1;
        config.export_interval = 3600; // don't re-export during test

        let db = Arc::new(Mutex::new(db));
        let emb: Arc<dyn Embedder> = Arc::new(mock_embedder());

        let handle = SyncHandle::start(db.clone(), emb, config, PeerFailures::default())
            .await
            .unwrap();

        // Let the handle do its initial export
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Verify only 1 memory initially
        {
            let db_lock = db.lock().expect("db mutex poisoned");
            assert_eq!(db_lock.count_active_memories().unwrap(), 1);
        }

        // Create a peer export file from a different "machine"
        let peer_db = test_db();
        store_test_memory(&peer_db, "memory from peer machine");
        let opts = ExportOptions::default();
        atomic_export(&peer_db, &dir.path().join("peer.jsonl"), &opts).unwrap();

        // Wait for the poller to detect and import the peer file
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;

        // Verify the peer's memory was imported (now 2 memories)
        {
            let db_lock = db.lock().expect("db mutex poisoned");
            assert_eq!(
                db_lock.count_active_memories().unwrap(),
                2,
                "peer memory should have been imported by background sync"
            );
        }

        handle.shutdown().await.unwrap();
    }

    #[test]
    fn resolve_filename_output_never_contains_unsafe_chars() {
        // Regardless of what template produces, output should be filename-safe
        let result = resolve_filename("{hostname}");
        let unsafe_chars = ['/', '\\', '\0', ':', '<', '>', '"', '|', '?', '*'];
        for ch in &unsafe_chars {
            assert!(
                !result.contains(*ch),
                "resolved filename should not contain '{ch}'"
            );
        }
    }

    // ── old tombstone tests ──────────────────────────────────────────

    /// Create two machines that differ in one memory, and return both with the memory's ID.
    ///
    /// The first one archived the memory more than 90 days ago and has been offline since. The
    /// second one synced the archive, unarchived the memory a day later, and wrote `peer.jsonl`.
    fn machine_offline_since_archive(sync_dir: &Path) -> (Database, Database, String) {
        let exec = |db: &Database, sql: &str| assert_eq!(db.conn().execute(sql, []).unwrap(), 1);

        let offline = test_db();
        let id = store_test_memory(&offline, "archived, then restored on the peer");
        offline.archive(&id).unwrap();
        exec(
            &offline,
            "UPDATE memories SET updated_at = '2020-01-01T00:00:00.000Z', \
             archived_at = '2020-01-02T00:00:00.000Z'",
        );
        exec(
            &offline,
            "UPDATE tombstones SET timestamp = '2020-01-02T00:00:00.000Z'",
        );

        let peer = test_db();
        let bytes = export_to_bytes(&offline, &ExportOptions::default()).unwrap();
        crate::sync::import(
            &peer,
            |texts| mock_embedder().embed_documents(texts),
            &mut bytes.as_slice(),
        )
        .unwrap();
        peer.unarchive(&id).unwrap();
        exec(
            &peer,
            "UPDATE memories SET updated_at = '2020-01-03T00:00:00.000Z'",
        );
        exec(
            &peer,
            "UPDATE tombstones SET timestamp = '2020-01-03T00:00:00.000Z'",
        );
        atomic_export(
            &peer,
            &sync_dir.join("peer.jsonl"),
            &ExportOptions::default(),
        )
        .unwrap();

        (offline, peer, id)
    }

    fn is_active(db: &Database, id: &str) -> bool {
        db.get(&[id]).unwrap()[0].memory.archived_at.is_none()
    }

    #[test]
    fn old_tombstone_does_not_undo_peer_unarchive_on_startup() {
        let dir = tempfile::tempdir().unwrap();
        let (offline, peer, id) = machine_offline_since_archive(dir.path());
        assert!(!is_active(&offline, &id));

        let outcome =
            restore_from_peers(&offline, &mock_embedder(), dir.path(), "test-machine.jsonl")
                .unwrap();

        assert_eq!(outcome.stats.memories_updated, 1);
        assert!(is_active(&offline, &id));

        let own_path = dir.path().join("test-machine.jsonl");
        atomic_export(&offline, &own_path, &ExportOptions::default()).unwrap();
        restore_from_peers(&peer, &mock_embedder(), dir.path(), "peer.jsonl").unwrap();
        assert!(is_active(&peer, &id));
    }

    #[tokio::test]
    async fn old_tombstone_does_not_undo_peer_unarchive_through_polling() {
        let dir = tempfile::tempdir().unwrap();
        let (offline, _peer, id) = machine_offline_since_archive(dir.path());
        let mut config = test_sync_config(dir.path());
        config.poll_interval = 1;
        assert!(!is_active(&offline, &id));
        let db = Arc::new(Mutex::new(offline));

        let handle = SyncHandle::start(
            db.clone(),
            Arc::new(mock_embedder()),
            config,
            PeerFailures::default(),
        )
        .await
        .unwrap();

        for _ in 0..100 {
            if is_active(&db.lock().unwrap(), &id) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(is_active(&db.lock().unwrap(), &id));
        handle.shutdown().await.unwrap();
    }

    // ── changed and failed peer file tests ───────────────────────────

    /// A mock embedder that calls a hook for each document first, and fails when the hook does.
    struct HookEmbedder<F>(F);

    impl<F: Fn(&str) -> Result<()> + Send + Sync> Embedder for HookEmbedder<F> {
        fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
            texts.iter().try_for_each(|text| (self.0)(text))?;
            mock_embedder().embed_documents(texts)
        }

        fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
            mock_embedder().embed_query(query)
        }

        fn dimensions(&self) -> u32 {
            mock_embedder().dimensions()
        }
    }

    /// Return an embedder whose first call for `content` fails.
    fn fails_once_for(content: &'static str) -> Arc<dyn Embedder> {
        let failed = std::sync::atomic::AtomicBool::new(false);
        Arc::new(HookEmbedder(move |text: &str| {
            let fail = text == content && !failed.swap(true, std::sync::atomic::Ordering::SeqCst);
            anyhow::ensure!(!fail, "embedding failed once");
            Ok(())
        }))
    }

    /// Write a peer file that holds one memory. The rename into place is the only event for it.
    fn write_peer_file(path: &Path, content: &str) {
        let peer = test_db();
        store_test_memory(&peer, content);
        atomic_export(&peer, path, &ExportOptions::default()).unwrap();
    }

    fn set_modified(path: &Path, time: SystemTime) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    fn memory_contents(db: &Mutex<Database>) -> Vec<String> {
        let db = db.lock().unwrap();
        let mut stmt = db
            .conn()
            .prepare("SELECT content FROM memories ORDER BY content")
            .unwrap();
        let rows = stmt.query_map([], |row| row.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }

    #[test]
    fn damaged_peer_log_is_an_error_once_until_the_file_or_message_changes() {
        let (peer, other) = (Path::new("peer.jsonl"), Path::new("other.jsonl"));
        let at = |secs| Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs));
        let damaged = || anyhow::anyhow!("invalid JSON").context("import failed");
        let locked = || anyhow::anyhow!("database is locked").context("import failed");
        let mut failures = PeerFailures::default();

        for (step, path, modified, error, is_error) in [
            ("first failure", peer, at(20), damaged(), true),
            ("repeat", peer, at(20), damaged(), false),
            ("other file", other, at(20), damaged(), true),
            ("file changed", peer, at(30), damaged(), true),
            ("repeat after the change", peer, at(30), damaged(), false),
            ("file with an older time", peer, at(10), damaged(), true),
            ("other cause", peer, at(10), locked(), true),
            ("repeat of the other cause", peer, at(10), locked(), false),
            ("unreadable time", peer, None, locked(), true),
            ("repeat of the unreadable time", peer, None, locked(), false),
        ] {
            assert_eq!(
                failures.record_file(path, modified, &error),
                is_error,
                "{step}"
            );
        }
    }

    #[test]
    fn damaged_peer_log_starts_over_after_a_successful_import() {
        let dir = tempfile::tempdir().unwrap();
        let peer = dir.path().join("peer.jsonl");
        let modified = Some(SystemTime::UNIX_EPOCH);
        let (db, emb) = (test_db(), mock_embedder());
        let mut failures = PeerFailures::default();

        std::fs::write(&peer, "{\"type\":\"memo").unwrap();
        let error = import_peer_file(&db, &emb, &peer, modified, &mut failures).unwrap_err();
        assert!(
            !failures.record_file(&peer, modified, &error),
            "the import recorded its failure"
        );

        write_peer_file(&peer, "recovered");
        import_peer_file(&db, &emb, &peer, modified, &mut failures).unwrap();
        assert!(failures.record_file(&peer, modified, &error));
    }

    static LOG: Mutex<Vec<u8>> = Mutex::new(Vec::new());

    struct LogWriter;

    impl std::io::Write for LogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            LOG.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Return the levels of the log lines that contain `text`, in order.
    ///
    /// The log holds the events of every test, so `text` must be unique to the caller. The log
    /// starts at the first call, so make one before the events.
    fn logged_levels(text: &str) -> Vec<String> {
        static START: std::sync::Once = std::sync::Once::new();
        START.call_once(|| {
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_ansi(false)
                .without_time()
                .with_writer(|| LogWriter)
                .init();
        });
        let log = String::from_utf8(LOG.lock().unwrap().clone()).unwrap();
        log.lines()
            .filter(|line| line.contains(text))
            .map(|line| line.split_whitespace().next().unwrap().to_string())
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn damaged_peer_log_has_one_error_per_version_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let peer = dir.path().join("peer.jsonl");
        let text = format!("failed to import {}", peer.display());
        assert!(logged_levels(&text).is_empty());
        std::fs::write(&peer, "{\"type\":\"memo").unwrap();
        let mut config = test_sync_config(dir.path());
        config.poll_interval = 10;
        let db = test_db();

        let failures = restore_on_start(&db, &mock_embedder(), &config);
        assert_eq!(logged_levels(&text), ["ERROR"]);
        let db = Arc::new(Mutex::new(db));
        let handle = SyncHandle::start(db, Arc::new(mock_embedder()), config, failures)
            .await
            .unwrap();
        sleep_secs(15).await;
        assert_eq!(logged_levels(&text), ["ERROR", "DEBUG", "DEBUG"]);

        set_modified(&peer, SystemTime::UNIX_EPOCH);
        sleep_secs(20).await;

        assert_eq!(
            logged_levels(&text),
            ["ERROR", "DEBUG", "DEBUG", "ERROR", "DEBUG"]
        );
        handle.shutdown().await.unwrap();
    }

    fn delete_memories(db: &Mutex<Database>) {
        let db = db.lock().unwrap();
        db.conn().execute("DELETE FROM memories", []).unwrap();
    }

    async fn sleep_secs(secs: u64) {
        tokio::time::sleep(Duration::from_secs(secs)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn polling_imports_changed_peer_with_older_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let peer = dir.path().join("peer.jsonl");
        write_peer_file(&peer, "first");
        let mut config = test_sync_config(dir.path());
        config.poll_interval = 1;
        let db = Arc::new(Mutex::new(test_db()));
        let handle = SyncHandle::start(
            db.clone(),
            Arc::new(mock_embedder()),
            config,
            PeerFailures::default(),
        )
        .await
        .unwrap();
        sleep_secs(2).await;
        assert_eq!(memory_contents(&db), ["first"]);

        let older = SystemTime::now() - Duration::from_secs(3600);
        write_peer_file(&peer, "second");
        set_modified(&peer, older);
        sleep_secs(2).await;

        assert_eq!(memory_contents(&db), ["first", "second"]);
        handle.shutdown().await.unwrap();
    }

    /// Poll until `done` returns true. It waits in real time, because file events arrive in it.
    async fn wait_until(what: &str, done: impl Fn() -> bool) {
        for _ in 0..600 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting until {what}");
    }

    #[tokio::test]
    async fn watching_retries_failed_peer_until_it_is_imported() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Mutex::new(test_db()));
        let config = test_sync_config(dir.path());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let embedder = HookEmbedder(move |_: &str| {
            let call = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            anyhow::ensure!(call >= 2, "embedding failed twice");
            Ok(())
        });
        let calls = || calls.load(std::sync::atomic::Ordering::SeqCst);
        let handle = SyncHandle::start(
            db.clone(),
            Arc::new(embedder),
            config,
            PeerFailures::default(),
        )
        .await
        .unwrap();
        write_peer_file(&dir.path().join("peer.jsonl"), "flaky");
        wait_until("the file event led to an import", || calls() == 1).await;

        tokio::time::pause();
        sleep_secs(50).await;
        assert_eq!(calls(), 1, "before the interval");
        sleep_secs(20).await;
        assert_eq!(calls(), 2, "after one interval");
        assert!(memory_contents(&db).is_empty());
        sleep_secs(60).await;

        assert_eq!(memory_contents(&db), ["flaky"]);
        handle.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn watching_retries_failed_peer_from_restore_on_start() {
        let dir = tempfile::tempdir().unwrap();
        write_peer_file(&dir.path().join("a.jsonl"), "flaky");
        write_peer_file(&dir.path().join("b.jsonl"), "imported at startup");
        let db = Arc::new(Mutex::new(test_db()));
        let config = test_sync_config(dir.path());
        let embedder = fails_once_for("flaky");

        let failures = restore_on_start(&db.lock().unwrap(), embedder.as_ref(), &config);
        assert_eq!(memory_contents(&db), ["imported at startup"]);
        // An import of every file would bring this memory back.
        delete_memories(&db);
        let handle = SyncHandle::start(db.clone(), embedder, config, failures)
            .await
            .unwrap();
        sleep_secs(59).await;
        assert!(memory_contents(&db).is_empty(), "before the interval");
        sleep_secs(2).await;

        assert_eq!(memory_contents(&db), ["flaky"]);
        handle.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn watching_retries_failed_listing_from_restore_on_start() {
        let dir = tempfile::tempdir().unwrap();
        let sync_dir = dir.path().join("sync");
        std::fs::write(&sync_dir, "not a directory").unwrap();
        let db = Arc::new(Mutex::new(test_db()));
        let emb: Arc<dyn Embedder> = Arc::new(mock_embedder());
        let config = test_sync_config(&sync_dir);

        let failures = restore_on_start(&db.lock().unwrap(), emb.as_ref(), &config);
        std::fs::remove_file(&sync_dir).unwrap();
        write_peer_file(&sync_dir.join("peer.jsonl"), "from peer");
        let handle = SyncHandle::start(db.clone(), emb, config, failures)
            .await
            .unwrap();
        sleep_secs(59).await;
        assert!(memory_contents(&db).is_empty(), "before the interval");
        sleep_secs(2).await;

        assert_eq!(memory_contents(&db), ["from peer"]);
        handle.shutdown().await.unwrap();
    }

    /// The sync directory is a symlink, so the test can break and restore its path without another
    /// file event in the watched directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn watching_retries_failed_listing_after_a_file_event() {
        let dir = tempfile::tempdir().unwrap();
        let (target, sync_dir) = (dir.path().join("target"), dir.path().join("sync"));
        std::fs::create_dir(&target).unwrap();
        let link = || std::os::unix::fs::symlink(&target, &sync_dir).unwrap();
        link();
        let text = format!("failed to read sync directory: {}", sync_dir.display());
        assert!(logged_levels(&text).is_empty());
        let db = Arc::new(Mutex::new(test_db()));
        let (emb, config) = (Arc::new(mock_embedder()), test_sync_config(&sync_dir));
        let handle = SyncHandle::start(db.clone(), emb, config, PeerFailures::default())
            .await
            .unwrap();

        // An export into the broken path would create a directory there.
        let own_file = target.join("test-machine.jsonl");
        wait_until("the first export is written", || own_file.exists()).await;

        write_peer_file(&target.join("peer.jsonl"), "from peer");
        std::fs::remove_file(&sync_dir).unwrap();
        wait_until("the listing failed", || logged_levels(&text) == ["ERROR"]).await;
        link();
        tokio::time::pause();
        sleep_secs(50).await;
        assert!(memory_contents(&db).is_empty(), "before the interval");
        sleep_secs(20).await;

        assert_eq!(memory_contents(&db), ["from peer"]);
        handle.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn failed_listing_is_logged_as_an_error_once_until_it_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let sync_dir = dir.path().join("sync");
        std::fs::write(&sync_dir, "not a directory").unwrap();
        let text = format!("failed to read sync directory: {}", sync_dir.display());
        assert!(logged_levels(&text).is_empty());
        let db = test_db();
        let mut config = test_sync_config(&sync_dir);
        config.poll_interval = 10;

        let failures = restore_on_start(&db, &mock_embedder(), &config);
        let (db, emb) = (Arc::new(Mutex::new(db)), Arc::new(mock_embedder()));
        let handle = SyncHandle::start(db, emb, config, failures).await.unwrap();
        sleep_secs(15).await;
        assert_eq!(logged_levels(&text), ["ERROR", "DEBUG", "DEBUG"]);

        std::fs::remove_file(&sync_dir).unwrap();
        std::fs::create_dir(&sync_dir).unwrap();
        sleep_secs(10).await;
        std::fs::remove_dir(&sync_dir).unwrap();
        std::fs::write(&sync_dir, "not a directory").unwrap();
        sleep_secs(10).await;

        assert_eq!(logged_levels(&text), ["ERROR", "DEBUG", "DEBUG", "ERROR"]);
        handle.shutdown().await.unwrap();
    }

    #[test]
    fn deleted_peer_is_no_longer_retried() {
        let dir = tempfile::tempdir().unwrap();
        let [kept, deleted] = ["kept.jsonl", "deleted.jsonl"].map(|name| dir.path().join(name));
        for peer in [&kept, &deleted] {
            std::fs::write(peer, "{\"type\":\"memo").unwrap();
        }
        let config = test_sync_config(dir.path());
        let mut failures = restore_on_start(&test_db(), &mock_embedder(), &config);

        std::fs::remove_file(&deleted).unwrap();
        failures.list_peers(dir.path(), "own.jsonl").unwrap();
        assert_eq!(failures.files.keys().collect::<Vec<_>>(), [&kept]);
        assert!(failures.next_retry().is_some());

        std::fs::remove_file(&kept).unwrap();
        failures.list_peers(dir.path(), "own.jsonl").unwrap();
        assert!(failures.next_retry().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn polling_imports_peer_again_that_changed_during_its_import() {
        let dir = tempfile::tempdir().unwrap();
        let peer = dir.path().join("peer.jsonl");
        write_peer_file(&peer, "first");
        set_modified(&peer, SystemTime::UNIX_EPOCH);
        let mut config = test_sync_config(dir.path());
        config.poll_interval = 1;
        let other = test_db();
        store_test_memory(&other, "second");
        let changed = export_to_bytes(&other, &ExportOptions::default()).unwrap();
        let db = Arc::new(Mutex::new(test_db()));
        let embedder = HookEmbedder(move |text: &str| {
            if text == "first" {
                // Write in place, because the import still has the file open.
                std::fs::write(&peer, &changed)?;
            }
            Ok(())
        });

        let failures = PeerFailures::default();
        let handle = SyncHandle::start(db.clone(), Arc::new(embedder), config, failures)
            .await
            .unwrap();
        sleep_secs(3).await;

        assert_eq!(memory_contents(&db), ["first", "second"]);
        handle.shutdown().await.unwrap();
    }

    /// Move the paused clock forward from code that cannot await, as if the code had blocked.
    fn block_for_secs(secs: u64) {
        // `advance` moves the clock in its first poll.
        let advance = std::pin::pin!(tokio::time::advance(Duration::from_secs(secs)));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let _ = advance.poll(&mut context);
    }

    #[tokio::test(start_paused = true)]
    async fn polling_waits_a_full_interval_after_a_slow_poll() {
        for (import_secs, expected) in [(25, [0, 35, 70]), (10, [0, 20, 40]), (3, [0, 13, 26])] {
            let dir = tempfile::tempdir().unwrap();
            write_peer_file(&dir.path().join("peer.jsonl"), "never imported");
            let mut config = test_sync_config(dir.path());
            config.poll_interval = 10;
            let started = Instant::now();
            let polls = Arc::new(Mutex::new(Vec::new()));
            let recorded = polls.clone();
            let embedder = Arc::new(HookEmbedder(move |_: &str| {
                recorded.lock().unwrap().push(started.elapsed().as_secs());
                block_for_secs(import_secs);
                anyhow::bail!("database is locked")
            }));

            let db = Arc::new(Mutex::new(test_db()));
            let handle = SyncHandle::start(db, embedder, config, PeerFailures::default())
                .await
                .unwrap();
            sleep_secs(100).await;

            assert_eq!(
                polls.lock().unwrap()[..3],
                expected,
                "imports that take {import_secs} s"
            );
            handle.shutdown().await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn polling_retries_failed_peer_until_it_is_imported() {
        let dir = tempfile::tempdir().unwrap();
        write_peer_file(&dir.path().join("peer.jsonl"), "flaky");
        let mut config = test_sync_config(dir.path());
        config.poll_interval = 10;
        let db = Arc::new(Mutex::new(test_db()));
        let handle = SyncHandle::start(
            db.clone(),
            fails_once_for("flaky"),
            config,
            PeerFailures::default(),
        )
        .await
        .unwrap();
        sleep_secs(5).await;
        assert!(memory_contents(&db).is_empty());

        sleep_secs(10).await;

        assert_eq!(memory_contents(&db), ["flaky"]);
        handle.shutdown().await.unwrap();
    }

    // ── import_from_file tests ────────────────────────────────────────

    #[test]
    fn import_from_file_imports_gzip_jsonl() {
        let emb = mock_embedder();

        // Create a source DB, store a memory, export to plain JSONL, then gzip it.
        let db_src = test_db();
        store_test_memory(&db_src, "gzipped memory");
        let dir = tempfile::tempdir().unwrap();
        let opts = ExportOptions::default();

        // Export to bytes, then gzip-compress and write to file.
        let plain_bytes = export_to_bytes(&db_src, &opts).unwrap();
        let gz_path = dir.path().join("peer.jsonl.gz");
        {
            use flate2::Compression;
            use flate2::write::GzEncoder;
            use std::io::Write;
            let file = std::fs::File::create(&gz_path).unwrap();
            let mut gz = GzEncoder::new(file, Compression::default());
            gz.write_all(&plain_bytes).unwrap();
            gz.finish().unwrap();
        }

        // Import via import_from_file into a fresh DB.
        let db_dst = test_db();
        let file = std::fs::File::open(&gz_path).unwrap();
        let stats = import_from_file(&db_dst, &emb, file).unwrap();

        assert_eq!(stats.memories_inserted, 1);
        assert_eq!(stats.memories_skipped, 0);
        assert_eq!(db_dst.count_active_memories().unwrap(), 1);
    }

    #[test]
    fn import_from_file_imports_plain_jsonl() {
        let emb = mock_embedder();

        // Create a source DB, store a memory, export to a plain JSONL file.
        let db_src = test_db();
        store_test_memory(&db_src, "plain jsonl memory");
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("peer.jsonl");
        let opts = ExportOptions::default();
        atomic_export(&db_src, &file_path, &opts).unwrap();

        // Import via import_from_file into a fresh DB.
        let db_dst = test_db();
        let file = std::fs::File::open(&file_path).unwrap();
        let stats = import_from_file(&db_dst, &emb, file).unwrap();

        assert_eq!(stats.memories_inserted, 1);
        assert_eq!(stats.memories_skipped, 0);
        assert_eq!(db_dst.count_active_memories().unwrap(), 1);
    }
}
