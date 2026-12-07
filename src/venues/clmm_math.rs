//! Raydium CLMM swap math, ported from raydium-io/raydium-clmm (programs/amm, master of November 2026):
//! tick math, sqrt-price math, `compute_swap` (fee on input or on output), limit-order matching on a tick
//! and the dynamic-fee state. Integer semantics follow the program: the same 128/256/512-bit widths, the
//! same rounding, and every place the program returns an error returns `None` here.

#![allow(clippy::manual_range_contains)]

#[allow(clippy::all, deprecated)]
mod big {
    use uint::construct_uint;
    construct_uint! {
        pub struct U128(2);
    }
    construct_uint! {
        pub struct U256(4);
    }
    construct_uint! {
        pub struct U512(8);
    }
    construct_uint! {
        pub struct U1024(16);
    }
}
pub use big::{U1024, U128, U256, U512};

pub const MIN_TICK: i32 = -443636;
pub const MAX_TICK: i32 = 443636;
pub const MIN_SQRT_PRICE_X64: u128 = 4295048016;
pub const MAX_SQRT_PRICE_X64: u128 = 79226673521066979257578248091;
pub const Q64: u128 = (u64::MAX as u128) + 1;
pub const FEE_RATE_DENOMINATOR_VALUE: u32 = 1_000_000;
pub const MAX_FEE_RATE_NUMERATOR: u32 = 100_000;
pub const VOLATILITY_ACCUMULATOR_SCALE: u16 = 10_000;
pub const REDUCTION_FACTOR_DENOMINATOR: u16 = 10_000;
pub const DYNAMIC_FEE_CONTROL_DENOMINATOR: u32 = 100_000;
pub const TICK_ARRAY_SIZE: i32 = 60;
pub const TICK_ARRAY_BITMAP_SIZE: i32 = 512;

fn u256_to_u128(x: U256) -> Option<u128> {
    if x > U256::from(u128::MAX) {
        None
    } else {
        Some(x.low_u128())
    }
}

// ---------------------------------------------------------------- mul_div

pub fn mul_div_floor_u64(a: u64, b: u64, d: u64) -> Option<u64> {
    if d == 0 {
        return None;
    }
    let r = (a as u128 * b as u128) / d as u128;
    u64::try_from(r).ok()
}

pub fn mul_div_ceil_u64(a: u64, b: u64, d: u64) -> Option<u64> {
    if d == 0 {
        return None;
    }
    let r = (a as u128 * b as u128 + (d as u128 - 1)) / d as u128;
    u64::try_from(r).ok()
}

/// U128 mul_div (program: `impl MulDiv for U128`), on native u128 with a U256 fallback.
pub fn mul_div_floor_u128(a: u128, b: u128, d: u128) -> Option<u128> {
    if d == 0 {
        return None;
    }
    if let Some(p) = a.checked_mul(b) {
        return Some(p / d);
    }
    u256_to_u128((U256::from(a) * U256::from(b)) / U256::from(d))
}

pub fn mul_div_ceil_u128(a: u128, b: u128, d: u128) -> Option<u128> {
    if d == 0 {
        return None;
    }
    if let Some(p) = a.checked_mul(b) {
        if let Some(n) = p.checked_add(d - 1) {
            return Some(n / d);
        }
    }
    u256_to_u128((U256::from(a) * U256::from(b) + U256::from(d - 1)) / U256::from(d))
}

fn to512(x: U256) -> U512 {
    U512([x.0[0], x.0[1], x.0[2], x.0[3], 0, 0, 0, 0])
}
fn from512(x: U512) -> Option<U256> {
    if x.0[4..].iter().any(|w| *w != 0) {
        None
    } else {
        Some(U256([x.0[0], x.0[1], x.0[2], x.0[3]]))
    }
}

pub fn mul_div_floor_u256(a: U256, b: U256, d: U256) -> Option<U256> {
    if d.is_zero() {
        return None;
    }
    let (p, of) = a.overflowing_mul(b);
    if !of {
        return Some(p / d);
    }
    from512((to512(a) * to512(b)) / to512(d))
}

pub fn mul_div_ceil_u256(a: U256, b: U256, d: U256) -> Option<U256> {
    if d.is_zero() {
        return None;
    }
    let (p, of) = a.overflowing_mul(b);
    if !of {
        if let Some(n) = p.checked_add(d - U256::one()) {
            return Some(n / d);
        }
    }
    from512((to512(a) * to512(b) + to512(d - U256::one())) / to512(d))
}

