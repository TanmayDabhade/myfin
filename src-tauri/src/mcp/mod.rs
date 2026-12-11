//! Aperture's MCP server: `aperture --mcp [--data <folder>]`.
//!
//! Speaks the Model Context Protocol over stdin/stdout (one JSON-RPC message
//! per line; nothing else is ever written to stdout). Three core tools, built
//! for code execution rather than one call per fact:
//! - aperture_run: a JavaScript program against the `ap` data API, returning
//!   only its result (sandbox.rs, api.rs);
//! - aperture_sql: one read-only SQL query (store.rs);
//! - aperture_docs: the reference, read on demand (docs.rs).
//!
//! Plus quick tools (aperture_stock, aperture_compare, ...) for common
//! questions and for clients whose models don't write programs well: each is
//! a built-in program from recipes.js run through the same sandbox.
//! `--tools core` (or APERTURE_MCP_TOOLS=core) serves only the core three.
//!
//! Change tools (aperture_trade, aperture_watchlist, aperture_note,
//! aperture_alert) work only at the level the user chose in the app
//! (actions.rs). On stdio, a client that supports elicitation is asked to
//! confirm each paper trade with the user.
//!
//! Requests run concurrently; `notifications/cancelled` stops a running
//! call; every call has a deadline. Data is read where the desktop app keeps
//! it, and downloads share the app's cache and free-plan budgets.
pub mod actions;
pub mod api;
pub mod clients;
pub mod docs;
pub mod oauth;
pub mod quantlab;
pub mod remote;
pub mod sandbox;
pub mod store;

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use store::Stop;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

/// Newest first; the client's version is echoed when it is one of these.
pub const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_LINE: usize = 8 * 1024 * 1024;
const MAX_CODE: usize = 200_000;
const RECIPES: &str = include_str!("recipes.js");

pub struct Server {
    pub ctx: Arc<api::Ctx>,
    running: Mutex<HashMap<String, Arc<AtomicBool>>>,
    log: Option<PathBuf>,
    /// Serve only aperture_run, aperture_sql and aperture_docs.
    core_only: bool,
    /// Messages to the client, for requests the server starts (stdio only).
    outbound: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>,
    /// Server-started requests waiting for the client's answer.
    pending: Mutex<HashMap<String, tokio::sync::oneshot::Sender<Value>>>,
    next_id: AtomicU64,
    /// The connected client's name and whether it can ask the user (elicitation).
    client: Mutex<(String, bool)>,
}

/// Entry point for `aperture --mcp`. Returns the process exit code.
pub fn main(args: &[String]) -> i32 {
    let dir = args.iter().position(|a| a == "--data").and_then(|i| args.get(i + 1)).map(PathBuf::from).or_else(store::default_data_dir);
    let Some(dir) = dir else {
        eprintln!("aperture --mcp: can't find the data folder; pass --data <folder>");
        return 2;
    };
    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("aperture --mcp: {e}");
            return 1;
        }
    };
    let ctx = api::Ctx::new(dir.clone(), rt.handle().clone());
    let log = dir.is_dir().then(|| dir.join("mcp.log"));
    if let Some(l) = &log {
        // Keep the log small: start over past 1 MB.
        if std::fs::metadata(l).map(|m| m.len() > 1_000_000).unwrap_or(false) {
            let _ = std::fs::remove_file(l);
        }
    }
    let core_only = args.iter().position(|a| a == "--tools").and_then(|i| args.get(i + 1)).map(String::as_str) == Some("core") || std::env::var("APERTURE_MCP_TOOLS").map(|v| v == "core").unwrap_or(false);
    let server = Server::new(ctx, log, core_only);
    server.note(&format!("start {} data={}", env!("CARGO_PKG_VERSION"), dir.display()));
    rt.block_on(serve(server.clone()));
    server.note("stop");
    0
}

async fn serve(server: Arc<Server>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    if let Ok(mut o) = server.outbound.lock() {
        *o = Some(tx.clone());
    }
    let writer = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(line) = rx.recv().await {
            if out.write_all(line.as_bytes()).await.is_err() || out.write_all(b"\n").await.is_err() || out.flush().await.is_err() {
                break;
            }
        }
    });
    let mut reader = tokio::io::BufReader::with_capacity(64 * 1024, tokio::io::stdin());
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if buf.len() > MAX_LINE {
            let _ = tx.send(error(Value::Null, -32600, "Message too large").to_string());
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                let _ = tx.send(error(Value::Null, -32700, "Parse error").to_string());
                continue;
            }
        };
        // Batches came and went in the 2025-03-26 revision; answer them anyway.
        let items = match msg {
            Value::Array(a) => a,
            one => vec![one],
        };
        for m in items {
            let (server, tx) = (server.clone(), tx.clone());
            tokio::spawn(async move {
                if let Some(reply) = server.handle(m).await {
                    let _ = tx.send(reply.to_string());
                }
            });
        }
    }
    // stdin closed: let running calls finish their replies, briefly.
    for flag in server.running.lock().map(|m| m.values().cloned().collect::<Vec<_>>()).unwrap_or_default() {
        flag.store(true, Ordering::Relaxed);
    }
    drop(tx);
    if let Ok(mut o) = server.outbound.lock() {
        o.take();
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), writer).await;
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn reply(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn text_result(text: String, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

/// The core tools, then the quick tools unless `core_only`.
pub fn tools(core_only: bool) -> Value {
    let mut all = core_tools();
    if !core_only {
        for more in [quick_tools(), change_tools()] {
            if let (Value::Array(a), Value::Array(q)) = (&mut all, more) {
                a.extend(q);
            }
        }
    }
    all
}

fn quick(name: &str, title: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    let mut props = properties;
    if ["aperture_stock", "aperture_compare", "aperture_portfolio", "aperture_macro"].contains(&name) {
        props["fetch"] = json!({ "type": "boolean", "description": "Download missing prices through the user's keys (default true). false = stored data only." });
    }
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": { "type": "object", "properties": props, "required": required, "additionalProperties": false },
        "annotations": { "title": title, "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": true }
    })
}

fn quick_tools() -> Value {
    let syms = json!({ "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 25, "description": "Tickers, e.g. [\"AAPL\", \"MSFT\"]" });
    json!([
        quick("aperture_stock", "Stock brief", docs::Q_STOCK, json!({
            "symbol": { "type": "string", "description": "Ticker, e.g. NVDA" },
            "sections": { "type": "array", "items": { "type": "string", "enum": ["price", "fundamentals", "holders", "filings", "options", "quant", "notes"] }, "description": "Only these parts (default all)." }
        }), &["symbol"]),
        quick("aperture_compare", "Compare stocks", docs::Q_COMPARE, json!({
            "symbols": syms,
            "days": { "type": "integer", "minimum": 20, "maximum": 2520, "description": "Trading days in the window (default 252)." },
            "benchmark": { "type": "string", "description": "Benchmark ticker (default SPY; empty for none)." }
        }), &["symbols"]),
        quick("aperture_holders", "Institutional holders (13F)", docs::Q_HOLDERS, json!({
            "ticker": { "type": "string", "description": "Ticker, e.g. AAPL" },
            "period": { "type": "string", "description": "Quarter end YYYY-MM-DD (default newest complete)." },
            "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Rows per table (default 15)." }
        }), &["ticker"]),
        quick("aperture_fund", "Fund portfolio (13F)", docs::Q_FUND, json!({
            "query": { "type": "string", "description": "Part of the manager's name, e.g. berkshire" },
            "cik": { "type": "string", "description": "SEC CIK, instead of query." },
            "period": { "type": "string", "description": "Quarter end YYYY-MM-DD (default newest)." },
            "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Rows per table (default 15)." }
        }), &[]),
        quick("aperture_filings", "SEC filings", docs::Q_FILINGS, json!({
            "ticker": { "type": "string", "description": "Ticker or CIK" },
            "forms": { "type": "array", "items": { "type": "string" }, "description": "Form types, e.g. [\"10-K\", \"8-K\"] (default all)." },
            "limit": { "type": "integer", "minimum": 1, "maximum": 40, "description": "Filings listed (default 15)." },
            "search": { "type": "string", "description": "Word, phrase or regex to find in the newest matching filing's text." },
            "searchForm": { "type": "string", "description": "Which form to search, e.g. 10-K (default the newest listed)." },
            "passages": { "type": "integer", "minimum": 1, "maximum": 20, "description": "Passages returned (default 6)." }
        }), &["ticker"]),
        quick("aperture_portfolio", "Paper portfolio review", docs::Q_PORTFOLIO, json!({
            "account": { "type": "string", "enum": ["market", "sample"], "description": "Which paper account (default market)." }
        }), &[]),
        quick("aperture_macro", "Macro snapshot (FRED)", docs::Q_MACRO, json!({
            "series": { "type": "array", "items": { "type": "string" }, "description": "FRED series ids (default rates, inflation, jobs, VIX, oil, credit spread)." }
        }), &[]),
        quick("aperture_search", "Find a security", docs::Q_SEARCH, json!({
            "query": { "type": "string", "description": "Ticker or company name" },
            "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Results (default 12)." }
        }), &["query"])
    ])
}

