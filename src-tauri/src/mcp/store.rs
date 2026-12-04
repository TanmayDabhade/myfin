//! Where Aperture keeps its data, and read-only SQL over it.
//!
//! The query connection opens the app's database read-write (a WAL database
//! can't be read by a read-only connection that has to create its shared
//! memory file) and then makes itself read-only: `query_only`, plus an
//! authorizer that refuses ATTACH, DETACH and every PRAGMA that could turn
//! `query_only` back off. Each query runs under a deadline and can be
//! cancelled.
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub const IDENTIFIER: &str = "com.aperture.desktop";

/// The databases a query can read, by the schema name used in SQL.
pub const DATABASES: [(&str, &str, &str); 3] = [
    ("main", crate::legacy::DB, "Workspace (watchlists, loaded prices, paper accounts), the download cache and Quant Lab."),
    ("ref", "reference.sqlite", "SEC 13F institutional holdings and the world listing directory."),
    ("opt", "options.sqlite", "Recorded option-chain summaries, contracts and daily closes."),
];

/// Aperture's data folder, as the desktop app (Tauri's app_data_dir) uses it.
pub fn default_data_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("APERTURE_DATA_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(d));
    }
    let base = if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library").join("Application Support"))
    } else if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
    };
    base.map(|b| b.join(IDENTIFIER))
}

/// A stop signal for one tool call: cancelled by the client or past its deadline.
#[derive(Clone)]
pub struct Stop {
    pub cancelled: Arc<AtomicBool>,
    pub deadline: Instant,
}

impl Stop {
    pub fn new(seconds: u64) -> Self {
        Stop { cancelled: Arc::new(AtomicBool::new(false)), deadline: Instant::now() + std::time::Duration::from_secs(seconds) }
    }
    pub fn hit(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) || Instant::now() >= self.deadline
    }
    pub fn reason(&self) -> &'static str {
        if self.cancelled.load(Ordering::Relaxed) { "Cancelled." } else { "Timed out. Narrow the query or raise timeout_s." }
    }
}

const SAFE_PRAGMAS: [&str; 9] = ["table_info", "table_xinfo", "table_list", "index_list", "index_info", "index_xinfo", "foreign_key_list", "database_list", "collation_list"];

fn authorize(ctx: AuthContext<'_>) -> Authorization {
    match ctx.action {
        AuthAction::Attach { .. } | AuthAction::Detach { .. } => Authorization::Deny,
        AuthAction::Pragma { pragma_name, .. } => {
            if SAFE_PRAGMAS.contains(&pragma_name.to_ascii_lowercase().as_str()) {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        AuthAction::Function { function_name } if function_name.eq_ignore_ascii_case("load_extension") => Authorization::Deny,
        _ => Authorization::Allow,
    }
}

/// A read-only connection with the reference and options databases attached
/// when they exist.
pub fn open_read(dir: &Path) -> Result<Connection, String> {
    let main = dir.join(crate::legacy::DB);
    if !main.is_file() {
        return Err(format!("No Aperture data at {}. Open the Aperture app once so it creates its data, or pass --data <folder>.", dir.display()));
    }
    let c = Connection::open_with_flags(&main, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(|e| e.to_string())?;
    c.busy_timeout(std::time::Duration::from_secs(10)).map_err(|e| e.to_string())?;
    for (alias, file, _) in DATABASES.iter().skip(1) {
        let p = dir.join(file);
        if p.is_file() {
            c.execute(&format!("ATTACH DATABASE ?1 AS {alias}"), [p.to_string_lossy().as_ref()]).map_err(|e| e.to_string())?;
        }
    }
    c.pragma_update(None, "query_only", true).map_err(|e| e.to_string())?;
    c.authorizer(Some(authorize));
    Ok(c)
}

/// Which schema names are attached on this connection.
pub fn attached(c: &Connection) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(mut st) = c.prepare("SELECT name FROM pragma_database_list") {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
            out.extend(rows.filter_map(Result::ok).filter(|n| n != "temp"));
        }
    }
    out
}

fn cell(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => json!(format!("<blob {} bytes>", b.len())),
    }
}

