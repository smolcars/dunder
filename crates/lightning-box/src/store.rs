use std::fmt;

use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, ffi, params};

use crate::alias::Alias;
use crate::custodial::{
    BoxHtlcResolution, BoxHtlcResolutionUpdate, BoxPayment, BoxPaymentHtlc, BoxPaymentState,
    FinalityDecision, MAX_CUSTODIAL_COMMENT_CHARS, NewBoxPaymentHtlc, decide_finality,
};
use crate::withdrawal::{
    BoxWithdrawal, BoxWithdrawalFailure, BoxWithdrawalState, LndPaymentFailureReason,
    is_valid_withdrawal_payment_request_text,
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
                 VALUES ('fail_withdrawal', ?1, 0, 1, ?2, 'ops', 1700000140)",
                params![w1.id, admin_pk]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, withdrawal_id, lnd_restarted, history_intact, admin_pubkey, admin_name, created_at)
                 VALUES ('fail_withdrawal', ?1, 1, NULL, ?2, 'ops', 1700000140)",
                params![w1.id, admin_pk]
            )
            .is_err()
        );
        // Insert valid fail_withdrawal action row, then `admin` failure succeeds and balance returns to 50_000!
        assert!(
            conn.execute(
                "INSERT INTO box_admin_action (action, withdrawal_id, lnd_restarted, history_intact, admin_pubkey, admin_name, created_at)
                 VALUES ('fail_withdrawal', ?1, 1, 1, ?2, 'ops', 1700000140)",
                params![w1.id, admin_pk]
            )
            .is_ok()
        );
        assert!(
            conn.execute(
                "UPDATE box_withdrawal SET state = 'failed', failure = 'admin', updated_at = 1700000141 WHERE id = ?1",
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
}
