# Changelog

All notable changes to this project will be documented in this file.

## Unreleased

## v0.4.0 - 2026-12-14

### Fixed
- Sync import no longer lets an older archive or unarchive from another machine's file undo a newer one made locally. Previously, unarchiving a memory could be reverted when a machine that had synced the earlier archive re-exported it, and the stale archive then spread to every machine; the same held for an archive undone by an older unarchive.
- Sync import no longer fails when two machines hold the same link under different IDs, for example after a link was deleted and recreated on one machine, or created on both. Previously the import stopped at that link with a `UNIQUE constraint failed` error, so archives, unarchives and deletions from that machine stopped arriving. The newest link is now kept on every machine, and a link that was deleted and recreated is kept even if the deleted one has a later creation time, for example because the machines' clocks differ.
- One damaged or half-copied peer file no longer stops `serve`'s startup import or `erinra sync` from importing the other machines' files. `erinra sync` imports every file it can, then exits with an error that names the files that failed; at startup, `serve` logs the failures and continues.
- Sync import no longer undoes a local archive or `unlink` when another machine's file is outdated. Previously, an archived memory became active again when another machine had edited it without having seen the archive, and a deleted link came back on every import of a file written before the deletion. The archive now stays and the edited content is still taken over; a later unarchive on another machine still applies.
- Sync no longer forgets archives, unarchives and deletions after a while. Previously, the records of these changes (tombstones) expired after `sync.tombstone_retention_days` (90 by default), so a file from a retired machine could archive an unarchived memory again or bring back a deleted link, and a machine that was offline for longer never learned about an archive. Tombstones are now kept and exported forever, so the file of a retired machine can stay in the sync directory. Tombstones that already expired do not come back. If a machine returns after being offline since before an unarchive whose tombstone has expired, it can therefore archive that memory again on every machine; unarchive it once more to fix this. A machine on an older version still deletes its own tombstones. `sync.tombstone_retention_days` and `ERINRA_SYNC_TOMBSTONE_RETENTION_DAYS` are still accepted, with any value, but have no effect; Erinra logs a warning at startup when one is set, and you can remove it.
- Searches and changes no longer fail at once with `database is locked` when another Erinra process is writing to the same database. Previously, `search`, `update`, `archive`, `unarchive`, `merge`, `link`, `unlink` by its endpoints, and the import of archives and deletions did not wait. They now wait up to `database.busy_timeout` (5 seconds by default), as `store` already did. If the wait is not long enough, a search still returns its results, but does not count as an access to them.
- Sync import no longer overwrites a newer edit that another Erinra process saves while the import waits for its turn to write. Previously, the older version from the peer file replaced it. The import also no longer fails when another process adds the same memory in that moment.
- An export no longer leaves out a link while it includes the deletion of the link it replaced, which left the importing machine without either. This could happen with `erinra export --since`, which skipped links created before the given time, and when another Erinra process replaced the link during any export. `--since` now filters memories only; the file always includes all links, as it already did for archives, unarchives and deletions. An import skips a link whose memories it does not have, and logs a warning for it.
- Background sync now tries a peer file again when its import failed, for example because another process held the database for too long. Previously, the changes in that file did not arrive until a file in the sync directory changed or Erinra restarted, also when the failure happened during `sync.restore_on_start`. Watching now retries what failed every 60 seconds, including a sync directory that could not be read, and polling retries at every poll. A file that stays damaged is logged as an error once, and again when the file or the error changes; the repeats are logged at debug level.
- Background sync now also runs in the shared dashboard daemon. Previously, a `serve` that relayed to the daemon ran no sync, and neither did the daemon, so with a daemon started by `erinra dash` nothing was exported or imported in the background. With `sync.enabled`, the daemon now exports and imports, and applies `restore_on_start` and `export_on_exit` when it starts and stops. A daemon that still runs from an older version does not sync, so stop it after the upgrade.
- Background sync with `sync.poll_interval` now imports a changed peer file whose modification time is older than before, for example after that machine's clock was set back. Previously, it skipped the file.
- Background sync now compresses its export when `sync.format` is `jsonl.gz` (the default) or `json.gz`. Previously, it wrote plain text to a file whose name ends in `.gz`, at startup, at every interval and with `sync.export_on_exit`, so other tools could not open the file as gzip. `erinra sync` did compress, so the two overwrote each other's file even when no memory had changed. Every release can import both kinds of file. After the upgrade, each machine writes its file once more, and the others import it again and skip what they already have.
- Erinra no longer fails to start when another Erinra process is creating or upgrading the same database at that moment. Previously, it could stop with `database is locked`, whatever `database.busy_timeout` said, or with `table memories already exists`. It now waits for the other process, up to `database.busy_timeout` each time that process holds the database, and applies only the schema changes that are still missing.
- `erinra reembed` no longer leaves memories with a wrong or missing embedding. Previously, a memory edited during the run kept the embedding of its old text, an archive during the run stopped it or made it skip another memory, and memories archived before the run kept the old model's embedding, so search could miss them after `unarchive`. A run that stopped halfway could leave a database in which storing and searching failed with `Dimension mismatch`. `reembed` now computes all embeddings first, archived memories included, then replaces them in one step, so an interrupted run leaves the embeddings as they were. It always rebuilds the vector index, so running it again also repairs such a database. It also applies pending schema upgrades first, as the other commands that write to the database do.
- A running Erinra process no longer mixes embeddings of two models after `erinra reembed` switched the model. Previously, it continued with the old model until it was restarted: it stored and compared embeddings that do not fit the others, or failed with `Dimension mismatch` when the models differ in dimensions. Storing, merging, importing and searching memories, and changing their content, now fail with an error that says to check `embedding.model` and to restart Erinra, including the dashboard daemon. The dashboard's API answers such a search with status 409.