fn param(v: &Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as S;
    match v {
        Value::Null => S::Null,
        Value::Bool(b) => S::Integer(*b as i64),
        Value::Number(n) => n.as_i64().map(S::Integer).unwrap_or_else(|| S::Real(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => S::Text(s.clone()),
        other => S::Text(other.to_string()),
    }
}

/// Result of one query: column names, rows (as arrays) and whether rows
/// were cut at `max_rows`.
#[derive(Debug)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub truncated: bool,
}

impl Rows {
    pub fn objects(&self) -> Value {
        Value::Array(
            self.rows
                .iter()
                .map(|r| {
                    let mut o = Map::new();
                    for (c, v) in self.columns.iter().zip(r) {
                        o.insert(c.clone(), v.clone());
                    }
                    Value::Object(o)
                })
                .collect(),
        )
    }
}

/// Runs one read-only statement. Only a single statement is accepted, so a
/// query can't hide a second one after a semicolon.
pub fn query(c: &Connection, sql: &str, params: &[Value], max_rows: usize, stop: &Stop) -> Result<Rows, String> {
    let sql = sql.trim().trim_end_matches(';').trim();
    if sql.is_empty() {
        return Err("Empty query".into());
    }
    if has_second_statement(sql) {
        return Err("One statement per query: remove the `;` and run the second one separately.".into());
    }
    let s = stop.clone();
    c.progress_handler(10_000, Some(move || s.hit()));
    let out = (|| {
        let mut st = c.prepare(sql).map_err(|e| sql_error(&e))?;
        if !st.readonly() {
            return Err("Only read-only queries (SELECT, WITH, read-only PRAGMA) are allowed.".to_string());
        }
        let columns: Vec<String> = st.column_names().iter().map(|s| s.to_string()).collect();
        let n = columns.len();
        let bound: Vec<rusqlite::types::Value> = params.iter().map(param).collect();
        let mut rows = st.query(rusqlite::params_from_iter(bound.iter())).map_err(|e| sql_error(&e))?;
        let mut out = Vec::new();
        let mut truncated = false;
        loop {
            let row = match rows.next() {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(e) => return Err(if stop.hit() { stop.reason().to_string() } else { sql_error(&e) }),
            };
            if out.len() >= max_rows {
                truncated = true;
                break;
            }
            out.push((0..n).map(|i| row.get_ref(i).map(cell).unwrap_or(Value::Null)).collect());
        }
        Ok(Rows { columns, rows: out, truncated })
    })();
    c.progress_handler(0, None::<fn() -> bool>);
    out.map_err(|e| if stop.hit() && e.contains("interrupt") { stop.reason().to_string() } else { e })
}

/// Whether a `;` outside quotes and comments separates statements. SQLite
/// would compile only the first and silently drop the rest.
fn has_second_statement(sql: &str) -> bool {
    let b = sql.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
            }
            b'[' => {
                while i < b.len() && b[i] != b']' {
                    i += 1;
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            b';' => return sql[i + 1..].trim().trim_start_matches(';').trim() != "",
            _ => {}
        }
        i += 1;
    }
    false
}

fn sql_error(e: &rusqlite::Error) -> String {
    let m = e.to_string();
    if m.contains("not authorized") {
        "Not allowed: queries are read-only (no ATTACH, DETACH or settings PRAGMAs).".into()
    } else if m.contains("attempt to write") {
        "Only read-only queries (SELECT, WITH, read-only PRAGMA) are allowed.".into()
    } else {
        m
    }
}

