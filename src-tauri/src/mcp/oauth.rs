//! Sign-in for remote MCP clients (claude.ai, Claude Desktop/mobile custom
//! connectors, ChatGPT connectors): a small OAuth 2.1 authorization server.
//!
//! - Clients register themselves (RFC 7591), but only with redirect URIs on
//!   the allowlist below: Claude's and ChatGPT's callbacks and loopback.
//! - Authorization codes need PKCE S256 and last five minutes.
//! - The person approves a connection by typing an access code they create
//!   in Aperture (Settings → Remote access → Get code) just before connecting.
//!   A code lasts ten minutes, works once, and is thrown away after five wrong
//!   tries; with no code outstanding nothing can be approved, so a sign-in
//!   link someone else sends can't be completed with a standing secret.
//! - The approval page names where access will go (Claude, ChatGPT or a
//!   program on this computer) from the registered redirect, not from the
//!   name the app chose for itself.
//! - Several processes may share the state file (the app and
//!   `aperture --mcp-remote`): each re-reads it when it changes, so signing
//!   out anywhere signs out everywhere.
//! - Access tokens last an hour; refresh tokens 30 days and rotate on use.
//!   Only SHA-256 hashes of tokens are stored, in `mcp-remote.json`
//!   (owner-only permissions).
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const FILE: &str = "mcp-remote.json";
pub const ACCESS_TTL: u64 = 3600;
pub const REFRESH_TTL: u64 = 30 * 86400;
const CODE_TTL: u64 = 300;
const MAX_CLIENTS: usize = 64;
const MAX_FAILS: u32 = 5;
/// How long an access code from Settings stays usable.
pub const PAIRING_TTL: u64 = 600;
/// Letters and digits that can't be confused when read aloud or typed.
const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

#[derive(Serialize, Deserialize, Clone)]
pub struct Client {
    pub name: String,
    pub redirect_uris: Vec<String>,
    pub created: u64,
}

#[derive(Serialize, Deserialize, Clone)]
struct Token {
    client: String,
    kind: String,
    expires: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    #[serde(default)]
    pairing: String,
    /// Unix seconds; the code is void at or after this (0 = no code).
    #[serde(default)]
    pairing_expires: u64,
    #[serde(default)]
    pairing_fails: u32,
    #[serde(default)]
    clients: BTreeMap<String, Client>,
    /// Keyed by the token's SHA-256 (hex).
    #[serde(default)]
    tokens: BTreeMap<String, Token>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    public_url: Option<String>,
}

struct Grant {
    client: String,
    redirect_uri: String,
    challenge: String,
    expires: u64,
}

/// A validated authorization request, carried through the approval page.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct AuthRequest {
    #[serde(default)]
    pub response_type: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub redirect_uri: String,
    #[serde(default)]
    pub code_challenge: String,
    #[serde(default)]
    pub code_challenge_method: String,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub resource: Option<String>,
}

pub struct Auth {
    path: PathBuf,
    saved: Mutex<Saved>,
    codes: Mutex<HashMap<String, Grant>>,
    /// The state file's (modified time, length) when this process last read or wrote it.
    seen: Mutex<Option<(std::time::SystemTime, u64)>>,
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("the system random number generator is unavailable");
    b
}

/// 256 random bits, URL-safe.
pub fn random_token() -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes::<32>())
}

fn hash(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn new_pairing() -> String {
    let b = random_bytes::<8>();
    let c: String = b.iter().map(|x| ALPHABET[*x as usize % ALPHABET.len()] as char).collect();
    format!("{}-{}", &c[..4], &c[4..])
}

fn normalize_code(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect()
}

/// Same-length strings compared without stopping at the first difference.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Redirect URIs a client may register: Claude's and ChatGPT's OAuth
/// callbacks, and loopback for local clients such as Claude Code.
pub fn redirect_allowed(uri: &str) -> bool {
    const EXACT: [&str; 3] = ["https://claude.ai/api/mcp/auth_callback", "https://claude.com/api/mcp/auth_callback", "https://chatgpt.com/connector_platform_oauth_redirect"];
    if EXACT.contains(&uri) {
        return true;
    }
    if let Some(rest) = uri.strip_prefix("https://chatgpt.com/connector/oauth/") {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
    }
    for host in ["http://localhost", "http://127.0.0.1"] {
        if let Some(rest) = uri.strip_prefix(host) {
            // Optional :port, then a path (or nothing). No userinfo tricks: the host is exact.
            let rest = match rest.strip_prefix(':') {
                Some(r) => {
                    let digits = r.chars().take_while(|c| c.is_ascii_digit()).count();
                    if digits == 0 || digits > 5 {
                        return false;
                    }
                    &r[digits..]
                }
                None => rest,
            };
            return rest.is_empty() || rest.starts_with('/');
        }
    }
    false
}

/// Where access goes, from the redirect address (never the app's own name).
pub fn destination(redirect: &str) -> &'static str {
    if redirect.starts_with("https://claude.ai/") || redirect.starts_with("https://claude.com/") {
        "Claude (claude.ai)"
    } else if redirect.starts_with("https://chatgpt.com/") {
        "ChatGPT (chatgpt.com)"
    } else {
        "a program on this computer"
    }
}