fn mul_pow2_div_ceil(x: U256, shift: u32, d: U256) -> Option<U256> {
    if d.is_zero() {
        return None;
    }
    if x.leading_zeros() >= shift {
        let s = x << (shift as usize);
        if let Some(n) = s.checked_add(d - U256::one()) {
            return Some(n / d);
        }
    }
    mul_div_ceil_u256(x, U256::one() << (shift as usize), d)
}

fn mul_pow2_div_floor(x: U256, shift: u32, d: U256) -> Option<U256> {
    if d.is_zero() {
        return None;
    }
    if x.leading_zeros() >= shift {
        return Some((x << (shift as usize)) / d);
    }
    mul_div_floor_u256(x, U256::one() << (shift as usize), d)
}

fn div_rounding_up_u256(x: U256, y: U256) -> U256 {
    x / y + if !(x % y).is_zero() { U256::one() } else { U256::zero() }
}

// ---------------------------------------------------------------- tick math

pub fn get_sqrt_price_at_tick(tick: i32) -> Option<u128> {
    if !(MIN_TICK..=MAX_TICK).contains(&tick) {
        return None;
    }
    let abs = tick.unsigned_abs();
    let mut ratio: u128 = if abs & 0x1 != 0 { 0xfffcb933bd6fb800 } else { 1u128 << 64 };
    const F: [(u32, u128); 18] = [
        (0x2, 0xfff97272373d4000),
        (0x4, 0xfff2e50f5f657000),
        (0x8, 0xffe5caca7e10f000),
        (0x10, 0xffcb9843d60f7000),
        (0x20, 0xff973b41fa98e800),
        (0x40, 0xff2ea16466c9b000),
        (0x80, 0xfe5dee046a9a3800),
        (0x100, 0xfcbe86c7900bb000),
        (0x200, 0xf987a7253ac65800),
        (0x400, 0xf3392b0822bb6000),
        (0x800, 0xe7159475a2caf000),
        (0x1000, 0xd097f3bdfd2f2000),
        (0x2000, 0xa9f746462d9f8000),
        (0x4000, 0x70d869a156f31c00),
        (0x8000, 0x31be135f97ed3200),
        (0x10000, 0x9aa508b5b85a500),
        (0x20000, 0x5d6af8dedc582c),
        (0x40000, 0x2216e584f5fa),
    ];
    for (bit, f) in F {
        if abs & bit != 0 {
            ratio = ratio.checked_mul(f)? >> 64;
        }
    }
    if tick > 0 {
        ratio = u128::MAX / ratio;
    }
    Some(ratio)
}

pub fn get_tick_at_sqrt_price(sqrt_price_x64: u128) -> Option<i32> {
    if !(sqrt_price_x64 >= MIN_SQRT_PRICE_X64 && sqrt_price_x64 < MAX_SQRT_PRICE_X64) {
        return None;
    }
    let msb: u32 = 128 - sqrt_price_x64.leading_zeros() - 1;
    let log2p_integer_x32 = (msb as i128 - 64) << 32;
    let mut bit: i128 = 0x8000_0000_0000_0000i128;
    let mut precision = 0;
    let mut log2p_fraction_x64: i128 = 0;
    let mut r = if msb >= 64 { sqrt_price_x64 >> (msb - 63) } else { sqrt_price_x64 << (63 - msb) };
    while bit > 0 && precision < 16 {
        r = r.wrapping_mul(r);
        let more = r >> 127;
        r >>= 63 + more;
        log2p_fraction_x64 += bit * more as i128;
        bit >>= 1;
        precision += 1;
    }
    let log2p_fraction_x32 = log2p_fraction_x64 >> 32;
    let log2p_x32 = log2p_integer_x32 + log2p_fraction_x32;
    let log_sqrt_10001_x64 = log2p_x32 * 59543866431248i128;
    let tick_low = ((log_sqrt_10001_x64 - 184467440737095516i128) >> 64) as i32;
    let tick_high = ((log_sqrt_10001_x64 + 15793534762490258745i128) >> 64) as i32;
    if tick_low == tick_high {
        Some(tick_low)
    } else if get_sqrt_price_at_tick(tick_high)? <= sqrt_price_x64 {
        Some(tick_high)
    } else {
        Some(tick_low)
    }
}

/// price_x64 = sqrt_price^2 / Q64 (U128 result).
pub fn get_price_from_sqrt_price(sqrt_price_x64: u128, round_up: bool) -> Option<u128> {
    let s = U256::from(sqrt_price_x64);
    let mut prod = s * s;
    if round_up {
        prod += U256::from(Q64 - 1);
    }
    u256_to_u128(prod >> 64)
}

// ---------------------------------------------------------------- sqrt price math

