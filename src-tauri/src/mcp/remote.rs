//! Remote access: the MCP server over Streamable HTTP, for clients that can
//! only reach a URL (claude.ai custom connectors, Claude Desktop and mobile
//! connectors, ChatGPT connectors).
//!
//! The server listens on 127.0.0.1 only. A Cloudflare quick tunnel
//! (`cloudflared`, free, no account) or the person's own tunnel gives it a
//! public HTTPS address. Every MCP request needs an OAuth access token
//! (oauth.rs); the person approves each app with a one-time code shown in
//! Aperture. Same tools, sandbox and limits as `aperture --mcp`.
use super::oauth::{self, Approval, Auth, AuthRequest};
use super::{api, Server};
use axum::extract::{DefaultBodyLimit, Form, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

pub const MCP_PATH: &str = "/mcp";

pub struct Remote {
    pub server: Arc<Server>,
    pub auth: Arc<Auth>,
    /// The public base URL (https://…, no trailing slash) once known.
    pub public: RwLock<Option<String>>,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub running: bool,
    pub local_url: Option<String>,
    /// The URL to paste into Claude or ChatGPT.
    pub connector_url: Option<String>,
    /// "off" | "starting" | "up" | "missing" | "failed" | "own"
    pub tunnel: String,
    pub error: Option<String>,
}

pub struct Options {
    pub port: Option<u16>,
    /// Use this public URL (the person's own tunnel) instead of a quick tunnel.
    pub public_url: Option<String>,
    /// Start a Cloudflare quick tunnel when no public URL is given.
    pub tunnel: bool,
    pub core_only: bool,
}

/// A running remote server. Dropping it stops the server and the tunnel.
pub struct Handle {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub status: Arc<Mutex<Status>>,
    pub auth: Arc<Auth>,
}

impl Handle {
    pub fn status(&self) -> Status {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn stop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    /// Blocks until the server stops (CLI use).
    pub fn wait(mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn clean_url(u: &str) -> Result<String, String> {
    let u = u.trim().trim_end_matches('/');
    let u = u.strip_suffix(MCP_PATH).unwrap_or(u);
    let ok = (u.starts_with("https://") && u.len() > 8 && !u[8..].contains(['/', '?', '#', '@', ' '])) || u.starts_with("http://localhost") || u.starts_with("http://127.0.0.1");
    if ok {
        Ok(u.to_string())
    } else {
        Err("The public URL must be https://host (Claude and ChatGPT only connect over HTTPS)".into())
    }
}

/// Starts the server on its own thread and runtime.
pub fn start(dir: PathBuf, opts: Options) -> Result<Handle, String> {
    if !dir.join(crate::legacy::DB).is_file() {
        return Err(format!("No Aperture data in {}: open the app once first", dir.display()));
    }
    let auth = Arc::new(Auth::open(&dir));
    let own_url = match opts.public_url.as_deref().filter(|u| !u.trim().is_empty()) {
        Some(u) => Some(clean_url(u)?),
        None => None,
    };
    auth.remember(None, Some(own_url.clone()));
    let status = Arc::new(Mutex::new(Status { tunnel: if own_url.is_some() { "own".into() } else if opts.tunnel { "starting".into() } else { "off".into() }, ..Default::default() }));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<u16, String>>();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (auth2, status2) = (auth.clone(), status.clone());
    let want_port = opts.port.or(auth.port()).unwrap_or(0);
    let thread = std::thread::Builder::new()
        .name("aperture-mcp-remote".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
                Ok(r) => r,
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                    return;
                }
            };
            let status3 = status2.clone();
            rt.block_on(async move {
                let listener = match tokio::net::TcpListener::bind(("127.0.0.1", want_port)).await {
                    Ok(l) => l,
                    // The remembered port is taken: any free one (only quick tunnels follow it).
                    Err(_) if want_port != 0 => match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
                        Ok(l) => l,
                        Err(e) => return ready_tx.send(Err(e.to_string())).unwrap_or(()),
                    },
                    Err(e) => return ready_tx.send(Err(e.to_string())).unwrap_or(()),
                };
                let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
                auth2.remember(Some(port), None);
                let ctx = api::Ctx::new(dir.clone(), tokio::runtime::Handle::current());
                let server = Server::new(ctx, dir.is_dir().then(|| dir.join("mcp.log")), opts.core_only);
                server.note(&format!("remote start port={port}"));
                let remote = Arc::new(Remote { server, auth: auth2.clone(), public: RwLock::new(own_url.clone()) });
                if let Ok(mut s) = status2.lock() {
                    s.running = true;
                    s.local_url = Some(format!("http://127.0.0.1:{port}{MCP_PATH}"));
                    s.connector_url = own_url.as_ref().map(|u| format!("{u}{MCP_PATH}"));
                }
                let _ = ready_tx.send(Ok(port));
                if own_url.is_none() && opts.tunnel {
                    let (remote, status) = (remote.clone(), status2.clone());
                    tokio::spawn(async move { quick_tunnel(port, remote, status).await });
                }
                let app = router(remote.clone());
                // Stop at once: in-flight calls are dropped, not waited for.
                tokio::select! {
                    _ = axum::serve(listener, app) => {}
                    _ = stop_rx => {}
                }
                remote.server.note("remote stop");
            });
            // Shutting the runtime down drops the tunnel child, which kills it.
            rt.shutdown_timeout(std::time::Duration::from_secs(2));
            if let Ok(mut s) = status3.lock() {
                *s = Status { tunnel: "off".into(), ..Default::default() };
            };
        })
        .map_err(|e| e.to_string())?;
    match ready_rx.recv_timeout(std::time::Duration::from_secs(10)) {
        Ok(Ok(_)) => Ok(Handle { stop: Some(stop_tx), thread: Some(thread), status, auth }),
        Ok(Err(e)) => Err(format!("Couldn't start the remote server: {e}")),
        Err(_) => Err("The remote server didn't start".into()),
    }
}