### Added
- MCP tool `unarchive`, which restores a memory archived by `archive`, `merge` or a `supersedes` link, so an agent can undo a mistaken archive. Links are left in place; `unlink` removes one.
- The MCP `store` and `link` responses include `archived`, the IDs of the memories that the call archived through a `supersedes` link. It is empty when nothing was archived, and leaves out a target that was already archived.

### Changed
- Dependency updates: rusqlite 0.44 (bundled SQLite 3.55), notify 9, sysinfo 0.40, rmcp 3.13, fastembed 7.8, plus compatible updates across the Rust and dashboard dependency trees. Search results can differ slightly from v0.3.0 for the same query; `erinra reembed` recomputes stored embeddings with the new runtime.
- The dashboard is built with Node 26, SvelteKit 3, Vite 8 and TypeScript 6. Installing Erinra from source, which `cargo install` does, needs Node.js 22.22.2 or later in the 22 line, 24.15 or later in the 24 line, or 26 or later.
- An `ERINRA_*` environment variable with a value that does not parse (e.g. `ERINRA_WEB_PORT=abc`, or `ERINRA_SYNC_ENABLED=1` instead of `true`) now fails config loading with an error naming the variable. Previously the value was ignored with a log warning.
- A `supersedes` link, created with `link` or through `store`'s `links`, now archives the target memory in the same step, as `merge` does, so the replaced memory no longer shows up in default `search`, `list`, `context` or `store` similar results. It stays reachable through `get` and `include_archived`, and the archive syncs to other machines. `unlink` does not unarchive it; use the `unarchive` tool or the dashboard's unarchive. Linking to an already-archived memory leaves it archived. A separate `archive` call after a `supersedes` link is no longer needed, and it fails because the memory is already archived. A `supersedes` link from an archived memory to an active one is rejected, because it would hide both.
- The sync formats `json` and `json.gz` are deprecated. They still work and keep their file extension, but their content is the same as that of `jsonl` and `jsonl.gz`: one JSON record per line. Erinra logs a warning at startup when one is set, in `config.toml` or through `ERINRA_SYNC_FORMAT`, that names the format to use instead. After you change the format, the machine's old file stays in the sync directory, and you can delete it.

## v0.3.0 - 2026-10-04

### Fixed
- Relay sessions now register as daemon clients, so the daemon no longer shuts down under active relays once the process that spawned it exits (e.g. Claude Code's version-negotiation probe).
- The daemon binds its port before advertising itself as ready, so a `serve` started while the daemon is loading models now relays to it instead of falling back to standalone. A port conflict or invalid bind address is reported in about half a second instead of after a 20-second wait.
- A relay that falls back to standalone no longer hangs the MCP session: input the relay had already read (including `initialize`) is replayed to the standalone server.
- The dashboard daemon now shuts down when its data directory is deleted, instead of running indefinitely and holding its port.
- `tools/list` now includes the `ttlMs` and `cacheScope` cache hints that MCP protocol 2026-07-28 requires; without them Claude Code rejected the tool list and no erinra tools were available.

### Added
- Support for MCP protocol version 2026-07-28 clients, which skip `initialize` and send per-request metadata: the standalone server now serves them, and relay mode forwards the `MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name` headers the daemon requires.

### Changed
- Minimum supported Rust version is now 1.95 (declared in `Cargo.toml`).
- Dependency updates: fastembed 7, rusqlite 0.40 (bundled SQLite 3.53), sysinfo 0.39, dirs 7, tower-http 0.7, rmcp 3.5, plus compatible updates across the Rust and dashboard dependency trees. Embeddings are unchanged, so existing databases need no `reembed`.
- The daemon's MCP HTTP endpoint now rejects requests whose `Host` header is not loopback (DNS-rebinding protection from rmcp). Relay mode is unaffected.

## v0.2.0 - 2026-06-21

### Added
- MCP server with 10 tools: store, search, get, list, discover, update, archive, merge, link, unlink
- Hybrid search: vector similarity (sqlite-vec) + full-text search (FTS5) with RRF merge
- Local embeddings via fastembed (Nomic Embed Text v1.5, 13 models supported)
- JSONL sync: export/import with gzip, conflict resolution, tombstones
- Background sync in serve mode: periodic export, filesystem watching, polling fallback
- Multi-machine sync via shared filesystem (e.g., Syncthing)
- CLI commands: serve, export, import, sync, reembed, status, models
- Configuration via TOML with env var overrides (ERINRA_* prefix)
- Graceful shutdown with SIGINT/SIGTERM handling and optional export_on_exit

### Changed
- Daemon coordination (`web.state`) now uses a typed `Claiming`/`Ready` format: the daemon PID and auth token can no longer be observed half-initialized, eliminating a startup race. A legacy or unparseable state file is reset automatically on upgrade.
- Relay mode no longer silently falls back to standalone after a mid-session failure; it now exits with a clear error so the MCP client can reconnect (a pre-handshake connection failure still falls back to standalone safely).

### Internal
- The vector index (`memory_embeddings`) is now derived from the `memories.embedding` column via SQL triggers (schema migration v3), keeping the stored embedding and the vector index in sync automatically instead of by hand at every write site.
- Startup-mode resolution (relay vs. standalone vs. daemon) refactored into a pure, fully-tested decision function with filesystem/process/relay effects behind injectable ports; daemon PID and auth token are modeled as newtypes that cannot hold sentinel values.
