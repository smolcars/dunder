mod admin;
mod migrations;
mod state;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::preimage::Preimage;

pub use admin::{
    AcknowledgeChannelOutcome, AcknowledgedChannel, Admin, AdminAction, AdminActionsPage,
    AdminChannelRequest, AdminDailyStats, AdminOpenAttemptContext, AdminOpenAttemptsPage,
    AdminOverview, AdminRequestDetail, AdminRequestHtlc, AdminRequestsPage, AdminSession,
    AdminWriteOutcome, CancelSettlingOutcome, DEFAULT_DAILY_STATS_DAYS, DailyKindCounts,
    DailyStatsDay, InsertAdminOutcome, MAX_DAILY_STATS_DAYS, MarkAttemptOpenedOutcome,
    OpenAttemptCursor, RefundPrecheck, RefundRequestOutcome, RemoveAdminOutcome,
    ReturnToSettledOutcome, SECS_PER_DAY, SESSION_ABSOLUTE_TIMEOUT_SECS, SESSION_IDLE_TIMEOUT_SECS,
    SESSION_TOUCH_INTERVAL_SECS, SetChannelOpeningOutcome, acknowledge_channel_in_tx,
    authenticate_admin_session, cancel_settling_request_in_tx, create_admin_session,
    delete_admin_session, find_channel_point_recorded_elsewhere,
    find_channel_points_recorded_elsewhere, get_admin_daily_stats, get_admin_overview,
    get_admin_request, get_admin_request_detail, insert_admin, insert_admin_in_tx, is_admin,
    is_channel_opening_paused, is_channel_point_stored_on_other_attempt, list_admin_actions,
    list_admin_open_attempts, list_admin_requests, list_admins,
    list_attempt_acknowledged_channel_points, list_attempt_acknowledged_channels,
    load_open_attempt_context, load_refund_precheck, mark_attempt_opened_in_tx,
    refund_request_in_tx, remove_admin, remove_admin_in_tx, return_request_to_settled_in_tx,
    set_channel_opening_paused_in_tx, with_authenticated_admin_tx,
};
pub use migrations::LATEST_SCHEMA_VERSION;
pub use state::{
    AdminActionKind, FailureKind, HtlcResolution, OpenAttemptState, RequestKind, RequestState,
};

const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum DbError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Sqlite(rusqlite::Error),
    UnsupportedSchemaVersion {
        found: i64,
        supported: i64,
    },
    InvalidTransition {
        from: RequestState,
        to: RequestState,
        kind: Option<RequestKind>,
    },
    MissingTransitionField {
        to: RequestState,
        field: &'static str,
    },
    CorruptData(String),
    TaskJoin(tokio::task::JoinError),
    Closed,
    /// Another process (or another `Db` in this one) holds the database's lock file.
    InUse {
        path: PathBuf,
    },
    /// The tables, indexes or triggers differ from what this binary's migrations create.
    SchemaMismatch,
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "database file error at {}: {source}", path.display())
            }
            Self::SchemaMismatch => write!(
                f,
                "database schema does not match this binary. Until the first release the schema changes in place, so a database made by an earlier development build cannot be used: start with a new database file"
            ),
            Self::InUse { path } => write!(
                f,
                "database {} is already in use by another dunder process",
                path.display()
            ),
            Self::Sqlite(err) => write!(f, "sqlite error: {err}"),
            Self::UnsupportedSchemaVersion { found, supported } => write!(
                f,
                "database schema version {found} is not supported by this binary (max supported: {supported})"
            ),
            Self::InvalidTransition {
                from,
                to,
                kind: Some(kind),
            } => write!(
                f,
                "disallowed request state transition for {kind}: {from} -> {to}"
            ),
            Self::InvalidTransition {
                from,
                to,
                kind: None,
            } => write!(f, "disallowed request state transition: {from} -> {to}"),
            Self::MissingTransitionField { to, field } => {
                write!(f, "transition to {to} requires {field} to be set")
            }
            Self::CorruptData(msg) => write!(f, "corrupt database value: {msg}"),
            Self::TaskJoin(err) => write!(f, "database worker task failed: {err}"),
            Self::Closed => write!(f, "database is closed"),
        }
    }
}

impl std::error::Error for DbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Sqlite(err) => Some(err),
            Self::TaskJoin(err) => Some(err),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for DbError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

impl From<::lightning_box::StoreError> for DbError {
    fn from(err: ::lightning_box::StoreError) -> Self {
        match err {
            ::lightning_box::StoreError::Sqlite(e) => Self::Sqlite(e),
            other => Self::CorruptData(other.to_string()),
        }
    }
}

/// Cloneable SQLite handle safe for use from async code via `spawn_blocking`.
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    /// Read-held by every call until its closure has run; `close` takes it for writing.
    /// The value is true once the database is closed.
    gate: Arc<tokio::sync::RwLock<bool>>,
    /// The locked `<database>.lock` file; dropped by `close`, which releases the lock.
    /// `None` for an in-memory database.
    lock: Arc<Mutex<Option<fs::File>>>,
}

impl fmt::Debug for Db {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Db").finish_non_exhaustive()
    }
}

impl Db {
    /// Opens (or creates) a SQLite database at `path` on the blocking pool,
    /// ensures owner-only file permissions, applies pragmas, and runs migrations.
    pub async fn open(path: impl Into<PathBuf>) -> Result<Self, DbError> {
        let path = path.into();
        tokio::task::spawn_blocking(move || Self::open_sync(&path))
            .await
            .map_err(DbError::TaskJoin)?
    }

    fn open_sync(path: &Path) -> Result<Self, DbError> {
        prepare_database_file(path)?;
        // The file exists now. Its real path names the lock, so opening the database
        // through a symlink or a different relative path takes the same lock. (Hard links
        // to a database are not supported by SQLite itself.)
        let path = &fs::canonicalize(path).map_err(|source| DbError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let lock = lock_database(path)?;
        // Again for the real path: SQLite keeps its `-wal` and `-shm` files beside the
        // real file, and they hold the same secrets as the database.
        prepare_database_file(path)?;
        let mut conn = Connection::open(path)?;
        configure_and_migrate(&mut conn)?;
        migrations::verify_schema(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            gate: Arc::new(tokio::sync::RwLock::new(false)),
            lock: Arc::new(Mutex::new(Some(lock))),
        })
    }

