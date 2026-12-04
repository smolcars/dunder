mod migrations;
mod state;

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};

pub use migrations::LATEST_SCHEMA_VERSION;
pub use state::{FailureKind, OpenAttemptState, RequestKind, RequestState};

const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum DbError {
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
    CorruptData(String),
    LockPoisoned,
    TaskJoin(tokio::task::JoinError),
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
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
            Self::CorruptData(msg) => write!(f, "corrupt database value: {msg}"),
            Self::LockPoisoned => write!(f, "database mutex was poisoned"),
            Self::TaskJoin(err) => write!(f, "database worker task failed: {err}"),
        }
    }
}

impl std::error::Error for DbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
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

/// Cloneable SQLite handle safe for use from async code via `spawn_blocking`.
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl fmt::Debug for Db {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Db").finish_non_exhaustive()
    }
}

impl Db {
    /// Opens (or creates) a SQLite database at `path`, applies pragmas, and runs migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let mut conn = Connection::open(path)?;
        configure_and_migrate(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Opens an in-memory SQLite database, applies pragmas, and runs migrations.
    pub fn open_in_memory() -> Result<Self, DbError> {
        let mut conn = Connection::open_in_memory()?;
        configure_and_migrate(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Runs a blocking database closure on Tokio's blocking thread pool.
    pub async fn call<F, T>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&mut Connection) -> Result<T, DbError> + Send + 'static,
        T: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().map_err(|_| DbError::LockPoisoned)?;
            f(&mut guard)
        })
        .await
        .map_err(DbError::TaskJoin)?
    }

    /// Runs a synchronous database closure directly on the calling thread.
    pub fn with_conn<F, T>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&mut Connection) -> Result<T, DbError>,
    {
        let mut guard = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        f(&mut guard)
    }
}

fn configure_and_migrate(conn: &mut Connection) -> Result<(), DbError> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;",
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
    pub preimage: String,
    pub invoice: Option<String>,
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
            .field("preimage", &"[REDACTED]")
            .field("invoice_present", &self.invoice.is_some())
            .field("invoice_amount_msat", &self.invoice_amount_msat)
            .field("fee_msat", &self.fee_msat)
            .field("capacity_sat", &self.capacity_sat)
            .field("push_sat", &self.push_sat)
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Inserts a new request in the `registered` state and returns its row id.
pub fn insert_channel_request(conn: &Connection, req: &NewChannelRequest) -> Result<i64, DbError> {
    conn.execute(
        "INSERT INTO channel_request (
            kind, pubkey, payment_hash, preimage, invoice,
            invoice_amount_msat, fee_msat, capacity_sat, push_sat,
            state, created_at, expires_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?11)",
        params![
            req.kind.as_str(),
            req.pubkey,
            req.payment_hash,
            req.preimage,
            req.invoice,
            req.invoice_amount_msat,
            req.fee_msat,
            req.capacity_sat,
            req.push_sat,
            RequestState::Registered.as_str(),
            req.created_at,
            req.expires_at,
        ],
    )?;
    Ok(conn.last_insert_rowid())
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
}

