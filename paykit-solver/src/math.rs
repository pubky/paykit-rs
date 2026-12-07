//! Exact `a * b / c` on `u128` amounts scaled by 10^18, through a 256-bit product, so a
//! conversion or a premium never overflows silently (solver-modes Section 2.1).

const LOW: u128 = u64::MAX as u128;

/// The 256-bit product of `a` and `b`, as its high and low 128 bits.
fn mul_wide(a: u128, b: u128) -> (u128, u128) {
    let (a1, a0) = (a >> 64, a & LOW);
    let (b1, b0) = (b >> 64, b & LOW);
    let (p00, p01, p10, p11) = (a0 * b0, a0 * b1, a1 * b0, a1 * b1);
    // At most three 64-bit values: fits in 66 bits.
    let mid = (p00 >> 64) + (p01 & LOW) + (p10 & LOW);
    let lo = (p00 & LOW) | (mid << 64);
    let hi = p11 + (p01 >> 64) + (p10 >> 64) + (mid >> 64);
    (hi, lo)
}

/// `a * b / c`, rounded up when `up` and down otherwise; `None` when `c` is zero or the
/// quotient does not fit in a `u128`.
pub(crate) fn mul_div(a: u128, b: u128, c: u128, up: bool) -> Option<u128> {
    if c == 0 {
        return None;
    }
    let (hi, lo) = mul_wide(a, b);
    if hi >= c {
        return None;
    }
    // Long division, one bit of `lo` at a time. `rem < c` holds before each shift, so the
    // shifted value is below `2c`; when it carries out of 128 bits it is above `c`, and the
    // wrapping subtraction gives the exact remainder.
    let mut rem = hi;
    let mut quotient: u128 = 0;
    for bit in (0..128).rev() {
        let carry = rem >> 127;
        rem = (rem << 1) | ((lo >> bit) & 1);
        quotient <<= 1;
        if carry == 1 || rem >= c {
            rem = rem.wrapping_sub(c);
            quotient |= 1;
        }
    }
    if up && rem != 0 {
        quotient.checked_add(1)
    } else {
        Some(quotient)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use num_bigint::BigUint;
    use proptest::prelude::*;

    fn reference(a: u128, b: u128, c: u128, up: bool) -> Option<u128> {
        if c == 0 {
            return None;
        }
        let (a, b, c) = (BigUint::from(a), BigUint::from(b), BigUint::from(c));
        let product = a * b;
        let mut quotient = &product / &c;
        if up && (&product % &c) != BigUint::from(0u8) {
            quotient += 1u8;
        }
        u128::try_from(quotient).ok()
    }

    #[test]
    fn test_mul_div_examples() {
        assert_eq!(mul_div(7, 3, 2, false), Some(10));
        assert_eq!(mul_div(7, 3, 2, true), Some(11));
        assert_eq!(
            mul_div(u128::MAX, u128::MAX, u128::MAX, false),
            Some(u128::MAX)
        );
        assert_eq!(mul_div(u128::MAX, 2, 1, false), None);
        assert_eq!(mul_div(1, 1, 0, false), None);
    }

    proptest! {
        #[test]
        fn test_mul_div_matches_big_integers(
            a in any::<u128>(),
            b in any::<u128>(),
            c in any::<u128>(),
            up in any::<bool>(),
        ) {
            prop_assert_eq!(mul_div(a, b, c, up), reference(a, b, c, up));
        }

        #[test]
        fn test_mul_div_matches_big_integers_on_amounts(
            a in 0u128..(1u128 << 100),
            b in 1u128..(1u128 << 64),
            c in 1u128..(1u128 << 80),
            up in any::<bool>(),
        ) {
            prop_assert_eq!(mul_div(a, b, c, up), reference(a, b, c, up));
        }
    }
}
