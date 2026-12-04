// Runs before every script. Defines `ap` (Aperture's data API), `console`
// and small analysis helpers. The only way out of the sandbox is __ap.
"use strict";
(() => {
  const host = globalThis.__ap;
  const log = globalThis.__log;
  delete globalThis.__ap;
  delete globalThis.__log;

  const call = (name, args) => {
    const r = JSON.parse(host(name, JSON.stringify(args === undefined ? {} : args)));
    if (r && Object.prototype.hasOwnProperty.call(r, "err")) throw new Error(`ap.${name}: ${r.err}`);
    return r.ok;
  };
  // f("AAPL", {...}) and f({ ticker: "AAPL", ... }) both work.
  const arg = (first, key, rest) => (first !== null && typeof first === "object" ? { ...first } : { [key]: first, ...(rest || {}) });

  const show = (v) => {
    if (typeof v === "string") return v;
    try {
      return JSON.stringify(v);
    } catch (e) {
      return String(v);
    }
  };
  globalThis.console = {
    log: (...a) => log(a.map(show).join(" ")),
    info: (...a) => log(a.map(show).join(" ")),
    warn: (...a) => log("warn: " + a.map(show).join(" ")),
    error: (...a) => log("error: " + a.map(show).join(" ")),
  };
  globalThis.print = globalThis.console.log;

  const num = (x) => (typeof x === "number" && isFinite(x) ? x : null);
  const closes = (x) => (Array.isArray(x) ? x : x && Array.isArray(x.bars) ? x.bars : []).map((b) => (typeof b === "number" ? b : num(b && b.close)));
  const clean = (a) => a.filter((x) => typeof x === "number" && isFinite(x));
  const mean = (a) => ((a = clean(a)), a.length ? a.reduce((s, x) => s + x, 0) / a.length : null);
  const stdev = (a) => {
    a = clean(a);
    if (a.length < 2) return null;
    const m = mean(a);
    return Math.sqrt(a.reduce((s, x) => s + (x - m) ** 2, 0) / (a.length - 1));
  };
  const pairs = (a, b) => {
    const n = Math.min(a.length, b.length);
    const out = [];
    for (let i = 0; i < n; i++) if (num(a[a.length - n + i]) !== null && num(b[b.length - n + i]) !== null) out.push([a[a.length - n + i], b[b.length - n + i]]);
    return out;
  };
  const util = {
    mean,
    stdev,
    closes,
    /** Simple returns over `step` bars, from bars or closes, oldest first. */
    returns(x, step = 1) {
      const c = closes(x);
      const out = [];
      for (let i = step; i < c.length; i++) out.push(c[i] !== null && c[i - step] ? c[i] / c[i - step] - 1 : null);
      return out;
    },
    logReturns(x) {
      const c = closes(x);
      const out = [];
      for (let i = 1; i < c.length; i++) out.push(c[i] && c[i - 1] ? Math.log(c[i] / c[i - 1]) : null);
      return out;
    },
    /** Annualized volatility of daily returns. */
    annualVol(rets, periods = 252) {
      const s = stdev(rets);
      return s === null ? null : s * Math.sqrt(periods);
    },
    corr(a, b) {
      const p = pairs(a, b);
      if (p.length < 3) return null;
      const ma = mean(p.map((x) => x[0])),
        mb = mean(p.map((x) => x[1]));
      let sab = 0,
        saa = 0,
        sbb = 0;
      for (const [x, y] of p) {
        sab += (x - ma) * (y - mb);
        saa += (x - ma) ** 2;
        sbb += (y - mb) ** 2;
      }
      return saa && sbb ? sab / Math.sqrt(saa * sbb) : null;
    },
    /** Beta of returns `a` against market returns `m` (aligned at the end). */
    beta(a, m) {
      const p = pairs(a, m);
      if (p.length < 3) return null;
      const ma = mean(p.map((x) => x[0])),
        mm = mean(p.map((x) => x[1]));
      let cov = 0,
        vm = 0;
      for (const [x, y] of p) {
        cov += (x - ma) * (y - mm);
        vm += (y - mm) ** 2;
      }
      return vm ? cov / vm : null;
    },
    /** Largest peak-to-trough fall, as a negative fraction, with its dates when bars are given. */
    maxDrawdown(x) {
      const bars = Array.isArray(x) ? x : x && x.bars;
      const c = closes(x);
      let peak = -Infinity,
        peakAt = 0,
        worst = 0,
        from = 0,
        to = 0;
      c.forEach((v, i) => {
        if (v === null) return;
        if (v > peak) (peak = v), (peakAt = i);
        const dd = v / peak - 1;
        if (dd < worst) (worst = dd), (from = peakAt), (to = i);
      });
      const date = (i) => (bars && bars[i] && bars[i].date) || i;
      return { drawdown: worst, peak: date(from), trough: date(to) };
    },
    sma(x, n) {
      const c = closes(x);
      return c.map((_, i) => (i + 1 < n ? null : mean(c.slice(i + 1 - n, i + 1))));
    },
    /** Joins bar series by date: { date, [symbol]: close }. */
    alignByDate(series) {
      const maps = Object.entries(series).map(([k, b]) => [k, new Map((Array.isArray(b) ? b : b.bars).map((x) => [x.date, x.close]))]);
      if (!maps.length) return [];
      const dates = [...maps[0][1].keys()].filter((d) => maps.every(([, m]) => m.has(d))).sort();
      return dates.map((d) => Object.fromEntries([["date", d], ...maps.map(([k, m]) => [k, m.get(d)])]));
    },
    round(x, d = 2) {
      return typeof x === "number" ? Math.round(x * 10 ** d) / 10 ** d : x;
    },
    pct(x, d = 2) {
      return typeof x === "number" ? (x * 100).toFixed(d) + "%" : x;
    },
  };

  /** Rows of objects as a compact tab-separated table (cheaper than JSON). */
  const table = (rows, cols) => {
    if (!Array.isArray(rows) || !rows.length) return "(no rows)";
    cols = cols || Object.keys(rows[0]);
    const cell = (v) => (v === null || v === undefined ? "" : typeof v === "number" ? String(Math.round(v * 1e6) / 1e6) : typeof v === "object" ? JSON.stringify(v) : String(v).replace(/[\t\n]/g, " "));
    return [cols.join("\t"), ...rows.map((r) => cols.map((c) => cell(r[c])).join("\t"))].join("\n");
  };

  globalThis.ap = Object.freeze({
    sql: (query, params, opts) => call("sql", { query, params: params || [], ...(opts || {}) }),
    schema: () => call("schema"),
    workspace: (path) => call("workspace", { path: path || "" }),
    inventory: () => call("inventory"),
    status: () => call("status"),
    bars: (symbol, opts) => call("bars", arg(symbol, "symbol", opts)),
    fetch: (provider, kind, symbol, opts) => call("fetch", typeof provider === "object" ? provider : { provider, kind, symbol, ...(opts || {}) }),
    sec: (kind, opts) => call("sec", typeof kind === "object" ? kind : { kind, ...(opts || {}) }),
    cik: (ticker) => call("cik", { ticker }),
    filings: (who, opts) => call("filings", typeof who === "object" ? who : { [/^\d+$/.test(String(who)) ? "cik" : "ticker"]: String(who), ...(opts || {}) }),
    filingText: (who, accession, doc, opts) =>
      call("filingText", typeof who === "object" ? who : { [/^\d+$/.test(String(who)) ? "cik" : "ticker"]: String(who), accession, doc, ...(opts || {}) }),
    holders: (ticker, opts) => call("holders", arg(ticker, "ticker", opts)),
    holderPortfolio: (cik, opts) => call("holderPortfolio", arg(cik, "cik", opts)),
    findHolders: (q, opts) => call("findHolders", arg(q, "q", opts)),
    search: (q, limit) => call("search", { q, limit }),
    security: (key) => call("security", { key }),
    options: Object.freeze({
      history: (symbol) => call("optionsHistory", { symbol }),
      chain: (symbol, opts) => call("optionChain", arg(symbol, "symbol", opts)),
    }),
    marketMap: () => call("marketMap"),
    lab: Object.freeze({
      list: (kind, parent) => call("lab", { kind, parent }),
      get: (kind, id) => call("lab", { kind, id }),
    }),
    quant: (symbols) => call("quant", { symbols: symbols ? [].concat(symbols) : [] }),
    news: (query) => call("news", { query }),
    readPage: (url) => call("readPage", { url }),
    util: Object.freeze(util),
    table,
  });

  globalThis.__fmt = (v) => {
    if (v === undefined) return { text: null };
    if (typeof v === "string") return { text: v };
    const seen = new WeakSet();
    const text = JSON.stringify(v, (k, x) => {
      if (typeof x === "bigint") return Number(x);
      if (x instanceof Map) return Object.fromEntries(x);
      if (x instanceof Set) return [...x];
      if (typeof x === "number" && !isFinite(x)) return null;
      if (x && typeof x === "object") {
        if (seen.has(x)) return "[circular]";
        seen.add(x);
      }
      return x;
    });
    return { text: text === undefined ? null : text, json: true };
  };
  globalThis.__errfmt = (e) => (e && e.stack ? `${e.name || "Error"}: ${e.message}\n${String(e.stack).split("\n").slice(0, 4).join("\n")}` : String(e));
})();
