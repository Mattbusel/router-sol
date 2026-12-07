#!/usr/bin/env python3
# usage: python scripts/results_md.py docs/RESULTS.md "bench/*.jsonl"
"""Combine bench JSONL files into docs/RESULTS.md. Every routed trade counts; failures are losses (-10000 bps)."""
import json, sys, glob, statistics as st
from collections import defaultdict

out_path = sys.argv[1]
files = sys.argv[2:]
rows = []
for pat in files:
    for f in sorted(glob.glob(pat)):
        for l in open(f, encoding='utf-8'):
            try:
                rows.append(json.loads(l))
            except Exception:
                pass

def good(r):
    o = r.get('ours') or {}
    return bool(o.get('ok')) and (o.get('simulated') or 0) > 0

SIZES = [100, 1000, 10000, 100000, 1000000]
CLASSES = ['sol-stable', 'stable', 'major', 'trending', 'fresh', 'brand-new']
METRICS = [
    ('bps_vs_best_gross', 'Best competitor, fees added back (Metis, Jupiter /order incl. JupiterZ RFQ, DFlow, OKX)'),
    ('bps_vs_best_onchain', 'Best on-chain router (Metis, DFlow, OKX; RFQ excluded), fees added back'),
    ('bps_vs_order_net', 'Jupiter /order as its users receive it (net of Jupiter fee)'),
    ('bps_vs_metis', 'Jupiter Metis (/build, no fee)'),
    ('bps_vs_dflow', 'DFlow (isolated via /order, fee added back)'),
    ('bps_vs_okx', 'OKX (isolated via /order, fee added back)'),
]

def pct(v, p):
    v = sorted(v)
    return v[int(round((len(v) - 1) * p))]

routed = [r for r in rows if 'error' not in r]
lines = []
w = lines.append
w('# Benchmark results\n')
w(f'{len(rows)} trades recorded; {len(routed)} reached routing ({len(rows) - len(routed)} skipped before routing: no wallet holding the input, or no price).\n')
w('Method: see [BENCHMARK.md](BENCHMARK.md). bps = (ours - competitor) / competitor x 10,000. Ours is the simulated output of the exact transaction; a failed or unbuildable route counts as -10,000 bps (a loss). Win/tie/loss threshold: 0.05 bps.\n')
for m, title in METRICS:
    w(f'\n## vs {title}\n')
    w('| class | size (USD) | trades | win | tie | loss | median bps | p10 | p90 |')
    w('|---|---|---|---|---|---|---|---|---|')
    groups = defaultdict(list)
    for r in routed:
        b = r.get(m)
        if b is None and good(r):
            continue  # competitor gave no quote for this metric
        val = b if good(r) else -10000.0
        groups[(r['class'], int(r['usd']))].append(val)
        groups[(r['class'], 0)].append(val)
        groups[('all', 0)].append(val)
    for c in CLASSES + ['all']:
        for s in SIZES + [0]:
            v = groups.get((c, s))
            if not v:
                continue
            n = len(v)
            win = sum(1 for x in v if x > 0.05)
            loss = sum(1 for x in v if x < -0.05)
            label = 'all sizes' if s == 0 else f'{s:,}'
            cl = f'**{c}**' if s == 0 else c
            w(f'| {cl} | {label} | {n} | {win/n*100:.0f}% | {(n-win-loss)/n*100:.0f}% | {loss/n*100:.0f}% | {st.median(v):+.2f} | {pct(v,0.1):+.2f} | {pct(v,0.9):+.2f} |')
# brand new: competitor availability
bn = [r for r in routed if r['class'] == 'brand-new']
if bn:
    w('\n## Brand-new pools (quoted seconds after the pool was created)\n')
    nq_order = sum(1 for r in bn if 'error' in (r.get('jupiter_order') or {}))
    nq_build = sum(1 for r in bn if 'error' in (r.get('jupiter_build') or {}))
    ok = sum(1 for r in bn if good(r))
    secs = [r.get('secs_after_pool_creation', 0) for r in bn]
    w(f'{len(bn)} trades on {len(set(r["output"] for r in bn))} new tokens, median {st.median(secs):.1f} s after creation. Our route simulated successfully on {ok}; Jupiter /order returned no quote on {nq_order}, /build (Metis) on {nq_build}.\n')
# failures and diagnostics
fails = defaultdict(int)
for r in routed:
    o = r.get('ours') or {}
    if not o:
        fails['no route found'] += 1
    elif o.get('build_error'):
        fails['transaction build: ' + o['build_error'].split(';')[0][:60]] += 1
    elif not o.get('ok'):
        fails['simulation: ' + str(o.get('err'))[:70]] += 1
w('\n## Our failures (counted as losses above)\n')
for k, v in sorted(fails.items(), key=lambda x: -x[1]):
    w(f'- {v} x {k}')
drift = [((r['ours']['simulated'] - r['ours']['expected']) / r['ours']['expected'] * 1e4) for r in routed if good(r) and (r['ours'].get('expected') or 0) > 0]
if drift:
    w(f'\nOur pre-simulation estimate vs simulation (bps): median {st.median(drift):+.3f}, p10 {pct(drift,0.1):+.3f}, p90 {pct(drift,0.9):+.3f} (n={len(drift)}).')
legs = defaultdict(int)
for r in routed:
    for l in (r.get('ours') or {}).get('legs', []) or []:
        legs[l['label']] += 1
w('\nLegs by venue in our routes: ' + ', '.join(f'{k} {v}' for k, v in sorted(legs.items(), key=lambda x: -x[1])) + '.')
cus = [r['ours']['cu'] for r in routed if good(r) and r['ours'].get('cu')]
if cus:
    w(f'\nCompute units of our transactions: median {st.median(cus):,.0f}, p90 {pct(cus,0.9):,.0f}.')
gaps = [r.get('competitor_quote_secs_after_sim') for r in routed if r.get('competitor_quote_secs_after_sim') is not None]
if gaps:
    w(f'\nSeconds from our simulation to the last competitor quote: median {st.median(gaps):.1f}, p90 {pct(gaps,0.9):.1f}.')
open(out_path, 'w', encoding='utf-8', newline='\n').write('\n'.join(lines) + '\n')
print('\n'.join(lines))
