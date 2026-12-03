//! Exact non-negative rationals for CPU rates, and the `cpu.max` rate type.
//!
//! `cpu.max` is `quota period`: a rate of `quota / period` CPUs. Ancestor cgroups may use a period
//! other than 100 000 µs, so the planner never adds raw quotas; it adds reduced rationals with
//! checked `u128` arithmetic and compares them by cross-multiplication. An overflow refuses.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{AdmissionError, Quantity};

/// A `cpu.max` value as the helper writes it: `quota_us period_us`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CpuRate {
    /// Runtime allowed per period, in microseconds.
    pub quota_us: u64,
    /// The period, in microseconds.
    pub period_us: u64,
}

impl CpuRate {
    /// The rate as an exact rational. `None` when the period is zero.
    pub fn ratio(&self) -> Option<Ratio> {
        Ratio::new(u128::from(self.quota_us), u128::from(self.period_us))
    }

    /// The exact `cpu.max` text.
    pub fn cpu_max_line(&self) -> String {
        format!("{} {}", self.quota_us, self.period_us)
    }
}

/// A reduced non-negative rational.
///
/// ```
/// use openswarm_admission::Ratio;
///
/// let half = Ratio::new(50_000, 100_000).unwrap();
/// let thirty = Ratio::new(1_500_000, 50_000).unwrap();
/// assert_eq!(half.to_string(), "1/2");
/// assert_eq!(thirty, Ratio::from_int(30));
/// assert!(half.le(&thirty).unwrap());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Ratio {
    num: u128,
    den: u128,
}

fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

impl Ratio {
    /// Zero.
    pub const ZERO: Self = Self { num: 0, den: 1 };

    /// `num / den`, reduced. `None` when `den` is zero.
    pub fn new(num: u128, den: u128) -> Option<Self> {
        if den == 0 {
            return None;
        }
        let g = gcd(num, den);
        Some(Self { num: num / g, den: den / g })
    }

    /// A whole number.
    pub fn from_int(n: u64) -> Self {
        Self { num: u128::from(n), den: 1 }
    }

    /// The reduced numerator.
    pub fn num(&self) -> u128 {
        self.num
    }

    /// The reduced denominator.
    pub fn den(&self) -> u128 {
        self.den
    }

    fn overflow() -> AdmissionError {
        AdmissionError::Overflow { quantity: Quantity::Cpu }
    }

    /// `self + other`, refusing on overflow.
    pub fn checked_add(self, other: Self) -> Result<Self, AdmissionError> {
        let a = self.num.checked_mul(other.den).ok_or_else(Self::overflow)?;
        let b = other.num.checked_mul(self.den).ok_or_else(Self::overflow)?;
        let num = a.checked_add(b).ok_or_else(Self::overflow)?;
        let den = self.den.checked_mul(other.den).ok_or_else(Self::overflow)?;
        Self::new(num, den).ok_or_else(Self::overflow)
    }

    /// `self - other`; `Ok(None)` when the result would be negative.
    pub fn checked_sub(self, other: Self) -> Result<Option<Self>, AdmissionError> {
        let a = self.num.checked_mul(other.den).ok_or_else(Self::overflow)?;
        let b = other.num.checked_mul(self.den).ok_or_else(Self::overflow)?;
        let Some(num) = a.checked_sub(b) else { return Ok(None) };
        let den = self.den.checked_mul(other.den).ok_or_else(Self::overflow)?;
        Ok(Self::new(num, den))
    }

    /// `self × n`, refusing on overflow.
    pub fn checked_mul_int(self, n: u64) -> Result<Self, AdmissionError> {
        let num = self.num.checked_mul(u128::from(n)).ok_or_else(Self::overflow)?;
        Self::new(num, self.den).ok_or_else(Self::overflow)
    }

    /// `self <= other` by cross-multiplication, refusing on overflow.
    pub fn le(&self, other: &Self) -> Result<bool, AdmissionError> {
        let a = self.num.checked_mul(other.den).ok_or_else(Self::overflow)?;
        let b = other.num.checked_mul(self.den).ok_or_else(Self::overflow)?;
        Ok(a <= b)
    }

    /// The smaller of the two.
    pub fn min(self, other: Self) -> Result<Self, AdmissionError> {
        Ok(if self.le(&other)? { self } else { other })
    }
}

impl fmt::Display for Ratio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.den == 1 {
            write!(f, "{}", self.num)
        } else {
            write!(f, "{}/{}", self.num, self.den)
        }
    }
}
