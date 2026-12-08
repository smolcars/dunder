use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use ::lightning_box::{BoxPaymentState, BoxWithdrawalState, ObservedLndPaymentStatus};

use crate::config::Config;
use crate::db::{Db, DbError};
use crate::hex;
use crate::lnd::{HtlcFinalResolution, Lnd, LndError, LndInvoiceState};
use crate::time;

/// Exact prefix used in `AddInvoice.memo` for every Lightning Box custodial invoice.
pub const CUSTODIAL_MEMO_PREFIX: &str = "lightning-box ";

/// Process exit code when the audit finds nothing that needs a person.
pub const EXIT_CODE_OK: u8 = 0;

/// Process exit code when the audit fails due to an error.
pub const EXIT_CODE_ERROR: u8 = 1;

/// Process exit code when the audit succeeds and finds items that need a person.
pub const EXIT_CODE_NEEDS_PERSON: u8 = 2;

/// Extracts the 66-character lower-case hex wallet public key from a custodial invoice memo.
///
/// A custodial invoice's memo is strictly `"lightning-box "` followed by 66 lower-case hex
/// characters and nothing else. Any other memo is not a Dunder custodial invoice.
pub fn parse_custodial_invoice_memo(memo: &str) -> Option<&str> {
    let pubkey = memo.strip_prefix(CUSTODIAL_MEMO_PREFIX)?;
    if hex::is_lower_hex(pubkey, 66) {
        Some(pubkey)
    } else {
        None
    }
}

#[derive(Debug)]
pub enum AuditError {
    Db(DbError),
    Lnd(LndError),
    Overflow(&'static str),
    InvalidData(String),
    TaskJoin(tokio::task::JoinError),
}

impl fmt::Display for AuditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "database error: {err}"),
            Self::Lnd(err) => write!(f, "lnd error: {err}"),
            Self::Overflow(ctx) => write!(f, "arithmetic overflow while computing {ctx}"),
            Self::InvalidData(msg) => write!(f, "invalid audit data: {msg}"),
            Self::TaskJoin(err) => write!(f, "audit task failed: {err}"),
        }
    }
}

impl std::error::Error for AuditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Db(err) => Some(err),
            Self::Lnd(err) => Some(err),
            Self::TaskJoin(err) => Some(err),
            Self::Overflow(_) | Self::InvalidData(_) => None,
        }
    }
}

impl From<DbError> for AuditError {
    fn from(err: DbError) -> Self {
        Self::Db(err)
    }
}

impl From<LndError> for AuditError {
    fn from(err: LndError) -> Self {
        Self::Lnd(err)
    }
}

/// Finality judgement of one settled HTLC part on a custodial invoice, matching the payment
/// worker's rules (`LookupHtlcResolution`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditPartFinality {
    /// Final and settled off-chain (`settled=true, offchain=true`).
    FinalOffchain,
    /// Not yet final (`LookupHtlcResolution` returned `NotFound`).
    NotFinal,
    /// Settled on-chain (`settled=true, offchain=false`): needs a person.
    SettledOnChain,
    /// Lost / failed (`settled=false`): needs a person.
    Failed,
}

impl AuditPartFinality {
    fn from_lnd_resolution(res: Option<HtlcFinalResolution>) -> Self {
        match res {
            None => Self::NotFinal,
            Some(HtlcFinalResolution {
                settled: true,
                offchain: true,
            }) => Self::FinalOffchain,
            Some(HtlcFinalResolution {
                settled: true,
                offchain: false,
            }) => Self::SettledOnChain,
            Some(HtlcFinalResolution { settled: false, .. }) => Self::Failed,
        }
    }
}

/// One settled HTLC part of a custodial invoice observed on lnd.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditInvoicePart {
    pub amount_msat: i64,
    pub finality: AuditPartFinality,
}

/// A custodial invoice observed in lnd's `ListInvoices`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLndInvoice {
    pub payment_hash: String,
    pub wallet_pubkey: String,
    pub state: LndInvoiceState,
    /// Settled HTLC parts with their finality judgement (populated when `state == Settled`).
    pub settled_parts: Vec<AuditInvoicePart>,
}

/// One payment observed in lnd's `ListPayments` (including incomplete payments).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLndPayment {
    pub payment_hash: String,
    pub status: ObservedLndPaymentStatus,
    pub amount_msat: i64,
    /// Last hop's public key from a succeeded or in-flight attempt's route, if any.
    pub destination_pubkey: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditDbUser {
    pub pubkey: String,
    pub alias: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditDbPayment {
    pub pubkey: String,
    pub payment_hash: String,
    pub state: BoxPaymentState,
    pub credited_msat: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditDbWithdrawal {
    pub pubkey: String,
    pub payment_hash: String,
    pub state: BoxWithdrawalState,
    pub amount_msat: i64,
}

/// Plain-data input to [`build_audit_report`], separated from lnd and SQLite I/O.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditInput {
    pub lnd_pubkey: String,
    pub database_path: String,
    pub audited_at: String,
    pub total_lnd_invoices_read: u64,
    pub lnd_invoices: Vec<AuditLndInvoice>,
    pub lnd_payments: Vec<AuditLndPayment>,
    pub db_users: Vec<AuditDbUser>,
    pub db_payments: Vec<AuditDbPayment>,
    pub db_withdrawals: Vec<AuditDbWithdrawal>,
}

/// Per-wallet summary line in [`AuditReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletAuditRow {
    pub pubkey: String,
    pub alias: Option<String>,
    pub received_final_msat: i64,
    pub received_not_final_msat: i64,
    pub received_needs_review_msat: i64,
    pub paid_out_msat: i64,
    pub in_flight_msat: i64,
    pub owed_by_lnd_msat: i64,
    pub db_balance_msat: i64,
    pub difference_msat: i64,
}

