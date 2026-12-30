//! The two direct SQL repairs tested against Codex 0.180.0. Ownership comes from
//! turns.rollout and logs.thread_id. Facts only follow a verified foreign key.

use super::{DatabaseFiles, database_uri};
use crate::{
    plan::PlannedSession,
    residue::{Format, optional},
    shared::{self, Record},
    store,
};
use rusqlite::{Connection, OpenFlags, types::ValueRef};
use sha2::{Digest, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

const TURNS: &[(&str, &str)] = &[
    (
        "facts",
        "CREATE TABLE facts ( turn INTEGER NOT NULL REFERENCES turns(id) ON DELETE CASCADE, ordinal INTEGER NOT NULL, fact_index INTEGER NOT NULL, item_id TEXT, payload BLOB, PRIMARY KEY(turn,ordinal,fact_index) )",
    ),
    (
        "private_turns",
        "CREATE INDEX private_turns ON turns(rollout) WHERE position<0",
    ),
    ("sqlite_autoindex_facts_1", ""),
    ("sqlite_autoindex_turns_1", ""),
    (
        "turns",
        "CREATE TABLE turns ( id INTEGER PRIMARY KEY, rollout TEXT NOT NULL, turn_id TEXT NOT NULL, position INTEGER NOT NULL, final_agent_ordinal INTEGER, UNIQUE(rollout,turn_id) )",
    ),
    (
        "unsupported",
        "CREATE INDEX unsupported ON facts(turn) WHERE payload IS NULL",
    ),
];

const LOGS: &[(&str, &str)] = &[
    (
        "_sqlx_migrations",
        "CREATE TABLE _sqlx_migrations ( version BIGINT PRIMARY KEY, description TEXT NOT NULL, installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, success BOOLEAN NOT NULL, checksum BLOB NOT NULL, execution_time BIGINT NOT NULL )",
    ),
    (
        "idx_logs_process_uuid_threadless_ts",
        "CREATE INDEX idx_logs_process_uuid_threadless_ts ON logs(process_uuid, ts DESC, ts_nanos DESC, id DESC) WHERE thread_id IS NULL",
    ),
    (
        "idx_logs_thread_id",
        "CREATE INDEX idx_logs_thread_id ON logs(thread_id)",
    ),
    (
        "idx_logs_thread_id_ts",
        "CREATE INDEX idx_logs_thread_id_ts ON logs(thread_id, ts DESC, ts_nanos DESC, id DESC)",
    ),
    (
        "idx_logs_ts",
        "CREATE INDEX idx_logs_ts ON logs(ts DESC, ts_nanos DESC, id DESC)",
    ),
    (
        "logs",
        "CREATE TABLE logs ( id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, ts_nanos INTEGER NOT NULL, level TEXT NOT NULL, target TEXT NOT NULL, feedback_log_body TEXT, module_path TEXT, file TEXT, line INTEGER, thread_id TEXT, process_uuid TEXT, estimated_bytes INTEGER NOT NULL DEFAULT 0 )",
    ),
    ("sqlite_autoindex__sqlx_migrations_1", ""),
    ("sqlite_sequence", "CREATE TABLE sqlite_sequence(name,seq)"),
];

const LOG_MIGRATIONS: [(i64, &str, &str); 2] = [
    (
        1,
        "logs",
        "009639EAFE599BE97D49D1D712E51671BF1BE1C6B8CB7BF1A4136DA88FB0E19308FF3CBCFBFBF589065E0EAFEF2CA164",
    ),
    (
        2,
        "logs feedback log body",
        "CF6C93AF074A90224564010F49BC9CF905F10BA4C3C4B8B25C12E014EE1522F0B561A1C3D8188F6D2F4BE764F141DAF8",
    ),
];

fn sqlite(error: rusqlite::Error) -> io::Error {
    // A SQLite error may contain SQL text or data. Report its class only.
    let reason = match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            "the database is busy; close the process using it and review again"
        }
        Some(rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::PermissionDenied) => {
            "the database is read-only or its permissions prevent repair"
        }
        _ => "SQLite could not verify the database or complete the repair",
    };
    let code = error.sqlite_error().map(|e| e.extended_code);
    io::Error::other(match code {
        Some(code) => format!("{reason} (SQLite code {code})"),
        None => reason.into(),
    })
}

