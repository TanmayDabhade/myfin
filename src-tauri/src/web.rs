//! The two internet tools shared by Aperture Analyst and the MCP server: a
//! news search and a reader for public web pages.
use crate::analyst;
use serde_json::{json, Value};
use std::time::Duration;

const AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Safari/605.1.15";

pub async fn news(client: &reqwest::Client, query: &str) -> Result<Vec<analyst::NewsItem>, String> {
    if query.trim().is_empty() {
        return Err("Empty search".into());
    }
    let resp = client
        .get(analyst::news_url(query))
        .header("User-Agent", AGENT)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| "News search is unreachable right now.".to_string())?;
    if !resp.status().is_success() {
        return Err(format!("News search returned HTTP {}", resp.status().as_u16()));
    }
    let xml = resp.text().await.map_err(|e| e.to_string())?;
    Ok(analyst::parse_rss(&xml, 8))
}

/// Reads a public web page as plain text. Each hop of a redirect is checked,
/// and the connection is pinned to an address that was checked, so a page
/// can't steer the analyst onto this computer or the local network.
pub async fn read(url: &str) -> Result<Value, String> {
    let mut current = analyst::public_url(url)?;
    for _ in 0..4 {
        let host = current.host_str().ok_or("No host")?.to_string();
        let port = current.port_or_known_default().unwrap_or(443);
        let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port)).await.map_err(|_| "That site's address couldn't be found.".to_string())?.collect();
        let addr = *addrs.first().ok_or("That site's address couldn't be found.")?;
        if addrs.iter().any(|a| analyst::private_ip(&a.ip())) {
            return Err("Local addresses can't be read".into());
        }
        // No proxy: a proxy would look the name up again itself and skip
        // the address check above.
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve(&host, addr)
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| e.to_string())?;
        let mut resp = client
            .get(current.clone())
            .header("User-Agent", AGENT)
            .header("Accept", "text/html,text/plain;q=0.9")
            .send()
            .await
            .map_err(|_| "That page couldn't be reached.".to_string())?;
        if resp.status().is_redirection() {
            let next = resp.headers().get("location").and_then(|l| l.to_str().ok()).ok_or("Bad redirect")?;
            current = analyst::public_url(current.join(next).map_err(|_| "Bad redirect")?.as_str())?;
            continue;
        }
        if !resp.status().is_success() {
            return Err(format!("The page returned HTTP {} (it may need a subscription).", resp.status().as_u16()));
        }
        let kind = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
        if !(kind.is_empty() || kind.contains("text/html") || kind.contains("text/plain") || kind.contains("xhtml")) {
            return Err("Only web pages can be read, not files.".into());
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
            body.extend_from_slice(&chunk);
            if body.len() > 3_000_000 {
                break;
            }
        }
        let html = String::from_utf8_lossy(&body);
        let (title, text) = analyst::readable_text(&html, 12_000);
        if text.len() < 200 {
            return Err("The page had no readable article text (it may need JavaScript or a subscription).".into());
        }
        return Ok(json!({ "url": current.as_str(), "title": title, "text": text }));
    }
    Err("Too many redirects".into())
}

