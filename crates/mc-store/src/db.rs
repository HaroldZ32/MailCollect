//! Database opening, connection pragmas and transaction helpers.
//!
//! Only the server process opens the database (C1). The handle is a
//! `Db` clone — an `Arc<Mutex<Connection>>` — because `rusqlite::Connection` is
//! `Send` but not `Sync`: one writer at a time, serialised in-process. Callers
//! must never hold a guard across `.await`; `read`/`transaction` take a closure
//! and return before the caller's future yields.
//!
//! Every connection is configured with WAL, `foreign_keys = ON` and a busy
//! timeout, then migrated to the newest embedded schema. The store is NEW:
//! a file that still contains legacy-only tables is refused instead of being
//! migrated (C4 — old `.data/` is never opened, modified or deleted).

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub use rusqlite::Connection;
use rusqlite::{Transaction, TransactionBehavior};

use crate::migrate;

/// Why a store operation failed.
///
/// Messages never embed bound SQL values or secrets: an error is shown to the
/// user and may be logged (C4).
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The SQLite driver reported an error.
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// A schema migration failed; the migration transaction was rolled back.
    #[error("schema migration failed: {0}")]
    Migration(#[from] rusqlite_migration::Error),
    /// The filesystem refused to create or open the store.
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
    /// A value violated the store's contract (bad JSON payload, empty key ...).
    #[error("invalid data: {0}")]
    Data(String),
    /// The addressed row does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// The write collided with existing state (duplicate key, stale revision).
    #[error("conflict: {0}")]
    Conflict(String),
    /// The file is a legacy TypeScript store, which this build never migrates.
    #[error(
        "legacy MailCollect database: the Rust store starts from a new, empty database and never migrates the old one"
    )]
    LegacyDatabase,
}

/// Store result with the crate-local error type.
pub type Result<T> = std::result::Result<T, StoreError>;

/// A thread-safe handle to the local SQLite store.
#[derive(Clone)]
pub struct Db {
    connection: Arc<Mutex<Connection>>,
    path: Option<PathBuf>,
}

impl Db {
    /// Opens (creating if absent) the store at `path`, configures the
    /// connection, refuses a legacy database and migrates to the newest schema.
    ///
    /// The caller owns the path decision: it must be the Rust build's own data
    /// directory, never `.data/` (C4).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when the parent directory or file cannot be
    /// created, [`StoreError::LegacyDatabase`] for a legacy file,
    /// [`StoreError::Migration`] when a migration fails, or
    /// [`StoreError::Sqlite`] for any driver-level failure.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let mut connection = Connection::open(&path)?;
        // Refuse an old file BEFORE any write: `PRAGMA journal_mode = WAL`
        // rewrites the header and chmod touches the inode, and C4 requires the
        // legacy database to stay byte-for-byte untouched.
        ensure_not_legacy(&connection)?;
        restrict_permissions(&path)?;
        configure(&connection)?;
        migrate::apply(&mut connection)?;

        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            path: Some(path),
        })
    }

    /// Opens a migrated, in-memory store. Intended for tests and for callers
    /// that explicitly do not want persistence.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] or [`StoreError::Migration`] when the
    /// in-memory database cannot be prepared.
    pub fn open_in_memory() -> Result<Self> {
        let mut connection = Connection::open_in_memory()?;
        configure(&connection)?;
        migrate::apply(&mut connection)?;

        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            path: None,
        })
    }

    /// The file backing this store, or `None` for an in-memory database.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Runs a read-only closure while holding the connection lock.
    ///
    /// # Errors
    ///
    /// Propagates whatever the closure returns.
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let connection = self.lock();
        f(&connection)
    }

    /// Runs `f` inside an `IMMEDIATE` write transaction and commits on `Ok`.
    ///
    /// An `Err` from `f` rolls the transaction back, so a mutation and the
    /// `change_log` row written for it are committed together or not at all
    /// (AC-M1-21). The closure receives the transaction, which dereferences to
    /// [`Connection`], so repository helpers can take `&Connection`.
    ///
    /// # Errors
    ///
    /// Propagates the closure's error (after rollback) or a driver error.
    pub fn transaction<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut connection = self.lock();
        // IMMEDIATE takes the write lock up front; under WAL a DEFERRED
        // transaction that upgrades mid-way can fail with SQLITE_BUSY even
        // though every writer is serialised by this mutex.
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = f(&transaction)?;
        transaction.commit()?;
        Ok(value)
    }

    /// Locks the connection, recovering from a poisoned mutex: a panic while a
    /// transaction was open leaves SQLite itself consistent (rusqlite rolls the
    /// transaction back on drop), so the next caller may continue.
    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for Db {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Db").field("path", &self.path).finish()
    }
}

