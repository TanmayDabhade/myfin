//! Aperture's MCP server: `aperture --mcp [--data <folder>]`.
//!
//! Speaks the Model Context Protocol over stdin/stdout (one JSON-RPC message
//! per line; nothing else is ever written to stdout). Three tools, built for
//! code execution rather than one call per fact:
//! - aperture_run: a JavaScript program against the `ap` data API, returning
//!   only its result (sandbox.rs, api.rs);
//! - aperture_sql: one read-only SQL query (store.rs);
//! - aperture_docs: the reference, read on demand (docs.rs).
//!
//! Requests run concurrently; `notifications/cancelled` stops a running
//! call; every call has a deadline. Data is read where the desktop app keeps
//! it, and downloads share the app's cache and free-plan budgets.
pub mod api;
pub mod docs;
pub mod sandbox;
pub mod store;

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use store::Stop;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

/// Newest first; the client's version is echoed when it is one of these.
pub const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_LINE: usize = 8 * 1024 * 1024;
const MAX_CODE: usize = 200_000;

pub struct Server {
    pub ctx: Arc<api::Ctx>,
    running: Mutex<HashMap<String, Arc<AtomicBool>>>,
    log: Option<PathBuf>,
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
    let server = Arc::new(Server { ctx, running: Mutex::new(HashMap::new()), log });
    server.note(&format!("start {} data={}", env!("CARGO_PKG_VERSION"), dir.display()));
    rt.block_on(serve(server.clone()));
    server.note("stop");
    0
}

async fn serve(server: Arc<Server>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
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

pub fn tools() -> Value {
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
                    "params": { "type": "array", "items": { "type": ["string", "number", "boolean", "null"] }, "description": "Values for ? placeholders." },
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
        { "name": "portfolio", "title": "Review the paper portfolio", "description": "Positions, performance and risk of the user's Aperture paper account.", "arguments": [] }
    ])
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
    fn note(&self, line: &str) {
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
                self.note(&format!("initialize client={} protocol={version}", params["clientInfo"]["name"].as_str().unwrap_or("?")));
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
            "tools/list" => reply(id, json!({ "tools": tools() })),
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
                let stop = Stop { cancelled, deadline: Instant::now() + std::time::Duration::from_secs(timeout) };
                let session = api::Session::new(self.ctx.clone(), stop);
                let started = Instant::now();
                let out = sandbox::spawn(session, code.to_string()).await;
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
                Ok((text, is_error))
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
            other => Err((-32602, format!("Unknown tool: {other}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use store::tests::fixture;

    fn server(dir: &std::path::Path) -> (tokio::runtime::Runtime, Arc<Server>) {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let ctx = api::Ctx::new(dir.to_path_buf(), rt.handle().clone());
        (rt, Arc::new(Server { ctx, running: Mutex::new(HashMap::new()), log: None }))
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
    fn lists_three_small_tools_with_valid_schemas() {
        let t = tools();
        let names: Vec<&str> = t.as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["aperture_run", "aperture_sql", "aperture_docs"]);
        for x in t.as_array().unwrap() {
            assert_eq!(x["inputSchema"]["type"], "object");
            assert!(x["description"].as_str().unwrap().len() < 1500, "descriptions stay small: they load into every conversation");
        }
        assert!(docs::INSTRUCTIONS.len() < 2500);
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
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn clipping_counts_characters_not_bytes() {
        assert_eq!(clip("héllo", 10), "héllo");
        assert!(clip("ééééé", 2).starts_with("éé\n… [truncated: 3 more"));
    }
}
