//! Split and multi-hop routing.
//!
//! 1. Every pool's output curve is sampled with its exact quote and replaced by its upper concave hull.
//! 2. Splitting an amount across concave piecewise-linear curves is solved exactly by taking segments in
//!    slope order (the sup-convolution). A two-hop path through token M is the composition H_M(G_M(x)) of
//!    the merged first-hop and second-hop curves, which is again concave.
//! 3. The plan is re-evaluated with exact integer quotes and improved by moving amount between branches
//!    until no move of 1/1024 of the trade helps, then trimmed to the leg budget.

use crate::pubkey::Pubkey;
use crate::venues::{other, Ctx, Venue};

#[derive(Clone, Debug, Default)]
pub struct Curve {
    pub xs: Vec<f64>,
    pub ys: Vec<f64>,
}

impl Curve {
    pub fn eval(&self, x: f64) -> f64 {
        if x <= 0.0 || self.xs.len() < 2 {
            return 0.0;
        }
        for i in 1..self.xs.len() {
            if x <= self.xs[i] {
                let (x0, x1, y0, y1) = (self.xs[i - 1], self.xs[i], self.ys[i - 1], self.ys[i]);
                return y0 + (y1 - y0) * (x - x0) / (x1 - x0).max(1e-30);
            }
        }
        *self.ys.last().unwrap()
    }
    pub fn cap(&self) -> f64 {
        *self.xs.last().unwrap_or(&0.0)
    }
    /// smallest x with eval(x) >= y
    pub fn inv(&self, y: f64) -> f64 {
        for i in 1..self.xs.len() {
            if y <= self.ys[i] {
                let (x0, x1, y0, y1) = (self.xs[i - 1], self.xs[i], self.ys[i - 1], self.ys[i]);
                if y1 <= y0 {
                    return x0;
                }
                return x0 + (x1 - x0) * (y - y0) / (y1 - y0);
            }
        }
        self.cap()
    }
}

/// Upper concave hull through the origin of sampled (x, y) points.
pub fn hull(mut pts: Vec<(f64, f64)>) -> Curve {
    pts.push((0.0, 0.0));
    pts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    pts.dedup_by(|a, b| a.0 == b.0);
    let mut h: Vec<(f64, f64)> = vec![];
    for p in pts {
        while h.len() >= 2 {
            let (a, b) = (h[h.len() - 2], h[h.len() - 1]);
            // drop b if it lies on or below segment a->p (keeps the hull concave)
            let cross = (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0);
            if cross >= 0.0 {
                h.pop();
            } else {
                break;
            }
        }
        h.push(p);
    }
    // a concave increasing function: cut where the slope would turn negative
    let mut c = Curve { xs: vec![h[0].0], ys: vec![h[0].1] };
    for w in h.windows(2) {
        if w[1].1 <= w[0].1 {
            break;
        }
        c.xs.push(w[1].0);
        c.ys.push(w[1].1);
    }
    c
}

#[derive(Clone, Copy, Debug)]
struct Seg {
    owner: usize,
    dx: f64,
    dy: f64,
}

fn segments(curves: &[Curve]) -> Vec<Seg> {
    let mut s = vec![];
    for (o, c) in curves.iter().enumerate() {
        for i in 1..c.xs.len() {
            let dx = c.xs[i] - c.xs[i - 1];
            if dx > 0.0 {
                s.push(Seg { owner: o, dx, dy: c.ys[i] - c.ys[i - 1] });
            }
        }
    }
    // per owner the slopes are already decreasing, so a stable sort by slope keeps each owner's order
    s.sort_by(|a, b| (b.dy / b.dx).partial_cmp(&(a.dy / a.dx)).unwrap());
    s
}

fn merged_curve(segs: &[Seg]) -> Curve {
    let mut c = Curve { xs: vec![0.0], ys: vec![0.0] };
    let (mut x, mut y) = (0.0, 0.0);
    for s in segs {
        x += s.dx;
        y += s.dy;
        c.xs.push(x);
        c.ys.push(y);
    }
    c
}

