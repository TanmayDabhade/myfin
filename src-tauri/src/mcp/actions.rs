//! Changes an AI app may make in Aperture, when the user allows them:
//! paper trades, the watchlist, research-journal notes and price alerts.
//!
//! Nothing here is on by default. The user picks a level in Settings →
//! Connect AI (or `aperture --mcp-allow <level>`), saved in
//! `mcp-access.json`; the server only reads that file, so no tool can raise
//! its own access. Every change is one wsdb transaction, so the app (if it's
//! open) shows it in its windows within a couple of seconds, and nothing the
//! app saved meanwhile is overwritten. Trades go through the same ledger
//! checks as the app's own orders and are only ever simulated.
use super::api::Session;
use crate::ledger::{Account, Marks, Trade};
use crate::workspace::Path as WsPath;
use serde_json::{json, Value};
use std::path::Path;

pub const ACCESS_FILE: &str = "mcp-access.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Read only (the default).
    Off,
    /// Watchlist, notes and alerts.
    Research,
    /// Research, plus paper trades.
    Trade,
}

impl Level {
    pub fn parse(s: &str) -> Option<Level> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "read" | "readonly" => Level::Off,
            "research" | "notes" => Level::Research,
            "trade" | "trades" | "all" => Level::Trade,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Level::Off => "off",
            Level::Research => "research",
            Level::Trade => "trade",
        }
    }
}

pub fn level(dir: &Path) -> Level {
    std::fs::read_to_string(dir.join(ACCESS_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["changes"].as_str().and_then(Level::parse))
        .unwrap_or(Level::Off)
}

pub fn set_level(dir: &Path, l: Level) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(ACCESS_FILE), json!({ "changes": l.name() }).to_string()).map_err(|e| e.to_string())
}

/// `aperture --mcp-allow off|research|trade [--data <folder>]`.
pub fn cli(args: &[String]) -> i32 {
    let dir = args.iter().position(|a| a == "--data").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from).or_else(super::store::default_data_dir);
    let Some(dir) = dir.filter(|d| d.is_dir()) else {
        eprintln!("aperture --mcp-allow: can't find the data folder; pass --data <folder>");
        return 2;
    };
    let want = args.iter().position(|a| a == "--mcp-allow").and_then(|i| args.get(i + 1)).cloned().unwrap_or_default();
    let Some(l) = Level::parse(&want) else {
        eprintln!("Current: {}\nUsage: aperture --mcp-allow off|research|trade\n  off       read only (default)\n  research  AI apps may edit the watchlist, research notes and price alerts\n  trade     research, plus simulated paper trades", level(&dir).name());
        return if want.is_empty() { 0 } else { 2 };
    };
    match set_level(&dir, l) {
        Ok(()) => {
            println!("AI apps connected through MCP: {}", describe(l));
            0
        }
        Err(e) => {
            eprintln!("aperture --mcp-allow: {e}");
            1
        }
    }
}

pub fn describe(l: Level) -> &'static str {
    match l {
        Level::Off => "read only",
        Level::Research => "may edit the watchlist, research notes and price alerts",
        Level::Trade => "may edit the watchlist, research notes and price alerts, and place simulated paper trades",
    }
}

/// Refuses unless the user allowed `need`.
pub fn require(dir: &Path, need: Level) -> Result<(), String> {
    let have = level(dir);
    if have >= need {
        return Ok(());
    }
    Err(format!(
        "Not allowed: the user hasn't let AI apps {} in Aperture (now: {}). Ask them to choose \"{}\" under Settings → Connect AI → Changes AI apps can make, or to run `aperture --mcp-allow {}`. Don't retry until they have.",
        if need == Level::Trade { "place paper trades" } else { "make changes" },
        describe(have),
        if need == Level::Trade { "Research and paper trades" } else { "Research" },
        need.name()
    ))
}

fn ticker(s: &str) -> Result<String, String> {
    let t = s.trim().to_ascii_uppercase();
    if t.is_empty() || t.len() > 20 || !t.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || ".^_-".contains(c)) {
        return Err(format!("Invalid ticker {s:?}"));
    }
    Ok(t)
}

pub fn new_id() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::fill(&mut b);
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

fn now_iso() -> String {
    crate::providers::rfc3339(crate::fetch::now())
}