fn next_sqrt_price_from_amount_0_rounding_up(sqrt_price_x64: u128, liquidity: u128, amount: u64, add: bool) -> Option<u128> {
    if amount == 0 {
        return Some(sqrt_price_x64);
    }
    let numerator_1 = U256::from(liquidity) << 64;
    if add {
        if let Some(product) = U256::from(amount).checked_mul(U256::from(sqrt_price_x64)) {
            if let Some(denominator) = numerator_1.checked_add(product) {
                if denominator >= numerator_1 {
                    return u256_to_u128(mul_div_ceil_u256(numerator_1, U256::from(sqrt_price_x64), denominator)?);
                }
            }
        }
        u256_to_u128(div_rounding_up_u256(numerator_1, (numerator_1 / U256::from(sqrt_price_x64)).checked_add(U256::from(amount))?))
    } else {
        let product = U256::from(amount).checked_mul(U256::from(sqrt_price_x64))?;
        let denominator = numerator_1.checked_sub(product)?;
        u256_to_u128(mul_div_ceil_u256(numerator_1, U256::from(sqrt_price_x64), denominator)?)
    }
}

fn next_sqrt_price_from_amount_1_rounding_down(sqrt_price_x64: u128, liquidity: u128, amount: u64, add: bool) -> Option<u128> {
    if amount == 0 {
        return Some(sqrt_price_x64);
    }
    if liquidity == 0 {
        return None;
    }
    if add {
        let quotient = ((amount as u128) << 64) / liquidity;
        sqrt_price_x64.checked_add(quotient)
    } else {
        let n = (amount as u128) << 64;
        let quotient = n / liquidity + u128::from(n % liquidity > 0);
        sqrt_price_x64.checked_sub(quotient)
    }
}

pub fn get_next_sqrt_price_from_input(sqrt_price_x64: u128, liquidity: u128, amount_in: u64, zero_for_one: bool) -> Option<u128> {
    if !(sqrt_price_x64 >= MIN_SQRT_PRICE_X64 && sqrt_price_x64 < MAX_SQRT_PRICE_X64) || liquidity == 0 {
        return None;
    }
    if zero_for_one {
        next_sqrt_price_from_amount_0_rounding_up(sqrt_price_x64, liquidity, amount_in, true)
    } else {
        next_sqrt_price_from_amount_1_rounding_down(sqrt_price_x64, liquidity, amount_in, true)
    }
}

pub fn get_next_sqrt_price_from_output(sqrt_price_x64: u128, liquidity: u128, amount_out: u64, zero_for_one: bool) -> Option<u128> {
    if !(sqrt_price_x64 >= MIN_SQRT_PRICE_X64 && sqrt_price_x64 < MAX_SQRT_PRICE_X64) || liquidity == 0 {
        return None;
    }
    if zero_for_one {
        next_sqrt_price_from_amount_1_rounding_down(sqrt_price_x64, liquidity, amount_out, false)
    } else {
        next_sqrt_price_from_amount_0_rounding_up(sqrt_price_x64, liquidity, amount_out, false)
    }
}

/// Outcome of `get_delta_amounts_for_swap`: the amounts, `TooBig` (program error MaxTokenOverflow, which
/// `compute_swap` treats as "target not reachable"), or another error.
#[derive(Debug, PartialEq, Eq)]
pub enum Delta {
    Ok(u64, u64),
    TooBig,
    Err,
}

pub fn get_delta_amounts_for_swap(mut a: u128, mut b: u128, liquidity: u128, zero_for_one: bool) -> Delta {
    if a > b {
        std::mem::swap(&mut a, &mut b);
    }
    if a == 0 {
        return Delta::Err;
    }
    let diff = b - a;
    let Some(amount_1_x64) = U256::from(liquidity).checked_mul(U256::from(diff)) else { return Delta::Err };
    let Some(product) = U256::from(a).checked_mul(U256::from(b)) else { return Delta::Err };
    let (ain, aout) = if zero_for_one {
        let Some(ain) = mul_pow2_div_ceil(amount_1_x64, 64, product) else { return Delta::Err };
        (ain, amount_1_x64 >> 64)
    } else {
        let Some(s) = amount_1_x64.checked_add(U256::from(u64::MAX)) else { return Delta::Err };
        let Some(aout) = mul_pow2_div_floor(amount_1_x64, 64, product) else { return Delta::Err };
        (s >> 64, aout)
    };
    let max = U256::from(u64::MAX);
    if ain > max || aout > max {
        return Delta::TooBig;
    }
    Delta::Ok(ain.low_u64(), aout.low_u64())
}

