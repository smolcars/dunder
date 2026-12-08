use std::fmt;

use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, ffi, params,
};

use crate::alias::{Alias, MAX_ALIAS_LEN};
use crate::custodial::{
    BoxHtlcResolution, BoxHtlcResolutionUpdate, BoxPayment, BoxPaymentHtlc, BoxPaymentState,
    FinalityDecision, MAX_CUSTODIAL_COMMENT_CHARS, NewBoxPaymentHtlc, decide_finality,
};
use crate::withdrawal::{
    ADMIN_FAIL_WITHDRAWAL_EXPIRY_GRACE_SECS, BoxWithdrawal, BoxWithdrawalFailure,
    BoxWithdrawalState, LndPaymentFailureReason, is_valid_withdrawal_payment_request_text,
};

/// Errors returned by custodial store operations.
#[derive(Debug)]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    CorruptData(String),
    Overflow(&'static str),
    InvalidInput(&'static str),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(err) => write!(f, "sqlite error: {err}"),
            Self::CorruptData(msg) => write!(f, "corrupt lightning-box data: {msg}"),
            Self::Overflow(ctx) => write!(f, "arithmetic overflow while computing {ctx}"),
            Self::InvalidInput(msg) => write!(f, "invalid custodial payment input: {msg}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(err) => Some(err),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

/// Stored `box_user` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxUser {
    pub id: i64,
    pub alias: String,
    pub pubkey: String,
    pub pay_id: String,
    pub blocked: bool,
    pub created_at: i64,
}

/// Outcome of inserting a new `box_user` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertUserOutcome {
    Inserted(BoxUser),
    AliasTaken,
    AlreadyRegistered(BoxUser),
}

fn decode_user_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BoxUser> {
    let blocked_raw: i64 = row.get(4)?;
    let blocked = match blocked_raw {
        0 => false,
        1 => true,
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                4,
                rusqlite::types::Type::Integer,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid box_user.blocked value {other}"),
                )),
            ));
        }
    };
    Ok(BoxUser {
        id: row.get(0)?,
        alias: row.get(1)?,
        pubkey: row.get(2)?,
        pay_id: row.get(3)?,
        blocked,
        created_at: row.get(5)?,
    })
}

/// Looks up a Lightning Box user by 66-character lower-case hex public key.
pub fn get_user_by_pubkey(conn: &Connection, pubkey: &str) -> rusqlite::Result<Option<BoxUser>> {
    conn.query_row(
        "SELECT id, alias, pubkey, pay_id, blocked, created_at
         FROM box_user
         WHERE pubkey = ?1",
        params![pubkey],
        decode_user_row,
    )
    .optional()
}

/// Looks up a Lightning Box user by validated alias.
pub fn get_user_by_alias(conn: &Connection, alias: &Alias) -> rusqlite::Result<Option<BoxUser>> {
    conn.query_row(
        "SELECT id, alias, pubkey, pay_id, blocked, created_at
         FROM box_user
         WHERE alias = ?1",
        params![alias.as_str()],
        decode_user_row,
    )
    .optional()
}

/// Looks up a Lightning Box user by row id.
pub fn get_user_by_id(conn: &Connection, user_id: i64) -> rusqlite::Result<Option<BoxUser>> {
    conn.query_row(
        "SELECT id, alias, pubkey, pay_id, blocked, created_at
         FROM box_user
         WHERE id = ?1",
        params![user_id],
        decode_user_row,
    )
    .optional()
}

/// Looks up a Lightning Box user by 32-character lower-case hex pay id.
pub fn get_user_by_pay_id(conn: &Connection, pay_id: &str) -> rusqlite::Result<Option<BoxUser>> {
    conn.query_row(
        "SELECT id, alias, pubkey, pay_id, blocked, created_at
         FROM box_user
         WHERE pay_id = ?1",
        params![pay_id],
        decode_user_row,
    )
    .optional()
}

/// Inserts a new user inside one `BEGIN IMMEDIATE` transaction, letting SQLite's `UNIQUE`
/// constraints on `pubkey`, `alias` and `pay_id` decide any concurrent race.
///
/// If both the public key and the alias already exist, `AlreadyRegistered` takes precedence
/// so the caller receives the wallet's existing user. A `pay_id` collision is reported as an
/// error rather than retried silently.
pub fn insert_user(
    conn: &mut Connection,
    alias: &Alias,
    pubkey: &str,
    pay_id: &str,
    created_at: i64,
) -> rusqlite::Result<InsertUserOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match tx.execute(
        "INSERT INTO box_user (alias, pubkey, pay_id, blocked, created_at)
         VALUES (?1, ?2, ?3, 0, ?4)",
        params![alias.as_str(), pubkey, pay_id, created_at],
    ) {
        Ok(_) => {
            let id = tx.last_insert_rowid();
            tx.commit()?;
            Ok(InsertUserOutcome::Inserted(BoxUser {
                id,
                alias: alias.as_str().to_string(),
                pubkey: pubkey.to_string(),
                pay_id: pay_id.to_string(),
                blocked: false,
                created_at,
            }))
        }
        Err(rusqlite::Error::SqliteFailure(err, msg))
            if err.code == ErrorCode::ConstraintViolation
                && err.extended_code == ffi::SQLITE_CONSTRAINT_UNIQUE =>
        {
            if let Some(existing) = get_user_by_pubkey(&tx, pubkey)? {
                return Ok(InsertUserOutcome::AlreadyRegistered(existing));
            }
            if get_user_by_alias(&tx, alias)?.is_some() {
                return Ok(InsertUserOutcome::AliasTaken);
            }
            Err(rusqlite::Error::SqliteFailure(err, msg))
        }
        Err(err) => Err(err),
    }
}

/// Reads the persisted runtime pause flag from `box_setting`.
pub fn is_paused(conn: &Connection) -> rusqlite::Result<bool> {
    read_setting_flag(
        conn,
        "SELECT paused FROM box_setting WHERE id = 1",
        "paused",
    )
}

/// Reads the persisted runtime withdrawals pause flag from `box_setting`.
pub fn is_withdrawals_paused(conn: &Connection) -> rusqlite::Result<bool> {
    read_setting_flag(
        conn,
        "SELECT withdrawals_paused FROM box_setting WHERE id = 1",
        "withdrawals_paused",
    )
}

fn read_setting_flag(conn: &Connection, sql: &str, column: &str) -> rusqlite::Result<bool> {
    let flag: i64 = conn.query_row(sql, [], |row| row.get(0))?;
    match flag {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Integer,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid box_setting.{column} value {other}"),
            )),
        )),
    }
}

/// Limits checked inside the transaction when creating a custodial `box_payment`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustodialLimits {
    pub max_unpaid_invoices_per_user: u32,
    pub max_balance_msat: i64,
    pub max_total_balance_msat: i64,
}

/// Fields for inserting a new `unpaid` `box_payment` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBoxPayment {
    pub user_id: i64,
    pub payment_hash: String,
    pub amount_msat: i64,
    pub comment: Option<String>,
    pub expires_at: i64,
    pub created_at: i64,
}

/// Outcome of attempting to insert a new custodial payment after checking all three limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertPaymentOutcome {
    Inserted(BoxPayment),
    TooManyUnpaid,
    UserBalanceLimitExceeded,
    TotalBalanceLimitExceeded,
}

/// Result of applying final HTLC resolutions to a `settled` or `review` custodial payment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyBoxResolutionsOutcome {
    pub updated_parts: usize,
    /// `Some(credited_msat)` if this call moved the payment `settled -> credited`.
    pub moved_to_credited: Option<i64>,
    /// `true` if this call moved the payment `settled -> review`.
    pub moved_to_review: bool,
    /// `true` if no HTLC part of this payment remains in `pending`.
    pub no_part_pending: bool,
}

/// Summary of custodial funds, unfinished payments, and unfinished withdrawals checked at
/// startup when Lightning Box is switched off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustodialStateSummary {
    pub total_balance_msat: i64,
    pub unfinished_payments: u64,
    pub unfinished_withdrawals: u64,
}

impl CustodialStateSummary {
    pub const fn has_funds_or_unfinished(&self) -> bool {
        self.total_balance_msat > 0
            || self.unfinished_payments > 0
            || self.unfinished_withdrawals > 0
    }
}

/// Fields for inserting a new `reserved` `box_withdrawal` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBoxWithdrawal {
    pub user_id: i64,
    pub payment_hash: String,
    pub payment_request: String,
    pub amount_msat: i64,
    pub expires_at: i64,
    pub created_at: i64,
}

/// Outcome of attempting to insert a new custodial withdrawal inside one `IMMEDIATE` transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertWithdrawalOutcome {
    Inserted(BoxWithdrawal),
    Paused,
    WithdrawalInProgress,
    DuplicatePaymentHash,
    InsufficientBalance,
}

/// Outcome of moving a `reserved` withdrawal row to `sent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkSentOutcome {
    MarkedSent,
    Paused,
    NotReserved,
}

fn decode_payment_row(row: &rusqlite::Row<'_>) -> Result<BoxPayment, StoreError> {
    let id: i64 = row.get(0)?;
    let user_id: i64 = row.get(1)?;
    let payment_hash: String = row.get(2)?;
    let amount_msat: i64 = row.get(3)?;
    let comment: Option<String> = row.get(4)?;
    let state_str: String = row.get(5)?;
    let payment_request: Option<String> = row.get(6)?;
    let lnd_add_index_raw: Option<i64> = row.get(7)?;
    let expires_at: i64 = row.get(8)?;
    let credited_msat: Option<i64> = row.get(9)?;
    let created_at: i64 = row.get(10)?;
    let updated_at: i64 = row.get(11)?;

    let state = BoxPaymentState::parse(&state_str).ok_or_else(|| {
        StoreError::CorruptData(format!(
            "unknown box_payment.state {state_str:?} on payment {id}"
        ))
    })?;
    let lnd_add_index = lnd_add_index_raw
        .map(|raw| {
            u64::try_from(raw).map_err(|_| {
                StoreError::CorruptData(format!("negative lnd_add_index {raw} on box_payment {id}"))
            })
        })
        .transpose()?;

    Ok(BoxPayment {
        id,
        user_id,
        payment_hash,
        amount_msat,
        comment,
        state,
        payment_request,
        lnd_add_index,
        expires_at,
        credited_msat,
        created_at,
        updated_at,
    })
}

fn decode_htlc_row(row: &rusqlite::Row<'_>) -> Result<BoxPaymentHtlc, StoreError> {
    let payment_id: i64 = row.get(0)?;
    let chan_id_str: String = row.get(1)?;
    let htlc_index_str: String = row.get(2)?;
    let amount_msat: i64 = row.get(3)?;
    let res_str: String = row.get(4)?;
    let offchain_raw: Option<i64> = row.get(5)?;

    let chan_id = chan_id_str.parse::<u64>().map_err(|_| {
        StoreError::CorruptData(format!(
            "invalid chan_id {chan_id_str:?} on box_payment {payment_id}"
        ))
    })?;
    let htlc_index = htlc_index_str.parse::<u64>().map_err(|_| {
        StoreError::CorruptData(format!(
            "invalid htlc_index {htlc_index_str:?} on box_payment {payment_id}"
        ))
    })?;
    let resolution = BoxHtlcResolution::parse(&res_str).ok_or_else(|| {
        StoreError::CorruptData(format!(
            "unknown box_payment_htlc.resolution {res_str:?} on box_payment {payment_id}"
        ))
    })?;
    let offchain = match offchain_raw {
        None => None,
        Some(0) => Some(false),
        Some(1) => Some(true),
        Some(other) => {
            return Err(StoreError::CorruptData(format!(
                "invalid box_payment_htlc.offchain value {other} on box_payment {payment_id}"
            )));
        }
    };

    Ok(BoxPaymentHtlc {
        payment_id,
        chan_id,
        htlc_index,
        amount_msat,
        resolution,
        offchain,
    })
}

fn query_non_negative_sum(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
    ctx: &'static str,
) -> Result<i64, StoreError> {
    let sum: i64 = conn.query_row(sql, params, |row| row.get(0))?;
    if sum < 0 {
        return Err(StoreError::CorruptData(format!(
            "negative sum ({sum}) while computing {ctx}"
        )));
    }
    Ok(sum)
}

fn decode_withdrawal_row(row: &rusqlite::Row<'_>) -> Result<BoxWithdrawal, StoreError> {
    let id: i64 = row.get(0)?;
    let user_id: i64 = row.get(1)?;
    let payment_hash: String = row.get(2)?;
    let payment_request: String = row.get(3)?;
    let amount_msat: i64 = row.get(4)?;
    let state_str: String = row.get(5)?;
    let failure_raw: Option<String> = row.get(6)?;
    let lnd_reason_raw: Option<String> = row.get(7)?;
    let expires_at: i64 = row.get(8)?;
    let unknown_since: Option<i64> = row.get(9)?;
    let created_at: i64 = row.get(10)?;
    let updated_at: i64 = row.get(11)?;

    let state = BoxWithdrawalState::parse(&state_str).ok_or_else(|| {
        StoreError::CorruptData(format!(
            "unknown box_withdrawal.state {state_str:?} on withdrawal {id}"
        ))
    })?;
    let failure = failure_raw
        .map(|s| {
            BoxWithdrawalFailure::parse(&s).ok_or_else(|| {
                StoreError::CorruptData(format!(
                    "unknown box_withdrawal.failure {s:?} on withdrawal {id}"
                ))
            })
        })
        .transpose()?;
    let lnd_failure_reason = lnd_reason_raw
        .map(|s| {
            LndPaymentFailureReason::parse(&s).ok_or_else(|| {
                StoreError::CorruptData(format!(
                    "unknown box_withdrawal.lnd_failure_reason {s:?} on withdrawal {id}"
                ))
            })
        })
        .transpose()?;

    Ok(BoxWithdrawal {
        id,
        user_id,
        payment_hash,
        payment_request,
        amount_msat,
        state,
        failure,
        lnd_failure_reason,
        expires_at,
        unknown_since,
        created_at,
        updated_at,
    })
}

fn checked_net_non_negative(
    credited: i64,
    withdrawn: i64,
    ctx: &'static str,
) -> Result<i64, StoreError> {
    let net = credited
        .checked_sub(withdrawn)
        .ok_or(StoreError::Overflow(ctx))?;
    if net < 0 {
        return Err(StoreError::CorruptData(format!(
            "negative {ctx}: credited={credited} withdrawn={withdrawn}"
        )));
    }
    Ok(net)
}

/// What Dunder owes or may come to owe `user_id` for the per-user new-invoice limit:
/// credited payments minus `paid` withdrawals, plus invoice amounts of the user's `unpaid`,
/// `settled` and `review` payments. Withdrawals not yet `paid` do not free room.
fn user_exposure_msat(conn: &Connection, user_id: i64) -> Result<i64, StoreError> {
    let credited = query_non_negative_sum(
        conn,
        "SELECT COALESCE(SUM(credited_msat), 0)
         FROM box_payment
         WHERE user_id = ?1 AND state = 'credited'",
        &[&user_id],
        "user credited payments",
    )?;
    let paid_withdrawals = query_non_negative_sum(
        conn,
        "SELECT COALESCE(SUM(amount_msat), 0)
         FROM box_withdrawal
         WHERE user_id = ?1 AND state = 'paid'",
        &[&user_id],
        "user paid withdrawals",
    )?;
    let in_flight = query_non_negative_sum(
        conn,
        "SELECT COALESCE(SUM(amount_msat), 0)
         FROM box_payment
         WHERE user_id = ?1 AND state IN ('unpaid', 'settled', 'review')",
        &[&user_id],
        "user in-flight payments",
    )?;
    let net_credited = checked_net_non_negative(credited, paid_withdrawals, "user net credited")?;
    net_credited
        .checked_add(in_flight)
        .ok_or(StoreError::Overflow("user exposure"))
}

/// What Dunder owes or may come to owe across all users for the total new-invoice limit:
/// credited payments minus `paid` withdrawals, plus invoice amounts of `settled` and `review`
/// payments (`unpaid` invoices are intentionally excluded).
fn total_exposure_msat(conn: &Connection) -> Result<i64, StoreError> {
    let credited = query_non_negative_sum(
        conn,
        "SELECT COALESCE(SUM(credited_msat), 0)
         FROM box_payment
         WHERE state = 'credited'",
        &[],
        "total credited payments",
    )?;
    let paid_withdrawals = query_non_negative_sum(
        conn,
        "SELECT COALESCE(SUM(amount_msat), 0)
         FROM box_withdrawal
         WHERE state = 'paid'",
        &[],
        "total paid withdrawals",
    )?;
    let in_flight = query_non_negative_sum(
        conn,
        "SELECT COALESCE(SUM(amount_msat), 0)
         FROM box_payment
         WHERE state IN ('settled', 'review')",
        &[],
        "total in-flight payments",
    )?;
    let net_credited = checked_net_non_negative(credited, paid_withdrawals, "total net credited")?;
    net_credited
        .checked_add(in_flight)
        .ok_or(StoreError::Overflow("total exposure"))
}

/// `user_id`'s withdrawable custodial balance in millisatoshi, computed from stored rows:
/// the sum of `credited_msat` over the user's `credited` payments minus the sum of
/// `amount_msat` over their withdrawals in `reserved`, `sent`, `unknown` or `paid`.
pub fn get_user_balance_msat(conn: &Connection, user_id: i64) -> Result<i64, StoreError> {
    let credited = query_non_negative_sum(
        conn,
        "SELECT COALESCE(SUM(credited_msat), 0)
         FROM box_payment
         WHERE user_id = ?1 AND state = 'credited'",
        &[&user_id],
        "user credited payments",
    )?;
    let withdrawn = query_non_negative_sum(
        conn,
        "SELECT COALESCE(SUM(amount_msat), 0)
         FROM box_withdrawal
         WHERE user_id = ?1 AND state IN ('reserved', 'sent', 'unknown', 'paid')",
        &[&user_id],
        "user committed withdrawals",
    )?;
    checked_net_non_negative(credited, withdrawn, "user withdrawable balance")
}

/// Computes how much room (in msat) remains under `user_id`'s `max_balance_msat` limit,
/// for answering LNURL-pay step 1 terms. Returns `0` if the user is at or above the limit.
pub fn user_balance_room_msat(
    conn: &Connection,
    user_id: i64,
    max_balance_msat: i64,
) -> Result<i64, StoreError> {
    if max_balance_msat <= 0 {
        return Err(StoreError::InvalidInput(
            "max_balance_msat must be positive",
        ));
    }
    let exposure = user_exposure_msat(conn, user_id)?;
    if exposure >= max_balance_msat {
        Ok(0)
    } else {
        max_balance_msat
            .checked_sub(exposure)
            .ok_or(StoreError::Overflow("user balance room"))
    }
}

/// Reports whether the database holds any custodial balance, unfinished payment
/// (`unpaid`, `settled`, or `review`), or unfinished withdrawal (`reserved`, `sent`, or
/// `unknown`), used by the startup check when Lightning Box is off.
pub fn custodial_state_summary(conn: &Connection) -> Result<CustodialStateSummary, StoreError> {
    let total_credited = query_non_negative_sum(
        conn,
        "SELECT COALESCE(SUM(credited_msat), 0)
         FROM box_payment
         WHERE state = 'credited'",
        &[],
        "total credited payments",
    )?;
    let total_withdrawn = query_non_negative_sum(
        conn,
        "SELECT COALESCE(SUM(amount_msat), 0)
         FROM box_withdrawal
         WHERE state IN ('reserved', 'sent', 'unknown', 'paid')",
        &[],
        "total committed withdrawals",
    )?;
    let total_balance_msat =
        checked_net_non_negative(total_credited, total_withdrawn, "total custodial balance")?;

    let unfinished_payments_raw: i64 = conn.query_row(
        "SELECT COUNT(*)
         FROM box_payment
         WHERE state IN ('unpaid', 'settled', 'review')",
        [],
        |row| row.get(0),
    )?;
    let unfinished_payments = u64::try_from(unfinished_payments_raw).map_err(|_| {
        StoreError::CorruptData(format!(
            "negative unfinished payment count {unfinished_payments_raw}"
        ))
    })?;

    let unfinished_withdrawals_raw: i64 = conn.query_row(
        "SELECT COUNT(*)
         FROM box_withdrawal
         WHERE state IN ('reserved', 'sent', 'unknown')",
        [],
        |row| row.get(0),
    )?;
    let unfinished_withdrawals = u64::try_from(unfinished_withdrawals_raw).map_err(|_| {
        StoreError::CorruptData(format!(
            "negative unfinished withdrawal count {unfinished_withdrawals_raw}"
        ))
    })?;

    Ok(CustodialStateSummary {
        total_balance_msat,
        unfinished_payments,
        unfinished_withdrawals,
    })
}