fn change(name: &str, title: &str, description: &str, properties: Value, required: &[&str], destructive: bool) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required, "additionalProperties": false },
        "annotations": { "title": title, "readOnlyHint": false, "destructiveHint": destructive, "idempotentHint": false, "openWorldHint": false }
    })
}

/// Tools that change the workspace. Listed always, so the model can tell
/// the user how to allow them; they refuse until the user has.
fn change_tools() -> Value {
    let syms = json!({ "type": "array", "items": { "type": "string" }, "maxItems": 25, "description": "Tickers" });
    json!([
        change("aperture_backtest", "Backtest a strategy (Quant Lab)", docs::T_BACKTEST, json!({
            "symbol": { "type": "string", "description": "Ticker, e.g. AAPL" },
            "template": { "type": "string", "description": "A Quant Lab template id (default price_sma). ap.lab.templates() in aperture_run lists them with their parameter ranges." },
            "params": { "type": "object", "description": "Template parameters, e.g. {\"period\": 50}; missing ones take the template's defaults." },
            "strategy": { "type": "object", "description": "Instead of a template: a strategy in the Quant Lab DSL (aperture_docs topic api, under ap.lab.backtest)." },
            "sweep": { "type": "object", "description": "Instead: a parameter sweep, {template, ranges: {param: {from, to, step}}}." },
            "benchmark": { "type": "string", "description": "Default SPY." },
            "cash": { "type": "number", "description": "Starting cash (default 100000)." },
            "commissionBps": { "type": "number", "description": "Default 1." },
            "slippageBps": { "type": "number", "description": "Default 5." },
            "folds": { "type": "integer", "minimum": 1, "maximum": 10, "description": "Walk-forward folds in validation (default 4)." },
            "minTrades": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Closed trades needed to rank (default 5)." },
            "budget": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "Most sweep candidates (default 300)." },
            "top": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Sweep rows returned (default 10)." },
            "save": { "type": "boolean", "description": "Save it as a Quant Lab experiment the user can open in the app (needs Research access)." }
        }), &["symbol"], false),
        change("aperture_trade", "Paper trade", docs::T_TRADE, json!({
            "symbol": { "type": "string", "description": "Ticker, or an OCC option symbol such as AAPL261218C00250000" },
            "side": { "type": "string", "enum": ["buy", "sell"] },
            "qty": { "type": "number", "description": "Shares, or whole option contracts" },
            "price": { "type": "number", "description": "Fill price per share (option: premium per share). Default for shares: the last stored close." },
            "fee": { "type": "number", "description": "Commission in USD (default 0 for shares, 0.65 per option contract)." },
            "reason": { "type": "string", "description": "Why: one or two sentences, saved with the trade in the journal." },
            "preview": { "type": "boolean", "description": "Check the order and show cash and position after it, without placing it." }
        }), &["symbol", "side", "qty", "reason"], false),
        change("aperture_watchlist", "Edit the watchlist", docs::T_WATCHLIST, json!({
            "add": syms.clone(),
            "remove": syms
        }), &[], false),
        change("aperture_note", "Add to a research journal", docs::T_NOTE, json!({
            "symbol": { "type": "string", "description": "Ticker" },
            "text": { "type": "string", "description": "What to add (at most 4000 characters). Plain text." }
        }), &["symbol", "text"], false),
        change("aperture_alert", "Price alerts", docs::T_ALERT, json!({
            "action": { "type": "string", "enum": ["list", "add", "remove"], "description": "Default list." },
            "symbol": { "type": "string", "description": "Ticker (add)" },
            "direction": { "type": "string", "enum": ["above", "below"], "description": "Trigger when the close is at or above / at or below target (add)" },
            "target": { "type": "number", "description": "Price (add)" },
            "id": { "type": "string", "description": "Alert id from list (remove)" }
        }), &[], true)
    ])
}

fn core_tools() -> Value {
    json!([
        {
            "name": "aperture_run",
            "title": "Run a program over Aperture data",
            "description": docs::RUN_DESCRIPTION,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "JavaScript: the body of an async function. `return` the final answer (string, number, object, or ap.table(rows))." },
                    "timeout_s": { "type": "integer", "minimum": 1, "maximum": 600, "description": "Seconds before the program is stopped (default 120). Downloads on slow free plans wait between requests." },
                    "max_chars": { "type": "integer", "minimum": 500, "maximum": 200000, "description": "Longest result returned (default 24000). Prefer returning less over raising this." }
                },
                "required": ["code"],
                "additionalProperties": false
            },
            "annotations": { "title": "Run a program over Aperture data", "readOnlyHint": true, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        },
        {
            "name": "aperture_sql",
            "title": "Query Aperture's databases",
            "description": docs::SQL_DESCRIPTION,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "One read-only SQLite statement (SELECT, WITH or a read-only PRAGMA)." },
                    "params": { "type": "array", "items": { "description": "A string, number, boolean or null." }, "description": "Values for ? placeholders." },
                    "max_rows": { "type": "integer", "minimum": 1, "maximum": 5000, "description": "Rows returned (default 200)." }
                },
                "required": ["query"],
                "additionalProperties": false
            },
            "annotations": { "title": "Query Aperture's databases", "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
        },
        {
            "name": "aperture_docs",
            "title": "Aperture reference",
            "description": docs::DOCS_DESCRIPTION,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "topic": { "type": "string", "enum": docs::TOPICS.iter().map(|t| t.0).collect::<Vec<_>>(), "description": "Which page (default api)." }
                },
                "additionalProperties": false
            },
            "annotations": { "title": "Aperture reference", "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
        }
    ])
}

fn prompts() -> Value {
    json!([
        { "name": "research", "title": "Research a stock", "description": "Brief on one stock from everything Aperture has: price and risk, holders, filings, news.",
          "arguments": [{ "name": "symbol", "description": "Ticker, e.g. NVDA", "required": true }] },
        { "name": "portfolio", "title": "Review the paper portfolio", "description": "Positions, performance and risk of the user's Aperture paper account.", "arguments": [] },
        { "name": "compare", "title": "Compare stocks", "description": "Returns, risk and correlation for a few stocks side by side.",
          "arguments": [{ "name": "symbols", "description": "Tickers separated by spaces or commas, e.g. AAPL MSFT NVDA", "required": true }] },
        { "name": "fund", "title": "What a fund bought and sold", "description": "A 13F manager's biggest positions and quarter-over-quarter moves.",
          "arguments": [{ "name": "name", "description": "Part of the manager's name, e.g. Berkshire", "required": true }] },
        { "name": "filing-risks", "title": "Read a 10-K's risks", "description": "What changed in a company's latest annual report: risk factors, segments, guidance language.",
          "arguments": [{ "name": "symbol", "description": "Ticker, e.g. AAPL", "required": true }] },
        { "name": "macro", "title": "Macro backdrop", "description": "Rates, curve, inflation, jobs, volatility and credit from FRED, with what changed.", "arguments": [] }
    ])
}

/// A ticker from a prompt argument: letters, digits and . - : only.
fn ticker(s: &str) -> String {
    s.trim().to_ascii_uppercase().chars().filter(|c| c.is_ascii_alphanumeric() || ".-:".contains(*c)).take(20).collect()
}