impl WalletAuditRow {
    pub const fn needs_person(&self) -> bool {
        self.difference_msat != 0
            || self.received_not_final_msat != 0
            || self.received_needs_review_msat != 0
            || self.in_flight_msat != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditMismatchKind {
    SettledInvoiceMissingDbRow,
    SettledInvoiceNotCredited,
    SettledInvoiceAmountMismatch,
    SettledInvoiceWalletMismatch,
    SettledInvoiceNotFinal,
    SettledInvoiceNeedsReview,
    SettledInvoiceZeroParts,
    CreditedPaymentMissingOrUnsettledInLnd,
    UnfinishedPaymentMissingOrUnsettledInLnd,
    LndPaymentMissingWithdrawalRow,
    PaidWithdrawalMissingOrNotSucceededInLnd,
    PaidWithdrawalAmountMismatch,
    PaidWithdrawalDestinationMismatch,
    FailedOrReservedWithdrawalActiveOrPaidInLnd,
    WithdrawalInProgress,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditMismatch {
    pub payment_hash: String,
    pub kind: AuditMismatchKind,
    pub details: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditReport {
    pub lnd_pubkey: String,
    pub database_path: String,
    pub audited_at: String,
    pub total_lnd_invoices_read: u64,
    pub custodial_invoices_count: usize,
    pub settled_custodial_invoices_count: usize,
    pub lnd_payments_count: usize,
    pub db_users_count: usize,
    pub db_payments_count: usize,
    pub db_withdrawals_count: usize,
    pub wallets: Vec<WalletAuditRow>,
    pub mismatches: Vec<AuditMismatch>,
}

impl AuditReport {
    /// Returns true if any discrepancy, non-zero balance difference, non-final or review
    /// received amount, or in-flight payment requires a person to inspect it.
    pub fn needs_person(&self) -> bool {
        !self.mismatches.is_empty() || self.wallets.iter().any(WalletAuditRow::needs_person)
    }

    /// Exit code corresponding to this report (`0` when clean, `2` when something needs a
    /// person).
    pub fn exit_code(&self) -> u8 {
        if self.needs_person() {
            EXIT_CODE_NEEDS_PERSON
        } else {
            EXIT_CODE_OK
        }
    }

    /// Formats the report as stable plain text. Never includes preimages, macaroons, or
    /// payment secrets.
    pub fn format_plain_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "Lightning Box custodial audit");
        let _ = writeln!(out, "lnd_pubkey: {}", self.lnd_pubkey);
        let _ = writeln!(out, "database: {}", self.database_path);
        let _ = writeln!(out, "time: {}", self.audited_at);
        let _ = writeln!(
            out,
            "counts: lnd_invoices={} (custodial={}, settled_custodial={}), lnd_payments={}, db_users={}, db_payments={}, db_withdrawals={}",
            self.total_lnd_invoices_read,
            self.custodial_invoices_count,
            self.settled_custodial_invoices_count,
            self.lnd_payments_count,
            self.db_users_count,
            self.db_payments_count,
            self.db_withdrawals_count,
        );
        let _ = writeln!(out);

        let _ = writeln!(out, "Wallets ({}):", self.wallets.len());
        if self.wallets.is_empty() {
            let _ = writeln!(out, "  (none)");
        } else {
            for w in &self.wallets {
                let alias = w.alias.as_deref().unwrap_or("not in database");
                let _ = writeln!(out, "  {}", w.pubkey);
                let _ = writeln!(out, "    alias: {alias}");
                let _ = writeln!(out, "    received_final_msat: {}", w.received_final_msat);
                let _ = writeln!(
                    out,
                    "    received_not_final_msat: {}",
                    w.received_not_final_msat
                );
                let _ = writeln!(
                    out,
                    "    received_needs_review_msat: {}",
                    w.received_needs_review_msat
                );
                let _ = writeln!(out, "    paid_out_msat: {}", w.paid_out_msat);
                let _ = writeln!(out, "    in_flight_msat: {}", w.in_flight_msat);
                let _ = writeln!(out, "    owed_by_lnd_msat: {}", w.owed_by_lnd_msat);
                let _ = writeln!(out, "    db_balance_msat: {}", w.db_balance_msat);
                let _ = writeln!(
                    out,
                    "    difference_msat: {} (owed_by_lnd - db_balance)",
                    w.difference_msat
                );
            }
        }
        let _ = writeln!(out);

        let _ = writeln!(out, "Mismatches ({}):", self.mismatches.len());
        if self.mismatches.is_empty() {
            let _ = writeln!(out, "  (none)");
        } else {
            for m in &self.mismatches {
                let _ = writeln!(out, "  - {}: {}", m.payment_hash, m.details);
            }
        }
        let _ = writeln!(out);

        if self.needs_person() {
            let wallet_issues = self.wallets.iter().filter(|w| w.needs_person()).count();
            let _ = writeln!(
                out,
                "Result: NEEDS_PERSON ({} mismatch(es), {} wallet(s) needing attention)",
                self.mismatches.len(),
                wallet_issues,
            );
        } else {
            let _ = writeln!(out, "Result: OK (nothing needs a person)");
        }

        out
    }
}

#[derive(Default)]
struct WalletAccumulator {
    alias: Option<String>,
    received_final_msat: i64,
    received_not_final_msat: i64,
    received_needs_review_msat: i64,
    paid_out_msat: i64,
    in_flight_msat: i64,
    db_credited_msat: i64,
    db_withdrawn_msat: i64,
}

fn checked_add_non_negative(
    acc: &mut i64,
    amount: i64,
    ctx: &'static str,
) -> Result<(), AuditError> {
    if amount < 0 {
        return Err(AuditError::InvalidData(format!(
            "negative amount {amount} while computing {ctx}"
        )));
    }
    *acc = acc.checked_add(amount).ok_or(AuditError::Overflow(ctx))?;
    Ok(())
}

fn lnd_invoice_state_str(state: LndInvoiceState) -> &'static str {
    match state {
        LndInvoiceState::Open => "open",
        LndInvoiceState::Accepted => "accepted",
        LndInvoiceState::Settled => "settled",
        LndInvoiceState::Cancelled => "cancelled",
    }
}

fn lnd_payment_status_str(status: ObservedLndPaymentStatus) -> &'static str {
    match status {
        ObservedLndPaymentStatus::Initiated => "initiated",
        ObservedLndPaymentStatus::InFlight => "in_flight",
        ObservedLndPaymentStatus::Succeeded => "succeeded",
        ObservedLndPaymentStatus::Failed => "failed",
        ObservedLndPaymentStatus::Other => "unknown",
    }
}

fn is_active_or_succeeded_lnd_payment(status: ObservedLndPaymentStatus) -> bool {
    matches!(
        status,
        ObservedLndPaymentStatus::Succeeded
            | ObservedLndPaymentStatus::InFlight
            | ObservedLndPaymentStatus::Initiated
            | ObservedLndPaymentStatus::Other
    )
}