// ---------------------------------------------------------------- swap step

#[derive(Default, Debug, Clone, Copy)]
pub struct Step {
    pub sqrt_price_next_x64: u128,
    pub amount_in: u64,
    pub amount_out: u64,
    pub fee_amount: u64,
}

#[allow(clippy::too_many_arguments)]
pub fn compute_swap(cur: u128, target: u128, liquidity: u128, amount_remaining: u64, fee_rate: u32, is_base_input: bool, zero_for_one: bool, is_fee_on_input: bool) -> Option<Step> {
    let mut r = Step::default();
    let den = FEE_RATE_DENOMINATOR_VALUE as u64;
    let amount_for_price_calc = if is_base_input {
        if is_fee_on_input {
            mul_div_floor_u64(amount_remaining, (FEE_RATE_DENOMINATOR_VALUE - fee_rate) as u64, den)?
        } else {
            amount_remaining
        }
    } else if is_fee_on_input {
        amount_remaining
    } else {
        mul_div_ceil_u64(amount_remaining, den, (FEE_RATE_DENOMINATOR_VALUE - fee_rate) as u64)?
    };
    let reach = match get_delta_amounts_for_swap(target, cur, liquidity, zero_for_one) {
        Delta::Ok(ain, aout) => {
            let user_limit = if is_base_input { ain } else { aout };
            if amount_for_price_calc >= user_limit {
                Some((ain, aout))
            } else {
                None
            }
        }
        Delta::TooBig => None,
        Delta::Err => return None,
    };
    if let Some((ain, aout)) = reach {
        r.sqrt_price_next_x64 = target;
        r.amount_in = ain;
        r.amount_out = aout;
    } else {
        let next = if is_base_input {
            get_next_sqrt_price_from_input(cur, liquidity, amount_for_price_calc, zero_for_one)?
        } else {
            get_next_sqrt_price_from_output(cur, liquidity, amount_for_price_calc, zero_for_one)?
        };
        r.sqrt_price_next_x64 = next;
        match get_delta_amounts_for_swap(next, cur, liquidity, zero_for_one) {
            Delta::Ok(ain, aout) => {
                r.amount_in = ain;
                r.amount_out = aout;
            }
            _ => return None,
        }
    }
    if zero_for_one {
        if r.sqrt_price_next_x64 < target {
            return None;
        }
    } else if target < r.sqrt_price_next_x64 {
        return None;
    }
    if is_base_input {
        if is_fee_on_input {
            if r.sqrt_price_next_x64 != target {
                r.fee_amount = amount_remaining.checked_sub(r.amount_in)?;
            } else {
                r.fee_amount = mul_div_ceil_u64(r.amount_in, fee_rate as u64, (FEE_RATE_DENOMINATOR_VALUE - fee_rate) as u64)?;
            }
        } else {
            r.fee_amount = mul_div_ceil_u64(r.amount_out, fee_rate as u64, den)?;
            r.amount_out = r.amount_out.checked_sub(r.fee_amount)?;
            if r.sqrt_price_next_x64 != target {
                r.amount_in = amount_remaining;
            }
        }
    } else if is_fee_on_input {
        r.amount_out = r.amount_out.min(amount_remaining);
        r.fee_amount = mul_div_ceil_u64(r.amount_in, fee_rate as u64, (FEE_RATE_DENOMINATOR_VALUE - fee_rate) as u64)?;
    } else {
        r.fee_amount = mul_div_ceil_u64(r.amount_out, fee_rate as u64, den)?;
        let net = r.amount_out.checked_sub(r.fee_amount)?;
        if net > amount_remaining {
            r.fee_amount = r.amount_out.checked_sub(amount_remaining)?;
            r.amount_out = amount_remaining;
        } else {
            r.amount_out = net;
        }
    }
    Some(r)
}

// ---------------------------------------------------------------- ticks and limit orders

#[derive(Clone, Copy, Debug, Default)]
pub struct Tick {
    pub tick: i32,
    pub liquidity_net: i128,
    pub liquidity_gross: u128,
    pub orders_amount: u64,
    pub part_filled_orders_remaining: u64,
}