/// Loopback redirects match whatever port the client listens on this time (RFC 8252).
fn redirect_matches(registered: &str, given: &str) -> bool {
    if registered == given {
        return true;
    }
    let strip = |u: &str| -> Option<String> {
        for host in ["http://localhost", "http://127.0.0.1"] {
            if let Some(rest) = u.strip_prefix(host) {
                let rest = rest.strip_prefix(':').map(|r| r.trim_start_matches(|c: char| c.is_ascii_digit())).unwrap_or(rest);
                return Some(format!("loopback{rest}"));
            }
        }
        None
    };
    matches!((strip(registered), strip(given)), (Some(a), Some(b)) if a == b)
}

pub fn pkce_s256(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

#[derive(Debug, PartialEq)]
pub enum Approval {
    /// Redirect here (code, state and iss already added by the caller).
    Code(String),
    /// Wrong code; this many tries remain before the code is thrown away.
    WrongCode(u32),
    /// No valid code: get one in Aperture first.
    NoCode,
}

impl Auth {
    pub fn open(dir: &Path) -> Self {
        let path = dir.join(FILE);
        let a = Auth { path, saved: Mutex::new(Saved::default()), codes: Mutex::new(HashMap::new()), seen: Mutex::new(None) };
        a.sync();
        a
    }

    fn stamp(&self) -> Option<(std::time::SystemTime, u64)> {
        std::fs::metadata(&self.path).ok().and_then(|m| Some((m.modified().ok()?, m.len())))
    }

    /// Re-reads the state file if another process changed it.
    fn sync(&self) {
        let now_seen = self.stamp();
        let Ok(mut seen) = self.seen.lock() else { return };
        if now_seen.is_some() && *seen == now_seen {
            return;
        }
        if let Some(fresh) = std::fs::read_to_string(&self.path).ok().and_then(|t| serde_json::from_str::<Saved>(&t).ok()) {
            if let Ok(mut s) = self.saved.lock() {
                *s = fresh;
            }
        }
        *seen = now_seen;
    }

    fn save(&self) {
        let Ok(mut s) = self.saved.lock() else { return };
        let t = now();
        s.tokens.retain(|_, v| v.expires > t);
        let Ok(text) = serde_json::to_string_pretty(&*s) else { return };
        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
            let _ = std::fs::rename(&tmp, &self.path);
        }
        drop(s);
        if let Ok(mut seen) = self.seen.lock() {
            *seen = self.stamp();
        }
    }

    /// The access code and when it expires, if one is outstanding.
    pub fn pairing_code(&self) -> Option<(String, u64)> {
        self.sync();
        let s = self.saved.lock().ok()?;
        (!s.pairing.is_empty() && s.pairing_expires > now()).then(|| (s.pairing.clone(), s.pairing_expires))
    }

    pub fn port(&self) -> Option<u16> {
        self.saved.lock().ok().and_then(|s| s.port)
    }

    pub fn public_url(&self) -> Option<String> {
        self.saved.lock().ok().and_then(|s| s.public_url.clone())
    }

    pub fn remember(&self, port: Option<u16>, public_url: Option<Option<String>>) {
        self.sync();
        if let Ok(mut s) = self.saved.lock() {
            if port.is_some() {
                s.port = port;
            }
            if let Some(u) = public_url {
                s.public_url = u;
            }
        }
        self.save();
    }

    /// Apps with a live sign-in: [{name, since}].
    pub fn connections(&self) -> Vec<Value> {
        self.sync();
        let Ok(s) = self.saved.lock() else { return vec![] };
        let t = now();
        s.clients
            .iter()
            .filter(|(id, _)| s.tokens.values().any(|k| &k.client == *id && k.kind == "refresh" && k.expires > t))
            .map(|(_, c)| json!({ "name": c.name, "since": c.created }))
            .collect()
    }

    /// Signs every app out and voids any access code.
    pub fn revoke_all(&self) {
        self.sync();
        if let Ok(mut s) = self.saved.lock() {
            s.tokens.clear();
            s.clients.clear();
            s.pairing.clear();
            s.pairing_expires = 0;
            s.pairing_fails = 0;
        }
        if let Ok(mut c) = self.codes.lock() {
            c.clear();
        }
        self.save();
    }

    /// A fresh access code, valid for PAIRING_TTL seconds.
    pub fn new_pairing_code(&self) -> (String, u64) {
        self.sync();
        let out = match self.saved.lock() {
            Ok(mut s) => {
                s.pairing = new_pairing();
                s.pairing_expires = now() + PAIRING_TTL;
                s.pairing_fails = 0;
                (s.pairing.clone(), s.pairing_expires)
            }
            Err(_) => (String::new(), 0),
        };
        self.save();
        out
    }

    fn clear_pairing(&self) {
        if let Ok(mut s) = self.saved.lock() {
            s.pairing.clear();
            s.pairing_expires = 0;
            s.pairing_fails = 0;
        }
        self.save();
    }

    /// RFC 7591 registration. Returns the client information response.
    pub fn register(&self, body: &Value) -> Result<Value, (&'static str, String)> {
        self.sync();
        let uris: Vec<String> = body["redirect_uris"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default();
        if uris.is_empty() {
            return Err(("invalid_redirect_uri", "redirect_uris is required".into()));
        }
        if let Some(bad) = uris.iter().find(|u| !redirect_allowed(u)) {
            return Err(("invalid_redirect_uri", format!("Aperture only signs in Claude, ChatGPT and local clients; {bad} isn't allowed")));
        }
        if let Some(m) = body["token_endpoint_auth_method"].as_str() {
            if m != "none" {
                return Err(("invalid_client_metadata", "Only public clients (token_endpoint_auth_method none) are supported".into()));
            }
        }
        let name: String = body["client_name"].as_str().unwrap_or("MCP client").chars().filter(|c| !c.is_control()).take(80).collect();
        let id = format!("ap_{}", &random_token()[..24]);
        let created = now();
        {
            let mut s = self.saved.lock().map_err(|_| ("server_error", "state unavailable".to_string()))?;
            // Keep registrations bounded: drop the oldest that holds no sign-in.
            while s.clients.len() >= MAX_CLIENTS {
                let live: std::collections::HashSet<String> = s.tokens.values().map(|t| t.client.clone()).collect();
                let victim = s.clients.iter().filter(|(k, _)| !live.contains(*k)).min_by_key(|(_, c)| c.created).or_else(|| s.clients.iter().min_by_key(|(_, c)| c.created)).map(|(k, _)| k.clone());
                match victim {
                    Some(v) => {
                        s.clients.remove(&v);
                        s.tokens.retain(|_, t| t.client != v);
                    }
                    None => break,
                }
            }
            s.clients.insert(id.clone(), Client { name: name.clone(), redirect_uris: uris.clone(), created });
        }
        self.save();
        Ok(json!({
            "client_id": id,
            "client_id_issued_at": created,
            "client_name": name,
            "redirect_uris": uris,
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        }))
    }

    pub fn client(&self, id: &str) -> Option<Client> {
        self.sync();
        self.saved.lock().ok().and_then(|s| s.clients.get(id).cloned())
    }

    /// Checks the client and redirect. Err(message) means: show an error
    /// page, never redirect (the redirect itself isn't trusted).
    pub fn check_client(&self, r: &AuthRequest) -> Result<Client, String> {
        let c = self.client(&r.client_id).ok_or("This app isn't registered with Aperture (or was signed out). Remove the connector and add it again.")?;
        if !c.redirect_uris.iter().any(|u| redirect_matches(u, &r.redirect_uri)) {
            return Err("The redirect address doesn't match the app's registration.".into());
        }
        Ok(c)
    }

    /// Checks the rest of the request. Err(oauth error code) is sent back to
    /// the (verified) redirect URI.
    pub fn check_request(r: &AuthRequest) -> Result<(), &'static str> {
        if r.response_type != "code" {
            return Err("unsupported_response_type");
        }
        if r.code_challenge_method != "S256" || r.code_challenge.len() < 43 || r.code_challenge.len() > 128 {
            return Err("invalid_request");
        }
        Ok(())
    }

    /// The person typed `typed` on the approval page.
    pub fn approve(&self, r: &AuthRequest, typed: &str) -> Approval {
        if self.check_client(r).is_err() || Self::check_request(r).is_err() {
            return Approval::NoCode;
        }
        let Some((expected, _)) = self.pairing_code() else { return Approval::NoCode };
        if !same(&normalize_code(typed), &normalize_code(&expected)) {
            let fails = match self.saved.lock() {
                Ok(mut s) => {
                    s.pairing_fails += 1;
                    s.pairing_fails
                }
                Err(_) => MAX_FAILS,
            };
            if fails >= MAX_FAILS {
                // Guessing gets five tries per code; then the code is gone.
                self.clear_pairing();
                return Approval::NoCode;
            }
            self.save();
            return Approval::WrongCode(MAX_FAILS - fails);
        }
        // One use per code.
        self.clear_pairing();
        let code = random_token();
        if let Ok(mut c) = self.codes.lock() {
            let t = now();
            c.retain(|_, g| g.expires > t);
            c.insert(hash(&code), Grant { client: r.client_id.clone(), redirect_uri: r.redirect_uri.clone(), challenge: r.code_challenge.clone(), expires: t + CODE_TTL });
        }
        Approval::Code(code)
    }

    fn issue(&self, client: &str) -> Value {
        let (access, refresh) = (random_token(), random_token());
        let t = now();
        if let Ok(mut s) = self.saved.lock() {
            s.tokens.insert(hash(&access), Token { client: client.into(), kind: "access".into(), expires: t + ACCESS_TTL });
            s.tokens.insert(hash(&refresh), Token { client: client.into(), kind: "refresh".into(), expires: t + REFRESH_TTL });
        }
        self.save();
        json!({ "access_token": access, "token_type": "Bearer", "expires_in": ACCESS_TTL, "refresh_token": refresh, "scope": "aperture" })
    }

    /// The token endpoint. Err((status, oauth error, description)).
    pub fn token(&self, form: &HashMap<String, String>) -> Result<Value, (u16, &'static str, String)> {
        self.sync();
        let get = |k: &str| form.get(k).map(String::as_str).unwrap_or("");
        let client = get("client_id");
        match get("grant_type") {
            "authorization_code" => {
                let grant = self.codes.lock().ok().and_then(|mut c| c.remove(&hash(get("code")))).ok_or((400, "invalid_grant", "Unknown or used authorization code".to_string()))?;
                if grant.expires < now() {
                    return Err((400, "invalid_grant", "The authorization code expired".into()));
                }
                if !client.is_empty() && client != grant.client {
                    return Err((400, "invalid_grant", "The code was issued to another client".into()));
                }
                if !get("redirect_uri").is_empty() && get("redirect_uri") != grant.redirect_uri {
                    return Err((400, "invalid_grant", "redirect_uri doesn't match".into()));
                }
                let verifier = get("code_verifier");
                if verifier.len() < 43 || verifier.len() > 128 || !same(&pkce_s256(verifier), &grant.challenge) {
                    return Err((400, "invalid_grant", "PKCE verification failed".into()));
                }
                Ok(self.issue(&grant.client))
            }
            "refresh_token" => {
                let key = hash(get("refresh_token"));
                let old = {
                    let mut s = self.saved.lock().map_err(|_| (500, "server_error", "state unavailable".to_string()))?;
                    match s.tokens.get(&key) {
                        Some(t) if t.kind == "refresh" && t.expires > now() && (client.is_empty() || client == t.client) && s.clients.contains_key(&t.client) => s.tokens.remove(&key),
                        _ => None,
                    }
                };
                let old = old.ok_or((400, "invalid_grant", "Unknown, expired or already used refresh token".to_string()))?;
                Ok(self.issue(&old.client))
            }
            "" => Err((400, "invalid_request", "grant_type is required".into())),
            _ => Err((400, "unsupported_grant_type", "Use authorization_code or refresh_token".into())),
        }
    }

    /// Whether a bearer token may call the MCP endpoint.
    pub fn verify(&self, access: &str) -> bool {
        if access.is_empty() {
            return false;
        }
        let key = hash(access);
        self.sync();
        self.saved.lock().map(|s| matches!(s.tokens.get(&key), Some(t) if t.kind == "access" && t.expires > now() && s.clients.contains_key(&t.client))).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aperture-oauth-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub fn request(client: &str, redirect: &str, verifier: &str) -> AuthRequest {
        AuthRequest {
            response_type: "code".into(),
            client_id: client.into(),
            redirect_uri: redirect.into(),
            code_challenge: pkce_s256(verifier),
            code_challenge_method: "S256".into(),
            state: Some("s1".into()),
            ..Default::default()
        }
    }

    #[test]
    fn redirect_allowlist_admits_claude_chatgpt_and_loopback_only() {
        for ok in [
            "https://claude.ai/api/mcp/auth_callback",
            "https://claude.com/api/mcp/auth_callback",
            "https://chatgpt.com/connector_platform_oauth_redirect",
            "https://chatgpt.com/connector/oauth/abc_123",
            "http://localhost:3118/callback",
            "http://127.0.0.1/cb",
            "http://localhost",
        ] {
            assert!(redirect_allowed(ok), "{ok}");
        }
        for bad in [
            "https://evil.com/api/mcp/auth_callback",
            "https://claude.ai.evil.com/api/mcp/auth_callback",
            "https://claude.ai/api/mcp/auth_callback/../x",
            "http://localhost.evil.com/cb",
            "http://localhost@evil.com/cb",
            "http://localhost:99999999/cb",
            "https://chatgpt.com/connector/oauth/../../x",
            "javascript:alert(1)",
            "",
        ] {
            assert!(!redirect_allowed(bad), "{bad}");
        }
        assert!(redirect_matches("http://127.0.0.1:1/cb", "http://127.0.0.1:5555/cb"));
        assert!(!redirect_matches("http://127.0.0.1:1/cb", "http://127.0.0.1:5555/other"));
        assert!(!redirect_matches("https://claude.ai/api/mcp/auth_callback", "https://claude.com/api/mcp/auth_callback"));
    }

    #[test]
    fn full_sign_in_with_pkce_refresh_rotation_and_revocation() {
        let d = dir("flow");
        let a = Auth::open(&d);
        assert!(a.register(&json!({"redirect_uris":["https://evil.com/cb"]})).is_err());
        let c = a.register(&json!({"client_name":"Claude","redirect_uris":["https://claude.ai/api/mcp/auth_callback"]})).unwrap();
        let id = c["client_id"].as_str().unwrap().to_string();
        let verifier = "v".repeat(50);
        let req = request(&id, "https://claude.ai/api/mcp/auth_callback", &verifier);
        assert!(a.check_client(&req).is_ok());
        assert!(a.check_client(&request(&id, "https://claude.com/api/mcp/auth_callback", &verifier)).is_err());

        assert_eq!(a.approve(&req, "ABCD-EFGH"), Approval::NoCode, "nothing can be approved until a code is made");
        let (first, exp) = a.new_pairing_code();
        assert!(exp > now() && exp <= now() + PAIRING_TTL);
        assert_eq!(a.approve(&req, "nope"), Approval::WrongCode(4));
        let Approval::Code(code) = a.approve(&req, &first.to_lowercase().replace('-', " ")) else { panic!("approval") };
        assert!(a.pairing_code().is_none(), "the code is single-use");
        assert_eq!(a.approve(&req, &first), Approval::NoCode);

        let form = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>();
        // Wrong verifier burns the code.
        assert_eq!(a.token(&form(&[("grant_type", "authorization_code"), ("code", &code), ("code_verifier", &"w".repeat(50)), ("client_id", &id)])).unwrap_err().1, "invalid_grant");
        let Approval::Code(code) = a.approve(&req, &a.new_pairing_code().0) else { panic!() };
        let t = a.token(&form(&[("grant_type", "authorization_code"), ("code", &code), ("code_verifier", &verifier), ("client_id", &id), ("redirect_uri", "https://claude.ai/api/mcp/auth_callback")])).unwrap();
        assert!(a.token(&form(&[("grant_type", "authorization_code"), ("code", &code), ("code_verifier", &verifier)])).is_err(), "codes are single-use");
        let access = t["access_token"].as_str().unwrap().to_string();
        let refresh = t["refresh_token"].as_str().unwrap().to_string();
        assert!(a.verify(&access));
        assert!(!a.verify(&refresh), "a refresh token isn't an access token");
        assert_eq!(a.connections().len(), 1);

        // Survives a restart (hashes only on disk).
        let text = std::fs::read_to_string(d.join(FILE)).unwrap();
        assert!(!text.contains(&access) && !text.contains(&refresh));
        let a = Auth::open(&d);
        assert!(a.verify(&access));

        let t2 = a.token(&form(&[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("client_id", &id)])).unwrap();
        assert_ne!(t2["refresh_token"], refresh);
        assert_eq!(a.token(&form(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)])).unwrap_err().1, "invalid_grant", "refresh tokens rotate");
        assert!(a.verify(t2["access_token"].as_str().unwrap()));

        a.new_pairing_code();
        a.revoke_all();
        assert!(!a.verify(t2["access_token"].as_str().unwrap()));
        assert!(a.connections().is_empty());
        assert!(a.pairing_code().is_none());
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn five_wrong_tries_burn_the_code_without_locking_anyone_out() {
        let d = dir("burn");
        let a = Auth::open(&d);
        let id = a.register(&json!({"redirect_uris":["http://localhost/cb"]})).unwrap()["client_id"].as_str().unwrap().to_string();
        let req = request(&id, "http://localhost:4000/cb", &"x".repeat(43));
        let (code, _) = a.new_pairing_code();
        for left in (1..MAX_FAILS).rev() {
            assert_eq!(a.approve(&req, "AAAA-AAAA"), Approval::WrongCode(left));
        }
        assert_eq!(a.approve(&req, "AAAA-AAAA"), Approval::NoCode);
        assert_eq!(a.approve(&req, &code), Approval::NoCode, "the burned code is gone");
        let (fresh, _) = a.new_pairing_code();
        assert!(matches!(a.approve(&req, &fresh), Approval::Code(_)), "a new code works at once: no lockout");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn expired_codes_are_refused() {
        let d = dir("expire");
        let a = Auth::open(&d);
        let id = a.register(&json!({"redirect_uris":["http://localhost/cb"]})).unwrap()["client_id"].as_str().unwrap().to_string();
        let (code, _) = a.new_pairing_code();
        a.saved.lock().unwrap().pairing_expires = now() - 1;
        assert_eq!(a.approve(&request(&id, "http://localhost/cb", &"x".repeat(43)), &code), Approval::NoCode);
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn signing_out_in_one_process_signs_out_the_other() {
        let d = dir("share");
        let server = Auth::open(&d); // e.g. `aperture --mcp-remote`
        let id = server.register(&json!({"redirect_uris":["https://claude.ai/api/mcp/auth_callback"]})).unwrap()["client_id"].as_str().unwrap().to_string();
        let verifier = "v".repeat(50);
        let req = request(&id, "https://claude.ai/api/mcp/auth_callback", &verifier);
        let app = Auth::open(&d); // the desktop app's Settings
        let (code, _) = app.new_pairing_code();
        let Approval::Code(grant) = server.approve(&req, &code) else { panic!("the server sees the app's new code") };
        let form: HashMap<String, String> = [("grant_type", "authorization_code"), ("code", grant.as_str()), ("code_verifier", verifier.as_str())].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let t = server.token(&form).unwrap();
        let access = t["access_token"].as_str().unwrap();
        assert!(server.verify(access));
        assert_eq!(app.connections().len(), 1);
        std::thread::sleep(std::time::Duration::from_millis(20));
        app.revoke_all();
        assert!(!server.verify(access), "revocation reaches the other process");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn the_destination_comes_from_the_redirect_not_the_name() {
        assert_eq!(destination("https://chatgpt.com/connector/oauth/abc"), "ChatGPT (chatgpt.com)");
        assert_eq!(destination("https://claude.ai/api/mcp/auth_callback"), "Claude (claude.ai)");
        assert_eq!(destination("http://127.0.0.1:9/cb"), "a program on this computer");
    }

    #[test]
    fn requests_without_s256_pkce_are_refused() {
        let mut r = request("c", "http://localhost/cb", &"x".repeat(43));
        assert!(Auth::check_request(&r).is_ok());
        r.code_challenge_method = "plain".into();
        assert_eq!(Auth::check_request(&r), Err("invalid_request"));
        r.code_challenge_method = "S256".into();
        r.response_type = "token".into();
        assert_eq!(Auth::check_request(&r), Err("unsupported_response_type"));
        assert_eq!(pkce_s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM", "RFC 7636 appendix B");
    }
}
