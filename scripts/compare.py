#!/usr/bin/env python3
"""Summarize bench JSONL files by class x size and by route type, against the best competitor (fees added
back) and the best on-chain router. Every routed trade counts; a failed or unbuildable route is -10000 bps.

usage: python scripts/compare.py "bench/v2-*.jsonl" [--label v2] [--md out.md]
"""
import glob, json, sys, statistics as st
from collections import defaultdict

SIZES = [100, 1000, 10000, 100000, 1000000]
CLASSES = ['sol-stable', 'stable', 'major', 'trending', 'fresh', 'brand-new']


def load(pats):
    rows = []
    for pat in pats:
        for f in sorted(glob.glob(pat)):
            for l in open(f, encoding='utf-8'):
                try:
                    r = json.loads(l)
                except Exception:
                    continue
                if r.get('mode') == 'venuecheck':
                    continue
                rows.append(r)
    return rows


def good(r):
    o = r.get('ours') or {}
    return bool(o.get('ok')) and (o.get('simulated') or 0) > 0


def val(r, m):
    if not good(r):
        return -10000.0
    return r.get(m)


def route_type(r):
    o = r.get('ours') or {}
    legs = o.get('legs') or []
    if not legs:
        return 'no route'
    two = any(l.get('hop') == 2 for l in legs)
    ex = any(l.get('exec') if 'exec' in l else 'via JUP6' in l.get('label', '') for l in legs)
    kind = ('two-hop' if two else 'direct') + (' with executor legs' if ex else ' native only')
    if two:
        kind += ' (chained)' if o.get('chained') else ' (fixed amounts)'
    return kind


def pct(v, p):
    v = sorted(v)
    return v[int(round((len(v) - 1) * p))]


def row(label, v):
    n = len(v)
    win = sum(1 for x in v if x > 0.05)
    loss = sum(1 for x in v if x < -0.05)
    return f'| {label} | {n} | {win} ({win/n*100:.0f}%) | {n-win-loss} | {loss} ({loss/n*100:.0f}%) | {st.median(v):+.2f} | {pct(v,0.9):+.2f} |'


def table(rows, m, key):
    g = defaultdict(list)
    for r in rows:
        if 'error' in r:
            continue
        b = val(r, m)
        if b is None:
            continue
        for k in key(r):
            g[k].append(b)
    return g


def main():
    args = sys.argv[1:]
    md = None
    if '--md' in args:
        i = args.index('--md')
        md = args[i + 1]
        del args[i:i + 2]
    rows = load(args)
    routed = [r for r in rows if 'error' not in r]
    out = []
    w = out.append
    w(f'{len(rows)} trades recorded, {len(routed)} routed ({len(rows)-len(routed)} skipped before routing: no wallet holding the input or no price).\n')
    for m, title in [('bps_vs_best_gross', 'best competitor (fees added back; Metis, /order incl. JupiterZ RFQ, DFlow, OKX)'),
                     ('bps_vs_best_onchain', 'best on-chain router (Metis, DFlow, OKX; RFQ excluded; fees added back)'),
                     ('bps_vs_order_net', 'Jupiter /order as its users receive it (net of fee)'),
                     ('bps_vs_metis', 'Jupiter Metis (/build)')]:
        w(f'\n### vs {title}\n')
        w('| class / size (USD) | trades | wins | ties | losses | median bps | p90 bps |')
        w('|---|---|---|---|---|---|---|')
        g = table(routed, m, lambda r: [(r['class'], int(r['usd'])), (r['class'], 0), ('all', 0)])
        for c in CLASSES + ['all']:
            for s in SIZES + [0]:
                v = g.get((c, s))
                if v:
                    w(row(f'**{c}** all sizes' if s == 0 else f'{c} / {s:,}', v))
    w('\n### vs best on-chain router, by route type\n')
    w('| route type | trades | wins | ties | losses | median bps | p90 bps |')
    w('|---|---|---|---|---|---|---|')
    g = table(routed, 'bps_vs_best_onchain', lambda r: [route_type(r)])
    for k in sorted(g):
        w(row(k, g[k]))
    fails = defaultdict(int)
    for r in routed:
        o = r.get('ours') or {}
        if not o:
            fails['no route found'] += 1
        elif o.get('build_error'):
            fails['build: ' + o['build_error'].split(';')[0][:60]] += 1
        elif not o.get('ok'):
            fails['simulation: ' + str(o.get('err'))[:70]] += 1
    w('\nOur failures (counted as -10000 bps): ' + '; '.join(f'{v} x {k}' for k, v in sorted(fails.items(), key=lambda x: -x[1])))
    drift = [((r['ours']['simulated'] - r['ours']['expected']) / r['ours']['expected'] * 1e4) for r in routed if good(r) and (r['ours'].get('expected') or 0) > 0]
    if drift:
        w(f'\nEstimate vs simulation (bps): median {st.median(drift):+.3f}, p10 {pct(drift,0.1):+.3f}, p90 {pct(drift,0.9):+.3f} (n={len(drift)}).')
    gaps = [r.get('competitor_quote_secs_after_sim') for r in routed if r.get('competitor_quote_secs_after_sim') is not None]
    if gaps:
        w(f'\nSeconds from our simulation to the last competitor quote: median {st.median(gaps):.1f}, p90 {pct(gaps,0.9):.1f}.')
    legs = defaultdict(int)
    for r in routed:
        for l in (r.get('ours') or {}).get('legs', []) or []:
            legs[l['label']] += 1
    w('\nLegs by venue: ' + ', '.join(f'{k} {v}' for k, v in sorted(legs.items(), key=lambda x: -x[1])) + '.')
    text = '\n'.join(out) + '\n'
    if md:
        open(md, 'w', encoding='utf-8', newline='\n').write(text)
    print(text)


if __name__ == '__main__':
    main()