/// Pure comparison of lnd's custodial invoice and payment records against the database's
/// Lightning Box tables.
pub fn build_audit_report(input: &AuditInput) -> Result<AuditReport, AuditError> {
    let mut db_users: BTreeMap<&str, &AuditDbUser> = BTreeMap::new();
    for user in &input.db_users {
        if db_users.insert(user.pubkey.as_str(), user).is_some() {
            return Err(AuditError::InvalidData(format!(
                "duplicate box_user pubkey {}",
                user.pubkey
            )));
        }
    }

    let mut lnd_invoices: BTreeMap<&str, &AuditLndInvoice> = BTreeMap::new();
    let mut settled_custodial_invoices_count = 0usize;
    for inv in &input.lnd_invoices {
        if lnd_invoices
            .insert(inv.payment_hash.as_str(), inv)
            .is_some()
        {
            return Err(AuditError::InvalidData(format!(
                "duplicate lnd invoice payment_hash {}",
                inv.payment_hash
            )));
        }
        if inv.state == LndInvoiceState::Settled {
            settled_custodial_invoices_count += 1;
        }
    }

    let mut db_payments: BTreeMap<&str, &AuditDbPayment> = BTreeMap::new();
    for pay in &input.db_payments {
        if db_payments.insert(pay.payment_hash.as_str(), pay).is_some() {
            return Err(AuditError::InvalidData(format!(
                "duplicate box_payment payment_hash {}",
                pay.payment_hash
            )));
        }
    }

    let mut lnd_payments: BTreeMap<&str, &AuditLndPayment> = BTreeMap::new();
    for pay in &input.lnd_payments {
        if pay.amount_msat < 0 {
            return Err(AuditError::InvalidData(format!(
                "negative lnd payment amount {} on {}",
                pay.amount_msat, pay.payment_hash
            )));
        }
        if lnd_payments
            .insert(pay.payment_hash.as_str(), pay)
            .is_some()
        {
            return Err(AuditError::InvalidData(format!(
                "duplicate lnd payment payment_hash {}",
                pay.payment_hash
            )));
        }
    }

    let mut db_withdrawals: BTreeMap<&str, &AuditDbWithdrawal> = BTreeMap::new();
    for w in &input.db_withdrawals {
        if w.amount_msat <= 0 {
            return Err(AuditError::InvalidData(format!(
                "non-positive box_withdrawal amount {} on {}",
                w.amount_msat, w.payment_hash
            )));
        }
        if db_withdrawals.insert(w.payment_hash.as_str(), w).is_some() {
            return Err(AuditError::InvalidData(format!(
                "duplicate box_withdrawal payment_hash {}",
                w.payment_hash
            )));
        }
    }

    // Wallet key universe: every key appearing in a custodial invoice memo, in the database,
    // or as the destination of an lnd payment whose hash is a withdrawal's.
    let mut wallet_keys: BTreeSet<String> = BTreeSet::new();
    for user in &input.db_users {
        wallet_keys.insert(user.pubkey.clone());
    }
    for pay in &input.db_payments {
        wallet_keys.insert(pay.pubkey.clone());
    }
    for w in &input.db_withdrawals {
        wallet_keys.insert(w.pubkey.clone());
        if let Some(lnd_pay) = lnd_payments.get(w.payment_hash.as_str())
            && let Some(dest) = &lnd_pay.destination_pubkey
        {
            wallet_keys.insert(dest.clone());
        }
    }
    for inv in &input.lnd_invoices {
        wallet_keys.insert(inv.wallet_pubkey.clone());
    }

    let mut wallets: BTreeMap<String, WalletAccumulator> = wallet_keys
        .iter()
        .map(|pk| {
            let alias = db_users.get(pk.as_str()).map(|u| u.alias.clone());
            (
                pk.clone(),
                WalletAccumulator {
                    alias,
                    ..WalletAccumulator::default()
                },
            )
        })
        .collect();

    let mut mismatches = Vec::new();

    // 1. Compare settled custodial invoices in lnd against box_payment rows.
    for inv in lnd_invoices.values() {
        if inv.state != LndInvoiceState::Settled {
            continue;
        }
        let mut final_msat: i64 = 0;
        let mut not_final_msat: i64 = 0;
        let mut needs_review_msat: i64 = 0;
        let mut onchain_msat: i64 = 0;
        let mut failed_msat: i64 = 0;

        for part in &inv.settled_parts {
            match part.finality {
                AuditPartFinality::FinalOffchain => {
                    checked_add_non_negative(
                        &mut final_msat,
                        part.amount_msat,
                        "invoice final_msat",
                    )?;
                }
                AuditPartFinality::NotFinal => {
                    checked_add_non_negative(
                        &mut not_final_msat,
                        part.amount_msat,
                        "invoice not_final_msat",
                    )?;
                }
                AuditPartFinality::SettledOnChain => {
                    checked_add_non_negative(
                        &mut onchain_msat,
                        part.amount_msat,
                        "invoice onchain_msat",
                    )?;
                    checked_add_non_negative(
                        &mut needs_review_msat,
                        part.amount_msat,
                        "invoice needs_review_msat",
                    )?;
                }
                AuditPartFinality::Failed => {
                    checked_add_non_negative(
                        &mut failed_msat,
                        part.amount_msat,
                        "invoice failed_msat",
                    )?;
                    checked_add_non_negative(
                        &mut needs_review_msat,
                        part.amount_msat,
                        "invoice needs_review_msat",
                    )?;
                }
            }
        }

        if let Some(acc) = wallets.get_mut(&inv.wallet_pubkey) {
            checked_add_non_negative(
                &mut acc.received_final_msat,
                final_msat,
                "wallet received_final_msat",
            )?;
            checked_add_non_negative(
                &mut acc.received_not_final_msat,
                not_final_msat,
                "wallet received_not_final_msat",
            )?;
            checked_add_non_negative(
                &mut acc.received_needs_review_msat,
                needs_review_msat,
                "wallet received_needs_review_msat",
            )?;
        }

        match db_payments.get(inv.payment_hash.as_str()) {
            None => {
                mismatches.push(AuditMismatch {
                    payment_hash: inv.payment_hash.clone(),
                    kind: AuditMismatchKind::SettledInvoiceMissingDbRow,
                    details: format!(
                        "settled custodial invoice for wallet {} has no payment row in database (final_msat={final_msat}, not_final_msat={not_final_msat}, needs_review_msat={needs_review_msat}, settled_parts={})",
                        inv.wallet_pubkey,
                        inv.settled_parts.len(),
                    ),
                });
            }
            Some(db_pay) => {
                if db_pay.pubkey != inv.wallet_pubkey {
                    mismatches.push(AuditMismatch {
                        payment_hash: inv.payment_hash.clone(),
                        kind: AuditMismatchKind::SettledInvoiceWalletMismatch,
                        details: format!(
                            "settled custodial invoice memo names wallet {} but database payment row belongs to {}",
                            inv.wallet_pubkey, db_pay.pubkey,
                        ),
                    });
                }
                if inv.settled_parts.is_empty() {
                    mismatches.push(AuditMismatch {
                        payment_hash: inv.payment_hash.clone(),
                        kind: AuditMismatchKind::SettledInvoiceZeroParts,
                        details: format!(
                            "settled custodial invoice for wallet {} has zero settled HTLC parts (db_state={})",
                            inv.wallet_pubkey, db_pay.state,
                        ),
                    });
                } else if needs_review_msat > 0 {
                    let credited_desc = match db_pay.credited_msat {
                        Some(v) => format!(", credited_msat={v}"),
                        None => String::new(),
                    };
                    mismatches.push(AuditMismatch {
                        payment_hash: inv.payment_hash.clone(),
                        kind: AuditMismatchKind::SettledInvoiceNeedsReview,
                        details: format!(
                            "settled custodial invoice for wallet {} has parts needing review (final_msat={final_msat}, not_final_msat={not_final_msat}, onchain_msat={onchain_msat}, lost_msat={failed_msat}; db_state={}{credited_desc})",
                            inv.wallet_pubkey, db_pay.state,
                        ),
                    });
                } else if not_final_msat > 0 {
                    mismatches.push(AuditMismatch {
                        payment_hash: inv.payment_hash.clone(),
                        kind: AuditMismatchKind::SettledInvoiceNotFinal,
                        details: format!(
                            "settled custodial invoice for wallet {} has parts not yet final (final_msat={final_msat}, not_final_msat={not_final_msat}; db_state={})",
                            inv.wallet_pubkey, db_pay.state,
                        ),
                    });
                } else if db_pay.state != BoxPaymentState::Credited {
                    mismatches.push(AuditMismatch {
                        payment_hash: inv.payment_hash.clone(),
                        kind: AuditMismatchKind::SettledInvoiceNotCredited,
                        details: format!(
                            "settled custodial invoice for wallet {} (final_msat={final_msat}) has database payment row in state {}, not credited",
                            inv.wallet_pubkey, db_pay.state,
                        ),
                    });
                } else if db_pay.credited_msat != Some(final_msat) {
                    mismatches.push(AuditMismatch {
                        payment_hash: inv.payment_hash.clone(),
                        kind: AuditMismatchKind::SettledInvoiceAmountMismatch,
                        details: format!(
                            "settled custodial invoice for wallet {} has final_msat={final_msat} in lnd but credited_msat={:?} in database",
                            inv.wallet_pubkey, db_pay.credited_msat,
                        ),
                    });
                }
            }
        }
    }

    // 2. Check database payment rows against lnd's custodial invoices and sum credited balances.
    for db_pay in db_payments.values() {
        match db_pay.state {
            BoxPaymentState::Credited => {
                let Some(credited) = db_pay.credited_msat else {
                    return Err(AuditError::InvalidData(format!(
                        "credited box_payment {} is missing credited_msat",
                        db_pay.payment_hash
                    )));
                };
                if let Some(acc) = wallets.get_mut(&db_pay.pubkey) {
                    checked_add_non_negative(
                        &mut acc.db_credited_msat,
                        credited,
                        "wallet db_credited_msat",
                    )?;
                }
                match lnd_invoices.get(db_pay.payment_hash.as_str()) {
                    None => {
                        mismatches.push(AuditMismatch {
                            payment_hash: db_pay.payment_hash.clone(),
                            kind: AuditMismatchKind::CreditedPaymentMissingOrUnsettledInLnd,
                            details: format!(
                                "credited payment row (credited_msat={credited}, wallet={}) has no custodial invoice in lnd",
                                db_pay.pubkey,
                            ),
                        });
                    }
                    Some(inv) if inv.state != LndInvoiceState::Settled => {
                        mismatches.push(AuditMismatch {
                            payment_hash: db_pay.payment_hash.clone(),
                            kind: AuditMismatchKind::CreditedPaymentMissingOrUnsettledInLnd,
                            details: format!(
                                "credited payment row (credited_msat={credited}, wallet={}) has custodial invoice in lnd in state {}, not settled",
                                db_pay.pubkey,
                                lnd_invoice_state_str(inv.state),
                            ),
                        });
                    }
                    Some(_) => {}
                }
            }
            BoxPaymentState::Settled | BoxPaymentState::Review => {
                match lnd_invoices.get(db_pay.payment_hash.as_str()) {
                    None => {
                        mismatches.push(AuditMismatch {
                            payment_hash: db_pay.payment_hash.clone(),
                            kind: AuditMismatchKind::UnfinishedPaymentMissingOrUnsettledInLnd,
                            details: format!(
                                "{} payment row (wallet={}) has no custodial invoice in lnd",
                                db_pay.state, db_pay.pubkey,
                            ),
                        });
                    }
                    Some(inv) if inv.state != LndInvoiceState::Settled => {
                        mismatches.push(AuditMismatch {
                            payment_hash: db_pay.payment_hash.clone(),
                            kind: AuditMismatchKind::UnfinishedPaymentMissingOrUnsettledInLnd,
                            details: format!(
                                "{} payment row (wallet={}) has custodial invoice in lnd in state {}, not settled",
                                db_pay.state,
                                db_pay.pubkey,
                                lnd_invoice_state_str(inv.state),
                            ),
                        });
                    }
                    Some(_) => {}
                }
            }
            BoxPaymentState::Unpaid | BoxPaymentState::Expired => {}
        }
    }

    // 3. Account for lnd outgoing payments to wallet keys and flag those without withdrawal rows.
    for pay in lnd_payments.values() {
        let dest_in_wallets = pay
            .destination_pubkey
            .as_deref()
            .filter(|pk| wallet_keys.contains(*pk));
        let target_wallet = dest_in_wallets.or_else(|| {
            if pay.destination_pubkey.is_none() {
                db_withdrawals
                    .get(pay.payment_hash.as_str())
                    .map(|w| w.pubkey.as_str())
            } else {
                None
            }
        });

        if let Some(wallet_pk) = target_wallet
            && let Some(acc) = wallets.get_mut(wallet_pk)
        {
            match pay.status {
                ObservedLndPaymentStatus::Succeeded => {
                    checked_add_non_negative(
                        &mut acc.paid_out_msat,
                        pay.amount_msat,
                        "wallet paid_out_msat",
                    )?;
                }
                ObservedLndPaymentStatus::InFlight | ObservedLndPaymentStatus::Initiated => {
                    checked_add_non_negative(
                        &mut acc.in_flight_msat,
                        pay.amount_msat,
                        "wallet in_flight_msat",
                    )?;
                }
                ObservedLndPaymentStatus::Failed | ObservedLndPaymentStatus::Other => {}
            }
        }

        if !db_withdrawals.contains_key(pay.payment_hash.as_str())
            && is_active_or_succeeded_lnd_payment(pay.status)
            && let Some(dest) = dest_in_wallets
        {
            mismatches.push(AuditMismatch {
                payment_hash: pay.payment_hash.clone(),
                kind: AuditMismatchKind::LndPaymentMissingWithdrawalRow,
                details: format!(
                    "{} lnd payment of {} msat to wallet {} matches no withdrawal row (a withdrawal made after the backup, or a payment made by hand)",
                    lnd_payment_status_str(pay.status),
                    pay.amount_msat,
                    dest,
                ),
            });
        }
    }

    // 4. Check database withdrawal rows against lnd's payment list and sum committed withdrawals.
    for w in db_withdrawals.values() {
        if matches!(
            w.state,
            BoxWithdrawalState::Reserved
                | BoxWithdrawalState::Sent
                | BoxWithdrawalState::Unknown
                | BoxWithdrawalState::Paid
        ) && let Some(acc) = wallets.get_mut(&w.pubkey)
        {
            checked_add_non_negative(
                &mut acc.db_withdrawn_msat,
                w.amount_msat,
                "wallet db_withdrawn_msat",
            )?;
        }

        let lnd_pay = lnd_payments.get(w.payment_hash.as_str()).copied();
        match w.state {
            BoxWithdrawalState::Paid => {
                match lnd_pay {
                    None => {
                        mismatches.push(AuditMismatch {
                            payment_hash: w.payment_hash.clone(),
                            kind: AuditMismatchKind::PaidWithdrawalMissingOrNotSucceededInLnd,
                            details: format!(
                                "paid withdrawal row ({} msat for wallet {}) has no payment in lnd",
                                w.amount_msat, w.pubkey,
                            ),
                        });
                    }
                    Some(p) if p.status != ObservedLndPaymentStatus::Succeeded => {
                        mismatches.push(AuditMismatch {
                        payment_hash: w.payment_hash.clone(),
                        kind: AuditMismatchKind::PaidWithdrawalMissingOrNotSucceededInLnd,
                        details: format!(
                            "paid withdrawal row ({} msat for wallet {}) has lnd payment in state {}, not succeeded",
                            w.amount_msat,
                            w.pubkey,
                            lnd_payment_status_str(p.status),
                        ),
                    });
                    }
                    Some(p) => {
                        if p.amount_msat != w.amount_msat {
                            mismatches.push(AuditMismatch {
                            payment_hash: w.payment_hash.clone(),
                            kind: AuditMismatchKind::PaidWithdrawalAmountMismatch,
                            details: format!(
                                "paid withdrawal row ({} msat for wallet {}) differs from succeeded lnd payment amount ({} msat)",
                                w.amount_msat, w.pubkey, p.amount_msat,
                            ),
                        });
                        }
                        if p.destination_pubkey.as_deref() != Some(w.pubkey.as_str()) {
                            mismatches.push(AuditMismatch {
                            payment_hash: w.payment_hash.clone(),
                            kind: AuditMismatchKind::PaidWithdrawalDestinationMismatch,
                            details: format!(
                                "paid withdrawal row for wallet {} has succeeded lnd payment to {}",
                                w.pubkey,
                                p.destination_pubkey.as_deref().unwrap_or("unknown destination"),
                            ),
                        });
                        }
                    }
                }
            }
            BoxWithdrawalState::Failed | BoxWithdrawalState::Reserved => {
                if let Some(p) = lnd_pay
                    && is_active_or_succeeded_lnd_payment(p.status)
                {
                    mismatches.push(AuditMismatch {
                        payment_hash: w.payment_hash.clone(),
                        kind: AuditMismatchKind::FailedOrReservedWithdrawalActiveOrPaidInLnd,
                        details: format!(
                            "{} withdrawal row ({} msat for wallet {}) has {} lnd payment ({} msat)",
                            w.state,
                            w.amount_msat,
                            w.pubkey,
                            lnd_payment_status_str(p.status),
                            p.amount_msat,
                        ),
                    });
                }
            }
            BoxWithdrawalState::Sent | BoxWithdrawalState::Unknown => {
                let lnd_desc = match lnd_pay {
                    None => "no payment in lnd".to_string(),
                    Some(p) => format!(
                        "lnd payment {} ({} msat, destination={})",
                        lnd_payment_status_str(p.status),
                        p.amount_msat,
                        p.destination_pubkey.as_deref().unwrap_or("unknown"),
                    ),
                };
                mismatches.push(AuditMismatch {
                    payment_hash: w.payment_hash.clone(),
                    kind: AuditMismatchKind::WithdrawalInProgress,
                    details: format!(
                        "{} withdrawal row ({} msat for wallet {}): {lnd_desc}",
                        w.state, w.amount_msat, w.pubkey,
                    ),
                });
            }
        }
    }

    // 5. Compute per-wallet owed amounts, DB balances, and differences.
    let mut wallet_rows = Vec::with_capacity(wallets.len());
    for (pubkey, acc) in wallets {
        let owed_by_lnd_msat = acc
            .received_final_msat
            .checked_sub(acc.paid_out_msat)
            .ok_or(AuditError::Overflow("wallet owed_by_lnd_msat"))?;
        let db_balance_msat = acc
            .db_credited_msat
            .checked_sub(acc.db_withdrawn_msat)
            .ok_or(AuditError::Overflow("wallet db_balance_msat"))?;
        if db_balance_msat < 0 {
            return Err(AuditError::InvalidData(format!(
                "negative database balance ({db_balance_msat} msat) for wallet {pubkey}"
            )));
        }
        let difference_msat = owed_by_lnd_msat
            .checked_sub(db_balance_msat)
            .ok_or(AuditError::Overflow("wallet difference_msat"))?;

        wallet_rows.push(WalletAuditRow {
            pubkey,
            alias: acc.alias,
            received_final_msat: acc.received_final_msat,
            received_not_final_msat: acc.received_not_final_msat,
            received_needs_review_msat: acc.received_needs_review_msat,
            paid_out_msat: acc.paid_out_msat,
            in_flight_msat: acc.in_flight_msat,
            owed_by_lnd_msat,
            db_balance_msat,
            difference_msat,
        });
    }

    Ok(AuditReport {
        lnd_pubkey: input.lnd_pubkey.clone(),
        database_path: input.database_path.clone(),
        audited_at: input.audited_at.clone(),
        total_lnd_invoices_read: input.total_lnd_invoices_read,
        custodial_invoices_count: input.lnd_invoices.len(),
        settled_custodial_invoices_count,
        lnd_payments_count: input.lnd_payments.len(),
        db_users_count: input.db_users.len(),
        db_payments_count: input.db_payments.len(),
        db_withdrawals_count: input.db_withdrawals.len(),
        wallets: wallet_rows,
        mismatches,
    })
}