/// Applies the mandatory connection pragmas and verifies the one SQLite can
/// silently ignore (`foreign_keys` is per-connection).
fn configure(connection: &Connection) -> Result<()> {
    use rusqlite::functions::FunctionFlags;

    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    connection.create_scalar_function("mail_contact_key", 1, flags, |context| {
        Ok(mc_shared::contacts::email_key(&context.get::<String>(0)?))
    })?;
    connection.create_scalar_function("mail_sort_key", 1, flags, |context| {
        Ok(crate::normalize::normalize(
            context.get::<String>(0)?.trim(),
        ))
    })?;
    connection.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )?;

    let foreign_keys: i64 = connection.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    if foreign_keys != 1 {
        return Err(StoreError::Data(
            "PRAGMA foreign_keys could not be enabled".to_owned(),
        ));
    }
    Ok(())
}

/// Refuses a legacy TypeScript store instead of migrating it in place.
///
/// A fresh store has `user_version = 0` and no tables; a migrated Rust store
/// has `user_version >= 1`. Legacy-only table names therefore identify a file
/// this build must not touch (C4). This guards an accidentally pointed
/// `MC_DATA_DIR`; the default path is the Rust data directory.
fn ensure_not_legacy(connection: &Connection) -> Result<()> {
    let user_version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if user_version != 0 {
        return Ok(());
    }

    let legacy_tables: i64 = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_master
          WHERE type = 'table'
            AND name IN ('raw_email', 'user_profile', 'task', 'broadcast_decision', 'init_state')",
        [],
        |row| row.get(0),
    )?;
    if legacy_tables > 0 {
        return Err(StoreError::LegacyDatabase);
    }
    Ok(())
}

