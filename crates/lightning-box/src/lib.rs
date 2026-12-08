pub mod alias;
pub mod custodial;
pub mod hub;
pub mod protocol;
pub mod store;
pub mod ws;

pub use alias::{Alias, AliasError, MAX_ALIAS_LEN, MIN_ALIAS_LEN};
pub use custodial::{
    BoxHtlcResolution, BoxHtlcResolutionUpdate, BoxPayment, BoxPaymentHtlc, BoxPaymentState,
    CustodialPaymentStep, EXPIRED_PAYMENT_RETENTION_SECS, FinalityDecision, LndPaymentView,
    MAX_CUSTODIAL_COMMENT_CHARS, MIN_CUSTODIAL_SENDABLE_MSAT, NewBoxPaymentHtlc, ObservedHtlc,
    ObservedHtlcState, custodial_metadata, decide_finality, decide_payment_step,
};
pub use store::{
    ApplyBoxResolutionsOutcome, BoxUser, CustodialLimits, CustodialStateSummary,
    InsertPaymentOutcome, InsertUserOutcome, NewBoxPayment, StoreError,
};

/// Lightning Box SQL schema, applied as part of Dunder's database migration.
pub const SCHEMA_SQL: &str = include_str!("../migrations/schema.sql");
