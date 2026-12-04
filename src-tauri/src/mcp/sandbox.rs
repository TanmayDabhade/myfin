//! Runs a script in QuickJS against the `ap` API.
//!
//! The engine has no file, process or network access of its own: the only
//! way out is the `__ap` host function, which dispatches to api.rs. Each run
//! gets a fresh runtime with a memory cap, a stack cap and an interrupt
//! handler tied to the call's deadline and cancellation, and runs on its own
//! thread so a runaway script can't stall the server.
use super::api::Session;
use rquickjs::{CatchResultExt, Context, Function, Runtime};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::rc::Rc;

const PRELUDE: &str = include_str!("prelude.js");
const MEMORY: usize = 512 * 1024 * 1024;
const STACK: usize = 4 * 1024 * 1024;
/// Log lines kept per run.
const MAX_LOG_LINES: usize = 400;

pub struct Outcome {
    /// What the script returned: plain text for strings, else compact JSON.
    pub text: Option<String>,
    pub logs: Vec<String>,
    pub error: Option<String>,
    pub network: u32,
}

/// Wraps the code in an async function so both `return x` and `await` work.
fn wrap(code: &str) -> String {
    format!(
        "globalThis.__state = {{ done: false }};\n(async () => {{\n{code}\n}})().then((v) => {{ __state.out = __fmt(v); __state.done = true; }}, (e) => {{ __state.err = __errfmt(e); __state.done = true; }});\n"
    )
}

/// Runs `code` with the session, blocking the calling thread. Call it from a
/// dedicated thread (see `spawn`).
pub fn run(session: Session, code: &str) -> Outcome {
    let stop = session.stop.clone();
    let session = Rc::new(RefCell::new(session));
    let logs: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let fail = |e: String, logs: &Rc<RefCell<Vec<String>>>, s: &Rc<RefCell<Session>>| Outcome { text: None, logs: logs.borrow().clone(), error: Some(e), network: s.borrow().network };

    let rt = match Runtime::new() {
        Ok(r) => r,
        Err(e) => return fail(format!("Could not start the script engine: {e}"), &logs, &session),
    };
    rt.set_memory_limit(MEMORY);
    rt.set_max_stack_size(STACK);
    let s2 = stop.clone();
    rt.set_interrupt_handler(Some(Box::new(move || s2.hit())));
    let ctx = match Context::full(&rt) {
        Ok(c) => c,
        Err(e) => return fail(format!("Could not start the script engine: {e}"), &logs, &session),
    };

    let setup: Result<(), String> = ctx.with(|ctx| {
        let g = ctx.globals();
        let sess = session.clone();
        let host = Function::new(ctx.clone(), move |name: String, args: String| -> String {
            let a: Value = serde_json::from_str(&args).unwrap_or(Value::Null);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sess.borrow_mut().call(&name, &a)));
            match r {
                Ok(Ok(v)) => json!({ "ok": v }).to_string(),
                Ok(Err(e)) => json!({ "err": e }).to_string(),
                Err(_) => json!({ "err": "internal error" }).to_string(),
            }
        })
        .map_err(|e| e.to_string())?;
        g.set("__ap", host).map_err(|e| e.to_string())?;
        let lg = logs.clone();
        let log = Function::new(ctx.clone(), move |line: String| {
            let mut l = lg.borrow_mut();
            if l.len() < MAX_LOG_LINES {
                l.push(line.chars().take(4000).collect());
            } else if l.len() == MAX_LOG_LINES {
                l.push("… more log lines dropped".into());
            }
        })
        .map_err(|e| e.to_string())?;
        g.set("__log", log).map_err(|e| e.to_string())?;
        ctx.eval::<(), _>(PRELUDE).catch(&ctx).map_err(|e| format!("prelude: {e}"))?;
        Ok(())
    });
    if let Err(e) = setup {
        return fail(e, &logs, &session);
    }

    let started: Result<(), String> = ctx.with(|ctx| ctx.eval::<(), _>(wrap(code)).catch(&ctx).map_err(|e| e.to_string()));
    if let Err(e) = started {
        let msg = if stop.hit() { stop.reason().to_string() } else { syntax_hint(&e) };
        return fail(msg, &logs, &session);
    }
    // Drive promise jobs until the script settles. A job that throws is
    // already caught by the script's own promise chain; keep draining.
    for _ in 0..1_000_000 {
        let drained = ctx.with(|ctx| ctx.drain_jobs().is_ok());
        if drained || stop.hit() {
            break;
        }
    }
    if stop.hit() {
        return fail(stop.reason().into(), &logs, &session);
    }
    let state: Result<(bool, Option<String>, Option<bool>, Option<String>), String> = ctx.with(|ctx| {
        let st: rquickjs::Object = ctx.globals().get("__state").map_err(|e| e.to_string())?;
        let done: bool = st.get("done").unwrap_or(false);
        let err: Option<String> = st.get("err").ok().flatten();
        let out: Option<rquickjs::Object> = st.get("out").ok().flatten();
        let (text, is_json) = match out {
            Some(o) => (o.get::<_, Option<String>>("text").ok().flatten(), o.get::<_, Option<bool>>("json").ok().flatten()),
            None => (None, None),
        };
        Ok((done, text, is_json, err))
    });
    let network = session.borrow().network;
    let logs = logs.borrow().clone();
    match state {
        Err(e) => Outcome { text: None, logs, error: Some(e), network },
        Ok((false, ..)) => Outcome {
            text: None,
            logs,
            error: Some(if stop.hit() { stop.reason().into() } else { "The script never finished (a promise was left pending). ap.* functions are synchronous; no timers exist.".into() }),
            network,
        },
        Ok((true, _, _, Some(err))) => Outcome { text: None, logs, error: Some(if stop.hit() { stop.reason().into() } else { lines(&err) }), network },
        Ok((true, text, _, None)) => Outcome { text, logs, error: None, network },
    }
}