struct DbAuditSnapshot {
    users: Vec<AuditDbUser>,
    payments: Vec<AuditDbPayment>,
    withdrawals: Vec<AuditDbWithdrawal>,
}

fn read_db_snapshot(db_path: &Path) -> Result<DbAuditSnapshot, AuditError> {
    let mut conn = Db::open_read_only(db_path)?;
    // Single deferred read transaction gives a consistent point-in-time snapshot even when
    // auditing a live database alongside a running Dunder.
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .map_err(DbError::from)?;

    let mut id_to_pubkey: BTreeMap<i64, String> = BTreeMap::new();
    let mut users = Vec::new();
    {
        let mut stmt = tx
            .prepare("SELECT id, alias, pubkey FROM box_user ORDER BY id ASC")
            .map_err(DbError::from)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(DbError::from)?;
        for row in rows {
            let (id, alias, pubkey) = row.map_err(DbError::from)?;
            id_to_pubkey.insert(id, pubkey.clone());
            users.push(AuditDbUser { pubkey, alias });
        }
    }

    let mut payments = Vec::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT id, user_id, payment_hash, state, credited_msat
                 FROM box_payment
                 ORDER BY id ASC",
            )
            .map_err(DbError::from)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            })
            .map_err(DbError::from)?;
        for row in rows {
            let (id, user_id, payment_hash, state_str, credited_msat) =
                row.map_err(DbError::from)?;
            let pubkey = id_to_pubkey.get(&user_id).cloned().ok_or_else(|| {
                AuditError::InvalidData(format!(
                    "box_payment {id} references unknown box_user id {user_id}"
                ))
            })?;
            let state = BoxPaymentState::parse(&state_str).ok_or_else(|| {
                AuditError::InvalidData(format!(
                    "unknown box_payment.state {state_str:?} on payment {id}"
                ))
            })?;
            payments.push(AuditDbPayment {
                pubkey,
                payment_hash,
                state,
                credited_msat,
            });
        }
    }

    let mut withdrawals = Vec::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT id, user_id, payment_hash, state, amount_msat
                 FROM box_withdrawal
                 ORDER BY id ASC",
            )
            .map_err(DbError::from)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(DbError::from)?;
        for row in rows {
            let (id, user_id, payment_hash, state_str, amount_msat) = row.map_err(DbError::from)?;
            let pubkey = id_to_pubkey.get(&user_id).cloned().ok_or_else(|| {
                AuditError::InvalidData(format!(
                    "box_withdrawal {id} references unknown box_user id {user_id}"
                ))
            })?;
            let state = BoxWithdrawalState::parse(&state_str).ok_or_else(|| {
                AuditError::InvalidData(format!(
                    "unknown box_withdrawal.state {state_str:?} on withdrawal {id}"
                ))
            })?;
            withdrawals.push(AuditDbWithdrawal {
                pubkey,
                payment_hash,
                state,
                amount_msat,
            });
        }
    }

    drop(tx);
    Ok(DbAuditSnapshot {
        users,
        payments,
        withdrawals,
    })
}

