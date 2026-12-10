//! How to connect each MCP client to `aperture --mcp`: one setup per client,
//! for Settings → Connect AI and for `aperture --mcp-config [client]`.
//!
//! Every client launches the same stdio command; they differ only in where
//! the configuration lives and its format. Paths are quoted for shells and
//! escaped for JSON/TOML (a JSON string escape is a valid TOML basic string).
use serde_json::{json, Value};

pub struct Setup {
    pub id: &'static str,
    pub label: &'static str,
    /// "command" (run it in a terminal) or "file" (merge into a config file).
    pub kind: &'static str,
    /// The config file, for kind "file" (and a note for commands).
    pub path: String,
    pub text: String,
    pub note: &'static str,
}

fn q(exe: &str) -> String {
    format!("\"{exe}\"")
}

fn js(v: &str) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

fn home_path(mac: &str, win: &str, linux: &str) -> String {
    (if cfg!(target_os = "macos") {
        mac
    } else if cfg!(windows) {
        win
    } else {
        linux
    })
    .to_string()
}

/// Every supported client, most used first.
pub fn setups(exe: &str) -> Vec<Setup> {
    let std = json!({ "command": exe, "args": ["--mcp"] });
    let servers = json!({ "mcpServers": { "aperture": std } });
    vec![
        Setup {
            id: "claude-code",
            label: "Claude Code",
            kind: "command",
            path: String::new(),
            text: format!("claude mcp add --scope user aperture -- {} --mcp", q(exe)),
            note: "Run once in a terminal. /mcp in Claude Code shows the connection.",
        },
        Setup {
            id: "claude-desktop",
            label: "Claude Desktop",
            kind: "file",
            path: home_path("~/Library/Application Support/Claude/claude_desktop_config.json", "%APPDATA%\\Claude\\claude_desktop_config.json", "~/.config/Claude/claude_desktop_config.json"),
            text: pretty(&servers),
            note: "Settings → Developer → Edit Config, add the server, then restart Claude Desktop.",
        },
        Setup {
            id: "codex",
            label: "Codex (CLI, IDE extension, app)",
            kind: "file",
            path: home_path("~/.codex/config.toml", "%USERPROFILE%\\.codex\\config.toml", "~/.codex/config.toml"),
            text: format!("[mcp_servers.aperture]\ncommand = {}\nargs = [\"--mcp\"]\nstartup_timeout_sec = 20\n# Programs that download on free plans can take minutes; Codex's default is 60 s.\ntool_timeout_sec = 600\n", js(exe)),
            note: "Or run: codex mcp add aperture -- <command> --mcp (then raise tool_timeout_sec in config.toml).",
        },
        Setup {
            id: "cursor",
            label: "Cursor",
            kind: "file",
            path: home_path("~/.cursor/mcp.json", "%USERPROFILE%\\.cursor\\mcp.json", "~/.cursor/mcp.json"),
            text: pretty(&json!({ "mcpServers": { "aperture": { "type": "stdio", "command": exe, "args": ["--mcp"] } } })),
            note: "Global for every project. Cursor Settings → MCP shows the tools.",
        },
        Setup {
            id: "vscode",
            label: "VS Code (Copilot agent mode)",
            kind: "command",
            path: String::new(),
            text: format!("code --add-mcp {}", shell_single(&json!({ "name": "aperture", "type": "stdio", "command": exe, "args": ["--mcp"] }).to_string())),
            note: "Adds it to your user profile. Or put {\"servers\": {\"aperture\": {...}}} in .vscode/mcp.json.",
        },
        Setup {
            id: "gemini",
            label: "Gemini CLI",
            kind: "file",
            path: home_path("~/.gemini/settings.json", "%USERPROFILE%\\.gemini\\settings.json", "~/.gemini/settings.json"),
            text: pretty(&json!({ "mcpServers": { "aperture": { "command": exe, "args": ["--mcp"], "timeout": 600000, "trust": false } } })),
            note: "Merge into settings.json. /mcp in Gemini CLI lists the tools.",
        },
        Setup {
            id: "windsurf",
            label: "Windsurf",
            kind: "file",
            path: home_path("~/.codeium/windsurf/mcp_config.json", "%USERPROFILE%\\.codeium\\windsurf\\mcp_config.json", "~/.codeium/windsurf/mcp_config.json"),
            text: pretty(&servers),
            note: "Cascade → MCP servers → View raw config, then refresh.",
        },
        Setup {
            id: "zed",
            label: "Zed",
            kind: "file",
            path: home_path("~/.config/zed/settings.json", "%APPDATA%\\Zed\\settings.json", "~/.config/zed/settings.json"),
            text: pretty(&json!({ "context_servers": { "aperture": { "source": "custom", "command": exe, "args": ["--mcp"] } } })),
            note: "Merge into Zed's settings.json.",
        },
        Setup {
            id: "other",
            label: "Any other MCP client",
            kind: "file",
            path: "the client's MCP settings".into(),
            text: pretty(&servers),
            note: "Transport: stdio. Command: the app binary with the argument --mcp. Optional: --data <folder>, --tools core.",
        },
    ]
}