/// A compile error in the program (eval only throws for those: runtime
/// errors reject the program's promise instead).
fn syntax_hint(e: &str) -> String {
    let e = e.trim_start_matches("Error: ");
    format!("SyntaxError: {}\n(The code runs as the body of an async function: use `return` for the result.)", lines(e))
}

/// Points line numbers at the user's code rather than the wrapper (which
/// adds two lines before it), and names it "program".
fn lines(e: &str) -> String {
    let mut out = String::new();
    let mut rest = e;
    while let Some(i) = rest.find("eval_script:") {
        out.push_str(&rest[..i]);
        rest = &rest[i + "eval_script:".len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        let n: i64 = digits.parse().unwrap_or(0);
        out.push_str(&format!("program line {}", (n - 2).max(1)));
        rest = &rest[digits.len()..];
        // Drop the column: it counts from the wrapped line.
        if let Some(r) = rest.strip_prefix(':') {
            rest = r.trim_start_matches(|c: char| c.is_ascii_digit());
        }
    }
    out.push_str(rest);
    out
}

/// Runs a script on its own thread (QuickJS needs a deep stack) and waits
/// for it without blocking the async runtime.
pub async fn spawn(session: Session, code: String) -> Outcome {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let started = std::thread::Builder::new().name("aperture-script".into()).stack_size(16 * 1024 * 1024).spawn(move || {
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(session, &code)))
            .unwrap_or_else(|_| Outcome { text: None, logs: vec![], error: Some("The script engine failed unexpectedly.".into()), network: 0 });
        let _ = tx.send(out);
    });
    if started.is_err() {
        return Outcome { text: None, logs: vec![], error: Some("Could not start a script thread.".into()), network: 0 };
    }
    rx.await.unwrap_or(Outcome { text: None, logs: vec![], error: Some("The script engine stopped unexpectedly.".into()), network: 0 })
}

#[cfg(test)]
mod tests {
    use super::super::api::{Ctx, Session};
    use super::super::store::{tests::fixture, Stop};
    use super::*;

    fn go(dir: &std::path::Path, code: &str, seconds: u64) -> Outcome {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let ctx = Ctx::new(dir.to_path_buf(), rt.handle().clone());
        let session = Session::new(ctx, Stop::new(seconds));
        rt.block_on(spawn(session, code.to_string()))
    }

