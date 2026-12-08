pub mod alias;
pub mod hub;
pub mod protocol;
pub mod store;
pub mod ws;

pub use alias::{Alias, AliasError, MAX_ALIAS_LEN, MIN_ALIAS_LEN};
pub use store::{BoxUser, InsertUserOutcome};

/// Lightning Box SQL schema, applied as part of Dunder's database migration.
pub const SCHEMA_SQL: &str = include_str!("../migrations/schema.sql");