/// Inserts an `unpaid` `box_payment` row after checking the three custodial limits inside
/// one `BEGIN IMMEDIATE` transaction.
pub fn insert_payment(
    conn: &mut Connection,
    payment: &NewBoxPayment,
    limits: CustodialLimits,
) -> Result<InsertPaymentOutcome, StoreError> {
    if payment.amount_msat <= 0 {
        return Err(StoreError::InvalidInput("amount_msat must be positive"));
    }
    if limits.max_unpaid_invoices_per_user == 0 {
        return Err(StoreError::InvalidInput(
            "max_unpaid_invoices_per_user must be positive",
        ));
    }
    if limits.max_balance_msat <= 0 || limits.max_total_balance_msat <= 0 {
        return Err(StoreError::InvalidInput("balance limits must be positive"));
    }
    if let Some(ref comment) = payment.comment
        && (comment.chars().count() > MAX_CUSTODIAL_COMMENT_CHARS || comment.contains('\0'))
    {
        return Err(StoreError::InvalidInput(
            "comment exceeds 144 characters or contains NUL",
        ));
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    let unpaid_count: i64 = tx.query_row(
        "SELECT COUNT(*)
         FROM box_payment
         WHERE user_id = ?1 AND state = 'unpaid'",
        params![payment.user_id],
        |row| row.get(0),
    )?;
    if unpaid_count >= i64::from(limits.max_unpaid_invoices_per_user) {
        return Ok(InsertPaymentOutcome::TooManyUnpaid);
    }

    let user_exposure = user_exposure_msat(&tx, payment.user_id)?;
    let user_after = user_exposure
        .checked_add(payment.amount_msat)
        .ok_or(StoreError::Overflow("user exposure plus payment amount"))?;
    if user_after > limits.max_balance_msat {
        return Ok(InsertPaymentOutcome::UserBalanceLimitExceeded);
    }

    let total_exposure = total_exposure_msat(&tx)?;
    let total_after = total_exposure
        .checked_add(payment.amount_msat)
        .ok_or(StoreError::Overflow("total exposure plus payment amount"))?;
    if total_after > limits.max_total_balance_msat {
        return Ok(InsertPaymentOutcome::TotalBalanceLimitExceeded);
    }

    tx.execute(
        "INSERT INTO box_payment (
            user_id, payment_hash, amount_msat, comment, state,
            payment_request, lnd_add_index, expires_at, credited_msat,
            created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, 'unpaid', NULL, NULL, ?5, NULL, ?6, ?6)",
        params![
            payment.user_id,
            payment.payment_hash,
            payment.amount_msat,
            payment.comment,
            payment.expires_at,
            payment.created_at,
        ],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;

    Ok(InsertPaymentOutcome::Inserted(BoxPayment {
        id,
        user_id: payment.user_id,
        payment_hash: payment.payment_hash.clone(),
        amount_msat: payment.amount_msat,
        comment: payment.comment.clone(),
        state: BoxPaymentState::Unpaid,
        payment_request: None,
        lnd_add_index: None,
        expires_at: payment.expires_at,
        credited_msat: None,
        created_at: payment.created_at,
        updated_at: payment.created_at,
    }))
}

/// Stores `payment_request` and `lnd_add_index` on an `unpaid` `box_payment` row (once only).
pub fn set_payment_invoice(
    conn: &mut Connection,
    payment_id: i64,
    payment_request: &str,
    lnd_add_index: u64,
    now_secs: i64,
) -> Result<bool, StoreError> {
    if payment_request.trim().is_empty() || payment_request.contains('\0') {
        return Err(StoreError::InvalidInput("invalid payment_request"));
    }
    if lnd_add_index == 0 {
        return Err(StoreError::InvalidInput("lnd_add_index must be positive"));
    }
    let add_index_i64 = i64::try_from(lnd_add_index)
        .map_err(|_| StoreError::Overflow("lnd_add_index exceeds i64::MAX"))?;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE box_payment
         SET payment_request = ?1, lnd_add_index = ?2, updated_at = ?3
         WHERE id = ?4
           AND state = 'unpaid'
           AND payment_request IS NULL
           AND lnd_add_index IS NULL",
        params![payment_request, add_index_i64, now_secs, payment_id],
    )?;
    tx.commit()?;
    Ok(changed == 1)
}

/// Looks up one `box_payment` row by id.
pub fn get_payment(conn: &Connection, payment_id: i64) -> Result<Option<BoxPayment>, StoreError> {
    let row = conn
        .query_row(
            "SELECT id, user_id, payment_hash, amount_msat, comment, state,
                    payment_request, lnd_add_index, expires_at, credited_msat,
                    created_at, updated_at
             FROM box_payment
             WHERE id = ?1",
            params![payment_id],
            |row| Ok(decode_payment_row(row)),
        )
        .optional()?;
    row.transpose()
}

/// Lists all rows the custodial payment worker must examine: `unpaid`, `settled`, and
/// `review` rows that still have a `pending` HTLC part. Ordered oldest first (`id ASC`).
pub fn list_active_payments(conn: &Connection) -> Result<Vec<BoxPayment>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, user_id, payment_hash, amount_msat, comment, state,
                payment_request, lnd_add_index, expires_at, credited_msat,
                created_at, updated_at
         FROM box_payment
         WHERE state IN ('unpaid', 'settled')
            OR (
                state = 'review'
                AND EXISTS (
                    SELECT 1 FROM box_payment_htlc h
                    WHERE h.payment_id = box_payment.id
                      AND h.resolution = 'pending'
                )
            )
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], |row| Ok(decode_payment_row(row)))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

/// Lists all recorded HTLC parts for `payment_id`.
pub fn list_payment_htlcs(
    conn: &Connection,
    payment_id: i64,
) -> Result<Vec<BoxPaymentHtlc>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT payment_id, chan_id, htlc_index, amount_msat, resolution, offchain
         FROM box_payment_htlc
         WHERE payment_id = ?1
         ORDER BY chan_id ASC, htlc_index ASC",
    )?;
    let rows = stmt.query_map(params![payment_id], |row| Ok(decode_htlc_row(row)))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

/// Atomically moves `payment_id` from `unpaid` to `settled` and inserts every settled HTLC
/// part with resolution `pending` inside one `BEGIN IMMEDIATE` transaction.
pub fn settle_payment_with_htlcs(
    conn: &mut Connection,
    payment_id: i64,
    htlcs: &[NewBoxPaymentHtlc],
    now_secs: i64,
) -> Result<bool, StoreError> {
    if htlcs.is_empty() {
        return Err(StoreError::InvalidInput("htlcs must not be empty"));
    }
    let mut sum_msat: i64 = 0;
    for htlc in htlcs {
        if htlc.amount_msat < 0 {
            return Err(StoreError::InvalidInput(
                "HTLC part amount_msat is negative",
            ));
        }
        sum_msat = sum_msat
            .checked_add(htlc.amount_msat)
            .ok_or(StoreError::Overflow("settled HTLC parts sum"))?;
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current: Option<(String, i64)> = tx
        .query_row(
            "SELECT state, amount_msat FROM box_payment WHERE id = ?1",
            params![payment_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((state_str, invoice_amount_msat)) = current else {
        return Ok(false);
    };
    if state_str != BoxPaymentState::Unpaid.as_str() {
        return Ok(false);
    }
    if sum_msat < invoice_amount_msat {
        return Err(StoreError::InvalidInput(
            "settled HTLC parts sum to less than payment amount_msat",
        ));
    }

    let changed = tx.execute(
        "UPDATE box_payment
         SET state = 'settled', updated_at = ?1
         WHERE id = ?2 AND state = 'unpaid'",
        params![now_secs, payment_id],
    )?;
    if changed == 0 {
        return Ok(false);
    }

    {
        let mut stmt = tx.prepare(
            "INSERT INTO box_payment_htlc (
                payment_id, chan_id, htlc_index, amount_msat, resolution, offchain
            ) VALUES (?1, ?2, ?3, ?4, 'pending', NULL)",
        )?;
        for htlc in htlcs {
            stmt.execute(params![
                payment_id,
                htlc.chan_id.to_string(),
                htlc.htlc_index.to_string(),
                htlc.amount_msat,
            ])?;
        }
    }

    tx.commit()?;
    Ok(true)
}

/// Atomically records final HTLC resolutions (`pending -> settled` or `pending -> failed`)
/// for a `settled` or `review` payment, and in the same `BEGIN IMMEDIATE` transaction
/// moves a `settled` payment to `credited` (when every part settled off-chain) or `review`
/// (when any part failed or was claimed on-chain).
pub fn apply_payment_htlc_resolutions(
    conn: &mut Connection,
    payment_id: i64,
    updates: &[BoxHtlcResolutionUpdate],
    now_secs: i64,
) -> Result<ApplyBoxResolutionsOutcome, StoreError> {
    for upd in updates {
        if !BoxHtlcResolution::Pending.can_transition_to(upd.resolution) {
            return Err(StoreError::InvalidInput(
                "disallowed box_payment_htlc resolution target",
            ));
        }
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let state_raw: Option<String> = tx
        .query_row(
            "SELECT state FROM box_payment WHERE id = ?1",
            params![payment_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(state_str) = state_raw else {
        return Ok(ApplyBoxResolutionsOutcome {
            updated_parts: 0,
            moved_to_credited: None,
            moved_to_review: false,
            no_part_pending: true,
        });
    };
    let state = BoxPaymentState::parse(&state_str).ok_or_else(|| {
        StoreError::CorruptData(format!(
            "unknown box_payment.state {state_str:?} on payment {payment_id}"
        ))
    })?;
    if !matches!(state, BoxPaymentState::Settled | BoxPaymentState::Review) {
        return Ok(ApplyBoxResolutionsOutcome {
            updated_parts: 0,
            moved_to_credited: None,
            moved_to_review: false,
            no_part_pending: true,
        });
    }

    let mut updated_parts = 0usize;
    {
        let mut stmt = tx.prepare(
            "UPDATE box_payment_htlc
             SET resolution = ?1, offchain = ?2
             WHERE payment_id = ?3
               AND chan_id = ?4
               AND htlc_index = ?5
               AND resolution = 'pending'",
        )?;
        for upd in updates {
            let n = stmt.execute(params![
                upd.resolution.as_str(),
                i64::from(upd.offchain),
                payment_id,
                upd.chan_id.to_string(),
                upd.htlc_index.to_string(),
            ])?;
            updated_parts += n;
        }
    }

    let parts = list_payment_htlcs(&tx, payment_id)?;
    let no_part_pending = !parts
        .iter()
        .any(|p| p.resolution == BoxHtlcResolution::Pending);

    let decision = decide_finality(state, &parts)
        .map_err(|msg| StoreError::CorruptData(format!("box_payment {payment_id}: {msg}")))?;

    let mut moved_to_credited = None;
    let mut moved_to_review = false;
    match decision {
        FinalityDecision::Credit { credited_msat } => {
            let changed = tx.execute(
                "UPDATE box_payment
                 SET state = 'credited', credited_msat = ?1, updated_at = ?2
                 WHERE id = ?3 AND state = 'settled'",
                params![credited_msat, now_secs, payment_id],
            )?;
            if changed == 1 {
                moved_to_credited = Some(credited_msat);
            }
        }
        FinalityDecision::Review => {
            let changed = tx.execute(
                "UPDATE box_payment
                 SET state = 'review', updated_at = ?1
                 WHERE id = ?2 AND state = 'settled'",
                params![now_secs, payment_id],
            )?;
            moved_to_review = changed == 1;
        }
        FinalityDecision::Wait => {}
    }

    tx.commit()?;
    Ok(ApplyBoxResolutionsOutcome {
        updated_parts,
        moved_to_credited,
        moved_to_review,
        no_part_pending,
    })
}

/// Moves an `unpaid` `box_payment` row to `expired`, but only if it still is as the caller
/// saw it: with or without an invoice. The worker decides from a row it read before it asked
/// lnd. If the invoice request stored its invoice in between, the decision was made about a
/// row that no longer exists, and nothing is written.
pub fn expire_payment(
    conn: &Connection,
    payment_id: i64,
    seen_with_invoice: bool,
    now_secs: i64,
) -> Result<bool, StoreError> {
    let changed = conn.execute(
        "UPDATE box_payment
         SET state = 'expired', updated_at = ?1
         WHERE id = ?2 AND state = 'unpaid' AND (lnd_add_index IS NOT NULL) = ?3",
        params![now_secs, payment_id, seen_with_invoice],
    )?;
    Ok(changed == 1)
}

/// An `expired` payment that is due to be deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiredPayment {
    pub id: i64,
    pub updated_at: i64,
    pub payment_hash: String,
}

/// Lists up to `limit` `expired` payments whose `updated_at <= cutoff_secs`, oldest first,
/// starting behind the row with `after = (updated_at, id)`. An `expired` row never changes,
/// so that pair is a stable position, and the partial index on `updated_at` leads straight
/// to it. The index is named in the query because SQLite otherwise reads every `expired` row
/// and sorts them.
pub fn list_expired_payments_before(
    conn: &Connection,
    cutoff_secs: i64,
    after: Option<(i64, i64)>,
    limit: u32,
) -> Result<Vec<ExpiredPayment>, StoreError> {
    let (after_updated_at, after_id) = after.unwrap_or((i64::MIN, i64::MIN));
    let mut stmt = conn.prepare(
        "SELECT id, updated_at, payment_hash
         FROM box_payment INDEXED BY idx_box_payment_expired_updated_at
         WHERE state = 'expired' AND updated_at <= ?1 AND (updated_at, id) > (?2, ?3)
         ORDER BY updated_at ASC, id ASC
         LIMIT ?4",
    )?;
    let rows = stmt.query_map(
        params![cutoff_secs, after_updated_at, after_id, limit],
        |row| {
            Ok(ExpiredPayment {
                id: row.get(0)?,
                updated_at: row.get(1)?,
                payment_hash: row.get(2)?,
            })
        },
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Deletes one `expired` `box_payment` row.
pub fn delete_expired_payment(conn: &Connection, payment_id: i64) -> Result<bool, StoreError> {
    let deleted = conn.execute(
        "DELETE FROM box_payment WHERE id = ?1 AND state = 'expired'",
        params![payment_id],
    )?;
    Ok(deleted == 1)
}

/// Inserts a new `reserved` `box_withdrawal` row in one `BEGIN IMMEDIATE` transaction after
/// checking in Rust that withdrawals are not paused, the user has no withdrawal in progress,
/// the payment hash is new, and the amount is within the user's balance.
pub fn insert_withdrawal(
    conn: &mut Connection,
    withdrawal: &NewBoxWithdrawal,
) -> Result<InsertWithdrawalOutcome, StoreError> {
    if withdrawal.amount_msat <= 0 {
        return Err(StoreError::InvalidInput("amount_msat must be positive"));
    }
    if !is_valid_withdrawal_payment_request_text(&withdrawal.payment_request) {
        return Err(StoreError::InvalidInput(
            "invalid withdrawal payment_request",
        ));
    }
    if withdrawal.payment_hash.len() != 64
        || !withdrawal
            .payment_hash
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(StoreError::InvalidInput("invalid withdrawal payment_hash"));
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    if is_withdrawals_paused(&tx)? {
        return Ok(InsertWithdrawalOutcome::Paused);
    }

    let in_progress: bool = tx
        .query_row(
            "SELECT 1 FROM box_withdrawal
             WHERE user_id = ?1 AND state IN ('reserved', 'sent', 'unknown')
             LIMIT 1",
            params![withdrawal.user_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if in_progress {
        return Ok(InsertWithdrawalOutcome::WithdrawalInProgress);
    }

    let hash_exists: bool = tx
        .query_row(
            "SELECT 1 FROM box_withdrawal WHERE payment_hash = ?1 LIMIT 1",
            params![withdrawal.payment_hash],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if hash_exists {
        return Ok(InsertWithdrawalOutcome::DuplicatePaymentHash);
    }

    let balance_msat = get_user_balance_msat(&tx, withdrawal.user_id)?;
    if withdrawal.amount_msat > balance_msat {
        return Ok(InsertWithdrawalOutcome::InsufficientBalance);
    }

    tx.execute(
        "INSERT INTO box_withdrawal (
            user_id, payment_hash, payment_request, amount_msat, state,
            failure, lnd_failure_reason, expires_at, unknown_since,
            created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, 'reserved', NULL, NULL, ?5, NULL, ?6, ?6)",
        params![
            withdrawal.user_id,
            withdrawal.payment_hash,
            withdrawal.payment_request,
            withdrawal.amount_msat,
            withdrawal.expires_at,
            withdrawal.created_at,
        ],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;

    Ok(InsertWithdrawalOutcome::Inserted(BoxWithdrawal {
        id,
        user_id: withdrawal.user_id,
        payment_hash: withdrawal.payment_hash.clone(),
        payment_request: withdrawal.payment_request.clone(),
        amount_msat: withdrawal.amount_msat,
        state: BoxWithdrawalState::Reserved,
        failure: None,
        lnd_failure_reason: None,
        expires_at: withdrawal.expires_at,
        unknown_since: None,
        created_at: withdrawal.created_at,
        updated_at: withdrawal.created_at,
    }))
}

/// Moves a `reserved` withdrawal row to `sent`.
///
/// The database trigger refuses the move to `sent` while `box_setting.withdrawals_paused = 1`;
/// in that case this function returns `Ok(MarkSentOutcome::Paused)` so the payout worker can
/// mark the row `failed` (`not_sent`) without calling lnd.
pub fn mark_sent(
    conn: &mut Connection,
    withdrawal_id: i64,
    now_secs: i64,
) -> Result<MarkSentOutcome, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match tx.execute(
        "UPDATE box_withdrawal
         SET state = 'sent', updated_at = ?1
         WHERE id = ?2 AND state = 'reserved'",
        params![now_secs, withdrawal_id],
    ) {
        Ok(1) => {
            tx.commit()?;
            Ok(MarkSentOutcome::MarkedSent)
        }
        Ok(_) => {
            tx.commit()?;
            Ok(MarkSentOutcome::NotReserved)
        }
        Err(rusqlite::Error::SqliteFailure(err, msg))
            if err.code == ErrorCode::ConstraintViolation
                && err.extended_code == ffi::SQLITE_CONSTRAINT_TRIGGER =>
        {
            if is_withdrawals_paused(&tx)? {
                Ok(MarkSentOutcome::Paused)
            } else {
                Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(err, msg)))
            }
        }
        Err(err) => Err(StoreError::Sqlite(err)),
    }
}

/// Moves a `sent` or `unknown` withdrawal row to `paid`.
pub fn mark_paid(
    conn: &mut Connection,
    withdrawal_id: i64,
    now_secs: i64,
) -> Result<bool, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE box_withdrawal
         SET state = 'paid', updated_at = ?1
         WHERE id = ?2 AND state IN ('sent', 'unknown')",
        params![now_secs, withdrawal_id],
    )?;
    tx.commit()?;
    Ok(changed == 1)
}

/// Moves a `reserved` withdrawal row to `failed` with `failure = 'not_sent'`.
pub fn mark_failed_not_sent(
    conn: &mut Connection,
    withdrawal_id: i64,
    now_secs: i64,
) -> Result<bool, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE box_withdrawal
         SET state = 'failed', failure = 'not_sent', updated_at = ?1
         WHERE id = ?2 AND state = 'reserved'",
        params![now_secs, withdrawal_id],
    )?;
    tx.commit()?;
    Ok(changed == 1)
}

/// Moves a `sent` or `unknown` withdrawal row to `failed` with `failure = 'lnd_failed'` and
/// lnd's reported failure reason.
pub fn mark_lnd_failed(
    conn: &mut Connection,
    withdrawal_id: i64,
    reason: LndPaymentFailureReason,
    now_secs: i64,
) -> Result<bool, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE box_withdrawal
         SET state = 'failed', failure = 'lnd_failed', lnd_failure_reason = ?1, updated_at = ?2
         WHERE id = ?3 AND state IN ('sent', 'unknown')",
        params![reason.as_str(), now_secs, withdrawal_id],
    )?;
    tx.commit()?;
    Ok(changed == 1)
}

/// Moves a `sent` withdrawal row to `unknown`, recording `unknown_since` on that first move.
/// Calling it on an already-`unknown` row leaves `unknown_since` untouched and returns `false`.
pub fn mark_unknown(
    conn: &mut Connection,
    withdrawal_id: i64,
    now_secs: i64,
) -> Result<bool, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE box_withdrawal
         SET state = 'unknown', unknown_since = ?1, updated_at = ?1
         WHERE id = ?2 AND state = 'sent'",
        params![now_secs, withdrawal_id],
    )?;
    tx.commit()?;
    Ok(changed == 1)
}

/// At start-up, before the HTTP server accepts requests, moves every `reserved` withdrawal
/// row to `failed` (`not_sent`).
pub fn fail_reserved_at_startup(conn: &mut Connection, now_secs: i64) -> Result<usize, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE box_withdrawal
         SET state = 'failed', failure = 'not_sent', updated_at = ?1
         WHERE state = 'reserved'",
        params![now_secs],
    )?;
    tx.commit()?;
    Ok(changed)
}

const WITHDRAWAL_SELECT_COLUMNS: &str = "id, user_id, payment_hash, payment_request, amount_msat,
    state, failure, lnd_failure_reason, expires_at, unknown_since, created_at, updated_at";

/// Looks up one `box_withdrawal` row by id.
pub fn get_withdrawal(
    conn: &Connection,
    withdrawal_id: i64,
) -> Result<Option<BoxWithdrawal>, StoreError> {
    let sql = format!("SELECT {WITHDRAWAL_SELECT_COLUMNS} FROM box_withdrawal WHERE id = ?1");
    let row = conn
        .query_row(&sql, params![withdrawal_id], |row| {
            Ok(decode_withdrawal_row(row))
        })
        .optional()?;
    row.transpose()
}

/// Looks up one `box_withdrawal` row by lower-case 64-character hex payment hash.
pub fn get_withdrawal_by_hash(
    conn: &Connection,
    payment_hash: &str,
) -> Result<Option<BoxWithdrawal>, StoreError> {
    let sql =
        format!("SELECT {WITHDRAWAL_SELECT_COLUMNS} FROM box_withdrawal WHERE payment_hash = ?1");
    let row = conn
        .query_row(&sql, params![payment_hash], |row| {
            Ok(decode_withdrawal_row(row))
        })
        .optional()?;
    row.transpose()
}

