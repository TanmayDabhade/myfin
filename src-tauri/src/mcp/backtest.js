// Quant Lab backtests for MCP clients: aperture_backtest and, inside
// aperture_run programs, ap.lab.backtest / ap.lab.templates.
//
// Runs the app's own engine (src/quantlab: dsl.js, engine.js, research.js,
// bundled ahead of this file by quantlab.rs) on the same bars ap.bars
// returns, with the same defaults as the Quant Lab page. Search and ranking
// use the training and validation windows only; the holdout is never
// evaluated here, so it stays untouched for the user to evaluate once in
// Quant Lab. Nothing here writes: when asked to save, it returns the
// records and the server stores them.
const __bt = (() => {
  const { TEMPLATES, ENGINE_VERSION, canonical, sha256, validateStrategy } = __ql_dsl;
  const { makeSnapshot } = __ql_engine;
  const { defaultSplits, validateConfig, runExperiment, sweepGrid, LIMITS, SCORE_TEXT, assumptions } = __ql_research;
  const r = (x, d = 4) => (x == null || !Number.isFinite(x) ? null : +x.toFixed(d));
  const pct = (x) => (x == null || !Number.isFinite(x) ? null : +(x * 100).toFixed(2));

  function dataFor(symbol) {
    const b = ap.bars(symbol);
    const alpha = /alpha/i.test(b.source || "");
    const providerId = alpha ? "alpha" : "twelve";
    return makeSnapshot({ symbol, providerId, source: b.source, adjustment: alpha ? "none" : "split_only", bars: b.bars, fetchedAt: b.fetchedAt ?? null });
  }
  function defaults(t) {
    return Object.fromEntries(Object.entries(t.params).map(([k, v]) => [k, v[2]]));
  }
  function strategyOf(spec) {
    if (spec.strategy) return { mode: "manual", strategy: spec.strategy };
    if (spec.sweep) return { mode: "sweep", strategy: spec.sweep };
    const key = spec.template || "price_sma";
    const t = TEMPLATES[key];
    if (!t) throw Error(`Unknown template ${key}. Templates: ${Object.keys(TEMPLATES).join(", ")}`);
    const params = { ...defaults(t), ...(spec.params || {}) };
    for (const [k, [lo, hi]] of Object.entries(t.params)) if (!(params[k] >= lo && params[k] <= hi)) throw Error(`${key}.${k} must be ${lo} to ${hi}`);
    if (!t.valid(params)) throw Error(`${key}: these parameters aren't a valid combination (${JSON.stringify(params)})`);
    return { mode: "manual", strategy: t.build(params), template: key, params };
  }
  function config(spec, s, dates) {
    const n = (v, d) => (v == null ? d : +v);
    const embargo = n(spec.embargo, 5);
    const windows = spec.windows || defaultSplits(dates, embargo);
    return {
      schemaVersion: 1,
      name: String(spec.name || `${spec.symbol} ${s.template || s.mode}`).slice(0, 120),
      mode: s.mode,
      universe: { instrumentIds: [spec.symbol], survivorshipPolicy: "fixed_declared" },
      benchmarkInstrumentId: spec.benchmark,
      data: { providerId: "", frequency: "1d", from: windows.train.from, to: windows.holdout.to, priceAdjustment: "split_only", snapshotPolicy: "freeze" },
      portfolio: { initialCash: n(spec.cash, 100000), currency: "USD", longOnly: true, maxPositionWeight: n(spec.maxWeight, 1) },
      execution: { signalAt: "close", fillAt: "next_open", commissionBps: n(spec.commissionBps, 1), slippageBps: n(spec.slippageBps, 5), minCommissionUsd: n(spec.minCommissionUsd, 0) },
      validation: { ...windows, walkForwardFolds: n(spec.folds, 4), embargoBars: embargo, minClosedTrades: n(spec.minTrades, 5) },
      riskFree: n(spec.riskFree, 0),
      strategy: s.strategy,
      search: { seed: n(spec.seed, 42), maxCandidates: s.mode === "manual" ? 1 : Math.min(LIMITS.maxCandidates, n(spec.budget, 300)), maxParallelJobs: 1 },
    };
  }
  const window = (m) =>
    m && {
      from: m.from,
      to: m.to,
      totalReturnPct: pct(m.totalReturn),
      benchmarkReturnPct: pct(m.benchmarkReturn),
      cagrPct: pct(m.cagr),
      volPct: pct(m.vol),
      sharpe: r(m.sharpe, 2),
      maxDrawdownPct: pct(m.maxDrawdown),
      exposurePct: pct(m.exposure),
      trades: m.trades,
      winRatePct: pct(m.winRate),
      profitFactor: r(m.profitFactor, 2),
      turnover: r(m.turnover, 1),
      costs: r(m.costs, 2),
    };
  function candidate(c, full) {
    const base = { rank: c.rank, verdict: c.verdict, score: r(c.score, 3), name: c.strategy.name, entry: c.rules.entry, exit: c.rules.exit, codes: c.codes, stabilityPct: pct(c.stability) };
    if (!full) return { ...base, validationSharpe: r(c.validation.sharpe, 2), validationReturnPct: pct(c.validation.totalReturn), validationMaxDDPct: pct(c.validation.maxDrawdown), validationTrades: c.validation.trades };
    return { ...base, train: window(c.train), validation: window(c.validation), folds: c.folds.map(window), strategy: c.strategy };
  }

  async function run(spec) {
    spec = { ...(spec || {}) };
    spec.symbol = String(spec.symbol || "").trim().toUpperCase();
    spec.benchmark = String(spec.benchmark ?? "SPY").trim().toUpperCase() || "SPY";
    if (!spec.symbol) throw Error("symbol is required");
    const s = strategyOf(spec);
    if (s.mode === "manual") {
      const bad = validateStrategy(s.strategy);
      if (bad.length) throw Error("Strategy: " + bad.join("; "));
    }
    const snapshot = dataFor(spec.symbol);
    const benchmark = spec.benchmark === spec.symbol ? snapshot : dataFor(spec.benchmark);
    if (snapshot.blocking.length) throw Error("Data: " + snapshot.blocking.slice(0, 5).join("; "));
    const dates = snapshot.bars.map((b) => b.date);
    if (dates.length < 200) throw Error(`Only ${dates.length} daily bars for ${spec.symbol}; a backtest needs at least 200.`);
    const cfg = config(spec, s, dates);
    cfg.data.providerId = snapshot.providerId;
    cfg.data.priceAdjustment = snapshot.adjustment;
    const problems = validateConfig(cfg, dates);
    if (problems.length) throw Error(problems.join(" "));
    if (s.mode === "sweep" && sweepGrid(s.strategy).length > cfg.search.maxCandidates) throw Error("The sweep has more combinations than the budget; raise budget or narrow the ranges.");
    const startedAt = new Date().toISOString();
    const out = await runExperiment(cfg, { snapshot, benchmark });
    const finishedAt = new Date().toISOString();
    const top = Math.max(1, Math.min(50, +spec.top || 10));
    const summary = {
      symbol: spec.symbol,
      benchmark: spec.benchmark,
      mode: s.mode,
      ...(s.template ? { template: s.template, params: s.params } : {}),
      data: { source: snapshot.source, from: snapshot.from, to: snapshot.to, bars: snapshot.count, adjustment: snapshot.adjustment, fetchedAt: snapshot.fetchedAt },
      windows: { train: cfg.validation.train, validation: cfg.validation.validation, holdout: cfg.validation.holdout, folds: cfg.validation.walkForwardFolds, embargoBars: cfg.validation.embargoBars },
      costs: `${cfg.execution.commissionBps} bps commission + ${cfg.execution.slippageBps} bps slippage per fill; signals at the close, fills at the next open`,
      counts: out.counts,
      scoring: SCORE_TEXT,
      ...(s.mode === "manual" ? { result: out.candidates[0] && candidate(out.candidates[0], true) } : { top: out.candidates.slice(0, top).map((c) => candidate(c, false)) }),
      holdout: "Not evaluated. The holdout window is kept untouched so it can be evaluated once, after choosing, in Quant Lab.",
      warnings: [...snapshot.warnings, ...(benchmark === snapshot ? [] : benchmark.warnings.map((w) => "Benchmark: " + w))],
      assumptions: assumptions(cfg, snapshot),
      engine: ENGINE_VERSION,
    };
    if (!spec.save) return { summary };
    // Records in the shape the Quant Lab page saves, so it opens there.
    const id = "exp_" + sha256(canonical(cfg) + startedAt).slice(0, 16);
    const jobId = "job_" + sha256(id + startedAt).slice(0, 16);
    const exp = {
      id,
      name: cfg.name,
      mode: cfg.mode,
      config: cfg,
      datasetId: snapshot.id,
      benchmarkId: benchmark.id,
      createdAt: startedAt,
      updatedAt: finishedAt,
      status: "completed",
      candidates: out.candidates,
      counts: out.counts,
      warnings: summary.warnings.concat(snapshot.adjustment === "none" ? ["These prices are not adjusted for splits or dividends. Use Twelve Data for split-adjusted daily history."] : []),
      job: { id: jobId, state: "completed", startedAt, finishedAt, lastSeq: 0, progress: { evaluated: out.evaluated, budget: cfg.search.maxCandidates } },
      createdBy: "mcp",
    };
    const records = [
      { kind: "snapshot", id: snapshot.id, parent: snapshot.symbol, body: snapshot, immutable: true },
      ...(benchmark === snapshot ? [] : [{ kind: "snapshot", id: benchmark.id, parent: benchmark.symbol, body: benchmark, immutable: true }]),
      { kind: "experiment", id, parent: null, body: exp, immutable: false },
    ].map(({ body, ...rest }) => ({ ...rest, text: JSON.stringify(body) }));
    return { summary: { ...summary, experimentId: id }, records };
  }

  function templates() {
    return Object.entries(TEMPLATES).map(([id, t]) => ({ id, label: t.label, horizon: t.horizon, blurb: t.blurb, params: Object.fromEntries(Object.entries(t.params).map(([k, [lo, hi, d]]) => [k, { min: lo, max: hi, default: d }])) }));
  }
  return { run, templates };
})();
globalThis.__bt = __bt;
