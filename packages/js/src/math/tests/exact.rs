//! The functions of `Math` to far more digits than a double has, from their definitions: what
//! decides how far a result is off, as no math library does.

use std::cmp::Ordering;

use crate::bigint::BigInt;

/// Bits of π besides the others, for turns to be exact also in the largest number.
const TURNS: usize = 1100;
/// Halvings of an argument before its series, which then needs few terms.
const HALVINGS: usize = 24;

fn over(a: &BigInt, count: i64) -> BigInt {
    a.divrem(&BigInt::from_i64(count)).unwrap().0
}

/// Numbers here are whole multiples of `2^-bits`.
pub struct Exact {
    bits: usize,
    pi: BigInt,
    /// With [`TURNS`] more bits.
    long_pi: BigInt,
    ln_2: BigInt,
}

impl Exact {
    /// `bits` have to be enough for each input to be exact, and for all digits that count of what
    /// comes out.
    pub fn new(bits: usize) -> Self {
        let without = |bits| Self {
            bits,
            pi: BigInt::zero(),
            long_pi: BigInt::zero(),
            ln_2: BigInt::zero(),
        };
        // Machin's formula.
        let long = without(bits + TURNS);
        let part = |n| long.odd_powers(&over(&long.whole(1), n), true);
        let long_pi = part(5).shl(2).sub(&part(239)).shl(2);
        let exact = without(bits);
        // ln 2 = 2 artanh(1/3)
        let ln_2 = exact.odd_powers(&over(&exact.whole(1), 3), false).shl(1);
        Self {
            pi: long_pi.shr_floor(TURNS),
            long_pi,
            ln_2,
            ..exact
        }
    }

    fn whole(&self, value: i64) -> BigInt {
        BigInt::from_i64(value).shl(self.bits)
    }

    /// `value` as it is.
    pub fn exactly(&self, value: f64) -> BigInt {
        assert!(value.is_finite());
        let bits = value.to_bits();
        let exponent = usize::try_from(bits >> 52 & 0x7ff).unwrap();
        let fraction = bits & (u64::MAX >> 12);
        let digits = if exponent == 0 {
            fraction
        } else {
            fraction | 1 << 52
        };
        // The last digit counts `2^(exponent - 1075)`.
        let digits = BigInt::from_u64(digits).shl(self.bits + exponent.max(1));
        let number = digits.shr_floor(1075);
        assert_eq!(number.shl(1075), digits);
        if value.is_sign_negative() {
            number.neg()
        } else {
            number
        }
    }

    fn mul(&self, a: &BigInt, b: &BigInt) -> BigInt {
        a.mul(b).shr_floor(self.bits)
    }

    fn div(&self, a: &BigInt, b: &BigInt) -> BigInt {
        a.shl(self.bits).divrem(b).unwrap().0
    }

    fn sqrt(&self, a: &BigInt) -> BigInt {
        let square = a.shl(self.bits);
        if square.is_zero() {
            return square;
        }
        // Newton's steps, which only fall from a start above the root.
        let mut root = BigInt::from_i64(1).shl(square.bit_len() / 2 + 1);
        loop {
            let next = root.add(&square.divrem(&root).unwrap().0).shr_floor(1);
            if next.cmp_big(&root) != Ordering::Less {
                return root;
            }
            root = next;
        }
    }

    /// The sum of `x^n / n!` over every second `n` from `first`, with signs that change.
    fn waves(&self, x: &BigInt, first: i64) -> BigInt {
        let square = self.mul(x, x).neg();
        let mut term = if first == 0 { self.whole(1) } else { x.clone() };
        let mut sum = term.clone();
        let mut n = first;
        while term.bit_len() > 1 {
            n += 2;
            term = over(&self.mul(&term, &square), n * (n - 1));
            sum = sum.add(&term);
        }
        sum
    }

    /// The sum of `±x^n / n` over the odd `n`.
    fn odd_powers(&self, x: &BigInt, is_alternating: bool) -> BigInt {
        let square = self.mul(x, x);
        let square = if is_alternating { square.neg() } else { square };
        let mut power = x.clone();
        let mut sum = x.clone();
        let mut n = 1;
        while power.bit_len() > 1 {
            n += 2;
            power = self.mul(&power, &square);
            sum = sum.add(&over(&power, n));
        }
        sum
    }

    fn within_a_turn(&self, x: &BigInt) -> BigInt {
        let turn = self.long_pi.shl(1);
        x.shl(TURNS).divrem(&turn).unwrap().1.shr_floor(TURNS)
    }