/// Quotes for a POSIX shell, or PowerShell/cmd on Windows (where single
/// quotes don't group in cmd, so double quotes with escaped quotes are used).
fn shell_single(s: &str) -> String {
    if cfg!(windows) {
        format!("\"{}\"", s.replace('"', "\\\""))
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

pub fn as_json(exe: &str) -> Value {
    Value::Array(setups(exe).into_iter().map(|s| json!({ "id": s.id, "label": s.label, "kind": s.kind, "path": s.path, "text": s.text, "note": s.note })).collect())
}

/// `aperture --mcp-config [client]`: prints the setup for one client, or all.
pub fn cli(args: &[String]) -> i32 {
    let exe = match std::env::current_exe() {
        Ok(e) => e.display().to_string(),
        Err(e) => {
            eprintln!("aperture: {e}");
            return 1;
        }
    };
    let want = args.iter().position(|a| a == "--mcp-config").and_then(|i| args.get(i + 1)).filter(|a| !a.starts_with('-')).map(|s| s.to_lowercase());
    let all = setups(&exe);
    let chosen: Vec<&Setup> = match &want {
        Some(w) => all.iter().filter(|s| s.id == w || s.id.starts_with(w.as_str())).collect(),
        None => all.iter().collect(),
    };
    if chosen.is_empty() {
        eprintln!("Unknown client {}. Clients: {}", want.unwrap_or_default(), all.iter().map(|s| s.id).collect::<Vec<_>>().join(", "));
        return 2;
    }
    let data = super::store::default_data_dir();
    let mut out = String::new();
    if want.is_none() {
        out.push_str(&format!("Aperture MCP server {}\nData folder: {}\n\n", env!("CARGO_PKG_VERSION"), data.as_ref().map(|d| format!("{}{}", d.display(), if d.join(crate::legacy::DB).is_file() { "" } else { " (no data yet: open the app once)" })).unwrap_or_else(|| "not found".into())));
    }
    for s in chosen {
        if want.is_none() {
            out.push_str(&format!("## {}{}\n", s.label, if s.kind == "file" { format!(" — {}", s.path) } else { String::new() }));
        }
        out.push_str(&s.text);
        out.push('\n');
        if want.is_none() {
            out.push_str(&format!("{}\n\n", s.note));
        }
    }
    print!("{out}");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_client_gets_a_parseable_config_even_with_awkward_paths() {
        let exe = r#"C:\Program Files\Aperture "beta"\aperture.exe"#;
        let all = setups(exe);
        let ids: Vec<&str> = all.iter().map(|s| s.id).collect();
        for id in ["claude-code", "claude-desktop", "codex", "cursor", "vscode", "gemini", "windsurf", "zed", "other"] {
            assert!(ids.contains(&id), "{id}");
        }
        for s in &all {
            if s.kind == "file" && s.id != "codex" {
                let v: Value = serde_json::from_str(&s.text).unwrap_or_else(|e| panic!("{}: {e}", s.id));
                let server = v.get("mcpServers").or_else(|| v.get("context_servers")).unwrap()["aperture"].clone();
                assert_eq!(server["command"], exe, "{}", s.id);
                assert_eq!(server["args"], json!(["--mcp"]));
            }
        }
        let codex = all.iter().find(|s| s.id == "codex").unwrap();
        // The command line is a TOML basic string: JSON escapes are valid there.
        let line = codex.text.lines().find(|l| l.starts_with("command = ")).unwrap();
        let parsed: String = serde_json::from_str(line.trim_start_matches("command = ")).unwrap();
        assert_eq!(parsed, exe);
        assert!(codex.text.contains("tool_timeout_sec = 600"));
        assert!(all[0].text.ends_with(" --mcp") && all[0].text.contains(&format!("\"{exe}\"")));
    }

    #[test]
    fn vscode_command_carries_valid_json() {
        let s = setups("/Applications/Aperture.app/Contents/MacOS/aperture").into_iter().find(|s| s.id == "vscode").unwrap();
        if !cfg!(windows) {
            let inner = s.text.trim_start_matches("code --add-mcp '").trim_end_matches('\'');
            let v: Value = serde_json::from_str(inner).unwrap();
            assert_eq!(v["name"], "aperture");
            assert_eq!(v["args"], json!(["--mcp"]));
        }
    }
}
