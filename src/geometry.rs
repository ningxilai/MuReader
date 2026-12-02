// SPDX-License-Identifier: AGPL-3.0-only
//! Shared proportions used by more than one module.

/// The golden ratio's conjugate, `1 / φ = 0.6180339887...`, truncated.
///
/// Kept at three decimals so every surface shares one value rather than each
/// spelling it out. Layout ratios that want the golden section use this
/// directly; the document engine also derives its line-rhythm guard from it.
pub const GOLDEN_RATIO_CONJUGATE: f32 = 0.618;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stays_the_truncated_conjugate() {
        let exact = (5.0_f32.sqrt() - 1.0) / 2.0;
        let truncated = (exact * 1000.0).trunc() / 1000.0;
        assert_eq!(GOLDEN_RATIO_CONJUGATE, truncated);
    }
}