fn schema(db: &Connection, format: Format) -> rusqlite::Result<()> {
    let expected = if format == Format::Turns { TURNS } else { LOGS };
    let mut stmt =
        db.prepare("SELECT name, coalesce(sql,'') FROM main.sqlite_schema ORDER BY name")?;
    let mut rows = stmt.query([])?;
    for (name, sql) in expected {
        let row = rows.next()?.ok_or(rusqlite::Error::InvalidQuery)?;
        if row.get_ref(0)?.as_str()? != *name
            || !row
                .get_ref(1)?
                .as_str()?
                .split_whitespace()
                .eq(sql.split_whitespace())
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
    }
    if rows.next()?.is_some() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    // Turn metadata records its format in user_version. Logs use SQLx migrations.
    let version = if format == Format::Turns { 4096 } else { 0 };
    if db.pragma_query_value(None, "application_id", |row| row.get::<_, i64>(0))? != 0
        || db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? != version
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    if format == Format::Logs {
        let mut stmt = db.prepare(
            "SELECT version, description, hex(checksum), success FROM _sqlx_migrations ORDER BY version"
        )?;
        let mut rows = stmt.query([])?;
        for (version, description, checksum) in LOG_MIGRATIONS {
            let row = rows.next()?.ok_or(rusqlite::Error::InvalidQuery)?;
            if row.get::<_, i64>(0)? != version
                || row.get_ref(1)?.as_str()? != description
                || row.get_ref(2)?.as_str()? != checksum
                || row.get::<_, i64>(3)? != 1
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        if rows.next()?.is_some() {
            return Err(rusqlite::Error::InvalidQuery);
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn consistent(db: &Connection) -> rusqlite::Result<()> {
    if db.query_row("PRAGMA main.integrity_check(1)", [], |row| {
        row.get::<_, String>(0)
    })? != "ok"
        || db.prepare("PRAGMA main.foreign_key_check")?.exists([])?
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(())
}

fn at(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn sidecars(path: &Path, writing: bool, check: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    let exists = |suffix| match at(path, suffix).symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    let wal = exists("-wal")?;
    let shm = exists("-shm")?;
    if exists("-journal")? || shm && !wal || writing && wal && !shm {
        return Err(io::Error::other(
            "the database has a rollback journal or an incomplete WAL pair",
        ));
    }
    // A native close can leave a checkpointed WAL without SHM. DatabaseFiles proves its
    // committed pages are already in the database before the immutable read below.
    if wal {
        check(&at(path, "-wal"))?;
    }
    if shm {
        check(&at(path, "-shm"))?;
    }
    Ok(())
}

fn physical(path: &Path, format: Format) -> io::Result<&Path> {
    let name = match format {
        Format::Turns => "turn_metadata_1.sqlite",
        Format::Logs => "logs_2.sqlite",
        _ => return Err(shared::invalid()),
    };
    if path.file_name().is_none_or(|leaf| leaf != name) {
        return Err(shared::invalid());
    }
    path.parent().ok_or_else(shared::invalid)
}

pub(crate) fn review(
    path: &Path,
    format: Format,
    members: &[PlannedSession],
) -> io::Result<Vec<Record>> {
    optional(read(path, format, |db| {
        Ok(residue_rows(db, format)?
            .into_iter()
            .filter(|r| selected(r, members))
            .collect())
    }))
}

fn read<T>(
    path: &Path,
    format: Format,
    query: impl Fn(&Connection) -> rusqlite::Result<T>,
) -> io::Result<T> {
    let folder = physical(path, format)?;
    store::inspect(folder, path, |_| {
        let sidecars = || {
            sidecars(path, false, |file| {
                store::checked_file(folder, file).map(drop)
            })
        };
        sidecars()?;
        let before = DatabaseFiles::check(folder, path).map_err(|_| shared::invalid())?;
        let mode = if before.wal {
            "readonly_shm=1"
        } else {
            "immutable=1"
        };
        let uri = database_uri(path, mode).ok_or_else(shared::invalid)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut db = Connection::open_with_flags(uri, flags).map_err(sqlite)?;
        db.pragma_update(None, "trusted_schema", false)
            .map_err(sqlite)?;
        db.busy_timeout(Duration::from_millis(150))
            .map_err(sqlite)?;
        let tx = db.transaction().map_err(sqlite)?;
        schema(&tx, format).map_err(|e| {
            io::Error::other(format!("unverified Codex database schema: {}", sqlite(e)))
        })?;
        let value = query(&tx).map_err(sqlite)?;
        drop(tx);
        drop(db);
        sidecars()?;
        let after = DatabaseFiles::check(folder, path).map_err(|_| shared::invalid())?;
        if before != after {
            return Err(io::Error::other("the database changed during inspection"));
        }
        Ok(value)
    })
}

fn selected(row: &Record, members: &[PlannedSession]) -> bool {
    row.id
        .as_deref()
        .is_some_and(|id| members.iter().any(|s| s.id == id))
}

fn residue_rows(db: &Connection, format: Format) -> rusqlite::Result<Vec<Record>> {
    let queries: &[(&str, &str)] = if format == Format::Turns {
        &[
            ("turns", "SELECT rollout, turns.* FROM turns ORDER BY id"),
            (
                "facts",
                "SELECT turns.rollout, facts.* FROM facts LEFT JOIN turns ON turns.id=facts.turn ORDER BY facts.turn, ordinal, fact_index",
            ),
        ]
    } else {
        &[
            ("logs", "SELECT thread_id, logs.* FROM logs ORDER BY id"),
            (
                "migrations",
                "SELECT NULL, _sqlx_migrations.* FROM _sqlx_migrations ORDER BY version",
            ),
            (
                "sequence",
                "SELECT NULL, sqlite_sequence.* FROM sqlite_sequence ORDER BY rowid",
            ),
        ]
    };
    let mut all = Vec::new();
    for (table, sql) in queries {
        let mut stmt = db.prepare(sql)?;
        let cols = stmt.column_count();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if all.len() == 1_000_000 {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let id = match row.get_ref(0)? {
                ValueRef::Text(id) => str::from_utf8(id).ok().map(str::to_owned),
                _ => None,
            };
            let mut hash = Sha256::new();
            hash.update(table.as_bytes());
            for col in 1..cols {
                match row.get_ref(col)? {
                    ValueRef::Null => hash.update([0]),
                    ValueRef::Integer(n) => {
                        hash.update([1]);
                        hash.update(n.to_le_bytes());
                    }
                    ValueRef::Real(n) => {
                        hash.update([2]);
                        hash.update(n.to_bits().to_le_bytes());
                    }
                    value @ (ValueRef::Text(bytes) | ValueRef::Blob(bytes)) => {
                        hash.update([if matches!(value, ValueRef::Text(_)) {
                            3
                        } else {
                            4
                        }]);
                        hash.update((bytes.len() as u64).to_le_bytes());
                        hash.update(bytes);
                    }
                }
            }
            all.push(Record {
                id,
                bytes: hash.finalize().into(),
            });
        }
    }
    Ok(all)
}

#[cfg(target_os = "linux")]
pub(crate) fn delete(
    lock: &crate::execute::mutation::StorageLock,
    path: &Path,
    format: Format,
    members: &[PlannedSession],
    expected: &[Record],
    verify: &impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    use crate::execute::mutation;
    use rusqlite::{TransactionBehavior, config::DbConfig};
    physical(path, format)?;
    sidecars(path, true, |file| {
        mutation::database_file(lock, file).map(drop)
    })?;
    let (file, identity) = mutation::database_file(lock, path)?;
    let stamp = file.metadata()?;
    drop(file);
    verify()?;
    mutation::database_unchanged(lock, path, identity)?;
    if !crate::proc::linux::unchanged(&stamp, &path.symlink_metadata()?) {
        return Err(io::Error::other(
            "the database changed before opening its writer",
        ));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NOFOLLOW
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut db = Connection::open_with_flags(path, flags).map_err(sqlite)?;
    db.busy_timeout(Duration::from_millis(150))
        .map_err(sqlite)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
        .map_err(sqlite)?;
    db.pragma_update(None, "trusted_schema", false)
        .map_err(sqlite)?;
    db.pragma_update(None, "foreign_keys", true)
        .map_err(sqlite)?;
    db.pragma_update(None, "synchronous", "FULL")
        .map_err(sqlite)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sqlite)?;
    mutation::database_unchanged(lock, path, identity)?;
    if tx
        .pragma_query_value(None, "foreign_keys", |row| row.get::<_, bool>(0))
        .map_err(sqlite)?
        && tx
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .map_err(sqlite)?
            == "wal"
    {
        schema(&tx, format).map_err(|e| {
            io::Error::other(format!("unverified Codex database schema: {}", sqlite(e)))
        })?;
        consistent(&tx).map_err(sqlite)?;
    } else {
        return Err(io::Error::other(
            "the database lacks the tested WAL and foreign-key settings",
        ));
    }
    let mut survivors = residue_rows(&tx, format).map_err(sqlite)?;
    if !survivors
        .iter()
        .filter(|row| selected(row, members))
        .eq(expected)
    {
        return Err(io::Error::other(
            "the exact database rows changed before the transaction",
        ));
    }
    survivors.retain(|row| !selected(row, members));
    let delete = if format == Format::Turns {
        "DELETE FROM main.turns WHERE rollout = ?1 COLLATE BINARY"
    } else {
        "DELETE FROM main.logs WHERE thread_id = ?1 COLLATE BINARY"
    };
    for member in members {
        if !crate::model::is_session_id(&member.id) {
            return Err(shared::invalid());
        }
        tx.execute(delete, [&member.id]).map_err(sqlite)?;
    }
    if residue_rows(&tx, format).map_err(sqlite)? != survivors {
        return Err(io::Error::other(
            "the transaction would change other rows or leave targeted rows",
        ));
    }
    consistent(&tx).map_err(sqlite)?;
    verify()?;
    mutation::database_unchanged(lock, path, identity)?;
    tx.commit().map_err(sqlite)?;
    drop(db);
    mutation::database_unchanged(lock, path, identity).map_err(|_| {
        io::Error::other(
            "the SQLite commit completed but its database path changed; review before retrying",
        )
    })?;
    match read(path, format, |db| {
        consistent(db)?;
        residue_rows(db, format)
    }) {
        Ok(after) if after == survivors => Ok(()),
        _ => Err(io::Error::other(
            "the SQLite commit completed but the surviving rows could not be verified; review before retrying",
        )),
    }
}