    /// Opens the existing database for a short-lived `dunder admin` command, without taking
    /// the daemon's `.lock` file.
    ///
    /// These commands only touch the `admin` table (and, through the foreign key, a removed
    /// admin's sessions), so SQLite's own locking and the busy timeout are enough beside a
    /// running Dunder. Only the daemon, holding the lock, creates or migrates the database:
    /// this refuses a database that does not exist or is not at the current schema.
    pub fn open_for_admin_cli(path: &Path) -> Result<Connection, DbError> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA recursive_triggers = ON;",
        )?;
        let found = migrations::current_version(&conn)?;
        if found != migrations::LATEST_SCHEMA_VERSION {
            return Err(DbError::UnsupportedSchemaVersion {
                found,
                supported: migrations::LATEST_SCHEMA_VERSION,
            });
        }
        migrations::verify_schema(&conn)?;
        Ok(conn)
    }

    /// Opens an existing database strictly read-only without taking the daemon's `.lock`
    /// file, running migrations, or modifying the file.
    ///
    /// Used by `dunder box audit` so it can safely inspect both an untouched backup copy
    /// (including one created with `sqlite3 ... ".backup"`) and a live database.
    ///
    /// The database file is never written. A copy of a write-ahead-log database is marked
    /// as one too, and SQLite creates its `-wal` and `-shm` files beside it even for a
    /// read-only connection, so the directory must be writable.
    pub fn open_read_only(path: &Path) -> Result<Connection, DbError> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA query_only = ON;")?;
        let found = migrations::current_version(&conn)?;
        if found != migrations::LATEST_SCHEMA_VERSION {
            return Err(DbError::UnsupportedSchemaVersion {
                found,
                supported: migrations::LATEST_SCHEMA_VERSION,
            });
        }
        migrations::verify_schema(&conn)?;
        Ok(conn)
    }

    /// Opens an in-memory SQLite database, applies pragmas, and runs migrations.
    pub fn open_in_memory() -> Result<Self, DbError> {
        let mut conn = Connection::open_in_memory()?;
        configure_and_migrate(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            gate: Arc::new(tokio::sync::RwLock::new(false)),
            lock: Arc::new(Mutex::new(None)),
        })
    }

    /// Runs a blocking database closure on Tokio's blocking thread pool.
    ///
    /// The closure runs to its end even if the calling task is dropped or aborted.
    /// [`Self::close`] waits for it.
    pub async fn call<F, T>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&mut Connection) -> Result<T, DbError> + Send + 'static,
        T: Send + 'static,
    {
        let open = Arc::clone(&self.gate).read_owned().await;
        if *open {
            return Err(DbError::Closed);
        }
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            // Held until the closure has finished, so `close` cannot return before it.
            let _open = open;
            let mut guard = conn.lock().unwrap_or_else(|poisoned| {
                log::warn!("recovering from poisoned database mutex after a previous panic");
                poisoned.into_inner()
            });
            f(&mut guard)
        })
        .await
        .map_err(DbError::TaskJoin)?
    }

    /// Refuses new calls and waits for every call already submitted to finish.
    ///
    /// A call's closure outlives its caller, so stopping the tasks that use the database is
    /// not enough: without this, a write could still commit after shutdown has returned.
    pub async fn close(&self) {
        let mut closed = self.gate.write().await;
        *closed = true;
        // Nothing can write any more, so another process may now take the database.
        self.lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    /// Runs a synchronous database closure directly on the calling thread (tests only).
    #[cfg(test)]
    pub(crate) fn with_conn<F, T>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&mut Connection) -> Result<T, DbError>,
    {
        let mut guard = self.conn.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovering from poisoned database mutex after a previous panic");
            poisoned.into_inner()
        });
        f(&mut guard)
    }

    /// Atomically checks the wallet's paid-but-unopened and unpaid-request limits and
    /// inserts a new `registered` request inside a `BEGIN IMMEDIATE` transaction.
    ///
    /// Unpaid `registered` rows count toward the cap until `expires_at + expiry_grace_secs`
    /// because `expires_at` is computed before lnd creates the invoice.
    ///
    /// Sets the request's `created_at` and `expires_at` (now + `expiry_secs`) itself. The
    /// `expires_at` it stored comes back in [`InsertRequestOutcome::Inserted`].
    pub async fn insert_channel_request_with_cap(
        &self,
        req: NewChannelRequest,
        expiry_secs: i64,
        max_unpaid_requests: u32,
        expiry_grace_secs: u64,
    ) -> Result<InsertRequestOutcome, DbError> {
        self.call(move |conn| {
            insert_channel_request_with_cap(
                conn,
                &req,
                &crate::time::unix_now_secs,
                expiry_secs,
                max_unpaid_requests,
                expiry_grace_secs,
            )
        })
        .await
    }

    /// Stores the BOLT11 payment request and lnd add index on a `channel_request` row.
    /// Returns true if the row now holds exactly these values.
    pub async fn set_request_invoice(
        &self,
        request_id: i64,
        invoice: String,
        lnd_add_index: u64,
        now: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| set_request_invoice(conn, request_id, &invoice, lnd_add_index, now))
            .await
    }

    /// Reads a single channel request by id (without its preimage).
    pub async fn get_channel_request(
        &self,
        request_id: i64,
    ) -> Result<Option<ChannelRequest>, DbError> {
        self.call(move |conn| get_channel_request(conn, request_id))
            .await
    }

    /// Lists all requests that need attention during a payment-handling pass: `registered`,
    /// `settling`, and `settled` or `review` with at least one `pending` part.
    pub async fn list_active_payment_requests(&self) -> Result<Vec<ChannelRequest>, DbError> {
        self.call(|conn| list_active_payment_requests(conn)).await
    }

    /// Lists all recorded HTLC parts for a request.
    pub async fn list_request_htlcs(&self, request_id: i64) -> Result<Vec<RequestHtlc>, DbError> {
        self.call(move |conn| list_request_htlcs(conn, request_id))
            .await
    }

    /// Reads the payment preimage for `request_id` only if the row is currently in `settling`
    /// and runtime channel opening is not paused (`runtime_setting.channel_opening_paused = 0`).
    ///
    /// Keeps preimage reads structurally gated on both the persisted settle decision and the
    /// persisted pause switch.
    pub async fn get_settling_preimage(
        &self,
        request_id: i64,
    ) -> Result<Option<Preimage>, DbError> {
        self.call(move |conn| get_settling_preimage(conn, request_id))
            .await
    }

    /// Atomically moves `request_id` from `registered` to `settling` inside `BEGIN IMMEDIATE`
    /// unless runtime channel opening is paused (`BeginSettlingOutcome::Paused`).
    pub async fn begin_settling_request(
        &self,
        request_id: i64,
        now: i64,
    ) -> Result<BeginSettlingOutcome, DbError> {
        self.call(move |conn| begin_settling_request(conn, request_id, now))
            .await
    }

    /// Atomically transitions a request from `from` to `to` via compare-and-swap.
    pub async fn transition_request_state(
        &self,
        request_id: i64,
        from: RequestState,
        to: RequestState,
        details: TransitionDetails,
    ) -> Result<bool, DbError> {
        self.call(move |conn| transition_request_state(conn, request_id, from, to, &details))
            .await
    }

    /// Atomically moves a request from `settling` to `settled`, inserts all settled HTLC
    /// parts in `pending` resolution and records their sum as `amount_paid_msat`.
    pub async fn settle_request_with_htlcs(
        &self,
        request_id: i64,
        htlcs: Vec<NewRequestHtlc>,
        now: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| settle_request_with_htlcs(conn, request_id, &htlcs, now))
            .await
    }

    /// Atomically records final HTLC resolutions for a `settled` or `review` request and
    /// moves a `settled` request to `review` if a part failed or was resolved on-chain.
    pub async fn apply_htlc_resolutions(
        &self,
        request_id: i64,
        updates: Vec<HtlcResolutionUpdate>,
        now: i64,
    ) -> Result<ApplyResolutionsOutcome, DbError> {
        self.call(move |conn| apply_htlc_resolutions(conn, request_id, &updates, now))
            .await
    }

    /// Returns a wallet's own requests, newest first, up to `limit` rows (without preimages).
    pub async fn list_wallet_requests(
        &self,
        pubkey: String,
        limit: usize,
    ) -> Result<Vec<WalletRequestSummary>, DbError> {
        self.call(move |conn| list_wallet_requests(conn, &pubkey, limit))
            .await
    }

    /// Returns the total `capacity_sat` and count of requests currently in `settling`,
    /// `settled`, or `review`, optionally excluding one request id.
    pub async fn committed_requests(
        &self,
        exclude_request_id: Option<i64>,
    ) -> Result<CommittedRequests, DbError> {
        self.call(move |conn| committed_requests(conn, exclude_request_id))
            .await
    }

    /// Returns true if `pubkey` has any request in `settling`, `settled`, or `review`,
    /// optionally excluding one request id.
    pub async fn has_incomplete_paid_request(
        &self,
        pubkey: String,
        exclude_request_id: Option<i64>,
    ) -> Result<bool, DbError> {
        self.call(move |conn| has_incomplete_paid_request(conn, &pubkey, exclude_request_id))
            .await
    }

    /// Lists all active channel open attempts (`reserved`, `sent`, `unknown`), oldest first.
    pub async fn list_active_open_attempts(&self) -> Result<Vec<ChannelOpenAttempt>, DbError> {
        self.call(|conn| list_active_open_attempts(conn)).await
    }

    /// Lists all requests ready for a channel open: `settled`, at least one stored HTLC part,
    /// no `pending` part, and no `reserved`/`sent`/`unknown`/`opened` attempt. Oldest first.
    pub async fn list_openable_requests(&self) -> Result<Vec<ChannelRequest>, DbError> {
        self.call(|conn| list_openable_requests(conn)).await
    }

    /// Returns total `capacity_sat` and count across all active (`reserved`, `sent`, `unknown`)
    /// channel open attempts.
    pub async fn active_open_attempts_budget(&self) -> Result<CommittedRequests, DbError> {
        self.call(|conn| active_open_attempts_budget(conn)).await
    }

    /// Atomically reserves a new `reserved` open attempt inside `BEGIN IMMEDIATE` and returns
    /// the stored row. Database triggers re-check request state and payment finality.
    pub async fn reserve_channel_open_attempt(
        &self,
        attempt: NewChannelOpenAttempt,
    ) -> Result<ChannelOpenAttempt, DbError> {
        self.call(move |conn| reserve_channel_open_attempt(conn, &attempt))
            .await
    }

    /// Moves a `reserved` open attempt to `sent` via compare-and-swap.
    pub async fn mark_open_attempt_sent(
        &self,
        attempt_id: String,
        now: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| mark_open_attempt_sent(conn, &attempt_id, now))
            .await
    }

    /// Moves a `sent` open attempt to `unknown` with its `failure_kind` and optional error text.
    pub async fn mark_open_attempt_unknown(
        &self,
        attempt_id: String,
        failure_kind: FailureKind,
        error: Option<String>,
        now: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            mark_open_attempt_unknown(conn, &attempt_id, failure_kind, error.as_deref(), now)
        })
        .await
    }

    /// Moves a `reserved` or `unknown` open attempt to `cancelled` via compare-and-swap.
    /// Never moves directly from `sent`.
    pub async fn cancel_open_attempt(
        &self,
        attempt_id: String,
        from: OpenAttemptState,
        error: Option<String>,
        now: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| cancel_open_attempt(conn, &attempt_id, from, error.as_deref(), now))
            .await
    }

    /// Atomically marks an attempt (`sent` or `unknown`) and its `settled` request as `opened`
    /// with `channel_point` inside a single `BEGIN IMMEDIATE` transaction.
    pub async fn finalize_open_attempt(
        &self,
        attempt_id: String,
        request_id: i64,
        from: OpenAttemptState,
        channel_point: String,
        now: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            finalize_open_attempt(conn, &attempt_id, request_id, from, &channel_point, now)
        })
        .await
    }

    /// Returns the ids of every open attempt ever made for `request_id`.
    pub async fn list_request_open_attempt_ids(
        &self,
        request_id: i64,
    ) -> Result<Vec<String>, DbError> {
        self.call(move |conn| {
            let mut stmt =
                conn.prepare("SELECT id FROM channel_open_attempt WHERE request_id = ?1")?;
            let rows = stmt.query_map(params![request_id], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Counts a wallet's sent-then-cancelled open attempts (`failure_kind IS NOT NULL`)
    /// with `updated_at >= since_secs`, plus their latest `updated_at`.
    pub async fn recent_failed_open_attempts(
        &self,
        pubkey: String,
        since_secs: i64,
    ) -> Result<RecentFailedAttempts, DbError> {
        self.call(move |conn| recent_failed_open_attempts(conn, &pubkey, since_secs))
            .await
    }

    /// Returns the wallet's currently owed (`settled`) request and its status inputs for `/claim`.
    pub async fn get_wallet_owed_state(
        &self,
        pubkey: String,
        failed_since_secs: i64,
    ) -> Result<Option<WalletOwedState>, DbError> {
        self.call(move |conn| get_wallet_owed_state(conn, &pubkey, failed_since_secs))
            .await
    }

    /// Returns true iff `pubkey` is a configured admin.
    pub async fn is_admin(&self, pubkey: String) -> Result<bool, DbError> {
        self.call(move |conn| is_admin(conn, &pubkey)).await
    }

    /// Lists configured admins ordered by creation time, bounded by `limit`.
    pub async fn list_admins(&self, limit: usize) -> Result<Vec<Admin>, DbError> {
        self.call(move |conn| list_admins(conn, limit)).await
    }

    /// Executes an admin write inside a single `BEGIN IMMEDIATE` transaction after
    /// re-verifying that `token_hash` still names an active session belonging to an
    /// existing admin within both timeouts. The time is read once the write transaction is
    /// held and is passed to `write`.
    pub async fn with_authenticated_admin_tx<T, F>(
        &self,
        token_hash: String,
        write: F,
    ) -> Result<AdminWriteOutcome<T>, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Transaction<'_>, &AdminSession, i64) -> Result<T, DbError>
            + Send
            + 'static,
    {
        self.with_authenticated_admin_tx_and_after_commit(token_hash, write, |_| {})
            .await
    }

    /// Executes an admin write inside a single `BEGIN IMMEDIATE` transaction after
    /// re-verifying that `token_hash` still names an active session belonging to an
    /// existing admin within both timeouts, and runs `after_commit` on the blocking task
    /// immediately after SQLite commits (while still holding the connection mutex).
    ///
    /// Because [`Db::call`] runs its closure to completion even if the calling task drops,
    /// putting in-memory flag updates, cache invalidations, and worker wakes inside
    /// `after_commit` ensures they are never lost after a committed write.
    pub async fn with_authenticated_admin_tx_and_after_commit<T, F, A>(
        &self,
        token_hash: String,
        write: F,
        after_commit: A,
    ) -> Result<AdminWriteOutcome<T>, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Transaction<'_>, &AdminSession, i64) -> Result<T, DbError>
            + Send
            + 'static,
        A: FnOnce(&T) + Send + 'static,
    {
        self.call(move |conn| {
            let outcome =
                with_authenticated_admin_tx(conn, &token_hash, &crate::time::unix_now_secs, write)?;
            if let AdminWriteOutcome::Done(ref done) = outcome {
                after_commit(done);
            }
            Ok(outcome)
        })
        .await
    }

    /// Creates a new admin session for `pubkey` (if still an admin) and sweeps expired sessions.
    pub async fn create_admin_session(
        &self,
        token_hash: String,
        pubkey: String,
    ) -> Result<Option<AdminSession>, DbError> {
        self.call(move |conn| {
            create_admin_session(conn, &token_hash, &pubkey, &crate::time::unix_now_secs)
        })
        .await
    }

    /// Authenticates an admin session by SHA-256 `token_hash`. The time is read when the
    /// job runs, not when the request arrived, so waiting for the database counts against
    /// the session.
    ///
    /// Updates `last_seen_at` only when `refresh_last_seen` is true (and at most once per
    /// minute).
    pub async fn authenticate_admin_session(
        &self,
        token_hash: String,
        refresh_last_seen: bool,
    ) -> Result<Option<AdminSession>, DbError> {
        self.call(move |conn| {
            authenticate_admin_session(
                conn,
                &token_hash,
                &crate::time::unix_now_secs,
                refresh_last_seen,
            )
        })
        .await
    }

    /// Deletes an admin session by SHA-256 `token_hash` and sweeps expired sessions.
    pub async fn delete_admin_session(&self, token_hash: String) -> Result<bool, DbError> {
        self.call(move |conn| delete_admin_session(conn, &token_hash, &crate::time::unix_now_secs))
            .await
    }

    /// Lists channel requests newest first for the admin API (without preimages).
    pub async fn list_admin_requests(
        &self,
        state: Option<RequestState>,
        pubkey: Option<String>,
        before_id: Option<i64>,
        limit: usize,
    ) -> Result<AdminRequestsPage, DbError> {
        self.call(move |conn| list_admin_requests(conn, state, pubkey.as_deref(), before_id, limit))
            .await
    }

    /// Loads one request by id with its HTLC parts, open attempts, and admin actions
    /// (without preimage).
    pub async fn get_admin_request_detail(
        &self,
        request_id: i64,
        max_htlcs: usize,
        max_attempts: usize,
        max_actions: usize,
    ) -> Result<Option<AdminRequestDetail>, DbError> {
        self.call(move |conn| {
            get_admin_request_detail(conn, request_id, max_htlcs, max_attempts, max_actions)
        })
        .await
    }

    /// Lists recorded admin actions newest first for the admin API.
    pub async fn list_admin_actions(
        &self,
        before_id: Option<i64>,
        limit: usize,
    ) -> Result<AdminActionsPage, DbError> {
        self.call(move |conn| list_admin_actions(conn, before_id, limit))
            .await
    }

    /// Reads the wallet and the open attempts of a request before a refund is recorded.
    pub async fn load_refund_precheck(
        &self,
        request_id: i64,
    ) -> Result<Option<RefundPrecheck>, DbError> {
        self.call(move |conn| load_refund_precheck(conn, request_id))
            .await
    }

    /// Reads the persisted runtime channel-opening pause flag (`runtime_setting`).
    pub async fn is_channel_opening_paused(&self) -> Result<bool, DbError> {
        self.call(|conn| is_channel_opening_paused(conn)).await
    }

    /// Lists channel open attempts newest first for the admin API.
    pub async fn list_admin_open_attempts(
        &self,
        state: Option<OpenAttemptState>,
        cursor: Option<OpenAttemptCursor>,
        limit: usize,
    ) -> Result<AdminOpenAttemptsPage, DbError> {
        self.call(move |conn| list_admin_open_attempts(conn, state, cursor.as_ref(), limit))
            .await
    }

    /// Loads one open attempt by id.
    pub async fn get_channel_open_attempt(
        &self,
        attempt_id: String,
    ) -> Result<Option<ChannelOpenAttempt>, DbError> {
        self.call(move |conn| get_channel_open_attempt(conn, &attempt_id))
            .await
    }

    /// Loads one open attempt with its request state and admin-acknowledged channels.
    pub async fn load_open_attempt_context(
        &self,
        attempt_id: String,
    ) -> Result<Option<AdminOpenAttemptContext>, DbError> {
        self.call(move |conn| load_open_attempt_context(conn, &attempt_id))
            .await
    }

    /// Returns the set of channel points acknowledged by an admin for `attempt_id`.
    pub async fn list_attempt_acknowledged_channel_points(
        &self,
        attempt_id: String,
    ) -> Result<HashSet<String>, DbError> {
        self.call(move |conn| list_attempt_acknowledged_channel_points(conn, &attempt_id))
            .await
    }

    /// Returns true iff `channel_point` is stored on any open attempt other than
    /// `exclude_attempt_id`.
    pub async fn is_channel_point_stored_on_other_attempt(
        &self,
        exclude_attempt_id: String,
        channel_point: String,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            is_channel_point_stored_on_other_attempt(conn, &exclude_attempt_id, &channel_point)
        })
        .await
    }

    /// Returns `Some(request_id)` if `channel_point` is stored on another attempt or request.
    pub async fn find_channel_point_recorded_elsewhere(
        &self,
        exclude_attempt_id: String,
        exclude_request_id: i64,
        channel_point: String,
    ) -> Result<Option<i64>, DbError> {
        self.call(move |conn| {
            find_channel_point_recorded_elsewhere(
                conn,
                &exclude_attempt_id,
                exclude_request_id,
                &channel_point,
            )
        })
        .await
    }

    /// Maps each channel point in `channel_points` that is stored on another attempt or
    /// request to that row's `request_id`.
    pub async fn find_channel_points_recorded_elsewhere(
        &self,
        exclude_attempt_id: String,
        exclude_request_id: i64,
        channel_points: Vec<String>,
    ) -> Result<HashMap<String, i64>, DbError> {
        self.call(move |conn| {
            find_channel_points_recorded_elsewhere(
                conn,
                &exclude_attempt_id,
                exclude_request_id,
                &channel_points,
            )
        })
        .await
    }

    /// Loads one channel request by id (without `preimage`).
    pub async fn get_admin_request(
        &self,
        request_id: i64,
    ) -> Result<Option<AdminChannelRequest>, DbError> {
        self.call(move |conn| get_admin_request(conn, request_id))
            .await
    }

    /// Computes overview counts and owed receive-push totals for the admin dashboard.
    pub async fn get_admin_overview(&self) -> Result<AdminOverview, DbError> {
        self.call(|conn| get_admin_overview(conn)).await
    }

    /// Computes daily request-creation and channel-open counts over the last `days` UTC days.
    pub async fn get_admin_daily_stats(&self, days: u32) -> Result<AdminDailyStats, DbError> {
        self.call(move |conn| get_admin_daily_stats(conn, days, crate::time::unix_now_secs()))
            .await
    }
}

/// Takes an exclusive lock on `<path>.lock`, held until the database is closed.
///
/// Two Dunder processes on one database would each run a payment worker, and the checks
/// one makes while a payment is held (one paid request per wallet, enough balance for
/// everything already committed) would not see what the other is about to decide.
fn lock_database(path: &Path) -> Result<fs::File, DbError> {
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);

    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&lock_path).map_err(|source| DbError::Io {
        path: lock_path.clone(),
        source,
    })?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(DbError::InUse {
            path: path.to_path_buf(),
        }),
        Err(fs::TryLockError::Error(source)) => Err(DbError::Io {
            path: lock_path,
            source,
        }),
    }
}

fn prepare_database_file(path: &Path) -> Result<(), DbError> {
    let abs_path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    match opts.open(path) {
        Ok(_file) => {
            log::warn!("created new database file at {}", abs_path.display());
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            #[cfg(unix)]
            {
                let meta = fs::metadata(path).map_err(|source| DbError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
                tighten_file_permissions(path, &abs_path, &meta)?;
                for suffix in ["-wal", "-shm"] {
                    let mut sidecar = path.as_os_str().to_os_string();
                    sidecar.push(suffix);
                    let sidecar_path = PathBuf::from(sidecar);
                    match fs::metadata(&sidecar_path) {
                        Ok(sidecar_meta) => {
                            let abs_sidecar = std::path::absolute(&sidecar_path)
                                .unwrap_or_else(|_| sidecar_path.clone());
                            tighten_file_permissions(&sidecar_path, &abs_sidecar, &sidecar_meta)?;
                        }
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(source) => {
                            return Err(DbError::Io {
                                path: sidecar_path,
                                source,
                            });
                        }
                    }
                }
            }
            Ok(())
        }
        Err(source) => Err(DbError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

#[cfg(unix)]
fn tighten_file_permissions(
    path: &Path,
    display_path: &Path,
    metadata: &fs::Metadata,
) -> Result<(), DbError> {
    use std::os::unix::fs::PermissionsExt;

    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        log::warn!(
            "database file {} had permissions {:04o}; tightening to 0600",
            display_path.display(),
            mode
        );
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|source| {
            DbError::Io {
                path: path.to_path_buf(),
                source,
            }
        })?;
    }
    Ok(())
}

fn configure_and_migrate(conn: &mut Connection) -> Result<(), DbError> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.execute_batch(
        // recursive_triggers: without it, the row deletions done by `INSERT OR REPLACE`
        // would bypass the triggers that forbid deleting money records.
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;
         PRAGMA recursive_triggers = ON;",
    )?;
    migrations::apply_all(conn)?;
    Ok(())
}

pub fn schema_version(conn: &Connection) -> Result<i64, DbError> {
    migrations::current_version(conn)
}

#[derive(Clone, PartialEq, Eq)]
pub struct NewChannelRequest {
    pub kind: RequestKind,
    pub pubkey: String,
    pub payment_hash: String,
    pub preimage: Preimage,
    pub invoice: Option<String>,
    pub lnd_add_index: Option<u64>,
    pub invoice_amount_msat: i64,
    pub fee_msat: i64,
    pub capacity_sat: i64,
    pub push_sat: i64,
    pub created_at: i64,
    pub expires_at: i64,
}

impl fmt::Debug for NewChannelRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewChannelRequest")
            .field("kind", &self.kind)
            .field("pubkey", &self.pubkey)
            .field("payment_hash", &self.payment_hash)
            .field("preimage", &self.preimage)
            .field("invoice_present", &self.invoice.is_some())
            .field("lnd_add_index", &self.lnd_add_index)
            .field("invoice_amount_msat", &self.invoice_amount_msat)
            .field("fee_msat", &self.fee_msat)
            .field("capacity_sat", &self.capacity_sat)
            .field("push_sat", &self.push_sat)
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Stored `channel_request` row without its secret preimage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelRequest {
    pub id: i64,
    pub kind: RequestKind,
    pub pubkey: String,
    pub payment_hash: String,
    pub invoice: Option<String>,
    pub lnd_add_index: Option<u64>,
    pub invoice_amount_msat: i64,
    pub fee_msat: i64,
    pub capacity_sat: i64,
    pub push_sat: i64,
    pub state: RequestState,
    pub amount_paid_msat: Option<i64>,
    pub created_at: i64,
    pub expires_at: i64,
}

/// HTLC part to insert when a request moves from `settling` to `settled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewRequestHtlc {
    pub chan_id: u64,
    pub htlc_index: u64,
    pub amount_msat: i64,
    pub expiry_height: u32,
}

/// Stored `request_htlc` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestHtlc {
    pub request_id: i64,
    pub chan_id: u64,
    pub htlc_index: u64,
    pub amount_msat: i64,
    pub expiry_height: u32,
    pub resolution: HtlcResolution,
}

/// Final resolution to record on a `pending` `request_htlc` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HtlcResolutionUpdate {
    pub chan_id: u64,
    pub htlc_index: u64,
    pub resolution: HtlcResolution,
    /// True if lnd resolved the part in the channel, false if on-chain.
    pub offchain: bool,
}

/// Result of applying final HTLC resolutions to a `settled` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyResolutionsOutcome {
    pub updated_parts: usize,
    pub moved_to_review: bool,
    pub no_part_pending: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertRequestOutcome {
    Inserted { id: i64, expires_at: i64 },
    TooManyUnpaidRequests,
    IncompletePaidRequest,
}

/// Non-secret summary of a wallet's channel request (returned by `check-status`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletRequestSummary {
    pub payment_hash: String,
    pub kind: RequestKind,
    pub state: RequestState,
    pub invoice_amount_msat: i64,
    pub fee_msat: i64,
    pub capacity_sat: i64,
    pub push_sat: i64,
    pub channel_point: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    pub payment_request: Option<String>,
}

