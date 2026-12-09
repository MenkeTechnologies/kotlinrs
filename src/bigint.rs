//! `java.math.BigInteger` — the arithmetic the host's boxed big integer runs.
//!
//! Ported from JDK 21's `java/math/BigInteger.java` where the JDK's answer is a
//! choice rather than plain arithmetic: the string constructor's grouping and
//! fault wording, `hashCode` over the big-endian magnitude words, `bitLength`/
//! `bitCount` over the two's-complement form, the `mod`/`modPow`/`modInverse`
//! modulus rules, and every `ArithmeticException` message. The arithmetic
//! itself is `num-bigint`'s, whose `/` and `%` truncate toward zero as
//! `divide`/`remainder` do and whose bitwise operators and `>>` follow two's
//! complement as `and`/`or`/`xor`/`not`/`shiftRight` do.

use num_bigint::{BigInt, Sign};
use num_integer::Integer;
use num_traits::{One, Signed, ToPrimitive, Zero};

/// `Character.MIN_RADIX..=Character.MAX_RADIX`.
const RADIX: std::ops::RangeInclusive<i64> = 2..=36;

/// `BigInteger.digitsPerInt`: how many digits of each radix fit in a
/// non-negative `int` — the width of the groups the string constructor hands to
/// `Integer.parseInt`, which is what decides the text a fault quotes.
const DIGITS_PER_INT: [usize; 37] = [
    0, 0, 30, 19, 15, 13, 11, 11, 10, 9, 9, 8, 8, 8, 8, 7, 7, 7, 7, 7, 7, 7, 6, 6, 6, 6, 6, 6, 6, 6,
    6, 6, 6, 6, 6, 6, 5,
];

/// What a member answers, for the host to box.
pub enum Out {
    Big(BigInt),
    Int(i64),
    Long(i64),
    Double(f64),
    Bool(bool),
    Str(String),
    /// `divideAndRemainder`: a two-element `Array<BigInteger>`.
    Pair(BigInt, BigInt),
}

/// One argument of a member call: another `BigInteger`, or an `Int`/`Long`.
pub enum Arg {
    Big(BigInt),
    Int(i64),
}

fn arith(msg: &str) -> String {
    format!("java.lang.ArithmeticException: {msg}")
}

fn nfe(msg: &str) -> String {
    format!("java.lang.NumberFormatException: {msg}")
}

/// `new BigInteger(val, radix)`.
pub fn parse(val: &str, radix: i64) -> Result<BigInt, String> {
    if !RADIX.contains(&radix) {
        return Err(nfe("Radix out of range"));
    }
    let chars: Vec<char> = val.chars().collect();
    let len = chars.len();
    if len == 0 {
        return Err(nfe("Zero length BigInteger"));
    }
    // At most one leading sign.
    let minus = chars.iter().rposition(|&c| c == '-');
    let plus = chars.iter().rposition(|&c| c == '+');
    let (negative, mut cursor) = match (minus, plus) {
        (Some(0), None) => (true, 1),
        (Some(_), _) => return Err(nfe("Illegal embedded sign character")),
        (None, Some(0)) => (false, 1),
        (None, Some(_)) => return Err(nfe("Illegal embedded sign character")),
        (None, None) => (false, 0),
    };
    if cursor == len {
        return Err(nfe("Zero length BigInteger"));
    }
    let radix = radix as u32;
    let digit = |c: char| crate::unicode_jdk::digit(c, radix);
    while cursor < len && digit(chars[cursor]) == Some(0) {
        cursor += 1;
    }
    if cursor == len {
        return Ok(BigInt::zero());
    }
    // The digits go to `Integer.parseInt` a group at a time, the first group
    // short, and a bad digit faults quoting only its own group.
    let per = DIGITS_PER_INT[radix as usize];
    let first = match (len - cursor) % per {
        0 => per,
        n => n,
    };
    let mut mag = BigInt::zero();
    let mut at = cursor;
    let mut width = first;
    while at < len {
        let group = &chars[at..at + width];
        let mut g: u64 = 0;
        for &c in group {
            match digit(c) {
                Some(d) => g = g * u64::from(radix) + u64::from(d),
                None => {
                    let text: String = group.iter().collect();
                    let under = if radix == 10 {
                        String::new()
                    } else {
                        format!(" under radix {radix}")
                    };
                    return Err(nfe(&format!("For input string: \"{text}\"{under}")));
                }
            }
        }
        mag = mag * BigInt::from(radix).pow(width as u32) + BigInt::from(g);
        at += width;
        width = per;
    }
    Ok(if negative { -mag } else { mag })
}

/// `BigInteger.toString(radix)`: lowercase digits, a radix outside `2..=36`
/// read as 10.
pub fn to_string_radix(v: &BigInt, radix: i64) -> String {
    let radix = if RADIX.contains(&radix) { radix as u32 } else { 10 };
    v.to_str_radix(radix)
}