    #[test]
    fn returns_values_strings_and_logs() {
        let dir = fixture("js-basic");
        let o = go(&dir, "console.log('hi', {a:1}); return {n: 1 + 1, nan: NaN, m: new Map([['k', 2]])};", 10);
        assert_eq!(o.error, None);
        assert_eq!(o.text.as_deref(), Some(r#"{"n":2,"nan":null,"m":{"k":2}}"#));
        assert_eq!(o.logs, vec![r#"hi {"a":1}"#]);
        let o = go(&dir, "return 'plain text'", 10);
        assert_eq!(o.text.as_deref(), Some("plain text"));
        let o = go(&dir, "const x = await Promise.resolve(3); return x * 2", 10);
        assert_eq!(o.text.as_deref(), Some("6"));
        let o = go(&dir, "let y = 1;", 10);
        assert_eq!(o.text, None);
        assert_eq!(o.error, None);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn scripts_reach_aperture_data_and_compute_locally() {
        let dir = fixture("js-api");
        let code = r#"
            const b = ap.bars('AAPL', {fetch: false});
            const r = ap.util.returns(b);
            const rows = ap.sql("SELECT kind, COUNT(*) AS n FROM quant_lab GROUP BY kind ORDER BY kind");
            return { from: b.from, last: b.bars.at(-1).close, ret: ap.util.round(r.at(-1), 4), dd: ap.util.maxDrawdown(b).drawdown,
                     kinds: ap.table(rows), cik: ap.cik('AAPL'), note: ap.workspace('notes.market:AAPL') };"#;
        let o = go(&dir, code, 20);
        assert_eq!(o.error, None, "{:?}", o.logs);
        let v: Value = serde_json::from_str(o.text.as_deref().unwrap()).unwrap();
        assert_eq!(v["from"], "workspace");
        assert_eq!(v["last"], 12.1);
        assert_eq!(v["ret"], 0.1);
        assert_eq!(v["dd"], 0);
        assert_eq!(v["kinds"], "kind\tn\nexperiment\t1\nrun\t1");
        assert_eq!(v["cik"], "0000320193");
        assert_eq!(v["note"], "watch margins");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn errors_are_readable_and_catchable() {
        let dir = fixture("js-err");
        let o = go(&dir, "ap.sql('DELETE FROM cache')", 10);
        assert!(o.error.as_deref().unwrap().contains("ap.sql: Only read-only queries"), "{:?}", o.error);
        let o = go(&dir, "try { ap.nope() } catch (e) { return 'caught ' + e.name }", 10);
        assert_eq!(o.text.as_deref(), Some("caught TypeError"));
        let o = go(&dir, "try { ap.bars('ZZZZ', {fetch:false}) } catch (e) { return e.message }", 10);
        assert!(o.text.unwrap().contains("No stored daily prices for ZZZZ"));
        let o = go(&dir, "return (", 10);
        let e = o.error.unwrap();
        assert!(e.contains("SyntaxError") && e.contains("body of an async function"), "{e}");
        let o = go(&dir, "const a = 1;\nthrow new Error('boom')", 10);
        let e = o.error.unwrap();
        assert!(e.contains("boom") && e.contains("program line 2"), "{e}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn sandbox_has_no_host_access_and_api_is_frozen() {
        let dir = fixture("js-sandbox");
        let o = go(&dir, "return [typeof require, typeof std, typeof os, typeof fetch, typeof __ap, typeof setTimeout, typeof globalThis.process]", 10);
        assert_eq!(o.text.as_deref(), Some(r#"["undefined","undefined","undefined","undefined","undefined","undefined","undefined"]"#));
        let o = go(&dir, "try { ap.sql = () => 1 } catch (e) {} return typeof ap.sql('SELECT 1 AS x')", 10);
        assert_eq!(o.text.as_deref(), Some("object"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn runaway_scripts_stop_at_the_deadline_and_memory_cap() {
        let dir = fixture("js-limits");
        let t = std::time::Instant::now();
        let o = go(&dir, "while (true) {}", 1);
        assert!(o.error.unwrap().contains("Timed out"));
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        let o = go(&dir, "const a = []; while (true) a.push('x'.repeat(1e6));", 30);
        assert!(o.error.is_some());
        let o = go(&dir, "const f = (n) => f(n + 1); f(0)", 10);
        assert!(o.error.unwrap().to_lowercase().contains("stack"));
        // The engine is fine for the next call.
        assert_eq!(go(&dir, "return 1", 5).text.as_deref(), Some("1"));
        std::fs::remove_dir_all(dir).ok();
    }
}