/// A workspace price entry, in the shape the app's own loader saves, for a
/// symbol the workspace doesn't hold yet: the app needs one to mark a
/// position or check an alert.
fn asset_from(sess: &mut Session, symbol: &str) -> Result<Option<Value>, String> {
    let held = sess.workspace_at(&["marketAssets", symbol])?;
    if held.is_object() && held["origin"] != "sample" && held["bars"].as_array().is_some_and(|b| !b.is_empty()) {
        return Ok(None);
    }
    let b = sess.bars(symbol, true)?;
    let source = b["source"].as_str().unwrap_or("").to_string();
    let origin = if source.starts_with("Alpha") { "alpha" } else { "twelve" };
    Ok(Some(json!({ "symbol": symbol, "name": symbol, "bars": b["bars"], "origin": origin, "source": source, "fetchedAt": b["fetchedAt"] })))
}

fn put_asset(body: &mut Value, symbol: &str, asset: Option<Value>, paths: &mut Vec<WsPath>) {
    let Some(a) = asset else { return };
    let present = body["marketAssets"].get(symbol).is_some_and(|x| x["origin"] != "sample" && x["bars"].as_array().is_some_and(|b| !b.is_empty()));
    if present {
        return;
    }
    if !body["marketAssets"].is_object() {
        body["marketAssets"] = json!({});
    }
    body["marketAssets"][symbol] = a;
    paths.push(vec!["marketAssets".into(), symbol.into()]);
}

fn save<T>(sess: &Session, f: impl FnOnce(&mut Value) -> Result<(T, Vec<WsPath>), String>) -> Result<T, String> {
    let p = sess.ctx.dir.join(crate::legacy::DB);
    if !p.is_file() {
        return Err(format!("No Aperture data at {}. Open the Aperture app once first.", sess.ctx.dir.display()));
    }
    let c = rusqlite::Connection::open(&p).map_err(|e| e.to_string())?;
    c.busy_timeout(std::time::Duration::from_secs(15)).map_err(|e| e.to_string())?;
    crate::wsdb::change(&c, "mcp", None, f).map(|(out, _)| out)
}

// ---- Paper trades -------------------------------------------------------------

/// A checked order, ready to confirm and place.
pub struct Order {
    pub trade: Trade,
    asset: Option<Value>,
    priced: String,
    pub summary: String,
    pub preview: Value,
}