/// `BigInteger.hashCode()`: `31 * h + word` over the big-endian magnitude
/// words, times the signum.
pub fn hash(v: &BigInt) -> i32 {
    let (sign, words) = v.to_u32_digits();
    let mut h: i32 = 0;
    for w in words.iter().rev() {
        h = h.wrapping_mul(31).wrapping_add(*w as i32);
    }
    match sign {
        Sign::Minus => h.wrapping_neg(),
        Sign::NoSign => 0,
        Sign::Plus => h,
    }
}

/// The low 64 bits of the two's-complement form: `longValue()`.
pub fn low_long(v: &BigInt) -> i64 {
    let mask = BigInt::from(u64::MAX);
    (v & mask).to_u64().unwrap_or(0) as i64
}

/// `bitLength()`: the two's-complement width without the sign bit.
fn bit_length(v: &BigInt) -> u64 {
    if v.is_negative() {
        (-v - BigInt::one()).magnitude().bits()
    } else {
        v.magnitude().bits()
    }
}

/// `bitCount()`: the bits that differ from the sign bit.
fn bit_count(v: &BigInt) -> u64 {
    let m = if v.is_negative() {
        -v - BigInt::one()
    } else {
        v.clone()
    };
    m.magnitude()
        .to_u32_digits()
        .iter()
        .map(|w| u64::from(w.count_ones()))
        .sum()
}

/// `mod(m)`: never negative, and refused for a modulus that is not positive.
fn modulo(v: &BigInt, m: &BigInt) -> Result<BigInt, String> {
    if !m.is_positive() {
        return Err(arith("BigInteger: modulus not positive"));
    }
    Ok(v.mod_floor(m))
}

/// `modInverse(m)`.
fn mod_inverse(v: &BigInt, m: &BigInt) -> Result<BigInt, String> {
    if !m.is_positive() {
        return Err(arith("BigInteger: modulus not positive"));
    }
    if m.is_one() {
        return Ok(BigInt::zero());
    }
    let a = v.mod_floor(m);
    let e = a.extended_gcd(m);
    if !e.gcd.is_one() {
        return Err(arith("BigInteger not invertible."));
    }
    Ok(e.x.mod_floor(m))
}

/// `modPow(exponent, m)`; a negative exponent inverts the result.
fn mod_pow(v: &BigInt, e: &BigInt, m: &BigInt) -> Result<BigInt, String> {
    if !m.is_positive() {
        return Err(arith("BigInteger: modulus not positive"));
    }
    if m.is_one() {
        return Ok(BigInt::zero());
    }
    let base = v.mod_floor(m);
    let r = base.modpow(&e.abs(), m);
    if e.is_negative() {
        mod_inverse(&r, m)
    } else {
        Ok(r)
    }
}

/// `pow(exponent)`.
fn pow(v: &BigInt, e: i64) -> Result<BigInt, String> {
    if e < 0 {
        return Err(arith("Negative exponent"));
    }
    let e = u32::try_from(e).map_err(|_| arith("BigInteger would overflow supported range"))?;
    Ok(num_traits::Pow::pow(v, e))
}

/// A shift distance: `shiftLeft(n)` with a negative `n` shifts right.
fn shift(v: &BigInt, n: i64) -> BigInt {
    if n >= 0 {
        v << (n as u64)
    } else {
        v >> n.unsigned_abs()
    }
}

/// `isProbablePrime(certainty)`: `true` for a certainty of zero or less, and
/// otherwise Miller–Rabin over the first prime bases — exact below 3.3·10²⁴,
/// and wrong above it only where the JDK's own randomized test would be.
fn probable_prime(v: &BigInt, certainty: i64) -> bool {
    if certainty <= 0 {
        return true;
    }
    let n = v.abs();
    let two = BigInt::from(2);
    if n < two {
        return false;
    }
    const BASES: [u32; 20] = [
        2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71,
    ];
    for p in BASES {
        let p = BigInt::from(p);
        if n == p {
            return true;
        }
        if n.is_multiple_of(&p) {
            return false;
        }
    }
    let n1 = &n - BigInt::one();
    let s = n1.trailing_zeros().unwrap_or(0);
    let d = &n1 >> s;
    'bases: for a in BASES {
        let mut x = BigInt::from(a).modpow(&d, &n);
        if x.is_one() || x == n1 {
            continue;
        }
        for _ in 1..s {
            x = x.modpow(&two, &n);
            if x == n1 {
                continue 'bases;
            }
        }
        return false;
    }
    true
}

