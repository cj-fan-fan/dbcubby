//! Seeded randomness for test data: a small, fast generator (wyrand) and a keyed permutation
//! of `0..n` (a Feistel network with cycle walking), so unique values can be drawn in a random
//! looking order without remembering the ones already used.

/// SplitMix64's finalizer: a bijection on `u64` that mixes every bit.
pub fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Stable 64-bit hash of text (FNV-1a, then mixed): seeds per table and column.
pub fn hash_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    mix(h)
}

/// wyrand: one multiply per number, good enough statistically for test data.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(mix(seed ^ 0x9e37_79b9_7f4a_7c15))
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0xa076_1d64_78bd_642f);
        let t = u128::from(self.0) * u128::from(self.0 ^ 0xe703_7ed1_a0b4_28db);
        ((t >> 64) as u64) ^ (t as u64)
    }

    /// Uniform in `0..n` (`n > 0`), without modulo bias worth caring about (Lemire).
    pub fn below(&mut self, n: u64) -> u64 {
        if n <= 1 {
            return 0;
        }
        ((u128::from(self.next_u64()) * u128::from(n)) >> 64) as u64
    }

    /// Uniform in `lo..=hi` for any i64 bounds.
    pub fn range_i64(&mut self, lo: i64, hi: i64) -> i64 {
        if hi <= lo {
            return lo;
        }
        let span = (hi as i128 - lo as i128 + 1) as u128;
        if span > u128::from(u64::MAX) {
            return self.next_u64() as i64;
        }
        (lo as i128 + self.below(span as u64) as i128) as i64
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }

    /// True with probability `p`.
    pub fn chance(&mut self, p: f64) -> bool {
        p > 0.0 && (p >= 1.0 || self.unit() < p)
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

/// A keyed permutation of `0..n`: every index maps to a different value below `n`.
#[derive(Debug, Clone)]
pub struct Perm {
    n: u64,
    half_bits: u32,
    mask: u64,
    keys: [u64; 4],
}

impl Perm {
    pub fn new(n: u64, key: u64) -> Self {
        let bits = (64 - n.saturating_sub(1).leading_zeros()).max(2);
        let half_bits = bits.div_ceil(2);
        let mut k = key;
        let keys = std::array::from_fn(|_| {
            k = mix(k.wrapping_add(0x9e37_79b9_7f4a_7c15));
            k
        });
        Perm {
            n,
            half_bits,
            mask: (1u64 << half_bits) - 1,
            keys,
        }
    }

    fn round(&self, x: u64) -> u64 {
        let (mut l, mut r) = (x >> self.half_bits, x & self.mask);
        for k in self.keys {
            let f = mix(r ^ k) & self.mask;
            (l, r) = (r, l ^ f);
        }
        (l << self.half_bits) | r
    }

    /// The `i`-th value (`i < n`). Cycle walking keeps it below `n`; the domain is at most
    /// four times `n`, so this takes a few rounds on average.
    pub fn at(&self, i: u64) -> u64 {
        debug_assert!(i < self.n);
        let mut x = self.round(i);
        while x >= self.n {
            x = self.round(x);
        }
        x
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_seed_same_numbers() {
        let mut a = Rng::new(42);
        let mut b = Rng::new(42);
        let mut c = Rng::new(43);
        let xs: Vec<u64> = (0..5).map(|_| a.next_u64()).collect();
        let ys: Vec<u64> = (0..5).map(|_| b.next_u64()).collect();
        let zs: Vec<u64> = (0..5).map(|_| c.next_u64()).collect();
        assert_eq!(xs, ys);
        assert_ne!(xs, zs);
    }

    #[test]
    fn ranges_stay_inside() {
        let mut r = Rng::new(1);
        for _ in 0..10_000 {
            let v = r.range_i64(-3, 3);
            assert!((-3..=3).contains(&v));
            assert!(r.unit() < 1.0);
        }
        assert_eq!(r.range_i64(5, 5), 5);
        // Full i64 span does not overflow.
        let _ = r.range_i64(i64::MIN, i64::MAX);
    }

    #[test]
    fn permutations_are_bijections() {
        for n in [1u64, 2, 3, 7, 100, 1000, 4097] {
            let p = Perm::new(n, 99);
            let mut seen = vec![false; n as usize];
            for i in 0..n {
                let v = p.at(i);
                assert!(v < n);
                assert!(!seen[v as usize], "n={n} repeats {v}");
                seen[v as usize] = true;
            }
        }
        // Looks shuffled, and another key gives another order.
        let a: Vec<u64> = (0..20).map(|i| Perm::new(1000, 1).at(i)).collect();
        let b: Vec<u64> = (0..20).map(|i| Perm::new(1000, 2).at(i)).collect();
        assert_ne!(a, (0..20).collect::<Vec<_>>());
        assert_ne!(a, b);
        // Huge domains work.
        let p = Perm::new(u64::MAX, 5);
        assert!(p.at(12345) < u64::MAX);
    }
}