    pub fn sin(&self, x: &BigInt) -> BigInt {
        self.waves(&self.within_a_turn(x), 1)
    }

    pub fn cos(&self, x: &BigInt) -> BigInt {
        self.waves(&self.within_a_turn(x), 0)
    }

    pub fn tan(&self, x: &BigInt) -> BigInt {
        self.div(&self.sin(x), &self.cos(x))
    }

    pub fn atan(&self, x: &BigInt) -> BigInt {
        let mut x = x.clone();
        for _ in 0..HALVINGS {
            let root = self.sqrt(&self.whole(1).add(&self.mul(&x, &x)));
            x = self.div(&x, &self.whole(1).add(&root));
        }
        self.odd_powers(&x, true).shl(HALVINGS)
    }

    pub fn asin(&self, x: &BigInt) -> BigInt {
        // atan(x / (1 + √(1 - x²))) is half of it.
        let root = self.sqrt(&self.whole(1).sub(&self.mul(x, x)));
        self.atan(&self.div(x, &self.whole(1).add(&root))).shl(1)
    }

    pub fn acos(&self, x: &BigInt) -> BigInt {
        self.pi.shr_floor(1).sub(&self.asin(x))
    }

    /// The angle of a point.
    pub fn atan2(&self, y: &BigInt, x: &BigInt) -> BigInt {
        let angle = self.atan(&self.div(y, x));
        match (x.is_negative(), y.is_negative()) {
            (false, _) => angle,
            (true, false) => angle.add(&self.pi),
            (true, true) => angle.sub(&self.pi),
        }
    }

    pub fn exp(&self, x: &BigInt) -> BigInt {
        let (twos, rest) = x.divrem(&self.ln_2).unwrap();
        // e^x - 1 of a small part, which doubles as (e^x - 1)(e^x + 1).
        let part = rest.shr_floor(HALVINGS);
        let (mut term, mut sum, mut n) = (part.clone(), part.clone(), 1);
        while term.bit_len() > 1 {
            n += 1;
            term = over(&self.mul(&term, &part), n);
            sum = sum.add(&term);
        }
        for _ in 0..HALVINGS {
            sum = self.mul(&sum, &sum).add(&sum.shl(1));
        }
        let power = sum.add(&self.whole(1));
        let twos = twos.to_i64_wrapping();
        let count = usize::try_from(twos.unsigned_abs()).unwrap();
        if twos < 0 {
            power.shr_floor(count)
        } else {
            power.shl(count)
        }
    }

    pub fn exp_m1(&self, x: &BigInt) -> BigInt {
        self.exp(x).sub(&self.whole(1))
    }

    pub fn ln(&self, x: &BigInt) -> BigInt {
        // x = part · 2^twos with 1 <= part < 2
        let length = x.bit_len();
        let twos = i64::try_from(length).unwrap() - i64::try_from(self.bits).unwrap() - 1;
        let part = if length > self.bits {
            x.shr_floor(length - self.bits - 1)
        } else {
            x.shl(self.bits + 1 - length)
        };
        // ln part = 2 artanh((part - 1) / (part + 1))
        let ratio = self.div(&part.sub(&self.whole(1)), &part.add(&self.whole(1)));
        let twos = self.ln_2.mul(&BigInt::from_i64(twos));
        self.odd_powers(&ratio, false).shl(1).add(&twos)
    }

    pub fn ln_1p(&self, x: &BigInt) -> BigInt {
        self.ln(&self.whole(1).add(x))
    }

    pub fn log2(&self, x: &BigInt) -> BigInt {
        self.div(&self.ln(x), &self.ln_2)
    }

    pub fn log10(&self, x: &BigInt) -> BigInt {
        self.div(&self.ln(x), &self.ln(&self.whole(10)))
    }

    pub fn sinh(&self, x: &BigInt) -> BigInt {
        self.exp(x).sub(&self.exp(&x.neg())).shr_floor(1)
    }

    pub fn cosh(&self, x: &BigInt) -> BigInt {
        self.exp(x).add(&self.exp(&x.neg())).shr_floor(1)
    }

    pub fn tanh(&self, x: &BigInt) -> BigInt {
        self.div(&self.sinh(x), &self.cosh(x))
    }