/// Inserts a new request in the `registered` state, with the request's own `created_at`
/// and `expires_at`, and returns its row id.
///
/// For tests only. Requests from the wallet API go through
/// [`insert_channel_request_with_cap`], which stamps both times itself.
#[cfg(test)]
pub(crate) fn insert_channel_request(
    conn: &Connection,
    req: &NewChannelRequest,
) -> Result<i64, DbError> {
    insert_channel_request_at(conn, req, req.created_at, req.expires_at)
}

/// Inserts `req` with the given times in place of its own `created_at` and `expires_at`.
fn insert_channel_request_at(
    conn: &Connection,
    req: &NewChannelRequest,
    created_at: i64,
    expires_at: i64,
) -> Result<i64, DbError> {
    let preimage_hex = req.preimage.to_hex();
    let lnd_add_index = req
        .lnd_add_index
        .map(|idx| {
            i64::try_from(idx)
                .map_err(|_| DbError::CorruptData(format!("lnd_add_index {idx} exceeds i64::MAX")))
        })
        .transpose()?;
    conn.execute(
        "INSERT INTO channel_request (
            kind, pubkey, payment_hash, preimage, invoice, lnd_add_index,
            invoice_amount_msat, fee_msat, capacity_sat, push_sat,
            state, created_at, expires_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?12)",
        params![
            req.kind.as_str(),
            req.pubkey,
            req.payment_hash,
            preimage_hex,
            req.invoice,
            lnd_add_index,
            req.invoice_amount_msat,
            req.fee_msat,
            req.capacity_sat,
            req.push_sat,
            RequestState::Registered.as_str(),
            created_at,
            expires_at,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Atomically enforces per-wallet caps (`max_unpaid_requests` and no in-flight paid request)
/// and inserts a new `registered` row inside a `BEGIN IMMEDIATE` transaction.
///
/// A `registered` row counts toward `max_unpaid_requests` while `expires_at + expiry_grace_secs > now`
/// (equivalently `expires_at > now - expiry_grace_secs`), covering the window where lnd's invoice
/// may still be payable after the pre-call `expires_at` estimate.
///
/// `req.created_at` and `req.expires_at` are ignored. Both are stamped from `clock` once the
/// write transaction is held: `created_at = now`, `expires_at = now + expiry_secs`. Waiting
/// for the connection or for another writer therefore happens before the stamp, and only the
/// commit and the lnd call lie between `expires_at` and the moment lnd creates the invoice.
/// The grace period allows for those.
pub fn insert_channel_request_with_cap(
    conn: &mut Connection,
    req: &NewChannelRequest,
    clock: &dyn Fn() -> i64,
    expiry_secs: i64,
    max_unpaid_requests: u32,
    expiry_grace_secs: u64,
) -> Result<InsertRequestOutcome, DbError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = clock();
    let expires_at = now
        .checked_add(expiry_secs)
        .ok_or_else(|| DbError::CorruptData("expires_at overflows".to_string()))?;

    if has_incomplete_paid_request(&tx, &req.pubkey, None)? {
        return Ok(InsertRequestOutcome::IncompletePaidRequest);
    }

    let grace_i64 = i64::try_from(expiry_grace_secs).unwrap_or(i64::MAX);
    let cutoff = now.saturating_sub(grace_i64);
    let unpaid_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM channel_request
         WHERE pubkey = ?1 AND state = 'registered' AND expires_at > ?2",
        params![req.pubkey, cutoff],
        |row| row.get(0),
    )?;
    if unpaid_count >= i64::from(max_unpaid_requests) {
        return Ok(InsertRequestOutcome::TooManyUnpaidRequests);
    }

    let id = insert_channel_request_at(&tx, req, now, expires_at)?;
    tx.commit()?;
    Ok(InsertRequestOutcome::Inserted { id, expires_at })
}

/// Records the BOLT11 invoice and lnd add index on a request row once.
///
/// Returns `true` if the row now holds exactly these values, whether this call stored them
/// or an earlier one did: the HTTP handler and the payment worker can both learn of a new
/// invoice and store it, in either order. Returns `false` if the row does not exist or
/// holds a different invoice.
pub fn set_request_invoice(
    conn: &Connection,
    request_id: i64,
    invoice: &str,
    lnd_add_index: u64,
    now: i64,
) -> Result<bool, DbError> {
    if lnd_add_index == 0 {
        return Err(DbError::CorruptData(
            "lnd_add_index must be greater than zero".to_string(),
        ));
    }
    let add_index_i64 = i64::try_from(lnd_add_index).map_err(|_| {
        DbError::CorruptData(format!("lnd_add_index {lnd_add_index} exceeds i64::MAX"))
    })?;
    let updated = conn.execute(
        "UPDATE channel_request
         SET invoice = ?1, lnd_add_index = ?2, updated_at = ?3
         WHERE id = ?4 AND invoice IS NULL AND lnd_add_index IS NULL",
        params![invoice, add_index_i64, now, request_id],
    )?;
    if updated == 1 {
        return Ok(true);
    }
    let already_stored: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM channel_request
             WHERE id = ?1 AND invoice = ?2 AND lnd_add_index = ?3",
            params![request_id, invoice, add_index_i64],
            |row| row.get(0),
        )
        .optional()?;
    Ok(already_stored.is_some())
}

fn decode_channel_request_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<ChannelRequest, DbError>> {
    let id: i64 = row.get(0)?;
    let kind_str: String = row.get(1)?;
    let pubkey: String = row.get(2)?;
    let payment_hash: String = row.get(3)?;
    let invoice: Option<String> = row.get(4)?;
    let lnd_add_index_raw: Option<i64> = row.get(5)?;
    let invoice_amount_msat: i64 = row.get(6)?;
    let fee_msat: i64 = row.get(7)?;
    let capacity_sat: i64 = row.get(8)?;
    let push_sat: i64 = row.get(9)?;
    let state_str: String = row.get(10)?;
    let amount_paid_msat: Option<i64> = row.get(11)?;
    let created_at: i64 = row.get(12)?;
    let expires_at: i64 = row.get(13)?;

    let parsed = (|| -> Result<ChannelRequest, DbError> {
        let kind = RequestKind::parse(&kind_str)
            .ok_or_else(|| DbError::CorruptData(format!("unknown request kind {kind_str:?}")))?;
        let state = RequestState::parse(&state_str)
            .ok_or_else(|| DbError::CorruptData(format!("unknown request state {state_str:?}")))?;
        let lnd_add_index = lnd_add_index_raw
            .map(|v| {
                u64::try_from(v).map_err(|_| {
                    DbError::CorruptData(format!("negative lnd_add_index {v} on request {id}"))
                })
            })
            .transpose()?;
        Ok(ChannelRequest {
            id,
            kind,
            pubkey,
            payment_hash,
            invoice,
            lnd_add_index,
            invoice_amount_msat,
            fee_msat,
            capacity_sat,
            push_sat,
            state,
            amount_paid_msat,
            created_at,
            expires_at,
        })
    })();

    Ok(parsed)
}

/// Reads a single `channel_request` row by id without its payment preimage.
pub fn get_channel_request(
    conn: &Connection,
    request_id: i64,
) -> Result<Option<ChannelRequest>, DbError> {
    let row = conn
        .query_row(
            "SELECT id, kind, pubkey, payment_hash, invoice, lnd_add_index,
                    invoice_amount_msat, fee_msat, capacity_sat, push_sat,
                    state, amount_paid_msat, created_at, expires_at
             FROM channel_request
             WHERE id = ?1",
            params![request_id],
            decode_channel_request_row,
        )
        .optional()?;
    row.transpose()
}

/// Lists all requests that need attention during a payment-handling pass: `registered`
/// and `settling` rows, and `settled` or `review` rows that still have a `pending` HTLC
/// part. Ordered by `id ASC` so older requests advance first.
pub fn list_active_payment_requests(conn: &Connection) -> Result<Vec<ChannelRequest>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, pubkey, payment_hash, invoice, lnd_add_index,
                invoice_amount_msat, fee_msat, capacity_sat, push_sat,
                state, amount_paid_msat, created_at, expires_at
         FROM channel_request
         WHERE state IN ('registered', 'settling')
            OR (
                state IN ('settled', 'review')
                AND EXISTS (
                    SELECT 1 FROM request_htlc h
                    WHERE h.request_id = channel_request.id
                      AND h.resolution = 'pending'
                )
            )
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], decode_channel_request_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

/// Lists all recorded HTLC parts for `request_id`.
pub fn list_request_htlcs(conn: &Connection, request_id: i64) -> Result<Vec<RequestHtlc>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT request_id, chan_id, htlc_index, amount_msat, expiry_height, resolution
         FROM request_htlc
         WHERE request_id = ?1
         ORDER BY chan_id ASC, htlc_index ASC",
    )?;
    let rows = stmt.query_map(params![request_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, String>(5)?,
        ))
    })?;

    let mut out = Vec::new();
    for row in rows {
        let (req_id, chan_id_str, htlc_index_str, amount_msat, expiry_height_i64, res_str) = row?;
        let chan_id = chan_id_str.parse::<u64>().map_err(|_| {
            DbError::CorruptData(format!(
                "invalid chan_id {chan_id_str:?} on request {req_id}"
            ))
        })?;
        let htlc_index = htlc_index_str.parse::<u64>().map_err(|_| {
            DbError::CorruptData(format!(
                "invalid htlc_index {htlc_index_str:?} on request {req_id}"
            ))
        })?;
        let expiry_height = u32::try_from(expiry_height_i64).map_err(|_| {
            DbError::CorruptData(format!(
                "invalid expiry_height {expiry_height_i64} on request {req_id}"
            ))
        })?;
        let resolution = HtlcResolution::parse(&res_str).ok_or_else(|| {
            DbError::CorruptData(format!(
                "unknown request_htlc resolution {res_str:?} on request {req_id}"
            ))
        })?;
        out.push(RequestHtlc {
            request_id: req_id,
            chan_id,
            htlc_index,
            amount_msat,
            expiry_height,
            resolution,
        });
    }
    Ok(out)
}

/// Result of attempting to record the `registered -> settling` decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginSettlingOutcome {
    Moved,
    NotMoved,
    Paused,
}

/// Reads the payment preimage for `request_id`, returning `None` unless the row is in
/// `settling` and `runtime_setting.channel_opening_paused = 0`.
pub fn get_settling_preimage(
    conn: &Connection,
    request_id: i64,
) -> Result<Option<Preimage>, DbError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT preimage
             FROM channel_request
             WHERE id = ?1
               AND state = 'settling'
               AND EXISTS (
                   SELECT 1 FROM runtime_setting
                   WHERE id = 1 AND channel_opening_paused = 0
               )",
            params![request_id],
            |row| row.get(0),
        )
        .optional()?;
    raw.map(|hex_str| {
        Preimage::from_hex(&hex_str).ok_or_else(|| {
            DbError::CorruptData(format!("corrupt preimage hex on request {request_id}"))
        })
    })
    .transpose()
}

/// Atomically records `registered -> settling` inside `BEGIN IMMEDIATE` unless runtime
/// channel opening is paused (`BeginSettlingOutcome::Paused`).
///
/// This is the decision to settle a held payment, so it is not stored once a pause has
/// committed. What keeps money from being taken while paused is the preimage read
/// ([`get_settling_preimage`]), which the database gates itself. The plain transition stays
/// open while paused for the one other caller: recording a payment that lnd shows as
/// settled already.
pub fn begin_settling_request(
    conn: &mut Connection,
    request_id: i64,
    now: i64,
) -> Result<BeginSettlingOutcome, DbError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if is_channel_opening_paused(&tx)? {
        return Ok(BeginSettlingOutcome::Paused);
    }
    let moved = transition_request_state(
        &tx,
        request_id,
        RequestState::Registered,
        RequestState::Settling,
        &TransitionDetails {
            now,
            ..Default::default()
        },
    )?;
    tx.commit()?;
    if moved {
        Ok(BeginSettlingOutcome::Moved)
    } else {
        Ok(BeginSettlingOutcome::NotMoved)
    }
}

/// Atomically moves `request_id` from `settling` to `settled`, inserts every settled HTLC
/// part with resolution `pending`, and records the sum of those parts as `amount_paid_msat`,
/// inside one `BEGIN IMMEDIATE` transaction.
///
/// The paid amount is the sum of the parts stored here and nothing else, so what the row
/// says was paid is always backed by parts whose finality is then checked. The table's
/// CHECK refuses a sum below the invoice amount.
///
/// Returns `Ok(false)` if the row is no longer in `settling` (stale CAS). Returns an error
/// without committing if `htlcs` is empty or any constraint/insert fails.
pub fn settle_request_with_htlcs(
    conn: &mut Connection,
    request_id: i64,
    htlcs: &[NewRequestHtlc],
    now: i64,
) -> Result<bool, DbError> {
    if htlcs.is_empty() {
        return Err(DbError::MissingTransitionField {
            to: RequestState::Settled,
            field: "htlcs",
        });
    }
    let mut amount_paid_msat: i64 = 0;
    for htlc in htlcs {
        amount_paid_msat = (htlc.amount_msat >= 0)
            .then(|| amount_paid_msat.checked_add(htlc.amount_msat))
            .flatten()
            .ok_or_else(|| {
                DbError::CorruptData(format!(
                    "HTLC part amounts of request {request_id} are negative or overflow"
                ))
            })?;
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let details = TransitionDetails {
        amount_paid_msat: Some(amount_paid_msat),
        now,
        ..Default::default()
    };
    let moved = transition_request_state(
        &tx,
        request_id,
        RequestState::Settling,
        RequestState::Settled,
        &details,
    )?;
    if !moved {
        return Ok(false);
    }

    {
        let mut stmt = tx.prepare(
            "INSERT INTO request_htlc (
                request_id, chan_id, htlc_index, amount_msat, expiry_height, resolution
            ) VALUES (?1, ?2, ?3, ?4, ?5, 'pending')",
        )?;
        for htlc in htlcs {
            stmt.execute(params![
                request_id,
                htlc.chan_id.to_string(),
                htlc.htlc_index.to_string(),
                htlc.amount_msat,
                i64::from(htlc.expiry_height),
            ])?;
        }
    }

    tx.commit()?;
    Ok(true)
}

/// Atomically records final HTLC resolutions (`pending -> settled` or `pending -> failed`)
/// for a `settled` or `review` request, and moves a `settled` request to `review` if a part
/// recorded by this call failed or was resolved on-chain.
///
/// A part settled on-chain is not trusted as final: lnd records it when the claim
/// confirms, and a reorg could still replace the claim with the payer's timeout. An admin
/// checks it and decides. Only parts recorded by this call count, so a request an admin
/// has returned from `review` to `settled` is not sent back by its old parts.
pub fn apply_htlc_resolutions(
    conn: &mut Connection,
    request_id: i64,
    updates: &[HtlcResolutionUpdate],
    now: i64,
) -> Result<ApplyResolutionsOutcome, DbError> {
    for upd in updates {
        if !HtlcResolution::Pending.can_transition_to(upd.resolution) {
            return Err(DbError::CorruptData(format!(
                "disallowed request_htlc resolution target: {}",
                upd.resolution
            )));
        }
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut updated_parts = 0usize;
    let mut needs_review = false;
    {
        let mut stmt = tx.prepare(
            "UPDATE request_htlc
             SET resolution = ?1, offchain = ?2
             WHERE request_id = ?3
               AND chan_id = ?4
               AND htlc_index = ?5
               AND resolution = 'pending'",
        )?;
        for upd in updates {
            let n = stmt.execute(params![
                upd.resolution.as_str(),
                i64::from(upd.offchain),
                request_id,
                upd.chan_id.to_string(),
                upd.htlc_index.to_string(),
            ])?;
            updated_parts += n;
            if n > 0 && (upd.resolution == HtlcResolution::Failed || !upd.offchain) {
                needs_review = true;
            }
        }
    }

    let pending_parts: i64 = tx.query_row(
        "SELECT COUNT(*) FROM request_htlc WHERE request_id = ?1 AND resolution = 'pending'",
        params![request_id],
        |row| row.get(0),
    )?;

    let moved_to_review = if needs_review {
        transition_request_state(
            &tx,
            request_id,
            RequestState::Settled,
            RequestState::Review,
            &TransitionDetails {
                note: Some("an HTLC part failed or was resolved on-chain".to_string()),
                now,
                ..Default::default()
            },
        )?
    } else {
        false
    };

    tx.commit()?;
    Ok(ApplyResolutionsOutcome {
        updated_parts,
        moved_to_review,
        no_part_pending: pending_parts == 0,
    })
}

/// Returns a wallet's own channel requests, newest first, up to `limit` rows.
/// Never queries or returns the payment preimage.
pub fn list_wallet_requests(
    conn: &Connection,
    pubkey: &str,
    limit: usize,
) -> Result<Vec<WalletRequestSummary>, DbError> {
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(
        "SELECT payment_hash, kind, state, invoice_amount_msat, fee_msat,
                capacity_sat, push_sat, channel_point, created_at, expires_at, invoice
         FROM channel_request
         WHERE pubkey = ?1
         ORDER BY created_at DESC, id DESC
         LIMIT ?2",
    )?;

    let rows = stmt.query_map(params![pubkey, limit_i64], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, i64>(8)?,
            row.get::<_, i64>(9)?,
            row.get::<_, Option<String>>(10)?,
        ))
    })?;

    let mut out = Vec::new();
    for row in rows {
        let (
            payment_hash,
            kind_str,
            state_str,
            invoice_amount_msat,
            fee_msat,
            capacity_sat,
            push_sat,
            channel_point,
            created_at,
            expires_at,
            payment_request,
        ) = row?;

        let kind = RequestKind::parse(&kind_str)
            .ok_or_else(|| DbError::CorruptData(format!("unknown request kind {kind_str:?}")))?;
        let state = RequestState::parse(&state_str)
            .ok_or_else(|| DbError::CorruptData(format!("unknown request state {state_str:?}")))?;

        out.push(WalletRequestSummary {
            payment_hash,
            kind,
            state,
            invoice_amount_msat,
            fee_msat,
            capacity_sat,
            push_sat,
            channel_point,
            created_at,
            expires_at,
            payment_request,
        });
    }
    Ok(out)
}

