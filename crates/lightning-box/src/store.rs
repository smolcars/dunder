use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, ffi, params};

use crate::alias::Alias;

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
    let paused: i64 = conn.query_row("SELECT paused FROM box_setting WHERE id = 1", [], |row| {
        row.get(0)
    })?;
    match paused {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Integer,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid box_setting.paused value {other}"),
            )),
        )),
    }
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
}
