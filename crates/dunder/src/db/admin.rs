use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::channels::{is_channel_in_attempt_baselines, parse_attempt_baselines};
use crate::lnd::ObservedChannelList;

use super::{
    AdminActionKind, ChannelOpenAttempt, DbError, HtlcResolution, OpenAttemptState, RequestKind,
    RequestState, TransitionDetails, decode_open_attempt_row, get_channel_open_attempt,
    transition_request_state,
};

/// Admin session idle timeout: 30 minutes without activity.
pub const SESSION_IDLE_TIMEOUT_SECS: i64 = 30 * 60;

/// Admin session absolute lifetime: 12 hours from creation.
pub const SESSION_ABSOLUTE_TIMEOUT_SECS: i64 = 12 * 60 * 60;

/// Minimum interval between `last_seen_at` writes on a session so ordinary reads do not
/// perform a write on every request.
pub const SESSION_TOUCH_INTERVAL_SECS: i64 = 60;

/// Stored `admin` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admin {
    pub pubkey: String,
    pub name: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertAdminOutcome {
    Inserted(Admin),
    AlreadyExists,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveAdminOutcome {
    Removed,
    NotFound,
    LastAdmin,
}

/// Result of an admin write executed through [`with_authenticated_admin_tx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminWriteOutcome<T> {
    /// The acting session was missing, its admin was removed, or either timeout elapsed
    /// before the write transaction began; nothing was written.
    Unauthorized,
    /// The session was valid at the start of the `BEGIN IMMEDIATE` transaction and the
    /// write committed.
    Done(T),
}

/// Authenticated admin session loaded from `admin_session JOIN admin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminSession {
    pub pubkey: String,
    pub name: String,
    pub created_at: i64,
    pub last_seen_at: i64,
    pub expires_at: i64,
}

impl AdminSession {
    /// Earliest Unix second at which this session will expire due to inactivity (capped by
    /// the absolute `expires_at` deadline).
    pub fn idle_expires_at(&self) -> i64 {
        self.expires_at
            .min(self.last_seen_at.saturating_add(SESSION_IDLE_TIMEOUT_SECS))
    }
}

/// Full non-secret view of a `channel_request` row for the admin API.
///
/// Intentionally omits `preimage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminChannelRequest {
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
    pub channel_point: Option<String>,
    pub note: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    pub updated_at: i64,
    pub settled_at: Option<i64>,
    pub opened_at: Option<i64>,
}

/// Stored `request_htlc` row including how lnd resolved it (`offchain`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdminRequestHtlc {
    pub chan_id: u64,
    pub htlc_index: u64,
    pub amount_msat: i64,
    pub expiry_height: u32,
    pub resolution: HtlcResolution,
    /// `None` while `pending`; `Some(true)` if resolved in-channel; `Some(false)` if on-chain.
    pub offchain: Option<bool>,
}

/// Stored `admin_action` audit row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminAction {
    pub id: i64,
    pub admin_pubkey: String,
    pub admin_name: String,
    pub action: AdminActionKind,
    pub request_id: Option<i64>,
    pub attempt_id: Option<String>,
    pub channel_point: Option<String>,
    pub amount_msat: Option<i64>,
    pub note: Option<String>,
    pub created_at: i64,
}

/// A channel point acknowledged by an admin as not belonging to an open attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcknowledgedChannel {
    pub channel_point: String,
    pub admin_pubkey: String,
    pub admin_name: String,
    pub note: String,
    pub created_at: i64,
}

/// Stored context loaded for an open attempt (for `GET /admin/api/open-attempts/<id>` and
/// prechecks before `acknowledge-channel` / `mark-opened`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminOpenAttemptContext {
    pub attempt: ChannelOpenAttempt,
    pub request_state: RequestState,
    pub has_other_active_or_opened_attempt: bool,
    pub acknowledged_channels: Vec<AcknowledgedChannel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminActionsPage {
    pub actions: Vec<AdminAction>,
    pub next_before_id: Option<i64>,
}

/// Outcome of toggling `runtime_setting.channel_opening_paused` inside an authenticated
/// admin write transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetChannelOpeningOutcome {
    pub paused: bool,
    pub changed: bool,
    pub action: Option<AdminAction>,
}

/// Outcome of recording a refund for a request inside an authenticated admin write
/// transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefundRequestOutcome {
    Refunded {
        request: Box<AdminChannelRequest>,
        action: Box<AdminAction>,
        from_state: RequestState,
        received_msat: i64,
    },
    NotFound,
    NotRefundableState {
        state: RequestState,
        kind: RequestKind,
    },
    PendingPaymentParts,
    ActiveOpenAttempt,
    /// The request's open attempts are not the ones lnd was asked about before the write.
    AttemptsChanged,
    /// The requested refund amount exceeds the sum of `settled` payment parts.
    AmountExceedsReceived {
        amount_msat: i64,
        received_msat: i128,
    },
}

/// What the refund handler reads before it asks lnd about the wallet's channels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefundPrecheck {
    pub pubkey: String,
    pub state: RequestState,
    pub kind: RequestKind,
    pub has_pending_part: bool,
    /// Every open attempt the request has ever had, in any state, ordered by `id ASC`.
    pub attempts: Vec<ChannelOpenAttempt>,
    /// Channel points acknowledged by an admin for each attempt of this request.
    pub acknowledged_by_attempt: HashMap<String, HashSet<String>>,
}

/// Outcome of acknowledging a channel on an open attempt inside an authenticated admin write
/// transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcknowledgeChannelOutcome {
    Acknowledged {
        attempt_id: String,
        request_id: i64,
        channel_point: String,
        action: Box<AdminAction>,
    },
    AlreadyAcknowledged {
        attempt_id: String,
        channel_point: String,
    },
    NotFound,
    InvalidAttemptState {
        state: OpenAttemptState,
        was_sent: bool,
    },
    RequestAlreadyFinal {
        request_id: i64,
        state: RequestState,
    },
    CorruptBaseline,
    ChannelInBaseline,
    MatchesAttempt,
}

/// Outcome of marking an open attempt (and its `settled` request) `opened` inside an
/// authenticated admin write transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkAttemptOpenedOutcome {
    Opened {
        attempt: Box<ChannelOpenAttempt>,
        request: Box<AdminChannelRequest>,
        action: Box<AdminAction>,
    },
    NotFound,
    InvalidAttemptState {
        state: OpenAttemptState,
        was_sent: bool,
    },
    RequestNotSettled {
        request_id: i64,
        state: RequestState,
    },
    OtherActiveOrOpenedAttempt,
    CorruptBaseline,
    ChannelInBaseline,
    AlreadyAcknowledged,
    ChannelPointAlreadyRecorded {
        request_id: i64,
    },
}

/// Outcome of cancelling a `settling` request whose invoice lnd no longer has, inside an
/// authenticated admin write transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelSettlingOutcome {
    Cancelled {
        request: Box<AdminChannelRequest>,
        action: Box<AdminAction>,
    },
    NotFound,
    NotSettling {
        state: RequestState,
    },
}

/// Outcome of returning a `review` request to `settled` inside an authenticated admin
/// write transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReturnToSettledOutcome {
    Returned {
        request: Box<AdminChannelRequest>,
        action: Box<AdminAction>,
    },
    NotFound,
    NotInReview {
        state: RequestState,
    },
    PendingPaymentParts,
    InsufficientSettledAmount {
        settled_msat: i128,
        invoice_amount_msat: i64,
    },
    ActiveOpenAttempt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminRequestDetail {
    pub request: AdminChannelRequest,
    /// Sum of the request's `request_htlc` parts recorded as `settled` (integer msat).
    pub received_msat: i64,
    pub htlcs: Vec<AdminRequestHtlc>,
    pub htlcs_truncated: bool,
    pub open_attempts: Vec<ChannelOpenAttempt>,
    pub open_attempts_truncated: bool,
    pub actions: Vec<AdminAction>,
    pub actions_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminRequestsPage {
    pub requests: Vec<AdminChannelRequest>,
    pub next_before_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAttemptCursor {
    pub created_at: i64,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminOpenAttemptsPage {
    pub open_attempts: Vec<ChannelOpenAttempt>,
    pub next_cursor: Option<OpenAttemptCursor>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdminOverview {
    pub registered: u64,
    pub settling: u64,
    pub settled: u64,
    pub opened: u64,
    pub cancelled: u64,
    pub review: u64,
    pub refunded: u64,
    pub owed_receive_push_sat: u64,
    pub unknown_open_attempt_count: u64,
}

/// Seconds per UTC day (integer arithmetic; no leap seconds in Unix time).
pub const SECS_PER_DAY: i64 = 86_400;

/// Default window for `GET /admin/api/stats/daily`.
pub const DEFAULT_DAILY_STATS_DAYS: u32 = 30;

/// Largest window accepted by `GET /admin/api/stats/daily`.
pub const MAX_DAILY_STATS_DAYS: u32 = 90;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DailyKindCounts {
    pub receive: u64,
    pub purchase: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DailyStatsDay {
    pub day_start_unix: i64,
    pub requests_created: DailyKindCounts,
    pub channels_opened: DailyKindCounts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminDailyStats {
    pub days: u32,
    pub generated_at: i64,
    pub daily: Vec<DailyStatsDay>,
}

/// Returns true iff `pubkey` exists in the `admin` table.
pub fn is_admin(conn: &Connection, pubkey: &str) -> Result<bool, DbError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM admin WHERE pubkey = ?1",
            params![pubkey],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Lists configured admins ordered by `created_at ASC, pubkey ASC`, bounded by `limit`.
pub fn list_admins(conn: &Connection, limit: usize) -> Result<Vec<Admin>, DbError> {
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(
        "SELECT pubkey, name, created_at
         FROM admin
         ORDER BY created_at ASC, pubkey ASC
         LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![limit_i64], |row| {
        Ok(Admin {
            pubkey: row.get(0)?,
            name: row.get(1)?,
            created_at: row.get(2)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Inserts a new admin inside an existing `BEGIN IMMEDIATE` transaction, returning
/// `AlreadyExists` if `pubkey` is already present.
pub fn insert_admin_in_tx(
    tx: &Transaction<'_>,
    pubkey: &str,
    name: &str,
    now: i64,
) -> Result<InsertAdminOutcome, DbError> {
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM admin WHERE pubkey = ?1",
            params![pubkey],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return Ok(InsertAdminOutcome::AlreadyExists);
    }
    tx.execute(
        "INSERT INTO admin (pubkey, name, created_at) VALUES (?1, ?2, ?3)",
        params![pubkey, name, now],
    )?;
    Ok(InsertAdminOutcome::Inserted(Admin {
        pubkey: pubkey.to_string(),
        name: name.to_string(),
        created_at: now,
    }))
}

/// Inserts a new admin inside `BEGIN IMMEDIATE`, returning `AlreadyExists` if `pubkey`
/// is already present.
pub fn insert_admin(
    conn: &mut Connection,
    pubkey: &str,
    name: &str,
    now: i64,
) -> Result<InsertAdminOutcome, DbError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let outcome = insert_admin_in_tx(&tx, pubkey, name, now)?;
    if matches!(outcome, InsertAdminOutcome::Inserted(_)) {
        tx.commit()?;
    }
    Ok(outcome)
}

/// Removes `pubkey` from `admin` inside an existing `BEGIN IMMEDIATE` transaction
/// (cascading to `admin_session`).
///
/// When `keep_at_least_one` is true, refuses with [`RemoveAdminOutcome::LastAdmin`] if
/// deleting `pubkey` would leave zero admins.
pub fn remove_admin_in_tx(
    tx: &Transaction<'_>,
    pubkey: &str,
    keep_at_least_one: bool,
) -> Result<RemoveAdminOutcome, DbError> {
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM admin WHERE pubkey = ?1",
            params![pubkey],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Ok(RemoveAdminOutcome::NotFound);
    }
    if keep_at_least_one {
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM admin", [], |row| row.get(0))?;
        if count <= 1 {
            return Ok(RemoveAdminOutcome::LastAdmin);
        }
    }
    tx.execute("DELETE FROM admin WHERE pubkey = ?1", params![pubkey])?;
    Ok(RemoveAdminOutcome::Removed)
}

/// Removes `pubkey` from `admin` inside `BEGIN IMMEDIATE` (cascading to `admin_session`).
///
/// When `keep_at_least_one` is true, refuses with [`RemoveAdminOutcome::LastAdmin`] if
/// deleting `pubkey` would leave zero admins.
pub fn remove_admin(
    conn: &mut Connection,
    pubkey: &str,
    keep_at_least_one: bool,
) -> Result<RemoveAdminOutcome, DbError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let outcome = remove_admin_in_tx(&tx, pubkey, keep_at_least_one)?;
    if outcome == RemoveAdminOutcome::Removed {
        tx.commit()?;
    }
    Ok(outcome)
}

fn load_admin_session(
    conn: &Connection,
    token_hash: &str,
) -> Result<Option<AdminSession>, DbError> {
    conn.query_row(
        "SELECT s.pubkey, a.name, s.created_at, s.last_seen_at, s.expires_at
         FROM admin_session s
         INNER JOIN admin a ON a.pubkey = s.pubkey
         WHERE s.token_hash = ?1",
        params![token_hash],
        |row| {
            Ok(AdminSession {
                pubkey: row.get(0)?,
                name: row.get(1)?,
                created_at: row.get(2)?,
                last_seen_at: row.get(3)?,
                expires_at: row.get(4)?,
            })
        },
    )
    .optional()
    .map_err(DbError::from)
}

fn session_is_active_at(session: &AdminSession, now: i64) -> bool {
    let idle_cutoff = now.saturating_sub(SESSION_IDLE_TIMEOUT_SECS);
    now < session.expires_at && session.last_seen_at > idle_cutoff
}

/// Executes an admin write inside a single `BEGIN IMMEDIATE` transaction after re-verifying
/// that `token_hash` still names an active session belonging to an existing admin within
/// both timeouts.
///
/// `clock` is read after the write transaction is held, so time spent waiting for the
/// database (the queue of jobs, another writer's lock) counts against the session: a write
/// that was queued before a timeout and gets the lock after it is refused. The same time is
/// passed to `write` for the rows it stamps.
///
/// If the session was deleted, its admin was removed, or either timeout elapsed while the
/// request was in flight, the closure is not called, nothing is written, and
/// [`AdminWriteOutcome::Unauthorized`] is returned.
pub fn with_authenticated_admin_tx<T, F>(
    conn: &mut Connection,
    token_hash: &str,
    clock: &dyn Fn() -> i64,
    write: F,
) -> Result<AdminWriteOutcome<T>, DbError>
where
    F: FnOnce(&Transaction<'_>, &AdminSession, i64) -> Result<T, DbError>,
{
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = clock();
    let Some(session) = load_admin_session(&tx, token_hash)? else {
        return Ok(AdminWriteOutcome::Unauthorized);
    };
    if !session_is_active_at(&session, now) {
        return Ok(AdminWriteOutcome::Unauthorized);
    }
    let result = write(&tx, &session, now)?;
    tx.commit()?;
    Ok(AdminWriteOutcome::Done(result))
}

fn delete_expired_sessions(conn: &Connection, now: i64) -> Result<(), DbError> {
    let idle_cutoff = now.saturating_sub(SESSION_IDLE_TIMEOUT_SECS);
    conn.execute(
        "DELETE FROM admin_session WHERE expires_at <= ?1 OR last_seen_at <= ?2",
        params![now, idle_cutoff],
    )?;
    Ok(())
}

/// Creates a new `admin_session` for `pubkey` if `pubkey` still exists in `admin`,
/// sweeping expired sessions in the same transaction. The session starts at the time
/// `clock` gives once the write lock is held.
pub fn create_admin_session(
    conn: &mut Connection,
    token_hash: &str,
    pubkey: &str,
    clock: &dyn Fn() -> i64,
) -> Result<Option<AdminSession>, DbError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = clock();
    delete_expired_sessions(&tx, now)?;

    let name: Option<String> = tx
        .query_row(
            "SELECT name FROM admin WHERE pubkey = ?1",
            params![pubkey],
            |row| row.get(0),
        )
        .optional()?;
    let Some(name) = name else {
        tx.commit()?;
        return Ok(None);
    };

    let expires_at = now.saturating_add(SESSION_ABSOLUTE_TIMEOUT_SECS);
    tx.execute(
        "INSERT INTO admin_session (token_hash, pubkey, created_at, last_seen_at, expires_at)
         VALUES (?1, ?2, ?3, ?3, ?4)",
        params![token_hash, pubkey, now, expires_at],
    )?;
    tx.commit()?;
    Ok(Some(AdminSession {
        pubkey: pubkey.to_string(),
        name,
        created_at: now,
        last_seen_at: now,
        expires_at,
    }))
}

/// Authenticates an admin session by its SHA-256 `token_hash`.
///
/// `clock` is read here, with the connection already in hand, and not by the caller: a
/// request that arrived before a timeout and waited for the database past it is refused.
/// The write that refreshes `last_seen_at` reads `clock` again once it holds the write
/// lock, and judges the session by that time, so a session cannot be renewed after it
/// has expired.
///
/// Enforces:
/// - The owning admin still exists (`INNER JOIN admin`).
/// - Absolute expiry (`now < expires_at`) and idle expiry
///   (`now < last_seen_at + SESSION_IDLE_TIMEOUT_SECS`).
/// - `last_seen_at` is written only when `refresh_last_seen` is true (a request proven to
///   come from our own origin) and at most once every [`SESSION_TOUCH_INTERVAL_SECS`]
///   seconds so reads within that window perform no database writes.
/// - Expired session rows are swept whenever a session row is touched or an expired row is
///   encountered.
pub fn authenticate_admin_session(
    conn: &mut Connection,
    token_hash: &str,
    clock: &dyn Fn() -> i64,
    refresh_last_seen: bool,
) -> Result<Option<AdminSession>, DbError> {
    let now = clock();
    let Some(mut session) = load_admin_session(conn, token_hash)? else {
        return Ok(None);
    };

    if !session_is_active_at(&session, now) {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        delete_expired_sessions(&tx, clock())?;
        tx.commit()?;
        return Ok(None);
    }

    if refresh_last_seen && refresh_is_due(&session, now) {
        // Everything is judged again with the write lock held: by the time read now, and
        // on the row as it is now.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = clock();
        delete_expired_sessions(&tx, now)?;
        let Some(mut current) = load_admin_session(&tx, token_hash)? else {
            tx.commit()?;
            return Ok(None);
        };
        if refresh_is_due(&current, now) {
            tx.execute(
                "UPDATE admin_session SET last_seen_at = ?1 WHERE token_hash = ?2",
                params![now, token_hash],
            )?;
            current.last_seen_at = now;
        }
        tx.commit()?;
        session = current;
    }

    Ok(Some(session))
}

/// Whether `last_seen_at` should be written at `now`: at most once every
/// [`SESSION_TOUCH_INTERVAL_SECS`], and never to an earlier time.
fn refresh_is_due(session: &AdminSession, now: i64) -> bool {
    now >= session
        .last_seen_at
        .saturating_add(SESSION_TOUCH_INTERVAL_SECS)
}

/// Deletes a session by `token_hash` and sweeps expired sessions.
pub fn delete_admin_session(
    conn: &mut Connection,
    token_hash: &str,
    clock: &dyn Fn() -> i64,
) -> Result<bool, DbError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = clock();
    let deleted = tx.execute(
        "DELETE FROM admin_session WHERE token_hash = ?1",
        params![token_hash],
    )?;
    delete_expired_sessions(&tx, now)?;
    tx.commit()?;
    Ok(deleted > 0)
}

fn decode_admin_request_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<AdminChannelRequest, DbError>> {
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
    let channel_point: Option<String> = row.get(12)?;
    let note: Option<String> = row.get(13)?;
    let created_at: i64 = row.get(14)?;
    let expires_at: i64 = row.get(15)?;
    let updated_at: i64 = row.get(16)?;
    let settled_at: Option<i64> = row.get(17)?;
    let opened_at: Option<i64> = row.get(18)?;

    let parsed = (|| -> Result<AdminChannelRequest, DbError> {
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
        Ok(AdminChannelRequest {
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
            channel_point,
            note,
            created_at,
            expires_at,
            updated_at,
            settled_at,
            opened_at,
        })
    })();

    Ok(parsed)
}

const ADMIN_REQUEST_SELECT: &str = "SELECT id, kind, pubkey, payment_hash, invoice, lnd_add_index,
        invoice_amount_msat, fee_msat, capacity_sat, push_sat,
        state, amount_paid_msat, channel_point, note,
        created_at, expires_at, updated_at, settled_at, opened_at
 FROM channel_request";

/// Lists channel requests newest first (`id DESC`), optionally filtered by `state` and/or
/// `pubkey`, paged by `before_id` with a bounded `limit`. Never queries `preimage`.
pub fn list_admin_requests(
    conn: &Connection,
    state: Option<RequestState>,
    pubkey: Option<&str>,
    before_id: Option<i64>,
    limit: usize,
) -> Result<AdminRequestsPage, DbError> {
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut requests = Vec::new();

    match (state, pubkey, before_id) {
        (None, None, None) => {
            let mut stmt =
                conn.prepare(&format!("{ADMIN_REQUEST_SELECT} ORDER BY id DESC LIMIT ?1"))?;
            for row in stmt.query_map(params![fetch_limit], decode_admin_request_row)? {
                requests.push(row??);
            }
        }
        (None, None, Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "{ADMIN_REQUEST_SELECT} WHERE id < ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            for row in stmt.query_map(params![cursor, fetch_limit], decode_admin_request_row)? {
                requests.push(row??);
            }
        }
        (Some(st), None, None) => {
            let mut stmt = conn.prepare(&format!(
                "{ADMIN_REQUEST_SELECT} WHERE state = ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            for row in
                stmt.query_map(params![st.as_str(), fetch_limit], decode_admin_request_row)?
            {
                requests.push(row??);
            }
        }
        (Some(st), None, Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "{ADMIN_REQUEST_SELECT} WHERE state = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3"
            ))?;
            for row in stmt.query_map(
                params![st.as_str(), cursor, fetch_limit],
                decode_admin_request_row,
            )? {
                requests.push(row??);
            }
        }
        (None, Some(pk), None) => {
            let mut stmt = conn.prepare(&format!(
                "{ADMIN_REQUEST_SELECT} WHERE pubkey = ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            for row in stmt.query_map(params![pk, fetch_limit], decode_admin_request_row)? {
                requests.push(row??);
            }
        }
        (None, Some(pk), Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "{ADMIN_REQUEST_SELECT} WHERE pubkey = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3"
            ))?;
            for row in stmt.query_map(params![pk, cursor, fetch_limit], decode_admin_request_row)? {
                requests.push(row??);
            }
        }
        (Some(st), Some(pk), None) => {
            let mut stmt = conn.prepare(&format!(
                "{ADMIN_REQUEST_SELECT} WHERE pubkey = ?1 AND state = ?2 ORDER BY id DESC LIMIT ?3"
            ))?;
            for row in stmt.query_map(
                params![pk, st.as_str(), fetch_limit],
                decode_admin_request_row,
            )? {
                requests.push(row??);
            }
        }
        (Some(st), Some(pk), Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "{ADMIN_REQUEST_SELECT} WHERE pubkey = ?1 AND state = ?2 AND id < ?3 ORDER BY id DESC LIMIT ?4"
            ))?;
            for row in stmt.query_map(
                params![pk, st.as_str(), cursor, fetch_limit],
                decode_admin_request_row,
            )? {
                requests.push(row??);
            }
        }
    }

    let next_before_id = if requests.len() > limit {
        requests.truncate(limit);
        requests.last().map(|r| r.id)
    } else {
        None
    };

    Ok(AdminRequestsPage {
        requests,
        next_before_id,
    })
}

/// Loads one channel request by id (without `preimage`) along with its `request_htlc` parts,
/// `channel_open_attempt` rows, and `admin_action` rows.
pub fn get_admin_request_detail(
    conn: &Connection,
    request_id: i64,
    max_htlcs: usize,
    max_attempts: usize,
    max_actions: usize,
) -> Result<Option<AdminRequestDetail>, DbError> {
    let request = conn
        .query_row(
            &format!("{ADMIN_REQUEST_SELECT} WHERE id = ?1"),
            params![request_id],
            decode_admin_request_row,
        )
        .optional()?
        .transpose()?;

    let Some(request) = request else {
        return Ok(None);
    };

    let received_msat = settled_htlcs_sum_i64(conn, request_id)?;
    let (htlcs, htlcs_truncated) = list_admin_request_htlcs(conn, request_id, max_htlcs)?;
    let (open_attempts, open_attempts_truncated) =
        list_request_open_attempts(conn, request_id, max_attempts)?;
    let (actions, actions_truncated) = list_request_admin_actions(conn, request_id, max_actions)?;

    Ok(Some(AdminRequestDetail {
        request,
        received_msat,
        htlcs,
        htlcs_truncated,
        open_attempts,
        open_attempts_truncated,
        actions,
        actions_truncated,
    }))
}

fn list_admin_request_htlcs(
    conn: &Connection,
    request_id: i64,
    limit: usize,
) -> Result<(Vec<AdminRequestHtlc>, bool), DbError> {
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(
        "SELECT chan_id, htlc_index, amount_msat, expiry_height, resolution, offchain
         FROM request_htlc
         WHERE request_id = ?1
         ORDER BY chan_id ASC, htlc_index ASC
         LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![request_id, fetch_limit], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, Option<i64>>(5)?,
        ))
    })?;

    let mut out = Vec::new();
    for row in rows {
        let (chan_id_str, htlc_index_str, amount_msat, expiry_height_i64, res_str, offchain_raw) =
            row?;
        let chan_id = chan_id_str.parse::<u64>().map_err(|_| {
            DbError::CorruptData(format!(
                "invalid chan_id {chan_id_str:?} on request {request_id}"
            ))
        })?;
        let htlc_index = htlc_index_str.parse::<u64>().map_err(|_| {
            DbError::CorruptData(format!(
                "invalid htlc_index {htlc_index_str:?} on request {request_id}"
            ))
        })?;
        let expiry_height = u32::try_from(expiry_height_i64).map_err(|_| {
            DbError::CorruptData(format!(
                "invalid expiry_height {expiry_height_i64} on request {request_id}"
            ))
        })?;
        let resolution = HtlcResolution::parse(&res_str).ok_or_else(|| {
            DbError::CorruptData(format!(
                "unknown request_htlc resolution {res_str:?} on request {request_id}"
            ))
        })?;
        let offchain = offchain_raw
            .map(|v| match v {
                0 => Ok(false),
                1 => Ok(true),
                _ => Err(DbError::CorruptData(format!(
                    "invalid offchain value {v} on request {request_id}"
                ))),
            })
            .transpose()?;
        out.push(AdminRequestHtlc {
            chan_id,
            htlc_index,
            amount_msat,
            expiry_height,
            resolution,
            offchain,
        });
    }
    let truncated = out.len() > limit;
    if truncated {
        out.truncate(limit);
    }
    Ok((out, truncated))
}

