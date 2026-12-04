pub mod auth;
pub mod http;

use std::fmt;
use std::path::Path;

use crate::db::{self, Admin, Db, DbError, InsertAdminOutcome, RemoveAdminOutcome};
use crate::{hex, lnurl, time};

pub use auth::{LOGIN_TTL_SECS, LoginApprovalStore, MAX_LOGIN_APPROVALS, SESSION_COOKIE_NAME};

#[derive(Debug)]
pub enum AdminCliError {
    InvalidPubkey(String),
    InvalidName,
    AlreadyExists(String),
    NotFound(String),
    Db(DbError),
}

impl fmt::Display for AdminCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPubkey(pk) => write!(
                f,
                "invalid admin pubkey {pk:?}: must be 66 lowercase hex characters representing a valid compressed secp256k1 public key"
            ),
            Self::InvalidName => write!(
                f,
                "invalid admin name: must be non-empty, at most {} bytes, and contain no control characters",
                auth::MAX_ADMIN_NAME_BYTES
            ),
            Self::AlreadyExists(pk) => write!(f, "admin {pk} already exists"),
            Self::NotFound(pk) => write!(f, "admin {pk} not found"),
            Self::Db(err) => write!(f, "database error: {err}"),
        }
    }
}

impl std::error::Error for AdminCliError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Db(err) => Some(err),
            _ => None,
        }
    }
}

impl From<DbError> for AdminCliError {
    fn from(err: DbError) -> Self {
        Self::Db(err)
    }
}

/// Adds an admin via CLI (`dunder --config <path> admin add <pubkey> <name>`).
///
/// Opens the database without taking the daemon's `.lock` file so it can run alongside a
/// live Dunder process. The database must exist already: start Dunder once first.
pub fn cli_add_admin(db_path: &Path, pubkey: &str, name: &str) -> Result<Admin, AdminCliError> {
    if !lnurl::is_valid_compressed_pubkey_hex(pubkey) {
        return Err(AdminCliError::InvalidPubkey(pubkey.to_string()));
    }
    let Some(trimmed_name) = auth::validate_admin_name(name) else {
        return Err(AdminCliError::InvalidName);
    };

    let mut conn = Db::open_for_admin_cli(db_path)?;
    match db::insert_admin(&mut conn, pubkey, trimmed_name, time::unix_now_secs())? {
        InsertAdminOutcome::Inserted(admin) => Ok(admin),
        InsertAdminOutcome::AlreadyExists => Err(AdminCliError::AlreadyExists(pubkey.to_string())),
    }
}

/// Removes an admin via CLI (`dunder --config <path> admin remove <pubkey>`).
///
/// Deleting the `admin` row cascades to `admin_session`, ending active sessions immediately.
pub fn cli_remove_admin(db_path: &Path, pubkey: &str) -> Result<(), AdminCliError> {
    if !hex::is_lower_hex(pubkey, 66) {
        return Err(AdminCliError::InvalidPubkey(pubkey.to_string()));
    }
    let mut conn = Db::open_for_admin_cli(db_path)?;
    match db::remove_admin(&mut conn, pubkey, false)? {
        RemoveAdminOutcome::Removed => Ok(()),
        RemoveAdminOutcome::NotFound => Err(AdminCliError::NotFound(pubkey.to_string())),
        RemoveAdminOutcome::LastAdmin => Err(AdminCliError::NotFound(pubkey.to_string())),
    }
}

/// Lists all configured admins via CLI (`dunder --config <path> admin list`).
///
/// The database must exist already: start Dunder once first.
pub fn cli_list_admins(db_path: &Path) -> Result<Vec<Admin>, AdminCliError> {
    let conn = Db::open_for_admin_cli(db_path)?;
    Ok(db::list_admins(&conn, 1_000)?)
}

#[cfg(test)]
mod tests {
    use openssl::bn::BigNumContext;
    use openssl::ec::{EcGroup, EcKey, PointConversionForm};
    use openssl::nid::Nid;

    use super::*;

    fn random_compressed_pubkey_hex() -> String {
        let group = EcGroup::from_curve_name(Nid::SECP256K1).unwrap();
        let key = EcKey::generate(&group).unwrap();
        let mut ctx = BigNumContext::new().unwrap();
        let bytes = key
            .public_key()
            .to_bytes(&group, PointConversionForm::COMPRESSED, &mut ctx)
            .unwrap();
        hex::encode(&bytes)
    }

    #[tokio::test]
    async fn cli_admin_commands_run_safely_beside_locked_running_db() {
        let dir = std::env::temp_dir().join(format!(
            "dunder-admin-cli-{}",
            crate::random::random_hex::<8>().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("dunder.db");

        // Open DB as a running Dunder daemon (holds <db>.lock).
        let live_db = Db::open(&db_path).await.unwrap();
        let pk = random_compressed_pubkey_hex();

        // CLI add/list/remove succeed while the daemon holds `.lock`, and changes are
        // visible to the live daemon immediately.
        let added = cli_add_admin(&db_path, &pk, "Operator").unwrap();
        assert_eq!(added.pubkey, pk);
        assert!(live_db.is_admin(pk.clone()).await.unwrap());

        let listed = cli_list_admins(&db_path).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "Operator");

        // Creating a session on the live DB, then removing the admin via CLI, immediately
        // terminates the session via ON DELETE CASCADE.
        let tok_hash = auth::hash_session_token(&"ab".repeat(32));
        let now = time::unix_now_secs();
        assert!(
            live_db
                .create_admin_session(tok_hash.clone(), pk.clone(), now)
                .await
                .unwrap()
                .is_some()
        );
        cli_remove_admin(&db_path, &pk).unwrap();
        assert!(
            live_db
                .authenticate_admin_session(tok_hash, now + 1, true)
                .await
                .unwrap()
                .is_none()
        );

        live_db.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_admin_commands_fail_when_database_does_not_exist() {
        let dir = std::env::temp_dir().join(format!(
            "dunder-admin-missing-{}",
            crate::random::random_hex::<8>().unwrap()
        ));
        let missing_db = dir.join("missing.db");
        let pk = random_compressed_pubkey_hex();

        assert!(matches!(
            cli_list_admins(&missing_db),
            Err(AdminCliError::Db(_))
        ));
        assert!(matches!(
            cli_add_admin(&missing_db, &pk, "Operator"),
            Err(AdminCliError::Db(_))
        ));
        assert!(matches!(
            cli_remove_admin(&missing_db, &pk),
            Err(AdminCliError::Db(_))
        ));
        assert!(!missing_db.exists());
    }
}