/// Runs the read-only Lightning Box custodial audit against SQLite and lnd.
///
/// Writes nothing to the database or lnd. Fails if any lnd page or HTLC resolution lookup
/// fails so a partial report is never printed as whole.
pub async fn run_audit(
    config: &Config,
    database_override: Option<&Path>,
    macaroon_override: Option<&Path>,
) -> Result<AuditReport, AuditError> {
    let db_path: PathBuf = database_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(&config.database_path));
    let db_path_display = db_path.display().to_string();

    let db_path_for_task = db_path.clone();
    let db_snapshot = tokio::task::spawn_blocking(move || read_db_snapshot(&db_path_for_task))
        .await
        .map_err(AuditError::TaskJoin)??;

    let lnd = Lnd::connect_with_macaroon(&config.lnd, macaroon_override).await?;
    let node_info = lnd.get_info().await?;
    if !node_info.store_final_htlc_resolutions {
        return Err(AuditError::Lnd(
            LndError::StoreFinalHtlcResolutionsDisabled {
                details: "GetInfo reported store_final_htlc_resolutions=false".to_string(),
            },
        ));
    }

    let raw_invoices = lnd
        .list_all_invoices_for_audit(|memo| parse_custodial_invoice_memo(memo).is_some())
        .await?;

    let mut lnd_invoices = Vec::with_capacity(raw_invoices.custodial_invoices.len());
    for raw in raw_invoices.custodial_invoices {
        let Some(wallet_pubkey) = parse_custodial_invoice_memo(&raw.memo) else {
            continue;
        };
        let mut settled_parts = Vec::with_capacity(raw.settled_htlcs.len());
        if raw.state == LndInvoiceState::Settled {
            for htlc in &raw.settled_htlcs {
                let res = lnd
                    .lookup_htlc_resolution(htlc.chan_id, htlc.htlc_index)
                    .await?;
                settled_parts.push(AuditInvoicePart {
                    amount_msat: htlc.amount_msat,
                    finality: AuditPartFinality::from_lnd_resolution(res),
                });
            }
        }
        lnd_invoices.push(AuditLndInvoice {
            payment_hash: raw.payment_hash,
            wallet_pubkey: wallet_pubkey.to_string(),
            state: raw.state,
            settled_parts,
        });
    }

    let raw_payments = lnd.list_all_payments_for_audit().await?;
    let lnd_payments: Vec<AuditLndPayment> = raw_payments
        .into_iter()
        .map(|p| AuditLndPayment {
            payment_hash: p.payment_hash,
            status: p.status,
            amount_msat: p.value_msat,
            destination_pubkey: p.destination_pubkey,
        })
        .collect();

    let (secs, millis) = time::unix_now_secs_and_millis();
    let audited_at = time::format_rfc3339_utc(secs, millis);

    let input = AuditInput {
        lnd_pubkey: node_info.identity_pubkey,
        database_path: db_path_display,
        audited_at,
        total_lnd_invoices_read: raw_invoices.total_invoices_read,
        lnd_invoices,
        lnd_payments,
        db_users: db_snapshot.users,
        db_payments: db_snapshot.payments,
        db_withdrawals: db_snapshot.withdrawals,
    };

    build_audit_report(&input)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pubkey(tag: char) -> String {
        format!("02{}", tag.to_string().repeat(64))
    }

    fn hash(tag: char) -> String {
        tag.to_string().repeat(64)
    }

    fn base_input() -> AuditInput {
        AuditInput {
            lnd_pubkey: pubkey('0'),
            database_path: "/tmp/copy.db".to_string(),
            audited_at: "2026-01-01T00:00:00.000Z".to_string(),
            total_lnd_invoices_read: 0,
            ..AuditInput::default()
        }
    }

    #[test]
    fn parses_only_exact_custodial_invoice_memos() {
        let valid_pk = format!("02{}", "a1".repeat(32));
        let valid_memo = format!("lightning-box {valid_pk}");
        assert_eq!(
            parse_custodial_invoice_memo(&valid_memo),
            Some(valid_pk.as_str())
        );

        let uppercase_pk = format!("02{}", "A1".repeat(32));
        let bad_cases = [
            String::new(),
            "lightning-box".to_string(),
            "lightning-box ".to_string(),
            format!("lightning-box  {valid_pk}"),
            format!(" lightning-box {valid_pk}"),
            format!("lightning-box {valid_pk} "),
            format!("lightning-box {valid_pk}\n"),
            format!("lightning-box {valid_pk} extra"),
            format!("lightning-box {uppercase_pk}"),
            format!("lightning-box {}", &valid_pk[..65]),
            format!("lightning-box {valid_pk}0"),
            format!("Lightning-box {valid_pk}"),
            format!("dunder-payout:{valid_pk}"),
            format!("lightning-box 02{}", "g".repeat(64)),
        ];
        for bad in &bad_cases {
            assert_eq!(
                parse_custodial_invoice_memo(bad),
                None,
                "memo should have been rejected: {bad:?}"
            );
        }
    }

    #[test]
    fn comparison_logic_table() {
        let alice = pubkey('a');
        let bob = pubkey('b');
        let unrelated = pubkey('f');

        enum Expectation {
            Ok {
                needs_person: bool,
                expected_wallets: Vec<WalletAuditRow>,
                expected_mismatch_kinds: Vec<AuditMismatchKind>,
            },
            Overflow,
        }

        let cases: Vec<(&str, AuditInput, Expectation)> = vec![
            // 1. Clean case: credited payment + paid withdrawal + expired/unpaid invoices +
            //    failed withdrawal + unrelated lnd payment to non-wallet node.
            (
                "clean case",
                AuditInput {
                    total_lnd_invoices_read: 5,
                    db_users: vec![AuditDbUser {
                        pubkey: alice.clone(),
                        alias: "alice1".to_string(),
                    }],
                    lnd_invoices: vec![
                        AuditLndInvoice {
                            payment_hash: hash('1'),
                            wallet_pubkey: alice.clone(),
                            state: LndInvoiceState::Settled,
                            settled_parts: vec![
                                AuditInvoicePart {
                                    amount_msat: 12_000,
                                    finality: AuditPartFinality::FinalOffchain,
                                },
                                AuditInvoicePart {
                                    amount_msat: 18_000,
                                    finality: AuditPartFinality::FinalOffchain,
                                },
                            ],
                        },
                        AuditLndInvoice {
                            payment_hash: hash('2'),
                            wallet_pubkey: alice.clone(),
                            state: LndInvoiceState::Open,
                            settled_parts: vec![],
                        },
                    ],
                    db_payments: vec![
                        AuditDbPayment {
                            pubkey: alice.clone(),
                            payment_hash: hash('1'),
                            state: BoxPaymentState::Credited,
                            credited_msat: Some(30_000),
                        },
                        AuditDbPayment {
                            pubkey: alice.clone(),
                            payment_hash: hash('2'),
                            state: BoxPaymentState::Unpaid,
                            credited_msat: None,
                        },
                        AuditDbPayment {
                            pubkey: alice.clone(),
                            payment_hash: hash('3'),
                            state: BoxPaymentState::Expired,
                            credited_msat: None,
                        },
                    ],
                    lnd_payments: vec![
                        AuditLndPayment {
                            payment_hash: hash('4'),
                            status: ObservedLndPaymentStatus::Succeeded,
                            amount_msat: 20_000,
                            destination_pubkey: Some(alice.clone()),
                        },
                        AuditLndPayment {
                            payment_hash: hash('5'),
                            status: ObservedLndPaymentStatus::Failed,
                            amount_msat: 5_000,
                            destination_pubkey: Some(alice.clone()),
                        },
                        // Unrelated payment to a non-wallet pubkey must be ignored.
                        AuditLndPayment {
                            payment_hash: hash('6'),
                            status: ObservedLndPaymentStatus::Succeeded,
                            amount_msat: 99_000,
                            destination_pubkey: Some(unrelated.clone()),
                        },
                    ],
                    db_withdrawals: vec![
                        AuditDbWithdrawal {
                            pubkey: alice.clone(),
                            payment_hash: hash('4'),
                            state: BoxWithdrawalState::Paid,
                            amount_msat: 20_000,
                        },
                        AuditDbWithdrawal {
                            pubkey: alice.clone(),
                            payment_hash: hash('5'),
                            state: BoxWithdrawalState::Failed,
                            amount_msat: 5_000,
                        },
                    ],
                    ..base_input()
                },
                Expectation::Ok {
                    needs_person: false,
                    expected_wallets: vec![WalletAuditRow {
                        pubkey: alice.clone(),
                        alias: Some("alice1".to_string()),
                        received_final_msat: 30_000,
                        received_not_final_msat: 0,
                        received_needs_review_msat: 0,
                        paid_out_msat: 20_000,
                        in_flight_msat: 0,
                        owed_by_lnd_msat: 10_000,
                        db_balance_msat: 10_000,
                        difference_msat: 0,
                    }],
                    expected_mismatch_kinds: vec![],
                },
            ),
            // 2. Invoice settled in lnd with no DB row.
            (
                "invoice settled in lnd with no row",
                AuditInput {
                    db_users: vec![AuditDbUser {
                        pubkey: alice.clone(),
                        alias: "alice1".to_string(),
                    }],
                    lnd_invoices: vec![AuditLndInvoice {
                        payment_hash: hash('1'),
                        wallet_pubkey: alice.clone(),
                        state: LndInvoiceState::Settled,
                        settled_parts: vec![AuditInvoicePart {
                            amount_msat: 15_000,
                            finality: AuditPartFinality::FinalOffchain,
                        }],
                    }],
                    ..base_input()
                },
                Expectation::Ok {
                    needs_person: true,
                    expected_wallets: vec![WalletAuditRow {
                        pubkey: alice.clone(),
                        alias: Some("alice1".to_string()),
                        received_final_msat: 15_000,
                        received_not_final_msat: 0,
                        received_needs_review_msat: 0,
                        paid_out_msat: 0,
                        in_flight_msat: 0,
                        owed_by_lnd_msat: 15_000,
                        db_balance_msat: 0,
                        difference_msat: 15_000,
                    }],
                    expected_mismatch_kinds: vec![AuditMismatchKind::SettledInvoiceMissingDbRow],
                },
            ),
            // 3. Settled invoice in lnd whose DB row is not credited or credited for wrong amount.
            (
                "settled invoice not credited and wrong credited amount",
                AuditInput {
                    db_users: vec![AuditDbUser {
                        pubkey: alice.clone(),
                        alias: "alice1".to_string(),
                    }],
                    lnd_invoices: vec![
                        AuditLndInvoice {
                            payment_hash: hash('1'),
                            wallet_pubkey: alice.clone(),
                            state: LndInvoiceState::Settled,
                            settled_parts: vec![AuditInvoicePart {
                                amount_msat: 10_000,
                                finality: AuditPartFinality::FinalOffchain,
                            }],
                        },
                        AuditLndInvoice {
                            payment_hash: hash('2'),
                            wallet_pubkey: alice.clone(),
                            state: LndInvoiceState::Settled,
                            settled_parts: vec![AuditInvoicePart {
                                amount_msat: 20_000,
                                finality: AuditPartFinality::FinalOffchain,
                            }],
                        },
                    ],
                    db_payments: vec![
                        AuditDbPayment {
                            pubkey: alice.clone(),
                            payment_hash: hash('1'),
                            state: BoxPaymentState::Unpaid,
                            credited_msat: None,
                        },
                        AuditDbPayment {
                            pubkey: alice.clone(),
                            payment_hash: hash('2'),
                            state: BoxPaymentState::Credited,
                            credited_msat: Some(19_000),
                        },
                    ],
                    ..base_input()
                },
                Expectation::Ok {
                    needs_person: true,
                    expected_wallets: vec![WalletAuditRow {
                        pubkey: alice.clone(),
                        alias: Some("alice1".to_string()),
                        received_final_msat: 30_000,
                        received_not_final_msat: 0,
                        received_needs_review_msat: 0,
                        paid_out_msat: 0,
                        in_flight_msat: 0,
                        owed_by_lnd_msat: 30_000,
                        db_balance_msat: 19_000,
                        difference_msat: 11_000,
                    }],
                    expected_mismatch_kinds: vec![
                        AuditMismatchKind::SettledInvoiceNotCredited,
                        AuditMismatchKind::SettledInvoiceAmountMismatch,
                    ],
                },
            ),
            // 4. Credited payment row lnd does not have.
            (
                "credited row lnd does not have",
                AuditInput {
                    db_users: vec![AuditDbUser {
                        pubkey: alice.clone(),
                        alias: "alice1".to_string(),
                    }],
                    db_payments: vec![AuditDbPayment {
                        pubkey: alice.clone(),
                        payment_hash: hash('1'),
                        state: BoxPaymentState::Credited,
                        credited_msat: Some(25_000),
                    }],
                    ..base_input()
                },
                Expectation::Ok {
                    needs_person: true,
                    expected_wallets: vec![WalletAuditRow {
                        pubkey: alice.clone(),
                        alias: Some("alice1".to_string()),
                        received_final_msat: 0,
                        received_not_final_msat: 0,
                        received_needs_review_msat: 0,
                        paid_out_msat: 0,
                        in_flight_msat: 0,
                        owed_by_lnd_msat: 0,
                        db_balance_msat: 25_000,
                        difference_msat: -25_000,
                    }],
                    expected_mismatch_kinds: vec![
                        AuditMismatchKind::CreditedPaymentMissingOrUnsettledInLnd,
                    ],
                },
            ),
            // 5. Payment to a wallet key with no withdrawal row (post-backup withdrawal or manual payout).
            (
                "payment to wallet key with no withdrawal row",
                AuditInput {
                    db_users: vec![AuditDbUser {
                        pubkey: alice.clone(),
                        alias: "alice1".to_string(),
                    }],
                    lnd_invoices: vec![AuditLndInvoice {
                        payment_hash: hash('1'),
                        wallet_pubkey: alice.clone(),
                        state: LndInvoiceState::Settled,
                        settled_parts: vec![AuditInvoicePart {
                            amount_msat: 30_000,
                            finality: AuditPartFinality::FinalOffchain,
                        }],
                    }],
                    db_payments: vec![AuditDbPayment {
                        pubkey: alice.clone(),
                        payment_hash: hash('1'),
                        state: BoxPaymentState::Credited,
                        credited_msat: Some(30_000),
                    }],
                    lnd_payments: vec![
                        AuditLndPayment {
                            payment_hash: hash('2'),
                            status: ObservedLndPaymentStatus::Succeeded,
                            amount_msat: 18_000,
                            destination_pubkey: Some(alice.clone()),
                        },
                        AuditLndPayment {
                            payment_hash: hash('3'),
                            status: ObservedLndPaymentStatus::InFlight,
                            amount_msat: 2_000,
                            destination_pubkey: Some(alice.clone()),
                        },
                    ],
                    ..base_input()
                },
                Expectation::Ok {
                    needs_person: true,
                    expected_wallets: vec![WalletAuditRow {
                        pubkey: alice.clone(),
                        alias: Some("alice1".to_string()),
                        received_final_msat: 30_000,
                        received_not_final_msat: 0,
                        received_needs_review_msat: 0,
                        paid_out_msat: 18_000,
                        in_flight_msat: 2_000,
                        owed_by_lnd_msat: 12_000,
                        db_balance_msat: 30_000,
                        difference_msat: -18_000,
                    }],
                    expected_mismatch_kinds: vec![
                        AuditMismatchKind::LndPaymentMissingWithdrawalRow,
                        AuditMismatchKind::LndPaymentMissingWithdrawalRow,
                    ],
                },
            ),
            // 6. Paid withdrawal row with no lnd payment.
            (
                "paid row with no lnd payment",
                AuditInput {
                    db_users: vec![AuditDbUser {
                        pubkey: alice.clone(),
                        alias: "alice1".to_string(),
                    }],
                    lnd_invoices: vec![AuditLndInvoice {
                        payment_hash: hash('1'),
                        wallet_pubkey: alice.clone(),
                        state: LndInvoiceState::Settled,
                        settled_parts: vec![AuditInvoicePart {
                            amount_msat: 30_000,
                            finality: AuditPartFinality::FinalOffchain,
                        }],
                    }],
                    db_payments: vec![AuditDbPayment {
                        pubkey: alice.clone(),
                        payment_hash: hash('1'),
                        state: BoxPaymentState::Credited,
                        credited_msat: Some(30_000),
                    }],
                    db_withdrawals: vec![AuditDbWithdrawal {
                        pubkey: alice.clone(),
                        payment_hash: hash('2'),
                        state: BoxWithdrawalState::Paid,
                        amount_msat: 10_000,
                    }],
                    ..base_input()
                },
                Expectation::Ok {
                    needs_person: true,
                    expected_wallets: vec![WalletAuditRow {
                        pubkey: alice.clone(),
                        alias: Some("alice1".to_string()),
                        received_final_msat: 30_000,
                        received_not_final_msat: 0,
                        received_needs_review_msat: 0,
                        paid_out_msat: 0,
                        in_flight_msat: 0,
                        owed_by_lnd_msat: 30_000,
                        db_balance_msat: 20_000,
                        difference_msat: 10_000,
                    }],
                    expected_mismatch_kinds: vec![
                        AuditMismatchKind::PaidWithdrawalMissingOrNotSucceededInLnd,
                    ],
                },
            ),
            // 7. Failed withdrawal row that lnd paid, plus sent/unknown rows always listed.
            (
                "failed row lnd paid plus sent and unknown rows",
                AuditInput {
                    db_users: vec![AuditDbUser {
                        pubkey: alice.clone(),
                        alias: "alice1".to_string(),
                    }],
                    lnd_invoices: vec![AuditLndInvoice {
                        payment_hash: hash('1'),
                        wallet_pubkey: alice.clone(),
                        state: LndInvoiceState::Settled,
                        settled_parts: vec![AuditInvoicePart {
                            amount_msat: 50_000,
                            finality: AuditPartFinality::FinalOffchain,
                        }],
                    }],
                    db_payments: vec![AuditDbPayment {
                        pubkey: alice.clone(),
                        payment_hash: hash('1'),
                        state: BoxPaymentState::Credited,
                        credited_msat: Some(50_000),
                    }],
                    lnd_payments: vec![
                        AuditLndPayment {
                            payment_hash: hash('2'),
                            status: ObservedLndPaymentStatus::Succeeded,
                            amount_msat: 10_000,
                            destination_pubkey: Some(alice.clone()),
                        },
                        AuditLndPayment {
                            payment_hash: hash('3'),
                            status: ObservedLndPaymentStatus::InFlight,
                            amount_msat: 5_000,
                            destination_pubkey: Some(alice.clone()),
                        },
                    ],
                    db_withdrawals: vec![
                        AuditDbWithdrawal {
                            pubkey: alice.clone(),
                            payment_hash: hash('2'),
                            state: BoxWithdrawalState::Failed,
                            amount_msat: 10_000,
                        },
                        AuditDbWithdrawal {
                            pubkey: alice.clone(),
                            payment_hash: hash('3'),
                            state: BoxWithdrawalState::Sent,
                            amount_msat: 5_000,
                        },
                        AuditDbWithdrawal {
                            pubkey: alice.clone(),
                            payment_hash: hash('4'),
                            state: BoxWithdrawalState::Unknown,
                            amount_msat: 7_000,
                        },
                    ],
                    ..base_input()
                },
                Expectation::Ok {
                    needs_person: true,
                    expected_wallets: vec![WalletAuditRow {
                        pubkey: alice.clone(),
                        alias: Some("alice1".to_string()),
                        received_final_msat: 50_000,
                        received_not_final_msat: 0,
                        received_needs_review_msat: 0,
                        paid_out_msat: 10_000,
                        in_flight_msat: 5_000,
                        owed_by_lnd_msat: 40_000,
                        db_balance_msat: 38_000,
                        difference_msat: 2_000,
                    }],
                    expected_mismatch_kinds: vec![
                        AuditMismatchKind::FailedOrReservedWithdrawalActiveOrPaidInLnd,
                        AuditMismatchKind::WithdrawalInProgress,
                        AuditMismatchKind::WithdrawalInProgress,
                    ],
                },
            ),
            // 8. A part that is not yet final.
            (
                "part not final",
                AuditInput {
                    db_users: vec![AuditDbUser {
                        pubkey: alice.clone(),
                        alias: "alice1".to_string(),
                    }],
                    lnd_invoices: vec![AuditLndInvoice {
                        payment_hash: hash('1'),
                        wallet_pubkey: alice.clone(),
                        state: LndInvoiceState::Settled,
                        settled_parts: vec![
                            AuditInvoicePart {
                                amount_msat: 6_000,
                                finality: AuditPartFinality::FinalOffchain,
                            },
                            AuditInvoicePart {
                                amount_msat: 4_000,
                                finality: AuditPartFinality::NotFinal,
                            },
                        ],
                    }],
                    db_payments: vec![AuditDbPayment {
                        pubkey: alice.clone(),
                        payment_hash: hash('1'),
                        state: BoxPaymentState::Settled,
                        credited_msat: None,
                    }],
                    ..base_input()
                },
                Expectation::Ok {
                    needs_person: true,
                    expected_wallets: vec![WalletAuditRow {
                        pubkey: alice.clone(),
                        alias: Some("alice1".to_string()),
                        received_final_msat: 6_000,
                        received_not_final_msat: 4_000,
                        received_needs_review_msat: 0,
                        paid_out_msat: 0,
                        in_flight_msat: 0,
                        owed_by_lnd_msat: 6_000,
                        db_balance_msat: 0,
                        difference_msat: 6_000,
                    }],
                    expected_mismatch_kinds: vec![AuditMismatchKind::SettledInvoiceNotFinal],
                },
            ),
            // 9. A part settled on-chain (and a lost part).
            (
                "part settled on-chain",
                AuditInput {
                    db_users: vec![AuditDbUser {
                        pubkey: alice.clone(),
                        alias: "alice1".to_string(),
                    }],
                    lnd_invoices: vec![AuditLndInvoice {
                        payment_hash: hash('1'),
                        wallet_pubkey: alice.clone(),
                        state: LndInvoiceState::Settled,
                        settled_parts: vec![
                            AuditInvoicePart {
                                amount_msat: 6_000,
                                finality: AuditPartFinality::FinalOffchain,
                            },
                            AuditInvoicePart {
                                amount_msat: 4_000,
                                finality: AuditPartFinality::SettledOnChain,
                            },
                        ],
                    }],
                    db_payments: vec![AuditDbPayment {
                        pubkey: alice.clone(),
                        payment_hash: hash('1'),
                        state: BoxPaymentState::Review,
                        credited_msat: None,
                    }],
                    ..base_input()
                },
                Expectation::Ok {
                    needs_person: true,
                    expected_wallets: vec![WalletAuditRow {
                        pubkey: alice.clone(),
                        alias: Some("alice1".to_string()),
                        received_final_msat: 6_000,
                        received_not_final_msat: 0,
                        received_needs_review_msat: 4_000,
                        paid_out_msat: 0,
                        in_flight_msat: 0,
                        owed_by_lnd_msat: 6_000,
                        db_balance_msat: 0,
                        difference_msat: 6_000,
                    }],
                    expected_mismatch_kinds: vec![AuditMismatchKind::SettledInvoiceNeedsReview],
                },
            ),
            // 10. Wallet that is not in the database (registered and paid after the backup).
            (
                "wallet not in database",
                AuditInput {
                    lnd_invoices: vec![AuditLndInvoice {
                        payment_hash: hash('1'),
                        wallet_pubkey: bob.clone(),
                        state: LndInvoiceState::Settled,
                        settled_parts: vec![AuditInvoicePart {
                            amount_msat: 40_000,
                            finality: AuditPartFinality::FinalOffchain,
                        }],
                    }],
                    lnd_payments: vec![AuditLndPayment {
                        payment_hash: hash('2'),
                        status: ObservedLndPaymentStatus::Succeeded,
                        amount_msat: 15_000,
                        destination_pubkey: Some(bob.clone()),
                    }],
                    ..base_input()
                },
                Expectation::Ok {
                    needs_person: true,
                    expected_wallets: vec![WalletAuditRow {
                        pubkey: bob.clone(),
                        alias: None,
                        received_final_msat: 40_000,
                        received_not_final_msat: 0,
                        received_needs_review_msat: 0,
                        paid_out_msat: 15_000,
                        in_flight_msat: 0,
                        owed_by_lnd_msat: 25_000,
                        db_balance_msat: 0,
                        difference_msat: 25_000,
                    }],
                    expected_mismatch_kinds: vec![
                        AuditMismatchKind::SettledInvoiceMissingDbRow,
                        AuditMismatchKind::LndPaymentMissingWithdrawalRow,
                    ],
                },
            ),
            // 11. Overflow is an error, never a wrapped number.
            (
                "overflow on received_final_msat",
                AuditInput {
                    lnd_invoices: vec![AuditLndInvoice {
                        payment_hash: hash('1'),
                        wallet_pubkey: alice.clone(),
                        state: LndInvoiceState::Settled,
                        settled_parts: vec![
                            AuditInvoicePart {
                                amount_msat: i64::MAX,
                                finality: AuditPartFinality::FinalOffchain,
                            },
                            AuditInvoicePart {
                                amount_msat: 1,
                                finality: AuditPartFinality::FinalOffchain,
                            },
                        ],
                    }],
                    ..base_input()
                },
                Expectation::Overflow,
            ),
            // 12. Overflow on paid_out_msat is also an error.
            (
                "overflow on paid_out_msat",
                AuditInput {
                    db_users: vec![AuditDbUser {
                        pubkey: alice.clone(),
                        alias: "alice1".to_string(),
                    }],
                    lnd_payments: vec![
                        AuditLndPayment {
                            payment_hash: hash('1'),
                            status: ObservedLndPaymentStatus::Succeeded,
                            amount_msat: i64::MAX,
                            destination_pubkey: Some(alice.clone()),
                        },
                        AuditLndPayment {
                            payment_hash: hash('2'),
                            status: ObservedLndPaymentStatus::Succeeded,
                            amount_msat: 1,
                            destination_pubkey: Some(alice.clone()),
                        },
                    ],
                    ..base_input()
                },
                Expectation::Overflow,
            ),
        ];

        for (label, input, expected) in cases {
            match expected {
                Expectation::Ok {
                    needs_person,
                    expected_wallets,
                    expected_mismatch_kinds,
                } => {
                    let report = match build_audit_report(&input) {
                        Ok(r) => r,
                        Err(err) => panic!("case {label:?} failed unexpectedly: {err}"),
                    };
                    assert_eq!(
                        report.needs_person(),
                        needs_person,
                        "case {label:?} needs_person"
                    );
                    assert_eq!(report.wallets, expected_wallets, "case {label:?} wallets");
                    let actual_kinds: Vec<_> = report.mismatches.iter().map(|m| m.kind).collect();
                    assert_eq!(
                        actual_kinds, expected_mismatch_kinds,
                        "case {label:?} mismatch kinds"
                    );
                    let rendered = report.format_plain_text();
                    assert!(
                        rendered.contains(if needs_person {
                            "Result: NEEDS_PERSON"
                        } else {
                            "Result: OK"
                        }),
                        "case {label:?} rendered closing line: {rendered}"
                    );
                }
                Expectation::Overflow => {
                    let res = build_audit_report(&input);
                    assert!(
                        matches!(res, Err(AuditError::Overflow(_))),
                        "case {label:?}: expected Overflow, got {res:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn read_db_snapshot_leaves_sqlite_backup_copy_byte_for_byte_unchanged() {
        let suffix = match crate::random::random_hex::<8>() {
            Ok(s) => s,
            Err(err) => panic!("random suffix: {err}"),
        };
        let dir = std::env::temp_dir().join(format!("dunder-box-audit-test-{suffix}"));
        if let Err(err) = std::fs::create_dir_all(&dir) {
            panic!("create temp dir: {err}");
        }
        let live_path = dir.join("live.db");
        let backup_path = dir.join("copy.db");

        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => panic!("build runtime: {err}"),
        };

        let alice_pk = pubkey('a');
        let pay_hash = hash('1');
        let pay_id = "1".repeat(32);

        runtime.block_on(async {
            let db = match Db::open(&live_path).await {
                Ok(db) => db,
                Err(err) => panic!("open live db: {err}"),
            };
            let alice_pk_clone = alice_pk.clone();
            let pay_hash_clone = pay_hash.clone();
            let pay_id_clone = pay_id.clone();
            let backup_path_clone = backup_path.clone();
            let res = db
                .call(move |conn| {
                    let alias = match ::lightning_box::Alias::parse("alice1") {
                        Ok(a) => a,
                        Err(err) => panic!("parse alias: {err}"),
                    };
                    let user = match ::lightning_box::store::insert_user(
                        conn,
                        &alias,
                        &alice_pk_clone,
                        &pay_id_clone,
                        1_700_000_000,
                    )? {
                        ::lightning_box::InsertUserOutcome::Inserted(u) => u,
                        other => panic!("expected inserted user, got {other:?}"),
                    };
                    let limits = ::lightning_box::CustodialLimits {
                        max_unpaid_invoices_per_user: 20,
                        max_balance_msat: 100_000,
                        max_total_balance_msat: 1_000_000,
                    };
                    let payment = match ::lightning_box::store::insert_payment(
                        conn,
                        &::lightning_box::NewBoxPayment {
                            user_id: user.id,
                            payment_hash: pay_hash_clone,
                            amount_msat: 10_000,
                            comment: None,
                            expires_at: 1_700_000_600,
                            created_at: 1_700_000_000,
                        },
                        limits,
                    )? {
                        ::lightning_box::InsertPaymentOutcome::Inserted(p) => p,
                        other => panic!("expected inserted payment, got {other:?}"),
                    };
                    let _ = ::lightning_box::store::settle_payment_with_htlcs(
                        conn,
                        payment.id,
                        &[::lightning_box::NewBoxPaymentHtlc {
                            chan_id: 1,
                            htlc_index: 1,
                            amount_msat: 10_000,
                        }],
                        1_700_000_010,
                    )?;
                    let _ = ::lightning_box::store::apply_payment_htlc_resolutions(
                        conn,
                        payment.id,
                        &[::lightning_box::BoxHtlcResolutionUpdate {
                            chan_id: 1,
                            htlc_index: 1,
                            resolution: ::lightning_box::BoxHtlcResolution::Settled,
                            offchain: true,
                        }],
                        1_700_000_011,
                    )?;

                    // Online backup (same SQLite backup API as `sqlite3 ... ".backup copy.db"`).
                    let mut dst = rusqlite::Connection::open(&backup_path_clone)?;
                    let backup = rusqlite::backup::Backup::new(conn, &mut dst)?;
                    backup.run_to_completion(100, std::time::Duration::from_millis(5), None)?;
                    Ok(())
                })
                .await;
            if let Err(err) = res {
                panic!("populate and back up db: {err}");
            }
            db.close().await;
        });

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(err) =
                std::fs::set_permissions(&backup_path, std::fs::Permissions::from_mode(0o400))
            {
                panic!("chmod 0400 copy.db: {err}");
            }
        }

        let before = match std::fs::read(&backup_path) {
            Ok(b) => b,
            Err(err) => panic!("read copy.db before: {err}"),
        };
        let snapshot = match read_db_snapshot(&backup_path) {
            Ok(s) => s,
            Err(err) => panic!("read_db_snapshot on 0400 backup copy: {err}"),
        };
        let after = match std::fs::read(&backup_path) {
            Ok(b) => b,
            Err(err) => panic!("read copy.db after: {err}"),
        };

        assert_eq!(before, after, "backup copy must be byte-for-byte unchanged");
        assert!(!dir.join("copy.db-wal").exists());
        assert!(!dir.join("copy.db.lock").exists());
        assert_eq!(snapshot.users.len(), 1);
        assert_eq!(snapshot.users[0].pubkey, alice_pk);
        assert_eq!(snapshot.users[0].alias, "alice1");
        assert_eq!(snapshot.payments.len(), 1);
        assert_eq!(snapshot.payments[0].payment_hash, pay_hash);
        assert_eq!(snapshot.payments[0].state, BoxPaymentState::Credited);
        assert_eq!(snapshot.payments[0].credited_msat, Some(10_000));
        assert!(snapshot.withdrawals.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
