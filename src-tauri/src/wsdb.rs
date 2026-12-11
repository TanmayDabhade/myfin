//! The saved workspace, shared between processes.
//!
//! The desktop app keeps the workspace in memory and saves it whole; the MCP
//! server (`aperture --mcp`, another process) can also change it when the
//! user allows that. Every save goes through `change`: one `BEGIN IMMEDIATE`
//! transaction that reads the body if another process changed it since the
//! caller's copy, applies the change, writes it back and records the paths it
//! touched in `workspace_log`. The log's newest `seq` is the workspace's
//! revision: a process whose copy is older reloads before it saves, so
//! neither side overwrites the other, and the app reads the log to show other
//! processes' changes in its open windows.
use crate::workspace::Path;
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS workspace_log(seq INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, source TEXT NOT NULL, paths TEXT NOT NULL);";
/// Same limit as the app's own saves.
pub const LIMIT: usize = 20_000_000;
/// Log rows kept; older ones are only needed by a process that has been
/// asleep that long, and it reloads the whole body anyway.
const KEEP: i64 = 500;

/// The workspace as one process last read or saved it.
#[derive(Clone, Debug)]
pub struct Copy {
    pub body: Value,
    pub seq: i64,
}

/// The newest revision (0 before anything was logged).
pub fn head(c: &Connection) -> Result<i64, String> {
    c.query_row("SELECT COALESCE(MAX(seq), 0) FROM workspace_log", [], |r| r.get(0)).map_err(|e| e.to_string())
}