impl Tick {
    pub fn has_limit_orders(&self) -> bool {
        self.orders_amount > 0 || self.part_filled_orders_remaining > 0
    }
    pub fn has_liquidity(&self) -> bool {
        self.liquidity_gross > 0
    }
    pub fn is_initialized(&self) -> bool {
        self.has_liquidity() || self.has_limit_orders()
    }
    pub fn limit_order_unfilled_amount(&self) -> Option<u64> {
        self.orders_amount.checked_add(self.part_filled_orders_remaining)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LoMatch {
    pub amount_in: u64,
    pub amount_out: u64,
    pub amm_fee_amount: u64,
}

fn lo_output(amount_in: u64, price0: u128, zero_for_one: bool) -> Option<u128> {
    if zero_for_one {
        mul_div_floor_u128(amount_in as u128, price0, Q64)
    } else {
        mul_div_floor_u128(amount_in as u128, Q64, price0)
    }
}

fn lo_input(amount_out: u64, price0: u128, zero_for_one: bool) -> Option<u64> {
    let a = if zero_for_one { mul_div_ceil_u128(amount_out as u128, price0, Q64)? } else { mul_div_ceil_u128(amount_out as u128, Q64, price0)? };
    u64::try_from(a).ok()
}

/// `TickState::match_limit_order_with_sqrt_price`, updating the tick's order counters like the program.
pub fn match_limit_order(t: &mut Tick, swap_amount: u64, zero_for_one: bool, is_base_input: bool, fee_rate: u32, is_fee_on_input: bool, sqrt_price_x64: u128) -> Option<LoMatch> {
    let mut r = LoMatch::default();
    let total = t.limit_order_unfilled_amount()?;
    if swap_amount == 0 || total == 0 {
        return Some(r);
    }
    let den = FEE_RATE_DENOMINATOR_VALUE as u64;
    let price0 = get_price_from_sqrt_price(sqrt_price_x64, !zero_for_one)?;
    if is_base_input {
        if is_fee_on_input {
            r.amm_fee_amount = mul_div_ceil_u64(swap_amount, fee_rate as u64, den)?;
            r.amount_in = swap_amount.checked_sub(r.amm_fee_amount)?;
        } else {
            r.amount_in = swap_amount;
        }
        let matched = lo_output(r.amount_in, price0, zero_for_one)?;
        if matched > total as u128 {
            r.amount_out = total;
            r.amount_in = lo_input(total, price0, !zero_for_one)?;
            if is_fee_on_input {
                r.amm_fee_amount = mul_div_ceil_u64(r.amount_in, fee_rate as u64, (FEE_RATE_DENOMINATOR_VALUE - fee_rate) as u64)?;
            }
        } else {
            r.amount_out = matched as u64;
        }
    } else {
        let net = swap_amount.min(total);
        r.amount_out = if is_fee_on_input { net } else { mul_div_ceil_u64(net, den, (FEE_RATE_DENOMINATOR_VALUE - fee_rate) as u64)?.min(total) };
        r.amount_in = lo_input(r.amount_out, price0, !zero_for_one)?;
        if is_fee_on_input {
            r.amm_fee_amount = mul_div_ceil_u64(r.amount_in, fee_rate as u64, (FEE_RATE_DENOMINATOR_VALUE - fee_rate) as u64)?;
        }
    }
    let mut from_part = 0;
    if t.part_filled_orders_remaining > 0 {
        from_part = t.part_filled_orders_remaining.min(r.amount_out);
        t.part_filled_orders_remaining = t.part_filled_orders_remaining.saturating_sub(from_part);
    }
    let rest = r.amount_out.saturating_sub(from_part);
    if rest > 0 {
        if t.part_filled_orders_remaining != 0 || t.orders_amount < rest {
            return None;
        }
        t.part_filled_orders_remaining = t.orders_amount - rest;
        t.orders_amount = 0;
    }
    if !is_fee_on_input {
        r.amm_fee_amount = mul_div_ceil_u64(r.amount_out, fee_rate as u64, den)?;
        r.amount_out = r.amount_out.checked_sub(r.amm_fee_amount)?;
    }
    Some(r)
}

// ---------------------------------------------------------------- dynamic fee

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DynFee {
    pub filter_period: u16,
    pub decay_period: u16,
    pub reduction_factor: u16,
    pub dynamic_fee_control: u32,
    pub max_volatility_accumulator: u32,
    pub tick_spacing_index_reference: i32,
    pub volatility_reference: u32,
    pub volatility_accumulator: u32,
    pub last_update_timestamp: u64,
}

impl DynFee {
    pub fn update_volatility_accumulator(&mut self, tick_spacing_index: i32) {
        let delta = (self.tick_spacing_index_reference as i64 - tick_spacing_index as i64).unsigned_abs();
        let va = self.volatility_reference as u64 + delta * VOLATILITY_ACCUMULATOR_SCALE as u64;
        self.volatility_accumulator = va.min(self.max_volatility_accumulator as u64) as u32;
    }
    pub fn update_reference(&mut self, tick_spacing_index: i32, now: u64) {
        let since = now.saturating_sub(self.last_update_timestamp);
        if since < self.filter_period as u64 {
        } else if since < self.decay_period as u64 {
            self.tick_spacing_index_reference = tick_spacing_index;
            self.volatility_reference = (self.volatility_accumulator as u64 * self.reduction_factor as u64 / REDUCTION_FACTOR_DENOMINATOR as u64) as u32;
            self.last_update_timestamp = now;
        } else {
            self.tick_spacing_index_reference = tick_spacing_index;
            self.volatility_reference = 0;
            self.last_update_timestamp = now;
        }
    }
    pub fn fee_rate(&self, tick_spacing: u16) -> Option<u32> {
        let crossed = self.volatility_accumulator.checked_mul(tick_spacing as u32)?;
        let squared = crossed as u64 * crossed as u64;
        let den = U128::from(DYNAMIC_FEE_CONTROL_DENOMINATOR) * U128::from(VOLATILITY_ACCUMULATOR_SCALE) * U128::from(VOLATILITY_ACCUMULATOR_SCALE);
        let r = mul_div_ceil_u128(self.dynamic_fee_control as u128, squared as u128, den.low_u128())?;
        Some(if r > MAX_FEE_RATE_NUMERATOR as u128 { MAX_FEE_RATE_NUMERATOR } else { r as u32 })
    }
}

pub fn tick_spacing_index_from_tick(tick: i32, spacing: u16) -> i32 {
    let s = spacing as i32;
    if tick % s == 0 || tick >= 0 {
        tick / s
    } else {
        tick / s - 1
    }
}

// ---------------------------------------------------------------- tick arrays and bitmaps

pub fn tick_count(spacing: u16) -> i32 {
    TICK_ARRAY_SIZE * spacing as i32
}

pub fn get_array_start_index(tick: i32, spacing: u16) -> i32 {
    let n = tick_count(spacing);
    let mut start = tick / n;
    if tick < 0 && tick % n != 0 {
        start -= 1;
    }
    start * n
}

fn is_out_of_boundary(t: i32) -> bool {
    t < MIN_TICK || t > MAX_TICK
}

pub fn check_is_valid_start_index(tick_index: i32, spacing: u16) -> bool {
    if is_out_of_boundary(tick_index) {
        if tick_index > MAX_TICK {
            return false;
        }
        return tick_index == get_array_start_index(MIN_TICK, spacing);
    }
    tick_index % tick_count(spacing) == 0
}

pub fn max_tick_in_tickarray_bitmap(spacing: u16) -> i32 {
    spacing as i32 * TICK_ARRAY_SIZE * TICK_ARRAY_BITMAP_SIZE
}

fn get_bitmap_tick_boundary(start: i32, spacing: u16) -> (i32, i32) {
    let per = max_tick_in_tickarray_bitmap(spacing);
    let mut m = start.abs() / per;
    if start < 0 && start.abs() % per != 0 {
        m += 1;
    }
    let min_value = per * m;
    if start < 0 {
        (-min_value, -min_value + per)
    } else {
        (min_value, min_value + per)
    }
}

/// Pool default bitmap: is the array holding `tick_current` initialized, and its start index.
pub fn check_current_tick_array_is_initialized(bitmap: &[u64; 16], tick_current: i32, spacing: u16) -> Option<(bool, i32)> {
    if is_out_of_boundary(tick_current) {
        return None;
    }
    let mult = spacing as i32 * TICK_ARRAY_SIZE;
    let mut compressed = tick_current / mult + 512;
    if tick_current < 0 && tick_current % mult != 0 {
        compressed -= 1;
    }
    let bit_pos = compressed.abs();
    let set = U1024(*bitmap).bit(bit_pos as usize);
    Some((set, (compressed - 512) * mult))
}

pub fn next_initialized_tick_array_start_index(bitmap: &[u64; 16], last: i32, spacing: u16, zero_for_one: bool) -> Option<(bool, i32)> {
    if !check_is_valid_start_index(last, spacing) {
        return None;
    }
    let boundary = max_tick_in_tickarray_bitmap(spacing);
    let next = if zero_for_one { last - tick_count(spacing) } else { last + tick_count(spacing) };
    if next < -boundary || next >= boundary {
        return Some((false, last));
    }
    let mult = spacing as i32 * TICK_ARRAY_SIZE;
    let mut compressed = next / mult + 512;
    if next < 0 && next % mult != 0 {
        compressed -= 1;
    }
    let bit_pos = compressed.abs();
    let bm = U1024(*bitmap);
    Some(if zero_for_one {
        let off = bm << ((1024 - bit_pos - 1) as usize);
        if off.is_zero() {
            (false, -boundary)
        } else {
            let nb = off.leading_zeros() as i32;
            (true, (bit_pos - nb - 512) * mult)
        }
    } else {
        let off = bm >> (bit_pos as usize);
        if off.is_zero() {
            (false, boundary - tick_count(spacing))
        } else {
            let nb = off.trailing_zeros() as i32;
            (true, (bit_pos + nb - 512) * mult)
        }
    })
}

/// TickArrayBitmapExtension: 14 positive and 14 negative 512-bit bitmaps.
#[derive(Clone, Debug)]
pub struct Ext {
    pub positive: [[u64; 8]; 14],
    pub negative: [[u64; 8]; 14],
}

impl Ext {
    pub const LEN: usize = 8 + 32 + 64 * 14 * 2;

    pub fn parse(d: &[u8]) -> Option<Ext> {
        if d.len() != Self::LEN {
            return None;
        }
        let mut e = Ext { positive: [[0; 8]; 14], negative: [[0; 8]; 14] };
        for i in 0..14 {
            for j in 0..8 {
                e.positive[i][j] = u64::from_le_bytes(d[40 + i * 64 + j * 8..48 + i * 64 + j * 8].try_into().ok()?);
                e.negative[i][j] = u64::from_le_bytes(d[40 + 896 + i * 64 + j * 8..48 + 896 + i * 64 + j * 8].try_into().ok()?);
            }
        }
        Some(e)
    }

    fn check_extension_boundary(tick_index: i32, spacing: u16) -> Option<()> {
        let pos = max_tick_in_tickarray_bitmap(spacing);
        let neg = -pos;
        if !(MAX_TICK > pos) || !(neg > MIN_TICK) {
            return None;
        }
        if tick_index >= neg && tick_index < pos {
            return None;
        }
        Some(())
    }

    fn get_bitmap_offset(tick_index: i32, spacing: u16) -> Option<usize> {
        if !check_is_valid_start_index(tick_index, spacing) {
            return None;
        }
        Self::check_extension_boundary(tick_index, spacing)?;
        let per = max_tick_in_tickarray_bitmap(spacing);
        let mut offset = tick_index.abs() / per - 1;
        if tick_index < 0 && tick_index.abs() % per == 0 {
            offset -= 1;
        }
        usize::try_from(offset).ok().filter(|o| *o < 14)
    }

    fn get_bitmap(&self, tick_index: i32, spacing: u16) -> Option<[u64; 8]> {
        let off = Self::get_bitmap_offset(tick_index, spacing)?;
        Some(if tick_index < 0 { self.negative[off] } else { self.positive[off] })
    }

    fn tick_array_offset_in_bitmap(start: i32, spacing: u16) -> i32 {
        let m = start.abs() % max_tick_in_tickarray_bitmap(spacing);
        let mut o = m / tick_count(spacing);
        if start < 0 && m != 0 {
            o = TICK_ARRAY_BITMAP_SIZE - o;
        }
        o
    }

    pub fn check_tick_array_is_initialized(&self, start: i32, spacing: u16) -> Option<(bool, i32)> {
        let bm = self.get_bitmap(start, spacing)?;
        let off = Self::tick_array_offset_in_bitmap(start, spacing);
        Some((U512(bm).bit(off as usize), start))
    }

    pub fn next_initialized_tick_array_from_one_bitmap(&self, last: i32, spacing: u16, zero_for_one: bool) -> Option<(bool, i32)> {
        let mult = tick_count(spacing);
        let next = if zero_for_one { last - mult } else { last + mult };
        let min_start = get_array_start_index(MIN_TICK, spacing);
        let max_start = get_array_start_index(MAX_TICK, spacing);
        if next < min_start || next > max_start {
            return Some((false, next));
        }
        let bm = self.get_bitmap(next, spacing)?;
        let (lo, hi) = get_bitmap_tick_boundary(next, spacing);
        let off = Self::tick_array_offset_in_bitmap(next, spacing);
        Some(if zero_for_one {
            let o = U512(bm) << ((TICK_ARRAY_BITMAP_SIZE - 1 - off) as usize);
            if o.is_zero() {
                (false, lo)
            } else {
                (true, next - o.leading_zeros() as i32 * mult)
            }
        } else {
            let o = U512(bm) >> (off as usize);
            if o.is_zero() {
                (false, hi - mult)
            } else {
                (true, next + o.trailing_zeros() as i32 * mult)
            }
        })
    }
}

/// The pool's tick-array index: default bitmap plus the optional extension.
#[derive(Clone, Debug)]
pub struct ArrayIndex<'a> {
    pub bitmap: &'a [u64; 16],
    pub ext: Option<&'a Ext>,
    pub spacing: u16,
}

impl ArrayIndex<'_> {
    fn tick_array_start_index_range(&self) -> (i32, i32) {
        let mut max_b = max_tick_in_tickarray_bitmap(self.spacing);
        let mut min_b = -max_b;
        if max_b > MAX_TICK {
            max_b = get_array_start_index(MAX_TICK, self.spacing) + tick_count(self.spacing);
        }
        if min_b < MIN_TICK {
            min_b = get_array_start_index(MIN_TICK, self.spacing);
        }
        (min_b, max_b)
    }