/// Returns the user's most recent withdrawal row (`id DESC`), if any.
pub fn get_latest_withdrawal_for_user(
    conn: &Connection,
    user_id: i64,
) -> Result<Option<BoxWithdrawal>, StoreError> {
    let sql = format!(
        "SELECT {WITHDRAWAL_SELECT_COLUMNS}
         FROM box_withdrawal
         WHERE user_id = ?1
         ORDER BY id DESC
         LIMIT 1"
    );
    let row = conn
        .query_row(&sql, params![user_id], |row| Ok(decode_withdrawal_row(row)))
        .optional()?;
    row.transpose()
}

/// Lists all `reserved` withdrawals oldest first (`id ASC`), for the payout worker.
pub fn list_reserved_withdrawals(conn: &Connection) -> Result<Vec<BoxWithdrawal>, StoreError> {
    let sql = format!(
        "SELECT {WITHDRAWAL_SELECT_COLUMNS}
         FROM box_withdrawal
         WHERE state = 'reserved'
         ORDER BY id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |row| Ok(decode_withdrawal_row(row)))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

/// Lists all `sent` and `unknown` withdrawals oldest first (`id ASC`), for the payout worker's
/// tracking resolver.
pub fn list_unresolved_withdrawals(conn: &Connection) -> Result<Vec<BoxWithdrawal>, StoreError> {
    let sql = format!(
        "SELECT {WITHDRAWAL_SELECT_COLUMNS}
         FROM box_withdrawal
         WHERE state IN ('sent', 'unknown')
         ORDER BY id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |row| Ok(decode_withdrawal_row(row)))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

/// Seconds per UTC day (integer arithmetic; no leap seconds in Unix time).
pub const BOX_SECS_PER_DAY: i64 = 86_400;

/// Kind of recorded Lightning Box admin action (`box_admin_action.action`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoxAdminActionKind {
    Pause,
    Resume,
    PauseWithdrawals,
    ResumeWithdrawals,
    BlockUser,
    UnblockUser,
    RemoveUser,
    CreditPayment,
    FailWithdrawal,
}

impl BoxAdminActionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::PauseWithdrawals => "pause_withdrawals",
            Self::ResumeWithdrawals => "resume_withdrawals",
            Self::BlockUser => "block_user",
            Self::UnblockUser => "unblock_user",
            Self::RemoveUser => "remove_user",
            Self::CreditPayment => "credit_payment",
            Self::FailWithdrawal => "fail_withdrawal",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pause" => Some(Self::Pause),
            "resume" => Some(Self::Resume),
            "pause_withdrawals" => Some(Self::PauseWithdrawals),
            "resume_withdrawals" => Some(Self::ResumeWithdrawals),
            "block_user" => Some(Self::BlockUser),
            "unblock_user" => Some(Self::UnblockUser),
            "remove_user" => Some(Self::RemoveUser),
            "credit_payment" => Some(Self::CreditPayment),
            "fail_withdrawal" => Some(Self::FailWithdrawal),
            _ => None,
        }
    }
}

impl fmt::Display for BoxAdminActionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Stored `box_admin_action` audit row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxAdminAction {
    pub id: i64,
    pub action: BoxAdminActionKind,
    pub user_pubkey: Option<String>,
    pub user_alias: Option<String>,
    pub payment_id: Option<i64>,
    pub withdrawal_id: Option<i64>,
    pub amount_msat: Option<i64>,
    pub lnd_restarted: Option<bool>,
    pub history_intact: Option<bool>,
    pub note: Option<String>,
    pub admin_pubkey: String,
    pub admin_name: String,
    pub created_at: i64,
}

/// Outcome of toggling `box_setting.paused` or `box_setting.withdrawals_paused`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetBoxPauseOutcome {
    pub paused: bool,
    pub changed: bool,
    pub action: Option<BoxAdminAction>,
}

/// Outcome of blocking or unblocking a Lightning Box user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetUserBlockedOutcome {
    Updated {
        user: Box<BoxUser>,
        balance_msat: i64,
        changed: bool,
        action: Option<Box<BoxAdminAction>>,
    },
    NotFound,
}

/// Outcome of removing a Lightning Box user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveUserOutcome {
    Removed {
        user: Box<BoxUser>,
        action: Box<BoxAdminAction>,
    },
    NotFound,
    HasPaymentsOrWithdrawals,
}

/// Outcome of crediting a `review` custodial payment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreditPaymentOutcome {
    Credited {
        payment: Box<BoxPayment>,
        action: Box<BoxAdminAction>,
        user_pubkey: String,
        new_balance_msat: i64,
    },
    NotFound,
    NotInReview {
        state: BoxPaymentState,
    },
    PendingPaymentParts,
    AmountExceedsSettled {
        amount_msat: i64,
        settled_msat: i128,
    },
}

/// Outcome of recording an `unknown` withdrawal as `failed` (`admin`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailWithdrawalOutcome {
    Failed {
        withdrawal: Box<BoxWithdrawal>,
        action: Box<BoxAdminAction>,
        user_pubkey: String,
        new_balance_msat: i64,
    },
    NotFound,
    NotUnknown {
        state: BoxWithdrawalState,
    },
    NotExpiredLongEnough {
        eligible_at: i64,
    },
}

/// Database-sourced Lightning Box overview numbers (cached for 5 seconds by the admin API;
/// switches and hub counters are read live alongside this).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BoxOverviewDb {
    pub users_total: u64,
    pub users_blocked: u64,
    pub total_owed_msat: i64,
    pub payments_unpaid: u64,
    pub payments_settled: u64,
    pub payments_review: u64,
    pub withdrawals_reserved: u64,
    pub withdrawals_sent: u64,
    pub withdrawals_unknown: u64,
}

/// Filter for [`list_users`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxUserFilter<'a> {
    ExactPubkey(&'a str),
    AliasPrefix(&'a str),
}

/// A `box_user` row paired with their computed withdrawable balance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxUserWithBalance {
    pub user: BoxUser,
    pub balance_msat: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxUsersPage {
    pub users: Vec<BoxUserWithBalance>,
    pub next_before_id: Option<i64>,
}

/// A `box_payment` row paired with its HTLC parts when in `settled` or `review`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxPaymentWithParts {
    pub payment: BoxPayment,
    pub parts: Option<Vec<BoxPaymentHtlc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxPaymentsPage {
    pub payments: Vec<BoxPaymentWithParts>,
    pub next_before_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxWithdrawalsPage {
    pub withdrawals: Vec<BoxWithdrawal>,
    pub next_before_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxAdminActionsPage {
    pub actions: Vec<BoxAdminAction>,
    pub next_before_id: Option<i64>,
}

/// Single user detail with balance, newest payments, and newest withdrawals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxUserDetail {
    pub user: BoxUser,
    pub balance_msat: i64,
    pub payments: Vec<BoxPaymentWithParts>,
    pub payments_truncated: bool,
    pub withdrawals: Vec<BoxWithdrawal>,
    pub withdrawals_truncated: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BoxDailyPaymentsStats {
    pub count: u64,
    pub credited_msat: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BoxDailyWithdrawalsStats {
    pub count: u64,
    pub amount_msat: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxDailyStatsDay {
    pub day_start_unix: i64,
    pub users_registered: u64,
    pub payments_credited: BoxDailyPaymentsStats,
    pub withdrawals_paid: BoxDailyWithdrawalsStats,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxDailyStats {
    pub days: u32,
    pub generated_at: i64,
    pub daily: Vec<BoxDailyStatsDay>,
}

struct NewBoxAdminAction<'a> {
    action: BoxAdminActionKind,
    user_pubkey: Option<&'a str>,
    user_alias: Option<&'a str>,
    payment_id: Option<i64>,
    withdrawal_id: Option<i64>,
    amount_msat: Option<i64>,
    lnd_restarted: Option<bool>,
    history_intact: Option<bool>,
    note: Option<&'a str>,
    admin_pubkey: &'a str,
    admin_name: &'a str,
    created_at: i64,
}

fn insert_box_admin_action_in_tx(
    tx: &Transaction<'_>,
    new: NewBoxAdminAction<'_>,
) -> Result<BoxAdminAction, StoreError> {
    tx.execute(
        "INSERT INTO box_admin_action (
            action, user_pubkey, user_alias, payment_id, withdrawal_id,
            amount_msat, lnd_restarted, history_intact, note,
            admin_pubkey, admin_name, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            new.action.as_str(),
            new.user_pubkey,
            new.user_alias,
            new.payment_id,
            new.withdrawal_id,
            new.amount_msat,
            new.lnd_restarted.map(i64::from),
            new.history_intact.map(i64::from),
            new.note,
            new.admin_pubkey,
            new.admin_name,
            new.created_at,
        ],
    )?;
    let id = tx.last_insert_rowid();
    Ok(BoxAdminAction {
        id,
        action: new.action,
        user_pubkey: new.user_pubkey.map(str::to_string),
        user_alias: new.user_alias.map(str::to_string),
        payment_id: new.payment_id,
        withdrawal_id: new.withdrawal_id,
        amount_msat: new.amount_msat,
        lnd_restarted: new.lnd_restarted,
        history_intact: new.history_intact,
        note: new.note.map(str::to_string),
        admin_pubkey: new.admin_pubkey.to_string(),
        admin_name: new.admin_name.to_string(),
        created_at: new.created_at,
    })
}

fn decode_box_admin_action_row(row: &rusqlite::Row<'_>) -> Result<BoxAdminAction, StoreError> {
    let id: i64 = row.get(0)?;
    let action_str: String = row.get(1)?;
    let user_pubkey: Option<String> = row.get(2)?;
    let user_alias: Option<String> = row.get(3)?;
    let payment_id: Option<i64> = row.get(4)?;
    let withdrawal_id: Option<i64> = row.get(5)?;
    let amount_msat: Option<i64> = row.get(6)?;
    let lnd_restarted_raw: Option<i64> = row.get(7)?;
    let history_intact_raw: Option<i64> = row.get(8)?;
    let note: Option<String> = row.get(9)?;
    let admin_pubkey: String = row.get(10)?;
    let admin_name: String = row.get(11)?;
    let created_at: i64 = row.get(12)?;

    let action = BoxAdminActionKind::parse(&action_str).ok_or_else(|| {
        StoreError::CorruptData(format!(
            "unknown box_admin_action.action {action_str:?} on action {id}"
        ))
    })?;
    let decode_opt_one = |raw: Option<i64>, col: &str| -> Result<Option<bool>, StoreError> {
        match raw {
            None => Ok(None),
            Some(1) => Ok(Some(true)),
            Some(other) => Err(StoreError::CorruptData(format!(
                "invalid box_admin_action.{col} value {other} on action {id}"
            ))),
        }
    };
    let lnd_restarted = decode_opt_one(lnd_restarted_raw, "lnd_restarted")?;
    let history_intact = decode_opt_one(history_intact_raw, "history_intact")?;

    Ok(BoxAdminAction {
        id,
        action,
        user_pubkey,
        user_alias,
        payment_id,
        withdrawal_id,
        amount_msat,
        lnd_restarted,
        history_intact,
        note,
        admin_pubkey,
        admin_name,
        created_at,
    })
}

/// Sets `box_setting.paused` inside an existing write transaction and records a `pause` or
/// `resume` row in `box_admin_action` when the value changes.
///
/// Setting the value it already has writes no action row and returns `changed: false`.
pub fn set_paused_in_tx(
    tx: &Transaction<'_>,
    admin_pubkey: &str,
    admin_name: &str,
    paused: bool,
    note: Option<&str>,
    now_secs: i64,
) -> Result<SetBoxPauseOutcome, StoreError> {
    let current = is_paused(tx)?;
    if current == paused {
        return Ok(SetBoxPauseOutcome {
            paused,
            changed: false,
            action: None,
        });
    }

    let updated = tx.execute(
        "UPDATE box_setting SET paused = ?1, updated_at = ?2 WHERE id = 1",
        params![i64::from(paused), now_secs],
    )?;
    if updated != 1 {
        return Err(StoreError::CorruptData(
            "box_setting row missing during pause update".to_string(),
        ));
    }

    let kind = if paused {
        BoxAdminActionKind::Pause
    } else {
        BoxAdminActionKind::Resume
    };
    let action = insert_box_admin_action_in_tx(
        tx,
        NewBoxAdminAction {
            action: kind,
            user_pubkey: None,
            user_alias: None,
            payment_id: None,
            withdrawal_id: None,
            amount_msat: None,
            lnd_restarted: None,
            history_intact: None,
            note,
            admin_pubkey,
            admin_name,
            created_at: now_secs,
        },
    )?;

    Ok(SetBoxPauseOutcome {
        paused,
        changed: true,
        action: Some(action),
    })
}

/// Sets `box_setting.withdrawals_paused` inside an existing write transaction and records a
/// `pause_withdrawals` or `resume_withdrawals` row in `box_admin_action` when the value changes.
///
/// Setting the value it already has writes no action row and returns `changed: false`.
pub fn set_withdrawals_paused_in_tx(
    tx: &Transaction<'_>,
    admin_pubkey: &str,
    admin_name: &str,
    paused: bool,
    note: Option<&str>,
    now_secs: i64,
) -> Result<SetBoxPauseOutcome, StoreError> {
    let current = is_withdrawals_paused(tx)?;
    if current == paused {
        return Ok(SetBoxPauseOutcome {
            paused,
            changed: false,
            action: None,
        });
    }

    let updated = tx.execute(
        "UPDATE box_setting SET withdrawals_paused = ?1, updated_at = ?2 WHERE id = 1",
        params![i64::from(paused), now_secs],
    )?;
    if updated != 1 {
        return Err(StoreError::CorruptData(
            "box_setting row missing during withdrawals_paused update".to_string(),
        ));
    }

    let kind = if paused {
        BoxAdminActionKind::PauseWithdrawals
    } else {
        BoxAdminActionKind::ResumeWithdrawals
    };
    let action = insert_box_admin_action_in_tx(
        tx,
        NewBoxAdminAction {
            action: kind,
            user_pubkey: None,
            user_alias: None,
            payment_id: None,
            withdrawal_id: None,
            amount_msat: None,
            lnd_restarted: None,
            history_intact: None,
            note,
            admin_pubkey,
            admin_name,
            created_at: now_secs,
        },
    )?;

    Ok(SetBoxPauseOutcome {
        paused,
        changed: true,
        action: Some(action),
    })
}

/// Sets `box_user.blocked` inside an existing write transaction and records a `block_user`
/// or `unblock_user` row in `box_admin_action` when the value changes.
///
/// Setting the value it already has writes no action row and returns `changed: false`.
pub fn set_user_blocked_in_tx(
    tx: &Transaction<'_>,
    admin_pubkey: &str,
    admin_name: &str,
    user_id: i64,
    blocked: bool,
    note: Option<&str>,
    now_secs: i64,
) -> Result<SetUserBlockedOutcome, StoreError> {
    let Some(mut user) = get_user_by_id(tx, user_id)? else {
        return Ok(SetUserBlockedOutcome::NotFound);
    };
    let balance_msat = get_user_balance_msat(tx, user.id)?;
    if user.blocked == blocked {
        return Ok(SetUserBlockedOutcome::Updated {
            user: Box::new(user),
            balance_msat,
            changed: false,
            action: None,
        });
    }

    let updated = tx.execute(
        "UPDATE box_user SET blocked = ?1 WHERE id = ?2",
        params![i64::from(blocked), user.id],
    )?;
    if updated != 1 {
        return Err(StoreError::CorruptData(format!(
            "box_user {user_id} disappeared during blocked update"
        )));
    }
    user.blocked = blocked;

    let kind = if blocked {
        BoxAdminActionKind::BlockUser
    } else {
        BoxAdminActionKind::UnblockUser
    };
    let action = insert_box_admin_action_in_tx(
        tx,
        NewBoxAdminAction {
            action: kind,
            user_pubkey: Some(&user.pubkey),
            user_alias: Some(&user.alias),
            payment_id: None,
            withdrawal_id: None,
            amount_msat: None,
            lnd_restarted: None,
            history_intact: None,
            note,
            admin_pubkey,
            admin_name,
            created_at: now_secs,
        },
    )?;

    Ok(SetUserBlockedOutcome::Updated {
        user: Box::new(user),
        balance_msat,
        changed: true,
        action: Some(Box::new(action)),
    })
}

/// Removes a `box_user` row (freeing their alias) inside an existing write transaction,
/// recording a `remove_user` action row with text copies of the user's pubkey and alias.
///
/// Refused while the user has any `box_payment` or `box_withdrawal` row. An `expired` payment
/// row counts too: it is the record that its invoice is still to be deleted from lnd, and
/// the payment worker deletes the row once that is done.
pub fn remove_user_in_tx(
    tx: &Transaction<'_>,
    admin_pubkey: &str,
    admin_name: &str,
    user_id: i64,
    note: Option<&str>,
    now_secs: i64,
) -> Result<RemoveUserOutcome, StoreError> {
    let Some(user) = get_user_by_id(tx, user_id)? else {
        return Ok(RemoveUserOutcome::NotFound);
    };

    let has_records: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM box_payment WHERE user_id = ?1)
             OR EXISTS (SELECT 1 FROM box_withdrawal WHERE user_id = ?1)",
        params![user.id],
        |row| row.get(0),
    )?;
    if has_records {
        return Ok(RemoveUserOutcome::HasPaymentsOrWithdrawals);
    }

    let action = insert_box_admin_action_in_tx(
        tx,
        NewBoxAdminAction {
            action: BoxAdminActionKind::RemoveUser,
            user_pubkey: Some(&user.pubkey),
            user_alias: Some(&user.alias),
            payment_id: None,
            withdrawal_id: None,
            amount_msat: None,
            lnd_restarted: None,
            history_intact: None,
            note,
            admin_pubkey,
            admin_name,
            created_at: now_secs,
        },
    )?;

    let deleted = tx.execute("DELETE FROM box_user WHERE id = ?1", params![user.id])?;
    if deleted != 1 {
        return Err(StoreError::CorruptData(format!(
            "box_user {user_id} disappeared during removal"
        )));
    }

    Ok(RemoveUserOutcome::Removed {
        user: Box::new(user),
        action: Box::new(action),
    })
}

/// Credits a custodial payment in `review` inside an existing write transaction.
///
/// Re-checks that the payment is in `review`, no part is `pending`, and
/// `0 <= amount_msat <=` the sum of its `settled` HTLC parts. Inserts the `credit_payment`
/// action row first, then moves the payment `review -> credited`.
pub fn credit_payment_in_tx(
    tx: &Transaction<'_>,
    admin_pubkey: &str,
    admin_name: &str,
    payment_id: i64,
    amount_msat: i64,
    note: Option<&str>,
    now_secs: i64,
) -> Result<CreditPaymentOutcome, StoreError> {
    if amount_msat < 0 {
        return Err(StoreError::InvalidInput(
            "credit amount_msat must be non-negative",
        ));
    }

    let Some(payment) = get_payment(tx, payment_id)? else {
        return Ok(CreditPaymentOutcome::NotFound);
    };
    if payment.state != BoxPaymentState::Review {
        return Ok(CreditPaymentOutcome::NotInReview {
            state: payment.state,
        });
    }

    let has_pending: bool = tx
        .query_row(
            "SELECT 1 FROM box_payment_htlc
             WHERE payment_id = ?1 AND resolution = 'pending'
             LIMIT 1",
            params![payment_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if has_pending {
        return Ok(CreditPaymentOutcome::PendingPaymentParts);
    }

    let settled_msat = settled_payment_htlcs_sum_msat(tx, payment_id)?;
    if i128::from(amount_msat) > settled_msat {
        return Ok(CreditPaymentOutcome::AmountExceedsSettled {
            amount_msat,
            settled_msat,
        });
    }

    let action = insert_box_admin_action_in_tx(
        tx,
        NewBoxAdminAction {
            action: BoxAdminActionKind::CreditPayment,
            user_pubkey: None,
            user_alias: None,
            payment_id: Some(payment_id),
            withdrawal_id: None,
            amount_msat: Some(amount_msat),
            lnd_restarted: None,
            history_intact: None,
            note,
            admin_pubkey,
            admin_name,
            created_at: now_secs,
        },
    )?;

    let updated = tx.execute(
        "UPDATE box_payment
         SET state = 'credited', credited_msat = ?1, updated_at = ?2
         WHERE id = ?3 AND state = 'review'",
        params![amount_msat, now_secs, payment_id],
    )?;
    if updated != 1 {
        return Err(StoreError::CorruptData(format!(
            "box_payment {payment_id} was not updated from review to credited"
        )));
    }

    let updated_payment = get_payment(tx, payment_id)?.ok_or_else(|| {
        StoreError::CorruptData(format!(
            "box_payment {payment_id} disappeared after credit update"
        ))
    })?;
    let user = get_user_by_id(tx, updated_payment.user_id)?.ok_or_else(|| {
        StoreError::CorruptData(format!(
            "box_user {} missing for box_payment {payment_id}",
            updated_payment.user_id
        ))
    })?;
    let new_balance_msat = get_user_balance_msat(tx, user.id)?;

    Ok(CreditPaymentOutcome::Credited {
        payment: Box::new(updated_payment),
        action: Box::new(action),
        user_pubkey: user.pubkey,
        new_balance_msat,
    })
}

fn settled_payment_htlcs_sum_msat(conn: &Connection, payment_id: i64) -> Result<i128, StoreError> {
    let mut sum: i128 = 0;
    let mut stmt = conn.prepare(
        "SELECT amount_msat FROM box_payment_htlc
         WHERE payment_id = ?1 AND resolution = 'settled'",
    )?;
    let rows = stmt.query_map(params![payment_id], |row| row.get::<_, i64>(0))?;
    for row in rows {
        let amt = row?;
        if amt < 0 {
            return Err(StoreError::CorruptData(format!(
                "negative settled HTLC amount {amt} on box_payment {payment_id}"
            )));
        }
        sum += i128::from(amt);
    }
    Ok(sum)
}

/// Records an `unknown` withdrawal as `failed` (`failure = 'admin'`) inside an existing write
/// transaction.
///
/// Re-checks that the withdrawal is in `unknown` and that `expires_at + 600 <= now_secs`.
/// Inserts the `fail_withdrawal` action row (with both admin statements recorded as `1`)
/// first, then moves the withdrawal `unknown -> failed`.
pub fn fail_withdrawal_in_tx(
    tx: &Transaction<'_>,
    admin_pubkey: &str,
    admin_name: &str,
    withdrawal_id: i64,
    note: Option<&str>,
    now_secs: i64,
) -> Result<FailWithdrawalOutcome, StoreError> {
    let Some(withdrawal) = get_withdrawal(tx, withdrawal_id)? else {
        return Ok(FailWithdrawalOutcome::NotFound);
    };
    if withdrawal.state != BoxWithdrawalState::Unknown {
        return Ok(FailWithdrawalOutcome::NotUnknown {
            state: withdrawal.state,
        });
    }

    let eligible_at = withdrawal
        .expires_at
        .checked_add(ADMIN_FAIL_WITHDRAWAL_EXPIRY_GRACE_SECS)
        .ok_or(StoreError::Overflow("withdrawal fail eligible_at"))?;
    if now_secs < eligible_at {
        return Ok(FailWithdrawalOutcome::NotExpiredLongEnough { eligible_at });
    }

    let action = insert_box_admin_action_in_tx(
        tx,
        NewBoxAdminAction {
            action: BoxAdminActionKind::FailWithdrawal,
            user_pubkey: None,
            user_alias: None,
            payment_id: None,
            withdrawal_id: Some(withdrawal_id),
            amount_msat: None,
            lnd_restarted: Some(true),
            history_intact: Some(true),
            note,
            admin_pubkey,
            admin_name,
            created_at: now_secs,
        },
    )?;

    let updated = tx.execute(
        "UPDATE box_withdrawal
         SET state = 'failed', failure = 'admin', updated_at = ?1
         WHERE id = ?2 AND state = 'unknown'",
        params![now_secs, withdrawal_id],
    )?;
    if updated != 1 {
        return Err(StoreError::CorruptData(format!(
            "box_withdrawal {withdrawal_id} was not updated from unknown to failed"
        )));
    }

    let updated_withdrawal = get_withdrawal(tx, withdrawal_id)?.ok_or_else(|| {
        StoreError::CorruptData(format!(
            "box_withdrawal {withdrawal_id} disappeared after admin fail update"
        ))
    })?;
    let user = get_user_by_id(tx, updated_withdrawal.user_id)?.ok_or_else(|| {
        StoreError::CorruptData(format!(
            "box_user {} missing for box_withdrawal {withdrawal_id}",
            updated_withdrawal.user_id
        ))
    })?;
    let new_balance_msat = get_user_balance_msat(tx, user.id)?;

    Ok(FailWithdrawalOutcome::Failed {
        withdrawal: Box::new(updated_withdrawal),
        action: Box::new(action),
        user_pubkey: user.pubkey,
        new_balance_msat,
    })
}

/// Reads the database-sourced Lightning Box overview numbers.
pub fn get_box_overview(conn: &Connection) -> Result<BoxOverviewDb, StoreError> {
    let mut overview = BoxOverviewDb::default();

    let (users_total_raw, users_blocked_raw): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(blocked), 0) FROM box_user",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    overview.users_total = u64::try_from(users_total_raw).map_err(|_| {
        StoreError::CorruptData(format!("negative box_user count {users_total_raw}"))
    })?;
    overview.users_blocked = u64::try_from(users_blocked_raw).map_err(|_| {
        StoreError::CorruptData(format!(
            "negative blocked box_user count {users_blocked_raw}"
        ))
    })?;

    let total_credited = query_non_negative_sum(
        conn,
        "SELECT COALESCE(SUM(credited_msat), 0)
         FROM box_payment
         WHERE state = 'credited'",
        &[],
        "total credited payments",
    )?;
    let total_withdrawn = query_non_negative_sum(
        conn,
        "SELECT COALESCE(SUM(amount_msat), 0)
         FROM box_withdrawal
         WHERE state IN ('reserved', 'sent', 'unknown', 'paid')",
        &[],
        "total committed withdrawals",
    )?;
    overview.total_owed_msat =
        checked_net_non_negative(total_credited, total_withdrawn, "total owed balance")?;

    {
        let mut stmt = conn.prepare(
            "SELECT state, COUNT(*)
             FROM box_payment
             WHERE state IN ('unpaid', 'settled', 'review')
             GROUP BY state",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (state_str, count_raw) = row?;
            let count = u64::try_from(count_raw).map_err(|_| {
                StoreError::CorruptData(format!("negative box_payment count {count_raw}"))
            })?;
            match BoxPaymentState::parse(&state_str) {
                Some(BoxPaymentState::Unpaid) => overview.payments_unpaid = count,
                Some(BoxPaymentState::Settled) => overview.payments_settled = count,
                Some(BoxPaymentState::Review) => overview.payments_review = count,
                _ => {
                    return Err(StoreError::CorruptData(format!(
                        "unexpected box_payment.state {state_str:?} in overview query"
                    )));
                }
            }
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT state, COUNT(*)
             FROM box_withdrawal
             WHERE state IN ('reserved', 'sent', 'unknown')
             GROUP BY state",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (state_str, count_raw) = row?;
            let count = u64::try_from(count_raw).map_err(|_| {
                StoreError::CorruptData(format!("negative box_withdrawal count {count_raw}"))
            })?;
            match BoxWithdrawalState::parse(&state_str) {
                Some(BoxWithdrawalState::Reserved) => overview.withdrawals_reserved = count,
                Some(BoxWithdrawalState::Sent) => overview.withdrawals_sent = count,
                Some(BoxWithdrawalState::Unknown) => overview.withdrawals_unknown = count,
                _ => {
                    return Err(StoreError::CorruptData(format!(
                        "unexpected box_withdrawal.state {state_str:?} in overview query"
                    )));
                }
            }
        }
    }

    Ok(overview)
}

const USER_SELECT_COLUMNS: &str = "id, alias, pubkey, pay_id, blocked, created_at";

/// Lists Lightning Box users with each user's balance: newest first (`id DESC`) and paged by
/// `before_id`, or the one user with an exact public key, or the first `limit` users in
/// alphabetical order whose alias starts with a prefix (no further page).
pub fn list_users(
    conn: &Connection,
    filter: Option<BoxUserFilter<'_>>,
    before_id: Option<i64>,
    limit: usize,
) -> Result<BoxUsersPage, StoreError> {
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut raw_users = Vec::new();

    match (filter, before_id) {
        (None, None) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {USER_SELECT_COLUMNS} FROM box_user ORDER BY id DESC LIMIT ?1"
            ))?;
            for row in stmt.query_map(params![fetch_limit], decode_user_row)? {
                raw_users.push(row?);
            }
        }
        (None, Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {USER_SELECT_COLUMNS} FROM box_user WHERE id < ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            for row in stmt.query_map(params![cursor, fetch_limit], decode_user_row)? {
                raw_users.push(row?);
            }
        }
        (Some(BoxUserFilter::ExactPubkey(pk)), None) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {USER_SELECT_COLUMNS} FROM box_user WHERE pubkey = ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            for row in stmt.query_map(params![pk, fetch_limit], decode_user_row)? {
                raw_users.push(row?);
            }
        }
        (Some(BoxUserFilter::ExactPubkey(pk)), Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {USER_SELECT_COLUMNS} FROM box_user WHERE pubkey = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3"
            ))?;
            for row in stmt.query_map(params![pk, cursor, fetch_limit], decode_user_row)? {
                raw_users.push(row?);
            }
        }
        (Some(BoxUserFilter::AliasPrefix(prefix)), before) => {
            if prefix.is_empty()
                || prefix.len() > MAX_ALIAS_LEN
                || !prefix
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            {
                return Err(StoreError::InvalidInput("invalid alias prefix filter"));
            }
            if before.is_some() {
                return Err(StoreError::InvalidInput(
                    "an alias search has no further page",
                ));
            }
            // A range on the alias index, not LIKE: SQLite cannot use the index for LIKE
            // here and would read every user. An alias has only the characters 0-9 and a-z
            // (the table checks it), and '{' is the character after 'z', so the range holds
            // exactly the aliases that start with the prefix. At most `limit` rows are read.
            let row_limit = i64::try_from(limit).unwrap_or(i64::MAX);
            let mut stmt = conn.prepare(&format!(
                "SELECT {USER_SELECT_COLUMNS} FROM box_user
                 WHERE alias >= ?1 AND alias < ?1 || '{{'
                 ORDER BY alias LIMIT ?2"
            ))?;
            for row in stmt.query_map(params![prefix, row_limit], decode_user_row)? {
                raw_users.push(row?);
            }
        }
    }

    let next_before_id = if raw_users.len() > limit {
        raw_users.truncate(limit);
        raw_users.last().map(|u| u.id)
    } else {
        None
    };

    let mut users = Vec::with_capacity(raw_users.len());
    for user in raw_users {
        let balance_msat = get_user_balance_msat(conn, user.id)?;
        users.push(BoxUserWithBalance { user, balance_msat });
    }

    Ok(BoxUsersPage {
        users,
        next_before_id,
    })
}

