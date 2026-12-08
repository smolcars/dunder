pub mod alias;
pub mod custodial;
pub mod hub;
pub mod protocol;
pub mod store;
pub mod withdrawal;
pub mod ws;

pub use alias::{Alias, AliasError, MAX_ALIAS_LEN, MIN_ALIAS_LEN};
pub use custodial::{
    BoxHtlcResolution, BoxHtlcResolutionUpdate, BoxPayment, BoxPaymentHtlc, BoxPaymentState,
    CustodialPaymentStep, EXPIRED_PAYMENT_RETENTION_SECS, FinalityDecision, LndPaymentView,
    MAX_CUSTODIAL_COMMENT_CHARS, MIN_CUSTODIAL_SENDABLE_MSAT, NewBoxPaymentHtlc, ObservedHtlc,
    ObservedHtlcState, custodial_metadata, decide_finality, decide_payment_step,
};
pub use store::{
    ApplyBoxResolutionsOutcome, BOX_SECS_PER_DAY, BoxAdminAction, BoxAdminActionKind,
    BoxAdminActionsPage, BoxDailyPaymentsStats, BoxDailyStats, BoxDailyStatsDay,
    BoxDailyWithdrawalsStats, BoxOverviewDb, BoxPaymentWithParts, BoxPaymentsPage, BoxUser,
    BoxUserDetail, BoxUserFilter, BoxUserWithBalance, BoxUsersPage, BoxWithdrawalsPage,
    CreditPaymentOutcome, CustodialLimits, CustodialStateSummary, FailWithdrawalOutcome,
    InsertPaymentOutcome, InsertUserOutcome, InsertWithdrawalOutcome, MarkSentOutcome,
    NewBoxPayment, NewBoxWithdrawal, RemoveUserOutcome, SetBoxPauseOutcome, SetUserBlockedOutcome,
    StoreError,
};
pub use withdrawal::{
    ADMIN_FAIL_WITHDRAWAL_EXPIRY_GRACE_SECS, BoxWithdrawal, BoxWithdrawalFailure,
    BoxWithdrawalState, DecodedPayReq, DecodedPayReqFeature, FEATURE_AMP_OPTIONAL,
    FEATURE_AMP_REQUIRED, LndPaymentFailureReason, LndWithdrawalReport, MAX_WITHDRAWAL_CLTV_DELTA,
    MAX_WITHDRAWAL_EXPIRY_SECS, MAX_WITHDRAWAL_PAYMENT_REQUEST_LEN, MIN_WITHDRAWAL_EXPIRY_SECS,
    MIN_WITHDRAWAL_SEND_EXPIRY_SECS, ObservedLndPayment, ObservedLndPaymentStatus,
    ValidatedWithdrawalInvoice, WithdrawalInvoiceError, WithdrawalOutcome,
    decide_withdrawal_outcome, is_valid_withdrawal_payment_request_text,
    validate_withdrawal_invoice,
};

/// Lightning Box SQL schema, applied as part of Dunder's database migration.
pub const SCHEMA_SQL: &str = include_str!("../migrations/schema.sql");