pub fn read_body(c: &Connection) -> Result<Value, String> {
    let raw: Option<String> = c.query_row("SELECT body FROM workspace WHERE id=1", [], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
    serde_json::from_str(raw.as_deref().unwrap_or("null")).map_err(|e| e.to_string())
}

/// The body and its revision, read together.
pub fn load(c: &Connection) -> Result<Copy, String> {
    c.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
    c.execute_batch("BEGIN").map_err(|e| e.to_string())?;
    let out = (|| -> Result<Copy, String> { Ok(Copy { seq: head(c)?, body: read_body(c)? }) })();
    let _ = c.execute_batch(if out.is_ok() { "COMMIT" } else { "ROLLBACK" });
    out
}

/// Changes logged after `seq` by sources other than `me`: (newest seq, paths).
pub fn others_since(c: &Connection, seq: i64, me: &str) -> Result<(i64, Vec<Path>), String> {
    let mut st = c.prepare("SELECT seq, source, paths FROM workspace_log WHERE seq > ?1 ORDER BY seq").map_err(|e| e.to_string())?;
    let rows = st
        .query_map([seq], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    let mut newest = seq;
    let mut paths: Vec<Path> = Vec::new();
    for (s, source, p) in rows {
        newest = newest.max(s);
        if source == me {
            continue;
        }
        for path in serde_json::from_str::<Vec<Path>>(&p).unwrap_or_default() {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    Ok((newest, paths))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Applies `f` to the newest workspace and saves it in one transaction.
/// `copy` is the caller's cached workspace: used when it is still the newest
/// revision, otherwise the body is read again first. `f` returns its result
/// and the paths it touched (one or two keys deep, as in workspace.rs). On an
/// error from `f`, or a body over the size limit, nothing is saved.
/// Returns `f`'s result and the saved copy.
pub fn change<T>(c: &Connection, source: &str, copy: Option<Copy>, f: impl FnOnce(&mut Value) -> Result<(T, Vec<Path>), String>) -> Result<(T, Copy), String> {
    c.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
    c.execute_batch("BEGIN IMMEDIATE").map_err(|e| e.to_string())?;
    let out = (|| -> Result<(T, Copy), String> {
        let seq = head(c)?;
        let mut body = match copy {
            Some(k) if k.seq == seq => k.body,
            _ => read_body(c)?,
        };
        let (out, paths) = f(&mut body)?;
        let text = body.to_string();
        if text.len() > LIMIT {
            return Err("Workspace exceeds 20 MB".to_string());
        }
        c.execute("INSERT INTO workspace(id,body) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET body=excluded.body", [text]).map_err(|e| e.to_string())?;
        c.execute(
            "INSERT INTO workspace_log(at, source, paths) VALUES(?1, ?2, ?3)",
            rusqlite::params![now_ms(), source, serde_json::to_string(&paths).map_err(|e| e.to_string())?],
        )
        .map_err(|e| e.to_string())?;
        let seq = c.last_insert_rowid();
        c.execute("DELETE FROM workspace_log WHERE seq <= ?1", [seq - KEEP]).map_err(|e| e.to_string())?;
        Ok((out, Copy { body, seq }))
    })();
    match &out {
        Ok(_) => c.execute_batch("COMMIT").map_err(|e| {
            let _ = c.execute_batch("ROLLBACK");
            e.to_string()
        })?,
        Err(_) => {
            let _ = c.execute_batch("ROLLBACK");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn db(name: &str) -> (std::path::PathBuf, Connection, Connection) {
        let p = std::env::temp_dir().join(format!("aperture-wsdb-{name}-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let a = Connection::open(&p).unwrap();
        a.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE workspace(id INTEGER PRIMARY KEY,body TEXT NOT NULL);").unwrap();
        a.execute("INSERT INTO workspace(id,body) VALUES(1,?1)", [json!({"watchlist": ["AAPL"], "notes": {}}).to_string()]).unwrap();
        let b = Connection::open(&p).unwrap();
        b.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        (p, a, b)
    }

    #[test]
    fn a_stale_copy_is_reloaded_so_neither_process_overwrites_the_other() {
        let (p, app, mcp) = db("stale");
        // The app loads and keeps its copy.
        let app_copy = load(&app).unwrap();
        // The MCP process adds a note.
        let (_, _) = change(&mcp, "mcp", None, |b| {
            b["notes"]["market:AAPL"] = json!("from claude");
            Ok(((), vec![vec!["notes".into(), "market:AAPL".into()]]))
        })
        .unwrap();
        // The app saves with its old copy: the note survives.
        let (_, saved) = change(&app, "app", Some(app_copy), |b| {
            b["watchlist"] = json!(["AAPL", "MSFT"]);
            Ok(((), vec![vec!["watchlist".into()]]))
        })
        .unwrap();
        assert_eq!(saved.body["notes"]["market:AAPL"], "from claude");
        assert_eq!(read_body(&app).unwrap()["watchlist"], json!(["AAPL", "MSFT"]));
        // The app sees only the other process's change.
        let (newest, paths) = others_since(&app, 0, "app").unwrap();
        assert_eq!(newest, saved.seq);
        assert_eq!(paths, vec![vec!["notes".to_string(), "market:AAPL".to_string()]]);
        assert_eq!(others_since(&app, saved.seq, "app").unwrap().1.len(), 0);
        drop((app, mcp));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_failed_change_saves_nothing() {
        let (p, a, _b) = db("fail");
        let before = load(&a).unwrap();
        let r: Result<((), Copy), String> = change(&a, "mcp", None, |b| {
            b["watchlist"] = json!([]);
            Err("no".into())
        });
        assert!(r.is_err());
        let after = load(&a).unwrap();
        assert_eq!(after.body, before.body);
        assert_eq!(after.seq, before.seq);
        drop(a);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn concurrent_writers_both_land() {
        let (p, a, b) = db("concurrent");
        let path = p.clone();
        let t = std::thread::spawn(move || {
            let c = Connection::open(&path).unwrap();
            c.busy_timeout(std::time::Duration::from_secs(10)).unwrap();
            for i in 0..25 {
                change(&c, "mcp", None, |b| {
                    b["notes"][format!("m{i}")] = json!(i);
                    Ok(((), vec![]))
                })
                .unwrap();
            }
        });
        a.busy_timeout(std::time::Duration::from_secs(10)).unwrap();
        let mut copy = Some(load(&a).unwrap());
        for i in 0..25 {
            let (_, k) = change(&a, "app", copy.take(), |b| {
                b["notes"][format!("a{i}")] = json!(i);
                Ok(((), vec![]))
            })
            .unwrap();
            copy = Some(k);
        }
        t.join().unwrap();
        let body = read_body(&b).unwrap();
        assert_eq!(body["notes"].as_object().unwrap().len(), 50);
        drop((a, b));
        let _ = std::fs::remove_file(p);
    }
}