    pub fn asinh(&self, x: &BigInt) -> BigInt {
        let size = x.abs();
        let root = self.sqrt(&self.mul(&size, &size).add(&self.whole(1)));
        let result = self.ln(&size.add(&root));
        if x.is_negative() {
            result.neg()
        } else {
            result
        }
    }

    pub fn acosh(&self, x: &BigInt) -> BigInt {
        self.ln(&x.add(&self.sqrt(&self.mul(x, x).sub(&self.whole(1)))))
    }

    pub fn atanh(&self, x: &BigInt) -> BigInt {
        let ratio = self.div(&self.whole(1).add(x), &self.whole(1).sub(x));
        self.ln(&ratio).shr_floor(1)
    }

    pub fn cbrt(&self, x: &BigInt) -> BigInt {
        let root = self.exp(&over(&self.ln(&x.abs()), 3));
        if x.is_negative() { root.neg() } else { root }
    }

    pub fn hypot(&self, x: &BigInt, y: &BigInt) -> BigInt {
        self.sqrt(&self.mul(x, x).add(&self.mul(y, y)))
    }

    pub fn pow(&self, x: &BigInt, y: &BigInt) -> BigInt {
        self.exp(&self.mul(&self.ln(x), y))
    }

    /// How far `found` is from `exact`, in units in the last place that a double has there.
    pub fn ulps_off(&self, found: f64, exact: &BigInt) -> f64 {
        /// Below a unit, for the result.
        const PARTS: usize = 20;
        if !found.is_finite() {
            return f64::INFINITY;
        }
        // The last digit of the smallest numbers.
        let smallest = self.bits.saturating_sub(1074);
        let distance = self.exactly(found).sub(exact).abs();
        let unit = (exact.bit_len().max(1) - 1)
            .saturating_sub(52)
            .max(smallest);
        let parts = distance.shl(PARTS).shr_floor(unit).to_f64();
        parts / f64::from(1 << PARTS)
    }
}

/// Digits that are in every table.
#[test]
fn it_is_exact() {
    let exact = Exact::new(1200);
    let digits = |number: &BigInt| {
        let scale = BigInt::from_i64(10).pow(40);
        number.mul(&scale).shr_floor(exact.bits).to_string_radix(10)
    };
    let one = exact.whole(1);
    for (number, expected) in [
        (&exact.pi, "31415926535897932384626433832795028841971"),
        (&exact.ln_2, "6931471805599453094172321214581765680755"),
        (
            &exact.exp(&one),
            "27182818284590452353602874713526624977572",
        ),
        (&exact.sin(&one), "8414709848078965066525023216302989996225"),
        (&exact.cos(&one), "5403023058681397174009366074429766037323"),
        (
            &exact.atan(&one),
            "7853981633974483096156608458198757210492",
        ),
        (
            &exact.asin(&one),
            "15707963267948966192313216916397514420985",
        ),
        (
            &exact.ln(&exact.whole(10)),
            "23025850929940456840179914546843642076011",
        ),
    ] {
        assert_eq!(digits(number), expected);
    }
    // What is computed one way and back.
    let x = exact.exactly(0.7);
    let is_near = |found: &BigInt, x: &BigInt| found.sub(x).bit_len() < exact.bits / 2;
    assert!(is_near(&exact.tan(&exact.atan(&x)), &x));
    assert!(is_near(&exact.cos(&exact.acos(&x)), &x));
    assert!(is_near(&exact.ln_1p(&exact.exp_m1(&x)), &x));
    assert!(is_near(&exact.sinh(&exact.asinh(&x)), &x));
    assert!(is_near(&exact.acosh(&exact.cosh(&x)), &x));
    assert!(is_near(&exact.tanh(&exact.atanh(&x)), &x));
    let root = exact.cbrt(&x.neg());
    assert!(is_near(
        &exact.mul(&exact.mul(&root, &root), &root),
        &x.neg()
    ));
    assert!(is_near(
        &exact.pow(&exact.whole(3), &exact.whole(5)),
        &exact.whole(243)
    ));
    assert!(is_near(
        &exact.hypot(&exact.whole(3), &exact.whole(4)),
        &exact.whole(5)
    ));
    let (one, half_turn) = (exact.whole(1), exact.pi.clone());
    assert!(is_near(
        &exact.atan2(&one, &exact.whole(-1)),
        &over(&half_turn.mul(&BigInt::from_i64(3)), 4)
    ));
    assert_eq!(exact.ulps_off(1.0, &one), 0.0);
    assert_eq!(exact.ulps_off(1.0 + f64::EPSILON, &one), 1.0);
}