    fn is_overflow_default(&self, tick: i32) -> bool {
        let (lo, hi) = self.tick_array_start_index_range();
        let s = get_array_start_index(tick, self.spacing);
        s >= hi || s < lo
    }

    pub fn next(&self, last: i32, zero_for_one: bool) -> Option<Option<i32>> {
        let mut last = get_array_start_index(last, self.spacing);
        loop {
            let (found, start) = next_initialized_tick_array_start_index(self.bitmap, last, self.spacing, zero_for_one)?;
            if found {
                return Some(Some(start));
            }
            if self.spacing >= 15 {
                return Some(None);
            }
            last = start;
            let ext = self.ext?;
            let (found, start) = ext.next_initialized_tick_array_from_one_bitmap(last, self.spacing, zero_for_one)?;
            if found {
                return Some(Some(start));
            }
            last = start;
            if last < MIN_TICK || last > MAX_TICK {
                return Some(None);
            }
        }
    }

    /// `first_tick_array_index_with_extension_info`: (current array initialized, first array to use).
    pub fn first(&self, tick_current: i32, zero_for_one: bool) -> Option<(bool, i32)> {
        let (init, start) = if self.is_overflow_default(tick_current) {
            self.ext?.check_tick_array_is_initialized(get_array_start_index(tick_current, self.spacing), self.spacing)?
        } else {
            check_current_tick_array_is_initialized(self.bitmap, tick_current, self.spacing)?
        };
        if init {
            return Some((true, start));
        }
        let n = self.next(get_array_start_index(tick_current, self.spacing), zero_for_one)??;
        Some((false, n))
    }

