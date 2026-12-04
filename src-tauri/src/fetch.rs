//! Cached, budgeted provider and SEC requests, shared by the desktop app and
//! the MCP server (`aperture --mcp`). Both processes write to the same
//! `cache` and `requests` tables, so a free-plan budget holds however many
//! of them are running.
use crate::providers::{self, Credentials};
use crate::sec;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::sync::Mutex;

/// Queues that keep requests to one kind of provider in order. Slow free
/// plans (Alpha Vantage waits 13 s between calls) must not hold up the fast
/// ones, so Finnhub and Alpaca queue separately, and SEC has its own limit.
#[derive(Default)]
pub struct Gates {
    pub slow: tokio::sync::Mutex<()>,
    pub fast: tokio::sync::Mutex<()>,
    pub sec: tokio::sync::Mutex<()>,
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Whether a cached response can be served. `force` (new data is known to
/// exist) skips the normal lifetime but still reuses anything under 10
/// minutes old, so a burst of refreshes never hammers a provider.
pub fn fresh(stamp: i64, ttl: i64, force: bool, now: i64) -> bool {
    let age = now - stamp;
    age < if force { ttl.min(600) } else { ttl }
}

fn cached(db: &Mutex<Connection>, key: &str) -> Result<Option<(String, i64)>, String> {
    let db = db.lock().map_err(|_| "Database unavailable")?;
    db.query_row("SELECT body,stamp FROM cache WHERE id=?1", [key], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(|e| e.to_string())
}

fn store(db: &Mutex<Connection>, key: &str, data: &Value, ts: i64) -> Result<(), String> {
    db.lock()
        .map_err(|_| "Database unavailable")?
        .execute(
            "INSERT INTO cache(id,body,stamp) VALUES(?1,?2,?3) ON CONFLICT(id) DO UPDATE SET body=excluded.body,stamp=excluded.stamp",
            params![key, data.to_string(), ts],
        )
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn served(body: &str, stamp: i64, provider: &str, stale: Option<&str>) -> Result<Value, String> {
    let data: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let mut out = json!({ "data": data, "fetchedAt": stamp, "cached": true, "provider": provider });
    if let Some(warning) = stale {
        out["stale"] = json!(true);
        out["warning"] = json!(warning);
    }
    Ok(out)
}

/// The key for a provider as its request needs it: Alpaca takes "ID:SECRET".
pub fn provider_key(keys: &Credentials, provider: &str) -> String {
    let k = keys.get(provider).to_string();
    if provider == "alpaca" {
        let secret = keys.get("alpacasecret");
        if k.is_empty() || secret.is_empty() { String::new() } else { format!("{k}:{secret}") }
    } else {
        k
    }
}

/// One provider dataset, from the cache when it is fresh enough, otherwise
/// downloaded inside the provider's free-plan budget. A failed download falls
/// back to the saved copy, marked stale.
pub async fn provider(db: &Mutex<Connection>, http: &reqwest::Client, gates: &Gates, keys: &Credentials, provider: &str, kind: &str, symbol: &str, force: bool) -> Result<Value, String> {
    providers::validate(provider, kind, symbol)?;
    let gate = if provider == "finnhub" || provider == "alpaca" { &gates.fast } else { &gates.slow };
    let _guard = gate.lock().await;
    let rules = providers::budget(provider);
    let cache_key = format!("{provider}:{kind}:{symbol}");
    let saved = cached(db, &cache_key)?;
    if let Some((body, stamp)) = &saved {
        if fresh(*stamp, providers::ttl(provider, kind), force, now()) {
            return served(body, *stamp, provider, None);
        }
    }
    let key = provider_key(keys, provider);
    if key.is_empty() {
        let what = if provider == "alpaca" { "Alpaca key ID and secret" } else { providers::display_name(provider) };
        return Err(format!("No {what} yet. Add it in Settings → Data sources."));
    }
    let (count, last): (i64, i64) = {
        let db = db.lock().map_err(|_| "Database unavailable")?;
        let count = db
            .query_row("SELECT COUNT(*) FROM requests WHERE provider=?1 AND stamp>?2", params![provider, now() - 86400], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        let last = db
            .query_row("SELECT COALESCE(MAX(stamp),0) FROM requests WHERE provider=?1", [provider], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        (count, last)
    };
    if count >= rules.daily {
        let msg = format!("Daily free-plan limit reached ({} requests). Showing saved data; new downloads resume within 24 hours.", rules.daily);
        return match saved {
            Some((body, stamp)) => served(&body, stamp, provider, Some(&msg)),
            None => Err(msg),
        };
    }
    // Space requests to respect per-minute limits instead of failing them.
    let wait = rules.gap - (now() - last);
    if wait > 0 {
        tokio::time::sleep(std::time::Duration::from_secs(wait as u64)).await;
    }
    let ts = now();
    db.lock()
        .map_err(|_| "Database unavailable")?
        .execute("INSERT INTO requests(provider,stamp) VALUES(?1,?2)", params![provider, ts])
        .map_err(|e| e.to_string())?;
    let req = providers::request(provider, kind, symbol, &key, ts);
    let result: Result<Value, String> = async {
        let mut call = http.get(&req.url).query(&req.query);
        for (name, value) in &req.headers {
            call = call.header(name.as_str(), value.as_str());
        }
        let resp = call.send().await.map_err(|_| "Could not reach the provider. Check your internet connection.".to_string())?;
        let status = resp.status().as_u16();
        let body = resp.text().await.map_err(|_| "Could not read provider response".to_string())?;
        providers::interpret(provider, kind, status, &body, &key)
    }
    .await;
    match result {
        Ok(data) => {
            store(db, &cache_key, &data, ts)?;
            Ok(json!({ "data": data, "fetchedAt": ts, "cached": false, "provider": provider }))
        }
        Err(error) => match saved {
            Some((body, stamp)) => served(&body, stamp, provider, Some(&error)),
            None => Err(error),
        },
    }
}

/// SEC EDGAR data. Keyless; documents and the company directory need the
/// user's contact email, which is sent only to sec.gov.
#[allow(clippy::too_many_arguments)]
pub async fn sec(db: &Mutex<Connection>, http: &reqwest::Client, gates: &Gates, contact: &str, kind: &str, cik: &str, accession: &str, doc: &str, force: bool) -> Result<Value, String> {
    let (url, needs_contact, ttl) = sec::resource(kind, cik, accession, doc)?;
    let cache_key = format!("sec:{url}");
    let saved = cached(db, &cache_key)?;
    if let Some((body, stamp)) = &saved {
        if fresh(*stamp, ttl, force, now()) {
            return served(body, *stamp, "sec", None);
        }
    }
    if needs_contact && contact.is_empty() {
        return Err("SEC asks automated tools for a contact email before serving filing documents. Add yours in Settings → Data sources.".into());
    }
    let _guard = gates.sec.lock().await;
    // SEC allows 10 requests per second; stay well under it.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let result: Result<Value, String> = async {
        let resp = http
            .get(&url)
            .header(reqwest::header::USER_AGENT, sec::user_agent(contact))
            .send()
            .await
            .map_err(|_| "Could not reach SEC EDGAR. Check your internet connection.".to_string())?;
        let status = resp.status().as_u16();
        let body = resp.text().await.map_err(|_| "Could not read SEC response".to_string())?;
        sec::interpret(kind, status, &body)
    }
    .await;
    let ts = now();
    match result {
        Ok(data) => {
            store(db, &cache_key, &data, ts)?;
            Ok(json!({ "data": data, "fetchedAt": ts, "cached": false, "provider": "sec" }))
        }
        Err(error) => match saved {
            Some((body, stamp)) => served(&body, stamp, "sec", Some(&error)),
            None => Err(error),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Mutex<Connection> {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE cache(id TEXT PRIMARY KEY,body TEXT NOT NULL,stamp INTEGER NOT NULL);CREATE TABLE requests(provider TEXT NOT NULL,stamp INTEGER NOT NULL);").unwrap();
        Mutex::new(c)
    }

    #[test]
    fn freshness_honours_force_but_never_under_ten_minutes() {
        assert!(fresh(1000, 3600, false, 1000 + 3599));
        assert!(!fresh(1000, 3600, false, 1000 + 3600));
        assert!(fresh(1000, 3600, true, 1000 + 599));
        assert!(!fresh(1000, 3600, true, 1000 + 600));
        assert!(!fresh(1000, 300, true, 1000 + 300));
    }

    #[test]
    fn alpaca_needs_both_halves_of_its_key() {
        let mut k = Credentials::default();
        k.set("alpaca", "ID123456".into()).unwrap();
        assert_eq!(provider_key(&k, "alpaca"), "");
        k.set("alpacasecret", "SECRET123456".into()).unwrap();
        assert_eq!(provider_key(&k, "alpaca"), "ID123456:SECRET123456");
    }

    #[test]
    fn serves_fresh_cache_without_a_key_and_explains_a_missing_key() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let d = db();
        let http = reqwest::Client::new();
        let gates = Gates::default();
        let keys = Credentials::default();
        let err = rt.block_on(provider(&d, &http, &gates, &keys, "twelve", "TIME_SERIES", "AAPL", false)).unwrap_err();
        assert!(err.contains("No Twelve Data"), "{err}");
        store(&d, "twelve:TIME_SERIES:AAPL", &json!({"values":[1]}), now()).unwrap();
        let v = rt.block_on(provider(&d, &http, &gates, &keys, "twelve", "TIME_SERIES", "AAPL", false)).unwrap();
        assert_eq!(v["cached"], true);
        assert_eq!(v["data"]["values"][0], 1);
        // An old copy is not served as fresh; without a key the error stands.
        store(&d, "twelve:TIME_SERIES:AAPL", &json!({"values":[2]}), now() - 100_000).unwrap();
        assert!(rt.block_on(provider(&d, &http, &gates, &keys, "twelve", "TIME_SERIES", "AAPL", false)).is_err());
        assert!(rt.block_on(provider(&d, &http, &gates, &keys, "twelve", "OVERVIEW", "AAPL", false)).unwrap_err().contains("Unsupported"));
    }

    #[test]
    fn sec_documents_need_a_contact_unless_cached() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let d = db();
        let http = reqwest::Client::new();
        let gates = Gates::default();
        let err = rt.block_on(sec(&d, &http, &gates, "", "document", "320193", "0000320193-26-000026", "aapl-20260926.htm", false)).unwrap_err();
        assert!(err.contains("contact email"), "{err}");
        store(&d, "sec:https://www.sec.gov/Archives/edgar/data/320193/000032019326000026/aapl-20260926.htm", &json!({"text":"hi"}), now()).unwrap();
        let v = rt.block_on(sec(&d, &http, &gates, "", "document", "320193", "0000320193-26-000026", "aapl-20260926.htm", false)).unwrap();
        assert_eq!(v["data"]["text"], "hi");
    }
}
