// Built-in programs behind the quick tools (aperture_stock, aperture_compare,
// ...). Each runs in the same sandbox as aperture_run, against the same `ap`
// API, so it has the same limits and safety. mod.rs appends
// `return __quick.<name>(<args>)` to this file and runs the whole thing as one
// program. Every function returns a short string or a small object.
const __quick = (() => {
  const U = ap.util;
  const r2 = (x, d = 2) => U.round(x, d);
  const pc = (x) => U.pct(x, 1);
  const sym = (s) => String(s || "").trim().toUpperCase();
  const tryBars = (s, fetch) => {
    try {
      return ap.bars(s, { fetch });
    } catch (e) {
      return { symbol: s, error: String(e.message || e) };
    }
  };
  const ago = (bars, n) => (bars.length > n ? bars[bars.length - 1 - n].close : null);
  const ret = (bars, n) => {
    const a = ago(bars, n);
    return a ? bars.at(-1).close / a - 1 : null;
  };
  const ytd = (bars) => {
    const y = bars.at(-1).date.slice(0, 4);
    const base = [...bars].reverse().find((b) => b.date.slice(0, 4) < y);
    return base ? bars.at(-1).close / base.close - 1 : null;
  };
  const sourceOf = (b) => `${b.source || b.from}${b.fetchedAt ? ` (fetched ${new Date(b.fetchedAt * 1000).toISOString().slice(0, 10)})` : ""}`;

  /** Price, return and risk stats for one series against a benchmark. */
  const stats = (b, bench, days) => {
    const bars = b.bars.slice(-(days + 1));
    const rs = U.returns(bars);
    const out = {
      last: bars.at(-1).close,
      asOf: bars.at(-1).date,
      ret1m: pc(ret(b.bars, 21)),
      ret3m: pc(ret(b.bars, 63)),
      ret1y: pc(ret(b.bars, 252)),
      ytd: pc(ytd(b.bars)),
      vol: pc(U.annualVol(rs)),
      sharpe: r2(U.sharpe(rs)),
      maxDD: pc(U.maxDrawdown(bars).drawdown),
      rsi14: r2(U.rsi(b.bars, 14), 1),
      vsSma200: (() => {
        const s = U.sma(b.bars, 200).at(-1);
        return s ? pc(b.bars.at(-1).close / s - 1) : null;
      })(),
    };
    if (bench && !bench.error) {
      const j = U.alignByDate({ s: b, m: bench }).slice(-(days + 1));
      const a = U.returns(j.map((x) => x.s)),
        m = U.returns(j.map((x) => x.m));
      out.beta = r2(U.beta(a, m));
      out.corr = r2(U.corr(a, m));
    }
    return out;
  };

  return {
    stock(a) {
      const s = sym(a.symbol);
      if (!s) throw new Error("symbol is required");
      const fetch = a.fetch !== false;
      const want = new Set(a.sections && a.sections.length ? a.sections : ["price", "holders", "filings", "fundamentals", "options", "quant", "notes"]);
      const out = { symbol: s };
      const sec = (k, f) => {
        if (!want.has(k)) return;
        try {
          const v = f();
          if (v !== undefined && v !== null) out[k] = v;
        } catch (e) {
          out[k] = { unavailable: String(e.message || e).slice(0, 200) };
        }
      };
      const listing = (() => {
        try {
          return ap.search(s, 3).find((x) => x.symbol === s) || null;
        } catch {
          return null;
        }
      })();
      if (listing) out.name = listing.name, out.exchange = listing.exchange, out.country = listing.country;
      sec("price", () => {
        const b = ap.bars(s, { fetch });
        const bench = s === "SPY" ? null : tryBars("SPY", fetch);
        return { source: sourceOf(b), ...stats(b, bench, 252), benchmark: bench && !bench.error ? "SPY" : null };
      });
      sec("fundamentals", () => {
        const m = ap.workspace(`datasets.${s}:FH_metric`) || null;
        const metric = m && m.data && m.data.metric;
        const prof = ap.workspace(`datasets.${s}:FH_profile2`);
        if (!metric && !prof) return undefined;
        const pick = metric ? Object.fromEntries(["peTTM", "pbAnnual", "psTTM", "epsTTM", "dividendYieldIndicatedAnnual", "grossMarginTTM", "operatingMarginTTM", "netProfitMarginTTM", "roeTTM", "revenueGrowthTTMYoy", "epsGrowthTTMYoy", "52WeekHigh", "52WeekLow", "marketCapitalization"].filter((k) => metric[k] !== undefined).map((k) => [k, metric[k]])) : undefined;
        const p = prof && prof.data;
        return { source: "Finnhub (stored by the app)", fetchedAt: m && m.fetchedAt, profile: p ? { industry: p.finnhubIndustry, ipo: p.ipo, marketCapM: p.marketCapitalization, weburl: p.weburl } : undefined, metric: pick };
      });
      sec("holders", () => {
        const h = ap.holders(s);
        const sh = h.positions.filter((r) => r.kind === "shares");
        const count = (st) => sh.filter((r) => r.status === st).length;
        return {
          period: h.period,
          prior: h.prior,
          trend: h.history.slice(-4).map((x) => ({ period: x.period, holders: x.holders, shares: x.shares })),
          moves: { new: count("new"), added: count("added"), reduced: count("reduced"), exited: count("exited") },
          top: ap.table(sh.filter((r) => r.status !== "exited").slice(0, 8).map((r) => ({ name: r.name, shares: r.shares, value: r.value, status: r.status }))),
        };
      });
      sec("filings", () => {
        const f = ap.filings(s, { forms: ["10-K", "10-Q", "8-K", "S-1", "DEF 14A", "4"], limit: 8 });
        return { company: f.name, cik: f.cik, recent: ap.table(f.filings.map((x) => ({ form: x.form, filed: x.filed, items: x.items, description: x.description }))) };
      });
      sec("options", () => {
        const h = ap.options.history(s);
        if (!h.length) return undefined;
        const l = h.at(-1);
        const prev = h.length > 20 ? h.at(-21) : h[0];
        return { asOf: l.date, source: l.source, atm30: pc(l.atm30), atm30MonthAgo: pc(prev.atm30), skew30: r2(l.skew30, 3), days: h.length };
      });
      sec("quant", () => {
        const q = ap.quant([s])[s];
        return q ? { at: q.at, data: q.data } : undefined;
      });
      sec("notes", () => ap.workspace(`notes.market:${s}`) || undefined);
      return out;
    },

    compare(a) {
      const syms = [...new Set((a.symbols || []).map(sym).filter(Boolean))];
      if (syms.length < 1) throw new Error("symbols is required");
      const days = Math.max(20, Math.min(a.days || 252, 2520));
      const fetch = a.fetch !== false;
      const benchSym = a.benchmark === "" ? null : sym(a.benchmark || "SPY");
      const bench = benchSym ? tryBars(benchSym, fetch) : null;
      const series = {},
        missing = [];
      for (const s of syms) {
        const b = s === benchSym && bench && !bench.error ? bench : tryBars(s, fetch);
        if (b.error) missing.push(`${s}: ${b.error}`);
        else series[s] = b;
      }
      const rows = Object.entries(series).map(([s, b]) => {
        const st = stats(b, bench, days);
        const bars = b.bars.slice(-(days + 1));
        return { symbol: s, last: st.last, asOf: st.asOf, ret: pc(bars.at(-1).close / bars[0].close - 1), vol: st.vol, sharpe: st.sharpe, sortino: r2(U.sortino(U.returns(bars))), maxDD: st.maxDD, beta: st.beta, rsi14: st.rsi14 };
      });
      const keys = Object.keys(series);
      let corr = null;
      if (keys.length > 1) {
        const j = U.alignByDate(series).slice(-(days + 1));
        const rets = Object.fromEntries(keys.map((k) => [k, U.returns(j.map((x) => x[k]))]));
        corr = ap.table(keys.map((k) => Object.fromEntries([["", k], ...keys.map((o) => [o, r2(U.corr(rets[k], rets[o]))])])));
      }
      return {
        window: `${days} trading days`,
        benchmark: bench && !bench.error ? benchSym : null,
        sources: Object.fromEntries(Object.entries(series).map(([s, b]) => [s, sourceOf(b)])),
        table: ap.table(rows),
        correlation: corr,
        missing: missing.length ? missing : undefined,
      };
    },

    holders(a) {
      const t = sym(a.ticker);
      if (!t) throw new Error("ticker is required");
      const n = Math.max(1, Math.min(a.limit || 15, 100));
      const h = ap.holders(t, a.period ? { period: a.period } : {});
      const sh = h.positions.filter((r) => r.kind === "shares");
      const cols = ["name", "shares", "value", "shareChange", "status", "pctOfPortfolio", "quartersHeld"];
      const by = (f, k) => sh.filter(f).sort((x, y) => Math.abs(y[k] || 0) - Math.abs(x[k] || 0)).slice(0, n);
      const opt = h.positions.filter((r) => r.kind !== "shares");
      return {
        ticker: t,
        period: h.period,
        prior: h.prior,
        history: ap.table(h.history.slice(-6)),
        top: ap.table(sh.filter((r) => r.status !== "exited").slice(0, n), cols),
        biggestBuys: ap.table(by((r) => r.status === "new" || r.status === "added", "shareChange"), cols),
        biggestSells: ap.table(by((r) => r.status === "reduced" || r.status === "exited", "shareChange"), [...cols, "priorShares"]),
        options: opt.length ? { putHolders: opt.filter((r) => r.kind === "put").length, callHolders: opt.filter((r) => r.kind === "call").length } : undefined,
        note: "13F filings are due 45 days after quarter end; managers marked 'not yet filed' haven't reported the newest quarter.",
      };
    },

    fund(a) {
      let cik = a.cik ? String(a.cik).replace(/^0+/, "") : null;
      let name = null;
      if (!cik) {
        if (!a.query) throw new Error("query or cik is required");
        const found = ap.findHolders(a.query, { limit: 5 });
        if (!found.length) return `No 13F filer matches "${a.query}".`;
        cik = found[0].cik;
        name = found[0].name;
        if (found.length > 1) console.log("Other matches: " + found.slice(1).map((f) => `${f.name} (cik ${f.cik})`).join("; "));
      }
      const n = Math.max(1, Math.min(a.limit || 15, 100));
      const p = ap.holderPortfolio(cik, a.period ? { period: a.period } : {});
      const sh = p.positions.filter((r) => r.kind === "shares");
      const chg = (r) => (r.value || 0) - (r.priorValue || 0);
      const moves = sh.filter((r) => r.status !== "unchanged" && r.status !== "not yet filed").sort((x, y) => Math.abs(chg(y)) - Math.abs(chg(x)));
      const cols = ["ticker", "issuer", "shares", "value", "weight", "status"];
      return {
        fund: name || (p.filings[0] && p.filings[0].name),
        cik,
        period: p.period,
        prior: p.prior,
        total: p.total,
        positions: sh.length,
        top: ap.table(sh.filter((r) => r.status !== "exited").slice(0, n), cols),
        biggestMoves: ap.table(moves.slice(0, n).map((r) => ({ ticker: r.ticker, issuer: r.issuer, status: r.status, valueChange: chg(r), shareChange: r.shareChange }))),
      };
    },

    filings(a) {
      const t = String(a.ticker || "").trim();
      if (!t) throw new Error("ticker is required");
      const forms = a.forms && a.forms.length ? a.forms : undefined;
      const f = ap.filings(t, { forms, limit: Math.max(1, Math.min(a.limit || 15, 40)) });
      const out = { company: f.name, cik: f.cik, filings: ap.table(f.filings.map((x) => ({ form: x.form, filed: x.filed, period: x.period, items: x.items, description: x.description, accession: x.accession, doc: x.doc }))) };
      if (a.search) {
        let re;
        try {
          re = new RegExp(a.search, "gi");
        } catch {
          re = new RegExp(a.search.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "gi");
        }
        const target = f.filings.find((x) => !a.searchForm || x.form === a.searchForm) || f.filings[0];
        if (!target) return out;
        const text = ap.filingText(t, target.accession, target.doc).text;
        const hits = [...text.matchAll(re)].slice(0, Math.max(1, Math.min(a.passages || 6, 20)));
        out.searched = { form: target.form, filed: target.filed, accession: target.accession, length: text.length, matches: hits.length };
        out.passages = hits.map((m) => "…" + text.slice(Math.max(0, m.index - 250), m.index + 350).replace(/\s+/g, " ") + "…");
      }
      return out;
    },

    portfolio(a) {
      const acct = a.account === "sample" ? "sample" : "market";
      const account = ap.workspace(`accounts.${acct}`) || {};
      const trades = (account.trades || []).slice().sort((x, y) => String(x.date).localeCompare(String(y.date)));
      if (!trades.length) return `The ${acct} paper account has no trades.`;
      const pos = {};
      let cash = Number(account.initial || 0),
        realized = 0,
        fees = 0;
      for (const t of trades) {
        const p = (pos[t.symbol] ||= { qty: 0, cost: 0 });
        const q = Number(t.qty),
          px = Number(t.price),
          fee = Number(t.fee || 0);
        fees += fee;
        if (t.side === "buy") {
          p.cost += q * px;
          p.qty += q;
          cash -= q * px + fee;
        } else {
          const avg = p.qty ? p.cost / p.qty : px;
          realized += (px - avg) * q;
          p.cost -= avg * q;
          p.qty -= q;
          cash += q * px - fee;
        }
      }
      const open = Object.entries(pos).filter(([, p]) => Math.abs(p.qty) > 1e-9);
      const bars = {};
      const rows = open.map(([s, p]) => {
        const b = acct === "market" ? tryBars(s, a.fetch !== false) : { error: "sample account" };
        if (!b.error) bars[s] = b;
        const last = b.error ? null : b.bars.at(-1);
        const value = last ? p.qty * last.close : null;
        return { symbol: s, qty: p.qty, avgCost: r2(p.cost / p.qty), close: last && last.close, asOf: last && last.date, value: r2(value), pnl: value === null ? null : r2(value - p.cost), pnlPct: value === null ? null : pc(value / p.cost - 1) };
      });
      const invested = rows.reduce((s, r) => s + (r.value || 0), 0);
      rows.forEach((r) => (r.weight = invested ? pc((r.value || 0) / invested) : null));
      const out = {
        account: acct,
        initial: account.initial,
        cash: r2(cash),
        marketValue: r2(invested),
        equity: r2(cash + invested),
        totalReturn: account.initial ? pc((cash + invested) / account.initial - 1) : null,
        realizedPnl: r2(realized),
        fees: r2(fees),
        trades: trades.length,
        positions: ap.table(rows.sort((x, y) => (y.value || 0) - (x.value || 0))),
      };
      const held = Object.keys(bars);
      if (held.length) {
        const spy = tryBars("SPY", a.fetch !== false);
        const series = { ...bars };
        if (!spy.error) series.__SPY = spy;
        const j = U.alignByDate(series).slice(-253);
        const w = Object.fromEntries(rows.filter((r) => bars[r.symbol]).map((r) => [r.symbol, (r.value || 0) / invested]));
        const port = [];
        for (let i = 1; i < j.length; i++) port.push(held.reduce((s, k) => s + w[k] * (j[i][k] / j[i - 1][k] - 1), 0));
        out.risk = {
          window: `${port.length} days, current weights`,
          vol: pc(U.annualVol(port)),
          sharpe: r2(U.sharpe(port)),
          beta: spy.error ? null : r2(U.beta(port, U.returns(j.map((x) => x.__SPY)))),
          var95_1d: pc(U.quantile(port, 0.05)),
          maxDD: pc(U.maxDrawdown(port.reduce((acc, r) => (acc.push(acc.at(-1) * (1 + r)), acc), [1])).drawdown),
        };
        if (held.length > 1 && held.length <= 12) {
          const rets = Object.fromEntries(held.map((k) => [k, U.returns(j.map((x) => x[k]))]));
          out.correlation = ap.table(held.map((k) => Object.fromEntries([["", k], ...held.map((o) => [o, r2(U.corr(rets[k], rets[o]))])])));
        }
      }
      return out;
    },

    macro(a) {
      const ids = a.series && a.series.length ? a.series.map((s) => String(s).toUpperCase()) : ["DGS10", "DGS2", "DGS3MO", "FEDFUNDS", "CPIAUCSL", "UNRATE", "VIXCLS", "DCOILWTICO", "T10Y2Y", "BAMLH0A0HYM2"];
      const stored = ap.workspace("macro") || {};
      const rows = [];
      for (const id of ids) {
        let data = stored[id] && stored[id].data,
          src = "workspace";
        if (!data && a.fetch !== false) {
          try {
            const r = ap.fetch("fred", "observations", id);
            data = r.data;
            src = r.cached ? "cache" : "download";
          } catch (e) {
            rows.push({ series: id, error: String(e.message || e).slice(0, 120) });
            continue;
          }
        }
        const obs = ((data && data.observations) || []).filter((o) => o.value !== ".");
        if (!obs.length) {
          rows.push({ series: id, error: "not stored" });
          continue;
        }
        const newest = String(obs[0].date) >= String(obs.at(-1).date);
        const ordered = newest ? obs : obs.slice().reverse();
        const v = (o) => (o ? Number(o.value) : null);
        const yearAgo = ordered.find((o) => o.date <= String(Number(ordered[0].date.slice(0, 4)) - 1) + ordered[0].date.slice(4));
        rows.push({ series: id, date: ordered[0].date, value: v(ordered[0]), prev: v(ordered[1]), yearAgo: v(yearAgo), from: src });
      }
      return { source: "FRED", table: ap.table(rows) };
    },

    search(a) {
      const q = String(a.query || "").trim();
      if (!q) throw new Error("query is required");
      return ap.table(ap.search(q, Math.max(1, Math.min(a.limit || 12, 50))), ["symbol", "name", "exchange", "country", "currency", "kind", "key"]);
    },
  };
})();