/// Aggregate capacity and count of unopened requests that still reserve on-chain funds
/// (`settling`, `settled`, and `review`, since a `review` request can return to `settled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommittedRequests {
    pub capacity_sat: u64,
    pub count: u64,
}

/// Sums `capacity_sat` and counts all requests currently in `settling`, `settled`, or `review`,
/// optionally excluding `exclude_request_id`.
pub fn committed_requests(
    conn: &Connection,
    exclude_request_id: Option<i64>,
) -> Result<CommittedRequests, DbError> {
    let (total_capacity, count): (i64, i64) = match exclude_request_id {
        Some(exclude_id) => conn.query_row(
            "SELECT COALESCE(SUM(capacity_sat), 0), COUNT(*) FROM channel_request
             WHERE state IN ('settling', 'settled', 'review') AND id != ?1",
            params![exclude_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?,
        None => conn.query_row(
            "SELECT COALESCE(SUM(capacity_sat), 0), COUNT(*) FROM channel_request
             WHERE state IN ('settling', 'settled', 'review')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?,
    };

    let capacity_sat = u64::try_from(total_capacity).map_err(|_| {
        DbError::CorruptData(format!("negative committed capacity sum: {total_capacity}"))
    })?;
    let count = u64::try_from(count)
        .map_err(|_| DbError::CorruptData(format!("negative committed request count: {count}")))?;

    Ok(CommittedRequests {
        capacity_sat,
        count,
    })
}

/// Returns true if `pubkey` has any request in `settling`, `settled`, or `review`,
/// optionally excluding `exclude_request_id`.
pub fn has_incomplete_paid_request(
    conn: &Connection,
    pubkey: &str,
    exclude_request_id: Option<i64>,
) -> Result<bool, DbError> {
    let found: Option<i64> = match exclude_request_id {
        Some(exclude_id) => conn
            .query_row(
                "SELECT 1 FROM channel_request
                 WHERE pubkey = ?1
                   AND state IN ('settling', 'settled', 'review')
                   AND id != ?2
                 LIMIT 1",
                params![pubkey, exclude_id],
                |row| row.get(0),
            )
            .optional()?,
        None => conn
            .query_row(
                "SELECT 1 FROM channel_request
                 WHERE pubkey = ?1
                   AND state IN ('settling', 'settled', 'review')
                 LIMIT 1",
                params![pubkey],
                |row| row.get(0),
            )
            .optional()?,
    };
    Ok(found.is_some())
}

#[derive(Debug, Clone, Default)]
pub struct TransitionDetails {
    pub amount_paid_msat: Option<i64>,
    pub channel_point: Option<String>,
    pub note: Option<String>,
    pub now: i64,
}

/// Atomically transitions a `channel_request` row from `from` to `to` using compare-and-swap.
///
/// Returns:
/// - `Err(DbError::InvalidTransition)` if the move is forbidden by `RequestState::can_transition_to`.
/// - `Ok(true)` if the row existed in state `from` and was updated to `to`.
/// - `Ok(false)` if the row did not exist or was no longer in state `from` (stale CAS).
pub fn transition_request_state(
    conn: &Connection,
    request_id: i64,
    from: RequestState,
    to: RequestState,
    details: &TransitionDetails,
) -> Result<bool, DbError> {
    if !from.is_move_ever_allowed(to) {
        return Err(DbError::InvalidTransition {
            from,
            to,
            kind: None,
        });
    }

    let kind_str: Option<String> = conn
        .query_row(
            "SELECT kind FROM channel_request WHERE id = ?1",
            params![request_id],
            |row| row.get(0),
        )
        .optional()?;

    let Some(kind_str) = kind_str else {
        return Ok(false);
    };
    let kind = RequestKind::parse(&kind_str)
        .ok_or_else(|| DbError::CorruptData(format!("unknown request kind {kind_str:?}")))?;

    if !from.can_transition_to(to, kind) {
        return Err(DbError::InvalidTransition {
            from,
            to,
            kind: Some(kind),
        });
    }

    if from == RequestState::Settling
        && to == RequestState::Settled
        && details.amount_paid_msat.is_none()
    {
        return Err(DbError::MissingTransitionField {
            to,
            field: "amount_paid_msat",
        });
    }
    if to == RequestState::Opened
        && details
            .channel_point
            .as_deref()
            .is_none_or(|cp| cp.trim().is_empty())
    {
        return Err(DbError::MissingTransitionField {
            to,
            field: "channel_point",
        });
    }

    let settled_at = (to == RequestState::Settled).then_some(details.now);
    let opened_at = (to == RequestState::Opened).then_some(details.now);

    let updated = conn.execute(
        "UPDATE channel_request
         SET state = ?1,
             amount_paid_msat = COALESCE(?2, amount_paid_msat),
             channel_point = COALESCE(?3, channel_point),
             note = COALESCE(?4, note),
             settled_at = COALESCE(settled_at, ?5),
             opened_at = COALESCE(opened_at, ?6),
             updated_at = ?7
         WHERE id = ?8 AND state = ?9",
        params![
            to.as_str(),
            details.amount_paid_msat,
            details.channel_point,
            details.note,
            settled_at,
            opened_at,
            details.now,
            request_id,
            from.as_str(),
        ],
    )?;

    Ok(updated == 1)
}

#[derive(Debug, Clone)]
pub struct NewChannelOpenAttempt {
    pub id: String,
    pub request_id: i64,
    pub pubkey: String,
    pub capacity_sat: i64,
    pub push_sat: i64,
    pub zero_conf: bool,
    pub taproot: bool,
    pub baseline_open_channel_points: String,
    pub baseline_closed_channel_points: String,
    pub created_at: i64,
}

/// Stored `channel_open_attempt` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelOpenAttempt {
    pub id: String,
    pub request_id: i64,
    pub pubkey: String,
    pub state: OpenAttemptState,
    pub capacity_sat: i64,
    pub push_sat: i64,
    pub zero_conf: bool,
    pub taproot: bool,
    pub baseline_open_channel_points: String,
    pub baseline_closed_channel_points: String,
    pub channel_point: Option<String>,
    pub failure_kind: Option<FailureKind>,
    pub error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Count and latest timestamp of a wallet's sent-then-cancelled open attempts within the lookback window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecentFailedAttempts {
    pub count: u64,
    pub latest_updated_at: Option<i64>,
}

/// Database view of a wallet's paid request with no channel yet (`settled` or `review`;
/// a wallet has at most one), used by `POST /api/v1/claim`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletOwedState {
    pub request: ChannelRequest,
    pub has_parts: bool,
    pub has_pending_parts: bool,
    /// State of the request's active attempt (`reserved`, `sent` or `unknown`), if any.
    pub active_attempt_state: Option<OpenAttemptState>,
    pub recent_failed: RecentFailedAttempts,
}

/// Inserts a new open attempt in the `reserved` state.
pub fn insert_channel_open_attempt(
    conn: &Connection,
    attempt: &NewChannelOpenAttempt,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO channel_open_attempt (
            id, request_id, pubkey, state, capacity_sat, push_sat,
            zero_conf, taproot,
            baseline_open_channel_points, baseline_closed_channel_points,
            created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
        params![
            attempt.id,
            attempt.request_id,
            attempt.pubkey,
            OpenAttemptState::Reserved.as_str(),
            attempt.capacity_sat,
            attempt.push_sat,
            i64::from(attempt.zero_conf),
            i64::from(attempt.taproot),
            attempt.baseline_open_channel_points,
            attempt.baseline_closed_channel_points,
            attempt.created_at,
        ],
    )?;
    Ok(())
}

fn decode_open_attempt_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<ChannelOpenAttempt, DbError>> {
    let id: String = row.get(0)?;
    let request_id: i64 = row.get(1)?;
    let pubkey: String = row.get(2)?;
    let state_str: String = row.get(3)?;
    let capacity_sat: i64 = row.get(4)?;
    let push_sat: i64 = row.get(5)?;
    let zero_conf_raw: i64 = row.get(6)?;
    let taproot_raw: i64 = row.get(7)?;
    let baseline_open_channel_points: String = row.get(8)?;
    let baseline_closed_channel_points: String = row.get(9)?;
    let channel_point: Option<String> = row.get(10)?;
    let failure_kind_str: Option<String> = row.get(11)?;
    let error: Option<String> = row.get(12)?;
    let created_at: i64 = row.get(13)?;
    let updated_at: i64 = row.get(14)?;

    let parsed = (|| -> Result<ChannelOpenAttempt, DbError> {
        let state = OpenAttemptState::parse(&state_str).ok_or_else(|| {
            DbError::CorruptData(format!("unknown open attempt state {state_str:?}"))
        })?;
        let failure_kind = failure_kind_str
            .as_deref()
            .map(|raw| {
                FailureKind::parse(raw)
                    .ok_or_else(|| DbError::CorruptData(format!("unknown failure_kind {raw:?}")))
            })
            .transpose()?;
        Ok(ChannelOpenAttempt {
            id,
            request_id,
            pubkey,
            state,
            capacity_sat,
            push_sat,
            zero_conf: zero_conf_raw != 0,
            taproot: taproot_raw != 0,
            baseline_open_channel_points,
            baseline_closed_channel_points,
            channel_point,
            failure_kind,
            error,
            created_at,
            updated_at,
        })
    })();

    Ok(parsed)
}

/// Reads a single `channel_open_attempt` row by id.
pub fn get_channel_open_attempt(
    conn: &Connection,
    attempt_id: &str,
) -> Result<Option<ChannelOpenAttempt>, DbError> {
    let row = conn
        .query_row(
            "SELECT id, request_id, pubkey, state, capacity_sat, push_sat,
                    zero_conf, taproot, baseline_open_channel_points,
                    baseline_closed_channel_points, channel_point, failure_kind,
                    error, created_at, updated_at
             FROM channel_open_attempt
             WHERE id = ?1",
            params![attempt_id],
            decode_open_attempt_row,
        )
        .optional()?;
    row.transpose()
}

/// Lists all active channel open attempts (`reserved`, `sent`, `unknown`), oldest first.
pub fn list_active_open_attempts(conn: &Connection) -> Result<Vec<ChannelOpenAttempt>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, request_id, pubkey, state, capacity_sat, push_sat,
                zero_conf, taproot, baseline_open_channel_points,
                baseline_closed_channel_points, channel_point, failure_kind,
                error, created_at, updated_at
         FROM channel_open_attempt
         WHERE state IN ('reserved', 'sent', 'unknown')
         ORDER BY created_at ASC, id ASC",
    )?;
    let rows = stmt.query_map([], decode_open_attempt_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

/// Lists every request eligible to open a channel: `settled`, at least one stored HTLC
/// part, no `pending` part, and no attempt in `reserved`, `sent`, `unknown`, or `opened`.
/// Ordered oldest first (`id ASC`).
pub fn list_openable_requests(conn: &Connection) -> Result<Vec<ChannelRequest>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, pubkey, payment_hash, invoice, lnd_add_index,
                invoice_amount_msat, fee_msat, capacity_sat, push_sat,
                state, amount_paid_msat, created_at, expires_at
         FROM channel_request
         WHERE state = 'settled'
           AND EXISTS (
               SELECT 1 FROM request_htlc h
               WHERE h.request_id = channel_request.id
           )
           AND NOT EXISTS (
               SELECT 1 FROM request_htlc h
               WHERE h.request_id = channel_request.id
                 AND h.resolution = 'pending'
           )
           AND NOT EXISTS (
               SELECT 1 FROM channel_open_attempt a
               WHERE a.request_id = channel_request.id
                 AND a.state IN ('reserved', 'sent', 'unknown', 'opened')
           )
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], decode_channel_request_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

/// Sums `capacity_sat` and counts all active (`reserved`, `sent`, `unknown`) open attempts.
pub fn active_open_attempts_budget(conn: &Connection) -> Result<CommittedRequests, DbError> {
    let (total_capacity, count): (i64, i64) = conn.query_row(
        "SELECT COALESCE(SUM(capacity_sat), 0), COUNT(*)
         FROM channel_open_attempt
         WHERE state IN ('reserved', 'sent', 'unknown')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let capacity_sat = u64::try_from(total_capacity).map_err(|_| {
        DbError::CorruptData(format!(
            "negative active attempt capacity sum: {total_capacity}"
        ))
    })?;
    let count = u64::try_from(count)
        .map_err(|_| DbError::CorruptData(format!("negative active attempt count: {count}")))?;
    Ok(CommittedRequests {
        capacity_sat,
        count,
    })
}

/// Reserves a new `reserved` open attempt inside a `BEGIN IMMEDIATE` transaction and
/// returns the stored row. Triggers enforce request state, finalized payment parts,
/// matching terms, and per-wallet / per-request uniqueness.
pub fn reserve_channel_open_attempt(
    conn: &mut Connection,
    attempt: &NewChannelOpenAttempt,
) -> Result<ChannelOpenAttempt, DbError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    insert_channel_open_attempt(&tx, attempt)?;
    let stored = get_channel_open_attempt(&tx, &attempt.id)?.ok_or_else(|| {
        DbError::CorruptData(format!(
            "newly inserted channel_open_attempt {} missing",
            attempt.id
        ))
    })?;
    tx.commit()?;
    Ok(stored)
}

/// Moves a `reserved` open attempt to `sent` via compare-and-swap.
pub fn mark_open_attempt_sent(
    conn: &Connection,
    attempt_id: &str,
    now: i64,
) -> Result<bool, DbError> {
    let updated = conn.execute(
        "UPDATE channel_open_attempt
         SET state = 'sent', updated_at = ?1
         WHERE id = ?2 AND state = 'reserved'",
        params![now, attempt_id],
    )?;
    Ok(updated == 1)
}

/// Moves a `sent` open attempt to `unknown`, recording `failure_kind` and optional error text.
pub fn mark_open_attempt_unknown(
    conn: &Connection,
    attempt_id: &str,
    failure_kind: FailureKind,
    error: Option<&str>,
    now: i64,
) -> Result<bool, DbError> {
    let updated = conn.execute(
        "UPDATE channel_open_attempt
         SET state = 'unknown',
             failure_kind = ?1,
             error = ?2,
             updated_at = ?3
         WHERE id = ?4 AND state = 'sent'",
        params![failure_kind.as_str(), error, now, attempt_id],
    )?;
    Ok(updated == 1)
}

/// Moves a `reserved` or `unknown` open attempt to `cancelled`. Never cancels directly
/// from `sent`. Keeps `failure_kind` as-is (`NULL` for pre-send cancellations, non-null
/// for sent attempts that went through `unknown`, which drives per-wallet backoff).
pub fn cancel_open_attempt(
    conn: &Connection,
    attempt_id: &str,
    from: OpenAttemptState,
    error: Option<&str>,
    now: i64,
) -> Result<bool, DbError> {
    if !matches!(from, OpenAttemptState::Reserved | OpenAttemptState::Unknown) {
        return Err(DbError::CorruptData(format!(
            "refusing to cancel open attempt {attempt_id} directly from state {from}"
        )));
    }
    let updated = conn.execute(
        "UPDATE channel_open_attempt
         SET state = 'cancelled',
             error = COALESCE(?1, error),
             updated_at = ?2
         WHERE id = ?3 AND state = ?4",
        params![error, now, attempt_id, from.as_str()],
    )?;
    Ok(updated == 1)
}