/// Tables and columns of every attached database, with row counts for the
/// small ones (counting the 13F position table would take seconds).
pub fn schema(c: &Connection) -> Result<Value, String> {
    let mut out = Vec::new();
    for db in attached(c) {
        let mut st = c
            .prepare(&format!("SELECT name, sql FROM {db}.sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"))
            .map_err(|e| e.to_string())?;
        let tables: Vec<(String, Option<String>)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())?.filter_map(Result::ok).collect();
        for (t, _) in tables {
            let mut cs = c.prepare(&format!("SELECT name, type, pk FROM pragma_table_info(?1, ?2)")).map_err(|e| e.to_string())?;
            let cols: Vec<String> = cs
                .query_map([t.as_str(), db.as_str()], |r| {
                    let (n, ty, pk): (String, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
                    Ok(format!("{n} {ty}{}", if pk > 0 { " PK" } else { "" }))
                })
                .map_err(|e| e.to_string())?
                .filter_map(Result::ok)
                .collect();
            out.push(json!({ "db": db, "table": t, "columns": cols }));
        }
    }
    Ok(Value::Array(out))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A data folder with the three databases and a little of everything.
    pub fn fixture(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aperture-mcp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let main = Connection::open(dir.join(crate::legacy::DB)).unwrap();
        main.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE workspace(id INTEGER PRIMARY KEY,body TEXT NOT NULL); CREATE TABLE cache(id TEXT PRIMARY KEY,body TEXT NOT NULL,stamp INTEGER NOT NULL); CREATE TABLE requests(provider TEXT NOT NULL,stamp INTEGER NOT NULL);").unwrap();
        main.execute_batch(crate::lab::SCHEMA).unwrap();
        let ws = json!({
            "marketAssets": {"AAPL": {"symbol":"AAPL","name":"Apple Inc","source":"Twelve Data","bars":[
                {"date":"2026-01-02","open":10.0,"high":11.0,"low":9.0,"close":10.0,"volume":100},
                {"date":"2026-01-05","open":10.0,"high":12.0,"low":10.0,"close":11.0,"volume":200},
                {"date":"2026-01-06","open":11.0,"high":12.0,"low":10.0,"close":12.1,"volume":300}]}},
            "assets": {"MSFT": {"symbol":"MSFT","bars":[{"date":"2025-01-01","open":1,"high":1,"low":1,"close":1,"volume":1}]}},
            "secCIK": {"AAPL": "0000320193"},
            "accounts": {"market": {"initial": 100000, "trades": []}},
            "notes": {"market:AAPL": "watch margins"}
        });
        main.execute("INSERT INTO workspace(id,body) VALUES(1,?1)", [ws.to_string()]).unwrap();
        main.execute("INSERT INTO cache(id,body,stamp) VALUES('quant:AAPL', ?1, 1)", [json!({"at":1,"data":{"beta":1.2}}).to_string()]).unwrap();
        main.execute(
            "INSERT INTO cache(id,body,stamp) VALUES('market:sp500', ?1, 1)",
            [json!({"source":"alpaca","tiles":[{"symbol":"AAPL","sector":"Information Technology","d1":0.01}]}).to_string()],
        )
        .unwrap();
        crate::lab::put(&main, "experiment", "e1", None, r#"{"name":"momentum"}"#, false, 1).unwrap();
        crate::lab::put(&main, "run", "r1", Some("e1"), r#"{"sharpe":1.1}"#, true, 2).unwrap();
        drop(main);
        let r = Connection::open(dir.join("reference.sqlite")).unwrap();
        crate::f13::init(&r).unwrap();
        crate::universe::init(&r).unwrap();
        r.execute_batch(
            "INSERT INTO listings(key,symbol,name,exchange,mic,country,currency,kind,cik,tier,source) VALUES('AAPL','AAPL','Apple Inc','NASDAQ','XNGS','United States','USD','Common Stock','0000320193',0,'twelve');
             INSERT INTO f13_filers(period,cik,accession,filed,name,city,state,reported_total,total,positions) VALUES(20260930,1067983,'0000950123-26-000001',20261114,'BERKSHIRE HATHAWAY INC','OMAHA','NE',1,300000000000,40);
             INSERT INTO f13_names(cusip,issuer,class,norm,period) VALUES('037833100','APPLE INC','COM','APPLE',20260930);
             INSERT INTO cusip_map(ticker,cusip,name,seen) VALUES('AAPL','037833100','APPLE INC',20261101);
             INSERT INTO f13_pos(cusip,period,cik,putcall,value,shares,sh_type,discretion,sole,shared,none,rank) VALUES('037833100',20260930,1067983,0,60000000000,280000000,0,0,280000000,0,0,1);",
        )
        .unwrap();
        drop(r);
        let o = crate::options::open(&dir.join("options.sqlite")).unwrap();
        o.execute("INSERT INTO daily_summary(underlying,date,source,atm30,spot) VALUES('AAPL','2026-01-06','alpaca',0.25,12.1)", []).unwrap();
        drop(o);
        dir
    }

    #[test]
    fn data_dir_follows_the_app_and_can_be_overridden() {
        let d = default_data_dir().unwrap();
        assert!(d.ends_with(IDENTIFIER) || std::env::var_os("APERTURE_DATA_DIR").is_some());
    }

    #[test]
    fn reads_across_databases_and_refuses_writes() {
        let dir = fixture("store");
        let c = open_read(&dir).unwrap();
        assert_eq!(attached(&c), vec!["main", "ref", "opt"]);
        let stop = Stop::new(10);
        let r = query(&c, "SELECT json_extract(body,'$.marketAssets.AAPL.name') AS n FROM workspace", &[], 10, &stop).unwrap();
        assert_eq!(r.rows[0][0], "Apple Inc");
        let r = query(&c, "SELECT symbol FROM ref.listings WHERE key=?1", &[json!("AAPL")], 10, &stop).unwrap();
        assert_eq!(r.objects()[0]["symbol"], "AAPL");
        for bad in [
            "DELETE FROM cache",
            "INSERT INTO requests VALUES('x',1)",
            "UPDATE workspace SET body='{}'",
            "DROP TABLE cache",
            "PRAGMA query_only=0",
            "PRAGMA journal_mode=DELETE",
            "ATTACH DATABASE '/etc/hosts' AS x",
            "SELECT 1; DELETE FROM cache",
            "CREATE TABLE t(x)",
        ] {
            assert!(query(&c, bad, &[], 10, &stop).is_err(), "{bad} should fail");
        }
        assert!(query(&c, "PRAGMA table_info(cache)", &[], 10, &stop).unwrap().rows.len() == 3);
        let n: i64 = c.query_row("SELECT COUNT(*) FROM cache", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "nothing was deleted");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn caps_rows_and_stops_runaway_queries() {
        let dir = fixture("limits");
        let c = open_read(&dir).unwrap();
        let r = query(&c, "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n LIMIT 50) SELECT x FROM n", &[], 10, &Stop::new(10)).unwrap();
        assert_eq!(r.rows.len(), 10);
        assert!(r.truncated);
        let stop = Stop::new(10);
        stop.cancelled.store(true, Ordering::Relaxed);
        let e = query(&c, "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n) SELECT count(*) FROM n", &[], 10, &stop).unwrap_err();
        assert_eq!(e, "Cancelled.");
        // The connection still works after an interrupted query.
        assert!(query(&c, "SELECT 1", &[], 10, &Stop::new(10)).is_ok());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn spots_a_second_statement_but_not_semicolons_in_text() {
        assert!(has_second_statement("SELECT 1; DELETE FROM cache"));
        assert!(!has_second_statement("SELECT ';' AS x"));
        assert!(!has_second_statement("SELECT 1 -- a; comment"));
        assert!(!has_second_statement("SELECT /* ; */ 1"));
        assert!(!has_second_statement("SELECT \"a;b\" FROM [x;y]"));
    }

    #[test]
    fn explains_a_missing_data_folder() {
        let e = open_read(Path::new("/definitely/not/here")).unwrap_err();
        assert!(e.contains("Open the Aperture app once"));
    }

    #[test]
    fn schema_lists_tables_from_every_database() {
        let dir = fixture("schema");
        let c = open_read(&dir).unwrap();
        let s = schema(&c).unwrap();
        let names: Vec<String> = s.as_array().unwrap().iter().map(|t| format!("{}.{}", t["db"].as_str().unwrap(), t["table"].as_str().unwrap())).collect();
        for want in ["main.workspace", "main.cache", "main.quant_lab", "ref.f13_pos", "ref.listings", "opt.daily_summary"] {
            assert!(names.contains(&want.to_string()), "{want} missing from {names:?}");
        }
        std::fs::remove_dir_all(dir).ok();
    }
}
