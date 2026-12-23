//! Deterministic xorshift64 for randomized unit tests under `src/` (the
//! `proptest` macros are outside the qualified subset, so in-crate tests
//! draw their random cases from this; `tests/` may use proptest).

pub(crate) struct Rng(u64);

/// How many random cases a test runs: `quick` of them, so that `cargo
/// test` stays short, or `full` under `DB_CORE_FULL_TESTS` (`make
/// test-full`, weekly in CI).
pub(crate) fn cases(quick: u64, full: u64) -> u64 {
    if std::env::var_os("DB_CORE_FULL_TESTS").is_some() {
        full
    } else {
        quick
    }
}

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        // Odd (never zero), and different for every seed below 2^63.
        Rng(seed << 1 | 1)
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// In `0..n` (`n > 0`).
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}