/// Atomically marks an open attempt (`sent` or `unknown`) and its `settled` request as
/// `opened` with `channel_point` inside a single `BEGIN IMMEDIATE` transaction.
///
/// Either both rows move to `opened` with `channel_point`, or neither does.
pub fn finalize_open_attempt(
    conn: &mut Connection,
    attempt_id: &str,
    request_id: i64,
    from: OpenAttemptState,
    channel_point: &str,
    now: i64,
) -> Result<bool, DbError> {
    if !matches!(from, OpenAttemptState::Sent | OpenAttemptState::Unknown) {
        return Err(DbError::CorruptData(format!(
            "refusing to finalize open attempt {attempt_id} from state {from}"
        )));
    }
    if channel_point.trim().is_empty() {
        return Err(DbError::MissingTransitionField {
            to: RequestState::Opened,
            field: "channel_point",
        });
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let updated = tx.execute(
        "UPDATE channel_open_attempt
         SET state = 'opened', channel_point = ?1, updated_at = ?2
         WHERE id = ?3 AND request_id = ?4 AND state = ?5",
        params![channel_point, now, attempt_id, request_id, from.as_str()],
    )?;
    if updated != 1 {
        return Ok(false);
    }

    let moved = transition_request_state(
        &tx,
        request_id,
        RequestState::Settled,
        RequestState::Opened,
        &TransitionDetails {
            channel_point: Some(channel_point.to_string()),
            now,
            ..Default::default()
        },
    )?;
    if !moved {
        return Err(DbError::CorruptData(format!(
            "cannot finalize attempt {attempt_id}: request {request_id} is not in settled state"
        )));
    }

    tx.commit()?;
    Ok(true)
}

/// Counts a wallet's attempts that were sent and ended `cancelled` (`failure_kind IS NOT NULL`)
/// with `updated_at >= since_secs`, together with the latest `updated_at` among them.
pub fn recent_failed_open_attempts(
    conn: &Connection,
    pubkey: &str,
    since_secs: i64,
) -> Result<RecentFailedAttempts, DbError> {
    let (count_raw, latest_updated_at): (i64, Option<i64>) = conn.query_row(
        "SELECT COUNT(*), MAX(updated_at)
         FROM channel_open_attempt
         WHERE pubkey = ?1
           AND state = 'cancelled'
           AND failure_kind IS NOT NULL
           AND updated_at >= ?2",
        params![pubkey, since_secs],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let count = u64::try_from(count_raw)
        .map_err(|_| DbError::CorruptData(format!("negative failed attempt count: {count_raw}")))?;
    Ok(RecentFailedAttempts {
        count,
        latest_updated_at,
    })
}

/// Reads the wallet's single `settled` request (if any) and the state needed by `POST /api/v1/claim`.
pub fn get_wallet_owed_state(
    conn: &Connection,
    pubkey: &str,
    failed_since_secs: i64,
) -> Result<Option<WalletOwedState>, DbError> {
    let request = conn
        .query_row(
            "SELECT id, kind, pubkey, payment_hash, invoice, lnd_add_index,
                    invoice_amount_msat, fee_msat, capacity_sat, push_sat,
                    state, amount_paid_msat, created_at, expires_at
             FROM channel_request
             WHERE pubkey = ?1 AND state IN ('settled', 'review')
             LIMIT 1",
            params![pubkey],
            decode_channel_request_row,
        )
        .optional()?
        .transpose()?;

    let Some(request) = request else {
        return Ok(None);
    };

    let (total_parts, pending_parts): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN resolution = 'pending' THEN 1 ELSE 0 END), 0)
         FROM request_htlc
         WHERE request_id = ?1",
        params![request.id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;

    let active_attempt_state: Option<String> = conn
        .query_row(
            "SELECT state FROM channel_open_attempt
             WHERE request_id = ?1
               AND state IN ('reserved', 'sent', 'unknown')
             LIMIT 1",
            params![request.id],
            |row| row.get(0),
        )
        .optional()?;
    let active_attempt_state = active_attempt_state
        .map(|raw| {
            OpenAttemptState::parse(&raw)
                .ok_or_else(|| DbError::CorruptData(format!("unknown open attempt state {raw:?}")))
        })
        .transpose()?;

    let recent_failed = recent_failed_open_attempts(conn, pubkey, failed_since_secs)?;

    Ok(Some(WalletOwedState {
        request,
        has_parts: total_parts > 0,
        has_pending_parts: pending_parts > 0,
        active_attempt_state,
        recent_failed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hard-coded table of every allowed (from, to, kind) transition.
    const ALLOWED_TRANSITIONS: &[(RequestState, RequestState, RequestKind)] = &[
        (
            RequestState::Registered,
            RequestState::Settling,
            RequestKind::Receive,
        ),
        (
            RequestState::Registered,
            RequestState::Settling,
            RequestKind::Purchase,
        ),
        (
            RequestState::Registered,
            RequestState::Cancelled,
            RequestKind::Receive,
        ),
        (
            RequestState::Registered,
            RequestState::Cancelled,
            RequestKind::Purchase,
        ),
        (
            RequestState::Settling,
            RequestState::Settled,
            RequestKind::Receive,
        ),
        (
            RequestState::Settling,
            RequestState::Settled,
            RequestKind::Purchase,
        ),
        (
            RequestState::Settling,
            RequestState::Cancelled,
            RequestKind::Receive,
        ),
        (
            RequestState::Settling,
            RequestState::Cancelled,
            RequestKind::Purchase,
        ),
        (
            RequestState::Settled,
            RequestState::Opened,
            RequestKind::Receive,
        ),
        (
            RequestState::Settled,
            RequestState::Opened,
            RequestKind::Purchase,
        ),
        (
            RequestState::Settled,
            RequestState::Review,
            RequestKind::Receive,
        ),
        (
            RequestState::Settled,
            RequestState::Review,
            RequestKind::Purchase,
        ),
        (
            RequestState::Settled,
            RequestState::Refunded,
            RequestKind::Purchase,
        ),
        (
            RequestState::Review,
            RequestState::Settled,
            RequestKind::Receive,
        ),
        (
            RequestState::Review,
            RequestState::Settled,
            RequestKind::Purchase,
        ),
        (
            RequestState::Review,
            RequestState::Refunded,
            RequestKind::Receive,
        ),
        (
            RequestState::Review,
            RequestState::Refunded,
            RequestKind::Purchase,
        ),
    ];

    fn sample_pubkey(seed: char) -> String {
        format!("02{}", std::iter::repeat_n(seed, 64).collect::<String>())
    }

    fn sample_preimage(seq: u32) -> Preimage {
        let mut bytes = [0u8; 32];
        bytes[28..32].copy_from_slice(&seq.to_be_bytes());
        bytes[0] = 0x5a;
        Preimage::from_bytes(bytes)
    }

    fn sample_request_seq(kind: RequestKind, seq: u32) -> NewChannelRequest {
        let (invoice_amount_msat, fee_msat, push_sat) = match kind {
            RequestKind::Receive => (100_000_000, 5_000_000, 95_000),
            RequestKind::Purchase => (5_000_000, 5_000_000, 0),
        };
        NewChannelRequest {
            kind,
            // One wallet per request: a wallet can have only one paid request at a time.
            pubkey: format!("02{seq:064x}"),
            payment_hash: format!("{seq:064x}"),
            preimage: sample_preimage(seq),
            invoice: Some("lnbc1test".to_string()),
            lnd_add_index: Some(u64::from(seq.max(1))),
            invoice_amount_msat,
            fee_msat,
            capacity_sat: 200_000,
            push_sat,
            created_at: 1_700_000_000,
            expires_at: 1_700_000_600,
        }
    }

    fn attempt_for(req: &NewChannelRequest, request_id: i64, seq: u32) -> NewChannelOpenAttempt {
        NewChannelOpenAttempt {
            id: format!("{seq:032x}"),
            request_id,
            pubkey: req.pubkey.clone(),
            capacity_sat: req.capacity_sat,
            push_sat: req.push_sat,
            zero_conf: true,
            taproot: true,
            baseline_open_channel_points: "[]".to_string(),
            baseline_closed_channel_points: "[]".to_string(),
            created_at: 1_700_000_000,
        }
    }

    fn attach_final_htlc(conn: &Connection, request_id: i64, seq: u32, amount_msat: i64) {
        let chan_id = (1_000_000u64 + u64::from(seq)).to_string();
        let htlc_index = u64::from(seq).to_string();
        conn.execute(
            "INSERT INTO request_htlc (
                request_id, chan_id, htlc_index, amount_msat, expiry_height, resolution
            ) VALUES (?1, ?2, ?3, ?4, 850144, 'pending')",
            params![request_id, chan_id, htlc_index, amount_msat],
        )
        .unwrap();
        conn.execute(
            "UPDATE request_htlc SET resolution = 'settled', offchain = 1
             WHERE request_id = ?1 AND chan_id = ?2 AND htlc_index = ?3",
            params![request_id, chan_id, htlc_index],
        )
        .unwrap();
    }

    fn attach_opened_attempt(
        conn: &Connection,
        req: &NewChannelRequest,
        request_id: i64,
        attempt_seq: u32,
        channel_point: &str,
    ) {
        let attempt = attempt_for(req, request_id, attempt_seq);
        insert_channel_open_attempt(conn, &attempt).unwrap();
        conn.execute(
            "UPDATE channel_open_attempt SET state = 'sent' WHERE id = ?1",
            params![attempt.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE channel_open_attempt SET state = 'opened', channel_point = ?1 WHERE id = ?2",
            params![channel_point, attempt.id],
        )
        .unwrap();
    }

    fn attach_refund_action(conn: &Connection, request_id: i64, amount_msat: i64) {
        conn.execute(
            "INSERT INTO admin_action (
                admin_pubkey, admin_name, action, request_id, amount_msat, note, created_at
             ) VALUES (?1, 'Test Admin', 'refund_request', ?2, ?3, 'test refund', 1700000050)",
            params![sample_pubkey('e'), request_id, amount_msat],
        )
        .unwrap();
    }

    /// Inserts a request and advances it through valid transitions to `target`.
    fn insert_request_in_state(
        conn: &Connection,
        kind: RequestKind,
        target: RequestState,
        seq: u32,
    ) -> (i64, NewChannelRequest) {
        let req = sample_request_seq(kind, seq);
        let id = insert_channel_request(conn, &req).unwrap();
        let now = 1_700_000_050;
        let plain = TransitionDetails {
            now,
            ..Default::default()
        };
        let paid = TransitionDetails {
            amount_paid_msat: Some(req.invoice_amount_msat),
            now,
            ..Default::default()
        };

        let advance = |from, to, details: &TransitionDetails| {
            assert!(transition_request_state(conn, id, from, to, details).unwrap());
        };

        match target {
            RequestState::Registered => {}
            RequestState::Cancelled => {
                advance(RequestState::Registered, RequestState::Cancelled, &plain);
            }
            RequestState::Settling => {
                advance(RequestState::Registered, RequestState::Settling, &plain);
            }
            RequestState::Settled => {
                advance(RequestState::Registered, RequestState::Settling, &plain);
                advance(RequestState::Settling, RequestState::Settled, &paid);
                attach_final_htlc(conn, id, seq, req.invoice_amount_msat);
            }
            RequestState::Review => {
                advance(RequestState::Registered, RequestState::Settling, &plain);
                advance(RequestState::Settling, RequestState::Settled, &paid);
                attach_final_htlc(conn, id, seq, req.invoice_amount_msat);
                advance(RequestState::Settled, RequestState::Review, &plain);
            }
            RequestState::Refunded => {
                advance(RequestState::Registered, RequestState::Settling, &plain);
                advance(RequestState::Settling, RequestState::Settled, &paid);
                attach_final_htlc(conn, id, seq, req.invoice_amount_msat);
                match kind {
                    RequestKind::Purchase => {
                        attach_refund_action(conn, id, req.invoice_amount_msat);
                        advance(RequestState::Settled, RequestState::Refunded, &plain);
                    }
                    RequestKind::Receive => {
                        advance(RequestState::Settled, RequestState::Review, &plain);
                        attach_refund_action(conn, id, req.invoice_amount_msat);
                        advance(RequestState::Review, RequestState::Refunded, &plain);
                    }
                }
            }
            RequestState::Opened => {
                let cp = format!("{seq:064x}:0");
                advance(RequestState::Registered, RequestState::Settling, &plain);
                advance(RequestState::Settling, RequestState::Settled, &paid);
                attach_final_htlc(conn, id, seq, req.invoice_amount_msat);
                attach_opened_attempt(conn, &req, id, seq, &cp);
                let opened = TransitionDetails {
                    channel_point: Some(cp),
                    now,
                    ..Default::default()
                };
                advance(RequestState::Settled, RequestState::Opened, &opened);
            }
        }

        (id, req)
    }

    fn read_state(conn: &Connection, id: i64) -> RequestState {
        let s: String = conn
            .query_row(
                "SELECT state FROM channel_request WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        RequestState::parse(&s).unwrap()
    }

    #[test]
    fn migrations_are_idempotent_and_reject_newer_schema() {
        let mut conn = Connection::open_in_memory().unwrap();
        configure_and_migrate(&mut conn).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), LATEST_SCHEMA_VERSION);

        // Running migrations again is a no-op.
        migrations::apply_all(&mut conn).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), LATEST_SCHEMA_VERSION);

        // Newer schema version refuses to start.
        conn.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION + 1)
            .unwrap();
        let err = migrations::apply_all(&mut conn).unwrap_err();
        assert!(matches!(
            err,
            DbError::UnsupportedSchemaVersion { found, supported }
                if found == LATEST_SCHEMA_VERSION + 1 && supported == LATEST_SCHEMA_VERSION
        ));
    }

    #[test]
    fn enforces_every_allowed_and_disallowed_state_transition() {
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let mut seq = 1u32;
            for kind in [RequestKind::Receive, RequestKind::Purchase] {
                for &from in &RequestState::ALL {
                    for &to in &RequestState::ALL {
                        let expected = ALLOWED_TRANSITIONS.contains(&(from, to, kind));
                        assert_eq!(
                            from.can_transition_to(to, kind),
                            expected,
                            "can_transition_to mismatch for {kind} {from} -> {to}"
                        );

                        // 1. Check Rust transition function.
                        let rust_seq = seq;
                        seq += 1;
                        let (id, req) = insert_request_in_state(conn, kind, from, rust_seq);
                        let cp = format!("{rust_seq:064x}:1");
                        if from == RequestState::Settled && to == RequestState::Opened {
                            attach_opened_attempt(conn, &req, id, rust_seq + 10_000, &cp);
                        }
                        if expected && to == RequestState::Refunded {
                            attach_refund_action(conn, id, req.invoice_amount_msat);
                        }
                        let details = TransitionDetails {
                            amount_paid_msat: (to == RequestState::Settled)
                                .then_some(req.invoice_amount_msat),
                            channel_point: (to == RequestState::Opened).then(|| cp.clone()),
                            now: 1_700_000_100,
                            ..Default::default()
                        };
                        let res = transition_request_state(conn, id, from, to, &details);
                        if expected {
                            assert!(
                                res.unwrap(),
                                "expected Rust {kind} {from} -> {to} to succeed"
                            );
                            assert_eq!(read_state(conn, id), to);
                        } else {
                            assert!(
                                matches!(res, Err(DbError::InvalidTransition { .. })),
                                "expected Rust {kind} {from} -> {to} to be refused, got {res:?}"
                            );
                            assert_eq!(read_state(conn, id), from);
                        }

                        // 2. Check raw SQL UPDATE (proves the SQLite trigger agrees).
                        let sql_seq = seq;
                        seq += 1;
                        let (sql_id, sql_req) = insert_request_in_state(conn, kind, from, sql_seq);
                        let sql_cp = format!("{sql_seq:064x}:2");
                        if from == RequestState::Settled && to == RequestState::Opened {
                            attach_opened_attempt(
                                conn,
                                &sql_req,
                                sql_id,
                                sql_seq + 20_000,
                                &sql_cp,
                            );
                        }
                        if expected && to == RequestState::Refunded {
                            attach_refund_action(conn, sql_id, sql_req.invoice_amount_msat);
                        }
                        let sql_res = conn.execute(
                            "UPDATE channel_request
                             SET state = ?1,
                                 amount_paid_msat = CASE WHEN ?1 IN ('settled', 'opened', 'review', 'refunded') THEN COALESCE(amount_paid_msat, ?2) ELSE amount_paid_msat END,
                                 channel_point = CASE WHEN ?1 = 'opened' THEN ?3 ELSE channel_point END
                             WHERE id = ?4",
                            params![to.as_str(), sql_req.invoice_amount_msat, sql_cp, sql_id,],
                        );
                        if expected {
                            assert!(
                                sql_res.is_ok(),
                                "expected SQL {kind} {from} -> {to} to succeed, got {sql_res:?}"
                            );
                            assert_eq!(read_state(conn, sql_id), to);
                        } else {
                            assert!(
                                sql_res.is_err(),
                                "expected SQL trigger to reject {kind} {from} -> {to}"
                            );
                            assert_eq!(read_state(conn, sql_id), from);
                        }
                    }
                }
            }

            // Rust transition requires amount_paid_msat for -> settled and channel_point for -> opened.
            let (settling_id, _) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Settling, seq);
            seq += 1;
            let missing_amt = transition_request_state(
                conn,
                settling_id,
                RequestState::Settling,
                RequestState::Settled,
                &TransitionDetails {
                    now: 1_700_000_100,
                    ..Default::default()
                },
            );
            assert!(matches!(
                missing_amt,
                Err(DbError::MissingTransitionField {
                    to: RequestState::Settled,
                    field: "amount_paid_msat"
                })
            ));

            let (settled_id, settled_req) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Settled, seq);
            attach_opened_attempt(conn, &settled_req, settled_id, seq + 30_000, "aa:0");
            let missing_cp = transition_request_state(
                conn,
                settled_id,
                RequestState::Settled,
                RequestState::Opened,
                &TransitionDetails {
                    now: 1_700_000_100,
                    ..Default::default()
                },
            );
            assert!(matches!(
                missing_cp,
                Err(DbError::MissingTransitionField {
                    to: RequestState::Opened,
                    field: "channel_point"
                })
            ));

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn stale_compare_and_swap_returns_false_without_mutating() {
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let id = insert_channel_request(conn, &sample_request_seq(RequestKind::Receive, 1))?;
            let details = TransitionDetails {
                now: 1_700_000_010,
                ..Default::default()
            };
            assert!(transition_request_state(
                conn,
                id,
                RequestState::Registered,
                RequestState::Settling,
                &details
            )?);
            // Second attempt with stale expected state returns false and leaves row unchanged.
            assert!(!transition_request_state(
                conn,
                id,
                RequestState::Registered,
                RequestState::Cancelled,
                &details
            )?);
            assert_eq!(read_state(conn, id), RequestState::Settling);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn enforces_money_safety_schema_and_trigger_invariants() {
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            // Purchase with non-zero push or mismatched fee is refused.
            let mut bad_purchase_push = sample_request_seq(RequestKind::Purchase, 1);
            bad_purchase_push.push_sat = 1;
            assert!(insert_channel_request(conn, &bad_purchase_push).is_err());

            let mut bad_purchase_fee = sample_request_seq(RequestKind::Purchase, 2);
            bad_purchase_fee.fee_msat = bad_purchase_fee.invoice_amount_msat - 1;
            assert!(insert_channel_request(conn, &bad_purchase_fee).is_err());

            // Receive pushing more than paid (push_sat * 1000 + fee_msat > invoice_amount_msat) is refused.
            let mut overpush_receive = sample_request_seq(RequestKind::Receive, 3);
            overpush_receive.push_sat = 95_001; // 95_001_000 + 5_000_000 > 100_000_000
            assert!(insert_channel_request(conn, &overpush_receive).is_err());

            // Raw SQL CHECK assertions, each isolating a single new constraint:
            // 1. invoice_amount_msat = 0 is refused (purchase with 0 fee/push passes every other CHECK).
            let zero_invoice_err = conn
                .execute(
                    "INSERT INTO channel_request (
                        kind, pubkey, payment_hash, preimage, invoice,
                        invoice_amount_msat, fee_msat, capacity_sat, push_sat,
                        state, created_at, expires_at, updated_at
                    ) VALUES ('purchase', ?1, ?2, ?3, NULL, 0, 0, 200000, 0, 'registered', 1, 601, 1)",
                    params![sample_pubkey('9'), format!("{:064x}", 9001), format!("{:064x}", 9002)],
                )
                .unwrap_err()
                .to_string();
            assert!(
                zero_invoice_err.contains("invoice_amount_msat > 0"),
                "expected invoice_amount_msat > 0 CHECK failure, got: {zero_invoice_err}"
            );

            // 2. receive with push_sat = 0 is refused (fee_msat = invoice_amount_msat satisfies the split CHECK).
            let zero_push_err = conn
                .execute(
                    "INSERT INTO channel_request (
                        kind, pubkey, payment_hash, preimage, invoice,
                        invoice_amount_msat, fee_msat, capacity_sat, push_sat,
                        state, created_at, expires_at, updated_at
                    ) VALUES ('receive', ?1, ?2, ?3, NULL, 100000000, 100000000, 200000, 0, 'registered', 1, 601, 1)",
                    params![sample_pubkey('9'), format!("{:064x}", 9003), format!("{:064x}", 9004)],
                )
                .unwrap_err()
                .to_string();
            assert!(
                zero_push_err.contains("push_sat > 0"),
                "expected receive push_sat > 0 CHECK failure, got: {zero_push_err}"
            );

            // 3. receive with inexact fee/push split (fee_msat < invoice_amount_msat - push_sat * 1000) is refused.
            let inexact_split_err = conn
                .execute(
                    "INSERT INTO channel_request (
                        kind, pubkey, payment_hash, preimage, invoice,
                        invoice_amount_msat, fee_msat, capacity_sat, push_sat,
                        state, created_at, expires_at, updated_at
                    ) VALUES ('receive', ?1, ?2, ?3, NULL, 100000000, 4000000, 200000, 95000, 'registered', 1, 601, 1)",
                    params![sample_pubkey('9'), format!("{:064x}", 9005), format!("{:064x}", 9006)],
                )
                .unwrap_err()
                .to_string();
            assert!(
                inexact_split_err.contains("fee_msat = invoice_amount_msat - push_sat * 1000"),
                "expected exact receive split CHECK failure, got: {inexact_split_err}"
            );

            // Attempt for any non-settled request is refused.
            for (i, &state) in [
                RequestState::Registered,
                RequestState::Settling,
                RequestState::Cancelled,
                RequestState::Review,
                RequestState::Refunded,
                RequestState::Opened,
            ]
            .iter()
            .enumerate()
            {
                let seq = 10 + i as u32;
                let (req_id, req) = insert_request_in_state(conn, RequestKind::Receive, state, seq);
                assert!(
                    insert_channel_open_attempt(conn, &attempt_for(&req, req_id, seq + 1000))
                        .is_err(),
                    "expected attempt insert to fail for request in state {state}"
                );
            }

            // Raw SQL insert of an attempt starting in a non-reserved state is refused.
            let (settled_id, settled_req) =
                insert_request_in_state(conn, RequestKind::Purchase, RequestState::Settled, 20);
            assert!(
                conn.execute(
                    "INSERT INTO channel_open_attempt (
                        id, request_id, pubkey, state, capacity_sat, push_sat,
                        zero_conf, taproot, baseline_open_channel_points,
                        baseline_closed_channel_points, created_at, updated_at
                    ) VALUES (?1, ?2, ?3, 'sent', ?4, ?5, 1, 1, '[]', '[]', 1, 1)",
                    params![
                        format!("{:032x}", 2001),
                        settled_id,
                        settled_req.pubkey,
                        settled_req.capacity_sat,
                        settled_req.push_sat,
                    ],
                )
                .is_err()
            );

            // Attempt whose pubkey, capacity_sat, or push_sat differs from its request is refused.
            let (mismatch_id, mismatch_req) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Settled, 21);
            let mut wrong_pubkey = attempt_for(&mismatch_req, mismatch_id, 2010);
            wrong_pubkey.pubkey = sample_pubkey('f');
            assert!(insert_channel_open_attempt(conn, &wrong_pubkey).is_err());

            let mut wrong_push = attempt_for(&mismatch_req, mismatch_id, 2011);
            wrong_push.push_sat += 1;
            assert!(insert_channel_open_attempt(conn, &wrong_push).is_err());

            let mut wrong_cap = attempt_for(&mismatch_req, mismatch_id, 2012);
            wrong_cap.capacity_sat += 1;
            assert!(insert_channel_open_attempt(conn, &wrong_cap).is_err());

            // A request cannot become opened without an opened attempt.
            let open_details = TransitionDetails {
                channel_point: Some("deadbeef:0".to_string()),
                now: 1_700_000_200,
                ..Default::default()
            };
            assert!(
                transition_request_state(
                    conn,
                    settled_id,
                    RequestState::Settled,
                    RequestState::Opened,
                    &open_details,
                )
                .is_err()
            );

            // Active attempts block refund/review. (A second active attempt for the same wallet
            // would need a second paid request, which the request table already refuses.)
            let active_attempt = attempt_for(&settled_req, settled_id, 2020);
            insert_channel_open_attempt(conn, &active_attempt)?;

            // While the attempt is still reserved: replacing it must hit the no-delete trigger
            // (this needs recursive_triggers), and it cannot carry a channel point yet.
            for sql in [
                "INSERT OR REPLACE INTO channel_open_attempt
                 SELECT * FROM channel_open_attempt WHERE state = 'reserved'",
                "UPDATE channel_open_attempt SET channel_point = 'early:0' WHERE state = 'reserved'",
            ] {
                assert!(conn.execute(sql, []).is_err(), "must be refused: {sql}");
            }

            // While the attempt is reserved, sent, or unknown, request cannot move to refunded or review.
            for active_state in ["reserved", "sent", "unknown"] {
                // An unknown attempt must say why (table CHECK).
                if active_state == "unknown" {
                    assert!(
                        conn.execute(
                            "UPDATE channel_open_attempt SET state = 'unknown' WHERE id = ?1",
                            params![active_attempt.id],
                        )
                        .is_err()
                    );
                }
                conn.execute(
                    "UPDATE channel_open_attempt
                     SET state = ?1,
                         failure_kind = CASE WHEN ?1 = 'unknown' THEN 'ambiguous' END
                     WHERE id = ?2",
                    params![active_state, active_attempt.id],
                )?;
                // The refund record itself is refused, so the state change has nothing to
                // stand on.
                let refund_err = conn
                    .execute(
                        "INSERT INTO admin_action (
                            admin_pubkey, admin_name, action, request_id, amount_msat, note, created_at
                         ) VALUES (?1, 'Test Admin', 'refund_request', ?2, 0, 'test', 1700000200)",
                        params![sample_pubkey('e'), settled_id],
                    )
                    .unwrap_err()
                    .to_string();
                assert!(
                    refund_err.contains("open attempt is active or opened"),
                    "attempt {active_state}: {refund_err}"
                );
                let plain = TransitionDetails {
                    now: 1_700_000_200,
                    ..Default::default()
                };
                assert!(
                    transition_request_state(
                        conn,
                        settled_id,
                        RequestState::Settled,
                        RequestState::Refunded,
                        &plain,
                    )
                    .is_err(),
                    "expected settled -> refunded to be blocked while attempt is {active_state}"
                );
                assert!(
                    transition_request_state(
                        conn,
                        settled_id,
                        RequestState::Settled,
                        RequestState::Review,
                        &plain,
                    )
                    .is_err(),
                    "expected settled -> review to be blocked while attempt is {active_state}"
                );
            }

            // Marking an attempt opened without channel_point is refused by CHECK.
            assert!(
                conn.execute(
                    "UPDATE channel_open_attempt SET state = 'opened', channel_point = NULL WHERE id = ?1",
                    params![active_attempt.id],
                )
                .is_err()
            );

            // Mark attempt opened with a channel_point, then verify:
            // 1. A new reserved attempt for the same request is refused (one payout per request).
            // 2. Request cannot become opened with a mismatched channel_point, but succeeds with matching one.
            conn.execute(
                "UPDATE channel_open_attempt SET state = 'opened', channel_point = 'abcd:0' WHERE id = ?1",
                params![active_attempt.id],
            )?;
            assert!(
                insert_channel_open_attempt(conn, &attempt_for(&settled_req, settled_id, 2022))
                    .is_err()
            );
            assert!(
                transition_request_state(
                    conn,
                    settled_id,
                    RequestState::Settled,
                    RequestState::Opened,
                    &TransitionDetails {
                        channel_point: Some("wrong:0".to_string()),
                        now: 1_700_000_200,
                        ..Default::default()
                    },
                )
                .is_err()
            );
            assert!(transition_request_state(
                conn,
                settled_id,
                RequestState::Settled,
                RequestState::Opened,
                &TransitionDetails {
                    channel_point: Some("abcd:0".to_string()),
                    now: 1_700_000_200,
                    ..Default::default()
                },
            )?);

            // An opened attempt is final: it cannot be cancelled, moved to another request or
            // given another channel, so its request can never be reserved or refunded again.
            for sql in [
                "UPDATE channel_open_attempt SET state = 'cancelled' WHERE state = 'opened'",
                "UPDATE channel_open_attempt SET state = 'sent' WHERE state = 'opened'",
                "UPDATE channel_open_attempt SET channel_point = 'other:1' WHERE state = 'opened'",
                "UPDATE channel_open_attempt SET request_id = request_id + 1 WHERE state = 'opened'",
                "UPDATE channel_open_attempt SET push_sat = 0 WHERE state = 'opened'",
                "UPDATE channel_request SET channel_point = 'other:1' WHERE state = 'opened'",
                "UPDATE channel_request SET channel_point = NULL WHERE state = 'opened'",
                "UPDATE channel_request SET amount_paid_msat = 1 WHERE state = 'opened'",
                "UPDATE channel_request SET channel_point = 'early:0' WHERE state = 'settled'",
                "INSERT OR REPLACE INTO channel_request SELECT * FROM channel_request",
                // Only requests without child rows, so the terms trigger refuses this and
                // not a foreign key.
                "UPDATE channel_request SET rowid = rowid + 1000
                 WHERE id NOT IN (SELECT request_id FROM channel_open_attempt)
                   AND id NOT IN (SELECT request_id FROM request_htlc)",
                "UPDATE channel_request SET amount_paid_msat = 0 WHERE state = 'cancelled'",
            ] {
                assert!(conn.execute(sql, []).is_err(), "must be refused: {sql}");
            }
            assert!(
                insert_channel_open_attempt(conn, &attempt_for(&settled_req, settled_id, 2023))
                    .is_err(),
                "an opened request must not accept another attempt"
            );

            // The terms of a request cannot be rewritten, and money records cannot be deleted.
            for sql in [
                "UPDATE channel_request SET push_sat = push_sat + 1",
                "UPDATE channel_request SET capacity_sat = capacity_sat + 1",
                "UPDATE channel_request SET fee_msat = 0",
                "UPDATE channel_request SET kind = 'purchase'",
                "DELETE FROM channel_request",
                "DELETE FROM channel_open_attempt",
            ] {
                assert!(conn.execute(sql, []).is_err(), "must be refused: {sql}");
            }

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn recovers_from_poisoned_mutex() {
        let db = Db::open_in_memory().unwrap();
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = db.with_conn(|_conn| -> Result<(), DbError> {
                panic!("simulated panic holding db lock");
            });
        }));
        assert!(panic_res.is_err());

        let version = db.with_conn(|conn| schema_version(conn)).unwrap();
        assert_eq!(version, LATEST_SCHEMA_VERSION);
    }

    #[cfg(unix)]
    #[test]
    fn database_file_is_created_with_0600_and_tightened_if_loose() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "dunder-db-perms-{}",
            crate::random::random_hex::<8>().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("dunder.db");

        // Newly created database file has mode 0600.
        let db = Db::open_sync(&db_path).unwrap();
        drop(db);
        let created_mode = fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(created_mode, 0o600);

        // Existing database file with group/other permissions is tightened to 0600 on reopen.
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644)).unwrap();
        let db = Db::open_sync(&db_path).unwrap();
        drop(db);
        let tightened_mode = fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(tightened_mode, 0o600);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invoice_column_is_set_once_and_non_empty() {
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let mut req = sample_request_seq(RequestKind::Receive, 1);
            req.invoice = None;
            req.lnd_add_index = None;
            let id = insert_channel_request(conn, &req)?;

            // Empty/whitespace invoice is rejected by CHECK constraint.
            let empty_inv_err = conn
                .execute(
                    "UPDATE channel_request SET invoice = '   ', lnd_add_index = 1 WHERE id = ?1",
                    params![id],
                )
                .unwrap_err()
                .to_string();
            assert!(
                empty_inv_err.contains("length(trim(invoice)) > 0"),
                "expected non-empty invoice CHECK failure, got: {empty_inv_err}"
            );

            // Setting invoice without lnd_add_index (or vice versa) is rejected by CHECK.
            let half_set_err = conn
                .execute(
                    "UPDATE channel_request SET invoice = 'lnbc1only' WHERE id = ?1",
                    params![id],
                )
                .unwrap_err()
                .to_string();
            assert!(
                half_set_err.contains("(invoice IS NULL) = (lnd_add_index IS NULL)"),
                "expected paired invoice/lnd_add_index CHECK failure, got: {half_set_err}"
            );

            let zero_idx_err = conn
                .execute(
                    "UPDATE channel_request SET invoice = 'lnbc1zero', lnd_add_index = 0 WHERE id = ?1",
                    params![id],
                )
                .unwrap_err()
                .to_string();
            assert!(
                zero_idx_err.contains("lnd_add_index > 0"),
                "expected positive lnd_add_index CHECK failure, got: {zero_idx_err}"
            );

            // Helper rejects add_index == 0.
            assert!(matches!(
                set_request_invoice(conn, id, "lnbc1first", 0, 1_700_000_010),
                Err(DbError::CorruptData(_))
            ));

            // Setting invoice + add index from NULL succeeds once.
            assert!(set_request_invoice(
                conn,
                id,
                "lnbc1first",
                42,
                1_700_000_010
            )?);

            // Helper returns false once already set.
            assert!(!set_request_invoice(
                conn,
                id,
                "lnbc1second",
                43,
                1_700_000_020
            )?);

            // Raw SQL attempts to overwrite or clear invoice or lnd_add_index are blocked by trigger.
            for sql in [
                "UPDATE channel_request SET invoice = 'lnbc1rewritten' WHERE id = ?1",
                "UPDATE channel_request SET lnd_add_index = 99 WHERE id = ?1",
                "UPDATE channel_request SET invoice = NULL, lnd_add_index = NULL WHERE id = ?1",
            ] {
                let err = conn.execute(sql, params![id]).unwrap_err().to_string();
                assert!(
                    err.contains("cannot change once set"),
                    "expected outcome-fixed trigger failure for `{sql}`, got: {err}"
                );
            }

            let stored: (Option<String>, Option<i64>) = conn.query_row(
                "SELECT invoice, lnd_add_index FROM channel_request WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(stored.0.as_deref(), Some("lnbc1first"));
            assert_eq!(stored.1, Some(42));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn unpaid_request_cap_holds_under_concurrent_writers() {
        let dir = std::env::temp_dir().join(format!(
            "dunder-db-cap-{}",
            crate::random::random_hex::<8>().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("dunder.db");

        // Initialize schema once.
        let init_db = Db::open_sync(&db_path).unwrap();
        drop(init_db);

        let pubkey = sample_pubkey('a');
        let now = 1_700_000_100;
        let max_unpaid: u32 = 3;
        let expiry_grace_secs: u64 = 35;
        let threads: u32 = 12;

        // Open separate SQLite connections across OS threads to exercise real
        // BEGIN IMMEDIATE serialization under concurrent write contention.
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads as usize));
        let mut handles = Vec::new();
        for seq in 1..=threads {
            let path = db_path.clone();
            let pubkey = pubkey.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let mut conn = Connection::open(&path).unwrap();
                conn.busy_timeout(BUSY_TIMEOUT).unwrap();
                conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA recursive_triggers = ON;")
                    .unwrap();

                let mut req = sample_request_seq(RequestKind::Receive, seq);
                req.pubkey = pubkey;
                req.invoice = None;
                req.lnd_add_index = None;
                req.created_at = now;
                req.expires_at = now + 600;

                barrier.wait();
                insert_channel_request_with_cap(
                    &mut conn,
                    &req,
                    &|| now,
                    600,
                    max_unpaid,
                    expiry_grace_secs,
                )
                .unwrap()
            }));
        }

        let mut inserted = 0usize;
        let mut capped = 0usize;
        for h in handles {
            match h.join().unwrap() {
                InsertRequestOutcome::Inserted { .. } => inserted += 1,
                InsertRequestOutcome::TooManyUnpaidRequests => capped += 1,
                other => panic!("unexpected outcome: {other:?}"),
            }
        }
        assert_eq!(inserted, max_unpaid as usize);
        assert_eq!(capped, (threads - max_unpaid) as usize);

        // Rows past expires_at (now + 600) but still inside expires_at + grace still count
        // toward the cap; only once expires_at + grace has elapsed is a new request accepted.
        let db = Db::open_sync(&db_path).unwrap();
        db.with_conn(|conn| {
            let mut inside_grace = sample_request_seq(RequestKind::Receive, 98);
            inside_grace.pubkey = pubkey.clone();
            inside_grace.invoice = None;
            inside_grace.lnd_add_index = None;
            inside_grace.created_at = now + 601;
            inside_grace.expires_at = now + 1201;
            assert_eq!(
                insert_channel_request_with_cap(
                    conn,
                    &inside_grace,
                    &|| now + 601,
                    600,
                    max_unpaid,
                    expiry_grace_secs,
                )?,
                InsertRequestOutcome::TooManyUnpaidRequests
            );
            assert_eq!(
                insert_channel_request_with_cap(
                    conn,
                    &inside_grace,
                    &|| now + 600 + expiry_grace_secs as i64 - 1,
                    600,
                    max_unpaid,
                    expiry_grace_secs,
                )?,
                InsertRequestOutcome::TooManyUnpaidRequests
            );

            let mut after_grace = sample_request_seq(RequestKind::Receive, 99);
            after_grace.pubkey = pubkey.clone();
            after_grace.invoice = None;
            after_grace.lnd_add_index = None;
            after_grace.created_at = now + 600 + expiry_grace_secs as i64;
            after_grace.expires_at = after_grace.created_at + 600;
            let outcome = insert_channel_request_with_cap(
                conn,
                &after_grace,
                &|| now + 600 + expiry_grace_secs as i64,
                600,
                max_unpaid,
                expiry_grace_secs,
            )?;
            assert!(matches!(outcome, InsertRequestOutcome::Inserted { .. }));
            Ok(())
        })
        .unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn committed_capacity_and_wallet_queries_respect_states_and_owner() {
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let (settling_id, _) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Settling, 1);
            let (settled_id, settled_req) =
                insert_request_in_state(conn, RequestKind::Purchase, RequestState::Settled, 2);
            let _ =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Registered, 3);
            let _ = insert_request_in_state(conn, RequestKind::Receive, RequestState::Opened, 4);
            let _ = insert_request_in_state(conn, RequestKind::Receive, RequestState::Cancelled, 5);
            let (review_id, _) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Review, 6);
            let _ = insert_request_in_state(conn, RequestKind::Purchase, RequestState::Refunded, 7);

            // settling (200k) + settled (200k) + review (200k) all count toward committed funds.
            assert_eq!(
                committed_requests(conn, None)?,
                CommittedRequests {
                    capacity_sat: 600_000,
                    count: 3,
                }
            );
            assert_eq!(
                committed_requests(conn, Some(settling_id))?,
                CommittedRequests {
                    capacity_sat: 400_000,
                    count: 2,
                }
            );
            assert_eq!(
                committed_requests(conn, Some(settled_id))?,
                CommittedRequests {
                    capacity_sat: 400_000,
                    count: 2,
                }
            );
            assert_eq!(
                committed_requests(conn, Some(review_id))?,
                CommittedRequests {
                    capacity_sat: 400_000,
                    count: 2,
                }
            );

            // Wallet with settled request is blocked from inserting another request.
            let mut blocked = sample_request_seq(RequestKind::Receive, 50);
            blocked.pubkey = settled_req.pubkey.clone();
            blocked.invoice = None;
            blocked.lnd_add_index = None;
            assert_eq!(
                insert_channel_request_with_cap(conn, &blocked, &|| 1_700_000_010, 600, 5, 35)?,
                InsertRequestOutcome::IncompletePaidRequest
            );
            assert!(has_incomplete_paid_request(
                conn,
                &settled_req.pubkey,
                None
            )?);
            assert!(!has_incomplete_paid_request(
                conn,
                &settled_req.pubkey,
                Some(settled_id)
            )?);

            // list_wallet_requests returns only that wallet's rows, newest first, up to limit.
            let owner = sample_pubkey('e');
            let other = sample_pubkey('d');
            for seq in 100..105u32 {
                let mut req = sample_request_seq(RequestKind::Receive, seq);
                req.pubkey = owner.clone();
                req.created_at = 1_700_000_000 + i64::from(seq);
                insert_channel_request(conn, &req)?;
            }
            let mut other_req = sample_request_seq(RequestKind::Purchase, 200);
            other_req.pubkey = other;
            insert_channel_request(conn, &other_req)?;

            let listed = list_wallet_requests(conn, &owner, 3)?;
            assert_eq!(listed.len(), 3);
            assert_eq!(listed[0].created_at, 1_700_000_104);
            assert_eq!(listed[1].created_at, 1_700_000_103);
            assert_eq!(listed[2].created_at, 1_700_000_102);

            Ok(())
        })
        .unwrap();
    }

    #[tokio::test]
    async fn close_waits_for_a_write_whose_caller_was_aborted() {
        let db = Db::open_in_memory().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let writer_db = db.clone();
        let caller = tokio::spawn(async move {
            writer_db
                .call(move |conn| {
                    started_tx.send(()).ok();
                    release_rx.recv().ok();
                    insert_channel_request(conn, &sample_request_seq(RequestKind::Receive, 1))?;
                    Ok(())
                })
                .await
        });
        tokio::task::spawn_blocking(move || started_rx.recv())
            .await
            .unwrap()
            .unwrap();

        // The caller goes away (as an HTTP task does at shutdown); its write is still running.
        caller.abort();
        let _ = caller.await;

        let closer_db = db.clone();
        let closing = tokio::spawn(async move { closer_db.close().await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !closing.is_finished(),
            "close returned while a write was still running"
        );

        release_tx.send(()).unwrap();
        closing.await.unwrap();

        let rows: i64 = db
            .with_conn(|conn| {
                Ok(conn.query_row("SELECT count(*) FROM channel_request", [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(rows, 1, "the write finished before close returned");
        assert!(matches!(db.call(|_| Ok(())).await, Err(DbError::Closed)));
    }

    #[test]
    fn settle_with_htlcs_is_atomic_and_rejects_empty_or_partial_failure() {
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let (id, req) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Settling, 1);

            // Empty HTLC list is refused without mutating state.
            let empty_err = settle_request_with_htlcs(conn, id, &[], 1_700_000_100);
            assert!(matches!(
                empty_err,
                Err(DbError::MissingTransitionField {
                    to: RequestState::Settled,
                    field: "htlcs"
                })
            ));
            assert_eq!(read_state(conn, id), RequestState::Settling);
            assert!(list_request_htlcs(conn, id)?.is_empty());

            // A failure on the second HTLC (duplicate PRIMARY KEY (chan_id, htlc_index))
            // rolls back the whole transaction: state stays settling and zero parts exist.
            let duplicate_htlcs = vec![
                NewRequestHtlc {
                    chan_id: u64::MAX - 5, // exceeds i64::MAX (alias SCID)
                    htlc_index: 7,
                    amount_msat: 60_000_000,
                    expiry_height: 850_100,
                },
                NewRequestHtlc {
                    chan_id: u64::MAX - 5,
                    htlc_index: 7,
                    amount_msat: 40_000_000,
                    expiry_height: 850_100,
                },
            ];
            assert!(settle_request_with_htlcs(conn, id, &duplicate_htlcs, 1_700_000_100).is_err());
            assert_eq!(read_state(conn, id), RequestState::Settling);
            assert!(list_request_htlcs(conn, id)?.is_empty());

            // Parts that add up to one msat less than the invoice amount are refused: the
            // paid amount is their sum, and the table does not accept a short one.
            let short_htlcs = [NewRequestHtlc {
                chan_id: 123_456_789,
                htlc_index: 0,
                amount_msat: req.invoice_amount_msat - 1,
                expiry_height: 850_120,
            }];
            assert!(settle_request_with_htlcs(conn, id, &short_htlcs, 1_700_000_100).is_err());
            assert_eq!(read_state(conn, id), RequestState::Settling);
            assert!(list_request_htlcs(conn, id)?.is_empty());

            // Valid multi-part settle commits state, amount_paid_msat, and all pending parts.
            let valid_htlcs = vec![
                NewRequestHtlc {
                    chan_id: u64::MAX - 5,
                    htlc_index: 7,
                    amount_msat: req.invoice_amount_msat - 40_000_000,
                    expiry_height: 850_100,
                },
                NewRequestHtlc {
                    chan_id: 123_456_789,
                    htlc_index: 0,
                    amount_msat: 40_000_500,
                    expiry_height: 850_120,
                },
            ];
            assert!(settle_request_with_htlcs(
                conn,
                id,
                &valid_htlcs,
                1_700_000_100
            )?);
            assert_eq!(read_state(conn, id), RequestState::Settled);
            // The paid amount is the sum of the stored parts (here an overpayment of 500 msat).
            let stored_req = get_channel_request(conn, id)?.unwrap();
            assert_eq!(
                stored_req.amount_paid_msat,
                Some(req.invoice_amount_msat + 500)
            );
            let parts = list_request_htlcs(conn, id)?;
            assert_eq!(parts.len(), 2);
            assert!(
                parts
                    .iter()
                    .all(|p| p.resolution == HtlcResolution::Pending)
            );
            assert!(
                parts
                    .iter()
                    .any(|p| p.chan_id == u64::MAX - 5 && p.htlc_index == 7)
            );
            assert!(
                parts
                    .iter()
                    .any(|p| p.chan_id == 123_456_789 && p.htlc_index == 0)
            );

            // Stale CAS: calling settle_request_with_htlcs on an already-settled row returns false.
            assert!(!settle_request_with_htlcs(
                conn,
                id,
                &[NewRequestHtlc {
                    chan_id: 999,
                    htlc_index: 1,
                    amount_msat: req.invoice_amount_msat,
                    expiry_height: 850_100,
                }],
                1_700_000_200
            )?);
            assert_eq!(list_request_htlcs(conn, id)?.len(), 2);

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn request_htlc_resolution_trigger_and_rules_are_enforced_in_sql() {
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            // 1. Inserting an HTLC for a non-settled request fails the settled-state trigger rule.
            let (reg_id, _) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Registered, 1);
            let non_settled_err = conn
                .execute(
                    "INSERT INTO request_htlc (request_id, chan_id, htlc_index, amount_msat, expiry_height, resolution)
                     VALUES (?1, '100', '1', 50000, 800000, 'pending')",
                    params![reg_id],
                )
                .unwrap_err()
                .to_string();
            assert!(
                non_settled_err.contains("request_htlc requires request in settled state"),
                "expected settled-state trigger failure, got: {non_settled_err}"
            );

            // 2. Inserting an HTLC not starting in 'pending' fails the initial-resolution trigger rule.
            let (settled_id, _) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Settled, 2);
            for bad_initial in ["settled", "failed"] {
                let err = conn
                    .execute(
                        "INSERT INTO request_htlc (request_id, chan_id, htlc_index, amount_msat, expiry_height, resolution)
                         VALUES (?1, '100', '1', 50000, 800000, ?2)",
                        params![settled_id, bad_initial],
                    )
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.contains("request_htlc must start in pending resolution"),
                    "expected pending-start trigger failure for {bad_initial}, got: {err}"
                );
            }

            // 3. Test every (from, to) resolution move directly via raw SQL.
            let mut htlc_seq = 10u64;
            for &from in &HtlcResolution::ALL {
                for &to in &HtlcResolution::ALL {
                    htlc_seq += 1;
                    let idx_str = htlc_seq.to_string();
                    conn.execute(
                        "INSERT INTO request_htlc (request_id, chan_id, htlc_index, amount_msat, expiry_height, resolution)
                         VALUES (?1, '200', ?2, 50000, 800000, 'pending')",
                        params![settled_id, idx_str],
                    )?;
                    // `offchain` is set together with a final resolution.
                    let set_resolution = "UPDATE request_htlc
                         SET resolution = ?1,
                             offchain = CASE WHEN ?1 = 'pending' THEN NULL ELSE 1 END
                         WHERE chan_id = '200' AND htlc_index = ?2";
                    if from != HtlcResolution::Pending {
                        conn.execute(set_resolution, params![from.as_str(), idx_str])?;
                    }

                    let expected = from.can_transition_to(to);
                    let res = conn.execute(set_resolution, params![to.as_str(), idx_str]);
                    if expected {
                        assert!(res.is_ok(), "expected SQL {from} -> {to} to succeed");
                    } else {
                        let err = res.unwrap_err().to_string();
                        assert!(
                            err.contains("disallowed request_htlc resolution transition"),
                            "expected resolution trigger failure for {from} -> {to}, got: {err}"
                        );
                    }
                }
            }

            // 4. Mutating identity/terms on a pending HTLC (even while setting resolution='settled')
            // fails the identity-immutability trigger rule.
            conn.execute(
                "INSERT INTO request_htlc (request_id, chan_id, htlc_index, amount_msat, expiry_height, resolution)
                 VALUES (?1, '300', '1', 50000, 800000, 'pending')",
                params![settled_id],
            )?;
            for sql in [
                "UPDATE request_htlc SET amount_msat = 1, resolution = 'settled' WHERE chan_id = '300' AND htlc_index = '1'",
                "UPDATE request_htlc SET expiry_height = 1, resolution = 'settled' WHERE chan_id = '300' AND htlc_index = '1'",
                "UPDATE request_htlc SET chan_id = '301', resolution = 'settled' WHERE chan_id = '300' AND htlc_index = '1'",
                "UPDATE request_htlc SET htlc_index = '2', resolution = 'settled' WHERE chan_id = '300' AND htlc_index = '1'",
            ] {
                let err = conn.execute(sql, []).unwrap_err().to_string();
                assert!(
                    err.contains("request_htlc identity and terms cannot change"),
                    "expected identity trigger failure for `{sql}`, got: {err}"
                );
            }

            // 5. Deleting a request_htlc row fails the no-delete trigger.
            let del_err = conn
                .execute(
                    "DELETE FROM request_htlc WHERE chan_id = '300' AND htlc_index = '1'",
                    [],
                )
                .unwrap_err()
                .to_string();
            assert!(
                del_err.contains("request_htlc rows cannot be deleted"),
                "expected no-delete trigger failure, got: {del_err}"
            );

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn active_payment_queries_preimage_gating_and_review_transition() {
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let (reg_id, _) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Registered, 1);
            let (settling_id, settling_req) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Settling, 2);
            let (two_part_id, _) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Settling, 3);
            let (offchain_id, offchain_req) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Settling, 4);
            let (onchain_id, onchain_req) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Settling, 8);
            let _ = insert_request_in_state(conn, RequestKind::Receive, RequestState::Cancelled, 5);
            let _ = insert_request_in_state(conn, RequestKind::Receive, RequestState::Opened, 6);
            let _ = insert_request_in_state(conn, RequestKind::Receive, RequestState::Review, 7);

            let part = |chan_id, htlc_index, amount_msat| NewRequestHtlc {
                chan_id,
                htlc_index,
                amount_msat,
                expiry_height: 900_000,
            };
            let resolved = |chan_id, htlc_index, resolution, offchain| HtlcResolutionUpdate {
                chan_id,
                htlc_index,
                resolution,
                offchain,
            };
            let active_ids = |conn: &Connection| -> Result<Vec<i64>, DbError> {
                Ok(list_active_payment_requests(conn)?
                    .into_iter()
                    .map(|r| r.id)
                    .collect())
            };

            assert!(settle_request_with_htlcs(
                conn,
                two_part_id,
                &[part(10, 1, 50_000_000), part(10, 2, 50_000_000)],
                1_700_000_100
            )?);
            assert!(settle_request_with_htlcs(
                conn,
                offchain_id,
                &[part(11, 1, offchain_req.invoice_amount_msat)],
                1_700_000_100
            )?);
            assert!(settle_request_with_htlcs(
                conn,
                onchain_id,
                &[part(12, 1, onchain_req.invoice_amount_msat)],
                1_700_000_100
            )?);

            // A part settled in the channel is final: the request stays `settled` and
            // needs no more attention.
            assert_eq!(
                apply_htlc_resolutions(
                    conn,
                    offchain_id,
                    &[resolved(11, 1, HtlcResolution::Settled, true)],
                    1_700_000_110,
                )?,
                ApplyResolutionsOutcome {
                    updated_parts: 1,
                    moved_to_review: false,
                    no_part_pending: true,
                }
            );
            assert_eq!(read_state(conn, offchain_id), RequestState::Settled);

            // A part settled on-chain is not trusted as final: the request goes to `review`.
            assert_eq!(
                apply_htlc_resolutions(
                    conn,
                    onchain_id,
                    &[resolved(12, 1, HtlcResolution::Settled, false)],
                    1_700_000_110,
                )?,
                ApplyResolutionsOutcome {
                    updated_parts: 1,
                    moved_to_review: true,
                    no_part_pending: true,
                }
            );
            assert_eq!(read_state(conn, onchain_id), RequestState::Review);

            assert_eq!(
                active_ids(conn)?,
                vec![reg_id, settling_id, two_part_id],
                "registered, settling, and settled with a pending part"
            );

            // Preimage is readable ONLY for rows in `settling`.
            assert!(get_settling_preimage(conn, reg_id)?.is_none());
            assert_eq!(
                get_settling_preimage(conn, settling_id)?,
                Some(settling_req.preimage)
            );
            assert!(get_settling_preimage(conn, two_part_id)?.is_none());
            assert!(get_settling_preimage(conn, offchain_id)?.is_none());

            // One part fails while the other is still pending: the request moves to
            // `review` and stays in the active set until its last part is final.
            assert_eq!(
                apply_htlc_resolutions(
                    conn,
                    two_part_id,
                    &[resolved(10, 2, HtlcResolution::Failed, false)],
                    1_700_000_120,
                )?,
                ApplyResolutionsOutcome {
                    updated_parts: 1,
                    moved_to_review: true,
                    no_part_pending: false,
                }
            );
            assert_eq!(read_state(conn, two_part_id), RequestState::Review);
            assert_eq!(active_ids(conn)?, vec![reg_id, settling_id, two_part_id]);

            // While part 1 is still pending, the database refuses returning to `settled`.
            assert!(
                transition_request_state(
                    conn,
                    two_part_id,
                    RequestState::Review,
                    RequestState::Settled,
                    &TransitionDetails {
                        now: 1_700_000_125,
                        ..Default::default()
                    },
                )
                .is_err()
            );

            // Once part 1 settles in the channel, no part is pending so `two_part_id` leaves
            // the active set; it stays in `review` because only 50M of the 100M invoice arrived.
            assert_eq!(
                apply_htlc_resolutions(
                    conn,
                    two_part_id,
                    &[resolved(10, 1, HtlcResolution::Settled, true)],
                    1_700_000_130,
                )?,
                ApplyResolutionsOutcome {
                    updated_parts: 1,
                    moved_to_review: false,
                    no_part_pending: true,
                }
            );
            assert_eq!(read_state(conn, two_part_id), RequestState::Review);
            assert_eq!(active_ids(conn)?, vec![reg_id, settling_id]);

            // Because only 50M settled (< 100M invoice), returning to `settled` is still refused.
            assert!(
                transition_request_state(
                    conn,
                    two_part_id,
                    RequestState::Review,
                    RequestState::Settled,
                    &TransitionDetails {
                        now: 1_700_000_135,
                        ..Default::default()
                    },
                )
                .is_err()
            );

            // `onchain_id` has its full invoice settled on-chain, so an admin can return it
            // to `settled`. Re-applying its old on-chain part does not send it back to `review`.
            assert!(transition_request_state(
                conn,
                onchain_id,
                RequestState::Review,
                RequestState::Settled,
                &TransitionDetails {
                    now: 1_700_000_140,
                    ..Default::default()
                },
            )?);
            assert_eq!(
                apply_htlc_resolutions(
                    conn,
                    onchain_id,
                    &[resolved(12, 1, HtlcResolution::Settled, false)],
                    1_700_000_145,
                )?,
                ApplyResolutionsOutcome {
                    updated_parts: 0,
                    moved_to_review: false,
                    no_part_pending: true,
                }
            );
            assert_eq!(read_state(conn, onchain_id), RequestState::Settled);
            assert_eq!(active_ids(conn)?, vec![reg_id, settling_id]);

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn one_paid_request_per_wallet_one_process_per_database_and_only_the_current_schema() {
        // The index behind the "one paid request per wallet" rule refuses a second
        // `settling` row for the same wallet even when the Rust checks are bypassed.
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let first = sample_request_seq(RequestKind::Receive, 1);
            let mut second = sample_request_seq(RequestKind::Receive, 2);
            second.pubkey.clone_from(&first.pubkey);
            let first_id = insert_channel_request(conn, &first)?;
            let second_id = insert_channel_request(conn, &second)?;
            let details = TransitionDetails {
                now: 1_700_000_050,
                ..Default::default()
            };
            assert!(transition_request_state(
                conn,
                first_id,
                RequestState::Registered,
                RequestState::Settling,
                &details
            )?);
            assert!(
                transition_request_state(
                    conn,
                    second_id,
                    RequestState::Registered,
                    RequestState::Settling,
                    &details
                )
                .is_err()
            );
            assert_eq!(read_state(conn, second_id), RequestState::Registered);
            Ok(())
        })
        .unwrap();

        // A second `Db` on the same file is refused until the first is closed, also when
        // the file is reached through a symlink.
        let dir = std::env::temp_dir().join(format!(
            "dunder-lock-test-{}-{}",
            std::process::id(),
            crate::random::random_hex::<8>().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dunder.sqlite");
        let alias = dir.join("alias.sqlite");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let first = Db::open_sync(&path).unwrap();
        assert!(matches!(Db::open_sync(&path), Err(DbError::InUse { .. })));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::os::unix::fs::symlink(&path, &alias).unwrap();
            assert!(matches!(Db::open_sync(&alias), Err(DbError::InUse { .. })));
            runtime.block_on(first.close());
            drop(first);

            // Opened through the symlink, the real file's WAL (it holds preimages) is
            // still made owner-only. The WAL must be in use and hold a write: SQLite
            // replaces an empty one itself, which would hide a missing fix.
            let other = Connection::open(&path).unwrap();
            other.execute_batch("PRAGMA application_id = 1").unwrap();
            let wal = dir.join("dunder.sqlite-wal");
            assert!(fs::metadata(&wal).unwrap().len() > 0);
            fs::set_permissions(&wal, fs::Permissions::from_mode(0o644)).unwrap();
            let second = Db::open_sync(&alias).unwrap();
            assert_eq!(
                fs::metadata(&wal).unwrap().permissions().mode() & 0o777,
                0o600
            );
            runtime.block_on(second.close());
            drop(second);
            drop(other);
        }
        #[cfg(not(unix))]
        {
            let _ = &alias;
            runtime.block_on(first.close());
            drop(first);
        }

        // A database whose layout is not what this binary creates is refused at startup,
        // even though its version number is current (the initial migration is edited in
        // place before the first release).
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DROP INDEX idx_channel_request_one_paid_per_wallet")
            .unwrap();
        drop(conn);
        assert!(matches!(Db::open_sync(&path), Err(DbError::SchemaMismatch)));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_attempt_trigger_enforces_payment_finality_and_uniqueness() {
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let now = 1_700_000_100;
            let req = sample_request_seq(RequestKind::Receive, 300);
            let req_id = insert_channel_request(conn, &req)?;
            assert!(transition_request_state(
                conn,
                req_id,
                RequestState::Registered,
                RequestState::Settling,
                &TransitionDetails {
                    now,
                    ..Default::default()
                },
            )?);
            assert!(transition_request_state(
                conn,
                req_id,
                RequestState::Settling,
                RequestState::Settled,
                &TransitionDetails {
                    amount_paid_msat: Some(req.invoice_amount_msat),
                    now,
                    ..Default::default()
                },
            )?);

            // 1. Settled request with zero recorded HTLC parts cannot reserve an attempt.
            let err = reserve_channel_open_attempt(conn, &attempt_for(&req, req_id, 3001))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("at least one recorded payment part"),
                "expected no-parts trigger error, got: {err}"
            );
            assert!(list_openable_requests(conn)?.is_empty());

            // 2. Settled request with two parts where one is still pending cannot reserve.
            conn.execute(
                "INSERT INTO request_htlc (request_id, chan_id, htlc_index, amount_msat, expiry_height, resolution)
                 VALUES (?1, '100', '1', 60000000, 850144, 'pending'),
                        (?1, '100', '2', 40000000, 850144, 'pending')",
                params![req_id],
            )?;
            let outcome = apply_htlc_resolutions(
                conn,
                req_id,
                &[HtlcResolutionUpdate {
                    chan_id: 100,
                    htlc_index: 1,
                    resolution: HtlcResolution::Settled,
                    offchain: true,
                }],
                now + 1,
            )?;
            assert!(!outcome.no_part_pending);
            let err = reserve_channel_open_attempt(conn, &attempt_for(&req, req_id, 3002))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("no pending payment parts"),
                "expected pending-part trigger error, got: {err}"
            );
            assert!(list_openable_requests(conn)?.is_empty());

            // 3. Once all parts are final, request becomes openable and reserving succeeds.
            let outcome = apply_htlc_resolutions(
                conn,
                req_id,
                &[HtlcResolutionUpdate {
                    chan_id: 100,
                    htlc_index: 2,
                    resolution: HtlcResolution::Settled,
                    offchain: true,
                }],
                now + 2,
            )?;
            assert!(outcome.no_part_pending);
            let openable = list_openable_requests(conn)?;
            assert_eq!(openable.len(), 1);
            assert_eq!(openable[0].id, req_id);

            let first = reserve_channel_open_attempt(conn, &attempt_for(&req, req_id, 3003))?;
            assert_eq!(first.state, OpenAttemptState::Reserved);
            // Active attempt hides request from openable list and blocks a second reservation.
            assert!(list_openable_requests(conn)?.is_empty());
            assert!(reserve_channel_open_attempt(conn, &attempt_for(&req, req_id, 3004)).is_err());

            // Pre-send cancellation frees the request without setting failure_kind (no backoff).
            assert!(cancel_open_attempt(
                conn,
                &first.id,
                OpenAttemptState::Reserved,
                Some("pre-send cancel"),
                now + 3,
            )?);
            let failed = recent_failed_open_attempts(conn, &req.pubkey, now - 100)?;
            assert_eq!(failed.count, 0);
            assert_eq!(list_openable_requests(conn)?.len(), 1);

            // Second attempt: reserved -> sent -> unknown -> cancelled (sets failure_kind for backoff).
            let second = reserve_channel_open_attempt(conn, &attempt_for(&req, req_id, 3005))?;
            assert!(mark_open_attempt_sent(conn, &second.id, now + 4)?);
            // Never allow cancel directly from sent: not through the function, and not in
            // the database either. The baseline the release decision depends on is fixed.
            assert!(
                cancel_open_attempt(conn, &second.id, OpenAttemptState::Sent, None, now + 5)
                    .is_err()
            );
            assert!(
                conn.execute(
                    "UPDATE channel_open_attempt SET state = 'cancelled' WHERE id = ?1",
                    params![second.id],
                )
                .is_err()
            );
            assert!(
                conn.execute(
                    "UPDATE channel_open_attempt SET baseline_open_channel_points = 'changed'
                     WHERE id = ?1",
                    params![second.id],
                )
                .is_err()
            );
            assert!(mark_open_attempt_unknown(
                conn,
                &second.id,
                FailureKind::Rejected,
                Some("peer rejected"),
                now + 6,
            )?);
            // The failure kind sets the release delay, so it is fixed once recorded.
            assert!(
                conn.execute(
                    "UPDATE channel_open_attempt SET failure_kind = 'ambiguous' WHERE id = ?1",
                    params![second.id],
                )
                .is_err()
            );
            assert!(cancel_open_attempt(
                conn,
                &second.id,
                OpenAttemptState::Unknown,
                None,
                now + 70,
            )?);
            let failed = recent_failed_open_attempts(conn, &req.pubkey, now)?;
            assert_eq!(failed.count, 1);
            assert_eq!(failed.latest_updated_at, Some(now + 70));

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn finalize_open_attempt_is_atomic_across_attempt_and_request() {
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let now = 1_700_000_500;
            let (req_id, req) =
                insert_request_in_state(conn, RequestKind::Receive, RequestState::Settled, 400);
            let attempt = reserve_channel_open_attempt(conn, &attempt_for(&req, req_id, 4001))?;
            assert!(mark_open_attempt_sent(conn, &attempt.id, now + 1)?);

            // Wrong `from` state updates neither row.
            let cp = format!("{:064x}:1", 0xab);
            assert!(!finalize_open_attempt(
                conn,
                &attempt.id,
                req_id,
                OpenAttemptState::Unknown,
                &cp,
                now + 2,
            )?);
            assert_eq!(
                get_channel_open_attempt(conn, &attempt.id)?.unwrap().state,
                OpenAttemptState::Sent
            );
            assert_eq!(
                get_channel_request(conn, req_id)?.unwrap().state,
                RequestState::Settled
            );

            // Blank channel point fails and leaves both rows unchanged.
            assert!(
                finalize_open_attempt(
                    conn,
                    &attempt.id,
                    req_id,
                    OpenAttemptState::Sent,
                    "   ",
                    now + 2
                )
                .is_err()
            );

            // Valid finalize updates BOTH attempt and request together.
            assert!(finalize_open_attempt(
                conn,
                &attempt.id,
                req_id,
                OpenAttemptState::Sent,
                &cp,
                now + 3,
            )?);
            let finalized_attempt = get_channel_open_attempt(conn, &attempt.id)?.unwrap();
            assert_eq!(finalized_attempt.state, OpenAttemptState::Opened);
            assert_eq!(
                finalized_attempt.channel_point.as_deref(),
                Some(cp.as_str())
            );

            let finalized_req = get_channel_request(conn, req_id)?.unwrap();
            assert_eq!(finalized_req.state, RequestState::Opened);

            // Finalized attempt cannot be modified further.
            assert!(
                conn.execute(
                    "UPDATE channel_open_attempt SET error = 'tamper' WHERE id = ?1",
                    params![attempt.id],
                )
                .is_err()
            );

            Ok(())
        })
        .unwrap();
    }
}