const PAYMENT_SELECT_COLUMNS: &str = "id, user_id, payment_hash, amount_msat, comment, state,
    payment_request, lnd_add_index, expires_at, credited_msat, created_at, updated_at";

/// Lists custodial payments newest first (`id DESC`), optionally filtered by `state` and/or
/// `user_id`, paged by `before_id`. Loads HTLC parts for every `settled` or `review` row.
pub fn list_payments(
    conn: &Connection,
    state: Option<BoxPaymentState>,
    user_id: Option<i64>,
    before_id: Option<i64>,
    limit: usize,
) -> Result<BoxPaymentsPage, StoreError> {
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut raw_payments = Vec::new();

    match (state, user_id, before_id) {
        (None, None, None) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PAYMENT_SELECT_COLUMNS} FROM box_payment ORDER BY id DESC LIMIT ?1"
            ))?;
            for row in stmt.query_map(params![fetch_limit], |r| Ok(decode_payment_row(r)))? {
                raw_payments.push(row??);
            }
        }
        (None, None, Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PAYMENT_SELECT_COLUMNS} FROM box_payment WHERE id < ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            for row in
                stmt.query_map(params![cursor, fetch_limit], |r| Ok(decode_payment_row(r)))?
            {
                raw_payments.push(row??);
            }
        }
        (Some(st), None, None) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PAYMENT_SELECT_COLUMNS} FROM box_payment WHERE state = ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            for row in stmt.query_map(params![st.as_str(), fetch_limit], |r| {
                Ok(decode_payment_row(r))
            })? {
                raw_payments.push(row??);
            }
        }
        (Some(st), None, Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PAYMENT_SELECT_COLUMNS} FROM box_payment WHERE state = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3"
            ))?;
            for row in stmt.query_map(params![st.as_str(), cursor, fetch_limit], |r| {
                Ok(decode_payment_row(r))
            })? {
                raw_payments.push(row??);
            }
        }
        (None, Some(uid), None) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PAYMENT_SELECT_COLUMNS} FROM box_payment WHERE user_id = ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            for row in stmt.query_map(params![uid, fetch_limit], |r| Ok(decode_payment_row(r)))? {
                raw_payments.push(row??);
            }
        }
        (None, Some(uid), Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PAYMENT_SELECT_COLUMNS} FROM box_payment WHERE user_id = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3"
            ))?;
            for row in stmt.query_map(params![uid, cursor, fetch_limit], |r| {
                Ok(decode_payment_row(r))
            })? {
                raw_payments.push(row??);
            }
        }
        (Some(st), Some(uid), None) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PAYMENT_SELECT_COLUMNS} FROM box_payment WHERE user_id = ?1 AND state = ?2 ORDER BY id DESC LIMIT ?3"
            ))?;
            for row in stmt.query_map(params![uid, st.as_str(), fetch_limit], |r| {
                Ok(decode_payment_row(r))
            })? {
                raw_payments.push(row??);
            }
        }
        (Some(st), Some(uid), Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PAYMENT_SELECT_COLUMNS} FROM box_payment WHERE user_id = ?1 AND state = ?2 AND id < ?3 ORDER BY id DESC LIMIT ?4"
            ))?;
            for row in stmt.query_map(params![uid, st.as_str(), cursor, fetch_limit], |r| {
                Ok(decode_payment_row(r))
            })? {
                raw_payments.push(row??);
            }
        }
    }

    let next_before_id = if raw_payments.len() > limit {
        raw_payments.truncate(limit);
        raw_payments.last().map(|p| p.id)
    } else {
        None
    };

    let mut payments = Vec::with_capacity(raw_payments.len());
    for payment in raw_payments {
        let parts = if matches!(
            payment.state,
            BoxPaymentState::Settled | BoxPaymentState::Review
        ) {
            Some(list_payment_htlcs(conn, payment.id)?)
        } else {
            None
        };
        payments.push(BoxPaymentWithParts { payment, parts });
    }

    Ok(BoxPaymentsPage {
        payments,
        next_before_id,
    })
}

/// Lists custodial withdrawals newest first (`id DESC`), optionally filtered by `state` and/or
/// `user_id`, paged by `before_id`.
pub fn list_withdrawals(
    conn: &Connection,
    state: Option<BoxWithdrawalState>,
    user_id: Option<i64>,
    before_id: Option<i64>,
    limit: usize,
) -> Result<BoxWithdrawalsPage, StoreError> {
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut withdrawals = Vec::new();

    match (state, user_id, before_id) {
        (None, None, None) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {WITHDRAWAL_SELECT_COLUMNS} FROM box_withdrawal ORDER BY id DESC LIMIT ?1"
            ))?;
            for row in stmt.query_map(params![fetch_limit], |r| Ok(decode_withdrawal_row(r)))? {
                withdrawals.push(row??);
            }
        }
        (None, None, Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {WITHDRAWAL_SELECT_COLUMNS} FROM box_withdrawal WHERE id < ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            for row in stmt.query_map(params![cursor, fetch_limit], |r| {
                Ok(decode_withdrawal_row(r))
            })? {
                withdrawals.push(row??);
            }
        }
        (Some(st), None, None) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {WITHDRAWAL_SELECT_COLUMNS} FROM box_withdrawal WHERE state = ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            for row in stmt.query_map(params![st.as_str(), fetch_limit], |r| {
                Ok(decode_withdrawal_row(r))
            })? {
                withdrawals.push(row??);
            }
        }
        (Some(st), None, Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {WITHDRAWAL_SELECT_COLUMNS} FROM box_withdrawal WHERE state = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3"
            ))?;
            for row in stmt.query_map(params![st.as_str(), cursor, fetch_limit], |r| {
                Ok(decode_withdrawal_row(r))
            })? {
                withdrawals.push(row??);
            }
        }
        (None, Some(uid), None) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {WITHDRAWAL_SELECT_COLUMNS} FROM box_withdrawal WHERE user_id = ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            for row in
                stmt.query_map(params![uid, fetch_limit], |r| Ok(decode_withdrawal_row(r)))?
            {
                withdrawals.push(row??);
            }
        }
        (None, Some(uid), Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {WITHDRAWAL_SELECT_COLUMNS} FROM box_withdrawal WHERE user_id = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3"
            ))?;
            for row in stmt.query_map(params![uid, cursor, fetch_limit], |r| {
                Ok(decode_withdrawal_row(r))
            })? {
                withdrawals.push(row??);
            }
        }
        (Some(st), Some(uid), None) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {WITHDRAWAL_SELECT_COLUMNS} FROM box_withdrawal WHERE user_id = ?1 AND state = ?2 ORDER BY id DESC LIMIT ?3"
            ))?;
            for row in stmt.query_map(params![uid, st.as_str(), fetch_limit], |r| {
                Ok(decode_withdrawal_row(r))
            })? {
                withdrawals.push(row??);
            }
        }
        (Some(st), Some(uid), Some(cursor)) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {WITHDRAWAL_SELECT_COLUMNS} FROM box_withdrawal WHERE user_id = ?1 AND state = ?2 AND id < ?3 ORDER BY id DESC LIMIT ?4"
            ))?;
            for row in stmt.query_map(params![uid, st.as_str(), cursor, fetch_limit], |r| {
                Ok(decode_withdrawal_row(r))
            })? {
                withdrawals.push(row??);
            }
        }
    }

    let next_before_id = if withdrawals.len() > limit {
        withdrawals.truncate(limit);
        withdrawals.last().map(|w| w.id)
    } else {
        None
    };

    Ok(BoxWithdrawalsPage {
        withdrawals,
        next_before_id,
    })
}

/// Loads one user with their balance, up to `max_payments` newest payments (with parts for
/// `settled` and `review`), and up to `max_withdrawals` newest withdrawals.
pub fn get_user_detail(
    conn: &Connection,
    user_id: i64,
    max_payments: usize,
    max_withdrawals: usize,
) -> Result<Option<BoxUserDetail>, StoreError> {
    let Some(user) = get_user_by_id(conn, user_id)? else {
        return Ok(None);
    };
    let balance_msat = get_user_balance_msat(conn, user.id)?;
    let payments_page = list_payments(conn, None, Some(user.id), None, max_payments)?;
    let withdrawals_page = list_withdrawals(conn, None, Some(user.id), None, max_withdrawals)?;

    Ok(Some(BoxUserDetail {
        user,
        balance_msat,
        payments: payments_page.payments,
        payments_truncated: payments_page.next_before_id.is_some(),
        withdrawals: withdrawals_page.withdrawals,
        withdrawals_truncated: withdrawals_page.next_before_id.is_some(),
    }))
}

const BOX_ADMIN_ACTION_SELECT_COLUMNS: &str = "id, action, user_pubkey, user_alias, payment_id,
    withdrawal_id, amount_msat, lnd_restarted, history_intact, note,
    admin_pubkey, admin_name, created_at";

/// Lists recorded Lightning Box admin actions newest first (`id DESC`), paged by `before_id`.
pub fn list_box_admin_actions(
    conn: &Connection,
    before_id: Option<i64>,
    limit: usize,
) -> Result<BoxAdminActionsPage, StoreError> {
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut actions = Vec::new();

    match before_id {
        None => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {BOX_ADMIN_ACTION_SELECT_COLUMNS}
                 FROM box_admin_action
                 ORDER BY id DESC
                 LIMIT ?1"
            ))?;
            for row in
                stmt.query_map(params![fetch_limit], |r| Ok(decode_box_admin_action_row(r)))?
            {
                actions.push(row??);
            }
        }
        Some(cursor) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {BOX_ADMIN_ACTION_SELECT_COLUMNS}
                 FROM box_admin_action
                 WHERE id < ?1
                 ORDER BY id DESC
                 LIMIT ?2"
            ))?;
            for row in stmt.query_map(params![cursor, fetch_limit], |r| {
                Ok(decode_box_admin_action_row(r))
            })? {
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

    Ok(BoxAdminActionsPage {
        actions,
        next_before_id,
    })
}