    /// The first `n` arrays a swap in this direction would use, in order.
    pub fn path(&self, tick_current: i32, zero_for_one: bool, n: usize) -> Vec<i32> {
        let mut out = vec![];
        let Some((_, first)) = self.first(tick_current, zero_for_one) else { return out };
        out.push(first);
        while out.len() < n {
            match self.next(*out.last().unwrap(), zero_for_one) {
                Some(Some(s)) => out.push(s),
                _ => break,
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_sqrt_roundtrip() {
        assert_eq!(get_sqrt_price_at_tick(MIN_TICK), Some(MIN_SQRT_PRICE_X64));
        assert_eq!(get_sqrt_price_at_tick(MAX_TICK), Some(MAX_SQRT_PRICE_X64));
        assert_eq!(get_sqrt_price_at_tick(0), Some(1u128 << 64));
        for t in [-400_000, -12345, -1, 0, 1, 777, 99_999, 400_000] {
            let p = get_sqrt_price_at_tick(t).unwrap();
            assert_eq!(get_tick_at_sqrt_price(p), Some(t));
            assert_eq!(get_tick_at_sqrt_price(p + 1), Some(t));
        }
    }

    #[test]
    fn swap_step_within_range() {
        // 1 token_0 into a pool at price 1 with large liquidity: output just under input minus fee
        let cur = 1u128 << 64;
        let target = get_sqrt_price_at_tick(-100).unwrap();
        let s = compute_swap(cur, target, 1u128 << 70, 1_000_000, 3000, true, true, true).unwrap();
        assert_eq!(s.amount_in + s.fee_amount, 1_000_000);
        assert!(s.amount_out < 997_000 && s.amount_out > 996_000);
    }

    #[test]
    fn spacing_index() {
        assert_eq!(tick_spacing_index_from_tick(0, 10), 0);
        assert_eq!(tick_spacing_index_from_tick(-1, 10), -1);
        assert_eq!(tick_spacing_index_from_tick(-10, 10), -1);
        assert_eq!(tick_spacing_index_from_tick(-11, 10), -2);
    }

    #[test]
    fn array_start() {
        assert_eq!(get_array_start_index(-1, 1), -60);
        assert_eq!(get_array_start_index(59, 1), 0);
        assert_eq!(get_array_start_index(-60, 1), -60);
    }
}