/// Split `amount` across owners by taking segments in slope order.
fn allocate(segs: &[Seg], n: usize, amount: f64) -> Vec<f64> {
    let mut a = vec![0.0; n];
    let mut left = amount;
    for s in segs {
        if left <= 0.0 {
            break;
        }
        let take = s.dx.min(left);
        a[s.owner] += take;
        left -= take;
    }
    a
}

fn compose(h: &Curve, g: &Curve) -> Curve {
    let mut xs: Vec<f64> = g.xs.clone();
    for y in &h.xs {
        if *y > 0.0 && *y < *g.ys.last().unwrap_or(&0.0) {
            xs.push(g.inv(*y));
        }
    }
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    xs.dedup();
    let pts: Vec<(f64, f64)> = xs.iter().map(|x| (*x, h.eval(g.eval(*x)))).collect();
    hull(pts)
}

/// Integer split of `amount` proportional to float weights, summing exactly to `amount`.
fn to_ints(w: &[f64], amount: u64) -> Vec<u64> {
    let tot: f64 = w.iter().sum();
    if tot <= 0.0 {
        return vec![0; w.len()];
    }
    let mut v: Vec<u64> = w.iter().map(|x| ((x / tot) * amount as f64).floor() as u64).collect();
    let s: u64 = v.iter().sum();
    if let Some((i, _)) = w.iter().enumerate().max_by(|a, b| a.1.partial_cmp(b.1).unwrap()) {
        v[i] += amount.saturating_sub(s);
    }
    v
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Leg {
    pub venue: usize,
    pub label: String,
    pub pool: Pubkey,
    pub input: Pubkey,
    pub output: Pubkey,
    pub amount_in: u64,
    pub expected_out: u64,
    pub hop: u8,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Route {
    pub input: Pubkey,
    pub output: Pubkey,
    pub amount_in: u64,
    pub expected_out: u64,
    pub legs: Vec<Leg>,
}

enum Kind {
    Direct(usize),
    Two { mid: Pubkey, g: Vec<usize>, h: Vec<usize>, gsegs: Vec<Seg>, hsegs: Vec<Seg> },
}

struct Branch {
    kind: Kind,
    curve: Curve,
}

pub struct Router<'a> {
    pub venues: &'a [Box<dyn Venue>],
    pub ctx: &'a Ctx,
    pub samples: usize,
    pub max_legs: usize,
    /// pools per side of a two-hop branch
    pub max_side: usize,
    /// margin kept back on second hops after an executor first hop (bps)
    pub exec_hop_margin_bps: u64,
}

impl<'a> Router<'a> {
    pub fn new(venues: &'a [Box<dyn Venue>], ctx: &'a Ctx) -> Self {
        Router { venues, ctx, samples: 32, max_legs: 4, max_side: 2, exec_hop_margin_bps: 5 }
    }

    fn q(&self, v: usize, input: &Pubkey, x: u64) -> Option<u64> {
        if x == 0 {
            return Some(0);
        }
        self.venues[v].quote(input, x, self.ctx)
    }

    fn sample(&self, v: usize, input: &Pubkey, max_in: f64) -> Curve {
        let n = self.samples;
        let mut pts = vec![];
        for k in 1..=n {
            // denser near zero: x = max * (k/n)^1.5
            let x = (max_in * (k as f64 / n as f64).powf(1.5)).max(1.0) as u64;
            match self.q(v, input, x) {
                Some(y) if y > 0 => pts.push((x as f64, y as f64)),
                Some(_) => {}
                None => break, // cannot fill beyond this size
            }
        }
        hull(pts)
    }

    fn pools_for(&self, a: &Pubkey, b: &Pubkey) -> Vec<usize> {
        (0..self.venues.len()).filter(|i| other(self.venues[*i].mints(), a) == Some(*b)).collect()
    }

    fn eval_branch(&self, b: &Branch, input: &Pubkey, output: &Pubkey, x: u64, out_legs: Option<&mut Vec<Leg>>) -> Option<u64> {
        if x == 0 {
            return Some(0);
        }
        match &b.kind {
            Kind::Direct(v) => {
                let o = self.q(*v, input, x)?;
                if let Some(l) = out_legs {
                    l.push(self.leg(*v, input, output, x, o, 1));
                }
                Some(o)
            }
            Kind::Two { mid, g, h, gsegs, hsegs } => {
                let ga = to_ints(&allocate(gsegs, g.len(), x as f64), x);
                let mut legs = vec![];
                let mut m: u64 = 0;
                for (i, a) in ga.iter().enumerate() {
                    if *a == 0 {
                        continue;
                    }
                    let o = self.q(g[i], input, *a)?;
                    m += o;
                    legs.push(self.leg(g[i], input, mid, *a, o, 1));
                }
                // a first hop priced from samples, when the hops cannot be chained in one route_v2, gets its
                // second hop re-sized after a simulation with a margin: route as if that margin is spent
                let chainable = g.iter().all(|v| self.venues[*v].as_jup().is_some() || self.venues[*v].jup_swap(input).is_some())
                    && h.iter().all(|v| self.venues[*v].as_jup().is_some() || self.venues[*v].jup_swap(mid).is_some());
                if !chainable && g.iter().zip(&ga).any(|(v, a)| *a > 0 && self.venues[*v].as_jup().is_some()) {
                    m = ((m as u128 * (10_000 - self.exec_hop_margin_bps.min(10_000)) as u128) / 10_000) as u64;
                }
                let ha = to_ints(&allocate(hsegs, h.len(), m as f64), m);
                let mut out = 0u64;
                for (j, a) in ha.iter().enumerate() {
                    if *a == 0 {
                        continue;
                    }
                    let o = self.q(h[j], mid, *a)?;
                    out += o;
                    legs.push(self.leg(h[j], mid, output, *a, o, 2));
                }
                if let Some(l) = out_legs {
                    l.extend(legs);
                }
                Some(out)
            }
        }
    }

    fn leg(&self, v: usize, input: &Pubkey, output: &Pubkey, a: u64, o: u64, hop: u8) -> Leg {
        Leg { venue: v, label: self.venues[v].label().to_string(), pool: self.venues[v].address(), input: *input, output: *output, amount_in: a, expected_out: o, hop }
    }

    fn total(&self, br: &[Branch], alloc: &[u64], input: &Pubkey, output: &Pubkey) -> Option<u64> {
        let mut s = 0u64;
        for (b, x) in br.iter().zip(alloc) {
            s += self.eval_branch(b, input, output, *x, None)?;
        }
        Some(s)
    }

    /// Best route for `amount` of `input` into `output`, allowing two-hop paths through `mids`.
    pub fn route(&self, input: &Pubkey, output: &Pubkey, amount: u64, mids: &[Pubkey]) -> Option<Route> {
        let mut branches: Vec<Branch> = vec![];
        let amt = amount as f64;
        for v in self.pools_for(input, output) {
            let c = self.sample(v, input, amt);
            if c.xs.len() > 1 {
                branches.push(Branch { kind: Kind::Direct(v), curve: c });
            }
        }
        for mid in mids {
            if mid == input || mid == output {
                continue;
            }
            let g = self.pools_for(input, mid);
            let h = self.pools_for(mid, output);
            if g.is_empty() || h.is_empty() {
                continue;
            }
            // keep the two best pools on each side: wider two-hop branches do not fit one transaction
            let mut gscored: Vec<(usize, Curve)> = g.iter().map(|v| (*v, self.sample(*v, input, amt))).collect();
            gscored.sort_by(|a, b| b.1.eval(amt).partial_cmp(&a.1.eval(amt)).unwrap());
            gscored.truncate(self.max_side);
            let g: Vec<usize> = gscored.iter().map(|x| x.0).collect();
            let gc: Vec<Curve> = gscored.into_iter().map(|x| x.1).collect();
            let gsegs = segments(&gc);
            let gm = merged_curve(&gsegs);
            let mmax = *gm.ys.last().unwrap_or(&0.0);
            if mmax <= 0.0 {
                continue;
            }
            let mut hscored: Vec<(usize, Curve)> = h.iter().map(|v| (*v, self.sample(*v, mid, mmax))).collect();
            hscored.sort_by(|a, b| b.1.eval(mmax).partial_cmp(&a.1.eval(mmax)).unwrap());
            hscored.truncate(self.max_side);
            let h: Vec<usize> = hscored.iter().map(|x| x.0).collect();
            let hc: Vec<Curve> = hscored.into_iter().map(|x| x.1).collect();
            let hsegs = segments(&hc);
            let hm = merged_curve(&hsegs);
            let f = compose(&hm, &gm);
            if f.xs.len() > 1 {
                branches.push(Branch { kind: Kind::Two { mid: *mid, g, h, gsegs, hsegs }, curve: f });
            }
        }
        if branches.is_empty() {
            return None;
        }
        // global split by slopes
        let curves: Vec<Curve> = branches.iter().map(|b| b.curve.clone()).collect();
        let top = segments(&curves);
        let cap: f64 = top.iter().map(|s| s.dx).sum();
        if cap < amt * 0.999 {
            return None;
        }
        let mut alloc = to_ints(&allocate(&top, branches.len(), amt), amount);
        self.refine(&branches, &mut alloc, input, output, amount, false);
        self.trim(&branches, &mut alloc, input, output, amount);
        let mut legs = vec![];
        let mut out = 0;
        for (b, x) in branches.iter().zip(&alloc) {
            out += self.eval_branch(b, input, output, *x, Some(&mut legs))?;
        }
        Some(Route { input: *input, output: *output, amount_in: amount, expected_out: out, legs })
    }

    fn refine(&self, br: &[Branch], alloc: &mut [u64], input: &Pubkey, output: &Pubkey, amount: u64, active_only: bool) {
        let allowed: Vec<bool> = alloc.iter().map(|a| !active_only || *a > 0).collect();
        let mut vals: Vec<Option<u64>> = br.iter().zip(alloc.iter()).map(|(b, x)| self.eval_branch(b, input, output, *x, None)).collect();
        if vals.iter().any(|v| v.is_none()) {
            // the float plan hit a fill limit; fall back to the best single branch
            if let Some((i, _)) = br.iter().enumerate().filter_map(|(i, b)| self.eval_branch(b, input, output, amount, None).map(|o| (i, o))).max_by_key(|x| x.1) {
                alloc.iter_mut().for_each(|a| *a = 0);
                alloc[i] = amount;
                vals = br.iter().zip(alloc.iter()).map(|(b, x)| self.eval_branch(b, input, output, *x, None)).collect();
            } else {
                return;
            }
        }
        let mut vals: Vec<u64> = vals.into_iter().map(|v| v.unwrap_or(0)).collect();
        let mut step = amount / 16;
        while step >= (amount / 1024).max(1) {
            let mut rounds = 0;
            loop {
                let mut improved = false;
                rounds += 1;
                for i in 0..br.len() {
                    if alloc[i] < step {
                        continue;
                    }
                    let Some(vi) = self.eval_branch(&br[i], input, output, alloc[i] - step, None) else { continue };
                    let loss = vals[i] - vi.min(vals[i]);
                    let mut best_j: Option<(usize, u64)> = None;
                    for j in 0..br.len() {
                        if i == j || !allowed[j] {
                            continue;
                        }
                        if let Some(vj) = self.eval_branch(&br[j], input, output, alloc[j] + step, None) {
                            let gain = vj.saturating_sub(vals[j]);
                            if gain > loss && best_j.map(|b| gain > b.1).unwrap_or(true) {
                                best_j = Some((j, gain));
                            }
                        }
                    }
                    if let Some((j, _)) = best_j {
                        alloc[i] -= step;
                        alloc[j] += step;
                        vals[i] = vi;
                        vals[j] = self.eval_branch(&br[j], input, output, alloc[j], None).unwrap_or(0);
                        improved = true;
                    }
                }
                if !improved || rounds >= 6 {
                    break;
                }
            }
            step /= 2;
        }
    }

    fn legs_of(&self, br: &[Branch], alloc: &[u64], input: &Pubkey, output: &Pubkey) -> usize {
        let mut legs = vec![];
        for (b, x) in br.iter().zip(alloc) {
            let _ = self.eval_branch(b, input, output, *x, Some(&mut legs));
        }
        legs.len()
    }

    /// Drop the smallest branch until the plan fits the leg budget.
    fn trim(&self, br: &[Branch], alloc: &mut [u64], input: &Pubkey, output: &Pubkey, amount: u64) {
        while self.legs_of(br, alloc, input, output) > self.max_legs {
            let active: Vec<usize> = (0..br.len()).filter(|i| alloc[*i] > 0).collect();
            if active.len() <= 1 {
                break;
            }
            let (smallest, _) = active.iter().map(|i| (*i, alloc[*i])).min_by_key(|x| x.1).unwrap();
            let moved = alloc[smallest];
            alloc[smallest] = 0;
            // give it to whichever active branch gains most
            let mut best: Option<(usize, u64)> = None;
            for i in active.iter().filter(|i| **i != smallest) {
                alloc[*i] += moved;
                if let Some(t) = self.total(br, alloc, input, output) {
                    if best.map(|b| t > b.1).unwrap_or(true) {
                        best = Some((*i, t));
                    }
                }
                alloc[*i] -= moved;
            }
            match best {
                Some((i, _)) => alloc[i] += moved,
                None => {
                    alloc[smallest] = moved;
                    break;
                }
            }
            self.refine(br, alloc, input, output, amount, true);
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hull_is_concave() {
        let c = hull(vec![(1.0, 2.0), (2.0, 3.0), (3.0, 3.5), (1.5, 1.0)]);
        assert_eq!(c.xs, vec![0.0, 1.0, 2.0, 3.0]);
        assert!((c.eval(0.5) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn split_equalizes_marginal() {
        // two linear-ish pools with different depth: f1 slope 2 up to 10, then 1; f2 slope 1.5 up to 20
        let c1 = Curve { xs: vec![0.0, 10.0, 20.0], ys: vec![0.0, 20.0, 30.0] };
        let c2 = Curve { xs: vec![0.0, 20.0], ys: vec![0.0, 30.0] };
        let s = segments(&[c1, c2]);
        let a = allocate(&s, 2, 25.0);
        assert_eq!(a, vec![10.0, 15.0]);
        assert_eq!(to_ints(&a, 25), vec![10, 15]);
    }

    #[test]
    fn split_matches_brute_force() {
        // three constant-product pools with different depth and fee: the slope-order split (marginal output
        // equalised, fees included) equals a brute-force search over a fine grid
        let pools = [(1_000.0f64, 2_000.0f64, 0.003f64), (400.0, 820.0, 0.0005), (2_500.0, 4_950.0, 0.01)];
        let f = |i: usize, x: f64| {
            let (rx, ry, fee) = pools[i];
            let xin = x * (1.0 - fee);
            ry * xin / (rx + xin)
        };
        let amount = 300.0;
        let curves: Vec<Curve> = (0..3)
            .map(|i| hull((1..=400).map(|k| amount * k as f64 / 400.0).map(|x| (x, f(i, x))).collect()))
            .collect();
        let a = allocate(&segments(&curves), 3, amount);
        let ours: f64 = (0..3).map(|i| f(i, a[i])).sum();
        let mut best = 0.0f64;
        let n = 300;
        for i in 0..=n {
            for j in 0..=(n - i) {
                let x = [amount * i as f64 / n as f64, amount * j as f64 / n as f64, amount * (n - i - j) as f64 / n as f64];
                best = best.max((0..3).map(|k| f(k, x[k])).sum());
            }
        }
        assert!(ours >= best * (1.0 - 1e-5), "ours {ours} best {best}");
    }

    #[test]
    fn compose_two_hops() {
        let g = Curve { xs: vec![0.0, 10.0], ys: vec![0.0, 20.0] };
        let h = Curve { xs: vec![0.0, 10.0, 20.0], ys: vec![0.0, 5.0, 7.0] };
        let f = compose(&h, &g);
        assert!((f.eval(5.0) - 5.0).abs() < 1e-9);
        assert!((f.eval(10.0) - 7.0).abs() < 1e-9);
    }
}