/// Where cloudflared is, if installed.
pub fn find_cloudflared() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    // GUI apps on macOS don't inherit the shell's PATH.
    for d in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "C:\\Program Files (x86)\\cloudflared", "C:\\Program Files\\cloudflared"] {
        dirs.push(PathBuf::from(d));
    }
    dirs.into_iter().map(|d| d.join(exe)).find(|p| p.is_file())
}

pub fn install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "brew install cloudflared"
    } else if cfg!(windows) {
        "winget install --id Cloudflare.cloudflared"
    } else {
        "see developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads"
    }
}

/// The trycloudflare.com address in a line of cloudflared's log.
pub fn tunnel_url(line: &str) -> Option<String> {
    let i = line.find("https://")?;
    let url: String = line[i..].chars().take_while(|c| c.is_ascii_alphanumeric() || ".-:/".contains(*c)).collect();
    let host = url.trim_start_matches("https://").trim_end_matches('/');
    (host.ends_with(".trycloudflare.com") && host != "api.trycloudflare.com" && !host.contains('/')).then(|| format!("https://{host}"))
}

async fn quick_tunnel(port: u16, remote: Arc<Remote>, status: Arc<Mutex<Status>>) {
    use tokio::io::AsyncBufReadExt;
    let set = |tunnel: &str, url: Option<String>, error: Option<String>| {
        if let Ok(mut s) = status.lock() {
            s.tunnel = tunnel.into();
            if url.is_some() {
                s.connector_url = url.map(|u| format!("{u}{MCP_PATH}"));
            }
            s.error = error;
        }
    };
    let Some(bin) = find_cloudflared() else {
        set("missing", None, Some(format!("cloudflared isn't installed. Install it ({}) and start again, or use your own tunnel URL.", install_hint())));
        return;
    };
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(["tunnel", "--no-autoupdate", "--url", &format!("http://127.0.0.1:{port}")]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return set("failed", None, Some(format!("Couldn't start cloudflared: {e}"))),
    };
    let Some(stderr) = child.stderr.take() else { return set("failed", None, Some("cloudflared gave no output".into())) };
    let mut lines = tokio::io::BufReader::new(stderr).lines();
    let mut found = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
    loop {
        let next = tokio::time::timeout_at(deadline, lines.next_line()).await;
        match next {
            Ok(Ok(Some(line))) => {
                if !found {
                    if let Some(url) = tunnel_url(&line) {
                        found = true;
                        if let Ok(mut p) = remote.public.write() {
                            *p = Some(url.clone());
                        }
                        remote.server.note(&format!("remote tunnel {url}"));
                        set("up", Some(url), None);
                    }
                }
            }
            Ok(Ok(None)) | Ok(Err(_)) => break,
            Err(_) if !found => {
                set("failed", None, Some("cloudflared didn't report a tunnel address within 45 s (is the network blocking it?)".into()));
                let _ = child.kill().await;
                return;
            }
            Err(_) => {
                // Found already: keep draining the log without a deadline.
                while let Ok(Some(_)) = lines.next_line().await {}
                break;
            }
        }
    }
    let code = child.wait().await.ok().and_then(|s| s.code());
    set("failed", None, Some(format!("The tunnel stopped (cloudflared exit {}). Stop and start remote access again.", code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()))));
}