/// Restricts the store file to its owner. The database holds message bodies and
/// encrypted credentials, never plaintext secrets, but is still private data.
///
/// Called BEFORE the WAL pragma and the migration: SQLite's
/// `findCreateFileMode` copies the database file's mode onto `-wal`/`-shm`, so
/// fixing the main file first also fixes the side files that hold the same
/// pages (a nit from the T10 review).
#[cfg(unix)]
fn restrict_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_mode(0o600);
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unique path under the system temp directory, removed on drop together
    /// with SQLite's WAL side files.
    struct TempPath(PathBuf);

    impl TempPath {
        fn new() -> Self {
            Self(
                std::env::temp_dir().join(format!("mc-store-test-{}.sqlite", uuid::Uuid::new_v4())),
            )
        }

        fn as_path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let candidate = PathBuf::from(format!("{}{suffix}", self.0.display()));
                let _ = std::fs::remove_file(candidate);
            }
        }
    }

    fn insert_setting(db: &Db, key: &str, value: &str) -> Result<()> {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO settings (key, value_json, updated_at)
                 VALUES (?1, ?2, '2026-11-12T00:00:00.000Z')",
                rusqlite::params![key, value],
            )?;
            Ok(())
        })
    }

    #[test]
    fn db_handle_is_send_and_sync() {
        // The server stores `Db` in axum state and moves clones into blocking
        // tasks; a regression here is a compile error at the call site.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Db>();
    }

    #[test]
    fn in_memory_store_migrates_and_enforces_foreign_keys() {
        let db = Db::open_in_memory().expect("in-memory store");

        let enabled: i64 = db
            .read(|conn| Ok(conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?))
            .expect("foreign_keys pragma");
        assert_eq!(enabled, 1);

        let rejected = db.transaction(|tx| {
            tx.execute(
                "INSERT INTO messages (id, account_id, remote_key, sent_at, created_at, updated_at)
                 VALUES ('m1', 'missing-account', 'imap:INBOX:1:1', '2026-11-12T00:00:00.000Z',
                         '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                [],
            )?;
            Ok(())
        });
        assert!(
            matches!(rejected, Err(StoreError::Sqlite(_))),
            "a message must not reference an unknown account: {rejected:?}"
        );
    }

    #[test]
    fn file_store_uses_wal_persists_and_reopens_idempotently() {
        let temp = TempPath::new();

        {
            let db = Db::open(temp.as_path()).expect("open file store");
            let journal_mode: String = db
                .read(|conn| Ok(conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?))
                .expect("journal mode");
            assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

            insert_setting(&db, "onboarding", "true").expect("write setting");

            // The WAL/SHM side files hold the same pages as the 0600 database.
            // SQLite derives their mode from the main file (findCreateFileMode),
            // so they must not be group/world readable (T10 nit). The WAL file
            // exists while the connection is open, so the assertion is real.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;

                for suffix in ["-wal", "-shm"] {
                    let sidecar = PathBuf::from(format!("{}{suffix}", temp.as_path().display()));
                    match std::fs::metadata(&sidecar) {
                        Ok(metadata) => assert_eq!(
                            metadata.permissions().mode() & 0o777,
                            0o600,
                            "{} must be owner-only",
                            sidecar.display()
                        ),
                        Err(error) => assert_eq!(
                            suffix, "-shm",
                            "the WAL file must exist while the store is open: {error}"
                        ),
                    }
                }
            }
        }

        let db = Db::open(temp.as_path()).expect("reopen file store");
        let value: String = db
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT value_json FROM settings WHERE key = 'onboarding'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .expect("persisted setting");
        assert_eq!(value, "true");

        let version = db
            .read(|conn| Ok(migrate::version(conn)?))
            .expect("schema version");
        assert_eq!(
            version,
            rusqlite_migration::SchemaVersion::Inside(
                std::num::NonZeroUsize::new(migrate::latest_version()).expect("non-zero")
            )
        );
    }

    #[test]
    fn transaction_rolls_back_a_failed_write() {
        let db = Db::open_in_memory().expect("in-memory store");
        insert_setting(&db, "kept", "1").expect("first write");

        let failed: Result<()> = db.transaction(|tx| {
            tx.execute(
                "INSERT INTO settings (key, value_json, updated_at)
                 VALUES ('rolled-back', '1', '2026-11-12T00:00:00.000Z')",
                [],
            )?;
            Err(StoreError::Data("simulated failure".to_owned()))
        });
        assert!(failed.is_err());

        let count: i64 = db
            .read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM settings", [], |row| row.get(0))?))
            .expect("count settings");
        assert_eq!(count, 1, "the failed transaction left no row behind");
    }

    #[test]
    fn refuses_a_legacy_database_instead_of_migrating_it() {
        let temp = TempPath::new();
        {
            let connection = Connection::open(temp.as_path()).expect("raw sqlite file");
            connection
                .execute_batch(
                    "CREATE TABLE raw_email (id TEXT PRIMARY KEY, subject TEXT NOT NULL);
                     INSERT INTO raw_email (id, subject) VALUES ('old', 'legacy message');",
                )
                .expect("legacy table");
        }
        let before = std::fs::read(temp.as_path()).expect("legacy bytes");

        let error = Db::open(temp.as_path()).expect_err("legacy file must be refused");
        assert!(
            matches!(error, StoreError::LegacyDatabase),
            "unexpected error: {error}"
        );

        let after = std::fs::read(temp.as_path()).expect("legacy bytes");
        assert_eq!(
            before, after,
            "a refused legacy file is left untouched (C4)"
        );
    }
}
