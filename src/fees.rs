//! Fee rule: the quote shown to the user is max(our route, best competitor). Our fee comes only out of
//! the improvement over the best competitor, so the user never receives less than elsewhere.

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FeeSplit {
    /// what the user is quoted and guaranteed (before slippage)
    pub user_out: u64,
    /// what we keep, in output-token units
    pub fee: u64,
}

/// `ours`: our simulated output. `best_competitor`: the best output any competitor quotes for the same
/// trade. `share_bps`: the part of the improvement we keep (e.g. 5_000 = half).
pub fn split(ours: u64, best_competitor: u64, share_bps: u64) -> FeeSplit {
    if ours <= best_competitor {
        // no improvement: no fee, and the integrator should route to the competitor
        return FeeSplit { user_out: ours, fee: 0 };
    }
    let improvement = (ours - best_competitor) as u128;
    let fee = (improvement * share_bps.min(10_000) as u128 / 10_000) as u64;
    FeeSplit { user_out: ours - fee, fee }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_below_competitor() {
        let s = split(1_010, 1_000, 5_000);
        assert_eq!(s, FeeSplit { user_out: 1_005, fee: 5 });
        assert!(split(990, 1_000, 5_000).fee == 0);
        let all = split(1_010, 1_000, 10_000);
        assert_eq!(all.user_out, 1_000);
    }
}