fn prompt(name: &str, args: &Value) -> Option<Value> {
    let text = match name {
        "research" => {
            let sym: String = args["symbol"].as_str().unwrap_or("").trim().to_ascii_uppercase().chars().filter(|c| c.is_ascii_alphanumeric() || ".-:".contains(*c)).take(20).collect();
            if sym.is_empty() {
                return None;
            }
            format!("Research {sym} with the Aperture tools. In as few aperture_run programs as you can: price trend and risk against SPY (ap.bars, ap.util), the latest 13F holder changes (ap.holders), recent filings that matter (ap.filings, and ap.filingText for anything material), gs-quant risk if saved (ap.quant), and recent news (ap.news). Give the answer first, then the evidence with its source and date. Research only: no buy/sell advice.")
        }
        "compare" => {
            let syms = args["symbols"].as_str()?.split(|c: char| c == ',' || c.is_whitespace()).map(ticker).filter(|s| !s.is_empty()).take(25).collect::<Vec<_>>().join(", ");
            if syms.is_empty() {
                return None;
            }
            format!("Compare {syms} with the Aperture tools: aperture_compare for returns, volatility, drawdown, beta and correlation over a year, then aperture_stock with sections [\"holders\", \"fundamentals\"] for each if it adds something. Say how current the prices are. A short table first, then what stands out. Research only: no buy/sell advice.")
        }
        "fund" => {
            let name: String = args["name"].as_str()?.chars().filter(|c| c.is_alphanumeric() || " .&-'".contains(*c)).take(60).collect();
            if name.trim().is_empty() {
                return None;
            }
            format!("Use aperture_fund with query \"{}\" to show what this manager holds and what it bought and sold last quarter. Name the quarter and the 45-day 13F filing lag. Research only: no buy/sell advice.", name.trim())
        }
        "filing-risks" => {
            let sym = ticker(args["symbol"].as_str()?);
            if sym.is_empty() {
                return None;
            }
            format!("Read {sym}'s latest 10-K with the Aperture tools. Use aperture_run: find the filing with ap.filings, load its text with ap.filingText, and inside the program pull the Risk Factors section and passages on competition, customers, suppliers and guidance; return only those passages. Then summarize what matters, quoting the filing with its date. Research only: no buy/sell advice.")
        }
        "macro" => "Give me the macro backdrop from Aperture: aperture_macro for rates, the 2s10s curve, inflation, unemployment, VIX, oil and high-yield spreads, with each value's date and the change from a year ago. Then two or three sentences on what stands out. Research only.".to_string(),
        "portfolio" => "Review my Aperture paper account (workspace accounts.market) with the Aperture tools in one or two aperture_run programs: positions from the trade list, cost basis, value at the last stored close, P&L, weights, volatility, beta to SPY, correlation between holdings and the largest drawdown. Say how current the prices are. Research only: no buy/sell advice.".to_string(),
        _ => return None,
    };
    Some(json!({ "messages": [{ "role": "user", "content": { "type": "text", "text": text } }] }))
}

/// Cuts text to `max` characters on a character boundary, saying how much was left out.
pub fn clip(text: &str, max: usize) -> String {
    let n = text.chars().count();
    if n <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{kept}\n… [truncated: {} more characters. Return less: filter, aggregate or summarize inside the program, or use ap.table with fewer rows and columns.]", n - max)
}

/// Rows as a tab-separated table, long cells shortened.
pub fn tsv(rows: &store::Rows, cell_max: usize) -> String {
    let cell = |v: &Value| -> String {
        let s = match v {
            Value::Null => String::new(),
            Value::String(s) => s.replace(['\t', '\n', '\r'], " "),
            other => other.to_string(),
        };
        if s.chars().count() > cell_max {
            format!("{}…[{} chars]", s.chars().take(cell_max).collect::<String>(), s.chars().count())
        } else {
            s
        }
    };
    let mut out = rows.columns.join("\t");
    for r in &rows.rows {
        out.push('\n');
        out.push_str(&r.iter().map(cell).collect::<Vec<_>>().join("\t"));
    }
    out
}

impl Server {
    pub fn new(ctx: Arc<api::Ctx>, log: Option<PathBuf>, core_only: bool) -> Arc<Self> {
        Arc::new(Server {
            ctx,
            running: Mutex::new(HashMap::new()),
            log,
            core_only,
            outbound: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            client: Mutex::new(("AI assistant".into(), false)),
        })
    }

    /// Asks the user through the client (MCP elicitation). None when the
    /// client can't ask (no elicitation support, or not on stdio); otherwise
    /// the client's result: {action: accept|decline|cancel, content}.
    async fn elicit(&self, message: &str, schema: Value, cancelled: &AtomicBool) -> Option<Value> {
        let can = self.client.lock().map(|c| c.1).unwrap_or(false);
        let tx = self.outbound.lock().ok()?.clone()?;
        if !can {
            return None;
        }
        let id = format!("aperture-ask-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (otx, mut orx) = tokio::sync::oneshot::channel();
        self.pending.lock().ok()?.insert(json!(id).to_string(), otx);
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": "elicitation/create", "params": { "message": message, "requestedSchema": schema } });
        if tx.send(req.to_string()).is_err() {
            return None;
        }
        // Wait up to 10 minutes for the user, stopping if the call is cancelled.
        let deadline = Instant::now() + std::time::Duration::from_secs(600);
        let out = loop {
            match tokio::time::timeout(std::time::Duration::from_millis(250), &mut orx).await {
                Ok(Ok(v)) => break Some(v),
                Ok(Err(_)) => break None,
                Err(_) if cancelled.load(Ordering::Relaxed) || Instant::now() > deadline => break Some(json!({ "action": "cancel" })),
                Err(_) => {}
            }
        };
        if let Ok(mut p) = self.pending.lock() {
            p.remove(&json!(id).to_string());
        }
        out
    }

    fn client_name(&self) -> String {
        let stdio = self.outbound.lock().map(|o| o.is_some()).unwrap_or(false);
        let name = self.client.lock().map(|c| c.0.clone()).unwrap_or_default();
        if stdio && !name.trim().is_empty() {
            name.chars().filter(|c| !c.is_control()).take(40).collect()
        } else {
            "AI assistant".into()
        }
    }

    pub fn note(&self, line: &str) {
        if let Some(p) = &self.log {
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{} {}", crate::providers::rfc3339(crate::fetch::now()), line);
            }
        }
    }