// ---- HTTP -------------------------------------------------------------------

pub fn router(remote: Arc<Remote>) -> Router {
    Router::new()
        .route(MCP_PATH, post(mcp_post).get(mcp_get).delete(mcp_delete))
        .route("/.well-known/oauth-protected-resource", get(resource_metadata))
        .route("/.well-known/oauth-protected-resource/mcp", get(resource_metadata))
        .route("/.well-known/oauth-authorization-server", get(server_metadata))
        .route("/.well-known/openid-configuration", get(server_metadata))
        .route("/register", post(register))
        .route("/authorize", get(authorize_page).post(authorize_submit))
        .route("/token", post(token))
        .route("/", get(home))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
        .with_state(remote)
}

/// The public base URL: the tunnel's, else from the Host header.
fn base(remote: &Remote, headers: &HeaderMap) -> String {
    if let Some(u) = remote.public.read().ok().and_then(|p| p.clone()) {
        return u;
    }
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("127.0.0.1");
    let host: String = host.chars().filter(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(*c)).collect();
    let local = host.starts_with("127.0.0.1") || host.starts_with("localhost") || host.starts_with('[');
    format!("{}://{host}", if local { "http" } else { "https" })
}

fn no_store(mut r: Response) -> Response {
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn oauth_error(status: u16, error: &str, description: &str) -> Response {
    no_store((StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), Json(json!({ "error": error, "error_description": description }))).into_response())
}

async fn resource_metadata(State(r): State<Arc<Remote>>, headers: HeaderMap) -> Response {
    let b = base(&r, &headers);
    Json(json!({
        "resource": format!("{b}{MCP_PATH}"),
        "authorization_servers": [b],
        "scopes_supported": ["aperture"],
        "bearer_methods_supported": ["header"],
        "resource_name": "Aperture",
        "resource_documentation": "https://github.com/TanmayDabhade/myfin/blob/main/docs/MCP.md",
    }))
    .into_response()
}

async fn server_metadata(State(r): State<Arc<Remote>>, headers: HeaderMap) -> Response {
    let b = base(&r, &headers);
    Json(json!({
        "issuer": b,
        "authorization_endpoint": format!("{b}/authorize"),
        "token_endpoint": format!("{b}/token"),
        "registration_endpoint": format!("{b}/register"),
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": ["aperture", "offline_access"],
        "authorization_response_iss_parameter_supported": true,
        "service_documentation": "https://github.com/TanmayDabhade/myfin/blob/main/docs/MCP.md",
    }))
    .into_response()
}

async fn register(State(r): State<Arc<Remote>>, body: String) -> Response {
    let v: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => return oauth_error(400, "invalid_client_metadata", "Body must be JSON"),
    };
    match r.auth.register(&v) {
        Ok(c) => {
            r.server.note(&format!("remote register {}", c["client_name"].as_str().unwrap_or("?")));
            no_store((StatusCode::CREATED, Json(c)).into_response())
        }
        Err((e, d)) => oauth_error(400, e, &d),
    }
}