pub fn insert_channel_open_attempt(
    conn: &Connection,
    attempt: &NewChannelOpenAttempt,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO channel_open_attempt (
            id, request_id, pubkey, state, capacity_sat, push_sat,
            zero_conf, taproot,
            baseline_open_channel_points, baseline_closed_channel_points,
            channel_point, failure_kind, error, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14)",
        params![
            attempt.id,
            attempt.request_id,
            attempt.pubkey,
            attempt.state.as_str(),
            attempt.capacity_sat,
            attempt.push_sat,
            i64::from(attempt.zero_conf),
            i64::from(attempt.taproot),
            attempt.baseline_open_channel_points,
            attempt.baseline_closed_channel_points,
            attempt.channel_point,
            attempt.failure_kind.map(FailureKind::as_str),
            attempt.error,
            attempt.created_at,
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_pubkey(seed: char) -> String {
        format!("02{}", std::iter::repeat_n(seed, 64).collect::<String>())
    }

    fn sample_hash(seed: char) -> String {
        std::iter::repeat_n(seed, 64).collect()
    }

    fn sample_attempt_id(seed: char) -> String {
        std::iter::repeat_n(seed, 32).collect()
    }

    fn sample_request(kind: RequestKind, seed: char) -> NewChannelRequest {
        NewChannelRequest {
            kind,
            pubkey: sample_pubkey(seed),
            payment_hash: sample_hash(seed),
            preimage: format!(
                "{}{}",
                std::iter::repeat_n(seed, 63).collect::<String>(),
                if seed == 'f' { '0' } else { 'f' }
            ),
            invoice: Some("lnbc1test".to_string()),
            invoice_amount_msat: 100_000_000,
            fee_msat: 5_000_000,
            capacity_sat: 200_000,
            push_sat: match kind {
                RequestKind::Receive => 95_000,
                RequestKind::Purchase => 0,
            },
            created_at: 1_700_000_000,
            expires_at: 1_700_000_600,
        }
    }

    fn force_state_for_test(conn: &Connection, id: i64, state: RequestState) {
        conn.execute(
            "UPDATE channel_request SET state = ?1 WHERE id = ?2",
            params![state.as_str(), id],
        )
        .unwrap();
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
            let mut seed_idx = 0u8;
            for kind in [RequestKind::Receive, RequestKind::Purchase] {
                for &from in &RequestState::ALL {
                    // A Receive request can never be in Refunded state in the DB.
                    if kind == RequestKind::Receive && from == RequestState::Refunded {
                        continue;
                    }
                    for &to in &RequestState::ALL {
                        let hex_chars = b"0123456789abcdef";
                        let c1 = hex_chars[(seed_idx as usize) % 16] as char;
                        seed_idx = seed_idx.wrapping_add(1);
                        let mut req = sample_request(kind, c1);
                        req.payment_hash = format!("{seed_idx:064x}");
                        req.preimage = format!("{:064x}", (seed_idx as u16) + 1000);
                        let id = insert_channel_request(conn, &req).unwrap();
                        force_state_for_test(conn, id, from);

                        let details = TransitionDetails {
                            now: 1_700_000_100,
                            ..Default::default()
                        };
                        let res = transition_request_state(conn, id, from, to, &details);
                        if from.can_transition_to(to, kind) {
                            assert!(res.unwrap(), "expected {kind} {from} -> {to} to succeed");
                            assert_eq!(read_state(conn, id), to);
                        } else {
                            assert!(
                                matches!(res, Err(DbError::InvalidTransition { .. })),
                                "expected {kind} {from} -> {to} to be refused, got {res:?}"
                            );
                            assert_eq!(read_state(conn, id), from);
                        }
                    }
                }
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn stale_compare_and_swap_returns_false_without_mutating() {
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let id = insert_channel_request(conn, &sample_request(RequestKind::Receive, 'a'))?;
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
    fn schema_enforces_purchase_zero_push_and_open_attempt_uniqueness() {
        let db = Db::open_in_memory().unwrap();
        db.with_conn(|conn| {
            // Purchase with non-zero push is refused by CHECK constraint.
            let mut bad_purchase = sample_request(RequestKind::Purchase, '1');
            bad_purchase.push_sat = 1;
            assert!(insert_channel_request(conn, &bad_purchase).is_err());

            // Valid requests for the same pubkey.
            let mut req1 = sample_request(RequestKind::Receive, '2');
            let req1_id = insert_channel_request(conn, &req1)?;
            req1.payment_hash = sample_hash('3');
            req1.preimage = sample_hash('4');
            let req2_id = insert_channel_request(conn, &req1)?;

            let make_attempt =
                |id: &str, request_id: i64, state: OpenAttemptState| NewChannelOpenAttempt {
                    id: id.to_string(),
                    request_id,
                    pubkey: sample_pubkey('2'),
                    state,
                    capacity_sat: 200_000,
                    push_sat: 95_000,
                    zero_conf: true,
                    taproot: true,
                    baseline_open_channel_points: "[]".to_string(),
                    baseline_closed_channel_points: "[]".to_string(),
                    channel_point: None,
                    failure_kind: None,
                    error: None,
                    created_at: 1_700_000_000,
                };

            // First active attempt succeeds.
            insert_channel_open_attempt(
                conn,
                &make_attempt(&sample_attempt_id('a'), req1_id, OpenAttemptState::Reserved),
            )?;

            // Second active attempt for the same pubkey (even for a different request) is refused.
            assert!(
                insert_channel_open_attempt(
                    conn,
                    &make_attempt(&sample_attempt_id('b'), req2_id, OpenAttemptState::Unknown),
                )
                .is_err()
            );

            // A request can have at most one 'opened' attempt.
            insert_channel_open_attempt(
                conn,
                &make_attempt(&sample_attempt_id('c'), req2_id, OpenAttemptState::Opened),
            )?;
            assert!(
                insert_channel_open_attempt(
                    conn,
                    &make_attempt(&sample_attempt_id('d'), req2_id, OpenAttemptState::Opened),
                )
                .is_err()
            );

            Ok(())
        })
        .unwrap();
    }
}