pub fn prepare_trade(sess: &mut Session, a: &Value) -> Result<Order, String> {
    let raw = a["symbol"].as_str().unwrap_or("").trim().to_ascii_uppercase();
    let occ = crate::options::parse_occ(&raw).filter(|c| c.symbol == raw.trim_start_matches("O:"));
    let option = occ.is_some();
    let symbol = match &occ {
        Some(c) => c.symbol.clone(),
        None => ticker(&raw)?,
    };
    let side = a["side"].as_str().unwrap_or("").to_ascii_lowercase();
    if side != "buy" && side != "sell" {
        return Err("side must be buy or sell".into());
    }
    let qty = a["qty"].as_f64().filter(|q| q.is_finite() && *q > 0.0).ok_or("qty must be a positive number")?;
    if option && qty.fract() != 0.0 {
        return Err("Option orders are whole contracts.".into());
    }
    let reason = a["reason"].as_str().unwrap_or("").trim().to_string();
    if reason.is_empty() {
        return Err("reason is required: one or two sentences on why, saved with the trade".into());
    }
    let reason: String = reason.chars().filter(|c| !c.is_control() || *c == '\n').take(500).collect();
    let priced = occ.as_ref().map(|c| c.root.clone()).unwrap_or_else(|| symbol.clone());
    let asset = asset_from(sess, &priced)?;
    let bars = match &asset {
        Some(x) => x["bars"].clone(),
        None => sess.workspace_at(&["marketAssets", priced.as_str(), "bars"])?,
    };
    let last = bars.as_array().and_then(|b| b.last()).cloned().unwrap_or(Value::Null);
    let (price, price_note) = match a["price"].as_f64() {
        Some(p) if p.is_finite() && p > 0.0 => (p, "the price given".to_string()),
        Some(_) => return Err("price must be positive".into()),
        None if option => return Err("price is required for options: the premium per share, e.g. from ap.options.chain".into()),
        None => {
            let c = last["close"].as_f64().filter(|c| *c > 0.0).ok_or(format!("No stored close for {symbol}; give a price"))?;
            (c, format!("the last stored close ({})", last["date"].as_str().unwrap_or("?")))
        }
    };
    let fee = match a["fee"].as_f64() {
        Some(f) if f.is_finite() && f >= 0.0 => f,
        Some(_) => return Err("fee must be 0 or more".into()),
        None if option => (0.65 * qty * 100.0).round() / 100.0,
        None => 0.0,
    };
    let trade = Trade {
        id: new_id(),
        symbol: symbol.clone(),
        side: side.clone(),
        qty,
        price,
        fee,
        date: now_iso(),
        note: reason.clone(),
        source: "mcp".into(),
        instrument: option.then(|| "option".to_string()),
        multiplier: option.then_some(100.0),
        iv: None,
    };
    let mut account: Account = serde_json::from_value(sess.workspace("accounts.market")?).map_err(|_| "The paper account isn't set up yet. Open Aperture once first.".to_string())?;
    let (cash0, held0, _) = account.position(&symbol);
    account.append_with(trade.clone(), &Marks::default())?;
    let (cash1, held1, avg1) = account.position(&symbol);
    let mult = if option { 100.0 } else { 1.0 };
    let gross = qty * price * mult;
    let r2 = |x: f64| (x * 100.0).round() / 100.0;
    let summary = format!(
        "{} {} {}{} at ${} ({}), fee ${}: {} ${}. Paper cash ${} → ${}; position {} → {}.",
        side.to_uppercase(),
        qty,
        symbol,
        if option { " contract(s)" } else { "" },
        price,
        price_note,
        fee,
        if side == "buy" { "cost" } else { "proceeds" },
        r2(gross + if side == "buy" { fee } else { -fee }),
        r2(cash0),
        r2(cash1),
        held0,
        held1
    );
    let stale = last["date"].as_str().filter(|d| a["price"].is_null() && *d < crate::providers::ymd(crate::fetch::now() - 5 * 86400).as_str()).map(|d| format!("The last stored close is from {d}; pass a price or refresh prices in Aperture for a current fill."));
    let preview = json!({
        "order": { "symbol": symbol, "side": side, "qty": qty, "price": price, "priceFrom": price_note, "fee": fee, "instrument": if option { "option" } else { "stock" }, "reason": reason },
        "cashBefore": r2(cash0), "cashAfter": r2(cash1),
        "positionBefore": held0, "positionAfter": held1, "avgCostAfter": r2(avg1),
        "warning": stale,
        "simulated": true
    });
    Ok(Order { trade, asset, priced, summary, preview })
}

pub fn place_trade(sess: &Session, o: Order) -> Result<Value, String> {
    let Order { trade, asset, priced, preview, .. } = o;
    let id = trade.id.clone();
    save(sess, move |body| {
        let mut paths = vec![vec!["accounts".to_string(), "market".to_string()]];
        put_asset(body, &priced, asset, &mut paths);
        let mut account: Account = serde_json::from_value(body["accounts"]["market"].clone()).map_err(|e| e.to_string())?;
        account.append_with(trade, &Marks::default())?;
        body["accounts"]["market"] = serde_json::to_value(account).map_err(|e| e.to_string())?;
        Ok(((), paths))
    })?;
    let mut out = preview;
    out["placed"] = json!(true);
    out["id"] = json!(id);
    out["note"] = json!("Recorded in the Aperture paper account (simulation, no real order). It shows on the Trade and Portfolio pages.");
    Ok(out)
}

// ---- Watchlist, notes, alerts ---------------------------------------------------