async fn token(State(r): State<Arc<Remote>>, headers: HeaderMap, Form(form): Form<HashMap<String, String>>) -> Response {
    let mut form = form;
    // Public clients may still send their id with HTTP Basic.
    if !form.contains_key("client_id") {
        if let Some(id) = headers.get(header::AUTHORIZATION).and_then(|h| h.to_str().ok()).and_then(|h| h.strip_prefix("Basic ")).and_then(|b| {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.decode(b.trim()).ok()
        }) {
            if let Some((id, _)) = String::from_utf8_lossy(&id).split_once(':') {
                form.insert("client_id".into(), id.to_string());
            }
        }
    }
    match r.auth.token(&form) {
        Ok(t) => no_store(Json(t).into_response()),
        Err((s, e, d)) => oauth_error(s, e, &d),
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

fn page(status: StatusCode, title: &str, body: &str) -> Response {
    let html = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{t}</title><style>\
body{{font:15px/1.5 -apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;background:#111;color:#eee;display:flex;min-height:100vh;align-items:center;justify-content:center;margin:0}}\
main{{max-width:420px;padding:28px;border:1px solid #333;border-radius:12px;background:#1a1a1a}}h1{{font-size:20px;margin:0 0 12px}}p{{color:#bbb}}\
input{{font:600 22px ui-monospace,monospace;letter-spacing:3px;text-transform:uppercase;width:100%;box-sizing:border-box;padding:10px;border-radius:8px;border:1px solid #444;background:#0c0c0c;color:#fff;margin:8px 0 16px}}\
button{{font:inherit;padding:9px 16px;border-radius:8px;border:1px solid #444;background:#222;color:#eee;cursor:pointer;margin-right:8px}}button.primary{{background:#2d6cdf;border-color:#2d6cdf}}\
.err{{color:#ff8a80}}.warn{{color:#ffd27a;border-left:3px solid #ffd27a;padding-left:10px}}small{{color:#888}}</style></head><body><main>{body}</main></body></html>",
        t = esc(title)
    );
    let mut r = (status, html).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    no_store(r)
}

fn redirect_with(uri: &str, params: &[(&str, &str)]) -> Response {
    let q: String = params.iter().map(|(k, v)| format!("{k}={}", urlencode(v))).collect::<Vec<_>>().join("&");
    let sep = if uri.contains('?') { '&' } else { '?' };
    let mut r = StatusCode::FOUND.into_response();
    if let Ok(v) = HeaderValue::from_str(&format!("{uri}{sep}{q}")) {
        r.headers_mut().insert(header::LOCATION, v);
    }
    no_store(r)
}

fn urlencode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn approval_form(r: &AuthRequest, client: &str, error: Option<&str>) -> String {
    let hidden = |k: &str, v: &str| format!("<input type=\"hidden\" name=\"{k}\" value=\"{}\">", esc(v));
    let dest = oauth::destination(&r.redirect_uri);
    format!(
        "<h1>Give {d} access to Aperture?</h1><p>The account that started this sign-in in <b>{d}</b> will be able to read your Aperture data on this computer: loaded prices, holdings, filings, your paper account and notes. It can't trade or change anything. <small>(The app calls itself “{c}”.)</small></p>\
<p class=\"warn\"><b>Only continue if you just clicked Connect in {d} yourself.</b> If someone sent you this link, close this page: approving it would give their account your data.</p>\
<p>In Aperture, open Settings → Remote access, click <b>Get code</b> and enter it here. Codes last 10 minutes.</p>{err}<form method=\"post\" action=\"/authorize\">{h}\
<input name=\"pairing\" autocomplete=\"one-time-code\" autofocus required maxlength=\"12\" placeholder=\"XXXX-XXXX\" aria-label=\"Access code\">\
<button class=\"primary\" name=\"decision\" value=\"allow\">Allow</button><button name=\"decision\" value=\"deny\" formnovalidate>Deny</button></form>\
<p><small>Requested from {redirect}</small></p>",
        c = esc(client),
        d = esc(dest),
        err = error.map(|e| format!("<p class=\"err\">{}</p>", esc(e))).unwrap_or_default(),
        h = [
            hidden("response_type", &r.response_type),
            hidden("client_id", &r.client_id),
            hidden("redirect_uri", &r.redirect_uri),
            hidden("code_challenge", &r.code_challenge),
            hidden("code_challenge_method", &r.code_challenge_method),
            hidden("state", r.state.as_deref().unwrap_or("")),
            hidden("scope", r.scope.as_deref().unwrap_or("")),
            hidden("resource", r.resource.as_deref().unwrap_or("")),
        ]
        .concat(),
        redirect = esc(&r.redirect_uri),
    )
}

async fn authorize_page(State(r): State<Arc<Remote>>, headers: HeaderMap, Query(req): Query<AuthRequest>) -> Response {
    let client = match r.auth.check_client(&req) {
        Ok(c) => c,
        Err(e) => return page(StatusCode::BAD_REQUEST, "Can't connect", &format!("<h1>Can't connect</h1><p>{}</p>", esc(&e))),
    };
    let iss = base(&r, &headers);
    if let Err(e) = Auth::check_request(&req) {
        let mut p = vec![("error", e), ("iss", iss.as_str())];
        if let Some(s) = req.state.as_deref() {
            p.push(("state", s));
        }
        return redirect_with(&req.redirect_uri, &p);
    }
    page(StatusCode::OK, "Connect to Aperture", &approval_form(&req, &client.name, None))
}

#[derive(serde::Deserialize)]
struct Submit {
    #[serde(flatten)]
    req: AuthRequest,
    #[serde(default)]
    pairing: String,
    #[serde(default)]
    decision: String,
}

async fn authorize_submit(State(r): State<Arc<Remote>>, headers: HeaderMap, Form(f): Form<Submit>) -> Response {
    let mut req = f.req;
    req.state = req.state.filter(|s| !s.is_empty());
    let client = match r.auth.check_client(&req) {
        Ok(c) => c,
        Err(e) => return page(StatusCode::BAD_REQUEST, "Can't connect", &format!("<h1>Can't connect</h1><p>{}</p>", esc(&e))),
    };
    let iss = base(&r, &headers);
    let back = |params: Vec<(&str, &str)>| {
        let mut p = params;
        p.push(("iss", iss.as_str()));
        if let Some(s) = req.state.as_deref() {
            p.push(("state", s));
        }
        redirect_with(&req.redirect_uri, &p)
    };
    if f.decision != "allow" {
        r.server.note(&format!("remote denied {}", client.name));
        return back(vec![("error", "access_denied")]);
    }
    if let Err(e) = Auth::check_request(&req) {
        return back(vec![("error", e)]);
    }
    match r.auth.approve(&req, &f.pairing) {
        Approval::Code(code) => {
            r.server.note(&format!("remote approved {}", client.name));
            back(vec![("code", code.as_str())])
        }
        Approval::WrongCode(left) => page(StatusCode::OK, "Connect to Aperture", &approval_form(&req, &client.name, Some(&format!("That code isn't right ({left} tries left before it's thrown away).")))),
        Approval::NoCode => page(StatusCode::OK, "Connect to Aperture", &approval_form(&req, &client.name, Some("There's no valid code: it expired, was used, or had too many wrong tries. Click Get code in Aperture → Settings → Remote access and enter the new one."))),
    }
}

async fn home() -> Response {
    page(StatusCode::OK, "Aperture", "<h1>Aperture MCP server</h1><p>Add this address followed by <code>/mcp</code> as a custom connector in Claude or ChatGPT.</p>")
}

fn unauthorized(r: &Remote, headers: &HeaderMap, invalid: bool) -> Response {
    let b = base(r, headers);
    let challenge = format!("Bearer resource_metadata=\"{b}/.well-known/oauth-protected-resource/mcp\"{}", if invalid { ", error=\"invalid_token\"" } else { "" });
    let mut resp = (StatusCode::UNAUTHORIZED, Json(json!({ "error": "invalid_token", "error_description": "Sign in to Aperture first" }))).into_response();
    if let Ok(v) = HeaderValue::from_str(&challenge) {
        resp.headers_mut().insert(header::WWW_AUTHENTICATE, v);
    }
    resp
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let h = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = h.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

async fn mcp_post(State(r): State<Arc<Remote>>, headers: HeaderMap, body: String) -> Response {
    match bearer(&headers) {
        Some(t) if r.auth.verify(t) => {}
        Some(_) => return unauthorized(&r, &headers, true),
        None => return unauthorized(&r, &headers, false),
    }
    let msg: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => return (StatusCode::BAD_REQUEST, Json(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Parse error" } }))).into_response(),
    };
    let is_init = msg.get("method").and_then(Value::as_str) == Some("initialize");
    let replies: Option<Value> = match msg {
        Value::Array(items) => {
            let futs = items.into_iter().map(|m| {
                let s = r.server.clone();
                async move { s.handle(m).await }
            });
            let out: Vec<Value> = futures_join(futs).await.into_iter().flatten().collect();
            (!out.is_empty()).then_some(Value::Array(out))
        }
        one => r.server.handle(one).await,
    };
    match replies {
        Some(v) => {
            let mut resp = Json(v).into_response();
            if is_init {
                if let Ok(h) = HeaderValue::from_str(&oauth::random_token()) {
                    resp.headers_mut().insert("mcp-session-id", h);
                }
            }
            resp
        }
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn futures_join<F: std::future::Future<Output = Option<Value>> + Send + 'static>(futs: impl Iterator<Item = F>) -> Vec<Option<Value>> {
    let handles: Vec<_> = futs.map(tokio::spawn).collect();
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        out.push(h.await.ok().flatten());
    }
    out
}

async fn mcp_get(State(r): State<Arc<Remote>>, headers: HeaderMap) -> Response {
    if !bearer(&headers).is_some_and(|t| r.auth.verify(t)) {
        return unauthorized(&r, &headers, false);
    }
    // No server-initiated stream: every reply comes on its POST.
    let mut resp = StatusCode::METHOD_NOT_ALLOWED.into_response();
    resp.headers_mut().insert(header::ALLOW, HeaderValue::from_static("POST, DELETE"));
    resp
}

async fn mcp_delete() -> StatusCode {
    StatusCode::NO_CONTENT
}

/// `aperture --mcp-remote [--port N] [--public-url URL] [--no-tunnel] [--tools core] [--data DIR]`
pub fn cli(args: &[String]) -> i32 {
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let Some(dir) = arg("--data").map(PathBuf::from).or_else(super::store::default_data_dir) else {
        eprintln!("aperture --mcp-remote: can't find the data folder; pass --data <folder>");
        return 2;
    };
    let opts = Options {
        port: arg("--port").and_then(|p| p.parse().ok()),
        public_url: arg("--public-url"),
        tunnel: !args.iter().any(|a| a == "--no-tunnel"),
        core_only: arg("--tools").as_deref() == Some("core"),
    };
    let h = match start(dir, opts) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("aperture --mcp-remote: {e}");
            return 1;
        }
    };
    let mut shown = String::new();
    for _ in 0..120 {
        let s = h.status();
        let line = format!("{}|{}|{}", s.connector_url.clone().unwrap_or_default(), s.tunnel, s.error.clone().unwrap_or_default());
        if line != shown {
            shown = line;
            eprintln!("Local:      {}", s.local_url.clone().unwrap_or_default());
            if let Some(u) = &s.connector_url {
                eprintln!("Connector:  {u}   (paste into Claude or ChatGPT as a custom connector)");
            }
            if let Some(e) = &s.error {
                eprintln!("Tunnel:     {e}");
            }
            if let Some((code, exp)) = h.auth.pairing_code().or_else(|| Some(h.auth.new_pairing_code())) {
                eprintln!("Access code: {code}   (for the next {} min, one use; `aperture --mcp-remote-code` makes another)", exp.saturating_sub(oauth::now()).div_ceil(60));
            }
        }
        if s.tunnel != "starting" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    eprintln!("Running. Ctrl-C stops it.");
    h.wait();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_quick_tunnel_address_from_cloudflared_logs() {
        let line = "2026-12-10T20:00:00Z INF |  https://brave-otter-sun-river.trycloudflare.com                          |";
        assert_eq!(tunnel_url(line).as_deref(), Some("https://brave-otter-sun-river.trycloudflare.com"));
        assert_eq!(tunnel_url("INF Requesting new quick Tunnel on trycloudflare.com..."), None);
        assert_eq!(tunnel_url("ERR https://api.trycloudflare.com/tunnel failed"), None);
        assert_eq!(tunnel_url("https://evil.com/x.trycloudflare.com"), None);
    }

    #[test]
    fn public_urls_must_be_https_hosts() {
        assert_eq!(clean_url("https://ap.example.com/mcp/").unwrap(), "https://ap.example.com");
        assert_eq!(clean_url(" https://ap.example.com ").unwrap(), "https://ap.example.com");
        assert!(clean_url("http://ap.example.com").is_err());
        assert!(clean_url("https://ap.example.com/sub/path").is_err());
        assert!(clean_url("https://user@ap.example.com").is_err());
    }

    /// The whole connector flow against a real socket, as Claude and ChatGPT run it.
    #[test]
    fn a_client_discovers_signs_in_and_calls_tools_over_http() {
        let dir = super::super::store::tests::fixture("remote-http");
        let h = start(dir.clone(), Options { port: None, public_url: None, tunnel: false, core_only: false }).unwrap();
        let local = h.status().local_url.unwrap();
        let base = local.trim_end_matches(MCP_PATH).to_string();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        rt.block_on(async {
            let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"claude-ai","version":"1"}}});
            // 1. Unauthenticated: 401 pointing at the metadata.
            let r = http.post(&local).json(&init).send().await.unwrap();
            assert_eq!(r.status(), 401);
            let challenge = r.headers()["www-authenticate"].to_str().unwrap().to_string();
            assert_eq!(challenge, format!("Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\""));
            let r = http.post(&local).bearer_auth("forged").json(&init).send().await.unwrap();
            assert_eq!(r.status(), 401);
            assert!(r.headers()["www-authenticate"].to_str().unwrap().contains("invalid_token"));

            // 2. Discovery.
            let prm: Value = http.get(format!("{base}/.well-known/oauth-protected-resource/mcp")).send().await.unwrap().json().await.unwrap();
            assert_eq!(prm["resource"], local);
            let asm: Value = http.get(format!("{base}/.well-known/oauth-authorization-server")).send().await.unwrap().json().await.unwrap();
            assert_eq!(asm["issuer"], prm["authorization_servers"][0]);
            assert_eq!(asm["code_challenge_methods_supported"], json!(["S256"]));
            assert_eq!(asm["authorization_response_iss_parameter_supported"], true);

            // 3. Registration.
            let bad = http.post(format!("{base}/register")).json(&json!({"redirect_uris":["https://evil.example/cb"]})).send().await.unwrap();
            assert_eq!(bad.status(), 400);
            let reg: Value = http.post(format!("{base}/register")).json(&json!({"client_name":"Claude","redirect_uris":["https://claude.ai/api/mcp/auth_callback"],"token_endpoint_auth_method":"none"})).send().await.unwrap().json().await.unwrap();
            let id = reg["client_id"].as_str().unwrap().to_string();

            // 4. Authorization page, wrong code, right code.
            let verifier = oauth::random_token() + "xxxxxxxxxx";
            let q = [
                ("response_type", "code"),
                ("client_id", id.as_str()),
                ("redirect_uri", "https://claude.ai/api/mcp/auth_callback"),
                ("code_challenge", &oauth::pkce_s256(&verifier)),
                ("code_challenge_method", "S256"),
                ("state", "st<a>te"),
                ("scope", "aperture"),
                ("resource", local.as_str()),
            ];
            let r = http.get(format!("{base}/authorize")).query(&q).send().await.unwrap();
            assert_eq!(r.status(), 200);
            assert!(r.headers()["content-security-policy"].to_str().unwrap().contains("frame-ancestors 'none'"));
            let html = r.text().await.unwrap();
            assert!(html.contains("Give Claude (claude.ai) access to Aperture?") && html.contains("If someone sent you this link"), "{html}");
            assert!(html.contains("st&lt;a&gt;te") && !html.contains("st<a>te"));
            let r = http.get(format!("{base}/authorize")).query(&[("client_id", id.as_str()), ("redirect_uri", "https://evil.example/cb"), ("response_type", "code")]).send().await.unwrap();
            assert_eq!(r.status(), 400, "an unregistered redirect gets an error page, never a redirect");

            let mut form: Vec<(&str, String)> = q.iter().map(|(k, v)| (*k, v.to_string())).collect();
            form.push(("decision", "allow".into()));
            form.push(("pairing", "WRONG-CODE".into()));
            let r = http.post(format!("{base}/authorize")).form(&form).send().await.unwrap();
            assert_eq!(r.status(), 200);
            let page_text = r.text().await.unwrap();
            assert!(page_text.contains("no valid code"), "no code was made yet");
            form.pop();
            form.push(("pairing", h.auth.new_pairing_code().0));
            let r = http.post(format!("{base}/authorize")).form(&form).send().await.unwrap();
            assert_eq!(r.status(), 302);
            let loc = reqwest::Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
            assert_eq!(loc.as_str().split('?').next().unwrap(), "https://claude.ai/api/mcp/auth_callback");
            let params: HashMap<String, String> = loc.query_pairs().into_owned().collect();
            assert_eq!(params["state"], "st<a>te");
            assert_eq!(params["iss"], base);
            let code = params["code"].clone();

            // 5. Token exchange (form-encoded) and a tools call.
            let tok = http.post(format!("{base}/token")).form(&[("grant_type", "authorization_code"), ("code", &code), ("code_verifier", &verifier), ("client_id", &id), ("redirect_uri", "https://claude.ai/api/mcp/auth_callback"), ("resource", &local)]).send().await.unwrap();
            assert_eq!(tok.status(), 200);
            assert_eq!(tok.headers()["cache-control"], "no-store");
            let tok: Value = tok.json().await.unwrap();
            let access = tok["access_token"].as_str().unwrap().to_string();
            let r = http.post(&local).bearer_auth(&access).json(&init).send().await.unwrap();
            assert_eq!(r.status(), 200);
            assert!(r.headers().contains_key("mcp-session-id"));
            let v: Value = r.json().await.unwrap();
            assert_eq!(v["result"]["serverInfo"]["name"], "aperture");
            let r = http.post(&local).bearer_auth(&access).json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"})).send().await.unwrap();
            assert_eq!(r.status(), 202);
            let v: Value = http.post(&local).bearer_auth(&access).json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"aperture_search","arguments":{"query":"apple"}}})).send().await.unwrap().json().await.unwrap();
            assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("AAPL\tApple Inc"), "{v}");
            let v: Value = http.post(&local).bearer_auth(&access).json(&json!([{"jsonrpc":"2.0","id":3,"method":"ping"},{"jsonrpc":"2.0","id":4,"method":"tools/list"}])).send().await.unwrap().json().await.unwrap();
            assert_eq!(v.as_array().unwrap().len(), 2);
            assert_eq!(http.get(&local).bearer_auth(&access).send().await.unwrap().status(), 405);

            // 6. Refresh rotates; signing everyone out ends access.
            let r2: Value = http.post(format!("{base}/token")).form(&[("grant_type", "refresh_token"), ("refresh_token", tok["refresh_token"].as_str().unwrap()), ("client_id", &id)]).send().await.unwrap().json().await.unwrap();
            assert!(r2["access_token"].is_string());
            let again = http.post(format!("{base}/token")).form(&[("grant_type", "refresh_token"), ("refresh_token", tok["refresh_token"].as_str().unwrap())]).send().await.unwrap();
            assert_eq!(again.status(), 400);
            assert_eq!(again.json::<Value>().await.unwrap()["error"], "invalid_grant");
            h.auth.revoke_all();
            assert_eq!(http.post(&local).bearer_auth(r2["access_token"].as_str().unwrap()).json(&init).send().await.unwrap().status(), 401);
        });
        drop(h);
        std::fs::remove_dir_all(dir).ok();
    }
}