/// Computes per-UTC-day Lightning Box statistics over the last `days` UTC days ending with
/// the UTC day of `now_secs`, oldest first, with zeros on quiet days:
/// - users registered (`box_user.created_at`);
/// - custodial payments credited (`box_payment.updated_at`, count and `credited_msat`);
/// - withdrawals paid (`box_withdrawal.updated_at`, count and `amount_msat`).
pub fn get_box_daily_stats(
    conn: &Connection,
    days: u32,
    now_secs: i64,
) -> Result<BoxDailyStats, StoreError> {
    if !(1..=90).contains(&days) {
        return Err(StoreError::InvalidInput(
            "daily stats days must be between 1 and 90",
        ));
    }

    let today_day = now_secs.div_euclid(BOX_SECS_PER_DAY);
    let start_day = today_day - i64::from(days - 1);
    let window_start = start_day.saturating_mul(BOX_SECS_PER_DAY);
    let window_end = (today_day + 1).saturating_mul(BOX_SECS_PER_DAY);

    let mut daily: Vec<BoxDailyStatsDay> = (0..i64::from(days))
        .map(|offset| BoxDailyStatsDay {
            day_start_unix: (start_day + offset).saturating_mul(BOX_SECS_PER_DAY),
            users_registered: 0,
            payments_credited: BoxDailyPaymentsStats::default(),
            withdrawals_paid: BoxDailyWithdrawalsStats::default(),
        })
        .collect();

    let daily_len = daily.len();
    let day_index = |day_offset: i64| -> Result<usize, StoreError> {
        usize::try_from(day_offset)
            .ok()
            .filter(|&i| i < daily_len)
            .ok_or_else(|| {
                StoreError::CorruptData(format!(
                    "box daily stats day_offset out of range: {day_offset}"
                ))
            })
    };

    {
        let mut stmt = conn.prepare(
            "SELECT (created_at - ?1) / 86400 AS day_offset, COUNT(*)
             FROM box_user
             WHERE created_at >= ?1 AND created_at < ?2
             GROUP BY day_offset",
        )?;
        let rows = stmt.query_map(params![window_start, window_end], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (day_offset, count_raw) = row?;
            let idx = day_index(day_offset)?;
            daily[idx].users_registered = u64::try_from(count_raw).map_err(|_| {
                StoreError::CorruptData(format!("negative daily users count {count_raw}"))
            })?;
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT (updated_at - ?1) / 86400 AS day_offset, COUNT(*), COALESCE(SUM(credited_msat), 0)
             FROM box_payment
             WHERE state = 'credited' AND updated_at >= ?1 AND updated_at < ?2
             GROUP BY day_offset",
        )?;
        let rows = stmt.query_map(params![window_start, window_end], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (day_offset, count_raw, sum_msat) = row?;
            let idx = day_index(day_offset)?;
            let count = u64::try_from(count_raw).map_err(|_| {
                StoreError::CorruptData(format!("negative daily credited count {count_raw}"))
            })?;
            if sum_msat < 0 {
                return Err(StoreError::CorruptData(format!(
                    "negative daily credited_msat {sum_msat}"
                )));
            }
            daily[idx].payments_credited = BoxDailyPaymentsStats {
                count,
                credited_msat: sum_msat,
            };
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT (updated_at - ?1) / 86400 AS day_offset, COUNT(*), COALESCE(SUM(amount_msat), 0)
             FROM box_withdrawal
             WHERE state = 'paid' AND updated_at >= ?1 AND updated_at < ?2
             GROUP BY day_offset",
        )?;
        let rows = stmt.query_map(params![window_start, window_end], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (day_offset, count_raw, sum_msat) = row?;
            let idx = day_index(day_offset)?;
            let count = u64::try_from(count_raw).map_err(|_| {
                StoreError::CorruptData(format!(
                    "negative daily paid withdrawals count {count_raw}"
                ))
            })?;
            if sum_msat < 0 {
                return Err(StoreError::CorruptData(format!(
                    "negative daily paid amount_msat {sum_msat}"
                )));
            }
            daily[idx].withdrawals_paid = BoxDailyWithdrawalsStats {
                count,
                amount_msat: sum_msat,
            };
        }
    }

    Ok(BoxDailyStats {
        days,
        generated_at: now_secs,
        daily,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SCHEMA_SQL;

    fn open_test_db() -> Connection {
        let conn = match Connection::open_in_memory() {
            Ok(conn) => conn,
            Err(err) => panic!("open in-memory db: {err}"),
        };
        if let Err(err) = conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA recursive_triggers = ON;",
        ) {
            panic!("enable pragmas: {err}");
        }
        if let Err(err) = conn.execute_batch(SCHEMA_SQL) {
            panic!("apply schema: {err}");
        }
        conn
    }

    fn pubkey(prefix: &str, fill: char) -> String {
        format!("{prefix}{}", fill.to_string().repeat(64))
    }

    fn pay_id(fill: char) -> String {
        fill.to_string().repeat(32)
    }

    #[test]
    fn insert_outcomes_and_immutability_triggers() {
        let mut conn = open_test_db();
        assert_eq!(is_paused(&conn), Ok(false));

        let pk_alice = pubkey("02", 'a');
        let pk_bob = pubkey("03", 'b');
        let pk_carol = pubkey("02", 'c');
        let pid_alice = pay_id('a');
        let pid_bob = pay_id('b');
        let pid_carol = pay_id('c');
        let alice = match Alias::parse("alice") {
            Ok(a) => a,
            Err(err) => panic!("parse alice: {err}"),
        };
        let alice2 = match Alias::parse("alice2") {
            Ok(a) => a,
            Err(err) => panic!("parse alice2: {err}"),
        };
        let bob = match Alias::parse("bob1") {
            Ok(a) => a,
            Err(err) => panic!("parse bob1: {err}"),
        };

        // First registration inserts and can be looked up by pubkey, alias, and pay_id.
        let inserted = match insert_user(&mut conn, &alice, &pk_alice, &pid_alice, 1_700_000_000) {
            Ok(InsertUserOutcome::Inserted(user)) => user,
            other => panic!("expected Inserted, got {other:?}"),
        };
        assert_eq!(inserted.alias, "alice");
        assert_eq!(inserted.pubkey, pk_alice);
        assert_eq!(inserted.pay_id, pid_alice);
        assert!(!inserted.blocked);
        assert_eq!(inserted.created_at, 1_700_000_000);
        assert_eq!(
            get_user_by_pubkey(&conn, &pk_alice),
            Ok(Some(inserted.clone()))
        );
        assert_eq!(get_user_by_alias(&conn, &alice), Ok(Some(inserted.clone())));
        assert_eq!(
            get_user_by_pay_id(&conn, &pid_alice),
            Ok(Some(inserted.clone()))
        );

        // Second alias for the same public key -> AlreadyRegistered with the original user.
        assert_eq!(
            insert_user(&mut conn, &alice2, &pk_alice, &pid_bob, 1_700_000_010),
            Ok(InsertUserOutcome::AlreadyRegistered(inserted.clone()))
        );
        assert_eq!(get_user_by_alias(&conn, &alice2), Ok(None));

        // Same alias for another public key -> AliasTaken.
        assert_eq!(
            insert_user(&mut conn, &alice, &pk_bob, &pid_bob, 1_700_000_020),
            Ok(InsertUserOutcome::AliasTaken)
        );
        assert_eq!(get_user_by_pubkey(&conn, &pk_bob), Ok(None));

        // Colliding pay_id for a fresh alias and pubkey -> reported as an error, not retried.
        assert!(insert_user(&mut conn, &bob, &pk_bob, &pid_alice, 1_700_000_030).is_err());
        assert_eq!(get_user_by_pubkey(&conn, &pk_bob), Ok(None));

        // Database refuses changing alias, pubkey, pay_id, id (including via rowid), or created_at.
        assert!(
            conn.execute(
                "UPDATE box_user SET alias = 'renamed' WHERE id = ?1",
                params![inserted.id]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_user SET pubkey = ?1 WHERE id = ?2",
                params![pk_bob, inserted.id]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_user SET pay_id = ?1 WHERE id = ?2",
                params![pid_bob, inserted.id]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_user SET rowid = 999 WHERE id = ?1",
                params![inserted.id]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_user SET created_at = 0 WHERE id = ?1",
                params![inserted.id]
            )
            .is_err()
        );

        // Updating `blocked` is allowed; deleting `box_setting` is refused.
        assert!(
            conn.execute(
                "UPDATE box_user SET blocked = 1 WHERE id = ?1",
                params![inserted.id],
            )
            .is_ok()
        );
        assert!(matches!(
            get_user_by_pubkey(&conn, &pk_alice),
            Ok(Some(user)) if user.blocked
        ));
        assert!(conn.execute("DELETE FROM box_setting", []).is_err());

        // A valid alias, public key, or pay_id followed by a NUL character and more text is
        // refused: SQLite's length() and GLOB stop at the NUL.
        assert!(
            conn.execute(
                "INSERT INTO box_user (alias, pubkey, pay_id, created_at) VALUES (?1, ?2, ?3, 0)",
                params!["carol\0<x>", pk_carol, pid_carol]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO box_user (alias, pubkey, pay_id, created_at) VALUES ('carol', ?1, ?2, 0)",
                params![format!("{pk_carol}\0<x>"), pid_carol]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO box_user (alias, pubkey, pay_id, created_at) VALUES ('carol', ?1, ?2, 0)",
                params![pk_carol, format!("{pid_carol}\0<x>")]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO box_user (alias, pubkey, pay_id, created_at) VALUES ('carol', ?1, ?2, 0)",
                params![pk_carol, pid_carol.to_ascii_uppercase()]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO box_user (alias, pubkey, pay_id, created_at) VALUES ('carol', ?1, ?2, 0)",
                params![pk_carol, pid_carol]
            )
            .is_ok()
        );
    }

    fn payment_hash(byte: u8) -> String {
        format!("{byte:02x}").repeat(32)
    }

    fn create_user(conn: &mut Connection, alias_str: &str, fill: char) -> BoxUser {
        let alias = match Alias::parse(alias_str) {
            Ok(a) => a,
            Err(err) => panic!("parse alias {alias_str}: {err}"),
        };
        let pk = pubkey("02", fill);
        let pid = pay_id(fill);
        match insert_user(conn, &alias, &pk, &pid, 1_700_000_000) {
            Ok(InsertUserOutcome::Inserted(u)) => u,
            other => panic!("expected Inserted for {alias_str}, got {other:?}"),
        }
    }

    fn wide_limits() -> CustodialLimits {
        CustodialLimits {
            max_unpaid_invoices_per_user: 100,
            max_balance_msat: 1_000_000_000,
            max_total_balance_msat: 10_000_000_000,
        }
    }

    fn insert_unpaid(
        conn: &mut Connection,
        user_id: i64,
        hash_byte: u8,
        amount_msat: i64,
        created_at: i64,
    ) -> BoxPayment {
        let new = NewBoxPayment {
            user_id,
            payment_hash: payment_hash(hash_byte),
            amount_msat,
            comment: None,
            expires_at: created_at + 600,
            created_at,
        };
        match insert_payment(conn, &new, wide_limits()) {
            Ok(InsertPaymentOutcome::Inserted(p)) => p,
            other => panic!("expected Inserted payment, got {other:?}"),
        }
    }

    fn seed_payment_in_state(
        conn: &mut Connection,
        user_id: i64,
        hash_byte: u8,
        state: BoxPaymentState,
        htlc_base: u64,
    ) -> BoxPayment {
        match state {
            BoxPaymentState::Unpaid => {
                insert_unpaid(conn, user_id, hash_byte, 10_000, 1_700_000_000)
            }
            BoxPaymentState::Expired => {
                let p = insert_unpaid(conn, user_id, hash_byte, 10_000, 1_700_000_000);
                assert!(matches!(
                    expire_payment(conn, p.id, false, 1_700_000_100),
                    Ok(true)
                ));
                match get_payment(conn, p.id) {
                    Ok(Some(row)) => row,
                    other => panic!("load expired payment: {other:?}"),
                }
            }
            BoxPaymentState::Settled => {
                let p = insert_unpaid(conn, user_id, hash_byte, 10_000, 1_700_000_000);
                let htlcs = [NewBoxPaymentHtlc {
                    chan_id: 1_000 + htlc_base,
                    htlc_index: 1,
                    amount_msat: 10_000,
                }];
                assert!(matches!(
                    settle_payment_with_htlcs(conn, p.id, &htlcs, 1_700_000_100),
                    Ok(true)
                ));
                match get_payment(conn, p.id) {
                    Ok(Some(row)) => row,
                    other => panic!("load settled payment: {other:?}"),
                }
            }
            BoxPaymentState::Credited => {
                let settled = seed_payment_in_state(
                    conn,
                    user_id,
                    hash_byte,
                    BoxPaymentState::Settled,
                    htlc_base,
                );
                let res = apply_payment_htlc_resolutions(
                    conn,
                    settled.id,
                    &[BoxHtlcResolutionUpdate {
                        chan_id: 1_000 + htlc_base,
                        htlc_index: 1,
                        resolution: BoxHtlcResolution::Settled,
                        offchain: true,
                    }],
                    1_700_000_200,
                );
                assert!(matches!(
                    res,
                    Ok(ApplyBoxResolutionsOutcome {
                        moved_to_credited: Some(10_000),
                        ..
                    })
                ));
                match get_payment(conn, settled.id) {
                    Ok(Some(row)) => row,
                    other => panic!("load credited payment: {other:?}"),
                }
            }
            BoxPaymentState::Review => {
                let settled = seed_payment_in_state(
                    conn,
                    user_id,
                    hash_byte,
                    BoxPaymentState::Settled,
                    htlc_base,
                );
                let res = apply_payment_htlc_resolutions(
                    conn,
                    settled.id,
                    &[BoxHtlcResolutionUpdate {
                        chan_id: 1_000 + htlc_base,
                        htlc_index: 1,
                        resolution: BoxHtlcResolution::Settled,
                        offchain: false,
                    }],
                    1_700_000_200,
                );
                assert!(matches!(
                    res,
                    Ok(ApplyBoxResolutionsOutcome {
                        moved_to_review: true,
                        ..
                    })
                ));
                match get_payment(conn, settled.id) {
                    Ok(Some(row)) => row,
                    other => panic!("load review payment: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn payment_and_htlc_state_transition_matrix() {
        let mut conn = open_test_db();
        let alice = create_user(&mut conn, "alice", 'a');
        let admin_pk = pubkey("03", 'f');

        // Exhaustive 5x5 matrix of box_payment state transitions.
        let mut next_hash: u8 = 1;
        let mut next_htlc: u64 = 1;
        for from in BoxPaymentState::ALL {
            for to in BoxPaymentState::ALL {
                let row = seed_payment_in_state(&mut conn, alice.id, next_hash, from, next_htlc);
                next_hash += 1;
                next_htlc += 1;

                // Satisfy prerequisites for the two valid moves into `credited` so the matrix
                // tests the transition table itself (guard tests are in their own test below).
                if from == BoxPaymentState::Settled && to == BoxPaymentState::Credited {
                    assert!(
                        conn.execute(
                            "UPDATE box_payment_htlc SET resolution = 'settled', offchain = 1 WHERE payment_id = ?1",
                            params![row.id],
                        )
                        .is_ok()
                    );
                }
                if from == BoxPaymentState::Review && to == BoxPaymentState::Credited {
                    assert!(
                        conn.execute(
                            "INSERT INTO box_admin_action (action, payment_id, amount_msat, admin_pubkey, admin_name, created_at)
                             VALUES ('credit_payment', ?1, 10000, ?2, 'ops', 1700000300)",
                            params![row.id, admin_pk],
                        )
                        .is_ok()
                    );
                }

                let credited: Option<i64> = (to == BoxPaymentState::Credited).then_some(10_000);
                let result = conn.execute(
                    "UPDATE box_payment SET state = ?1, credited_msat = ?2, updated_at = 1700000400 WHERE id = ?3",
                    params![to.as_str(), credited, row.id],
                );
                assert_eq!(
                    result.is_ok(),
                    from.can_transition_to(to),
                    "transition {from} -> {to} mismatch: {result:?}"
                );
            }
        }

        // Exhaustive 3x3 matrix of box_payment_htlc resolution transitions.
        for from in BoxHtlcResolution::ALL {
            for to in BoxHtlcResolution::ALL {
                let p = seed_payment_in_state(
                    &mut conn,
                    alice.id,
                    next_hash,
                    BoxPaymentState::Settled,
                    next_htlc,
                );
                let chan_id = (1_000 + next_htlc).to_string();
                next_hash += 1;
                next_htlc += 1;

                if from != BoxHtlcResolution::Pending {
                    assert!(
                        conn.execute(
                            "UPDATE box_payment_htlc SET resolution = ?1, offchain = 1
                             WHERE payment_id = ?2 AND chan_id = ?3 AND htlc_index = '1'",
                            params![from.as_str(), p.id, chan_id],
                        )
                        .is_ok()
                    );
                }

                let offchain: Option<i64> = (to != BoxHtlcResolution::Pending).then_some(1);
                let result = conn.execute(
                    "UPDATE box_payment_htlc SET resolution = ?1, offchain = ?2
                     WHERE payment_id = ?3 AND chan_id = ?4 AND htlc_index = '1'",
                    params![to.as_str(), offchain, p.id, chan_id],
                );
                assert_eq!(
                    result.is_ok(),
                    from.can_transition_to(to),
                    "htlc transition {from} -> {to} mismatch: {result:?}"
                );
            }
        }

        // Only `expired` rows may be deleted; user with a payment cannot be deleted; HTLCs cannot be deleted.
        let p_unpaid = insert_unpaid(&mut conn, alice.id, 200, 5_000, 1_700_000_000);
        assert!(
            conn.execute(
                "DELETE FROM box_payment WHERE id = ?1",
                params![p_unpaid.id]
            )
            .is_err()
        );
        assert!(
            conn.execute("DELETE FROM box_user WHERE id = ?1", params![alice.id])
                .is_err()
        );
        // Nor replaced by another user under the same id, who would then own the payments.
        // The foreign key alone allows this: it only looks at the end of the statement.
        assert!(
            conn.execute(
                "INSERT OR REPLACE INTO box_user (id, alias, pubkey, pay_id, created_at)
                 VALUES (?1, 'mallory', ?2, ?3, 1700000000)",
                params![alice.id, pubkey("03", 'f'), "f".repeat(32)]
            )
            .is_err()
        );
        assert!(
            matches!(get_user_by_id(&conn, alice.id), Ok(Some(ref u)) if u.alias == alice.alias)
        );
        assert!(conn.execute("DELETE FROM box_payment_htlc", []).is_err());

        // payment_request / lnd_add_index can be set once while unpaid and never changed.
        assert!(matches!(
            set_payment_invoice(&mut conn, p_unpaid.id, "lnbc50n1first", 99, 1_700_000_010),
            Ok(true)
        ));
        assert!(
            conn.execute(
                "UPDATE box_payment SET payment_request = 'lnbc50n1second' WHERE id = ?1",
                params![p_unpaid.id]
            )
            .is_err()
        );
        // Terms cannot change (including id via rowid).
        assert!(
            conn.execute(
                "UPDATE box_payment SET amount_msat = 99999 WHERE id = ?1",
                params![p_unpaid.id]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_payment SET rowid = 999999 WHERE id = ?1",
                params![p_unpaid.id]
            )
            .is_err()
        );

        // Expire and delete older-than-cutoff works: older expired rows from the matrix
        // above (updated_at <= 1_700_000_400) are removed at cutoff 1_700_000_499 while
        // p_unpaid (expired at 1_700_000_500) survives until cutoff 1_700_000_500.
        // A decision to expire that was made before the invoice was stored writes nothing:
        // the payer may hold that invoice by now.
        assert!(matches!(
            expire_payment(&conn, p_unpaid.id, false, 1_700_000_500),
            Ok(false)
        ));
        assert!(matches!(
            get_payment(&conn, p_unpaid.id),
            Ok(Some(ref p)) if p.state == BoxPaymentState::Unpaid
        ));
        assert!(matches!(
            expire_payment(&conn, p_unpaid.id, true, 1_700_000_500),
            Ok(true)
        ));
        let due_early = match list_expired_payments_before(&conn, 1_700_000_499, None, 100) {
            Ok(rows) => rows,
            Err(err) => panic!("list expired: {err}"),
        };
        assert!(!due_early.is_empty());
        assert!(due_early.iter().all(|row| row.id != p_unpaid.id));
        let due = match list_expired_payments_before(&conn, 1_700_000_500, None, 100) {
            Ok(rows) => rows,
            Err(err) => panic!("list expired: {err}"),
        };
        assert!(due.len() >= 2 && due.iter().any(|row| row.id == p_unpaid.id));
        // Going on behind each row in turn visits every row once, in the same order.
        let mut paged = Vec::new();
        let mut after = None;
        loop {
            match list_expired_payments_before(&conn, 1_700_000_500, after, 1) {
                Ok(page) if page.is_empty() => break,
                Ok(page) => {
                    after = page.last().map(|row| (row.updated_at, row.id));
                    paged.extend(page);
                }
                Err(err) => panic!("list expired page: {err}"),
            }
        }
        assert_eq!(paged, due);
        assert!(matches!(
            delete_expired_payment(&conn, p_unpaid.id),
            Ok(true)
        ));
        assert!(matches!(get_payment(&conn, p_unpaid.id), Ok(None)));
    }

    #[test]
    fn crediting_and_review_database_guards() {
        let mut conn = open_test_db();
        let alice = create_user(&mut conn, "alice", 'a');
        let admin_pk = pubkey("03", 'e');

        // 1. `settled -> credited` refused with zero parts.
        let p_no_parts = insert_unpaid(&mut conn, alice.id, 1, 10_000, 1_700_000_000);
        assert!(
            conn.execute(
                "UPDATE box_payment SET state = 'settled', updated_at = 1700000010 WHERE id = ?1",
                params![p_no_parts.id]
            )
            .is_ok()
        );
        assert!(
            conn.execute(
                "UPDATE box_payment SET state = 'credited', credited_msat = 10000, updated_at = 1700000020 WHERE id = ?1",
                params![p_no_parts.id]
            )
            .is_err()
        );

        // 2. `settled -> credited` refused with pending, failed, or on-chain part, and wrong sum.
        let p_guards = insert_unpaid(&mut conn, alice.id, 2, 10_000, 1_700_000_000);
        assert!(matches!(
            settle_payment_with_htlcs(
                &mut conn,
                p_guards.id,
                &[
                    NewBoxPaymentHtlc {
                        chan_id: 500,
                        htlc_index: 1,
                        amount_msat: 6_000,
                    },
                    NewBoxPaymentHtlc {
                        chan_id: 500,
                        htlc_index: 2,
                        amount_msat: 5_000,
                    },
                ],
                1_700_000_010,
            ),
            Ok(true)
        ));
        // An HTLC has one spelling. With a leading zero it would be a second row for the
        // same HTLC, and its amount would be credited twice.
        for (chan_id, htlc_index) in [("0500", "1"), ("500", "01"), ("00", "7")] {
            assert!(
                conn.execute(
                    "INSERT INTO box_payment_htlc (payment_id, chan_id, htlc_index, amount_msat, resolution)
                     VALUES (?1, ?2, ?3, 6000, 'pending')",
                    params![p_guards.id, chan_id, htlc_index]
                )
                .is_err(),
                "chan_id={chan_id} htlc_index={htlc_index} must be refused"
            );
        }
        // Both pending -> refused.
        assert!(
            conn.execute(
                "UPDATE box_payment SET state = 'credited', credited_msat = 11000, updated_at = 1700000020 WHERE id = ?1",
                params![p_guards.id]
            )
            .is_err()
        );
        // Resolve part 1 settled off-chain, part 2 still pending -> refused.
        assert!(matches!(
            apply_payment_htlc_resolutions(
                &mut conn,
                p_guards.id,
                &[BoxHtlcResolutionUpdate {
                    chan_id: 500,
                    htlc_index: 1,
                    resolution: BoxHtlcResolution::Settled,
                    offchain: true,
                }],
                1_700_000_020,
            ),
            Ok(ApplyBoxResolutionsOutcome {
                updated_parts: 1,
                moved_to_credited: None,
                moved_to_review: false,
                no_part_pending: false,
            })
        ));
        assert!(
            conn.execute(
                "UPDATE box_payment SET state = 'credited', credited_msat = 11000, updated_at = 1700000030 WHERE id = ?1",
                params![p_guards.id]
            )
            .is_err()
        );
        // Resolve part 2 off-chain manually, then try wrong credited_msat (10000 or 11001) -> refused;
        // exact sum (11000, including overpayment) -> succeeds.
        assert!(
            conn.execute(
                "UPDATE box_payment_htlc SET resolution = 'settled', offchain = 1
                 WHERE payment_id = ?1 AND htlc_index = '2'",
                params![p_guards.id]
            )
            .is_ok()
        );
        for wrong in [10_000i64, 11_001, 0] {
            assert!(
                conn.execute(
                    "UPDATE box_payment SET state = 'credited', credited_msat = ?1, updated_at = 1700000040 WHERE id = ?2",
                    params![wrong, p_guards.id]
                )
                .is_err(),
                "expected wrong credited_msat={wrong} to fail"
            );
        }
        assert!(
            conn.execute(
                "UPDATE box_payment SET state = 'credited', credited_msat = 11000, updated_at = 1700000040 WHERE id = ?1",
                params![p_guards.id]
            )
            .is_ok()
        );
        // Final credited row cannot have credited_msat changed.
        assert!(
            conn.execute(
                "UPDATE box_payment SET credited_msat = 12000 WHERE id = ?1",
                params![p_guards.id]
            )
            .is_err()
        );

        // 3. `settled -> credited` refused directly when a part is on-chain or failed.
        let p_onchain = insert_unpaid(&mut conn, alice.id, 3, 10_000, 1_700_000_000);
        assert!(matches!(
            settle_payment_with_htlcs(
                &mut conn,
                p_onchain.id,
                &[NewBoxPaymentHtlc {
                    chan_id: 600,
                    htlc_index: 1,
                    amount_msat: 10_000,
                }],
                1_700_000_010,
            ),
            Ok(true)
        ));
        assert!(
            conn.execute(
                "UPDATE box_payment_htlc SET resolution = 'settled', offchain = 0 WHERE payment_id = ?1",
                params![p_onchain.id]
            )
            .is_ok()
        );
        assert!(
            conn.execute(
                "UPDATE box_payment SET state = 'credited', credited_msat = 10000, updated_at = 1700000020 WHERE id = ?1",
                params![p_onchain.id]
            )
            .is_err()
        );

        let p_failed = insert_unpaid(&mut conn, alice.id, 4, 10_000, 1_700_000_000);
        assert!(matches!(
            settle_payment_with_htlcs(
                &mut conn,
                p_failed.id,
                &[
                    NewBoxPaymentHtlc {
                        chan_id: 700,
                        htlc_index: 1,
                        amount_msat: 6_000,
                    },
                    NewBoxPaymentHtlc {
                        chan_id: 700,
                        htlc_index: 2,
                        amount_msat: 4_000,
                    },
                ],
                1_700_000_010,
            ),
            Ok(true)
        ));
        // Part 1 fails while part 2 is still pending -> moves `settled -> review`.
        assert!(matches!(
            apply_payment_htlc_resolutions(
                &mut conn,
                p_failed.id,
                &[BoxHtlcResolutionUpdate {
                    chan_id: 700,
                    htlc_index: 1,
                    resolution: BoxHtlcResolution::Failed,
                    offchain: true,
                }],
                1_700_000_020,
            ),
            Ok(ApplyBoxResolutionsOutcome {
                updated_parts: 1,
                moved_to_credited: None,
                moved_to_review: true,
                no_part_pending: false,
            })
        ));
        // Still listed as active because part 2 is pending!
        let active_ids: Vec<i64> = match list_active_payments(&conn) {
            Ok(rows) => rows.into_iter().map(|r| r.id).collect(),
            Err(err) => panic!("list_active_payments: {err}"),
        };
        assert!(active_ids.contains(&p_failed.id));

        // While part 2 is pending, admin action and `review -> credited` are both refused.
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, payment_id, amount_msat, admin_pubkey, admin_name, created_at)
                 VALUES ('credit_payment', ?1, 0, ?2, 'ops', 1700000030)",
                params![p_failed.id, admin_pk]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_payment SET state = 'credited', credited_msat = 0, updated_at = 1700000030 WHERE id = ?1",
                params![p_failed.id]
            )
            .is_err()
        );

        // Resolve part 2 as settled off-chain; payment stays in `review` and leaves active list.
        assert!(matches!(
            apply_payment_htlc_resolutions(
                &mut conn,
                p_failed.id,
                &[BoxHtlcResolutionUpdate {
                    chan_id: 700,
                    htlc_index: 2,
                    resolution: BoxHtlcResolution::Settled,
                    offchain: true,
                }],
                1_700_000_040,
            ),
            Ok(ApplyBoxResolutionsOutcome {
                updated_parts: 1,
                moved_to_credited: None,
                moved_to_review: false,
                no_part_pending: true,
            })
        ));
        let active_after: Vec<i64> = match list_active_payments(&conn) {
            Ok(rows) => rows.into_iter().map(|r| r.id).collect(),
            Err(err) => panic!("list_active_payments: {err}"),
        };
        assert!(!active_after.contains(&p_failed.id));

        // `review -> credited` refused without an action row.
        assert!(
            conn.execute(
                "UPDATE box_payment SET state = 'credited', credited_msat = 4000, updated_at = 1700000050 WHERE id = ?1",
                params![p_failed.id]
            )
            .is_err()
        );
        // Action row above settled parts (4001 > 4000) is refused.
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, payment_id, amount_msat, admin_pubkey, admin_name, created_at)
                 VALUES ('credit_payment', ?1, 4001, ?2, 'ops', 1700000050)",
                params![p_failed.id, admin_pk]
            )
            .is_err()
        );
        // Valid action row for 3500 (<= 4000) succeeds; crediting 4000 (mismatch) fails; crediting 3500 succeeds.
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, payment_id, amount_msat, admin_pubkey, admin_name, created_at)
                 VALUES ('credit_payment', ?1, 3500, ?2, 'ops', 1700000050)",
                params![p_failed.id, admin_pk]
            )
            .is_ok()
        );
        assert!(
            conn.execute(
                "UPDATE box_payment SET state = 'credited', credited_msat = 4000, updated_at = 1700000060 WHERE id = ?1",
                params![p_failed.id]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_payment SET state = 'credited', credited_msat = 3500, updated_at = 1700000060 WHERE id = ?1",
                params![p_failed.id]
            )
            .is_ok()
        );
        // box_admin_action rows cannot be updated or deleted.
        assert!(
            conn.execute("UPDATE box_admin_action SET amount_msat = 0", [])
                .is_err()
        );
        assert!(conn.execute("DELETE FROM box_admin_action", []).is_err());

        // Balance equals exactly the sum of credited_msat (11_000 + 3_500 = 14_500).
        assert_eq!(get_user_balance_msat(&conn, alice.id).ok(), Some(14_500));
    }

    #[test]
    fn custodial_limits_boundaries_and_balance() {
        let mut conn = open_test_db();
        let alice = create_user(&mut conn, "alice", 'a');
        let bob = create_user(&mut conn, "bob1", 'b');

        let limits = CustodialLimits {
            max_unpaid_invoices_per_user: 2,
            max_balance_msat: 50_000,
            max_total_balance_msat: 70_000,
        };

        // 1. Unpaid cap: 2 unpaid allowed for alice, 3rd refused with TooManyUnpaid.
        let p1 = match insert_payment(
            &mut conn,
            &NewBoxPayment {
                user_id: alice.id,
                payment_hash: payment_hash(1),
                amount_msat: 20_000,
                comment: None,
                expires_at: 2_000,
                created_at: 1_400,
            },
            limits,
        ) {
            Ok(InsertPaymentOutcome::Inserted(p)) => p,
            other => panic!("p1 insert: {other:?}"),
        };
        let p2 = match insert_payment(
            &mut conn,
            &NewBoxPayment {
                user_id: alice.id,
                payment_hash: payment_hash(2),
                amount_msat: 20_000,
                comment: None,
                expires_at: 2_000,
                created_at: 1_400,
            },
            limits,
        ) {
            Ok(InsertPaymentOutcome::Inserted(p)) => p,
            other => panic!("p2 insert: {other:?}"),
        };
        // User exposure for alice is 40_000, unpaid count is 2 -> 3rd unpaid fails cap.
        assert_eq!(
            insert_payment(
                &mut conn,
                &NewBoxPayment {
                    user_id: alice.id,
                    payment_hash: payment_hash(3),
                    amount_msat: 1_000,
                    comment: None,
                    expires_at: 2_000,
                    created_at: 1_400,
                },
                limits,
            )
            .ok(),
            Some(InsertPaymentOutcome::TooManyUnpaid)
        );
        // Room left for alice: 50_000 - 40_000 = 10_000; balance is still 0 (unpaid does not count).
        assert_eq!(
            user_balance_room_msat(&conn, alice.id, limits.max_balance_msat).ok(),
            Some(10_000)
        );
        assert_eq!(get_user_balance_msat(&conn, alice.id).ok(), Some(0));

        // 2. Unpaid rows do NOT count toward the total limit across users!
        // Alice has 40_000 unpaid; bob can still insert 50_000 (40_000 + 50_000 > 70_000,
        // yet total_exposure is 0 + 50_000 <= 70_000).
        let b1 = match insert_payment(
            &mut conn,
            &NewBoxPayment {
                user_id: bob.id,
                payment_hash: payment_hash(10),
                amount_msat: 50_000,
                comment: None,
                expires_at: 2_000,
                created_at: 1_400,
            },
            limits,
        ) {
            Ok(InsertPaymentOutcome::Inserted(p)) => p,
            other => panic!("b1 insert: {other:?}"),
        };
        assert_eq!(
            user_balance_room_msat(&conn, bob.id, limits.max_balance_msat).ok(),
            Some(0)
        );

        // 3. Expire p2 -> alice's unpaid count drops to 1 and exposure drops to 20_000.
        assert!(matches!(
            expire_payment(&conn, p2.id, false, 1_500),
            Ok(true)
        ));
        assert_eq!(
            user_balance_room_msat(&conn, alice.id, limits.max_balance_msat).ok(),
            Some(30_000)
        );
        // Exact user boundary (20_000 + 30_000 = 50_000) allowed; +1 msat refused.
        assert_eq!(
            insert_payment(
                &mut conn,
                &NewBoxPayment {
                    user_id: alice.id,
                    payment_hash: payment_hash(4),
                    amount_msat: 30_001,
                    comment: None,
                    expires_at: 2_000,
                    created_at: 1_500,
                },
                limits,
            )
            .ok(),
            Some(InsertPaymentOutcome::UserBalanceLimitExceeded)
        );

        // 4. Settle and credit b1 (50_000 msat) and settle p1 (20_000 msat, stays settled).
        // Total exposure is now 50_000 (credited) + 20_000 (settled) = 70_000 (exact total cap).
        assert!(matches!(
            settle_payment_with_htlcs(
                &mut conn,
                b1.id,
                &[NewBoxPaymentHtlc {
                    chan_id: 1,
                    htlc_index: 1,
                    amount_msat: 50_000,
                }],
                1_510,
            ),
            Ok(true)
        ));
        assert!(matches!(
            apply_payment_htlc_resolutions(
                &mut conn,
                b1.id,
                &[BoxHtlcResolutionUpdate {
                    chan_id: 1,
                    htlc_index: 1,
                    resolution: BoxHtlcResolution::Settled,
                    offchain: true,
                }],
                1_520,
            ),
            Ok(ApplyBoxResolutionsOutcome {
                moved_to_credited: Some(50_000),
                ..
            })
        ));
        assert!(matches!(
            settle_payment_with_htlcs(
                &mut conn,
                p1.id,
                &[NewBoxPaymentHtlc {
                    chan_id: 2,
                    htlc_index: 1,
                    amount_msat: 20_000,
                }],
                1_530,
            ),
            Ok(true)
        ));

        // Alice still has 30_000 user room, so even 1 msat fails the total limit (70_000 + 1 > 70_000).
        assert_eq!(
            insert_payment(
                &mut conn,
                &NewBoxPayment {
                    user_id: alice.id,
                    payment_hash: payment_hash(5),
                    amount_msat: 1,
                    comment: None,
                    expires_at: 2_000,
                    created_at: 1_540,
                },
                limits,
            )
            .ok(),
            Some(InsertPaymentOutcome::TotalBalanceLimitExceeded)
        );
        // Raising total cap by 10_000 allows exact boundary (70_000 + 10_000 = 80_000) and refuses 10_001.
        let limits_80k = CustodialLimits {
            max_total_balance_msat: 80_000,
            ..limits
        };
        assert_eq!(
            insert_payment(
                &mut conn,
                &NewBoxPayment {
                    user_id: alice.id,
                    payment_hash: payment_hash(6),
                    amount_msat: 10_001,
                    comment: None,
                    expires_at: 2_000,
                    created_at: 1_550,
                },
                limits_80k,
            )
            .ok(),
            Some(InsertPaymentOutcome::TotalBalanceLimitExceeded)
        );
        assert!(matches!(
            insert_payment(
                &mut conn,
                &NewBoxPayment {
                    user_id: alice.id,
                    payment_hash: payment_hash(7),
                    amount_msat: 10_000,
                    comment: None,
                    expires_at: 2_000,
                    created_at: 1_560,
                },
                limits_80k,
            ),
            Ok(InsertPaymentOutcome::Inserted(_))
        ));

        // Balance and startup summary check.
        assert_eq!(get_user_balance_msat(&conn, bob.id).ok(), Some(50_000));
        assert_eq!(get_user_balance_msat(&conn, alice.id).ok(), Some(0));
        let summary = match custodial_state_summary(&conn) {
            Ok(s) => s,
            Err(err) => panic!("custodial_state_summary: {err}"),
        };
        assert_eq!(summary.total_balance_msat, 50_000);
        // p1 (settled) + payment_hash(7) (unpaid) = 2 unfinished; p2 (expired) and b1 (credited) excluded.
        assert_eq!(summary.unfinished_payments, 2);
        assert!(summary.has_funds_or_unfinished());
    }

    #[test]
    fn startup_summary_false_for_only_expired_and_zero_credited() {
        let mut conn = open_test_db();
        let alice = create_user(&mut conn, "alice", 'a');
        let admin_pk = pubkey("03", 'd');

        assert_eq!(
            custodial_state_summary(&conn).ok(),
            Some(CustodialStateSummary {
                total_balance_msat: 0,
                unfinished_payments: 0,
                unfinished_withdrawals: 0,
            })
        );

        let _expired = seed_payment_in_state(&mut conn, alice.id, 1, BoxPaymentState::Expired, 1);
        let review = seed_payment_in_state(&mut conn, alice.id, 2, BoxPaymentState::Review, 2);
        // While in review, startup check sees 1 unfinished payment.
        assert!(
            custodial_state_summary(&conn)
                .ok()
                .is_some_and(|s| s.has_funds_or_unfinished())
        );

        // Credit the review payment for 0 msat -> neither balance nor unfinished payments remain.
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, payment_id, amount_msat, admin_pubkey, admin_name, created_at)
                 VALUES ('credit_payment', ?1, 0, ?2, 'ops', 1700000500)",
                params![review.id, admin_pk]
            )
            .is_ok()
        );
        assert!(
            conn.execute(
                "UPDATE box_payment SET state = 'credited', credited_msat = 0, updated_at = 1700000501 WHERE id = ?1",
                params![review.id]
            )
            .is_ok()
        );
        let summary = match custodial_state_summary(&conn) {
            Ok(s) => s,
            Err(err) => panic!("custodial_state_summary: {err}"),
        };
        assert!(!summary.has_funds_or_unfinished());
    }

    fn credit_user(
        conn: &mut Connection,
        user_id: i64,
        hash_byte: u8,
        amount_msat: i64,
        htlc_base: u64,
    ) {
        let p = insert_unpaid(conn, user_id, hash_byte, amount_msat, 1_700_000_000);
        assert!(matches!(
            settle_payment_with_htlcs(
                conn,
                p.id,
                &[NewBoxPaymentHtlc {
                    chan_id: 9_000 + htlc_base,
                    htlc_index: 1,
                    amount_msat,
                }],
                1_700_000_010,
            ),
            Ok(true)
        ));
        assert!(matches!(
            apply_payment_htlc_resolutions(
                conn,
                p.id,
                &[BoxHtlcResolutionUpdate {
                    chan_id: 9_000 + htlc_base,
                    htlc_index: 1,
                    resolution: BoxHtlcResolution::Settled,
                    offchain: true,
                }],
                1_700_000_020,
            ),
            Ok(ApplyBoxResolutionsOutcome {
                moved_to_credited: Some(_),
                ..
            })
        ));
    }

    fn new_withdrawal(user_id: i64, hash_byte: u8, amount_msat: i64) -> NewBoxWithdrawal {
        NewBoxWithdrawal {
            user_id,
            payment_hash: payment_hash(hash_byte),
            payment_request: format!("lnbc{amount_msat}n1test{hash_byte}"),
            amount_msat,
            expires_at: 1_700_003_600,
            created_at: 1_700_000_100,
        }
    }

    fn seed_withdrawal_in_state(
        conn: &mut Connection,
        user_id: i64,
        hash_byte: u8,
        amount_msat: i64,
        state: BoxWithdrawalState,
    ) -> BoxWithdrawal {
        let w = match insert_withdrawal(conn, &new_withdrawal(user_id, hash_byte, amount_msat)) {
            Ok(InsertWithdrawalOutcome::Inserted(w)) => w,
            other => panic!("insert withdrawal {hash_byte}: {other:?}"),
        };
        match state {
            BoxWithdrawalState::Reserved => w,
            BoxWithdrawalState::Sent => {
                assert_eq!(
                    mark_sent(conn, w.id, 1_700_000_110).ok(),
                    Some(MarkSentOutcome::MarkedSent)
                );
                match get_withdrawal(conn, w.id) {
                    Ok(Some(row)) => row,
                    other => panic!("load sent withdrawal: {other:?}"),
                }
            }
            BoxWithdrawalState::Unknown => {
                assert_eq!(
                    mark_sent(conn, w.id, 1_700_000_110).ok(),
                    Some(MarkSentOutcome::MarkedSent)
                );
                assert_eq!(mark_unknown(conn, w.id, 1_700_000_120).ok(), Some(true));
                match get_withdrawal(conn, w.id) {
                    Ok(Some(row)) => row,
                    other => panic!("load unknown withdrawal: {other:?}"),
                }
            }
            BoxWithdrawalState::Paid => {
                assert_eq!(
                    mark_sent(conn, w.id, 1_700_000_110).ok(),
                    Some(MarkSentOutcome::MarkedSent)
                );
                assert_eq!(mark_paid(conn, w.id, 1_700_000_120).ok(), Some(true));
                match get_withdrawal(conn, w.id) {
                    Ok(Some(row)) => row,
                    other => panic!("load paid withdrawal: {other:?}"),
                }
            }
            BoxWithdrawalState::Failed => {
                assert_eq!(
                    mark_failed_not_sent(conn, w.id, 1_700_000_110).ok(),
                    Some(true)
                );
                match get_withdrawal(conn, w.id) {
                    Ok(Some(row)) => row,
                    other => panic!("load failed withdrawal: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn withdrawal_database_rules_and_transitions() {
        let mut conn = open_test_db();
        assert_eq!(is_withdrawals_paused(&conn), Ok(false));

        let alice = create_user(&mut conn, "alice", 'a');
        let bob = create_user(&mut conn, "bob1", 'b');
        let admin_pk = pubkey("03", 'f');

        credit_user(&mut conn, alice.id, 1, 50_000, 1);
        credit_user(&mut conn, bob.id, 2, 50_000, 2);

        // 1. Over-balance withdrawal refused both by Rust and directly by SQL trigger.
        assert_eq!(
            insert_withdrawal(&mut conn, &new_withdrawal(alice.id, 10, 50_001)).ok(),
            Some(InsertWithdrawalOutcome::InsufficientBalance)
        );
        assert!(
            conn.execute(
                "INSERT INTO box_withdrawal (
                    user_id, payment_hash, payment_request, amount_msat, state,
                    expires_at, created_at, updated_at
                 ) VALUES (?1, ?2, 'lnbc50001n1direct', 50001, 'reserved', 1700003600, 1700000100, 1700000100)",
                params![alice.id, payment_hash(10)]
            )
            .is_err()
        );

        // NUL byte, uppercase in payment_request, or lnd_failure_reason while not lnd_failed refused by CHECK.
        assert!(
            conn.execute(
                "INSERT INTO box_withdrawal (
                    user_id, payment_hash, payment_request, amount_msat, state,
                    lnd_failure_reason, expires_at, created_at, updated_at
                 ) VALUES (?1, ?2, 'lnbc10n1badreason', 1000, 'reserved', 'FAILURE_REASON_TIMEOUT', 1700003600, 1700000100, 1700000100)",
                params![alice.id, payment_hash(10)]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO box_withdrawal (
                    user_id, payment_hash, payment_request, amount_msat, state,
                    expires_at, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, 1000, 'reserved', 1700003600, 1700000100, 1700000100)",
                params![alice.id, payment_hash(10), "lnbc10n1\0evil"]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO box_withdrawal (
                    user_id, payment_hash, payment_request, amount_msat, state,
                    expires_at, created_at, updated_at
                 ) VALUES (?1, ?2, 'LNBC10N1UPPER', 1000, 'reserved', 1700003600, 1700000100, 1700000100)",
                params![alice.id, payment_hash(10)]
            )
            .is_err()
        );

        // 2. Insert a valid 30_000 msat withdrawal. Balance drops to 20_000, while
        // user_balance_room_msat (new-invoice limit) still counts all 50_000 until paid!
        let w1 = match insert_withdrawal(&mut conn, &new_withdrawal(alice.id, 11, 30_000)) {
            Ok(InsertWithdrawalOutcome::Inserted(w)) => w,
            other => panic!("w1 insert: {other:?}"),
        };
        assert_eq!(get_user_balance_msat(&conn, alice.id).ok(), Some(20_000));
        assert_eq!(
            user_balance_room_msat(&conn, alice.id, 60_000).ok(),
            Some(10_000)
        );
        assert_eq!(
            custodial_state_summary(&conn).ok(),
            Some(CustodialStateSummary {
                total_balance_msat: 70_000,
                unfinished_payments: 0,
                unfinished_withdrawals: 1,
            })
        );

        // 3. Second in-progress withdrawal for same user refused (Rust and SQL unique index).
        assert_eq!(
            insert_withdrawal(&mut conn, &new_withdrawal(alice.id, 12, 5_000)).ok(),
            Some(InsertWithdrawalOutcome::WithdrawalInProgress)
        );
        assert!(
            conn.execute(
                "INSERT INTO box_withdrawal (
                    user_id, payment_hash, payment_request, amount_msat, state,
                    expires_at, created_at, updated_at
                 ) VALUES (?1, ?2, 'lnbc5000n1second', 5000, 'reserved', 1700003600, 1700000100, 1700000100)",
                params![alice.id, payment_hash(12)]
            )
            .is_err()
        );

        // 4. Pause prevents both inserting a withdrawal and moving reserved -> sent.
        assert!(
            conn.execute(
                "UPDATE box_setting SET withdrawals_paused = 1 WHERE id = 1",
                []
            )
            .is_ok()
        );
        assert_eq!(is_withdrawals_paused(&conn), Ok(true));
        assert_eq!(
            insert_withdrawal(&mut conn, &new_withdrawal(bob.id, 13, 5_000)).ok(),
            Some(InsertWithdrawalOutcome::Paused)
        );
        assert!(
            conn.execute(
                "INSERT INTO box_withdrawal (
                    user_id, payment_hash, payment_request, amount_msat, state,
                    expires_at, created_at, updated_at
                 ) VALUES (?1, ?2, 'lnbc5000n1paused', 5000, 'reserved', 1700003600, 1700000100, 1700000100)",
                params![bob.id, payment_hash(13)]
            )
            .is_err()
        );
        assert_eq!(
            mark_sent(&mut conn, w1.id, 1_700_000_110).ok(),
            Some(MarkSentOutcome::Paused)
        );
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET state = 'sent', updated_at = 1700000110 WHERE id = ?1",
                params![w1.id]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_setting SET withdrawals_paused = 0 WHERE id = 1",
                []
            )
            .is_ok()
        );

        // 5. Move w1 reserved -> sent -> unknown. Balance stays 20_000; unknown_since is fixed;
        // second withdrawal still refused while unknown.
        assert_eq!(
            mark_sent(&mut conn, w1.id, 1_700_000_120).ok(),
            Some(MarkSentOutcome::MarkedSent)
        );
        assert_eq!(
            mark_unknown(&mut conn, w1.id, 1_700_000_130).ok(),
            Some(true)
        );
        assert_eq!(
            mark_unknown(&mut conn, w1.id, 1_700_000_999).ok(),
            Some(false)
        );
        let w1_unknown = match get_withdrawal(&conn, w1.id) {
            Ok(Some(row)) => row,
            other => panic!("load w1 unknown: {other:?}"),
        };
        assert_eq!(w1_unknown.unknown_since, Some(1_700_000_130));
        assert_eq!(get_user_balance_msat(&conn, alice.id).ok(), Some(20_000));
        assert_eq!(
            insert_withdrawal(&mut conn, &new_withdrawal(alice.id, 14, 1_000)).ok(),
            Some(InsertWithdrawalOutcome::WithdrawalInProgress)
        );
        // Changing unknown_since or fixed terms (including id via rowid) is refused; delete is refused.
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET unknown_since = 1700000999 WHERE id = ?1",
                params![w1.id]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET amount_msat = 1 WHERE id = ?1",
                params![w1.id]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET rowid = 99999 WHERE id = ?1",
                params![w1.id]
            )
            .is_err()
        );
        assert!(
            conn.execute("DELETE FROM box_withdrawal WHERE id = ?1", params![w1.id])
                .is_err()
        );
        assert!(
            conn.execute("DELETE FROM box_user WHERE id = ?1", params![alice.id])
                .is_err()
        );
        // A user with a withdrawal and no payment row cannot be replaced by another under the
        // same id either. The balance rule is taken away so that such a row can be written.
        let mut only_withdrawal = open_test_db();
        let carol = create_user(&mut only_withdrawal, "carol", 'c');
        assert!(
            only_withdrawal
                .execute_batch("DROP TRIGGER trg_box_withdrawal_before_insert;")
                .is_ok()
        );
        assert!(
            only_withdrawal
                .execute(
                    "INSERT INTO box_withdrawal (user_id, payment_hash, payment_request,
                        amount_msat, state, expires_at, created_at, updated_at)
                     VALUES (?1, ?2, 'lnbc1', 1000, 'reserved', 1700000600, 1700000000, 1700000000)",
                    params![carol.id, "ab".repeat(32)]
                )
                .is_ok()
        );
        assert!(
            only_withdrawal
                .execute(
                    "INSERT OR REPLACE INTO box_user (id, alias, pubkey, pay_id, created_at)
                     VALUES (?1, 'mallory', ?2, ?3, 1700000000)",
                    params![carol.id, pubkey("03", 'f'), "f".repeat(32)]
                )
                .is_err()
        );

        // 6. Failure reasons from disallowed states & `admin` requiring its box_admin_action row.
        // `not_sent` from `unknown` -> refused.
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET state = 'failed', failure = 'not_sent', updated_at = 1700000140 WHERE id = ?1",
                params![w1.id]
            )
            .is_err()
        );
        // `lnd_failed` with NULL or FAILURE_REASON_NONE -> refused.
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET state = 'failed', failure = 'lnd_failed', lnd_failure_reason = NULL, updated_at = 1700000140 WHERE id = ?1",
                params![w1.id]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET state = 'failed', failure = 'lnd_failed', lnd_failure_reason = 'FAILURE_REASON_NONE', updated_at = 1700000140 WHERE id = ?1",
                params![w1.id]
            )
            .is_err()
        );
        // `admin` from `unknown` WITHOUT a fail_withdrawal action row -> refused.
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET state = 'failed', failure = 'admin', updated_at = 1700000140 WHERE id = ?1",
                params![w1.id]
            )
            .is_err()
        );
        // fail_withdrawal action missing either admin statement -> refused.
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, withdrawal_id, lnd_restarted, history_intact, admin_pubkey, admin_name, created_at)
                 VALUES ('fail_withdrawal', ?1, 0, 1, ?2, 'ops', 1700004200)",
                params![w1.id, admin_pk]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, withdrawal_id, lnd_restarted, history_intact, admin_pubkey, admin_name, created_at)
                 VALUES ('fail_withdrawal', ?1, 1, NULL, ?2, 'ops', 1700004200)",
                params![w1.id, admin_pk]
            )
            .is_err()
        );
        // The action is refused until the invoice (expires_at 1_700_003_600) has been expired
        // for 10 minutes.
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, withdrawal_id, lnd_restarted, history_intact, admin_pubkey, admin_name, created_at)
                 VALUES ('fail_withdrawal', ?1, 1, 1, ?2, 'ops', 1700004199)",
                params![w1.id, admin_pk]
            )
            .is_err()
        );
        // Insert valid fail_withdrawal action row, then `admin` failure succeeds and balance returns to 50_000!
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, withdrawal_id, lnd_restarted, history_intact, admin_pubkey, admin_name, created_at)
                 VALUES ('fail_withdrawal', ?1, 1, 1, ?2, 'ops', 1700004200)",
                params![w1.id, admin_pk]
            )
            .is_ok()
        );
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET state = 'failed', failure = 'admin', updated_at = 1700004201 WHERE id = ?1",
                params![w1.id]
            )
            .is_ok()
        );
        assert_eq!(get_user_balance_msat(&conn, alice.id).ok(), Some(50_000));

        // 7. Reused payment_hash is refused even after the earlier withdrawal failed, and even for another user.
        assert_eq!(
            insert_withdrawal(&mut conn, &new_withdrawal(alice.id, 11, 1_000)).ok(),
            Some(InsertWithdrawalOutcome::DuplicatePaymentHash)
        );
        assert_eq!(
            insert_withdrawal(&mut conn, &new_withdrawal(bob.id, 11, 1_000)).ok(),
            Some(InsertWithdrawalOutcome::DuplicatePaymentHash)
        );

        // 8. `lnd_failed` and `admin` from `reserved`, and `not_sent` and `admin` from `sent`, are refused.
        let w_res =
            seed_withdrawal_in_state(&mut conn, bob.id, 20, 5_000, BoxWithdrawalState::Reserved);
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET state = 'failed', failure = 'lnd_failed', lnd_failure_reason = 'FAILURE_REASON_NO_ROUTE', updated_at = 1700000200 WHERE id = ?1",
                params![w_res.id]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET state = 'failed', failure = 'admin', updated_at = 1700000200 WHERE id = ?1",
                params![w_res.id]
            )
            .is_err()
        );
        // fail_withdrawal action refused for a non-unknown withdrawal.
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, withdrawal_id, lnd_restarted, history_intact, admin_pubkey, admin_name, created_at)
                 VALUES ('fail_withdrawal', ?1, 1, 1, ?2, 'ops', 1700000200)",
                params![w_res.id, admin_pk]
            )
            .is_err()
        );
        assert_eq!(
            mark_sent(&mut conn, w_res.id, 1_700_000_205).ok(),
            Some(MarkSentOutcome::MarkedSent)
        );
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET state = 'failed', failure = 'not_sent', updated_at = 1700000210 WHERE id = ?1",
                params![w_res.id]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET state = 'failed', failure = 'admin', updated_at = 1700000210 WHERE id = ?1",
                params![w_res.id]
            )
            .is_err()
        );
        // Moving bob's withdrawal to `paid` frees room under max_balance_msat for new invoices too!
        assert_eq!(
            mark_paid(&mut conn, w_res.id, 1_700_000_215).ok(),
            Some(true)
        );
        assert_eq!(get_user_balance_msat(&conn, bob.id).ok(), Some(45_000));
        assert_eq!(
            user_balance_room_msat(&conn, bob.id, 60_000).ok(),
            Some(15_000)
        );

        // 9. Exhaustive 5x5 state transition matrix on box_withdrawal.
        let mut next_hash: u8 = 50;
        for from in BoxWithdrawalState::ALL {
            for to in BoxWithdrawalState::ALL {
                let row = seed_withdrawal_in_state(&mut conn, alice.id, next_hash, 1_000, from);
                next_hash += 1;

                let (failure, lnd_reason, unknown_since): (
                    Option<&str>,
                    Option<&str>,
                    Option<i64>,
                ) = match (from, to) {
                    (BoxWithdrawalState::Reserved, BoxWithdrawalState::Failed) => {
                        (Some("not_sent"), None, row.unknown_since)
                    }
                    (
                        BoxWithdrawalState::Sent | BoxWithdrawalState::Unknown,
                        BoxWithdrawalState::Failed,
                    ) => (
                        Some("lnd_failed"),
                        Some("FAILURE_REASON_NO_ROUTE"),
                        row.unknown_since,
                    ),
                    (_, BoxWithdrawalState::Failed) => (Some("not_sent"), None, row.unknown_since),
                    (_, BoxWithdrawalState::Unknown) => {
                        (None, None, Some(row.unknown_since.unwrap_or(1_700_000_500)))
                    }
                    _ => (None, None, row.unknown_since),
                };

                let res = conn.execute(
                    "UPDATE box_withdrawal
                     SET state = ?1, failure = ?2, lnd_failure_reason = ?3, unknown_since = ?4, updated_at = 1700000500
                     WHERE id = ?5",
                    params![to.as_str(), failure, lnd_reason, unknown_since, row.id],
                );
                assert_eq!(
                    res.is_ok(),
                    from.can_transition_to(to),
                    "withdrawal transition {from} -> {to} mismatch: {res:?}"
                );

                // Clean up active row so the next iteration can insert for alice.
                if let Ok(Some(cur)) = get_withdrawal(&conn, row.id) {
                    match cur.state {
                        BoxWithdrawalState::Reserved => {
                            assert_eq!(
                                mark_failed_not_sent(&mut conn, cur.id, 1_700_000_600).ok(),
                                Some(true)
                            );
                        }
                        BoxWithdrawalState::Sent | BoxWithdrawalState::Unknown => {
                            assert_eq!(
                                mark_lnd_failed(
                                    &mut conn,
                                    cur.id,
                                    LndPaymentFailureReason::NoRoute,
                                    1_700_000_600
                                )
                                .ok(),
                                Some(true)
                            );
                        }
                        BoxWithdrawalState::Paid | BoxWithdrawalState::Failed => {}
                    }
                }
            }
        }

        // 10. fail_reserved_at_startup fails reserved rows and leaves sent rows untouched.
        let r_alice = seed_withdrawal_in_state(
            &mut conn,
            alice.id,
            200,
            1_000,
            BoxWithdrawalState::Reserved,
        );
        let s_bob =
            seed_withdrawal_in_state(&mut conn, bob.id, 201, 1_000, BoxWithdrawalState::Sent);
        assert_eq!(
            fail_reserved_at_startup(&mut conn, 1_700_000_700).ok(),
            Some(1)
        );
        assert!(matches!(
            get_withdrawal(&conn, r_alice.id),
            Ok(Some(BoxWithdrawal {
                state: BoxWithdrawalState::Failed,
                failure: Some(BoxWithdrawalFailure::NotSent),
                ..
            }))
        ));
        assert!(matches!(
            get_withdrawal(&conn, s_bob.id),
            Ok(Some(BoxWithdrawal {
                state: BoxWithdrawalState::Sent,
                ..
            }))
        ));
    }

    fn run_tx<T>(
        conn: &mut Connection,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
    ) -> T {
        let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
            Ok(tx) => tx,
            Err(err) => panic!("begin immediate tx: {err}"),
        };
        let out = match f(&tx) {
            Ok(v) => v,
            Err(err) => panic!("tx body failed: {err}"),
        };
        if let Err(err) = tx.commit() {
            panic!("commit tx: {err}");
        }
        out
    }

    #[test]
    fn admin_credit_payment_rules_and_balance() {
        let mut conn = open_test_db();
        let alice = create_user(&mut conn, "alice", 'a');
        let admin_pk = pubkey("03", 'f');

        // Not found -> NotFound.
        assert!(matches!(
            run_tx(&mut conn, |tx| credit_payment_in_tx(
                tx,
                &admin_pk,
                "Ops",
                9999,
                0,
                None,
                1_700_001_000
            )),
            CreditPaymentOutcome::NotFound
        ));

        // Refused when not in `review` (`unpaid`, `settled`, `credited`, `expired`).
        for (i, state) in [
            BoxPaymentState::Unpaid,
            BoxPaymentState::Settled,
            BoxPaymentState::Credited,
            BoxPaymentState::Expired,
        ]
        .into_iter()
        .enumerate()
        {
            let p =
                seed_payment_in_state(&mut conn, alice.id, (i + 1) as u8, state, (i + 1) as u64);
            let outcome = run_tx(&mut conn, |tx| {
                credit_payment_in_tx(tx, &admin_pk, "Ops", p.id, 0, None, 1_700_001_000)
            });
            assert_eq!(outcome, CreditPaymentOutcome::NotInReview { state });
        }

        // Balance is 10_000 from the Credited seed above.
        assert_eq!(get_user_balance_msat(&conn, alice.id).ok(), Some(10_000));

        // Payment in `review` with a still-pending part -> PendingPaymentParts.
        let p_pending = insert_unpaid(&mut conn, alice.id, 10, 10_000, 1_700_000_000);
        assert!(matches!(
            settle_payment_with_htlcs(
                &mut conn,
                p_pending.id,
                &[
                    NewBoxPaymentHtlc {
                        chan_id: 2_000,
                        htlc_index: 1,
                        amount_msat: 6_000,
                    },
                    NewBoxPaymentHtlc {
                        chan_id: 2_000,
                        htlc_index: 2,
                        amount_msat: 4_000,
                    },
                ],
                1_700_000_010,
            ),
            Ok(true)
        ));
        assert!(matches!(
            apply_payment_htlc_resolutions(
                &mut conn,
                p_pending.id,
                &[BoxHtlcResolutionUpdate {
                    chan_id: 2_000,
                    htlc_index: 1,
                    resolution: BoxHtlcResolution::Failed,
                    offchain: true,
                }],
                1_700_000_020,
            ),
            Ok(ApplyBoxResolutionsOutcome {
                moved_to_review: true,
                ..
            })
        ));
        assert_eq!(
            run_tx(&mut conn, |tx| credit_payment_in_tx(
                tx,
                &admin_pk,
                "Ops",
                p_pending.id,
                0,
                Some("too early"),
                1_700_001_000,
            )),
            CreditPaymentOutcome::PendingPaymentParts
        );

        // Settle part 2 on-chain (4_000 msat). Over 4_000 -> AmountExceedsSettled; exact 4_000 succeeds.
        assert!(matches!(
            apply_payment_htlc_resolutions(
                &mut conn,
                p_pending.id,
                &[BoxHtlcResolutionUpdate {
                    chan_id: 2_000,
                    htlc_index: 2,
                    resolution: BoxHtlcResolution::Settled,
                    offchain: false,
                }],
                1_700_000_030,
            ),
            Ok(ApplyBoxResolutionsOutcome {
                no_part_pending: true,
                ..
            })
        ));
        assert_eq!(
            run_tx(&mut conn, |tx| credit_payment_in_tx(
                tx,
                &admin_pk,
                "Ops",
                p_pending.id,
                4_001,
                None,
                1_700_001_000,
            )),
            CreditPaymentOutcome::AmountExceedsSettled {
                amount_msat: 4_001,
                settled_msat: 4_000,
            }
        );

        let credited = run_tx(&mut conn, |tx| {
            credit_payment_in_tx(
                tx,
                &admin_pk,
                "Ops",
                p_pending.id,
                4_000,
                Some("confirmed on-chain"),
                1_700_001_010,
            )
        });
        assert!(matches!(
            credited,
            CreditPaymentOutcome::Credited {
                ref payment,
                ref action,
                new_balance_msat: 14_000,
                ..
            } if payment.state == BoxPaymentState::Credited
                && payment.credited_msat == Some(4_000)
                && action.action == BoxAdminActionKind::CreditPayment
                && action.amount_msat == Some(4_000)
                && action.note.as_deref() == Some("confirmed on-chain")
        ));
        assert_eq!(get_user_balance_msat(&conn, alice.id).ok(), Some(14_000));

        // Second credit on the same payment is refused (now `credited`, not `review`).
        assert_eq!(
            run_tx(&mut conn, |tx| credit_payment_in_tx(
                tx,
                &admin_pk,
                "Ops",
                p_pending.id,
                0,
                None,
                1_700_001_020,
            )),
            CreditPaymentOutcome::NotInReview {
                state: BoxPaymentState::Credited,
            }
        );

        // Crediting 0 msat on another `review` payment succeeds and leaves balance unchanged.
        let p_zero = seed_payment_in_state(&mut conn, alice.id, 11, BoxPaymentState::Review, 20);
        let zero_res = run_tx(&mut conn, |tx| {
            credit_payment_in_tx(tx, &admin_pk, "Ops", p_zero.id, 0, None, 1_700_001_030)
        });
        assert!(matches!(
            zero_res,
            CreditPaymentOutcome::Credited {
                ref payment,
                new_balance_msat: 14_000,
                ..
            } if payment.credited_msat == Some(0)
        ));
        assert_eq!(get_user_balance_msat(&conn, alice.id).ok(), Some(14_000));
    }

    #[test]
    fn admin_fail_withdrawal_rules_and_balance() {
        let mut conn = open_test_db();
        let alice = create_user(&mut conn, "alice", 'a');
        let admin_pk = pubkey("03", 'f');
        credit_user(&mut conn, alice.id, 1, 50_000, 1);

        // Not found -> NotFound.
        assert!(matches!(
            run_tx(&mut conn, |tx| fail_withdrawal_in_tx(
                tx,
                &admin_pk,
                "Ops",
                9999,
                None,
                1_800_000_000
            )),
            FailWithdrawalOutcome::NotFound
        ));

        // Refused for non-unknown states (`reserved`, `sent`, `paid`, `failed`).
        for (i, state) in [
            BoxWithdrawalState::Reserved,
            BoxWithdrawalState::Sent,
            BoxWithdrawalState::Paid,
            BoxWithdrawalState::Failed,
        ]
        .into_iter()
        .enumerate()
        {
            let w = seed_withdrawal_in_state(&mut conn, alice.id, (10 + i) as u8, 1_000, state);
            let outcome = run_tx(&mut conn, |tx| {
                fail_withdrawal_in_tx(tx, &admin_pk, "Ops", w.id, None, 1_800_000_000)
            });
            assert_eq!(outcome, FailWithdrawalOutcome::NotUnknown { state });
            // Clean up active rows so the next iteration can insert for alice.
            if state == BoxWithdrawalState::Reserved {
                assert_eq!(
                    mark_failed_not_sent(&mut conn, w.id, 1_700_000_200).ok(),
                    Some(true)
                );
            } else if state == BoxWithdrawalState::Sent {
                assert_eq!(
                    mark_lnd_failed(
                        &mut conn,
                        w.id,
                        LndPaymentFailureReason::NoRoute,
                        1_700_000_200,
                    )
                    .ok(),
                    Some(true)
                );
            }
        }

        // Balance is 49_000 (1_000 paid above). Seed an `unknown` withdrawal of 20_000.
        let w =
            seed_withdrawal_in_state(&mut conn, alice.id, 50, 20_000, BoxWithdrawalState::Unknown);
        assert_eq!(get_user_balance_msat(&conn, alice.id).ok(), Some(29_000));
        let eligible_at = w.expires_at + ADMIN_FAIL_WITHDRAWAL_EXPIRY_GRACE_SECS;

        // Refused 1 second before expires_at + 600.
        assert_eq!(
            run_tx(&mut conn, |tx| fail_withdrawal_in_tx(
                tx,
                &admin_pk,
                "Ops",
                w.id,
                Some("too soon"),
                eligible_at - 1,
            )),
            FailWithdrawalOutcome::NotExpiredLongEnough { eligible_at }
        );
        assert_eq!(get_user_balance_msat(&conn, alice.id).ok(), Some(29_000));

        // Accepted at exact expires_at + 600; amount returns to balance; action records both statements.
        let failed = run_tx(&mut conn, |tx| {
            fail_withdrawal_in_tx(
                tx,
                &admin_pk,
                "Ops",
                w.id,
                Some("lnd restarted"),
                eligible_at,
            )
        });
        assert!(matches!(
            failed,
            FailWithdrawalOutcome::Failed {
                ref withdrawal,
                ref action,
                new_balance_msat: 49_000,
                ..
            } if withdrawal.state == BoxWithdrawalState::Failed
                && withdrawal.failure == Some(BoxWithdrawalFailure::Admin)
                && action.action == BoxAdminActionKind::FailWithdrawal
                && action.lnd_restarted == Some(true)
                && action.history_intact == Some(true)
                && action.note.as_deref() == Some("lnd restarted")
        ));
        assert_eq!(get_user_balance_msat(&conn, alice.id).ok(), Some(49_000));

        // Second call is refused (now `failed`, not `unknown`).
        assert_eq!(
            run_tx(&mut conn, |tx| fail_withdrawal_in_tx(
                tx,
                &admin_pk,
                "Ops",
                w.id,
                None,
                eligible_at + 10,
            )),
            FailWithdrawalOutcome::NotUnknown {
                state: BoxWithdrawalState::Failed,
            }
        );
    }

    #[test]
    fn admin_remove_user_and_block_rules() {
        let mut conn = open_test_db();
        let alice = create_user(&mut conn, "alice", 'a');
        let bob = create_user(&mut conn, "bob1", 'b');
        let carol = create_user(&mut conn, "carol", 'c');
        let admin_pk = pubkey("03", 'f');

        // Block and unblock are idempotent (no action row when unchanged).
        let blocked = run_tx(&mut conn, |tx| {
            set_user_blocked_in_tx(
                tx,
                &admin_pk,
                "Ops",
                alice.id,
                true,
                Some("spam"),
                1_700_000_500,
            )
        });
        assert!(matches!(
            blocked,
            SetUserBlockedOutcome::Updated {
                changed: true,
                action: Some(ref a),
                ..
            } if a.action == BoxAdminActionKind::BlockUser
                && a.user_pubkey.as_deref() == Some(alice.pubkey.as_str())
                && a.user_alias.as_deref() == Some("alice")
        ));
        let noop_block = run_tx(&mut conn, |tx| {
            set_user_blocked_in_tx(tx, &admin_pk, "Ops", alice.id, true, None, 1_700_000_501)
        });
        assert!(matches!(
            noop_block,
            SetUserBlockedOutcome::Updated {
                changed: false,
                action: None,
                ..
            }
        ));

        // Alice has an unpaid payment -> remove refused.
        let p_alice = insert_unpaid(&mut conn, alice.id, 1, 5_000, 1_700_000_000);
        assert_eq!(
            run_tx(&mut conn, |tx| remove_user_in_tx(
                tx,
                &admin_pk,
                "Ops",
                alice.id,
                None,
                1_700_000_600,
            )),
            RemoveUserOutcome::HasPaymentsOrWithdrawals
        );

        // An expired payment still refuses: its row is the record that the invoice is to be
        // deleted from lnd. Once the worker has deleted the row, the user can be removed; the
        // action row keeps the public key and alias as text, and the alias is free again.
        assert_eq!(
            expire_payment(&conn, p_alice.id, false, 1_700_000_610).ok(),
            Some(true)
        );
        assert_eq!(
            run_tx(&mut conn, |tx| remove_user_in_tx(
                tx,
                &admin_pk,
                "Ops",
                alice.id,
                None,
                1_700_000_615,
            )),
            RemoveUserOutcome::HasPaymentsOrWithdrawals
        );
        assert_eq!(delete_expired_payment(&conn, p_alice.id).ok(), Some(true));
        let removed = run_tx(&mut conn, |tx| {
            remove_user_in_tx(
                tx,
                &admin_pk,
                "Ops",
                alice.id,
                Some("cleanup"),
                1_700_000_620,
            )
        });
        assert!(matches!(
            removed,
            RemoveUserOutcome::Removed { ref action, .. }
                if action.action == BoxAdminActionKind::RemoveUser
                    && action.user_pubkey.as_deref() == Some(alice.pubkey.as_str())
                    && action.user_alias.as_deref() == Some("alice")
                    && action.note.as_deref() == Some("cleanup")
        ));
        assert_eq!(get_user_by_id(&conn, alice.id), Ok(None));
        // Alias "alice" is now free for a new registration.
        let alias_alice = match Alias::parse("alice") {
            Ok(a) => a,
            Err(err) => panic!("parse alice: {err}"),
        };
        assert!(matches!(
            insert_user(
                &mut conn,
                &alias_alice,
                &pubkey("02", 'd'),
                &pay_id('d'),
                1_700_000_700,
            ),
            Ok(InsertUserOutcome::Inserted(_))
        ));

        // Bob has a credited payment and a withdrawal -> remove refused.
        credit_user(&mut conn, bob.id, 2, 10_000, 1);
        let _w_bob =
            seed_withdrawal_in_state(&mut conn, bob.id, 3, 10_000, BoxWithdrawalState::Paid);
        assert_eq!(
            run_tx(&mut conn, |tx| remove_user_in_tx(
                tx,
                &admin_pk,
                "Ops",
                bob.id,
                None,
                1_700_000_710,
            )),
            RemoveUserOutcome::HasPaymentsOrWithdrawals
        );

        // Carol has a withdrawal and no payment (with balance trigger disabled) -> still refused.
        let _ = carol;
        let mut only_w_conn = open_test_db();
        let dave = create_user(&mut only_w_conn, "dave", 'e');
        assert!(
            only_w_conn
                .execute_batch("DROP TRIGGER trg_box_withdrawal_before_insert;")
                .is_ok()
        );
        assert!(
            only_w_conn
                .execute(
                    "INSERT INTO box_withdrawal (user_id, payment_hash, payment_request,
                        amount_msat, state, expires_at, created_at, updated_at)
                     VALUES (?1, ?2, 'lnbc1', 1000, 'reserved', 1700000600, 1700000000, 1700000000)",
                    params![dave.id, payment_hash(99)]
                )
                .is_ok()
        );
        assert_eq!(
            run_tx(&mut only_w_conn, |tx| remove_user_in_tx(
                tx,
                &admin_pk,
                "Ops",
                dave.id,
                None,
                1_700_000_720,
            )),
            RemoveUserOutcome::HasPaymentsOrWithdrawals
        );
    }

    #[test]
    fn admin_pause_switches_write_no_row_on_noop() {
        let mut conn = open_test_db();
        let admin_pk = pubkey("03", 'f');

        // Already false -> no-op, zero action rows.
        let r1 = run_tx(&mut conn, |tx| {
            set_paused_in_tx(tx, &admin_pk, "Ops", false, Some("noop"), 1_700_000_100)
        });
        assert!(!r1.changed && r1.action.is_none());
        let r2 = run_tx(&mut conn, |tx| {
            set_withdrawals_paused_in_tx(tx, &admin_pk, "Ops", false, None, 1_700_000_100)
        });
        assert!(!r2.changed && r2.action.is_none());
        assert_eq!(
            list_box_admin_actions(&conn, None, 50)
                .map(|p| p.actions.len())
                .ok(),
            Some(0)
        );

        // Toggle both on -> 2 action rows; repeat -> no new rows; toggle off -> 2 more.
        let p_on = run_tx(&mut conn, |tx| {
            set_paused_in_tx(tx, &admin_pk, "Ops", true, Some("maint"), 1_700_000_200)
        });
        assert!(
            p_on.changed
                && matches!(p_on.action, Some(ref a) if a.action == BoxAdminActionKind::Pause)
        );
        assert_eq!(is_paused(&conn), Ok(true));
        let p_on_again = run_tx(&mut conn, |tx| {
            set_paused_in_tx(tx, &admin_pk, "Ops", true, None, 1_700_000_201)
        });
        assert!(!p_on_again.changed && p_on_again.action.is_none());

        let w_on = run_tx(&mut conn, |tx| {
            set_withdrawals_paused_in_tx(tx, &admin_pk, "Ops", true, None, 1_700_000_202)
        });
        assert!(
            w_on.changed
                && matches!(w_on.action, Some(ref a) if a.action == BoxAdminActionKind::PauseWithdrawals)
        );
        assert_eq!(is_withdrawals_paused(&conn), Ok(true));
        let w_on_again = run_tx(&mut conn, |tx| {
            set_withdrawals_paused_in_tx(tx, &admin_pk, "Ops", true, None, 1_700_000_203)
        });
        assert!(!w_on_again.changed && w_on_again.action.is_none());

        let p_off = run_tx(&mut conn, |tx| {
            set_paused_in_tx(tx, &admin_pk, "Ops", false, None, 1_700_000_204)
        });
        assert!(
            p_off.changed
                && matches!(p_off.action, Some(ref a) if a.action == BoxAdminActionKind::Resume)
        );
        let w_off = run_tx(&mut conn, |tx| {
            set_withdrawals_paused_in_tx(tx, &admin_pk, "Ops", false, None, 1_700_000_205)
        });
        assert!(
            w_off.changed
                && matches!(w_off.action, Some(ref a) if a.action == BoxAdminActionKind::ResumeWithdrawals)
        );

        let page = match list_box_admin_actions(&conn, None, 50) {
            Ok(p) => p,
            Err(err) => panic!("list actions: {err}"),
        };
        assert_eq!(page.actions.len(), 4);
    }

    #[test]
    fn box_admin_action_per_kind_check_and_note_constraints() {
        let mut conn = open_test_db();
        let alice = create_user(&mut conn, "alice", 'a');
        let admin_pk = pubkey("03", 'f');
        let review_p = seed_payment_in_state(&mut conn, alice.id, 1, BoxPaymentState::Review, 1);

        // Pause action with user_pubkey or amount_msat -> refused.
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, user_pubkey, admin_pubkey, admin_name, created_at)
                 VALUES ('pause', ?1, ?2, 'Ops', 1700000000)",
                params![alice.pubkey, admin_pk]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, amount_msat, admin_pubkey, admin_name, created_at)
                 VALUES ('resume', 0, ?1, 'Ops', 1700000000)",
                params![admin_pk]
            )
            .is_err()
        );

        // User action missing user_pubkey or user_alias, or carrying payment_id -> refused.
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, user_pubkey, admin_pubkey, admin_name, created_at)
                 VALUES ('block_user', ?1, ?2, 'Ops', 1700000000)",
                params![alice.pubkey, admin_pk]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, user_alias, admin_pubkey, admin_name, created_at)
                 VALUES ('remove_user', 'alice', ?1, 'Ops', 1700000000)",
                params![admin_pk]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, user_pubkey, user_alias, payment_id, admin_pubkey, admin_name, created_at)
                 VALUES ('unblock_user', ?1, 'alice', ?2, ?3, 'Ops', 1700000000)",
                params![alice.pubkey, review_p.id, admin_pk]
            )
            .is_err()
        );

        // credit_payment with user_pubkey -> refused.
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, user_pubkey, user_alias, payment_id, amount_msat, admin_pubkey, admin_name, created_at)
                 VALUES ('credit_payment', ?1, 'alice', ?2, 0, ?3, 'Ops', 1700000000)",
                params![alice.pubkey, review_p.id, admin_pk]
            )
            .is_err()
        );

        // Note constraints: blank, >500 UTF-8 bytes (both ASCII and multi-byte), or NUL -> refused;
        // exact 500 bytes -> accepted.
        let note_500 = "x".repeat(500);
        let note_501 = "x".repeat(501);
        let note_utf8_501 = "é".repeat(251); // 502 bytes, 251 chars
        for bad_note in [
            "",
            "   ",
            note_501.as_str(),
            note_utf8_501.as_str(),
            "ok\0bad",
        ] {
            assert!(
                conn.execute(
                    "INSERT INTO box_admin_action (action, note, admin_pubkey, admin_name, created_at)
                     VALUES ('pause', ?1, ?2, 'Ops', 1700000000)",
                    params![bad_note, admin_pk]
                )
                .is_err(),
                "expected bad note (len={}) to be refused",
                bad_note.len()
            );
        }
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, note, admin_pubkey, admin_name, created_at)
                 VALUES ('pause', ?1, ?2, 'Ops', 1700000000)",
                params![note_500, admin_pk]
            )
            .is_ok()
        );
    }

    #[test]
    fn admin_reads_search_paging_overview_and_daily_stats() {
        let mut conn = open_test_db();
        let day0 = 1_700_006_400i64; // exact UTC midnight: 19676 * 86400
        assert_eq!(day0 % BOX_SECS_PER_DAY, 0);
        let day1 = day0 + BOX_SECS_PER_DAY;
        let day2 = day1 + BOX_SECS_PER_DAY;

        let mk_user = |conn: &mut Connection, name: &str, fill: char, created_at: i64| -> BoxUser {
            let alias = match Alias::parse(name) {
                Ok(a) => a,
                Err(err) => panic!("parse {name}: {err}"),
            };
            match insert_user(conn, &alias, &pubkey("02", fill), &pay_id(fill), created_at) {
                Ok(InsertUserOutcome::Inserted(u)) => u,
                other => panic!("insert {name}: {other:?}"),
            }
        };

        let u1 = mk_user(&mut conn, "alice1", 'a', day0 + 10);
        let u2 = mk_user(&mut conn, "alice2", 'b', day1 + 20);
        let u3 = mk_user(&mut conn, "bob1", 'c', day2 + 30);

        let admin_pk = pubkey("03", 'f');
        let _ = run_tx(&mut conn, |tx| {
            set_user_blocked_in_tx(tx, &admin_pk, "Ops", u3.id, true, None, day2 + 35)
        });

        // Credit u1 on day1 (50_000 msat), pay withdrawal of 15_000 msat on day2,
        // plus leave an unpaid payment, a review payment, and an unknown withdrawal on u2.
        let p_u1 = insert_unpaid(&mut conn, u1.id, 1, 50_000, day1 + 5);
        assert!(matches!(
            settle_payment_with_htlcs(
                &mut conn,
                p_u1.id,
                &[NewBoxPaymentHtlc {
                    chan_id: 1,
                    htlc_index: 1,
                    amount_msat: 50_000,
                }],
                day1 + 6,
            ),
            Ok(true)
        ));
        assert!(matches!(
            apply_payment_htlc_resolutions(
                &mut conn,
                p_u1.id,
                &[BoxHtlcResolutionUpdate {
                    chan_id: 1,
                    htlc_index: 1,
                    resolution: BoxHtlcResolution::Settled,
                    offchain: true,
                }],
                day1 + 100,
            ),
            Ok(ApplyBoxResolutionsOutcome {
                moved_to_credited: Some(50_000),
                ..
            })
        ));
        let w_u1 = match insert_withdrawal(
            &mut conn,
            &NewBoxWithdrawal {
                user_id: u1.id,
                payment_hash: payment_hash(2),
                payment_request: "lnbc15000n1paid".to_string(),
                amount_msat: 15_000,
                expires_at: day2 + 1_000,
                created_at: day2 + 10,
            },
        ) {
            Ok(InsertWithdrawalOutcome::Inserted(w)) => w,
            other => panic!("insert w_u1: {other:?}"),
        };
        assert_eq!(
            mark_sent(&mut conn, w_u1.id, day2 + 11).ok(),
            Some(MarkSentOutcome::MarkedSent)
        );
        assert_eq!(mark_paid(&mut conn, w_u1.id, day2 + 12).ok(), Some(true));

        let _p_unpaid = insert_unpaid(&mut conn, u2.id, 3, 5_000, day2 + 20);
        let p_review = seed_payment_in_state(&mut conn, u2.id, 4, BoxPaymentState::Review, 5);

        // Overview numbers.
        let overview = match get_box_overview(&conn) {
            Ok(o) => o,
            Err(err) => panic!("overview: {err}"),
        };
        assert_eq!(
            overview,
            BoxOverviewDb {
                users_total: 3,
                users_blocked: 1,
                total_owed_msat: 35_000,
                payments_unpaid: 1,
                payments_settled: 0,
                payments_review: 1,
                withdrawals_reserved: 0,
                withdrawals_sent: 0,
                withdrawals_unknown: 0,
            }
        );

        // Alias search: the prefix "alice" matches u1 then u2 in alphabetical order and not
        // "bob1"; at most `limit` rows and no further page; characters outside an alias and a
        // page cursor are refused.
        assert!(list_users(&conn, Some(BoxUserFilter::AliasPrefix("al%")), None, 10).is_err());
        assert!(
            list_users(
                &conn,
                Some(BoxUserFilter::AliasPrefix("alice")),
                Some(u2.id),
                10
            )
            .is_err()
        );
        let alice_page =
            match list_users(&conn, Some(BoxUserFilter::AliasPrefix("alice")), None, 10) {
                Ok(p) => p,
                Err(err) => panic!("list alice: {err}"),
            };
        let aliases: Vec<&str> = alice_page
            .users
            .iter()
            .map(|u| u.user.alias.as_str())
            .collect();
        assert_eq!(aliases, ["alice1", "alice2"]);
        assert_eq!(alice_page.users[0].balance_msat, 35_000);
        assert_eq!(alice_page.next_before_id, None);
        let first_only = match list_users(&conn, Some(BoxUserFilter::AliasPrefix("alice")), None, 1)
        {
            Ok(p) => p,
            Err(err) => panic!("list alice limit 1: {err}"),
        };
        assert_eq!(first_only.users.len(), 1);
        assert_eq!(first_only.users[0].user.id, u1.id);
        assert_eq!(first_only.next_before_id, None);

        // Exact pubkey search matches u3 only.
        let pk_page = match list_users(
            &conn,
            Some(BoxUserFilter::ExactPubkey(&u3.pubkey)),
            None,
            10,
        ) {
            Ok(p) => p,
            Err(err) => panic!("list pubkey: {err}"),
        };
        assert_eq!(pk_page.users.len(), 1);
        assert_eq!(pk_page.users[0].user.id, u3.id);

        // Payments list loads parts ONLY for `settled` / `review`.
        let payments_page = match list_payments(&conn, None, None, None, 10) {
            Ok(p) => p,
            Err(err) => panic!("list payments: {err}"),
        };
        assert_eq!(payments_page.payments.len(), 3);
        let review_item = payments_page
            .payments
            .iter()
            .find(|p| p.payment.id == p_review.id);
        assert!(matches!(review_item, Some(p) if p.parts.as_ref().is_some_and(|v| v.len() == 1)));
        let credited_item = payments_page
            .payments
            .iter()
            .find(|p| p.payment.id == p_u1.id);
        assert!(matches!(credited_item, Some(p) if p.parts.is_none()));

        // Daily stats across the 3-day window.
        let stats = match get_box_daily_stats(&conn, 3, day2 + 500) {
            Ok(s) => s,
            Err(err) => panic!("daily stats: {err}"),
        };
        assert_eq!(stats.daily.len(), 3);
        assert_eq!(stats.daily[0].day_start_unix, day0);
        assert_eq!(stats.daily[0].users_registered, 1);
        assert_eq!(stats.daily[0].payments_credited.count, 0);
        assert_eq!(stats.daily[1].day_start_unix, day1);
        assert_eq!(stats.daily[1].users_registered, 1);
        assert_eq!(stats.daily[1].payments_credited.count, 1);
        assert_eq!(stats.daily[1].payments_credited.credited_msat, 50_000);
        assert_eq!(stats.daily[2].day_start_unix, day2);
        assert_eq!(stats.daily[2].users_registered, 1);
        assert_eq!(stats.daily[2].withdrawals_paid.count, 1);
        assert_eq!(stats.daily[2].withdrawals_paid.amount_msat, 15_000);
    }
}
