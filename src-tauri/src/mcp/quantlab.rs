//! The app's Quant Lab engine (src/quantlab: dsl.js, engine.js, research.js)
//! as one script for the sandbox, so MCP backtests run exactly the code the
//! Quant Lab page runs. Those files are ES modules; QuickJS runs the program
//! as a function body, so each module becomes a function scope that returns
//! its exports, and `import { a } from "./x.js"` becomes `const { a } = __ql_x;`.
//! Small stand-ins cover the browser globals they use (TextEncoder,
//! structuredClone, setTimeout).
use std::sync::OnceLock;

const MODULES: [(&str, &str); 3] = [
    ("dsl", include_str!("../../../src/quantlab/dsl.js")),
    ("engine", include_str!("../../../src/quantlab/engine.js")),
    ("research", include_str!("../../../src/quantlab/research.js")),
];
const DRIVER: &str = include_str!("backtest.js");

const SHIMS: &str = r#"const TextEncoder = globalThis.TextEncoder || class {
  encode(s) {
    const out = [];
    for (const ch of String(s)) {
      const c = ch.codePointAt(0);
      if (c < 0x80) out.push(c);
      else if (c < 0x800) out.push(0xc0 | (c >> 6), 0x80 | (c & 63));
      else if (c < 0x10000) out.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
      else out.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 63), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
    }
    return new Uint8Array(out);
  }
};
const structuredClone = globalThis.structuredClone || ((v) => (v === undefined ? v : JSON.parse(JSON.stringify(v))));
const setTimeout = globalThis.setTimeout || ((f) => { Promise.resolve().then(f); return 0; });
"#;

/// `name` in `export function name(`, `export async function name(`, `export const name =`.
fn exported(rest: &str) -> Option<&str> {
    let rest = rest.strip_prefix("async ").unwrap_or(rest);
    let rest = rest.strip_prefix("function ").or_else(|| rest.strip_prefix("const ")).or_else(|| rest.strip_prefix("let "))?;
    let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))?;
    (end > 0).then(|| &rest[..end])
}

/// One ES module as `const __ql_<name> = (() => { ...; return { exports }; })();`.
fn module(name: &str, src: &str) -> Result<String, String> {
    let mut body = String::with_capacity(src.len() + 256);
    let mut names: Vec<String> = Vec::new();
    for line in src.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("import ") {
            // import { a, b } from "./dsl.js";
            let (open, close) = (rest.find('{').ok_or(format!("{name}: unsupported import"))?, rest.find('}').ok_or(format!("{name}: unsupported import"))?);
            let from = rest.split('"').nth(1).ok_or(format!("{name}: unsupported import"))?;
            let module = from.trim_start_matches("./").trim_end_matches(".js");
            body.push_str(&format!("const {{{}}} = __ql_{module};\n", &rest[open + 1..close]));
            continue;
        }
        if let Some(rest) = t.strip_prefix("export {") {
            let list = rest.split('}').next().unwrap_or("");
            names.extend(list.split(',').map(|n| n.trim().to_string()).filter(|n| !n.is_empty()));
            continue;
        }
        if let Some(rest) = t.strip_prefix("export ") {
            let n = exported(rest).ok_or(format!("{name}: unsupported export: {}", t.chars().take(60).collect::<String>()))?;
            names.push(n.to_string());
            body.push_str(rest);
        } else {
            body.push_str(line);
        }
        body.push('\n');
    }
    Ok(format!("const __ql_{name} = (() => {{\n{body}\nreturn {{ {} }};\n}})();\n", names.join(", ")))
}

/// The engine and the backtest driver, ready to put in front of a program.
pub fn bundle() -> Result<&'static str, String> {
    static B: OnceLock<Result<String, String>> = OnceLock::new();
    B.get_or_init(|| {
        let mut out = String::from(SHIMS);
        for (name, src) in MODULES {
            out.push_str(&module(name, src)?);
        }
        out.push_str(DRIVER);
        Ok(out)
    })
    .as_ref()
    .map(String::as_str)
    .map_err(Clone::clone)
}

/// Whether a program uses the engine, so the bundle is loaded only then.
pub fn wanted(code: &str) -> bool {
    code.contains("lab.backtest") || code.contains("lab.templates")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modules_become_scopes_with_their_exports() {
        let m = module("x", "import { a, b } from \"./dsl.js\";\nexport const K = 1;\nexport async function run(x) {\n  return x;\n}\nconst hidden = 2;\nexport { a };\n").unwrap();
        assert!(m.starts_with("const __ql_x = (() => {\nconst { a, b } = __ql_dsl;\nconst K = 1;\nasync function run(x) {"), "{m}");
        assert!(m.contains("return { K, run, a };"), "{m}");
        assert!(module("y", "export default 1;\n").is_err());
    }

    #[test]
    fn the_real_engine_bundles() {
        let b = bundle().unwrap();
        for want in ["const __ql_dsl", "const __ql_engine", "const __ql_research", "runExperiment", "globalThis.__bt = __bt"] {
            assert!(b.contains(want), "{want}");
        }
        assert!(!b.lines().any(|l| l.trim_start().starts_with("import ") || l.trim_start().starts_with("export ")));
    }
}