fn list_request_open_attempts(
    conn: &Connection,
    request_id: i64,
    limit: usize,
) -> Result<(Vec<ChannelOpenAttempt>, bool), DbError> {
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(
        "SELECT id, request_id, pubkey, state, capacity_sat, push_sat,
                zero_conf, taproot, baseline_open_channel_points,
                baseline_closed_channel_points, channel_point, failure_kind,
                error, created_at, updated_at
         FROM channel_open_attempt
         WHERE request_id = ?1
         ORDER BY created_at DESC, id DESC
         LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![request_id, fetch_limit], decode_open_attempt_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    let truncated = out.len() > limit;
    if truncated {
        out.truncate(limit);
    }
    Ok((out, truncated))
}

const ADMIN_OPEN_ATTEMPT_SELECT: &str =
    "SELECT id, request_id, pubkey, state, capacity_sat, push_sat,
        zero_conf, taproot, baseline_open_channel_points,
        baseline_closed_channel_points, channel_point, failure_kind,
        error, created_at, updated_at
 FROM channel_open_attempt";

/// Lists channel open attempts newest first (`created_at DESC, id DESC`), optionally
/// filtered by `state` and paged with a `(created_at, id)` cursor.
pub fn list_admin_open_attempts(
    conn: &Connection,
    state: Option<OpenAttemptState>,
    cursor: Option<&OpenAttemptCursor>,
    limit: usize,
) -> Result<AdminOpenAttemptsPage, DbError> {
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut open_attempts = Vec::new();

    match (state, cursor) {
        (None, None) => {
            let mut stmt = conn.prepare(&format!(
                "{ADMIN_OPEN_ATTEMPT_SELECT} ORDER BY created_at DESC, id DESC LIMIT ?1"
            ))?;
            for row in stmt.query_map(params![fetch_limit], decode_open_attempt_row)? {
                open_attempts.push(row??);
            }
        }
        (None, Some(cur)) => {
            let mut stmt = conn.prepare(&format!(
                "{ADMIN_OPEN_ATTEMPT_SELECT}
                 WHERE (created_at, id) < (?1, ?2)
                 ORDER BY created_at DESC, id DESC
                 LIMIT ?3"
            ))?;
            for row in stmt.query_map(
                params![cur.created_at, cur.id, fetch_limit],
                decode_open_attempt_row,
            )? {
                open_attempts.push(row??);
            }
        }
        (Some(st), None) => {
            let mut stmt = conn.prepare(&format!(
                "{ADMIN_OPEN_ATTEMPT_SELECT}
                 WHERE state = ?1
                 ORDER BY created_at DESC, id DESC
                 LIMIT ?2"
            ))?;
            for row in stmt.query_map(params![st.as_str(), fetch_limit], decode_open_attempt_row)? {
                open_attempts.push(row??);
            }
        }
        (Some(st), Some(cur)) => {
            let mut stmt = conn.prepare(&format!(
                "{ADMIN_OPEN_ATTEMPT_SELECT}
                 WHERE state = ?1 AND (created_at, id) < (?2, ?3)
                 ORDER BY created_at DESC, id DESC
                 LIMIT ?4"
            ))?;
            for row in stmt.query_map(
                params![st.as_str(), cur.created_at, cur.id, fetch_limit],
                decode_open_attempt_row,
            )? {
                open_attempts.push(row??);
            }
        }
    }

    let next_cursor = if open_attempts.len() > limit {
        open_attempts.truncate(limit);
        open_attempts.last().map(|a| OpenAttemptCursor {
            created_at: a.created_at,
            id: a.id.clone(),
        })
    } else {
        None
    };

    Ok(AdminOpenAttemptsPage {
        open_attempts,
        next_cursor,
    })
}

/// Computes the dashboard overview counts and owed receive-push sum.
pub fn get_admin_overview(conn: &Connection) -> Result<AdminOverview, DbError> {
    let mut overview = AdminOverview::default();
    {
        let mut stmt = conn.prepare(
            "SELECT state, COUNT(*)
             FROM channel_request
             GROUP BY state",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (state_str, count_i64) = row?;
            let count = u64::try_from(count_i64).map_err(|_| {
                DbError::CorruptData(format!("negative request state count {count_i64}"))
            })?;
            let state = RequestState::parse(&state_str).ok_or_else(|| {
                DbError::CorruptData(format!("unknown request state {state_str:?}"))
            })?;
            match state {
                RequestState::Registered => overview.registered = count,
                RequestState::Settling => overview.settling = count,
                RequestState::Settled => overview.settled = count,
                RequestState::Opened => overview.opened = count,
                RequestState::Cancelled => overview.cancelled = count,
                RequestState::Review => overview.review = count,
                RequestState::Refunded => overview.refunded = count,
            }
        }
    }

    let owed_push_i64: i64 = conn.query_row(
        "SELECT COALESCE(SUM(push_sat), 0)
         FROM channel_request
         WHERE state = 'settled' AND kind = 'receive'",
        [],
        |row| row.get(0),
    )?;
    overview.owed_receive_push_sat = u64::try_from(owed_push_i64).map_err(|_| {
        DbError::CorruptData(format!("negative owed receive push sum {owed_push_i64}"))
    })?;

    let unknown_i64: i64 = conn.query_row(
        "SELECT COUNT(*)
         FROM channel_open_attempt
         WHERE state = 'unknown'",
        [],
        |row| row.get(0),
    )?;
    overview.unknown_open_attempt_count = u64::try_from(unknown_i64).map_err(|_| {
        DbError::CorruptData(format!("negative unknown open attempt count {unknown_i64}"))
    })?;

    Ok(overview)
}

const DAILY_STATS_CREATED_SQL: &str =
    "SELECT (created_at - ?1) / 86400 AS day_offset, kind, COUNT(*)
     FROM channel_request
     WHERE created_at >= ?1 AND created_at < ?2
     GROUP BY day_offset, kind";

const DAILY_STATS_OPENED_SQL: &str = "SELECT (opened_at - ?1) / 86400 AS day_offset, kind, COUNT(*)
     FROM channel_request
     WHERE opened_at IS NOT NULL AND opened_at >= ?1 AND opened_at < ?2
     GROUP BY day_offset, kind";

/// Counts requests created and channels opened per UTC day over the last `days` UTC days
/// ending with the UTC day of `now`, oldest first, with zeros for days with no activity.
///
/// Uses integer division (`unix_seconds / 86400`) and reads only rows inside the window via
/// `idx_channel_request_created_at_kind` and `idx_channel_request_opened_at_kind`.
pub fn get_admin_daily_stats(
    conn: &Connection,
    days: u32,
    now: i64,
) -> Result<AdminDailyStats, DbError> {
    if !(1..=MAX_DAILY_STATS_DAYS).contains(&days) {
        return Err(DbError::CorruptData(format!(
            "daily stats days out of range: {days}"
        )));
    }

    let today_day = now.div_euclid(SECS_PER_DAY);
    let start_day = today_day - i64::from(days - 1);
    let window_start = start_day.saturating_mul(SECS_PER_DAY);
    let window_end = (today_day + 1).saturating_mul(SECS_PER_DAY);

    let mut daily: Vec<DailyStatsDay> = (0..i64::from(days))
        .map(|offset| DailyStatsDay {
            day_start_unix: (start_day + offset).saturating_mul(SECS_PER_DAY),
            requests_created: DailyKindCounts::default(),
            channels_opened: DailyKindCounts::default(),
        })
        .collect();

    let mut load_counts = |sql: &str, opened: bool| -> Result<(), DbError> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params![window_start, window_end], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (day_offset, kind_str, count_i64) = row?;
            let idx = usize::try_from(day_offset)
                .ok()
                .filter(|&i| i < daily.len())
                .ok_or_else(|| {
                    DbError::CorruptData(format!(
                        "daily stats day_offset out of range: {day_offset}"
                    ))
                })?;
            let count = u64::try_from(count_i64).map_err(|_| {
                DbError::CorruptData(format!("negative daily stats count {count_i64}"))
            })?;
            let kind = RequestKind::parse(&kind_str).ok_or_else(|| {
                DbError::CorruptData(format!("unknown request kind {kind_str:?}"))
            })?;
            let target = if opened {
                &mut daily[idx].channels_opened
            } else {
                &mut daily[idx].requests_created
            };
            match kind {
                RequestKind::Receive => target.receive = count,
                RequestKind::Purchase => target.purchase = count,
            }
        }
        Ok(())
    };

    load_counts(DAILY_STATS_CREATED_SQL, false)?;
    load_counts(DAILY_STATS_OPENED_SQL, true)?;

    Ok(AdminDailyStats {
        days,
        generated_at: now,
        daily,
    })
}

