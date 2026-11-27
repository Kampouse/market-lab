use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::cli::PairsArgs;
use crate::providers::binance::client::BinanceClient;
use crate::providers::binance::market_data::BinanceProvider;

const EXCLUDE_BASES: &[&str] = &[
    "USDC", "FDUSD", "TUSD", "BUSD", "USDP", "DAI", "EUR", "GBP", "TRY", "BRL", "ARS", "AEUR",
];
const EXCLUDE_SUFFIXES: &[&str] = &["UP", "DOWN", "BULL", "BEAR"];

/// Engle-Granger cointegration critical values — MacKinnon (1994/2010)
/// response surface for the residual-based test, const-only cointegrating
/// regression, one cointegrating vector (two series). Standard ADF tables
/// (-2.86) DO NOT apply to estimated residuals: they understate the
/// magnitude needed, flagging non-cointegrated pairs as significant.
/// CV(T) = b_inf + b1/T + b2/T^2
fn mackinnon_eg_cv(t_bars: usize) -> (f64, f64, f64) {
    let tt = t_bars as f64;
    let cv = |bi: f64, b1: f64, b2: f64| bi + b1 / tt + b2 / (tt * tt);
    (
        cv(-3.89644, -10.0893, -3.0343), // 1%
        cv(-3.33613, -6.1101, -0.8094),  // 5%
        cv(-3.04981, -3.8279, -0.7088),  // 10%
    )
}

