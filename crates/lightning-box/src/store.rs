use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, ffi, params};

use crate::alias::Alias;

/// Stored `box_user` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxUser {
    pub id: i64,
    pub alias: String,
    pub pubkey: String,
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
    let blocked_raw: i64 = row.get(3)?;
    let blocked = match blocked_raw {
        0 => false,
        1 => true,
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                3,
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
        blocked,
        created_at: row.get(4)?,
    })
}

/// Looks up a Lightning Box user by 66-character lower-case hex public key.
pub fn get_user_by_pubkey(conn: &Connection, pubkey: &str) -> rusqlite::Result<Option<BoxUser>> {
    conn.query_row(
        "SELECT id, alias, pubkey, blocked, created_at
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
        "SELECT id, alias, pubkey, blocked, created_at
         FROM box_user
         WHERE alias = ?1",
        params![alias.as_str()],
        decode_user_row,
    )
    .optional()
}

/// Inserts a new user inside one `BEGIN IMMEDIATE` transaction, letting SQLite's `UNIQUE`
/// constraints on `pubkey` and `alias` decide any concurrent race.
///
/// If both the public key and the alias already exist, `AlreadyRegistered` takes precedence
/// so the caller receives the wallet's existing user.
pub fn insert_user(
    conn: &mut Connection,
    alias: &Alias,
    pubkey: &str,
    created_at: i64,
) -> rusqlite::Result<InsertUserOutcome> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match tx.execute(
        "INSERT INTO box_user (alias, pubkey, blocked, created_at)
         VALUES (?1, ?2, 0, ?3)",
        params![alias.as_str(), pubkey, created_at],
    ) {
        Ok(_) => {
            let id = tx.last_insert_rowid();
            tx.commit()?;
            Ok(InsertUserOutcome::Inserted(BoxUser {
                id,
                alias: alias.as_str().to_string(),
                pubkey: pubkey.to_string(),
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
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA recursive_triggers = ON;",
        )
        .unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        conn
    }

    fn pubkey(prefix: &str, fill: char) -> String {
        format!("{prefix}{}", fill.to_string().repeat(64))
    }

    #[test]
    fn insert_outcomes_and_immutability_triggers() {
        let mut conn = open_test_db();
        assert!(!is_paused(&conn).unwrap());

        let pk_alice = pubkey("02", 'a');
        let pk_bob = pubkey("03", 'b');
        let alice = Alias::parse("alice").unwrap();
        let alice2 = Alias::parse("alice2").unwrap();

        // First registration inserts and can be looked up by pubkey and alias.
        let inserted = match insert_user(&mut conn, &alice, &pk_alice, 1_700_000_000).unwrap() {
            InsertUserOutcome::Inserted(user) => user,
            other => panic!("expected Inserted, got {other:?}"),
        };
        assert_eq!(inserted.alias, "alice");
        assert_eq!(inserted.pubkey, pk_alice);
        assert!(!inserted.blocked);
        assert_eq!(inserted.created_at, 1_700_000_000);
        assert_eq!(
            get_user_by_pubkey(&conn, &pk_alice).unwrap(),
            Some(inserted.clone())
        );
        assert_eq!(
            get_user_by_alias(&conn, &alice).unwrap(),
            Some(inserted.clone())
        );

        // Second alias for the same public key -> AlreadyRegistered with the original user.
        assert_eq!(
            insert_user(&mut conn, &alice2, &pk_alice, 1_700_000_010).unwrap(),
            InsertUserOutcome::AlreadyRegistered(inserted.clone())
        );
        assert_eq!(get_user_by_alias(&conn, &alice2).unwrap(), None);

        // Same alias for another public key -> AliasTaken.
        assert_eq!(
            insert_user(&mut conn, &alice, &pk_bob, 1_700_000_020).unwrap(),
            InsertUserOutcome::AliasTaken
        );
        assert_eq!(get_user_by_pubkey(&conn, &pk_bob).unwrap(), None);

        // Database refuses changing alias, pubkey, id (including via rowid), or created_at.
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
        conn.execute(
            "UPDATE box_user SET blocked = 1 WHERE id = ?1",
            params![inserted.id],
        )
        .unwrap();
        assert!(
            get_user_by_pubkey(&conn, &pk_alice)
                .unwrap()
                .unwrap()
                .blocked
        );
        assert!(conn.execute("DELETE FROM box_setting", []).is_err());

        // A valid alias or public key followed by a NUL character and more text is refused:
        // SQLite's length() and GLOB stop at the NUL.
        assert!(
            conn.execute(
                "INSERT INTO box_user (alias, pubkey, created_at) VALUES (?1, ?2, 0)",
                params!["carol\0<x>", pk_bob]
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO box_user (alias, pubkey, created_at) VALUES ('carol', ?1, 0)",
                params![format!("{pk_bob}\0<x>")]
            )
            .is_err()
        );
        conn.execute(
            "INSERT INTO box_user (alias, pubkey, created_at) VALUES ('carol', ?1, 0)",
            params![pk_bob],
        )
        .unwrap();
    }
}