    /// Handles one message; returns the reply for requests, None for notifications.
    pub async fn handle(&self, msg: Value) -> Option<Value> {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();
        let Some(method) = method else {
            // The client's answer to a request this server sent (elicitation).
            if let Some(i) = &id {
                if msg.get("result").is_some() || msg.get("error").is_some() {
                    if let Some(tx) = self.pending.lock().ok().and_then(|mut p| p.remove(&i.to_string())) {
                        let _ = tx.send(msg.get("result").cloned().unwrap_or(json!({ "action": "cancel" })));
                    }
                    return None;
                }
            }
            // A response to something we never sent, or junk.
            return id.filter(|_| msg.get("result").is_none() && msg.get("error").is_none()).map(|i| error(i, -32600, "Invalid request"));
        };
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let Some(id) = id else {
            if method == "notifications/cancelled" {
                if let Some(rid) = params.get("requestId") {
                    if let Some(flag) = self.running.lock().ok().and_then(|m| m.get(&rid.to_string()).cloned()) {
                        flag.store(true, Ordering::Relaxed);
                    }
                }
            }
            return None;
        };
        Some(match method {
            "initialize" => {
                let asked = params["protocolVersion"].as_str().unwrap_or("");
                let version = if PROTOCOL_VERSIONS.contains(&asked) { asked } else { PROTOCOL_VERSIONS[0] };
                let name = params["clientInfo"]["title"].as_str().or(params["clientInfo"]["name"].as_str()).unwrap_or("").to_string();
                let elicits = params["capabilities"].get("elicitation").is_some_and(|e| e.is_object());
                if let Ok(mut c) = self.client.lock() {
                    *c = (name, elicits);
                }
                self.note(&format!("initialize client={} protocol={version} elicitation={elicits}", params["clientInfo"]["name"].as_str().unwrap_or("?")));
                reply(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": { "listChanged": false }, "resources": { "listChanged": false }, "prompts": { "listChanged": false }, "logging": {} },
                        "serverInfo": { "name": "aperture", "title": "Aperture", "version": env!("CARGO_PKG_VERSION") },
                        "instructions": docs::INSTRUCTIONS,
                    }),
                )
            }
            "ping" => reply(id, json!({})),
            "logging/setLevel" => reply(id, json!({})),
            "tools/list" => reply(id, json!({ "tools": tools(self.core_only) })),
            "resources/list" => reply(
                id,
                json!({ "resources": docs::TOPICS.iter().map(|(t, d)| json!({ "uri": format!("aperture://docs/{t}"), "name": t, "title": format!("Aperture {t}"), "description": d, "mimeType": "text/markdown" })).collect::<Vec<_>>() }),
            ),
            "resources/templates/list" => reply(id, json!({ "resourceTemplates": [] })),
            "resources/read" => {
                let uri = params["uri"].as_str().unwrap_or("");
                match uri.strip_prefix("aperture://docs/") {
                    Some(t) if docs::TOPICS.iter().any(|x| x.0 == t) => {
                        let text = self.docs(t).await;
                        reply(id, json!({ "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": text }] }))
                    }
                    _ => error(id, -32002, "Resource not found"),
                }
            }
            "prompts/list" => reply(id, json!({ "prompts": prompts() })),
            "prompts/get" => match prompt(params["name"].as_str().unwrap_or(""), &params["arguments"]) {
                Some(p) => reply(id, p),
                None => error(id, -32602, "Unknown prompt or missing argument"),
            },
            "tools/call" => {
                let key = id.to_string();
                let name = params["name"].as_str().unwrap_or("").to_string();
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let cancelled = Arc::new(AtomicBool::new(false));
                if let Ok(mut m) = self.running.lock() {
                    m.insert(key.clone(), cancelled.clone());
                }
                let started = Instant::now();
                let result = self.call(&name, &args, cancelled).await;
                if let Ok(mut m) = self.running.lock() {
                    m.remove(&key);
                }
                match result {
                    Ok((text, is_error)) => {
                        self.note(&format!("{name} {}ms {}{}", started.elapsed().as_millis(), if is_error { "error " } else { "ok " }, text.chars().take(160).collect::<String>().replace('\n', " ")));
                        reply(id, text_result(text, is_error))
                    }
                    Err((code, message)) => error(id, code, &message),
                }
            }
            _ => error(id, -32601, &format!("Method not found: {method}")),
        })
    }

    async fn docs(&self, topic: &str) -> String {
        match topic {
            "schema" | "inventory" => {
                let (ctx, t) = (self.ctx.clone(), topic.to_string());
                let out = tokio::task::spawn_blocking(move || {
                    let mut s = api::Session::new(ctx, Stop::new(30));
                    if t == "schema" {
                        s.call("schema", &json!({})).map(|v| {
                            v.as_array()
                                .into_iter()
                                .flatten()
                                .map(|t| format!("{}.{}({})", t["db"].as_str().unwrap_or(""), t["table"].as_str().unwrap_or(""), t["columns"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")))
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                    } else {
                        s.call("inventory", &json!({})).and_then(|mut inv| {
                            inv["configured"] = s.call("status", &json!({}))?["configured"].clone();
                            Ok(inv.to_string())
                        })
                    }
                })
                .await;
                match out {
                    Ok(Ok(s)) => s,
                    Ok(Err(e)) => format!("Error: {e}"),
                    Err(_) => "Error: internal error".into(),
                }
            }
            t => docs::topic(t).unwrap_or(docs::topic("api").unwrap_or_default()).to_string(),
        }
    }

    /// Runs one tool. Ok((text, is_error)) for tool results (including tool
    /// failures the model should see); Err for protocol errors.
    async fn call(&self, name: &str, args: &Value, cancelled: Arc<AtomicBool>) -> Result<(String, bool), (i64, String)> {
        let int = |k: &str, default: u64, lo: u64, hi: u64| args.get(k).and_then(Value::as_u64).unwrap_or(default).clamp(lo, hi);
        match name {
            "aperture_run" => {
                let code = args["code"].as_str().ok_or((-32602, "code is required".to_string()))?;
                if code.len() > MAX_CODE {
                    return Ok((format!("Error: code is longer than {MAX_CODE} characters."), true));
                }
                let timeout = int("timeout_s", 120, 1, 600);
                let max_chars = int("max_chars", 24_000, 500, 200_000) as usize;
                let code = if quantlab::wanted(code) {
                    match quantlab::bundle() {
                        Ok(b) => format!("{b}\n{code}"),
                        Err(e) => return Ok((format!("Error: the Quant Lab engine didn't load: {e}"), true)),
                    }
                } else {
                    code.to_string()
                };
                Ok(self.run_program(code, timeout, max_chars, cancelled).await)
            }
            "aperture_sql" => {
                let query = args["query"].as_str().ok_or((-32602, "query is required".to_string()))?.to_string();
                let params = args.get("params").and_then(Value::as_array).cloned().unwrap_or_default();
                let max = int("max_rows", 200, 1, 5000) as usize;
                let stop = Stop { cancelled, deadline: Instant::now() + std::time::Duration::from_secs(60) };
                let dir = self.ctx.dir.clone();
                let out = tokio::task::spawn_blocking(move || -> Result<String, String> {
                    let c = store::open_read(&dir)?;
                    let rows = store::query(&c, &query, &params, max, &stop)?;
                    let mut t = if rows.rows.is_empty() { format!("{}\n(no rows)", rows.columns.join("\t")) } else { tsv(&rows, 400) };
                    t.push_str(&format!("\n[{} row(s){}]", rows.rows.len(), if rows.truncated { format!(", more rows exist: cut at {max}; aggregate or add LIMIT") } else { String::new() }));
                    Ok(t)
                })
                .await;
                Ok(match out {
                    Ok(Ok(t)) => (clip(&t, 60_000), false),
                    Ok(Err(e)) => (format!("Error: {e}"), true),
                    Err(_) => ("Error: internal error".into(), true),
                })
            }
            "aperture_docs" => {
                let topic = args["topic"].as_str().unwrap_or("api");
                if !docs::TOPICS.iter().any(|t| t.0 == topic) {
                    return Ok((format!("Unknown topic {topic}. Topics: {}", docs::TOPICS.iter().map(|t| t.0).collect::<Vec<_>>().join(", ")), true));
                }
                Ok((self.docs(topic).await, false))
            }
            "aperture_trade" | "aperture_watchlist" | "aperture_note" | "aperture_alert" if !self.core_only => Ok(self.change(name, args.clone(), cancelled).await),
            "aperture_backtest" if !self.core_only => Ok(self.backtest(args.clone(), cancelled).await),
            other => match other.strip_prefix("aperture_").filter(|q| !self.core_only && QUICK.contains(q)) {
                Some(q) => {
                    let mut a = if args.is_object() { args.clone() } else { json!({}) };
                    if let Some(o) = a.as_object_mut() {
                        o.retain(|k, _| !k.starts_with("__"));
                    }
                    let code = format!("{RECIPES}\nreturn __quick.{q}({a});");
                    Ok(self.run_program(code, 300, 24_000, cancelled).await)
                }
                None => Err((-32602, format!("Unknown tool: {other}"))),
            },
        }
    }

    /// Runs a change tool: checks the user's access level, asks the user to
    /// confirm a trade when the client can, and saves through wsdb.
    async fn change(&self, name: &str, args: Value, cancelled: Arc<AtomicBool>) -> (String, bool) {
        use actions::Level;
        let need = match name {
            "aperture_trade" => Level::Trade,
            "aperture_alert" if args["action"].as_str().unwrap_or("list") == "list" => Level::Off,
            _ => Level::Research,
        };
        if let Err(e) = actions::require(&self.ctx.dir, need) {
            return (format!("Error: {e}"), true);
        }
        let stop = Stop { cancelled: cancelled.clone(), deadline: Instant::now() + std::time::Duration::from_secs(120) };
        let mut session = api::Session::new(self.ctx.clone(), stop);
        let fmt = |r: Result<Value, String>| match r {
            Ok(v) => (serde_json::to_string_pretty(&v).unwrap_or_default(), false),
            Err(e) => (format!("Error: {e}"), true),
        };
        if name != "aperture_trade" {
            let (n, client) = (name.to_string(), self.client_name());
            let r = tokio::task::spawn_blocking(move || match n.as_str() {
                "aperture_watchlist" => actions::watchlist(&mut session, &args),
                "aperture_note" => actions::note(&mut session, &args, &client),
                _ => actions::alert(&mut session, &args),
            })
            .await
            .unwrap_or_else(|_| Err("internal error".into()));
            return fmt(r);
        }
        let preview_only = args["preview"].as_bool().unwrap_or(false);
        let prepared = tokio::task::spawn_blocking(move || actions::prepare_trade(&mut session, &args).map(|o| (o, session))).await;
        let (order, session) = match prepared {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => return (format!("Error: {e}"), true),
            Err(_) => return ("Error: internal error".into(), true),
        };
        if preview_only {
            let mut p = order.preview;
            p["placed"] = json!(false);
            p["summary"] = json!(order.summary);
            return fmt(Ok(p));
        }
        let schema = json!({ "type": "object", "properties": { "confirm": { "type": "boolean", "title": "Place this paper trade", "description": "Simulated: no real order is sent.", "default": false } }, "required": ["confirm"] });
        let msg = format!("Place this paper trade in Aperture?\n\n{}\n\nReason: {}", order.summary, order.trade.note);
        match self.elicit(&msg, schema, &cancelled).await {
            None => {}
            Some(r) if r["action"] == "accept" && r["content"]["confirm"] == true => {}
            Some(r) => {
                self.note(&format!("aperture_trade not confirmed ({})", r["action"].as_str().unwrap_or("?")));
                return (format!("Not placed: the user {} the paper trade ({}). Don't place it again unless they ask.", if r["action"] == "decline" || r["action"] == "accept" { "declined" } else { "dismissed" }, order.summary), true);
            }
        }
        let placed = tokio::task::spawn_blocking(move || actions::place_trade(&session, order)).await.unwrap_or_else(|_| Err("internal error".into()));
        fmt(placed)
    }

    /// A Quant Lab backtest on the app's own engine; with `save`, the
    /// experiment is stored for the user to open in Quant Lab.
    async fn backtest(&self, args: Value, cancelled: Arc<AtomicBool>) -> (String, bool) {
        let save = args["save"].as_bool().unwrap_or(false);
        if save {
            if let Err(e) = actions::require(&self.ctx.dir, actions::Level::Research) {
                return (format!("Error: {e} (Or run it again without save.)"), true);
            }
        }
        let bundle = match quantlab::bundle() {
            Ok(b) => b,
            Err(e) => return (format!("Error: the Quant Lab engine didn't load: {e}"), true),
        };
        let mut a = if args.is_object() { args } else { json!({}) };
        if let Some(o) = a.as_object_mut() {
            o.retain(|k, _| !k.starts_with("__"));
        }
        let code = format!("{bundle}\nreturn JSON.stringify(await __bt.run({a}));");
        let stop = Stop { cancelled, deadline: Instant::now() + std::time::Duration::from_secs(300) };
        let started = Instant::now();
        let out = sandbox::spawn(api::Session::new(self.ctx.clone(), stop), code).await;
        if let Some(e) = out.error {
            return (format!("Error: {e}"), true);
        }
        let v: Value = match out.text.as_deref().map(serde_json::from_str::<Value>) {
            Some(Ok(v)) => v,
            _ => return ("Error: the backtest returned nothing".into(), true),
        };
        let mut summary = v["summary"].clone();
        if save {
            let (dir, records) = (self.ctx.dir.clone(), v["records"].as_array().cloned().unwrap_or_default());
            let saved = tokio::task::spawn_blocking(move || -> Result<(), String> {
                let c = rusqlite::Connection::open(dir.join(crate::legacy::DB)).map_err(|e| e.to_string())?;
                c.busy_timeout(std::time::Duration::from_secs(15)).map_err(|e| e.to_string())?;
                c.execute_batch(crate::lab::SCHEMA).map_err(|e| e.to_string())?;
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
                for r in records {
                    let kind = r["kind"].as_str().unwrap_or("");
                    if kind != "snapshot" && kind != "experiment" {
                        return Err("unexpected record".into());
                    }
                    let res = crate::lab::put(&c, kind, r["id"].as_str().unwrap_or(""), r["parent"].as_str(), r["text"].as_str().unwrap_or(""), r["immutable"] == true, now);
                    // A dataset is named by its content's hash: one already saved holds the same bars.
                    match res {
                        Err(e) if kind == "snapshot" && e.contains("already recorded") => {}
                        other => other?,
                    }
                }
                Ok(())
            })
            .await
            .unwrap_or_else(|_| Err("internal error".into()));
            match saved {
                Ok(()) => summary["saved"] = json!("Saved as a Quant Lab experiment. In Aperture, open Quant Lab to see it, compare candidates, and freeze a selection to evaluate its holdout once."),
                Err(e) => summary["saved"] = json!(format!("Not saved: {e}")),
            }
        }
        let mut text = clip(&serde_json::to_string_pretty(&summary).unwrap_or_default(), 40_000);
        text.push_str(&format!("\n[{:.2} s{}]", started.elapsed().as_secs_f64(), if out.network > 0 { format!(", {} download(s)", out.network) } else { String::new() }));
        (text, false)
    }

    /// Runs a program in the sandbox and formats its result for the model.
    async fn run_program(&self, code: String, timeout: u64, max_chars: usize, cancelled: Arc<AtomicBool>) -> (String, bool) {
        let stop = Stop { cancelled, deadline: Instant::now() + std::time::Duration::from_secs(timeout) };
        let session = api::Session::new(self.ctx.clone(), stop);
        let started = Instant::now();
        let out = sandbox::spawn(session, code).await;
        let mut text = String::new();
        let is_error = out.error.is_some();
        if let Some(e) = &out.error {
            text.push_str("Error: ");
            text.push_str(e);
        } else {
            match &out.text {
                Some(t) => text.push_str(t),
                None if out.logs.is_empty() => text.push_str("(no return value: end the program with `return <result>`)"),
                None => {}
            }
        }
        if !out.logs.is_empty() {
            if !text.is_empty() {
                text.push_str("\n--- console ---\n");
            }
            text.push_str(&out.logs.join("\n"));
        }
        let mut text = clip(&text, max_chars);
        text.push_str(&format!("\n[{:.2} s{}]", started.elapsed().as_secs_f64(), if out.network > 0 { format!(", {} download(s)", out.network) } else { String::new() }));
        (text, is_error)
    }
}

/// Quick tools: aperture_<name> runs __quick.<name> from recipes.js.
const QUICK: [&str; 8] = ["stock", "compare", "holders", "fund", "filings", "portfolio", "macro", "search"];

#[cfg(test)]
mod tests {
    use super::*;
    use store::tests::fixture;

    fn server(dir: &std::path::Path) -> (tokio::runtime::Runtime, Arc<Server>) {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let ctx = api::Ctx::new(dir.to_path_buf(), rt.handle().clone());
        (rt, Server::new(ctx, None, false))
    }

    fn rpc(rt: &tokio::runtime::Runtime, s: &Arc<Server>, msg: Value) -> Option<Value> {
        rt.block_on(s.handle(msg))
    }

    #[test]
    fn initializes_and_negotiates_the_protocol() {
        let dir = fixture("rpc-init");
        let (rt, s) = server(&dir);
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})).unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(r["result"]["serverInfo"]["name"], "aperture");
        assert!(r["result"]["instructions"].as_str().unwrap().contains("aperture_run"));
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}})).unwrap();
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
        assert!(rpc(&rt, &s, json!({"jsonrpc":"2.0","method":"notifications/initialized"})).is_none());
        assert_eq!(rpc(&rt, &s, json!({"jsonrpc":"2.0","id":"p","method":"ping"})).unwrap()["result"], json!({}));
        assert_eq!(rpc(&rt, &s, json!({"jsonrpc":"2.0","id":3,"method":"nope"})).unwrap()["error"]["code"], -32601);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn lists_small_tools_with_portable_schemas() {
        let core = tools(true);
        let names: Vec<&str> = core.as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["aperture_run", "aperture_sql", "aperture_docs"]);
        let all = tools(false);
        let all = all.as_array().unwrap();
        assert_eq!(all.len(), 3 + QUICK.len() + 5);
        for q in QUICK {
            assert!(all.iter().any(|t| t["name"] == format!("aperture_{q}")), "{q}");
            assert!(RECIPES.contains(&format!("    {q}(a) {{")), "recipes.js defines {q}");
        }
        let mut total = 0;
        for x in all {
            assert_eq!(x["inputSchema"]["type"], "object");
            let writes = ["aperture_backtest", "aperture_trade", "aperture_watchlist", "aperture_note", "aperture_alert"].contains(&x["name"].as_str().unwrap());
            assert_eq!(x["annotations"]["readOnlyHint"], !writes, "{}", x["name"]);
            let d = x["description"].as_str().unwrap();
            assert!(d.len() < 1500, "descriptions stay small: they load into every conversation");
            total += x.to_string().len();
            // Type arrays and missing property types trip up Gemini and OpenAI-style function schemas.
            fn walk(v: &Value, path: &str) {
                if let Some(o) = v.as_object() {
                    if let Some(t) = o.get("type") {
                        assert!(t.is_string(), "{path}: type must be one string");
                    }
                    for (k, c) in o {
                        walk(c, &format!("{path}.{k}"));
                    }
                }
            }
            walk(&x["inputSchema"], x["name"].as_str().unwrap());
        }
        assert!(total < 22_000, "tool list is {total} bytes");
        assert!(docs::INSTRUCTIONS.len() < 2500);
    }

    #[test]
    fn core_only_hides_the_quick_tools() {
        let dir = fixture("rpc-core");
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let ctx = api::Ctx::new(dir.clone(), rt.handle().clone());
        let s = Server::new(ctx, None, true);
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).unwrap();
        assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 3);
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"aperture_search","arguments":{"query":"AAPL"}}})).unwrap();
        assert_eq!(r["error"]["code"], -32602);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn quick_tools_answer_from_local_data() {
        let dir = fixture("rpc-quick");
        let (rt, s) = server(&dir);
        let call = |id: i64, name: &str, args: Value| {
            let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
            let text = r["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();
            (r["result"]["isError"] == true, text)
        };
        let (err, t) = call(1, "aperture_stock", json!({"symbol":"aapl","fetch":false}));
        assert!(!err, "{t}");
        let v: Value = serde_json::from_str(t.rsplit_once("\n[").unwrap().0).unwrap();
        assert_eq!(v["symbol"], "AAPL");
        assert_eq!(v["name"], "Apple Inc");
        assert_eq!(v["price"]["last"], 12.1);
        assert_eq!(v["price"]["asOf"], "2026-01-06");
        assert_eq!(v["holders"]["period"], "2026-09-30");
        assert!(v["holders"]["top"].as_str().unwrap().contains("BERKSHIRE"));
        assert_eq!(v["options"]["atm30"], "25.0%");
        assert_eq!(v["quant"]["data"]["beta"], 1.2);
        assert_eq!(v["notes"], "watch margins");
        let (err, t) = call(2, "aperture_stock", json!({"symbol":"AAPL","sections":["price"],"fetch":false}));
        assert!(!err && !t.contains("holders"), "{t}");
        let obj = |t: &str| -> Value { serde_json::from_str(t.rsplit_once("\n[").unwrap().0).unwrap() };
        let (err, t) = call(3, "aperture_compare", json!({"symbols":["AAPL","ZZZZ"],"fetch":false,"benchmark":""}));
        assert!(!err, "{t}");
        let v = obj(&t);
        assert!(v["table"].as_str().unwrap().contains("AAPL\t12.1\t2026-01-06\t21.0%\t0.0%\t\t"), "{t}");
        assert!(v["missing"][0].as_str().unwrap().starts_with("ZZZZ: ap.bars: No stored daily prices"), "{t}");
        let (err, t) = call(4, "aperture_holders", json!({"ticker":"AAPL"}));
        assert!(!err && obj(&t)["top"].as_str().unwrap().contains("BERKSHIRE HATHAWAY INC\t280000000"), "{t}");
        let (err, t) = call(5, "aperture_fund", json!({"query":"berkshire"}));
        let v = obj(&t);
        assert!(!err && v["cik"] == 1067983 && v["top"].as_str().unwrap().contains("AAPL"), "{t}");
        let (err, t) = call(6, "aperture_portfolio", json!({}));
        assert!(!err && t.contains("no trades"), "{t}");
        let (err, t) = call(7, "aperture_search", json!({"query":"apple"}));
        assert!(!err && t.contains("AAPL\tApple Inc\tNASDAQ"), "{t}");
        let (err, t) = call(8, "aperture_macro", json!({"series":["DGS10"],"fetch":false}));
        assert!(!err && obj(&t)["table"] == "series\terror\nDGS10\tnot stored", "{t}");
        let (err, t) = call(9, "aperture_stock", json!({}));
        assert!(err && t.contains("symbol is required"), "{t}");
        // Arguments are data, never code.
        let (err, t) = call(10, "aperture_search", json!({"query":"x\"); throw new Error(\"pwned"}));
        assert!(!err && !t.contains("pwned"), "{t}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn portfolio_marks_paper_trades_to_the_last_close() {
        let dir = fixture("rpc-portfolio");
        {
            let c = rusqlite::Connection::open(dir.join(crate::legacy::DB)).unwrap();
            c.execute("UPDATE workspace SET body=json_set(body,'$.accounts.market.trades',json(?1)) WHERE id=1", [json!([
                {"date":"2026-01-02","side":"buy","symbol":"AAPL","qty":10,"price":10.0,"fee":1.0},
                {"date":"2026-01-05","side":"sell","symbol":"AAPL","qty":4,"price":11.0,"fee":0.0}
            ]).to_string()]).unwrap();
        }
        let (rt, s) = server(&dir);
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"aperture_portfolio","arguments":{"fetch":false}}})).unwrap();
        let t = r["result"]["content"][0]["text"].as_str().unwrap();
        let v: Value = serde_json::from_str(t.rsplit_once("\n[").unwrap().0).unwrap();
        // cash = 100000 - 100 - 1 + 44 ; 6 shares at 12.1 = 72.6 ; realized (11-10)*4 = 4
        assert_eq!(v["cash"], 99943.0);
        assert_eq!(v["marketValue"], 72.6);
        assert_eq!(v["realizedPnl"], 4.0);
        assert!(v["positions"].as_str().unwrap().contains("AAPL\t6\t10\t12.1\t2026-01-06\t72.6\t12.6\t21.0%"), "{t}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn statistics_helpers_match_hand_calculations() {
        let dir = fixture("rpc-util");
        let (rt, s) = server(&dir);
        let code = "const U = ap.util; const up = [1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16]; const r = [0.01,-0.02,0.03,0.01,-0.01];\n\
            return { rsiUp: U.rsi(up), ema: U.ema([1,2,3], 3).map(x => U.round(x, 4)), q: U.quantile([1,2,3,4,5], 0.25), z: U.round(U.zscore([1,2,3,4,10]), 4),\n\
            sharpe: U.round(U.sharpe(r), 4), sortino: U.round(U.sortino(r), 4), cagr: U.round(U.cagr([{date:'2024-01-01',close:100},{date:'2025-01-01',close:110}]), 3) }";
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"aperture_run","arguments":{"code":code}}})).unwrap();
        let t = r["result"]["content"][0]["text"].as_str().unwrap();
        let v: Value = serde_json::from_str(t.rsplit_once("\n[").unwrap().0).unwrap();
        assert_eq!(v["rsiUp"], 100);
        assert_eq!(v["ema"], json!([1, 1.5, 2.25]));
        assert_eq!(v["q"], 2);
        // mean 4, sample stdev sqrt(12.5)=3.5355 -> (10-4)/3.5355
        assert_eq!(v["z"], 1.6971);
        // mean 0.004, stdev 0.019494 -> 0.004/0.019494*sqrt(252)
        assert_eq!(v["sharpe"], 3.2574);
        // downside dev sqrt((0.0004+0.0001)/5)=0.01 -> 0.004/0.01*sqrt(252)
        assert_eq!(v["sortino"], 6.3498);
        assert_eq!(v["cagr"], 0.1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn runs_programs_sql_and_docs_through_tools_call() {
        let dir = fixture("rpc-tools");
        let (rt, s) = server(&dir);
        let call = |id: i64, name: &str, args: Value| rpc(&rt, &s, json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
        let r = call(1, "aperture_run", json!({"code":"const b = ap.bars('AAPL'); return ap.table(b.bars.slice(-2), ['date','close'])"}));
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(r["result"]["isError"], false);
        assert!(text.starts_with("date\tclose\n2026-01-05\t11\n2026-01-06\t12.1\n["), "{text}");
        let r = call(2, "aperture_run", json!({"code":"ap.sql('DELETE FROM cache')"}));
        assert_eq!(r["result"]["isError"], true);
        let r = call(3, "aperture_sql", json!({"query":"SELECT id FROM cache WHERE id LIKE ? ORDER BY id","params":["%:%"]}));
        assert_eq!(r["result"]["content"][0]["text"], "id\nmarket:sp500\nquant:AAPL\n[2 row(s)]");
        let r = call(4, "aperture_sql", json!({"query":"DROP TABLE cache"}));
        assert_eq!(r["result"]["isError"], true);
        let r = call(5, "aperture_docs", json!({"topic":"schema"}));
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("ref.f13_pos("));
        let r = call(6, "aperture_docs", json!({"topic":"inventory"}));
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("\"configured\""));
        let r = call(7, "aperture_docs", json!({}));
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().starts_with("# ap:"));
        let r = call(8, "nope", json!({}));
        assert_eq!(r["error"]["code"], -32602);
        let r = call(9, "aperture_run", json!({"code":"return 'x'.repeat(5000)","max_chars":1000}));
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("[truncated: 4000 more characters"));
        let r = call(10, "aperture_run", json!({}));
        assert_eq!(r["error"]["code"], -32602);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_cancel_notification_stops_a_running_program() {
        let dir = fixture("rpc-cancel");
        let (rt, s) = server(&dir);
        let s2 = s.clone();
        let started = Instant::now();
        let pending = rt.spawn(async move { s2.handle(json!({"jsonrpc":"2.0","id":"long","method":"tools/call","params":{"name":"aperture_run","arguments":{"code":"while(true){}","timeout_s":60}}})).await });
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(rpc(&rt, &s, json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"long"}})).is_none());
        let r = rt.block_on(pending).unwrap().unwrap();
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("Cancelled"));
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn resources_and_prompts_are_served() {
        let dir = fixture("rpc-res");
        let (rt, s) = server(&dir);
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":1,"method":"resources/list"})).unwrap();
        assert_eq!(r["result"]["resources"].as_array().unwrap().len(), docs::TOPICS.len());
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"aperture://docs/data"}})).unwrap();
        assert!(r["result"]["contents"][0]["text"].as_str().unwrap().contains("f13_pos"));
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"file:///etc/passwd"}})).unwrap();
        assert_eq!(r["error"]["code"], -32002);
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":4,"method":"prompts/get","params":{"name":"research","arguments":{"symbol":"nvda"}}})).unwrap();
        assert!(r["result"]["messages"][0]["content"]["text"].as_str().unwrap().contains("Research NVDA"));
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":5,"method":"prompts/list"})).unwrap();
        let names: Vec<&str> = r["result"]["prompts"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
        for n in names.clone() {
            let args = json!({"symbol":"aapl","symbols":"aapl, msft; nvda","name":"Berkshire \"x\""});
            let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":6,"method":"prompts/get","params":{"name":n,"arguments":args}})).unwrap();
            assert!(r["result"]["messages"][0]["content"]["text"].is_string(), "{n}: {r}");
        }
        assert!(names.contains(&"compare") && names.contains(&"macro"));
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":7,"method":"prompts/get","params":{"name":"compare","arguments":{"symbols":"aapl, msft; nvda"}}})).unwrap();
        assert!(r["result"]["messages"][0]["content"]["text"].as_str().unwrap().starts_with("Compare AAPL, MSFT, NVDA with"));
        let r = rpc(&rt, &s, json!({"jsonrpc":"2.0","id":8,"method":"prompts/get","params":{"name":"compare","arguments":{}}})).unwrap();
        assert_eq!(r["error"]["code"], -32602);
        std::fs::remove_dir_all(dir).ok();
    }

    fn call(rt: &tokio::runtime::Runtime, s: &Arc<Server>, id: i64, name: &str, args: Value) -> (bool, String) {
        let r = rpc(rt, s, json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
        (r["result"]["isError"] == true, r["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string())
    }

    fn body(dir: &std::path::Path) -> Value {
        let c = rusqlite::Connection::open(dir.join(crate::legacy::DB)).unwrap();
        crate::wsdb::read_body(&c).unwrap()
    }

    #[test]
    fn changes_are_refused_until_the_user_allows_them() {
        let dir = fixture("rpc-access");
        let (rt, s) = server(&dir);
        let (err, t) = call(&rt, &s, 1, "aperture_watchlist", json!({"add":["AAPL"]}));
        assert!(err && t.contains("Not allowed") && t.contains("--mcp-allow research"), "{t}");
        let (err, t) = call(&rt, &s, 2, "aperture_trade", json!({"symbol":"AAPL","side":"buy","qty":1,"reason":"test"}));
        assert!(err && t.contains("Not allowed"), "{t}");
        // Listing alerts is reading, so it always works.
        let (err, t) = call(&rt, &s, 3, "aperture_alert", json!({}));
        assert!(!err, "{t}");
        // Research access doesn't include trades.
        actions::set_level(&dir, actions::Level::Research).unwrap();
        let (err, t) = call(&rt, &s, 4, "aperture_trade", json!({"symbol":"AAPL","side":"buy","qty":1,"reason":"test"}));
        assert!(err && t.contains("place paper trades"), "{t}");
        assert!(body(&dir)["accounts"]["market"]["trades"].as_array().unwrap().is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn paper_trades_preview_then_place_through_the_ledger() {
        let dir = fixture("rpc-trade");
        actions::set_level(&dir, actions::Level::Trade).unwrap();
        let (rt, s) = server(&dir);
        let (err, t) = call(&rt, &s, 1, "aperture_trade", json!({"symbol":"aapl","side":"buy","qty":10,"reason":"Momentum test","preview":true}));
        assert!(!err, "{t}");
        let v: Value = serde_json::from_str(&t).unwrap();
        assert_eq!(v["placed"], false);
        assert_eq!(v["order"]["price"], 12.1);
        assert_eq!(v["cashAfter"], 99879.0);
        assert_eq!(v["positionAfter"], 10.0);
        assert!(body(&dir)["accounts"]["market"]["trades"].as_array().unwrap().is_empty(), "a preview places nothing");
        let (err, t) = call(&rt, &s, 2, "aperture_trade", json!({"symbol":"AAPL","side":"buy","qty":10,"price":12.0,"fee":1,"reason":"Momentum test"}));
        assert!(!err, "{t}");
        let b = body(&dir);
        let trades = b["accounts"]["market"]["trades"].as_array().unwrap();
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0]["source"], "mcp");
        assert_eq!(trades[0]["note"], "Momentum test");
        assert_eq!(trades[0]["price"], 12.0);
        // The ledger's rules apply: can't sell more than held, can't overspend, needs a reason.
        let (err, t) = call(&rt, &s, 3, "aperture_trade", json!({"symbol":"AAPL","side":"sell","qty":11,"reason":"x"}));
        assert!(err && t.contains("Insufficient"), "{t}");
        let (err, t) = call(&rt, &s, 4, "aperture_trade", json!({"symbol":"AAPL","side":"buy","qty":1000000,"reason":"x"}));
        assert!(err && t.contains("Insufficient paper cash"), "{t}");
        let (err, t) = call(&rt, &s, 5, "aperture_trade", json!({"symbol":"AAPL","side":"buy","qty":1}));
        assert!(err && t.contains("reason is required"), "{t}");
        let (err, t) = call(&rt, &s, 6, "aperture_trade", json!({"symbol":"AAPL261218C00250000","side":"buy","qty":1,"reason":"x"}));
        assert!(err && t.contains("price is required for options"), "{t}");
        // The change was logged for the app to pick up.
        let c = rusqlite::Connection::open(dir.join(crate::legacy::DB)).unwrap();
        let (_, paths) = crate::wsdb::others_since(&c, 0, "app").unwrap();
        assert!(paths.contains(&vec!["accounts".to_string(), "market".to_string()]));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_client_that_can_ask_the_user_confirms_each_trade() {
        let dir = fixture("rpc-elicit");
        actions::set_level(&dir, actions::Level::Trade).unwrap();
        let (rt, s) = server(&dir);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        *s.outbound.lock().unwrap() = Some(tx);
        rpc(&rt, &s, json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{"elicitation":{}},"clientInfo":{"name":"t","version":"1"}}}));
        for (answer, placed) in [(json!({"action":"decline"}), false), (json!({"action":"accept","content":{"confirm":true}}), true)] {
            let s2 = s.clone();
            let pending = rt.spawn(async move { s2.handle(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"aperture_trade","arguments":{"symbol":"AAPL","side":"buy","qty":1,"reason":"r"}}})).await });
            let ask: Value = serde_json::from_str(&rt.block_on(rx.recv()).unwrap()).unwrap();
            assert_eq!(ask["method"], "elicitation/create");
            assert!(ask["params"]["message"].as_str().unwrap().contains("BUY 1 AAPL"));
            assert!(rpc(&rt, &s, json!({"jsonrpc":"2.0","id":ask["id"],"result":answer})).is_none());
            let r = rt.block_on(pending).unwrap().unwrap();
            assert_eq!(r["result"]["isError"] == false, placed, "{r}");
        }
        assert_eq!(body(&dir)["accounts"]["market"]["trades"].as_array().unwrap().len(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn watchlist_notes_and_alerts_change_the_workspace() {
        let dir = fixture("rpc-research");
        actions::set_level(&dir, actions::Level::Research).unwrap();
        let (rt, s) = server(&dir);
        let (err, t) = call(&rt, &s, 1, "aperture_watchlist", json!({"add":["aapl"]}));
        assert!(!err, "{t}");
        assert_eq!(body(&dir)["watchlist"], json!(["AAPL"]));
        let (err, t) = call(&rt, &s, 2, "aperture_watchlist", json!({"remove":["AAPL"]}));
        assert!(!err, "{t}");
        assert_eq!(body(&dir)["watchlist"], json!([]));
        let (err, t) = call(&rt, &s, 3, "aperture_watchlist", json!({"add":["bad ticker!"]}));
        assert!(err && t.contains("Invalid ticker"), "{t}");
        let (err, t) = call(&rt, &s, 4, "aperture_note", json!({"symbol":"AAPL","text":"Gross margin fell 2 pts (10-Q, 2026-11-01)."}));
        assert!(!err, "{t}");
        let note = body(&dir)["notes"]["market:AAPL"].as_str().unwrap().to_string();
        assert!(note.starts_with("watch margins\n\n— AI assistant · ") && note.ends_with("Gross margin fell 2 pts (10-Q, 2026-11-01)."), "{note}");
        let (err, t) = call(&rt, &s, 5, "aperture_alert", json!({"action":"add","symbol":"AAPL","direction":"below","target":10}));
        assert!(!err, "{t}");
        let (_, t) = call(&rt, &s, 6, "aperture_alert", json!({"action":"list"}));
        let v: Value = serde_json::from_str(&t).unwrap();
        let id = v["alerts"][0]["id"].as_str().unwrap().to_string();
        assert_eq!(v["alerts"][0]["target"], 10.0);
        let (err, t) = call(&rt, &s, 7, "aperture_alert", json!({"action":"remove","id":id}));
        assert!(!err, "{t}");
        let (err, _) = call(&rt, &s, 8, "aperture_alert", json!({"action":"remove","id":"nope"}));
        assert!(err);
        assert_eq!(body(&dir)["alerts"], json!([]));
        std::fs::remove_dir_all(dir).ok();
    }

    /// `n` weekday bars of a gently trending, oscillating price, so rules trade.
    fn synthetic_bars(n: usize) -> Value {
        let mut out = Vec::new();
        let mut day = 0i64;
        let start = 1_640_995_200i64; // 2022-01-01
        while out.len() < n {
            let secs = start + day * 86400;
            day += 1;
            let wd = (secs / 86400 + 4) % 7; // 0 = Sunday
            if wd == 0 || wd == 6 {
                continue;
            }
            let i = out.len() as f64;
            let close = 100.0 + i * 0.05 + 8.0 * (i / 15.0).sin();
            let open = close - 0.3 * (i / 7.0).cos();
            out.push(json!({"date": crate::providers::ymd(secs), "open": open, "high": open.max(close) + 0.5, "low": open.min(close) - 0.5, "close": close, "volume": 1000}));
        }
        json!(out)
    }

    #[test]
    fn backtests_run_the_quant_lab_engine_and_save_only_when_allowed() {
        let dir = fixture("rpc-backtest");
        {
            let c = rusqlite::Connection::open(dir.join(crate::legacy::DB)).unwrap();
            for sym in ["TEST", "SPY"] {
                c.execute("UPDATE workspace SET body=json_set(body,'$.marketAssets.' || ?1,json(?2)) WHERE id=1", rusqlite::params![sym, json!({"symbol": sym, "origin": "twelve", "source": "Twelve Data · daily", "bars": synthetic_bars(700)}).to_string()]).unwrap();
            }
        }
        let (rt, s) = server(&dir);
        let body_of = |t: &str| -> Value { serde_json::from_str(t.rsplit_once("\n[").unwrap().0).unwrap() };
        let (err, t) = call(&rt, &s, 1, "aperture_backtest", json!({"symbol":"test","template":"price_sma","params":{"period":20}}));
        assert!(!err, "{t}");
        let v = body_of(&t);
        assert_eq!(v["mode"], "manual");
        assert_eq!(v["data"]["bars"], 700);
        assert!(v["result"]["train"]["trades"].as_u64().unwrap() > 0, "{t}");
        assert!(v["result"]["entry"].as_str().unwrap().contains("SMA(20)"), "{t}");
        assert!(v["holdout"].as_str().unwrap().starts_with("Not evaluated"));
        let (err, t) = call(&rt, &s, 2, "aperture_backtest", json!({"symbol":"TEST","sweep":{"template":"sma_cross","ranges":{"fast":{"from":5,"to":15,"step":5},"slow":{"from":30,"to":60,"step":30}}},"top":3}));
        assert!(!err, "{t}");
        let v = body_of(&t);
        assert_eq!(v["counts"]["evaluated"], 6);
        assert!(v["top"].as_array().unwrap().len() <= 3);
        let (err, t) = call(&rt, &s, 3, "aperture_backtest", json!({"symbol":"TEST","template":"nope"}));
        assert!(err && t.contains("Unknown template"), "{t}");
        // Saving needs Research access; then the experiment opens in Quant Lab.
        let (err, t) = call(&rt, &s, 4, "aperture_backtest", json!({"symbol":"TEST","save":true}));
        assert!(err && t.contains("Not allowed"), "{t}");
        actions::set_level(&dir, actions::Level::Research).unwrap();
        let (err, t) = call(&rt, &s, 5, "aperture_backtest", json!({"symbol":"TEST","save":true}));
        assert!(!err, "{t}");
        let v = body_of(&t);
        assert!(v["saved"].as_str().unwrap().starts_with("Saved"), "{t}");
        let c = rusqlite::Connection::open(dir.join(crate::legacy::DB)).unwrap();
        let exp = crate::lab::get(&c, "experiment", v["experimentId"].as_str().unwrap()).unwrap().unwrap();
        let exp: Value = serde_json::from_str(&exp).unwrap();
        assert_eq!(exp["status"], "completed");
        assert!(crate::lab::get(&c, "snapshot", exp["datasetId"].as_str().unwrap()).unwrap().is_some());
        // Saving the same data again is fine (the dataset is write-once but identical).
        let (err, t) = call(&rt, &s, 6, "aperture_backtest", json!({"symbol":"TEST","save":true}));
        assert!(!err && body_of(&t)["saved"].as_str().unwrap().starts_with("Saved"), "{t}");
        // Programs can use the engine too.
        let (err, t) = call(&rt, &s, 7, "aperture_run", json!({"code":"const t = ap.lab.templates(); const r = await ap.lab.backtest({symbol:'TEST', template:'rsi_reversion'}); return [t.length > 5, r.mode]"}));
        assert!(!err && t.starts_with("[true,\"manual\"]"), "{t}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn clipping_counts_characters_not_bytes() {
        assert_eq!(clip("héllo", 10), "héllo");
        assert!(clip("ééééé", 2).starts_with("éé\n… [truncated: 3 more"));
    }
}