pub fn watchlist(sess: &mut Session, a: &Value) -> Result<Value, String> {
    let list = |k: &str| -> Result<Vec<String>, String> { a[k].as_array().map(|x| x.iter().map(|s| ticker(s.as_str().unwrap_or(""))).collect()).unwrap_or(Ok(vec![])) };
    let (add, remove) = (list("add")?, list("remove")?);
    if add.len() + remove.len() > 25 {
        return Err("At most 25 tickers per call".into());
    }
    let mut assets = Vec::new();
    let mut failed = Vec::new();
    for s in &add {
        match asset_from(sess, s) {
            Ok(x) => assets.push((s.clone(), x)),
            Err(e) => failed.push(format!("{s}: {e}")),
        }
    }
    let now = save(sess, |body| {
        let mut paths = vec![vec!["watchlist".to_string()]];
        let mut w: Vec<String> = body["watchlist"].as_array().map(|x| x.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default();
        w.retain(|s| !remove.contains(s));
        for (s, asset) in assets {
            put_asset(body, &s, asset, &mut paths);
            if !w.contains(&s) {
                w.push(s);
            }
        }
        body["watchlist"] = json!(w);
        Ok((w, paths))
    })?;
    Ok(json!({ "watchlist": now, "notAdded": failed }))
}

pub fn note(sess: &mut Session, a: &Value, client: &str) -> Result<Value, String> {
    let symbol = ticker(a["symbol"].as_str().unwrap_or(""))?;
    let text: String = a["text"].as_str().unwrap_or("").trim().chars().filter(|c| !c.is_control() || *c == '\n').collect();
    if text.is_empty() {
        return Err("text is required".into());
    }
    if text.chars().count() > 4000 {
        return Err("text is longer than 4000 characters; summarize it".into());
    }
    let key = format!("market:{symbol}");
    let stamp = format!("— {client} · {}", crate::providers::ymd(crate::fetch::now()));
    let len = save(sess, |body| {
        if !body["notes"].is_object() {
            body["notes"] = json!({});
        }
        let old = body["notes"][&key].as_str().unwrap_or("").trim_end().to_string();
        let new = if old.is_empty() { format!("{stamp}\n{text}") } else { format!("{old}\n\n{stamp}\n{text}") };
        let n = new.chars().count();
        body["notes"][&key] = json!(new);
        Ok((n, vec![vec!["notes".to_string(), key.clone()]]))
    })?;
    Ok(json!({ "symbol": symbol, "appended": true, "journalChars": len, "note": "Added to the end of the stock's research journal (DES). Earlier text is kept." }))
}

pub fn alert(sess: &mut Session, a: &Value) -> Result<Value, String> {
    let action = a["action"].as_str().unwrap_or("list");
    let current = |sess: &mut Session| -> Result<Value, String> {
        let all = sess.workspace("alerts")?;
        Ok(json!(all.as_array().into_iter().flatten().filter(|x| x["mode"] == "market").cloned().collect::<Vec<_>>()))
    };
    match action {
        "list" => Ok(json!({ "alerts": current(sess)? })),
        "add" => {
            let symbol = ticker(a["symbol"].as_str().unwrap_or(""))?;
            let direction = a["direction"].as_str().unwrap_or("");
            if direction != "above" && direction != "below" {
                return Err("direction must be above or below".into());
            }
            let target = a["target"].as_f64().filter(|t| t.is_finite() && *t > 0.0).ok_or("target must be a positive price")?;
            let asset = asset_from(sess, &symbol)?;
            let id = new_id();
            let alert = json!({ "id": id, "symbol": symbol, "target": target, "direction": direction, "mode": "market", "triggered": false });
            save(sess, |body| {
                let mut paths = vec![vec!["alerts".to_string()]];
                put_asset(body, &symbol, asset, &mut paths);
                if !body["alerts"].is_array() {
                    body["alerts"] = json!([]);
                }
                let list = body["alerts"].as_array_mut().unwrap();
                if list.len() >= 200 {
                    return Err("There are already 200 alerts; remove some first".into());
                }
                list.push(alert.clone());
                Ok(((), paths))
            })?;
            Ok(json!({ "added": alert, "note": "Aperture checks alerts against the latest stored close whenever it updates prices." }))
        }
        "remove" => {
            let id = a["id"].as_str().unwrap_or("").to_string();
            if id.is_empty() {
                return Err("id is required (from action list)".into());
            }
            let removed = save(sess, |body| {
                let list = body["alerts"].as_array_mut().ok_or("No alerts")?;
                let n = list.len();
                list.retain(|x| !(x["id"] == id.as_str() && x["mode"] == "market"));
                if n == list.len() {
                    return Err(format!("No alert with id {id}"));
                }
                Ok(((), vec![vec!["alerts".to_string()]]))
            });
            removed?;
            Ok(json!({ "removed": id }))
        }
        _ => Err("action must be list, add or remove".into()),
    }
}