/// A `BigInteger` member, or the Kotlin extension operator of the same
/// meaning. `None` when `name` is not one with these arguments.
pub fn method(v: &BigInt, name: &str, args: &[Arg]) -> Option<Result<Out, String>> {
    let big = |i: usize| match args.get(i) {
        Some(Arg::Big(b)) => Some(b),
        _ => None,
    };
    let int = |i: usize| match args.get(i) {
        Some(Arg::Int(n)) => Some(*n),
        _ => None,
    };
    let ok = |b: BigInt| Some(Ok(Out::Big(b)));
    Some(match (name, args.len()) {
        ("add" | "plus", 1) => return ok(v + big(0)?),
        ("subtract" | "minus", 1) => return ok(v - big(0)?),
        ("multiply" | "times", 1) => return ok(v * big(0)?),
        ("divide" | "div", 1) => {
            let d = big(0)?;
            if d.is_zero() {
                Err(arith("BigInteger divide by zero"))
            } else {
                Ok(Out::Big(v / d))
            }
        }
        ("remainder" | "rem", 1) => {
            let d = big(0)?;
            if d.is_zero() {
                Err(arith("BigInteger divide by zero"))
            } else {
                Ok(Out::Big(v % d))
            }
        }
        ("divideAndRemainder", 1) => {
            let d = big(0)?;
            if d.is_zero() {
                Err(arith("BigInteger divide by zero"))
            } else {
                Ok(Out::Pair(v / d, v % d))
            }
        }
        ("mod", 1) => modulo(v, big(0)?).map(Out::Big),
        ("modInverse", 1) => mod_inverse(v, big(0)?).map(Out::Big),
        ("modPow", 2) => mod_pow(v, big(0)?, big(1)?).map(Out::Big),
        ("pow", 1) => pow(v, int(0)?).map(Out::Big),
        ("gcd", 1) => return ok(v.gcd(big(0)?)),
        ("min", 1) => return ok(v.min(big(0)?).clone()),
        ("max", 1) => return ok(v.max(big(0)?).clone()),
        ("negate" | "unaryMinus", 0) => return ok(-v),
        ("unaryPlus", 0) => return ok(v.clone()),
        ("inc", 0) => return ok(v + BigInt::one()),
        ("dec", 0) => return ok(v - BigInt::one()),
        ("abs", 0) => return ok(v.abs()),
        ("not" | "inv", 0) => return ok(!v),
        ("and", 1) => return ok(v & big(0)?),
        ("or", 1) => return ok(v | big(0)?),
        ("xor", 1) => return ok(v ^ big(0)?),
        ("andNot", 1) => return ok(v & !big(0)?),
        ("shiftLeft" | "shl", 1) => return ok(shift(v, int(0)?)),
        ("shiftRight" | "shr", 1) => return ok(shift(v, -int(0)?)),
        ("testBit", 1) => {
            let n = int(0)?;
            if n < 0 {
                Err(arith("Negative bit address"))
            } else {
                Ok(Out::Bool(v.bit(n as u64)))
            }
        }
        ("sqrt", 0) => {
            if v.is_negative() {
                Err(arith("Negative BigInteger"))
            } else {
                Ok(Out::Big(v.sqrt()))
            }
        }
        ("signum", 0) => Ok(Out::Int(match v.sign() {
            Sign::Minus => -1,
            Sign::NoSign => 0,
            Sign::Plus => 1,
        })),
        ("bitLength", 0) => Ok(Out::Int(bit_length(v) as i64)),
        ("bitCount", 0) => Ok(Out::Int(bit_count(v) as i64)),
        ("getLowestSetBit", 0) => Ok(Out::Int(v.trailing_zeros().map_or(-1, |n| n as i64))),
        ("isProbablePrime", 1) => Ok(Out::Bool(probable_prime(v, int(0)?))),
        ("compareTo", 1) => Ok(Out::Int(match v.cmp(big(0)?) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        })),
        ("hashCode", 0) => Ok(Out::Int(i64::from(hash(v)))),
        ("toString", 0) => Ok(Out::Str(v.to_string())),
        ("toString", 1) => Ok(Out::Str(to_string_radix(v, int(0)?))),
        ("toInt" | "intValue", 0) => Ok(Out::Int(i64::from(low_long(v) as i32))),
        ("toLong" | "longValue", 0) => Ok(Out::Long(low_long(v))),
        ("toShort" | "shortValue", 0) => Ok(Out::Int(i64::from(low_long(v) as i16))),
        ("toByte" | "byteValue", 0) => Ok(Out::Int(i64::from(low_long(v) as i8))),
        ("toDouble" | "doubleValue", 0) => Ok(Out::Double(v.to_f64().unwrap_or(f64::NAN))),
        ("intValueExact", 0) => match v.to_i32() {
            Some(n) => Ok(Out::Int(i64::from(n))),
            None => Err(arith("BigInteger out of int range")),
        },
        ("longValueExact", 0) => match v.to_i64() {
            Some(n) => Ok(Out::Long(n)),
            None => Err(arith("BigInteger out of long range")),
        },
        _ => return None,
    })
}

/// Kotlin's `String.toBigIntegerOrNull(radix)`: `null` unless every character
/// (past one leading `-`) is a digit of the radix — so a `+` sign is refused
/// here though the constructor accepts it.
pub fn parse_or_null(s: &str, radix: i64) -> Result<Option<BigInt>, String> {
    if !RADIX.contains(&radix) {
        return Err(format!(
            "java.lang.IllegalArgumentException: radix {radix} was not in valid range 2..36"
        ));
    }
    let chars: Vec<char> = s.chars().collect();
    let digit = |c: char| crate::unicode_jdk::digit(c, radix as u32).is_some();
    let ok = match chars.len() {
        0 => false,
        1 => digit(chars[0]),
        _ => {
            let start = usize::from(chars[0] == '-');
            chars[start..].iter().all(|&c| digit(c))
        }
    };
    if !ok {
        return Ok(None);
    }
    parse(s, radix).map(Some)
}