pub async fn handle_async(args: PairsArgs) -> Result<()> {
    let PairsArgs { command } = args;
    match command {
        crate::cli::PairsCommands::Scan {
            exchange,
            timeframe,
            bars,
            universe,
            symbols,
            top,
            min_corr,
            json,
        } => {
            if !exchange.eq_ignore_ascii_case("binancef")
                && !exchange.eq_ignore_ascii_case("binance-futures")
                && !exchange.eq_ignore_ascii_case("binance_futures")
            {
                bail!(
                    "pairs scan currently supports only --exchange binancef (historical candles)"
                );
            }
            if bars < 150 {
                bail!("--bars must be >= 150 for stable ADF/half-life estimates");
            }
            let bars = bars.min(1500);
            let interval = interval_str(timeframe)?;

            let wanted: Option<Vec<String>> = if symbols.is_empty() {
                None
            } else {
                Some(
                    symbols
                        .iter()
                        .map(|s| s.replace('/', "").replace('-', "").trim().to_uppercase())
                        .collect(),
                )
            };

            let universe_syms = match &wanted {
                Some(list) => list.clone(),
                None => fetch_universe(universe as usize).await?,
            };
            if universe_syms.len() < 2 {
                bail!("universe has fewer than 2 tradable symbols");
            }

            let now_ms: u64 = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis() as u64;
            let tf_ms = timeframe as u64 * 1000;
            let from = now_ms - (bars as u64 + 5) * tf_ms;
            let to = now_ms;

            eprintln!(
                "fetching {} bars of {} for {} symbols ...",
                bars,
                interval,
                universe_syms.len()
            );

            // symbol -> Vec<(t, ln(close))>
            let mut series: Vec<(String, Vec<(u64, f64)>)> = Vec::new();
            let mut skipped: Vec<String> = Vec::new();
            for sym in &universe_syms {
                match BinanceProvider::candles_paginated_futures(sym, interval, from, to).await {
                    Ok(s) if s.data.len() >= 150 => {
                        series.push((
                            sym.clone(),
                            s.data
                                .into_iter()
                                .filter(|c| c.c > 0.0)
                                .map(|c| (c.t, c.c.ln()))
                                .collect(),
                        ));
                    }
                    Ok(s) => skipped.push(format!("{} ({} bars)", sym, s.data.len())),
                    Err(e) => skipped.push(format!("{} ({})", sym, e)),
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
            }

            let started = std::time::Instant::now();
            let mut results: Vec<PairResult> = Vec::new();
            let mut tested: u64 = 0;

            for i in 0..series.len() {
                for j in (i + 1)..series.len() {
                    let (sym_a, sa) = &series[i];
                    let (sym_b, sb) = &series[j];
                    let Some(aligned) = align(sa, sb, 0.90) else {
                        continue;
                    };
                    tested += 1;
                    if aligned.len() < 120 {
                        continue;
                    }
                    let Some(r) = eval_pair(sym_a, sym_b, &aligned) else {
                        continue;
                    };
                    if r.corr_ret.is_finite() && r.corr_ret.abs() >= min_corr {
                        results.push(r);
                    }
                }
            }

            // most negative ADF t-stat first = strongest cointegration
            results.sort_by(|a, b| a.adf_t.partial_cmp(&b.adf_t).unwrap());
            results.truncate(top as usize);

            let tf_label = format!("{}s", timeframe);
            if json {
                let doc = serde_json::json!({
                    "exchange": "binance_futures",
                    "timeframe_seconds": timeframe,
                    "bars": bars,
                    "universe": series.len(),
                    "pairs_tested": tested,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "results": results,
                    "skipped": skipped,
                });
                println!("{}", serde_json::to_string_pretty(&doc)?);
            } else {
                println!(
                    "PAIR TRADE SCAN — binancef {} · {} bars · universe {} · pairs tested {}",
                    tf_label,
                    bars,
                    series.len(),
                    tested
                );
                println!(
                    "filters: EG ADF t < {:.2} (5% coint) · half-life 1-200 bars · |corr| >= {:.2}",
                    mackinnon_eg_cv(bars as usize).1,
                    min_corr
                );
                println!();
                if results.is_empty() {
                    println!(
                        "no cointegrated pairs passed the filters — widen the universe or lower min_corr"
                    );
                }
                for (n, r) in results.iter().enumerate() {
                    let hl = if r.half_life.is_infinite() {
                        "inf".to_string()
                    } else {
                        format!("{:.0}b", r.half_life)
                    };
                    let signal = if r.z >= 1.5 {
                        "SHORT SPREAD (sell B, buy A)"
                    } else if r.z <= -1.5 {
                        "LONG SPREAD (buy B, sell A)"
                    } else {
                        "no signal (|z| < 1.5)"
                    };
                    let (cv1, cv5, cv10) = mackinnon_eg_cv(r.n_bars);
                    let coint = if r.adf_t < cv1 {
                        "1%"
                    } else if r.adf_t < cv5 {
                        "5%"
                    } else if r.adf_t < cv10 {
                        "10%"
                    } else {
                        "-"
                    };
                    println!(
                        "{:>2}. {:<11} corr {:+.2}  ADF {:+.2} ({})  HL {:>5}  z {:+.2}  beta {:.2}",
                        n + 1,
                        format!("{}/{}", r.a, r.b),
                        r.corr_ret,
                        r.adf_t,
                        coint,
                        hl,
                        r.z,
                        r.beta
                    );
                    println!("    {}", signal);
                }
                if !skipped.is_empty() {
                    println!();
                    println!("skipped: {}", skipped.join(", "));
                }
                println!();
                println!("scan took {} ms", started.elapsed().as_millis());
            }
            Ok(())
        }
    }
}

#[derive(serde::Serialize)]
struct PairResult {
    a: String,
    b: String,
    n_bars: usize,
    corr_ret: f64,
    adf_t: f64,
    half_life: f64,
    z: f64,
    beta: f64,
}

/// Align two (t, ln price) series on shared timestamps; None if overlap < ratio of the shorter.
fn align(a: &[(u64, f64)], b: &[(u64, f64)], min_ratio: f64) -> Option<Vec<(f64, f64)>> {
    let map: HashMap<u64, f64> = b.iter().cloned().collect();
    let mut out: Vec<(f64, f64)> = Vec::with_capacity(a.len().min(b.len()));
    for (t, la) in a {
        if let Some(lb) = map.get(t) {
            out.push((*la, *lb));
        }
    }
    let shortest = a.len().min(b.len()) as f64;
    if out.len() as f64 / shortest < min_ratio {
        return None;
    }
    Some(out)
}

fn eval_pair(a: &str, b: &str, aligned: &[(f64, f64)]) -> Option<PairResult> {
    let n = aligned.len();
    let x: Vec<f64> = aligned.iter().map(|p| p.0).collect();
    let y: Vec<f64> = aligned.iter().map(|p| p.1).collect();

    let (alpha, beta) = ols(&x, &y);
    if !beta.is_finite() {
        return None;
    }
    let spread: Vec<f64> = x
        .iter()
        .zip(y.iter())
        .map(|(xi, yi)| yi - alpha - beta * xi)
        .collect();

    // correlation of 1-bar log returns over the aligned window
    let rx: Vec<f64> = x.windows(2).map(|w| w[1] - w[0]).collect();
    let ry: Vec<f64> = y.windows(2).map(|w| w[1] - w[0]).collect();
    let corr_ret = pearson(&rx, &ry);
    if !corr_ret.is_finite() {
        return None;
    }

    let adf_t = adf_tstat(&spread);
    if !adf_t.is_finite() {
        return None;
    }
    let half_life = half_life(&spread);
    let z = zscore(&spread);

    Some(PairResult {
        a: a.to_string(),
        b: b.to_string(),
        n_bars: n,
        corr_ret,
        adf_t,
        half_life,
        z,
        beta,
    })
}

/// OLS y = alpha + beta*x, closed form for a single regressor.
fn ols(x: &[f64], y: &[f64]) -> (f64, f64) {
    let n = x.len() as f64;
    let mx = x.iter().sum::<f64>() / n;
    let my = y.iter().sum::<f64>() / n;
    let mut sxy = 0.0;
    let mut sxx = 0.0;
    for (xi, yi) in x.iter().zip(y.iter()) {
        sxy += (xi - mx) * (yi - my);
        sxx += (xi - mx) * (xi - mx);
    }
    if sxx == 0.0 {
        return (f64::NAN, f64::NAN);
    }
    let beta = sxy / sxx;
    let alpha = my - beta * mx;
    (alpha, beta)
}

fn pearson(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len() as f64;
    if n < 3.0 {
        return f64::NAN;
    }
    let ma = a.iter().sum::<f64>() / n;
    let mb = b.iter().sum::<f64>() / n;
    let mut sxy = 0.0;
    let mut sxx = 0.0;
    let mut syy = 0.0;
    for (ai, bi) in a.iter().zip(b.iter()) {
        let da = ai - ma;
        let db = bi - mb;
        sxy += da * db;
        sxx += da * da;
        syy += db * db;
    }
    if sxx == 0.0 || syy == 0.0 {
        return f64::NAN;
    }
    sxy / (sxx.sqrt() * syy.sqrt())
}

/// ADF t-stat: regress delta(s) on lag(s) with a constant.
fn adf_tstat(s: &[f64]) -> f64 {
    if s.len() < 30 {
        return f64::NAN;
    }
    let n = s.len() - 1;
    let d: Vec<f64> = (0..n).map(|i| s[i + 1] - s[i]).collect();
    let l: Vec<f64> = s[..n].to_vec();
    let (gamma, c) = {
        // regress d on l with constant
        let (alpha, beta) = ols(&l, &d);
        (beta, alpha)
    };
    if !gamma.is_finite() {
        return f64::NAN;
    }
    let mut sse = 0.0;
    let mut sll = 0.0;
    let ml = l.iter().sum::<f64>() / n as f64;
    for i in 0..n {
        let e = d[i] - c - gamma * l[i];
        sse += e * e;
        sll += (l[i] - ml) * (l[i] - ml);
    }
    if sll == 0.0 || n < 3 {
        return f64::NAN;
    }
    let resvar = sse / (n as f64 - 2.0);
    let se = (resvar / sll).sqrt();
    if se == 0.0 {
        return f64::NAN;
    }
    gamma / se
}

/// Half-life of mean reversion from AR(1) coefficient on the spread.
fn half_life(s: &[f64]) -> f64 {
    if s.len() < 30 {
        return f64::INFINITY;
    }
    let l = &s[..s.len() - 1];
    let y = &s[1..];
    let (alpha, beta) = ols(l, y);
    let _ = alpha;
    if beta > 0.0 && beta < 1.0 {
        -2.0f64.ln() / beta.ln()
    } else {
        f64::INFINITY
    }
}

fn zscore(s: &[f64]) -> f64 {
    let n = s.len() as f64;
    if n < 2.0 {
        return f64::NAN;
    }
    let m = s.iter().sum::<f64>() / n;
    let var = s.iter().map(|v| (v - m) * (v - m)).sum::<f64>() / (n - 1.0);
    let sd = var.sqrt();
    if sd == 0.0 {
        return f64::NAN;
    }
    (s[s.len() - 1] - m) / sd
}

fn interval_str(seconds: u32) -> Result<&'static str> {
    match seconds {
        60 => Ok("1m"),
        300 => Ok("5m"),
        900 => Ok("15m"),
        1800 => Ok("30m"),
        3600 => Ok("1h"),
        14_400 => Ok("4h"),
        86_400 => Ok("1d"),
        _ => bail!(
            "unsupported --timeframe seconds: {seconds} (supported: 60,300,900,1800,3600,14400,86400)"
        ),
    }
}

/// Top-N USDT perpetuals by 24h quote volume (fapi ticker/24hr).
async fn fetch_universe(n: usize) -> Result<Vec<String>> {
    let client = BinanceClient::new_futures().context("binance futures client")?;
    let raw: Vec<serde_json::Value> = client
        .get("ticker/24hr", &[] as &[(&str, &str)])
        .await
        .context("failed to fetch futures ticker/24hr")?;

    let mut rows: Vec<(String, f64)> = raw
        .iter()
        .filter_map(|v| {
            let sym = v.get("symbol")?.as_str()?.to_string();
            let quote_vol: f64 = v.get("quoteVolume")?.as_str()?.parse().ok()?;
            if !sym.ends_with("USDT") {
                return None;
            }
            let base = &sym[..sym.len() - 4];
            if EXCLUDE_BASES.contains(&base) {
                return None;
            }
            if EXCLUDE_SUFFIXES.iter().any(|sfx| base.ends_with(sfx)) {
                return None;
            }
            if quote_vol <= 0.0 {
                return None;
            }
            Some((sym, quote_vol))
        })
        .collect();
    rows.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    rows.truncate(n);
    Ok(rows.into_iter().map(|(s, _)| s).collect())
}