/// Reads the persisted runtime pause flag from `runtime_setting`.
pub fn is_channel_opening_paused(conn: &Connection) -> Result<bool, DbError> {
    let paused: i64 = conn
        .query_row(
            "SELECT channel_opening_paused FROM runtime_setting WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| DbError::CorruptData("missing runtime_setting row".to_string()))?;
    match paused {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(DbError::CorruptData(format!(
            "invalid runtime_setting.channel_opening_paused value {other}"
        ))),
    }
}

fn decode_admin_action_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<AdminAction, DbError>> {
    let id: i64 = row.get(0)?;
    let admin_pubkey: String = row.get(1)?;
    let admin_name: String = row.get(2)?;
    let action_str: String = row.get(3)?;
    let request_id: Option<i64> = row.get(4)?;
    let attempt_id: Option<String> = row.get(5)?;
    let channel_point: Option<String> = row.get(6)?;
    let amount_msat: Option<i64> = row.get(7)?;
    let note: Option<String> = row.get(8)?;
    let created_at: i64 = row.get(9)?;

    let parsed = AdminActionKind::parse(&action_str)
        .ok_or_else(|| DbError::CorruptData(format!("unknown admin_action {action_str:?}")))
        .map(|action| AdminAction {
            id,
            admin_pubkey,
            admin_name,
            action,
            request_id,
            attempt_id,
            channel_point,
            amount_msat,
            note,
            created_at,
        });
    Ok(parsed)
}

const ADMIN_ACTION_SELECT: &str =
    "SELECT id, admin_pubkey, admin_name, action, request_id, attempt_id, channel_point, amount_msat, note, created_at
 FROM admin_action";

/// Lists recorded admin actions newest first (`id DESC`), paged by `before_id`.
pub fn list_admin_actions(
    conn: &Connection,
    before_id: Option<i64>,
    limit: usize,
) -> Result<AdminActionsPage, DbError> {
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut actions = Vec::new();
    match before_id {
        None => {
            let mut stmt =
                conn.prepare(&format!("{ADMIN_ACTION_SELECT} ORDER BY id DESC LIMIT ?1"))?;
            for row in stmt.query_map(params![fetch_limit], decode_admin_action_row)? {
                actions.push(row??);
            }
        }
        Some(cursor) => {
            let mut stmt = conn.prepare(&format!(
                "{ADMIN_ACTION_SELECT} WHERE id < ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            for row in stmt.query_map(params![cursor, fetch_limit], decode_admin_action_row)? {
                actions.push(row??);
            }
        }
    }

    let next_before_id = if actions.len() > limit {
        actions.truncate(limit);
        actions.last().map(|a| a.id)
    } else {
        None
    };

    Ok(AdminActionsPage {
        actions,
        next_before_id,
    })
}

fn list_request_admin_actions(
    conn: &Connection,
    request_id: i64,
    limit: usize,
) -> Result<(Vec<AdminAction>, bool), DbError> {
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(&format!(
        "{ADMIN_ACTION_SELECT} WHERE request_id = ?1 ORDER BY id DESC LIMIT ?2"
    ))?;
    let mut out = Vec::new();
    for row in stmt.query_map(params![request_id, fetch_limit], decode_admin_action_row)? {
        out.push(row??);
    }
    let truncated = out.len() > limit;
    if truncated {
        out.truncate(limit);
    }
    Ok((out, truncated))
}

#[allow(clippy::too_many_arguments)]
fn insert_admin_action_in_tx(
    tx: &Transaction<'_>,
    session: &AdminSession,
    action: AdminActionKind,
    request_id: Option<i64>,
    attempt_id: Option<&str>,
    channel_point: Option<&str>,
    amount_msat: Option<i64>,
    note: Option<&str>,
    now: i64,
) -> Result<AdminAction, DbError> {
    tx.execute(
        "INSERT INTO admin_action (
            admin_pubkey, admin_name, action, request_id, attempt_id, channel_point, amount_msat, note, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            session.pubkey,
            session.name,
            action.as_str(),
            request_id,
            attempt_id,
            channel_point,
            amount_msat,
            note,
            now
        ],
    )?;
    let id = tx.last_insert_rowid();
    Ok(AdminAction {
        id,
        admin_pubkey: session.pubkey.clone(),
        admin_name: session.name.clone(),
        action,
        request_id,
        attempt_id: attempt_id.map(str::to_string),
        channel_point: channel_point.map(str::to_string),
        amount_msat,
        note: note.map(str::to_string),
        created_at: now,
    })
}

/// Sums the `amount_msat` of every `request_htlc` part of `request_id` recorded as `settled`
/// in 128-bit integer arithmetic (no floating point, no `i64` overflow).
fn settled_htlcs_sum_msat(conn: &Connection, request_id: i64) -> Result<i128, DbError> {
    let mut settled_msat: i128 = 0;
    let mut stmt = conn.prepare(
        "SELECT amount_msat FROM request_htlc
         WHERE request_id = ?1 AND resolution = 'settled'",
    )?;
    let rows = stmt.query_map(params![request_id], |row| row.get::<_, i64>(0))?;
    for row in rows {
        let amt = row?;
        if amt < 0 {
            return Err(DbError::CorruptData(format!(
                "negative settled HTLC amount {amt} on request {request_id}"
            )));
        }
        settled_msat += i128::from(amt);
    }
    Ok(settled_msat)
}

fn settled_htlcs_sum_i64(conn: &Connection, request_id: i64) -> Result<i64, DbError> {
    let sum = settled_htlcs_sum_msat(conn, request_id)?;
    i64::try_from(sum).map_err(|_| {
        DbError::CorruptData(format!(
            "settled HTLC sum {sum} msat on request {request_id} exceeds i64::MAX"
        ))
    })
}

fn load_admin_request(
    conn: &Connection,
    request_id: i64,
) -> Result<Option<AdminChannelRequest>, DbError> {
    conn.query_row(
        &format!("{ADMIN_REQUEST_SELECT} WHERE id = ?1"),
        params![request_id],
        decode_admin_request_row,
    )
    .optional()?
    .transpose()
}

fn has_pending_htlc_part(conn: &Connection, request_id: i64) -> Result<bool, DbError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM request_htlc
             WHERE request_id = ?1 AND resolution = 'pending'
             LIMIT 1",
            params![request_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn has_active_or_opened_attempt(conn: &Connection, request_id: i64) -> Result<bool, DbError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM channel_open_attempt
             WHERE request_id = ?1
               AND state IN ('reserved', 'sent', 'unknown', 'opened')
             LIMIT 1",
            params![request_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Sets `runtime_setting.channel_opening_paused` inside an authenticated
/// [`with_authenticated_admin_tx`] transaction and inserts an `admin_action` row when the
/// value changes.
///
/// Setting the value it already has is a no-op and writes no `admin_action` row.
pub fn set_channel_opening_paused_in_tx(
    tx: &Transaction<'_>,
    session: &AdminSession,
    paused: bool,
    note: Option<&str>,
    now: i64,
) -> Result<SetChannelOpeningOutcome, DbError> {
    let current = is_channel_opening_paused(tx)?;
    if current == paused {
        return Ok(SetChannelOpeningOutcome {
            paused,
            changed: false,
            action: None,
        });
    }

    let updated = tx.execute(
        "UPDATE runtime_setting
         SET channel_opening_paused = ?1, updated_at = ?2
         WHERE id = 1",
        params![i64::from(paused), now],
    )?;
    if updated != 1 {
        return Err(DbError::CorruptData(
            "runtime_setting row missing during update".to_string(),
        ));
    }

    let kind = if paused {
        AdminActionKind::PauseChannelOpening
    } else {
        AdminActionKind::ResumeChannelOpening
    };
    let action = insert_admin_action_in_tx(tx, session, kind, None, None, None, None, note, now)?;

    Ok(SetChannelOpeningOutcome {
        paused,
        changed: true,
        action: Some(action),
    })
}

fn request_open_attempt_ids(conn: &Connection, request_id: i64) -> Result<Vec<String>, DbError> {
    let mut stmt =
        conn.prepare("SELECT id FROM channel_open_attempt WHERE request_id = ?1 ORDER BY id")?;
    let rows = stmt.query_map(params![request_id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn list_all_request_open_attempts_by_id(
    conn: &Connection,
    request_id: i64,
) -> Result<Vec<ChannelOpenAttempt>, DbError> {
    let mut stmt = conn.prepare(&format!(
        "{ADMIN_OPEN_ATTEMPT_SELECT} WHERE request_id = ?1 ORDER BY id ASC"
    ))?;
    let rows = stmt.query_map(params![request_id], decode_open_attempt_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

/// Lists all channel points acknowledged by an admin for `attempt_id`, oldest first.
pub fn list_attempt_acknowledged_channels(
    conn: &Connection,
    attempt_id: &str,
) -> Result<Vec<AcknowledgedChannel>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT channel_point, admin_pubkey, admin_name, note, created_at
         FROM admin_action
         WHERE action = 'acknowledge_channel' AND attempt_id = ?1
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map(params![attempt_id], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (cp, admin_pubkey, admin_name, note, created_at) = row?;
        let channel_point = cp.ok_or_else(|| {
            DbError::CorruptData(format!(
                "acknowledge_channel row for attempt {attempt_id} missing channel_point"
            ))
        })?;
        let note = note.ok_or_else(|| {
            DbError::CorruptData(format!(
                "acknowledge_channel row for attempt {attempt_id} missing note"
            ))
        })?;
        out.push(AcknowledgedChannel {
            channel_point,
            admin_pubkey,
            admin_name,
            note,
            created_at,
        });
    }
    Ok(out)
}

/// Returns the set of channel points acknowledged by an admin for `attempt_id`.
pub fn list_attempt_acknowledged_channel_points(
    conn: &Connection,
    attempt_id: &str,
) -> Result<HashSet<String>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT channel_point
         FROM admin_action
         WHERE action = 'acknowledge_channel' AND attempt_id = ?1",
    )?;
    let rows = stmt.query_map(params![attempt_id], |row| row.get::<_, Option<String>>(0))?;
    let mut out = HashSet::new();
    for row in rows {
        let cp = row?.ok_or_else(|| {
            DbError::CorruptData(format!(
                "acknowledge_channel row for attempt {attempt_id} missing channel_point"
            ))
        })?;
        out.insert(cp);
    }
    Ok(out)
}

fn list_request_acknowledged_channels_by_attempt(
    conn: &Connection,
    request_id: i64,
) -> Result<HashMap<String, HashSet<String>>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT attempt_id, channel_point
         FROM admin_action
         WHERE action = 'acknowledge_channel' AND request_id = ?1",
    )?;
    let rows = stmt.query_map(params![request_id], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
        ))
    })?;
    let mut out: HashMap<String, HashSet<String>> = HashMap::new();
    for row in rows {
        let (attempt_id, channel_point) = row?;
        let attempt_id = attempt_id.ok_or_else(|| {
            DbError::CorruptData(format!(
                "acknowledge_channel row for request {request_id} missing attempt_id"
            ))
        })?;
        let channel_point = channel_point.ok_or_else(|| {
            DbError::CorruptData(format!(
                "acknowledge_channel row for request {request_id} missing channel_point"
            ))
        })?;
        out.entry(attempt_id).or_default().insert(channel_point);
    }
    Ok(out)
}

