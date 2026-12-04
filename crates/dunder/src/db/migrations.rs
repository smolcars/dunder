use rusqlite::{Connection, TransactionBehavior};

use super::DbError;

struct Migration {
    version: i64,
    name: &'static str,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "001_initial",
    sql: include_str!("../../migrations/001_initial.sql"),
}];

pub const LATEST_SCHEMA_VERSION: i64 = match MIGRATIONS.last() {
    Some(last) => last.version,
    None => 0,
};

/// Every table, index and trigger with its definition, in a fixed order.
fn schema_objects(conn: &Connection) -> Result<Vec<(String, String, Option<String>)>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT type, name, sql FROM sqlite_schema
         WHERE name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
         ORDER BY type, name",
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Refuses a database whose schema is not exactly what the migrations create.
///
/// `user_version` alone does not show this: until the first release the initial migration
/// is edited in place, so a database from an earlier build has the current version number
/// and an older layout. Using it would fail part-way through handling a payment.
pub fn verify_schema(conn: &Connection) -> Result<(), DbError> {
    let mut expected = Connection::open_in_memory()?;
    apply_all(&mut expected)?;
    if schema_objects(conn)? == schema_objects(&expected)? {
        Ok(())
    } else {
        Err(DbError::SchemaMismatch)
    }
}

pub fn current_version(conn: &Connection) -> Result<i64, DbError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    Ok(version)
}

pub fn apply_all(conn: &mut Connection) -> Result<(), DbError> {
    let initial = current_version(conn)?;
    if initial == LATEST_SCHEMA_VERSION {
        return Ok(());
    }
    if !(0..=LATEST_SCHEMA_VERSION).contains(&initial) {
        return Err(DbError::UnsupportedSchemaVersion {
            found: initial,
            supported: LATEST_SCHEMA_VERSION,
        });
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = current_version(&tx)?;
    if !(0..=LATEST_SCHEMA_VERSION).contains(&current) {
        return Err(DbError::UnsupportedSchemaVersion {
            found: current,
            supported: LATEST_SCHEMA_VERSION,
        });
    }

    for migration in MIGRATIONS {
        if migration.version <= current {
            continue;
        }
        log::info!(
            "applying database migration {} (v{})",
            migration.name,
            migration.version
        );
        tx.execute_batch(migration.sql)?;
        tx.pragma_update(None, "user_version", migration.version)?;
    }

    tx.commit()?;
    Ok(())
}