fn is_channel_acknowledged_for_attempt(
    conn: &Connection,
    attempt_id: &str,
    channel_point: &str,
) -> Result<bool, DbError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM admin_action
             WHERE action = 'acknowledge_channel'
               AND attempt_id = ?1
               AND channel_point = ?2
             LIMIT 1",
            params![attempt_id, channel_point],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn has_other_active_or_opened_attempt(
    conn: &Connection,
    request_id: i64,
    exclude_attempt_id: &str,
) -> Result<bool, DbError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM channel_open_attempt
             WHERE request_id = ?1
               AND id != ?2
               AND state IN ('reserved', 'sent', 'unknown', 'opened')
             LIMIT 1",
            params![request_id, exclude_attempt_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Returns true iff `channel_point` is stored on any `channel_open_attempt` other than
/// `exclude_attempt_id`.
pub fn is_channel_point_stored_on_other_attempt(
    conn: &Connection,
    exclude_attempt_id: &str,
    channel_point: &str,
) -> Result<bool, DbError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM channel_open_attempt
             WHERE channel_point = ?1 AND id != ?2
             LIMIT 1",
            params![channel_point, exclude_attempt_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Returns `Some(request_id)` if `channel_point` is stored on any other open attempt
/// (`id != exclude_attempt_id`) or any other request (`id != exclude_request_id`).
pub fn find_channel_point_recorded_elsewhere(
    conn: &Connection,
    exclude_attempt_id: &str,
    exclude_request_id: i64,
    channel_point: &str,
) -> Result<Option<i64>, DbError> {
    if let Some(req_id) = conn
        .query_row(
            "SELECT request_id FROM channel_open_attempt
             WHERE channel_point = ?1 AND id != ?2
             LIMIT 1",
            params![channel_point, exclude_attempt_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(Some(req_id));
    }
    conn.query_row(
        "SELECT id FROM channel_request
         WHERE channel_point = ?1 AND id != ?2
         LIMIT 1",
        params![channel_point, exclude_request_id],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map_err(DbError::from)
}

/// Looks up which of `channel_points` are stored on another open attempt or request,
/// returning a map from `channel_point` to that row's `request_id`.
pub fn find_channel_points_recorded_elsewhere(
    conn: &Connection,
    exclude_attempt_id: &str,
    exclude_request_id: i64,
    channel_points: &[String],
) -> Result<HashMap<String, i64>, DbError> {
    let mut out = HashMap::new();
    for cp in channel_points {
        if out.contains_key(cp) {
            continue;
        }
        if let Some(req_id) =
            find_channel_point_recorded_elsewhere(conn, exclude_attempt_id, exclude_request_id, cp)?
        {
            out.insert(cp.clone(), req_id);
        }
    }
    Ok(out)
}

/// Loads one open attempt together with its request's state, whether another attempt of the
/// request is active or opened, and all channels acknowledged by an admin for it.
pub fn load_open_attempt_context(
    conn: &Connection,
    attempt_id: &str,
) -> Result<Option<AdminOpenAttemptContext>, DbError> {
    let Some(attempt) = get_channel_open_attempt(conn, attempt_id)? else {
        return Ok(None);
    };
    let req_state_str: String = conn
        .query_row(
            "SELECT state FROM channel_request WHERE id = ?1",
            params![attempt.request_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| {
            DbError::CorruptData(format!(
                "channel_request {} missing for open attempt {}",
                attempt.request_id, attempt.id
            ))
        })?;
    let request_state = RequestState::parse(&req_state_str)
        .ok_or_else(|| DbError::CorruptData(format!("unknown request state {req_state_str:?}")))?;
    let has_other_active_or_opened_attempt =
        has_other_active_or_opened_attempt(conn, attempt.request_id, &attempt.id)?;
    let acknowledged_channels = list_attempt_acknowledged_channels(conn, &attempt.id)?;
    Ok(Some(AdminOpenAttemptContext {
        attempt,
        request_state,
        has_other_active_or_opened_attempt,
        acknowledged_channels,
    }))
}

/// Loads one channel request by id (without `preimage`).
pub fn get_admin_request(
    conn: &Connection,
    request_id: i64,
) -> Result<Option<AdminChannelRequest>, DbError> {
    load_admin_request(conn, request_id)
}

/// Reads the wallet and every open attempt of `request_id` (ordered by `id ASC`), together
/// with any channels acknowledged for those attempts, for the check against lnd that comes
/// before a refund is recorded. `None` when the request does not exist.
pub fn load_refund_precheck(
    conn: &Connection,
    request_id: i64,
) -> Result<Option<RefundPrecheck>, DbError> {
    let Some(req) = load_admin_request(conn, request_id)? else {
        return Ok(None);
    };
    Ok(Some(RefundPrecheck {
        pubkey: req.pubkey,
        state: req.state,
        kind: req.kind,
        has_pending_part: has_pending_htlc_part(conn, request_id)?,
        attempts: list_all_request_open_attempts_by_id(conn, request_id)?,
        acknowledged_by_attempt: list_request_acknowledged_channels_by_attempt(conn, request_id)?,
    }))
}

/// Records a manual refund for `request_id` inside an authenticated
/// [`with_authenticated_admin_tx`] transaction, inserting the `refund_request` `admin_action`
/// row (with `amount_msat`) and moving the request to `refunded` in the same transaction.
///
/// Dunder does not send money: the admin records the refund first so no channel open can
/// follow, and returns funds by hand second. `amount_msat` must satisfy
/// `0 <= amount_msat <= received_msat`, where `received_msat` is the sum of `settled`
/// `request_htlc` parts (`0` closes a `review` request for which nothing arrived).
///
/// `checked_attempt_ids` are the request's open attempts (sorted, all confirmed `cancelled`
/// before calling lnd) whose sent attempts were verified against lnd's channel snapshot. If
/// any active/opened attempt exists or the attempt ids differ now, nothing is written.
pub fn refund_request_in_tx(
    tx: &Transaction<'_>,
    session: &AdminSession,
    request_id: i64,
    note: &str,
    amount_msat: i64,
    checked_attempt_ids: &[String],
    now: i64,
) -> Result<RefundRequestOutcome, DbError> {
    if amount_msat < 0 {
        return Err(DbError::CorruptData(format!(
            "negative refund amount_msat {amount_msat} for request {request_id}"
        )));
    }

    let Some(req) = load_admin_request(tx, request_id)? else {
        return Ok(RefundRequestOutcome::NotFound);
    };

    if !req
        .state
        .can_transition_to(RequestState::Refunded, req.kind)
    {
        return Ok(RefundRequestOutcome::NotRefundableState {
            state: req.state,
            kind: req.kind,
        });
    }

    if has_pending_htlc_part(tx, request_id)? {
        return Ok(RefundRequestOutcome::PendingPaymentParts);
    }

    if has_active_or_opened_attempt(tx, request_id)? {
        return Ok(RefundRequestOutcome::ActiveOpenAttempt);
    }

    if request_open_attempt_ids(tx, request_id)? != checked_attempt_ids {
        return Ok(RefundRequestOutcome::AttemptsChanged);
    }

    let received_msat_i128 = settled_htlcs_sum_msat(tx, request_id)?;
    if i128::from(amount_msat) > received_msat_i128 {
        return Ok(RefundRequestOutcome::AmountExceedsReceived {
            amount_msat,
            received_msat: received_msat_i128,
        });
    }
    let received_msat = i64::try_from(received_msat_i128).map_err(|_| {
        DbError::CorruptData(format!(
            "settled HTLC sum {received_msat_i128} msat on request {request_id} exceeds i64::MAX"
        ))
    })?;

    // Insert the `refund_request` action row BEFORE moving the request to `refunded` so
    // `trg_channel_request_state_transition` can enforce that no request becomes `refunded`
    // without a bounded `refund_request` action row in the same transaction.
    let action = insert_admin_action_in_tx(
        tx,
        session,
        AdminActionKind::RefundRequest,
        Some(request_id),
        None,
        None,
        Some(amount_msat),
        Some(note),
        now,
    )?;

    let from_state = req.state;
    let moved = transition_request_state(
        tx,
        request_id,
        from_state,
        RequestState::Refunded,
        &TransitionDetails {
            note: Some(note.to_string()),
            now,
            ..Default::default()
        },
    )?;
    if !moved {
        return Err(DbError::CorruptData(format!(
            "refund_request_in_tx CAS failed unexpectedly for request {request_id}"
        )));
    }

    let updated = load_admin_request(tx, request_id)?.ok_or_else(|| {
        DbError::CorruptData(format!(
            "request {request_id} disappeared after refund transition"
        ))
    })?;

    Ok(RefundRequestOutcome::Refunded {
        request: Box::new(updated),
        action: Box::new(action),
        from_state,
        received_msat,
    })
}

/// Returns a `review` request to `settled` inside an authenticated
/// [`with_authenticated_admin_tx`] transaction, inserting a `return_to_settled`
/// `admin_action` row in the same transaction.
///
/// Allowed only when the request is in `review`, has no `pending` payment part, has no
/// active or opened attempt, and the sum of its `settled` payment parts (including parts
/// claimed on-chain) covers `invoice_amount_msat`.
pub fn return_request_to_settled_in_tx(
    tx: &Transaction<'_>,
    session: &AdminSession,
    request_id: i64,
    note: &str,
    now: i64,
) -> Result<ReturnToSettledOutcome, DbError> {
    let Some(req) = load_admin_request(tx, request_id)? else {
        return Ok(ReturnToSettledOutcome::NotFound);
    };

    if req.state != RequestState::Review {
        return Ok(ReturnToSettledOutcome::NotInReview { state: req.state });
    }

    if has_pending_htlc_part(tx, request_id)? {
        return Ok(ReturnToSettledOutcome::PendingPaymentParts);
    }

    let settled_msat = settled_htlcs_sum_msat(tx, request_id)?;

    if settled_msat < i128::from(req.invoice_amount_msat) {
        return Ok(ReturnToSettledOutcome::InsufficientSettledAmount {
            settled_msat,
            invoice_amount_msat: req.invoice_amount_msat,
        });
    }

    if has_active_or_opened_attempt(tx, request_id)? {
        return Ok(ReturnToSettledOutcome::ActiveOpenAttempt);
    }

    let moved = transition_request_state(
        tx,
        request_id,
        RequestState::Review,
        RequestState::Settled,
        &TransitionDetails {
            note: Some(note.to_string()),
            now,
            ..Default::default()
        },
    )?;
    if !moved {
        return Err(DbError::CorruptData(format!(
            "return_request_to_settled_in_tx CAS failed unexpectedly for request {request_id}"
        )));
    }

    let action = insert_admin_action_in_tx(
        tx,
        session,
        AdminActionKind::ReturnToSettled,
        Some(request_id),
        None,
        None,
        None,
        Some(note),
        now,
    )?;
    let updated = load_admin_request(tx, request_id)?.ok_or_else(|| {
        DbError::CorruptData(format!(
            "request {request_id} disappeared after return-to-settled transition"
        ))
    })?;

    Ok(ReturnToSettledOutcome::Returned {
        request: Box::new(updated),
        action: Box::new(action),
    })
}

fn attempt_is_resolvable_by_admin(attempt: &ChannelOpenAttempt) -> bool {
    attempt.state == OpenAttemptState::Unknown
        || (attempt.state == OpenAttemptState::Cancelled && attempt.failure_kind.is_some())
}

/// Records an `acknowledge_channel` admin action for `attempt_id` and `channel_point` inside
/// an authenticated [`with_authenticated_admin_tx`] transaction.
///
/// Re-checks every DB-verifiable condition under the write lock: the attempt is `unknown` or
/// a sent `cancelled` attempt, its request is not in a final state (`settled` or `review`),
/// acknowledging the same channel point a second time is an idempotent no-op, the baselines
/// parse and do not already explain `channel_point`, and if lnd attributes match the attempt
/// (`matches_lnd_attrs`), the channel point must be recorded on another attempt.
#[allow(clippy::too_many_arguments)]
pub fn acknowledge_channel_in_tx(
    tx: &Transaction<'_>,
    session: &AdminSession,
    attempt_id: &str,
    channel_point: &str,
    note: &str,
    observed_list: Option<ObservedChannelList>,
    matches_lnd_attrs: bool,
    now: i64,
) -> Result<AcknowledgeChannelOutcome, DbError> {
    let Some(attempt) = get_channel_open_attempt(tx, attempt_id)? else {
        return Ok(AcknowledgeChannelOutcome::NotFound);
    };

    if !attempt_is_resolvable_by_admin(&attempt) {
        return Ok(AcknowledgeChannelOutcome::InvalidAttemptState {
            state: attempt.state,
            was_sent: attempt.failure_kind.is_some(),
        });
    }

    let req = load_admin_request(tx, attempt.request_id)?.ok_or_else(|| {
        DbError::CorruptData(format!(
            "request {} missing for open attempt {}",
            attempt.request_id, attempt.id
        ))
    })?;
    if !matches!(req.state, RequestState::Settled | RequestState::Review) {
        return Ok(AcknowledgeChannelOutcome::RequestAlreadyFinal {
            request_id: req.id,
            state: req.state,
        });
    }

    if is_channel_acknowledged_for_attempt(tx, attempt_id, channel_point)? {
        return Ok(AcknowledgeChannelOutcome::AlreadyAcknowledged {
            attempt_id: attempt.id,
            channel_point: channel_point.to_string(),
        });
    }

    let list = observed_list.ok_or_else(|| {
        DbError::CorruptData(format!(
            "acknowledge_channel_in_tx missing lnd observed_list for attempt {attempt_id}"
        ))
    })?;

    let Some((open_baseline, closed_baseline)) = parse_attempt_baselines(
        &attempt.baseline_open_channel_points,
        &attempt.baseline_closed_channel_points,
    ) else {
        return Ok(AcknowledgeChannelOutcome::CorruptBaseline);
    };

    if is_channel_in_attempt_baselines(list, channel_point, &open_baseline, &closed_baseline) {
        return Ok(AcknowledgeChannelOutcome::ChannelInBaseline);
    }

    if matches_lnd_attrs
        && !is_channel_point_stored_on_other_attempt(tx, attempt_id, channel_point)?
    {
        return Ok(AcknowledgeChannelOutcome::MatchesAttempt);
    }

    let action = insert_admin_action_in_tx(
        tx,
        session,
        AdminActionKind::AcknowledgeChannel,
        Some(attempt.request_id),
        Some(&attempt.id),
        Some(channel_point),
        None,
        Some(note),
        now,
    )?;

    Ok(AcknowledgeChannelOutcome::Acknowledged {
        attempt_id: attempt.id,
        request_id: attempt.request_id,
        channel_point: channel_point.to_string(),
        action: Box::new(action),
    })
}

/// Marks `attempt_id` (`unknown` or sent `cancelled`) as `opened` with `channel_point` and
/// moves its `settled` request to `opened`, together with a `mark_attempt_opened`
/// `admin_action` row, in one authenticated [`with_authenticated_admin_tx`] transaction.
pub fn mark_attempt_opened_in_tx(
    tx: &Transaction<'_>,
    session: &AdminSession,
    attempt_id: &str,
    channel_point: &str,
    note: &str,
    now: i64,
) -> Result<MarkAttemptOpenedOutcome, DbError> {
    let Some(attempt) = get_channel_open_attempt(tx, attempt_id)? else {
        return Ok(MarkAttemptOpenedOutcome::NotFound);
    };

    if !attempt_is_resolvable_by_admin(&attempt) {
        return Ok(MarkAttemptOpenedOutcome::InvalidAttemptState {
            state: attempt.state,
            was_sent: attempt.failure_kind.is_some(),
        });
    }

    let req = load_admin_request(tx, attempt.request_id)?.ok_or_else(|| {
        DbError::CorruptData(format!(
            "request {} missing for open attempt {}",
            attempt.request_id, attempt.id
        ))
    })?;
    if req.state != RequestState::Settled {
        return Ok(MarkAttemptOpenedOutcome::RequestNotSettled {
            request_id: req.id,
            state: req.state,
        });
    }

    if has_other_active_or_opened_attempt(tx, attempt.request_id, &attempt.id)? {
        return Ok(MarkAttemptOpenedOutcome::OtherActiveOrOpenedAttempt);
    }

    let Some((open_baseline, closed_baseline)) = parse_attempt_baselines(
        &attempt.baseline_open_channel_points,
        &attempt.baseline_closed_channel_points,
    ) else {
        return Ok(MarkAttemptOpenedOutcome::CorruptBaseline);
    };

    if open_baseline.contains(channel_point) || closed_baseline.contains(channel_point) {
        return Ok(MarkAttemptOpenedOutcome::ChannelInBaseline);
    }

    if is_channel_acknowledged_for_attempt(tx, &attempt.id, channel_point)? {
        return Ok(MarkAttemptOpenedOutcome::AlreadyAcknowledged);
    }

    if let Some(other_request_id) =
        find_channel_point_recorded_elsewhere(tx, &attempt.id, attempt.request_id, channel_point)?
    {
        return Ok(MarkAttemptOpenedOutcome::ChannelPointAlreadyRecorded {
            request_id: other_request_id,
        });
    }

    // Insert the `mark_attempt_opened` action row BEFORE updating the attempt so
    // `trg_channel_open_attempt_before_update` can authorize `cancelled -> opened` for a
    // sent cancelled attempt.
    let action = insert_admin_action_in_tx(
        tx,
        session,
        AdminActionKind::MarkAttemptOpened,
        Some(attempt.request_id),
        Some(&attempt.id),
        Some(channel_point),
        None,
        Some(note),
        now,
    )?;

    let updated_attempt = tx.execute(
        "UPDATE channel_open_attempt
         SET state = 'opened', channel_point = ?1, updated_at = ?2
         WHERE id = ?3 AND request_id = ?4 AND state = ?5",
        params![
            channel_point,
            now,
            attempt.id,
            attempt.request_id,
            attempt.state.as_str()
        ],
    )?;
    if updated_attempt != 1 {
        return Err(DbError::CorruptData(format!(
            "mark_attempt_opened_in_tx attempt CAS failed unexpectedly for {}",
            attempt.id
        )));
    }

    let moved = transition_request_state(
        tx,
        attempt.request_id,
        RequestState::Settled,
        RequestState::Opened,
        &TransitionDetails {
            channel_point: Some(channel_point.to_string()),
            note: Some(note.to_string()),
            now,
            ..Default::default()
        },
    )?;
    if !moved {
        return Err(DbError::CorruptData(format!(
            "mark_attempt_opened_in_tx request CAS failed unexpectedly for request {}",
            attempt.request_id
        )));
    }

    let final_attempt = get_channel_open_attempt(tx, &attempt.id)?.ok_or_else(|| {
        DbError::CorruptData(format!(
            "attempt {} disappeared after mark-opened transition",
            attempt.id
        ))
    })?;
    let final_request = load_admin_request(tx, attempt.request_id)?.ok_or_else(|| {
        DbError::CorruptData(format!(
            "request {} disappeared after mark-opened transition",
            attempt.request_id
        ))
    })?;

    Ok(MarkAttemptOpenedOutcome::Opened {
        attempt: Box::new(final_attempt),
        request: Box::new(final_request),
        action: Box::new(action),
    })
}

/// Cancels a `settling` request whose invoice lnd no longer has, inserting a
/// `cancel_settling_request` `admin_action` row and moving the request `settling -> cancelled`
/// in one authenticated [`with_authenticated_admin_tx`] transaction.
pub fn cancel_settling_request_in_tx(
    tx: &Transaction<'_>,
    session: &AdminSession,
    request_id: i64,
    note: &str,
    now: i64,
) -> Result<CancelSettlingOutcome, DbError> {
    let Some(req) = load_admin_request(tx, request_id)? else {
        return Ok(CancelSettlingOutcome::NotFound);
    };

    if req.state != RequestState::Settling {
        return Ok(CancelSettlingOutcome::NotSettling { state: req.state });
    }

    // Insert the `cancel_settling_request` action row BEFORE moving the request to
    // `cancelled` so `trg_admin_action_before_insert` verifies the request is `settling`.
    let action = insert_admin_action_in_tx(
        tx,
        session,
        AdminActionKind::CancelSettlingRequest,
        Some(request_id),
        None,
        None,
        None,
        Some(note),
        now,
    )?;

    let moved = transition_request_state(
        tx,
        request_id,
        RequestState::Settling,
        RequestState::Cancelled,
        &TransitionDetails {
            note: Some(note.to_string()),
            now,
            ..Default::default()
        },
    )?;
    if !moved {
        return Err(DbError::CorruptData(format!(
            "cancel_settling_request_in_tx CAS failed unexpectedly for request {request_id}"
        )));
    }

    let updated = load_admin_request(tx, request_id)?.ok_or_else(|| {
        DbError::CorruptData(format!(
            "request {request_id} disappeared after cancel-settling transition"
        ))
    })?;

    Ok(CancelSettlingOutcome::Cancelled {
        request: Box::new(updated),
        action: Box::new(action),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        Db, NewChannelOpenAttempt, NewChannelRequest, NewRequestHtlc, insert_channel_open_attempt,
        insert_channel_request, settle_request_with_htlcs, transition_request_state,
    };
    use crate::preimage::Preimage;

    fn sample_pk(ch: char) -> String {
        format!("02{}", ch.to_string().repeat(64))
    }

    fn sample_hash(ch: char) -> String {
        ch.to_string().repeat(64)
    }

    #[test]
    fn admin_session_enforces_idle_absolute_touch_interval_and_removed_admin() {
        let db = Db::open_in_memory().unwrap();
        let admin_pk = sample_pk('a');
        let other_pk = sample_pk('b');
        let tok1 = sample_hash('1');
        let tok2 = sample_hash('2');
        let t0: i64 = 1_731_628_800;

        db.with_conn(|conn| {
            // Cannot create session for non-existent admin.
            assert_eq!(create_admin_session(conn, &tok1, &admin_pk, &|| t0)?, None);

            assert!(matches!(
                insert_admin(conn, &admin_pk, "Alice", t0)?,
                InsertAdminOutcome::Inserted(_)
            ));
            // Duplicate insert reports AlreadyExists.
            assert_eq!(
                insert_admin(conn, &admin_pk, "Alice 2", t0)?,
                InsertAdminOutcome::AlreadyExists
            );
            // Cannot remove last admin when keep_at_least_one = true.
            assert_eq!(
                remove_admin(conn, &admin_pk, true)?,
                RemoveAdminOutcome::LastAdmin
            );

            let created = create_admin_session(conn, &tok1, &admin_pk, &|| t0)?.unwrap();
            assert_eq!(created.pubkey, admin_pk);
            assert_eq!(created.name, "Alice");
            assert_eq!(created.created_at, t0);
            assert_eq!(created.last_seen_at, t0);
            assert_eq!(created.expires_at, t0 + SESSION_ABSOLUTE_TIMEOUT_SECS);
            assert_eq!(created.idle_expires_at(), t0 + SESSION_IDLE_TIMEOUT_SECS);

            // Within 60 s: valid, and last_seen_at is NOT written.
            let within_min = authenticate_admin_session(
                conn,
                &tok1,
                &|| t0 + SESSION_TOUCH_INTERVAL_SECS - 1,
                true,
            )?
            .unwrap();
            assert_eq!(within_min.last_seen_at, t0);
            let stored_last_seen: i64 = conn.query_row(
                "SELECT last_seen_at FROM admin_session WHERE token_hash = ?1",
                params![&tok1],
                |row| row.get(0),
            )?;
            assert_eq!(stored_last_seen, t0);

            // At +60 s: valid, and last_seen_at IS updated when refresh_last_seen = true.
            let t_touch = t0 + SESSION_TOUCH_INTERVAL_SECS;
            let touched = authenticate_admin_session(conn, &tok1, &|| t_touch, true)?.unwrap();
            assert_eq!(touched.last_seen_at, t_touch);
            let stored_last_seen: i64 = conn.query_row(
                "SELECT last_seen_at FROM admin_session WHERE token_hash = ?1",
                params![&tok1],
                |row| row.get(0),
            )?;
            assert_eq!(stored_last_seen, t_touch);

            // At t_touch + idle_timeout - 1: still valid.
            let just_before_idle = t_touch + SESSION_IDLE_TIMEOUT_SECS - 1;
            let still_ok =
                authenticate_admin_session(conn, &tok1, &|| just_before_idle, true)?.unwrap();
            assert_eq!(still_ok.last_seen_at, just_before_idle);

            // At idle_timeout after last_seen_at: expired and swept from DB.
            let at_idle_expiry = just_before_idle + SESSION_IDLE_TIMEOUT_SECS;
            assert_eq!(
                authenticate_admin_session(conn, &tok1, &|| at_idle_expiry, true)?,
                None
            );
            let remaining: i64 =
                conn.query_row("SELECT COUNT(*) FROM admin_session", [], |r| r.get(0))?;
            assert_eq!(remaining, 0);

            // Absolute timeout: even if touched repeatedly, expires at created_at + 12h.
            let _ = create_admin_session(conn, &tok1, &admin_pk, &|| t0)?.unwrap();
            let near_abs = t0 + SESSION_ABSOLUTE_TIMEOUT_SECS - 10;
            // Keep session alive in 20-minute steps up to near_abs.
            let mut cursor_t = t0 + 1_200;
            while cursor_t <= near_abs {
                assert!(authenticate_admin_session(conn, &tok1, &|| cursor_t, true)?.is_some());
                cursor_t += 1_200;
            }
            let just_before_abs =
                authenticate_admin_session(conn, &tok1, &|| near_abs, true)?.unwrap();
            assert_eq!(
                just_before_abs.idle_expires_at(),
                just_before_abs.expires_at
            );
            // At exact absolute expiry, rejected even though last_seen_at was only 10 s ago.
            assert_eq!(
                authenticate_admin_session(
                    conn,
                    &tok1,
                    &|| t0 + SESSION_ABSOLUTE_TIMEOUT_SECS,
                    true,
                )?,
                None
            );

            // Removing an admin cascades to admin_session and rejects active sessions at once,
            // even if the same admin pubkey is added again afterwards.
            assert!(matches!(
                insert_admin(conn, &other_pk, "Bob", t0)?,
                InsertAdminOutcome::Inserted(_)
            ));
            assert!(create_admin_session(conn, &tok2, &other_pk, &|| t0)?.is_some());
            assert_eq!(
                remove_admin(conn, &other_pk, true)?,
                RemoveAdminOutcome::Removed
            );
            assert_eq!(
                authenticate_admin_session(conn, &tok2, &|| t0 + 5, true)?,
                None
            );
            let session_rows: i64 = conn.query_row(
                "SELECT COUNT(*) FROM admin_session WHERE pubkey = ?1",
                params![&other_pk],
                |r| r.get(0),
            )?;
            assert_eq!(session_rows, 0);
            assert!(matches!(
                insert_admin(conn, &other_pk, "Bob Re-added", t0 + 6)?,
                InsertAdminOutcome::Inserted(_)
            ));
            assert_eq!(
                authenticate_admin_session(conn, &tok2, &|| t0 + 7, true)?,
                None
            );
            let session_rows_after_readd: i64 = conn.query_row(
                "SELECT COUNT(*) FROM admin_session WHERE pubkey = ?1",
                params![&other_pk],
                |r| r.get(0),
            )?;
            assert_eq!(session_rows_after_readd, 0);

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn non_refreshing_auth_leaves_last_seen_unchanged_until_session_idles_out() {
        let db = Db::open_in_memory().unwrap();
        let admin_pk = sample_pk('a');
        let tok = sample_hash('9');
        let t0: i64 = 1_731_628_800;

        db.with_conn(|conn| {
            assert!(matches!(
                insert_admin(conn, &admin_pk, "Alice", t0)?,
                InsertAdminOutcome::Inserted(_)
            ));
            assert!(create_admin_session(conn, &tok, &admin_pk, &|| t0)?.is_some());

            // Non-refreshing reads at +60 s, +600 s, +1200 s, and +1799 s all succeed
            // while leaving last_seen_at pinned at t0.
            for offset in [
                SESSION_TOUCH_INTERVAL_SECS,
                600,
                1_200,
                SESSION_IDLE_TIMEOUT_SECS - 1,
            ] {
                let s = authenticate_admin_session(conn, &tok, &|| t0 + offset, false)?.unwrap();
                assert_eq!(s.last_seen_at, t0);
                let stored: i64 = conn.query_row(
                    "SELECT last_seen_at FROM admin_session WHERE token_hash = ?1",
                    params![&tok],
                    |row| row.get(0),
                )?;
                assert_eq!(stored, t0);
            }

            // At idle timeout, the session expires and is swept despite the non-refreshing
            // requests that kept arriving.
            assert_eq!(
                authenticate_admin_session(conn, &tok, &|| t0 + SESSION_IDLE_TIMEOUT_SECS, false)?,
                None
            );
            let remaining: i64 = conn.query_row(
                "SELECT COUNT(*) FROM admin_session WHERE token_hash = ?1",
                params![&tok],
                |r| r.get(0),
            )?;
            assert_eq!(remaining, 0);

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn authenticated_admin_write_helper_rechecks_session_inside_write_tx() {
        let db = Db::open_in_memory().unwrap();
        let admin_a = sample_pk('a');
        let admin_b = sample_pk('b');
        let admin_c = sample_pk('c');
        let admin_d = sample_pk('d');
        let tok_a = sample_hash('1');
        let tok_b = sample_hash('2');
        let t0: i64 = 1_731_628_800;

        db.with_conn(|conn| {
            assert!(matches!(
                insert_admin(conn, &admin_a, "Alice", t0)?,
                InsertAdminOutcome::Inserted(_)
            ));
            assert!(create_admin_session(conn, &tok_a, &admin_a, &|| t0)?.is_some());

            // 1. Valid session commits the write.
            let ok = with_authenticated_admin_tx(conn, &tok_a, &|| t0 + 5, |tx, session, now| {
                assert_eq!(session.pubkey, admin_a);
                assert_eq!(now, t0 + 5);
                insert_admin_in_tx(tx, &admin_b, "Bob", now)
            })?;
            assert!(matches!(
                ok,
                AdminWriteOutcome::Done(InsertAdminOutcome::Inserted(_))
            ));
            assert!(is_admin(conn, &admin_b)?);

            // 2. Session deleted between early check and write -> refused, nothing written.
            assert!(delete_admin_session(conn, &tok_a, &|| t0 + 6)?);
            let mut ran = false;
            let after_logout =
                with_authenticated_admin_tx(conn, &tok_a, &|| t0 + 7, |tx, _, now| {
                    ran = true;
                    insert_admin_in_tx(tx, &admin_c, "Charlie", now)
                })?;
            assert_eq!(after_logout, AdminWriteOutcome::Unauthorized);
            assert!(!ran);
            assert!(!is_admin(conn, &admin_c)?);

            // 3. Admin removed between early check and write -> refused, nothing written.
            assert!(create_admin_session(conn, &tok_b, &admin_b, &|| t0 + 10)?.is_some());
            assert_eq!(
                remove_admin(conn, &admin_b, true)?,
                RemoveAdminOutcome::Removed
            );
            let after_remove =
                with_authenticated_admin_tx(conn, &tok_b, &|| t0 + 11, |tx, _, now| {
                    ran = true;
                    insert_admin_in_tx(tx, &admin_c, "Charlie", now)
                })?;
            assert_eq!(after_remove, AdminWriteOutcome::Unauthorized);
            assert!(!ran);
            assert!(!is_admin(conn, &admin_c)?);

            // 4. Session expired (idle and absolute) between early check and write ->
            // refused, nothing written.
            assert!(create_admin_session(conn, &tok_a, &admin_a, &|| t0 + 20)?.is_some());
            let idle_expired = with_authenticated_admin_tx(
                conn,
                &tok_a,
                &|| t0 + 20 + SESSION_IDLE_TIMEOUT_SECS,
                |tx, _, now| {
                    ran = true;
                    insert_admin_in_tx(tx, &admin_c, "Charlie", now)
                },
            )?;
            assert_eq!(idle_expired, AdminWriteOutcome::Unauthorized);
            assert!(!ran);
            assert!(!is_admin(conn, &admin_c)?);

            // Keep session active near absolute limit, then let absolute limit expire.
            let near_abs = t0 + 20 + SESSION_ABSOLUTE_TIMEOUT_SECS - 10;
            let mut cursor_t = t0 + 20 + 1_200;
            while cursor_t <= near_abs {
                assert!(authenticate_admin_session(conn, &tok_a, &|| cursor_t, true)?.is_some());
                cursor_t += 1_200;
            }
            let abs_expired = with_authenticated_admin_tx(
                conn,
                &tok_a,
                &|| t0 + 20 + SESSION_ABSOLUTE_TIMEOUT_SECS,
                |tx, _, now| {
                    ran = true;
                    insert_admin_in_tx(tx, &admin_d, "Dave", now)
                },
            )?;
            assert_eq!(abs_expired, AdminWriteOutcome::Unauthorized);
            assert!(!ran);
            assert!(!is_admin(conn, &admin_d)?);

            Ok(())
        })
        .unwrap();
    }

    /// The session's timeouts are judged at the moment the write lock is held, not when the
    /// request was accepted: a write that waited for the database past a timeout is refused.
    #[test]
    fn authenticated_admin_write_reads_the_clock_once_it_holds_the_write_lock() {
        let dir = std::env::temp_dir().join(format!(
            "dunder-db-admin-clock-{}",
            crate::random::random_hex::<8>().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("dunder.db");
        let db = Db::open_sync(&db_path).unwrap();

        let admin_a = sample_pk('a');
        let admin_b = sample_pk('b');
        let tok = sample_hash('1');
        let t0: i64 = 1_731_628_800;
        let clock_calls = std::cell::Cell::new(0u32);

        db.with_conn(|conn| {
            insert_admin(conn, &admin_a, "Alice", t0)?;
            assert!(create_admin_session(conn, &tok, &admin_a, &|| t0)?.is_some());

            // The clock is asked while no other connection can start a write, and the time
            // it gives then (the idle timeout has just passed) is the one that decides.
            let clock = || {
                clock_calls.set(clock_calls.get() + 1);
                let other = Connection::open(&db_path).unwrap();
                other.busy_timeout(std::time::Duration::ZERO).unwrap();
                let err = other.execute_batch("BEGIN IMMEDIATE").unwrap_err();
                assert_eq!(
                    err.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy)
                );
                t0 + SESSION_IDLE_TIMEOUT_SECS
            };
            let mut ran = false;
            let outcome = with_authenticated_admin_tx(conn, &tok, &clock, |tx, _, now| {
                ran = true;
                insert_admin_in_tx(tx, &admin_b, "Bob", now)
            })?;
            assert_eq!(outcome, AdminWriteOutcome::Unauthorized);
            assert!(!ran);
            assert_eq!(clock_calls.get(), 1);
            assert!(!is_admin(conn, &admin_b)?);
            Ok(())
        })
        .unwrap();

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A request that arrived just before the idle timeout and got the write lock just
    /// after it must not renew the session: the refresh judges the session by the time it
    /// reads once it holds the lock.
    #[test]
    fn session_refresh_judges_the_session_once_it_holds_the_write_lock() {
        let dir = std::env::temp_dir().join(format!(
            "dunder-db-session-clock-{}",
            crate::random::random_hex::<8>().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("dunder.db");
        let db = Db::open_sync(&db_path).unwrap();

        let admin_a = sample_pk('a');
        let tok = sample_hash('1');
        let t0: i64 = 1_731_628_800;
        let clock_calls = std::cell::Cell::new(0u32);

        db.with_conn(|conn| {
            insert_admin(conn, &admin_a, "Alice", t0)?;
            assert!(create_admin_session(conn, &tok, &admin_a, &|| t0)?.is_some());

            // The system clock is set back between the two readings: the session stays
            // valid and `last_seen_at` does not move backwards.
            let stepped_back = || {
                clock_calls.set(clock_calls.get() + 1);
                if clock_calls.get() == 1 {
                    t0 + SESSION_TOUCH_INTERVAL_SECS
                } else {
                    t0 - 60
                }
            };
            let session = authenticate_admin_session(conn, &tok, &stepped_back, true)?.unwrap();
            assert_eq!(clock_calls.get(), 2);
            assert_eq!(session.last_seen_at, t0);
            let stored: i64 = conn.query_row(
                "SELECT last_seen_at FROM admin_session WHERE token_hash = ?1",
                params![&tok],
                |r| r.get(0),
            )?;
            assert_eq!(stored, t0);
            clock_calls.set(0);

            // First reading: one second before the idle timeout. Second reading, taken
            // while no other connection can start a write: the timeout has passed.
            let clock = || {
                clock_calls.set(clock_calls.get() + 1);
                if clock_calls.get() == 1 {
                    return t0 + SESSION_IDLE_TIMEOUT_SECS - 1;
                }
                let other = Connection::open(&db_path).unwrap();
                other.busy_timeout(std::time::Duration::ZERO).unwrap();
                let err = other.execute_batch("BEGIN IMMEDIATE").unwrap_err();
                assert_eq!(
                    err.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy)
                );
                t0 + SESSION_IDLE_TIMEOUT_SECS
            };
            assert_eq!(authenticate_admin_session(conn, &tok, &clock, true)?, None);
            assert_eq!(clock_calls.get(), 2);

            // The session was not renewed; it is gone.
            let remaining: i64 = conn.query_row(
                "SELECT COUNT(*) FROM admin_session WHERE token_hash = ?1",
                params![&tok],
                |r| r.get(0),
            )?;
            assert_eq!(remaining, 0);
            Ok(())
        })
        .unwrap();

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn admin_list_queries_use_indexes_and_overview_counts_owed_receive_push() {
        let db = Db::open_in_memory().unwrap();
        let wallet_a = sample_pk('1');
        let wallet_b = sample_pk('2');
        let t0: i64 = 1_731_628_800;

        db.with_conn(|conn| {
            // Verify EXPLAIN QUERY PLAN for every filtered list query uses an index (no SCAN).
            let plans = [
                "EXPLAIN QUERY PLAN SELECT id FROM channel_request WHERE id < 10 ORDER BY id DESC LIMIT 50",
                "EXPLAIN QUERY PLAN SELECT id FROM channel_request WHERE state = 'settled' AND id < 10 ORDER BY id DESC LIMIT 50",
                "EXPLAIN QUERY PLAN SELECT id FROM channel_request WHERE pubkey = '02' AND id < 10 ORDER BY id DESC LIMIT 50",
                "EXPLAIN QUERY PLAN SELECT id FROM channel_request WHERE pubkey = '02' AND state = 'settled' AND id < 10 ORDER BY id DESC LIMIT 50",
                "EXPLAIN QUERY PLAN SELECT id FROM channel_open_attempt WHERE request_id = 1 ORDER BY created_at DESC, id DESC LIMIT 50",
                "EXPLAIN QUERY PLAN SELECT id FROM channel_open_attempt WHERE (created_at, id) < (100, 'aa') ORDER BY created_at DESC, id DESC LIMIT 50",
                "EXPLAIN QUERY PLAN SELECT id FROM channel_open_attempt WHERE state = 'unknown' AND (created_at, id) < (100, 'aa') ORDER BY created_at DESC, id DESC LIMIT 50",
                "EXPLAIN QUERY PLAN SELECT id FROM admin_action WHERE id < 10 ORDER BY id DESC LIMIT 50",
                "EXPLAIN QUERY PLAN SELECT id FROM admin_action WHERE request_id = 1 ORDER BY id DESC LIMIT 50",
            ];
            for sql in plans {
                let mut stmt = conn.prepare(sql)?;
                let details: Vec<String> = stmt
                    .query_map([], |row| row.get::<_, String>(3))?
                    .collect::<Result<_, _>>()?;
                assert!(
                    !details.iter().any(|d| d.starts_with("SCAN ") || d.contains("TEMP B-TREE")),
                    "query {sql} unexpectedly scanned or temp-sorted: {details:?}"
                );
            }

            // Insert one settled receive request (push 95_000 sat) and one settled purchase request (push 0),
            // plus an unknown open attempt on the receive request.
            let pre1 = Preimage::from_bytes([0x11; 32]);
            let req1_id = insert_channel_request(
                conn,
                &NewChannelRequest {
                    kind: RequestKind::Receive,
                    pubkey: wallet_a.clone(),
                    payment_hash: pre1.payment_hash_hex(),
                    preimage: pre1,
                    invoice: Some("lnbc1".to_string()),
                    lnd_add_index: Some(1),
                    invoice_amount_msat: 100_000_000,
                    fee_msat: 5_000_000,
                    capacity_sat: 1_010_000,
                    push_sat: 95_000,
                    created_at: t0,
                    expires_at: t0 + 600,
                },
            )?;
            transition_request_state(
                conn,
                req1_id,
                RequestState::Registered,
                RequestState::Settling,
                &crate::db::TransitionDetails {
                    now: t0 + 1,
                    ..Default::default()
                },
            )?;
            settle_request_with_htlcs(
                conn,
                req1_id,
                &[
                    NewRequestHtlc {
                        chan_id: 100,
                        htlc_index: 1,
                        amount_msat: 60_000_000,
                        expiry_height: 850_000,
                    },
                    NewRequestHtlc {
                        chan_id: 101,
                        htlc_index: 2,
                        amount_msat: 40_000_000,
                        expiry_height: 850_000,
                    },
                ],
                t0 + 2,
            )?;
            crate::db::apply_htlc_resolutions(
                conn,
                req1_id,
                &[
                    crate::db::HtlcResolutionUpdate {
                        chan_id: 100,
                        htlc_index: 1,
                        resolution: HtlcResolution::Settled,
                        offchain: true,
                    },
                    crate::db::HtlcResolutionUpdate {
                        chan_id: 101,
                        htlc_index: 2,
                        resolution: HtlcResolution::Settled,
                        offchain: true,
                    },
                ],
                t0 + 3,
            )?;
            let prior_attempt_id = "99".repeat(16);
            insert_channel_open_attempt(
                conn,
                &NewChannelOpenAttempt {
                    id: prior_attempt_id.clone(),
                    request_id: req1_id,
                    pubkey: wallet_a.clone(),
                    capacity_sat: 1_010_000,
                    push_sat: 95_000,
                    zero_conf: true,
                    taproot: true,
                    baseline_open_channel_points: "[]".to_string(),
                    baseline_closed_channel_points: "[]".to_string(),
                    created_at: t0 + 3,
                },
            )?;
            assert!(crate::db::cancel_open_attempt(
                conn,
                &prior_attempt_id,
                OpenAttemptState::Reserved,
                Some("peer disconnected before send"),
                t0 + 3,
            )?);
            let attempt_id = "aa".repeat(16);
            insert_channel_open_attempt(
                conn,
                &NewChannelOpenAttempt {
                    id: attempt_id.clone(),
                    request_id: req1_id,
                    pubkey: wallet_a.clone(),
                    capacity_sat: 1_010_000,
                    push_sat: 95_000,
                    zero_conf: true,
                    taproot: true,
                    baseline_open_channel_points: "[]".to_string(),
                    baseline_closed_channel_points: "[]".to_string(),
                    created_at: t0 + 4,
                },
            )?;
            crate::db::mark_open_attempt_sent(conn, &attempt_id, t0 + 5)?;
            crate::db::mark_open_attempt_unknown(
                conn,
                &attempt_id,
                crate::db::FailureKind::Ambiguous,
                Some("timeout"),
                t0 + 6,
            )?;

            let pre2 = Preimage::from_bytes([0x22; 32]);
            let req2_id = insert_channel_request(
                conn,
                &NewChannelRequest {
                    kind: RequestKind::Purchase,
                    pubkey: wallet_b.clone(),
                    payment_hash: pre2.payment_hash_hex(),
                    preimage: pre2,
                    invoice: Some("lnbc2".to_string()),
                    lnd_add_index: Some(2),
                    invoice_amount_msat: 5_000_000,
                    fee_msat: 5_000_000,
                    capacity_sat: 200_000,
                    push_sat: 0,
                    created_at: t0 + 10,
                    expires_at: t0 + 610,
                },
            )?;
            transition_request_state(
                conn,
                req2_id,
                RequestState::Registered,
                RequestState::Settling,
                &crate::db::TransitionDetails {
                    now: t0 + 11,
                    ..Default::default()
                },
            )?;
            settle_request_with_htlcs(
                conn,
                req2_id,
                &[NewRequestHtlc {
                    chan_id: 200,
                    htlc_index: 2,
                    amount_msat: 5_000_000,
                    expiry_height: 850_000,
                }],
                t0 + 12,
            )?;

            let overview = get_admin_overview(conn)?;
            assert_eq!(overview.settled, 2);
            assert_eq!(overview.owed_receive_push_sat, 95_000);
            assert_eq!(overview.unknown_open_attempt_count, 1);

            // Cursor paging on requests returns newest first (req2 then req1).
            let p1 = list_admin_requests(conn, Some(RequestState::Settled), None, None, 1)?;
            assert_eq!(p1.requests.len(), 1);
            assert_eq!(p1.requests[0].id, req2_id);
            assert_eq!(p1.next_before_id, Some(req2_id));

            let p2 =
                list_admin_requests(conn, Some(RequestState::Settled), None, p1.next_before_id, 1)?;
            assert_eq!(p2.requests.len(), 1);
            assert_eq!(p2.requests[0].id, req1_id);
            assert_eq!(p2.next_before_id, None);

            // Detail returns HTLC offchain flags, open attempts, actions, and accurate truncation flags.
            let detail = get_admin_request_detail(conn, req1_id, 100, 100, 100)?.unwrap();
            assert_eq!(detail.htlcs.len(), 2);
            assert!(!detail.htlcs_truncated);
            assert_eq!(detail.htlcs[0].offchain, Some(true));
            assert_eq!(detail.open_attempts.len(), 2);
            assert!(!detail.open_attempts_truncated);
            assert_eq!(detail.open_attempts[0].id, attempt_id);
            assert!(detail.actions.is_empty());
            assert!(!detail.actions_truncated);

            let truncated = get_admin_request_detail(conn, req1_id, 1, 1, 1)?.unwrap();
            assert_eq!(truncated.htlcs.len(), 1);
            assert!(truncated.htlcs_truncated);
            assert_eq!(truncated.open_attempts.len(), 1);
            assert!(truncated.open_attempts_truncated);

            let exact = get_admin_request_detail(conn, req1_id, 2, 2, 1)?.unwrap();
            assert_eq!(exact.htlcs.len(), 2);
            assert!(!exact.htlcs_truncated);
            assert_eq!(exact.open_attempts.len(), 2);
            assert!(!exact.open_attempts_truncated);

            Ok(())
        })
        .unwrap();
    }

    fn make_settled_request(
        conn: &mut Connection,
        kind: RequestKind,
        seq: u32,
        htlcs: &[NewRequestHtlc],
        now: i64,
    ) -> i64 {
        let (invoice_amount_msat, fee_msat, push_sat) = match kind {
            RequestKind::Receive => (100_000_000, 5_000_000, 95_000),
            RequestKind::Purchase => (5_000_000, 5_000_000, 0),
        };
        let mut preimage_bytes = [0u8; 32];
        preimage_bytes[0] = 0x77;
        preimage_bytes[28..32].copy_from_slice(&seq.to_be_bytes());
        let preimage = Preimage::from_bytes(preimage_bytes);
        let req_id = insert_channel_request(
            conn,
            &NewChannelRequest {
                kind,
                pubkey: format!("02{seq:064x}"),
                payment_hash: preimage.payment_hash_hex(),
                preimage,
                invoice: Some(format!("lnbc1req{seq}")),
                lnd_add_index: Some(u64::from(seq)),
                invoice_amount_msat,
                fee_msat,
                capacity_sat: 200_000,
                push_sat,
                created_at: now,
                expires_at: now + 600,
            },
        )
        .unwrap();
        assert!(
            transition_request_state(
                conn,
                req_id,
                RequestState::Registered,
                RequestState::Settling,
                &TransitionDetails {
                    now: now + 1,
                    ..Default::default()
                },
            )
            .unwrap()
        );
        assert!(settle_request_with_htlcs(conn, req_id, htlcs, now + 2).unwrap());
        req_id
    }

    fn action_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM admin_action", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn refund_and_open_attempt_exclude_each_other_and_enforce_preconditions() {
        let db = Db::open_in_memory().unwrap();
        let admin_pk = sample_pk('a');
        let tok = sample_hash('1');
        let t0: i64 = 1_731_628_800;

        db.with_conn(|conn| {
            insert_admin(conn, &admin_pk, "Alice", t0)?;
            assert!(create_admin_session(conn, &tok, &admin_pk, &|| t0)?.is_some());

            // 1. Order A: open attempt reserved first -> refund refused (in Rust AND by SQL trigger).
            let req_attempt_first = make_settled_request(
                conn,
                RequestKind::Purchase,
                1,
                &[NewRequestHtlc {
                    chan_id: 1001,
                    htlc_index: 1,
                    amount_msat: 5_000_000,
                    expiry_height: 850_000,
                }],
                t0,
            );
            crate::db::apply_htlc_resolutions(
                conn,
                req_attempt_first,
                &[crate::db::HtlcResolutionUpdate {
                    chan_id: 1001,
                    htlc_index: 1,
                    resolution: HtlcResolution::Settled,
                    offchain: true,
                }],
                t0 + 3,
            )?;
            let attempt = NewChannelOpenAttempt {
                id: format!("{:032x}", 1),
                request_id: req_attempt_first,
                pubkey: format!("02{:064x}", 1),
                capacity_sat: 200_000,
                push_sat: 0,
                zero_conf: true,
                taproot: true,
                baseline_open_channel_points: "[]".to_string(),
                baseline_closed_channel_points: "[]".to_string(),
                created_at: t0 + 4,
            };
            insert_channel_open_attempt(conn, &attempt)?;

            let refused_active =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 5, |tx, session, now| {
                    refund_request_in_tx(
                        tx,
                        session,
                        req_attempt_first,
                        "manual refund",
                        5_000_000,
                        &[],
                        now,
                    )
                })?;
            assert_eq!(
                refused_active,
                AdminWriteOutcome::Done(RefundRequestOutcome::ActiveOpenAttempt)
            );
            assert_eq!(action_count(conn), 0);
            // Direct SQL trigger also refuses it.
            assert!(
                conn.execute(
                    "UPDATE channel_request SET state = 'refunded' WHERE id = ?1",
                    params![req_attempt_first],
                )
                .is_err()
            );

            // 2. Order B: refund first -> open attempt insert refused by trigger.
            let req_refund_first = make_settled_request(
                conn,
                RequestKind::Purchase,
                2,
                &[NewRequestHtlc {
                    chan_id: 1002,
                    htlc_index: 1,
                    amount_msat: 5_000_000,
                    expiry_height: 850_000,
                }],
                t0,
            );
            crate::db::apply_htlc_resolutions(
                conn,
                req_refund_first,
                &[crate::db::HtlcResolutionUpdate {
                    chan_id: 1002,
                    htlc_index: 1,
                    resolution: HtlcResolution::Settled,
                    offchain: true,
                }],
                t0 + 3,
            )?;

            // Direct SQL transition to `refunded` without a matching `refund_request` action
            // row is refused by trigger.
            let missing_action_err = conn
                .execute(
                    "UPDATE channel_request SET state = 'refunded' WHERE id = ?1",
                    params![req_refund_first],
                )
                .unwrap_err()
                .to_string();
            assert!(
                missing_action_err.contains("matching refund_request action"),
                "expected missing refund action trigger error, got: {missing_action_err}"
            );

            let refunded =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 10, |tx, session, now| {
                    refund_request_in_tx(
                        tx,
                        session,
                        req_refund_first,
                        "paid back on-chain",
                        5_000_000,
                        &[],
                        now,
                    )
                })?;
            let action_id = match refunded {
                AdminWriteOutcome::Done(RefundRequestOutcome::Refunded {
                    request,
                    action,
                    from_state,
                    received_msat,
                }) => {
                    assert_eq!(request.state, RequestState::Refunded);
                    assert_eq!(from_state, RequestState::Settled);
                    assert_eq!(received_msat, 5_000_000);
                    assert_eq!(action.action, AdminActionKind::RefundRequest);
                    assert_eq!(action.request_id, Some(req_refund_first));
                    assert_eq!(action.amount_msat, Some(5_000_000));
                    assert_eq!(action.admin_pubkey, admin_pk);
                    assert_eq!(action.admin_name, "Alice");
                    assert_eq!(action.note.as_deref(), Some("paid back on-chain"));
                    action.id
                }
                other => panic!("expected Refunded, got {other:?}"),
            };
            assert_eq!(action_count(conn), 1);

            // Now inserting an open attempt for the refunded request is refused by SQL trigger.
            let attempt_after_refund = NewChannelOpenAttempt {
                id: format!("{:032x}", 2),
                request_id: req_refund_first,
                pubkey: format!("02{:064x}", 2),
                capacity_sat: 200_000,
                push_sat: 0,
                zero_conf: true,
                taproot: true,
                baseline_open_channel_points: "[]".to_string(),
                baseline_closed_channel_points: "[]".to_string(),
                created_at: t0 + 11,
            };
            let attempt_err = insert_channel_open_attempt(conn, &attempt_after_refund)
                .unwrap_err()
                .to_string();
            assert!(
                attempt_err.contains("settled state"),
                "expected settled-state trigger failure, got: {attempt_err}"
            );

            // A second refund of the same request is refused and writes no action row.
            let second_refund =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 12, |tx, session, now| {
                    refund_request_in_tx(
                        tx,
                        session,
                        req_refund_first,
                        "refund again",
                        5_000_000,
                        &[],
                        now,
                    )
                })?;
            assert_eq!(
                second_refund,
                AdminWriteOutcome::Done(RefundRequestOutcome::NotRefundableState {
                    state: RequestState::Refunded,
                    kind: RequestKind::Purchase,
                })
            );
            assert_eq!(action_count(conn), 1);

            // 3. Refund with a pending part is refused (Rust + SQL trigger) and writes no action.
            let req_pending = make_settled_request(
                conn,
                RequestKind::Purchase,
                3,
                &[NewRequestHtlc {
                    chan_id: 1003,
                    htlc_index: 1,
                    amount_msat: 5_000_000,
                    expiry_height: 850_000,
                }],
                t0,
            );
            let pending_refused =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 13, |tx, session, now| {
                    refund_request_in_tx(tx, session, req_pending, "too early", 0, &[], now)
                })?;
            assert_eq!(
                pending_refused,
                AdminWriteOutcome::Done(RefundRequestOutcome::PendingPaymentParts)
            );
            assert_eq!(action_count(conn), 1);
            let pending_sql_err = conn
                .execute(
                    "UPDATE channel_request SET state = 'refunded' WHERE id = ?1",
                    params![req_pending],
                )
                .unwrap_err()
                .to_string();
            assert!(pending_sql_err.contains("payment part is pending"));

            // 4. Receive (A) request in `settled` is not refundable (Rust + SQL trigger).
            let req_receive_settled = make_settled_request(
                conn,
                RequestKind::Receive,
                4,
                &[NewRequestHtlc {
                    chan_id: 1004,
                    htlc_index: 1,
                    amount_msat: 100_000_000,
                    expiry_height: 850_000,
                }],
                t0,
            );
            crate::db::apply_htlc_resolutions(
                conn,
                req_receive_settled,
                &[crate::db::HtlcResolutionUpdate {
                    chan_id: 1004,
                    htlc_index: 1,
                    resolution: HtlcResolution::Settled,
                    offchain: true,
                }],
                t0 + 3,
            )?;
            let receive_refused =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 14, |tx, session, now| {
                    refund_request_in_tx(
                        tx,
                        session,
                        req_receive_settled,
                        "wrong kind",
                        100_000_000,
                        &[],
                        now,
                    )
                })?;
            assert_eq!(
                receive_refused,
                AdminWriteOutcome::Done(RefundRequestOutcome::NotRefundableState {
                    state: RequestState::Settled,
                    kind: RequestKind::Receive,
                })
            );
            assert_eq!(action_count(conn), 1);
            assert!(
                conn.execute(
                    "UPDATE channel_request SET state = 'refunded' WHERE id = ?1",
                    params![req_receive_settled],
                )
                .is_err()
            );

            // An earlier attempt of the request was cancelled. The refund is recorded only
            // when the attempts are exactly the ones lnd was asked about.
            assert!(crate::db::cancel_open_attempt(
                conn,
                &attempt.id,
                crate::db::OpenAttemptState::Reserved,
                None,
                t0 + 40,
            )?);
            let checked: Vec<String> = load_refund_precheck(conn, req_attempt_first)?
                .unwrap()
                .attempts
                .into_iter()
                .map(|a| a.id)
                .collect();
            assert_eq!(checked, vec![attempt.id.clone()]);
            let actions_before = action_count(conn);
            for not_checked in [vec![], vec![format!("{:032x}", 99)]] {
                let outcome =
                    with_authenticated_admin_tx(conn, &tok, &|| t0 + 41, |tx, session, now| {
                        refund_request_in_tx(
                            tx,
                            session,
                            req_attempt_first,
                            "manual refund",
                            5_000_000,
                            &not_checked,
                            now,
                        )
                    })?;
                assert_eq!(
                    outcome,
                    AdminWriteOutcome::Done(RefundRequestOutcome::AttemptsChanged)
                );
            }
            assert_eq!(action_count(conn), actions_before);
            let outcome =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 42, |tx, session, now| {
                    refund_request_in_tx(
                        tx,
                        session,
                        req_attempt_first,
                        "manual refund",
                        5_000_000,
                        &checked,
                        now,
                    )
                })?;
            assert!(matches!(
                outcome,
                AdminWriteOutcome::Done(RefundRequestOutcome::Refunded { .. })
            ));

            // 5. Action rows cannot be updated or deleted, and survive admin removal.
            assert!(
                conn.execute(
                    "UPDATE admin_action SET note = 'tampered' WHERE id = ?1",
                    params![action_id],
                )
                .is_err()
            );
            assert!(
                conn.execute("DELETE FROM admin_action WHERE id = ?1", params![action_id])
                    .is_err()
            );
            assert_eq!(
                remove_admin(conn, &admin_pk, false)?,
                RemoveAdminOutcome::Removed
            );
            let detail = get_admin_request_detail(conn, req_refund_first, 10, 10, 10)?.unwrap();
            assert_eq!(detail.received_msat, 5_000_000);
            assert_eq!(detail.actions.len(), 1);
            assert_eq!(detail.actions[0].admin_pubkey, admin_pk);
            assert_eq!(detail.actions[0].admin_name, "Alice");
            assert_eq!(detail.actions[0].amount_msat, Some(5_000_000));

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn refund_amount_is_bounded_by_settled_parts_in_rust_and_sqlite() {
        let db = Db::open_in_memory().unwrap();
        let admin_pk = sample_pk('a');
        let tok = sample_hash('5');
        let t0: i64 = 1_731_628_800;

        db.with_conn(|conn| {
            insert_admin(conn, &admin_pk, "Alice", t0)?;
            assert!(create_admin_session(conn, &tok, &admin_pk, &|| t0)?.is_some());

            // Case 1: every payment part failed -> received = 0.
            let all_failed = make_settled_request(
                conn,
                RequestKind::Receive,
                50,
                &[NewRequestHtlc {
                    chan_id: 5001,
                    htlc_index: 1,
                    amount_msat: 100_000_000,
                    expiry_height: 850_000,
                }],
                t0,
            );
            let res = crate::db::apply_htlc_resolutions(
                conn,
                all_failed,
                &[crate::db::HtlcResolutionUpdate {
                    chan_id: 5001,
                    htlc_index: 1,
                    resolution: HtlcResolution::Failed,
                    offchain: false,
                }],
                t0 + 2,
            )?;
            assert!(res.moved_to_review);
            assert_eq!(
                get_admin_request_detail(conn, all_failed, 10, 10, 10)?
                    .unwrap()
                    .received_msat,
                0
            );

            // Any positive refund amount is refused by Rust and by the SQLite trigger.
            let pos_refused =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 10, |tx, session, now| {
                    refund_request_in_tx(tx, session, all_failed, "too high", 1, &[], now)
                })?;
            assert_eq!(
                pos_refused,
                AdminWriteOutcome::Done(RefundRequestOutcome::AmountExceedsReceived {
                    amount_msat: 1,
                    received_msat: 0,
                })
            );
            assert_eq!(action_count(conn), 0);

            let trig_zero_err = conn
                .execute(
                    "INSERT INTO admin_action (
                        admin_pubkey, admin_name, action, request_id, amount_msat, note, created_at
                     ) VALUES (?1, 'Alice', 'refund_request', ?2, 1, 'direct bypass', ?3)",
                    params![&admin_pk, all_failed, t0 + 11],
                )
                .unwrap_err()
                .to_string();
            assert!(
                trig_zero_err.contains("exceeds settled payment parts"),
                "expected refund bound trigger error, got: {trig_zero_err}"
            );

            // Refunding 0 closes the review request and records amount_msat = 0.
            let closed_zero =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 12, |tx, session, now| {
                    refund_request_in_tx(tx, session, all_failed, "nothing arrived", 0, &[], now)
                })?;
            match closed_zero {
                AdminWriteOutcome::Done(RefundRequestOutcome::Refunded {
                    request,
                    action,
                    received_msat,
                    ..
                }) => {
                    assert_eq!(request.state, RequestState::Refunded);
                    assert_eq!(received_msat, 0);
                    assert_eq!(action.amount_msat, Some(0));
                }
                other => panic!("expected Refunded with 0, got {other:?}"),
            }

            // Case 2: partial settlement (60M settled + 40M failed) -> received = 60M.
            let partial = make_settled_request(
                conn,
                RequestKind::Receive,
                51,
                &[
                    NewRequestHtlc {
                        chan_id: 5002,
                        htlc_index: 1,
                        amount_msat: 60_000_000,
                        expiry_height: 850_000,
                    },
                    NewRequestHtlc {
                        chan_id: 5002,
                        htlc_index: 2,
                        amount_msat: 40_000_000,
                        expiry_height: 850_000,
                    },
                ],
                t0,
            );
            crate::db::apply_htlc_resolutions(
                conn,
                partial,
                &[
                    crate::db::HtlcResolutionUpdate {
                        chan_id: 5002,
                        htlc_index: 1,
                        resolution: HtlcResolution::Settled,
                        offchain: true,
                    },
                    crate::db::HtlcResolutionUpdate {
                        chan_id: 5002,
                        htlc_index: 2,
                        resolution: HtlcResolution::Failed,
                        offchain: false,
                    },
                ],
                t0 + 2,
            )?;

            // 1 msat above the settled sum is refused (Rust and trigger).
            let above_refused =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 13, |tx, session, now| {
                    refund_request_in_tx(tx, session, partial, "too high", 60_000_001, &[], now)
                })?;
            assert_eq!(
                above_refused,
                AdminWriteOutcome::Done(RefundRequestOutcome::AmountExceedsReceived {
                    amount_msat: 60_000_001,
                    received_msat: 60_000_000,
                })
            );
            let trig_above_err = conn
                .execute(
                    "INSERT INTO admin_action (
                        admin_pubkey, admin_name, action, request_id, amount_msat, note, created_at
                     ) VALUES (?1, 'Alice', 'refund_request', ?2, 60000001, 'direct bypass', ?3)",
                    params![&admin_pk, partial, t0 + 14],
                )
                .unwrap_err()
                .to_string();
            assert!(trig_above_err.contains("exceeds settled payment parts"));

            // Table CHECK refuses NULL or negative amount_msat for refund_request, and
            // non-NULL amount_msat for other actions.
            assert!(
                conn.execute(
                    "INSERT INTO admin_action (
                        admin_pubkey, admin_name, action, request_id, amount_msat, note, created_at
                     ) VALUES (?1, 'Alice', 'refund_request', ?2, NULL, 'missing amt', ?3)",
                    params![&admin_pk, partial, t0 + 14],
                )
                .is_err()
            );
            assert!(
                conn.execute(
                    "INSERT INTO admin_action (
                        admin_pubkey, admin_name, action, request_id, amount_msat, note, created_at
                     ) VALUES (?1, 'Alice', 'refund_request', ?2, -1, 'negative amt', ?3)",
                    params![&admin_pk, partial, t0 + 14],
                )
                .is_err()
            );
            assert!(
                conn.execute(
                    "INSERT INTO admin_action (
                        admin_pubkey, admin_name, action, request_id, amount_msat, note, created_at
                     ) VALUES (?1, 'Alice', 'pause_channel_opening', NULL, 0, NULL, ?2)",
                    params![&admin_pk, t0 + 14],
                )
                .is_err()
            );

            // Exactly at the settled sum is accepted and stored on the action row.
            let exact =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 15, |tx, session, now| {
                    refund_request_in_tx(
                        tx,
                        session,
                        partial,
                        "returned settled 60M msat",
                        60_000_000,
                        &[],
                        now,
                    )
                })?;
            match exact {
                AdminWriteOutcome::Done(RefundRequestOutcome::Refunded {
                    request,
                    action,
                    received_msat,
                    ..
                }) => {
                    assert_eq!(request.state, RequestState::Refunded);
                    assert_eq!(received_msat, 60_000_000);
                    assert_eq!(action.amount_msat, Some(60_000_000));
                }
                other => panic!("expected Refunded at settled sum, got {other:?}"),
            }
            let detail = get_admin_request_detail(conn, partial, 10, 10, 10)?.unwrap();
            assert_eq!(detail.received_msat, 60_000_000);
            assert_eq!(detail.actions[0].amount_msat, Some(60_000_000));

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn return_to_settled_checks_settled_sum_accepts_onchain_and_ignores_old_parts() {
        let db = Db::open_in_memory().unwrap();
        let admin_pk = sample_pk('a');
        let tok = sample_hash('2');
        let t0: i64 = 1_731_628_800;

        db.with_conn(|conn| {
            insert_admin(conn, &admin_pk, "Alice", t0)?;
            assert!(create_admin_session(conn, &tok, &admin_pk, &|| t0)?.is_some());

            // 1. Shortfall: 60M settled + 40M failed on 100M invoice -> refused (Rust + SQL).
            let short_req = make_settled_request(
                conn,
                RequestKind::Receive,
                10,
                &[
                    NewRequestHtlc {
                        chan_id: 2001,
                        htlc_index: 1,
                        amount_msat: 60_000_000,
                        expiry_height: 850_000,
                    },
                    NewRequestHtlc {
                        chan_id: 2001,
                        htlc_index: 2,
                        amount_msat: 40_000_000,
                        expiry_height: 850_000,
                    },
                ],
                t0,
            );
            let res = crate::db::apply_htlc_resolutions(
                conn,
                short_req,
                &[
                    crate::db::HtlcResolutionUpdate {
                        chan_id: 2001,
                        htlc_index: 1,
                        resolution: HtlcResolution::Settled,
                        offchain: true,
                    },
                    crate::db::HtlcResolutionUpdate {
                        chan_id: 2001,
                        htlc_index: 2,
                        resolution: HtlcResolution::Failed,
                        offchain: false,
                    },
                ],
                t0 + 3,
            )?;
            assert!(res.moved_to_review);

            let short_out =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 10, |tx, session, now| {
                    return_request_to_settled_in_tx(tx, session, short_req, "try return", now)
                })?;
            assert_eq!(
                short_out,
                AdminWriteOutcome::Done(ReturnToSettledOutcome::InsufficientSettledAmount {
                    settled_msat: 60_000_000,
                    invoice_amount_msat: 100_000_000,
                })
            );
            assert_eq!(action_count(conn), 0);
            // SQL trigger enforces the same rule directly.
            let sql_short_err = conn
                .execute(
                    "UPDATE channel_request SET state = 'settled' WHERE id = ?1",
                    params![short_req],
                )
                .unwrap_err()
                .to_string();
            assert!(sql_short_err.contains("cover invoice_amount_msat"));

            // 2. On-chain settled part makes up the full amount (60M offchain + 40M onchain,
            // plus an overpaid 10M failed part): accepted, becomes openable, and re-running
            // apply_htlc_resolutions with the old parts does NOT send it back to `review`.
            let onchain_req = make_settled_request(
                conn,
                RequestKind::Receive,
                11,
                &[
                    NewRequestHtlc {
                        chan_id: 2002,
                        htlc_index: 1,
                        amount_msat: 60_000_000,
                        expiry_height: 850_000,
                    },
                    NewRequestHtlc {
                        chan_id: 2002,
                        htlc_index: 2,
                        amount_msat: 40_000_000,
                        expiry_height: 850_000,
                    },
                    NewRequestHtlc {
                        chan_id: 2002,
                        htlc_index: 3,
                        amount_msat: 10_000_000,
                        expiry_height: 850_000,
                    },
                ],
                t0,
            );
            // Resolve first two parts while part 3 is still pending -> enters review.
            let partial = crate::db::apply_htlc_resolutions(
                conn,
                onchain_req,
                &[
                    crate::db::HtlcResolutionUpdate {
                        chan_id: 2002,
                        htlc_index: 1,
                        resolution: HtlcResolution::Settled,
                        offchain: true,
                    },
                    crate::db::HtlcResolutionUpdate {
                        chan_id: 2002,
                        htlc_index: 2,
                        resolution: HtlcResolution::Settled,
                        offchain: false,
                    },
                ],
                t0 + 4,
            )?;
            assert!(partial.moved_to_review);
            assert!(!partial.no_part_pending);

            // Still has a pending part -> refused (even though settled parts already cover 100M).
            let pending_out =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 11, |tx, session, now| {
                    return_request_to_settled_in_tx(tx, session, onchain_req, "too early", now)
                })?;
            assert_eq!(
                pending_out,
                AdminWriteOutcome::Done(ReturnToSettledOutcome::PendingPaymentParts)
            );
            assert_eq!(action_count(conn), 0);

            // Resolve part 3 as failed -> no pending part, settled sum = 60M + 40M = 100M.
            let final_res = crate::db::apply_htlc_resolutions(
                conn,
                onchain_req,
                &[crate::db::HtlcResolutionUpdate {
                    chan_id: 2002,
                    htlc_index: 3,
                    resolution: HtlcResolution::Failed,
                    offchain: false,
                }],
                t0 + 5,
            )?;
            assert!(final_res.no_part_pending);

            let returned =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 12, |tx, session, now| {
                    return_request_to_settled_in_tx(
                        tx,
                        session,
                        onchain_req,
                        "on-chain claim confirmed 12 deep",
                        now,
                    )
                })?;
            match returned {
                AdminWriteOutcome::Done(ReturnToSettledOutcome::Returned { request, action }) => {
                    assert_eq!(request.state, RequestState::Settled);
                    assert_eq!(action.action, AdminActionKind::ReturnToSettled);
                    assert_eq!(action.request_id, Some(onchain_req));
                }
                other => panic!("expected Returned, got {other:?}"),
            }
            assert_eq!(action_count(conn), 1);

            // Old on-chain and failed parts must NOT send the returned request back to review.
            let recheck = crate::db::apply_htlc_resolutions(
                conn,
                onchain_req,
                &[
                    crate::db::HtlcResolutionUpdate {
                        chan_id: 2002,
                        htlc_index: 2,
                        resolution: HtlcResolution::Settled,
                        offchain: false,
                    },
                    crate::db::HtlcResolutionUpdate {
                        chan_id: 2002,
                        htlc_index: 3,
                        resolution: HtlcResolution::Failed,
                        offchain: false,
                    },
                ],
                t0 + 13,
            )?;
            assert_eq!(recheck.updated_parts, 0);
            assert!(!recheck.moved_to_review);
            assert!(recheck.no_part_pending);
            assert_eq!(
                crate::db::get_channel_request(conn, onchain_req)?
                    .unwrap()
                    .state,
                RequestState::Settled
            );
            assert!(
                crate::db::list_openable_requests(conn)?
                    .iter()
                    .any(|r| r.id == onchain_req)
            );

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn runtime_pause_blocks_open_attempt_trigger_and_ended_session_writes_nothing() {
        let db = Db::open_in_memory().unwrap();
        let admin_pk = sample_pk('a');
        let tok = sample_hash('3');
        let t0: i64 = 1_731_628_800;

        db.with_conn(|conn| {
            insert_admin(conn, &admin_pk, "Alice", t0)?;
            assert!(create_admin_session(conn, &tok, &admin_pk, &|| t0)?.is_some());
            assert!(!is_channel_opening_paused(conn)?);

            let req_id = make_settled_request(
                conn,
                RequestKind::Purchase,
                20,
                &[NewRequestHtlc {
                    chan_id: 3001,
                    htlc_index: 1,
                    amount_msat: 5_000_000,
                    expiry_height: 850_000,
                }],
                t0,
            );
            crate::db::apply_htlc_resolutions(
                conn,
                req_id,
                &[crate::db::HtlcResolutionUpdate {
                    chan_id: 3001,
                    htlc_index: 1,
                    resolution: HtlcResolution::Settled,
                    offchain: true,
                }],
                t0 + 3,
            )?;

            // Pause via authenticated tx -> writes 1 action row and persists flag.
            let paused =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 10, |tx, session, now| {
                    set_channel_opening_paused_in_tx(tx, session, true, Some("incident"), now)
                })?;
            match paused {
                AdminWriteOutcome::Done(out) => {
                    assert!(out.paused);
                    assert!(out.changed);
                    assert_eq!(
                        out.action.as_ref().map(|a| a.action),
                        Some(AdminActionKind::PauseChannelOpening)
                    );
                }
                other => panic!("expected Done, got {other:?}"),
            }
            assert!(is_channel_opening_paused(conn)?);
            assert_eq!(action_count(conn), 1);

            // Setting paused=true again is a no-op and writes no action row.
            let noop = with_authenticated_admin_tx(conn, &tok, &|| t0 + 11, |tx, session, now| {
                set_channel_opening_paused_in_tx(tx, session, true, Some("again"), now)
            })?;
            assert_eq!(
                noop,
                AdminWriteOutcome::Done(SetChannelOpeningOutcome {
                    paused: true,
                    changed: false,
                    action: None,
                })
            );
            assert_eq!(action_count(conn), 1);

            // Database trigger refuses reserving an open attempt while paused.
            let attempt = NewChannelOpenAttempt {
                id: format!("{:032x}", 20),
                request_id: req_id,
                pubkey: format!("02{:064x}", 20),
                capacity_sat: 200_000,
                push_sat: 0,
                zero_conf: true,
                taproot: true,
                baseline_open_channel_points: "[]".to_string(),
                baseline_closed_channel_points: "[]".to_string(),
                created_at: t0 + 12,
            };
            let err = insert_channel_open_attempt(conn, &attempt)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("channel opening is paused"),
                "expected paused trigger error, got: {err}"
            );

            // runtime_setting row cannot be deleted.
            assert!(conn.execute("DELETE FROM runtime_setting", []).is_err());

            // End the session, then attempt pause/resume and refund through
            // with_authenticated_admin_tx -> both return Unauthorized and write nothing.
            assert!(delete_admin_session(conn, &tok, &|| t0 + 15)?);
            let unauth_resume =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 16, |tx, session, now| {
                    set_channel_opening_paused_in_tx(tx, session, false, Some("nope"), now)
                })?;
            assert_eq!(unauth_resume, AdminWriteOutcome::Unauthorized);
            assert!(is_channel_opening_paused(conn)?);

            let unauth_refund =
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 17, |tx, session, now| {
                    refund_request_in_tx(tx, session, req_id, "nope", 5_000_000, &[], now)
                })?;
            assert_eq!(unauth_refund, AdminWriteOutcome::Unauthorized);
            assert_eq!(
                crate::db::get_channel_request(conn, req_id)?.unwrap().state,
                RequestState::Settled
            );
            assert_eq!(action_count(conn), 1);

            // Re-login, resume, verify open attempt now succeeds and actions page newest-first.
            let tok2 = sample_hash('4');
            assert!(create_admin_session(conn, &tok2, &admin_pk, &|| t0 + 20)?.is_some());
            let resumed =
                with_authenticated_admin_tx(conn, &tok2, &|| t0 + 21, |tx, session, now| {
                    set_channel_opening_paused_in_tx(tx, session, false, None, now)
                })?;
            assert!(matches!(
                resumed,
                AdminWriteOutcome::Done(SetChannelOpeningOutcome {
                    paused: false,
                    changed: true,
                    action: Some(_),
                })
            ));
            assert!(!is_channel_opening_paused(conn)?);
            insert_channel_open_attempt(conn, &attempt)?;

            let page1 = list_admin_actions(conn, None, 1)?;
            assert_eq!(page1.actions.len(), 1);
            assert_eq!(
                page1.actions[0].action,
                AdminActionKind::ResumeChannelOpening
            );
            assert!(page1.next_before_id.is_some());

            let page2 = list_admin_actions(conn, page1.next_before_id, 10)?;
            assert_eq!(page2.actions.len(), 1);
            assert_eq!(
                page2.actions[0].action,
                AdminActionKind::PauseChannelOpening
            );
            assert_eq!(page2.actions[0].amount_msat, None);
            assert_eq!(page2.next_before_id, None);

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn runtime_pause_blocks_the_preimage_read_and_the_decision_to_settle_until_resumed() {
        let db = Db::open_in_memory().unwrap();
        let admin_pk = sample_pk('a');
        let tok = sample_hash('6');
        let t0: i64 = 1_731_628_800;

        db.with_conn(|conn| {
            insert_admin(conn, &admin_pk, "Alice", t0)?;
            assert!(create_admin_session(conn, &tok, &admin_pk, &|| t0)?.is_some());

            // One request already in `settling`, one still in `registered`.
            let make_reg = |conn: &Connection, seq: u32| -> (i64, Preimage) {
                let mut bytes = [0u8; 32];
                bytes[0] = 0x88;
                bytes[28..32].copy_from_slice(&seq.to_be_bytes());
                let preimage = Preimage::from_bytes(bytes);
                let id = insert_channel_request(
                    conn,
                    &NewChannelRequest {
                        kind: RequestKind::Purchase,
                        pubkey: format!("02{seq:064x}"),
                        payment_hash: preimage.payment_hash_hex(),
                        preimage: preimage.clone(),
                        invoice: Some(format!("lnbc1pause{seq}")),
                        lnd_add_index: Some(u64::from(seq)),
                        invoice_amount_msat: 5_000_000,
                        fee_msat: 5_000_000,
                        capacity_sat: 200_000,
                        push_sat: 0,
                        created_at: t0,
                        expires_at: t0 + 600,
                    },
                )
                .unwrap();
                (id, preimage)
            };

            let (settling_id, settling_preimage) = make_reg(conn, 60);
            assert!(transition_request_state(
                conn,
                settling_id,
                RequestState::Registered,
                RequestState::Settling,
                &TransitionDetails {
                    now: t0 + 1,
                    ..Default::default()
                },
            )?);
            let (reg_id, _reg_preimage) = make_reg(conn, 61);

            // While unpaused, the settling preimage is readable.
            assert_eq!(
                crate::db::get_settling_preimage(conn, settling_id)?,
                Some(settling_preimage.clone())
            );

            // Pause channel opening.
            with_authenticated_admin_tx(conn, &tok, &|| t0 + 2, |tx, session, now| {
                set_channel_opening_paused_in_tx(tx, session, true, Some("pause"), now)
            })?;

            // While paused:
            // 1. Preimage read returns None for the `settling` row.
            assert_eq!(crate::db::get_settling_preimage(conn, settling_id)?, None);

            // 2. A payment that lnd shows as settled already is still recorded: that path
            // moves `registered -> settling` with the plain transition, which a pause does
            // not refuse. It takes no money; the preimage stays unreadable.
            let (found_settled_id, _) = make_reg(conn, 62);
            assert!(transition_request_state(
                conn,
                found_settled_id,
                RequestState::Registered,
                RequestState::Settling,
                &TransitionDetails {
                    now: t0 + 3,
                    ..Default::default()
                },
            )?);
            assert_eq!(
                crate::db::get_settling_preimage(conn, found_settled_id)?,
                None
            );

            // 3. `begin_settling_request`, the decision to settle a held payment, returns
            // `Paused` (not an error) and leaves the row `registered`.
            assert_eq!(
                crate::db::begin_settling_request(conn, reg_id, t0 + 3)?,
                crate::db::BeginSettlingOutcome::Paused
            );
            assert_eq!(
                crate::db::get_channel_request(conn, reg_id)?.unwrap().state,
                RequestState::Registered
            );

            // Resume channel opening.
            with_authenticated_admin_tx(conn, &tok, &|| t0 + 4, |tx, session, now| {
                set_channel_opening_paused_in_tx(tx, session, false, Some("resume"), now)
            })?;

            // Both work again after resume.
            assert_eq!(
                crate::db::get_settling_preimage(conn, settling_id)?,
                Some(settling_preimage)
            );
            assert_eq!(
                crate::db::begin_settling_request(conn, reg_id, t0 + 5)?,
                crate::db::BeginSettlingOutcome::Moved
            );
            assert_eq!(
                crate::db::get_channel_request(conn, reg_id)?.unwrap().state,
                RequestState::Settling
            );

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn m6c_triggers_uniqueness_actions_and_ended_session_invariants() {
        let db = Db::open_in_memory().unwrap();
        let admin_pk = sample_pk('a');
        let tok = sample_hash('9');
        let t0: i64 = 1_731_628_800;

        let cp1 = format!("{:064x}:0", 0x11u8);
        let cp2 = format!("{:064x}:1", 0x22u8);
        let cp_base = format!("{:064x}:0", 0x33u8);
        let cp_ack = format!("{:064x}:2", 0x44u8);

        db.with_conn(|conn| {
            insert_admin(conn, &admin_pk, "Alice", t0)?;
            assert!(create_admin_session(conn, &tok, &admin_pk, &|| t0)?.is_some());

            let make_final_settled = |conn: &mut Connection, seq: u32| -> (i64, String) {
                let req_id = make_settled_request(
                    conn,
                    RequestKind::Receive,
                    seq,
                    &[NewRequestHtlc {
                        chan_id: u64::from(4000 + seq),
                        htlc_index: 1,
                        amount_msat: 100_000_000,
                        expiry_height: 850_000,
                    }],
                    t0,
                );
                crate::db::apply_htlc_resolutions(
                    conn,
                    req_id,
                    &[crate::db::HtlcResolutionUpdate {
                        chan_id: u64::from(4000 + seq),
                        htlc_index: 1,
                        resolution: HtlcResolution::Settled,
                        offchain: true,
                    }],
                    t0 + 1,
                )
                .unwrap();
                let pk = format!("02{seq:064x}");
                (req_id, pk)
            };

            let (req1_id, pk1) = make_final_settled(conn, 70);
            let (req2_id, pk2) = make_final_settled(conn, 71);

            // Attempt 1a: reserved -> cancelled (never sent; failure_kind IS NULL).
            let unsent_id = format!("{:032x}", 701);
            insert_channel_open_attempt(
                conn,
                &NewChannelOpenAttempt {
                    id: unsent_id.clone(),
                    request_id: req1_id,
                    pubkey: pk1.clone(),
                    capacity_sat: 200_000,
                    push_sat: 95_000,
                    zero_conf: true,
                    taproot: true,
                    baseline_open_channel_points: format!(r#"["{cp_base}"]"#),
                    baseline_closed_channel_points: "[]".to_string(),
                    created_at: t0 + 2,
                },
            )?;
            assert!(crate::db::cancel_open_attempt(
                conn,
                &unsent_id,
                OpenAttemptState::Reserved,
                Some("never sent"),
                t0 + 3,
            )?);

            // Attempt 1b: reserved -> sent -> unknown -> cancelled (sent; failure_kind = Rejected).
            let sent_cancelled_id = format!("{:032x}", 702);
            insert_channel_open_attempt(
                conn,
                &NewChannelOpenAttempt {
                    id: sent_cancelled_id.clone(),
                    request_id: req1_id,
                    pubkey: pk1.clone(),
                    capacity_sat: 200_000,
                    push_sat: 95_000,
                    zero_conf: true,
                    taproot: true,
                    baseline_open_channel_points: format!(r#"["{cp_base}"]"#),
                    baseline_closed_channel_points: "[]".to_string(),
                    created_at: t0 + 4,
                },
            )?;
            assert!(crate::db::mark_open_attempt_sent(
                conn,
                &sent_cancelled_id,
                t0 + 5
            )?);
            assert!(crate::db::mark_open_attempt_unknown(
                conn,
                &sent_cancelled_id,
                crate::db::FailureKind::Rejected,
                Some("peer rejected"),
                t0 + 6,
            )?);
            assert!(crate::db::cancel_open_attempt(
                conn,
                &sent_cancelled_id,
                OpenAttemptState::Unknown,
                None,
                t0 + 7,
            )?);

            // 1. Raw SQL trigger checks on `cancelled` attempts:
            //    - `cancelled -> opened` WITHOUT a `mark_attempt_opened` action row is refused.
            let err = conn
                .execute(
                    "UPDATE channel_open_attempt
                     SET state = 'opened', channel_point = ?1, updated_at = ?2
                     WHERE id = ?3",
                    params![cp1, t0 + 8, sent_cancelled_id],
                )
                .unwrap_err()
                .to_string();
            assert!(err.contains("final channel_open_attempt cannot be modified"));

            //    - Every other change to a `cancelled` attempt is refused (error, updated_at, state='unknown').
            for sql in [
                "UPDATE channel_open_attempt SET error = 'tamper' WHERE id = ?1",
                "UPDATE channel_open_attempt SET updated_at = 9999999999 WHERE id = ?1",
                "UPDATE channel_open_attempt SET state = 'unknown' WHERE id = ?1",
            ] {
                assert!(conn.execute(sql, params![sent_cancelled_id]).is_err());
            }

            //    - Unsent cancelled attempt cannot get `acknowledge_channel` or `mark_attempt_opened`
            //      (both in Rust helper and in SQLite trigger).
            assert_eq!(
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 10, |tx, session, now| {
                    mark_attempt_opened_in_tx(tx, session, &unsent_id, &cp1, "try unsent", now)
                })?,
                AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::InvalidAttemptState {
                    state: OpenAttemptState::Cancelled,
                    was_sent: false,
                })
            );
            assert_eq!(action_count(conn), 0);
            assert!(
                conn.execute(
                    "INSERT INTO admin_action (admin_pubkey, admin_name, action, request_id, attempt_id, channel_point, note, created_at)
                     VALUES (?1, 'Alice', 'mark_attempt_opened', ?2, ?3, ?4, 'raw', ?5)",
                    params![admin_pk, req1_id, unsent_id, cp1, t0 + 10],
                )
                .is_err()
            );

            //    - With a `mark_attempt_opened` row for cp1, changing channel_point to cp2,
            //      changing `error`, or changing `failure_kind` is STILL refused by the trigger!
            {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute(
                    "INSERT INTO admin_action (admin_pubkey, admin_name, action, request_id, attempt_id, channel_point, note, created_at)
                     VALUES (?1, 'Alice', 'mark_attempt_opened', ?2, ?3, ?4, 'raw test', ?5)",
                    params![admin_pk, req1_id, sent_cancelled_id, cp1, t0 + 11],
                )?;
                // Different channel point -> refused.
                assert!(
                    tx.execute(
                        "UPDATE channel_open_attempt SET state = 'opened', channel_point = ?1, updated_at = ?2 WHERE id = ?3",
                        params![cp2, t0 + 11, sent_cancelled_id],
                    )
                    .is_err()
                );
                // Changing `error` alongside valid `cancelled -> opened` -> refused.
                assert!(
                    tx.execute(
                        "UPDATE channel_open_attempt SET state = 'opened', channel_point = ?1, error = 'changed', updated_at = ?2 WHERE id = ?3",
                        params![cp1, t0 + 11, sent_cancelled_id],
                    )
                    .is_err()
                );
                // Changing `failure_kind` alongside valid `cancelled -> opened` -> refused.
                assert!(
                    tx.execute(
                        "UPDATE channel_open_attempt SET state = 'opened', channel_point = ?1, failure_kind = 'ambiguous', updated_at = ?2 WHERE id = ?3",
                        params![cp1, t0 + 11, sent_cancelled_id],
                    )
                    .is_err()
                );
                // Changing `capacity_sat` alongside valid `cancelled -> opened` -> refused.
                assert!(
                    tx.execute(
                        "UPDATE channel_open_attempt SET state = 'opened', channel_point = ?1, capacity_sat = 200001, updated_at = ?2 WHERE id = ?3",
                        params![cp1, t0 + 11, sent_cancelled_id],
                    )
                    .is_err()
                );
                // Roll back the raw test transaction so action_count stays 0.
            }
            assert_eq!(action_count(conn), 0);

            // 2. Acknowledge channel: refused for baseline or matching-attempt without other attempt;
            //    accepted once; second call is idempotent (writes nothing); raw duplicate refused by unique index.
            assert_eq!(
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 12, |tx, session, now| {
                    acknowledge_channel_in_tx(
                        tx,
                        session,
                        &sent_cancelled_id,
                        &cp_base,
                        "in baseline",
                        Some(ObservedChannelList::Open),
                        false,
                        now,
                    )
                })?,
                AdminWriteOutcome::Done(AcknowledgeChannelOutcome::ChannelInBaseline)
            );
            assert_eq!(
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 12, |tx, session, now| {
                    acknowledge_channel_in_tx(
                        tx,
                        session,
                        &sent_cancelled_id,
                        &cp_ack,
                        "matches attempt",
                        Some(ObservedChannelList::Open),
                        true,
                        now,
                    )
                })?,
                AdminWriteOutcome::Done(AcknowledgeChannelOutcome::MatchesAttempt)
            );
            assert_eq!(action_count(conn), 0);

            let ack1 = with_authenticated_admin_tx(conn, &tok, &|| t0 + 13, |tx, session, now| {
                acknowledge_channel_in_tx(
                    tx,
                    session,
                    &sent_cancelled_id,
                    &cp_ack,
                    "wallet opened itself",
                    Some(ObservedChannelList::Open),
                    false,
                    now,
                )
            })?;
            assert!(matches!(
                ack1,
                AdminWriteOutcome::Done(AcknowledgeChannelOutcome::Acknowledged { .. })
            ));
            assert_eq!(action_count(conn), 1);

            // Second acknowledge is idempotent and writes nothing.
            let ack2 = with_authenticated_admin_tx(conn, &tok, &|| t0 + 14, |tx, session, now| {
                acknowledge_channel_in_tx(
                    tx,
                    session,
                    &sent_cancelled_id,
                    &cp_ack,
                    "second ack",
                    None,
                    false,
                    now,
                )
            })?;
            assert_eq!(
                ack2,
                AdminWriteOutcome::Done(AcknowledgeChannelOutcome::AlreadyAcknowledged {
                    attempt_id: sent_cancelled_id.clone(),
                    channel_point: cp_ack.clone(),
                })
            );
            assert_eq!(action_count(conn), 1);

            // Raw duplicate `acknowledge_channel` row is refused by the unique index.
            assert!(
                conn.execute(
                    "INSERT INTO admin_action (admin_pubkey, admin_name, action, request_id, attempt_id, channel_point, note, created_at)
                     VALUES (?1, 'Alice', 'acknowledge_channel', ?2, ?3, ?4, 'dup', ?5)",
                    params![admin_pk, req1_id, sent_cancelled_id, cp_ack, t0 + 14],
                )
                .is_err()
            );

            // 3. Mark opened: refused for baseline channel and for acknowledged channel;
            //    accepted for cp1 on sent cancelled attempt -> both attempt and request move to `opened`.
            assert_eq!(
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 15, |tx, session, now| {
                    mark_attempt_opened_in_tx(tx, session, &sent_cancelled_id, &cp_base, "base", now)
                })?,
                AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::ChannelInBaseline)
            );
            assert_eq!(
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 15, |tx, session, now| {
                    mark_attempt_opened_in_tx(tx, session, &sent_cancelled_id, &cp_ack, "acked", now)
                })?,
                AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::AlreadyAcknowledged)
            );
            assert_eq!(action_count(conn), 1);

            let opened = with_authenticated_admin_tx(conn, &tok, &|| t0 + 16, |tx, session, now| {
                mark_attempt_opened_in_tx(
                    tx,
                    session,
                    &sent_cancelled_id,
                    &cp1,
                    "closed before reconcile",
                    now,
                )
            })?;
            match opened {
                AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::Opened {
                    attempt,
                    request,
                    action,
                }) => {
                    assert_eq!(attempt.state, OpenAttemptState::Opened);
                    assert_eq!(attempt.channel_point.as_deref(), Some(cp1.as_str()));
                    assert_eq!(request.state, RequestState::Opened);
                    assert_eq!(request.channel_point.as_deref(), Some(cp1.as_str()));
                    assert_eq!(action.action, AdminActionKind::MarkAttemptOpened);
                    assert_eq!(action.attempt_id.as_deref(), Some(sent_cancelled_id.as_str()));
                    assert_eq!(action.channel_point.as_deref(), Some(cp1.as_str()));
                }
                other => panic!("expected Opened, got {other:?}"),
            }
            assert_eq!(action_count(conn), 2);

            // An `opened` attempt cannot be modified further in any way.
            assert!(
                conn.execute(
                    "UPDATE channel_open_attempt SET updated_at = ?1 WHERE id = ?2",
                    params![t0 + 17, sent_cancelled_id],
                )
                .is_err()
            );

            // 4. A channel point cannot be stored twice (both in Rust and by SQLite unique index).
            let attempt2_id = format!("{:032x}", 711);
            insert_channel_open_attempt(
                conn,
                &NewChannelOpenAttempt {
                    id: attempt2_id.clone(),
                    request_id: req2_id,
                    pubkey: pk2.clone(),
                    capacity_sat: 200_000,
                    push_sat: 95_000,
                    zero_conf: true,
                    taproot: true,
                    baseline_open_channel_points: "[]".to_string(),
                    baseline_closed_channel_points: "[]".to_string(),
                    created_at: t0 + 18,
                },
            )?;
            assert!(crate::db::mark_open_attempt_sent(conn, &attempt2_id, t0 + 19)?);
            assert!(crate::db::mark_open_attempt_unknown(
                conn,
                &attempt2_id,
                crate::db::FailureKind::Ambiguous,
                Some("timeout"),
                t0 + 20,
            )?);

            assert_eq!(
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 21, |tx, session, now| {
                    mark_attempt_opened_in_tx(tx, session, &attempt2_id, &cp1, "reuse cp", now)
                })?,
                AdminWriteOutcome::Done(MarkAttemptOpenedOutcome::ChannelPointAlreadyRecorded {
                    request_id: req1_id,
                })
            );
            assert_eq!(action_count(conn), 2);

            // Unique index on `channel_open_attempt(channel_point)` blocks raw SQL reuse too.
            assert!(
                conn.execute(
                    "UPDATE channel_open_attempt SET state = 'opened', channel_point = ?1, updated_at = ?2 WHERE id = ?3",
                    params![cp1, t0 + 21, attempt2_id],
                )
                .is_err()
            );

            // 5. `cancel_settling_request_in_tx`: refused for non-settling, succeeds for settling.
            assert_eq!(
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 22, |tx, session, now| {
                    cancel_settling_request_in_tx(tx, session, req2_id, "not settling", now)
                })?,
                AdminWriteOutcome::Done(CancelSettlingOutcome::NotSettling {
                    state: RequestState::Settled,
                })
            );
            assert_eq!(action_count(conn), 2);

            let settling_preimage = Preimage::from_bytes([0x99u8; 32]);
            let settling_id = insert_channel_request(
                conn,
                &NewChannelRequest {
                    kind: RequestKind::Purchase,
                    pubkey: sample_pk('c'),
                    payment_hash: settling_preimage.payment_hash_hex(),
                    preimage: settling_preimage,
                    invoice: Some("lnbc1settling".to_string()),
                    lnd_add_index: Some(777),
                    invoice_amount_msat: 5_000_000,
                    fee_msat: 5_000_000,
                    capacity_sat: 200_000,
                    push_sat: 0,
                    created_at: t0 + 22,
                    expires_at: t0 + 622,
                },
            )?;
            assert!(transition_request_state(
                conn,
                settling_id,
                RequestState::Registered,
                RequestState::Settling,
                &TransitionDetails {
                    now: t0 + 23,
                    ..Default::default()
                },
            )?);

            // End session BEFORE attempting all three writes -> each returns Unauthorized and writes nothing!
            assert!(delete_admin_session(conn, &tok, &|| t0 + 24)?);
            assert_eq!(
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 25, |tx, session, now| {
                    acknowledge_channel_in_tx(
                        tx,
                        session,
                        &attempt2_id,
                        &cp2,
                        "unauth",
                        Some(ObservedChannelList::Open),
                        false,
                        now,
                    )
                })?,
                AdminWriteOutcome::Unauthorized
            );
            assert_eq!(
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 25, |tx, session, now| {
                    mark_attempt_opened_in_tx(tx, session, &attempt2_id, &cp2, "unauth", now)
                })?,
                AdminWriteOutcome::Unauthorized
            );
            assert_eq!(
                with_authenticated_admin_tx(conn, &tok, &|| t0 + 25, |tx, session, now| {
                    cancel_settling_request_in_tx(tx, session, settling_id, "unauth", now)
                })?,
                AdminWriteOutcome::Unauthorized
            );
            assert_eq!(action_count(conn), 2);
            assert_eq!(
                crate::db::get_channel_request(conn, settling_id)?
                    .unwrap()
                    .state,
                RequestState::Settling
            );

            // Re-login and complete `cancel_settling_request_in_tx` -> `settling -> cancelled`.
            let tok2 = sample_hash('8');
            assert!(create_admin_session(conn, &tok2, &admin_pk, &|| t0 + 26)?.is_some());
            let cancelled =
                with_authenticated_admin_tx(conn, &tok2, &|| t0 + 27, |tx, session, now| {
                    cancel_settling_request_in_tx(
                        tx,
                        session,
                        settling_id,
                        "lnd deleted cancelled invoice",
                        now,
                    )
                })?;
            match cancelled {
                AdminWriteOutcome::Done(CancelSettlingOutcome::Cancelled { request, action }) => {
                    assert_eq!(request.state, RequestState::Cancelled);
                    assert_eq!(action.action, AdminActionKind::CancelSettlingRequest);
                    assert_eq!(action.request_id, Some(settling_id));
                    assert_eq!(action.attempt_id, None);
                    assert_eq!(action.channel_point, None);
                }
                other => panic!("expected Cancelled, got {other:?}"),
            }
            assert_eq!(action_count(conn), 3);

            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn daily_stats_buckets_by_utc_day_separates_created_and_opened_and_uses_indexes() {
        use crate::db::{
            Db, HtlcResolutionUpdate, NewChannelOpenAttempt, NewChannelRequest, NewRequestHtlc,
            OpenAttemptState, RequestKind, TransitionDetails, apply_htlc_resolutions,
            finalize_open_attempt, insert_channel_open_attempt, insert_channel_request,
            mark_open_attempt_sent, settle_request_with_htlcs, transition_request_state,
        };
        use crate::preimage::Preimage;

        let db = Db::open_in_memory().unwrap();
        // Day D = 2024-11-15 00:00:00 UTC (1731628800 is divisible by 86400).
        let day0: i64 = 1_731_628_800;
        assert_eq!(day0 % SECS_PER_DAY, 0);
        let day_prev = day0 - SECS_PER_DAY;
        let day_two_ago = day0 - 2 * SECS_PER_DAY;
        let day_outside_before = day0 - 3 * SECS_PER_DAY;
        let day_outside_after = day0 + SECS_PER_DAY;
        let now = day0 + 12 * 3600;

        let insert_req = |conn: &mut Connection,
                          seed: u8,
                          kind: RequestKind,
                          created_at: i64,
                          opened_at: Option<i64>|
         -> i64 {
            let preimage = Preimage::from_bytes([seed; 32]);
            let pubkey = format!("02{:02x}{}", seed, "a".repeat(62));
            let (invoice_amount_msat, fee_msat, capacity_sat, push_sat) = match kind {
                RequestKind::Receive => (100_000_000, 1_200_000, 1_010_000, 98_800),
                RequestKind::Purchase => (5_000_000, 5_000_000, 200_000, 0),
            };
            let id = insert_channel_request(
                conn,
                &NewChannelRequest {
                    kind,
                    pubkey: pubkey.clone(),
                    payment_hash: preimage.payment_hash_hex(),
                    preimage,
                    invoice: Some(format!("lnbc1seed{seed}")),
                    lnd_add_index: Some(u64::from(seed) + 1),
                    invoice_amount_msat,
                    fee_msat,
                    capacity_sat,
                    push_sat,
                    created_at,
                    expires_at: created_at + 600,
                },
            )
            .unwrap();

            if let Some(open_ts) = opened_at {
                assert!(
                    transition_request_state(
                        conn,
                        id,
                        RequestState::Registered,
                        RequestState::Settling,
                        &TransitionDetails {
                            now: created_at + 1,
                            ..Default::default()
                        },
                    )
                    .unwrap()
                );
                assert!(
                    settle_request_with_htlcs(
                        conn,
                        id,
                        &[NewRequestHtlc {
                            chan_id: u64::from(seed) + 100,
                            htlc_index: 0,
                            amount_msat: invoice_amount_msat,
                            expiry_height: 850_000,
                        }],
                        created_at + 2,
                    )
                    .unwrap()
                );
                apply_htlc_resolutions(
                    conn,
                    id,
                    &[HtlcResolutionUpdate {
                        chan_id: u64::from(seed) + 100,
                        htlc_index: 0,
                        resolution: HtlcResolution::Settled,
                        offchain: true,
                    }],
                    created_at + 3,
                )
                .unwrap();
                let attempt_id = format!("{:02x}{}", seed, "b".repeat(30));
                insert_channel_open_attempt(
                    conn,
                    &NewChannelOpenAttempt {
                        id: attempt_id.clone(),
                        request_id: id,
                        pubkey,
                        capacity_sat,
                        push_sat,
                        zero_conf: false,
                        taproot: false,
                        baseline_open_channel_points: "[]".to_string(),
                        baseline_closed_channel_points: "[]".to_string(),
                        created_at: open_ts - 1,
                    },
                )
                .unwrap();
                assert!(mark_open_attempt_sent(conn, &attempt_id, open_ts - 1).unwrap());
                let cp = format!("{:02x}{}:0", seed, "c".repeat(62));
                assert!(
                    finalize_open_attempt(
                        conn,
                        &attempt_id,
                        id,
                        OpenAttemptState::Sent,
                        &cp,
                        open_ts
                    )
                    .unwrap()
                );
            }
            id
        };

        db.with_conn(|conn| {
            // Outside window (before): created 3 days ago, opened 3 days ago -> neither counted.
            insert_req(
                conn,
                1,
                RequestKind::Receive,
                day_outside_before + 100,
                Some(day_outside_before + 200),
            );
            // Created outside window (3 days ago), opened inside window (today) -> only opened counted.
            insert_req(
                conn,
                2,
                RequestKind::Purchase,
                day_outside_before + 300,
                Some(day0 + 50),
            );
            // 23:59:59 UTC of yesterday (day_prev): lands on yesterday, opened today -> counts once under each.
            insert_req(conn, 3, RequestKind::Receive, day0 - 1, Some(day0 + 100));
            // 00:00:00 UTC of today (day0): lands on today (different day from 23:59:59), not opened.
            insert_req(conn, 4, RequestKind::Receive, day0, None);
            // Purchase created today, not opened.
            insert_req(conn, 5, RequestKind::Purchase, day0 + 3600, None);
            // Outside window (future timestamp >= tomorrow 00:00:00 UTC) -> not counted.
            insert_req(
                conn,
                6,
                RequestKind::Receive,
                day_outside_after,
                Some(day_outside_after + 10),
            );

            // 3-day window: day_two_ago (empty), day_prev, day0.
            let stats = get_admin_daily_stats(conn, 3, now)?;
            assert_eq!(stats.days, 3);
            assert_eq!(stats.generated_at, now);
            assert_eq!(stats.daily.len(), 3);

            // Oldest first, day_two_ago has all zeros.
            assert_eq!(
                stats.daily[0],
                DailyStatsDay {
                    day_start_unix: day_two_ago,
                    requests_created: DailyKindCounts {
                        receive: 0,
                        purchase: 0,
                    },
                    channels_opened: DailyKindCounts {
                        receive: 0,
                        purchase: 0,
                    },
                }
            );
            // Yesterday (day_prev): only the 23:59:59 receive request was created.
            assert_eq!(
                stats.daily[1],
                DailyStatsDay {
                    day_start_unix: day_prev,
                    requests_created: DailyKindCounts {
                        receive: 1,
                        purchase: 0,
                    },
                    channels_opened: DailyKindCounts {
                        receive: 0,
                        purchase: 0,
                    },
                }
            );
            // Today (day0): 1 receive (00:00:00) + 1 purchase created; 1 receive + 1 purchase opened.
            assert_eq!(
                stats.daily[2],
                DailyStatsDay {
                    day_start_unix: day0,
                    requests_created: DailyKindCounts {
                        receive: 1,
                        purchase: 1,
                    },
                    channels_opened: DailyKindCounts {
                        receive: 1,
                        purchase: 1,
                    },
                }
            );

            // Verify with EXPLAIN QUERY PLAN that both parts use their dedicated covering indexes.
            let explain = |sql: &str| -> Vec<String> {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                stmt.query_map(params![day_two_ago, day_outside_after], |row| {
                    row.get::<_, String>(3)
                })
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
            };
            let created_plan = explain(DAILY_STATS_CREATED_SQL);
            assert!(
                created_plan
                    .iter()
                    .any(|line| line.contains("idx_channel_request_created_at_kind")),
                "created query must use idx_channel_request_created_at_kind, got {created_plan:?}"
            );
            let opened_plan = explain(DAILY_STATS_OPENED_SQL);
            assert!(
                opened_plan
                    .iter()
                    .any(|line| line.contains("idx_channel_request_opened_at_kind")),
                "opened query must use idx_channel_request_opened_at_kind, got {opened_plan:?}"
            );

            Ok(())
        })
        .unwrap();
    }
}
