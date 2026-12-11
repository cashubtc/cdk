//! CDK Amount
//!
//! Is any unit and will be treated as the unit of the wallet
//!
//! Money is still a raw `u64` in here, so `arithmetic_side_effects` is denied
//! for this module alone: it stands in for the operator impls [`Amount`]
//! deliberately does not have.

#![deny(clippy::arithmetic_side_effects)]

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use lightning::offers::offer::Offer;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::nuts::CurrencyUnit;
use crate::Id;

/// Amount Error
#[derive(Debug, Error)]
pub enum Error {
    /// Split Values must be less then or equal to amount
    #[error("Split Values must be less then or equal to amount")]
    SplitValuesGreater,
    /// Amount overflow
    #[error("Amount Overflow")]
    AmountOverflow,
    /// Cannot convert units
    #[error("Cannot convert units")]
    CannotConvertUnits,
    /// Cannot perform operation on amounts with different units
    #[error("Unit mismatch: cannot operate on {0} and {1}")]
    UnitMismatch(CurrencyUnit, CurrencyUnit),
    /// Invalid amount
    #[error("Invalid Amount: {0}")]
    InvalidAmount(String),
    /// Amount undefined
    #[error("Amount undefined")]
    AmountUndefined,
    /// Utf8 parse error
    #[error(transparent)]
    Utf8ParseError(#[from] std::string::FromUtf8Error),
    /// Cannot represent amount with available denominations
    #[error("Cannot represent amount {0} with available denominations (got {1})")]
    CannotSplitAmount(u64, u64),
    /// Splitting would produce more parts than `MAX_SPLIT_PARTS`
    #[error("Splitting {0} would produce {1} parts, more than the {MAX_SPLIT_PARTS} allowed")]
    SplitTooManyParts(u64, u64),
    /// No total covers both the amount and the fee of its own split
    #[error("Could not cover the swap fee for {0} with the available denominations")]
    SplitWithFeeDidNotConverge(u64),
}

/// Upper bound on the number of parts a single [`Amount::split`] may produce.
///
/// Denominations come from the mint's keyset, so without a bound a keyset
/// offering only small denominations makes the split allocate one element per
/// denomination unit. A power-of-two keyset never needs more than 64.
pub const MAX_SPLIT_PARTS: u64 = 4096;

/// Upper bound on the candidate totals [`Amount::split_with_fee`] may try at
/// each stage of its search for a total that covers its own swap fee.
///
/// The fee comes from the mint's keyset, so a large one can push convergence
/// arbitrarily far; realistic fees converge within a handful of steps.
pub const MAX_SPLIT_WITH_FEE_STEPS: u64 = 1024;

/// Amount can be any unit
///
/// Note: `PartialOrd` is implemented manually for `Amount<CurrencyUnit>` to return `None`
/// when comparing amounts with different units. `Ord` is only implemented for `Amount<()>`.
#[derive(Debug, Hash, PartialEq, Eq)]
pub struct Amount<U = ()> {
    value: u64,
    unit: U,
}

/// Fees and and amount type, it can be casted just as a reference to the inner amounts, or a single
/// u64 which is the fee
#[derive(Debug, Clone)]
pub struct FeeAndAmounts {
    fee: u64,
    amounts: Vec<u64>,
}

impl From<(u64, Vec<u64>)> for FeeAndAmounts {
    fn from(value: (u64, Vec<u64>)) -> Self {
        Self {
            fee: value.0,
            amounts: value.1,
        }
    }
}

impl FeeAndAmounts {
    /// Fees
    #[inline(always)]
    pub fn fee(&self) -> u64 {
        self.fee
    }

    /// Amounts
    #[inline(always)]
    pub fn amounts(&self) -> &[u64] {
        &self.amounts
    }
}

/// Fees and Amounts for each Keyset
pub type KeysetFeeAndAmounts = HashMap<Id, FeeAndAmounts>;

// Copy and Clone implementations for Amount<()>
impl Copy for Amount<()> {}

impl Clone for Amount<()> {
    fn clone(&self) -> Self {
        *self
    }
}

// Clone implementation for Amount<CurrencyUnit>
impl Clone for Amount<CurrencyUnit> {
    fn clone(&self) -> Self {
        Self {
            value: self.value,
            unit: self.unit.clone(),
        }
    }
}

// PartialOrd implementation for Amount<()> - always comparable
impl PartialOrd for Amount<()> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// Ord implementation for Amount<()> - total ordering on value
impl Ord for Amount<()> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.value.cmp(&other.value)
    }
}

// PartialOrd implementation for Amount<CurrencyUnit> - returns None if units differ
impl PartialOrd for Amount<CurrencyUnit> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if self.unit != other.unit {
            // Different units are not comparable
            None
        } else {
            Some(self.value.cmp(&other.value))
        }
    }
}

// Note: We intentionally do NOT implement Ord for Amount<CurrencyUnit>
// because amounts with different units cannot have a total ordering.

// Serialization - both variants serialize as just the u64 value
impl<U> Serialize for Amount<U> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.value.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Amount<()> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = u64::deserialize(deserializer)?;
        Ok(Amount { value, unit: () })
    }
}

impl FromStr for Amount<()> {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let value = s
            .parse::<u64>()
            .map_err(|_| Error::InvalidAmount(s.to_owned()))?;
        Ok(Amount { value, unit: () })
    }
}

impl Amount<()> {
    /// Amount zero
    pub const ZERO: Amount<()> = Amount { value: 0, unit: () };

    /// Amount one
    pub const ONE: Amount<()> = Amount { value: 1, unit: () };

    /// Convert an untyped amount to a typed one by adding a unit
    ///
    /// This is used at the boundary between protocol and application layers.
    /// Protocol types use `Amount<()>` (no unit), while application types
    /// use `Amount<CurrencyUnit>` (with unit from keyset).
    ///
    /// # Example
    /// ```
    /// # use cashu::{Amount, nuts::CurrencyUnit};
    /// let untyped = Amount::from(100);
    /// let typed = untyped.with_unit(CurrencyUnit::Sat);
    /// assert_eq!(typed.value(), 100);
    /// assert_eq!(typed.unit(), &CurrencyUnit::Sat);
    /// ```
    pub fn with_unit(self, unit: CurrencyUnit) -> Amount<CurrencyUnit> {
        Amount {
            value: self.value,
            unit,
        }
    }

    /// Counts the parts of the greedy split, with no allocation.
    ///
    /// `split_with_fee` needs only the count, which can pass
    /// [`MAX_SPLIT_PARTS`] while the split it returns stays far below.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "only `/` and `%` by a denomination, and zero denominations are rejected below"
    )]
    fn split_part_count(&self, fee_and_amounts: &FeeAndAmounts) -> Result<u64, Error> {
        if fee_and_amounts.amounts.contains(&0) {
            return Err(Error::InvalidAmount(
                "denominations must be greater than zero".to_owned(),
            ));
        }

        let mut part_count: u64 = 0;
        let mut remaining = self.value;
        for &amount in fee_and_amounts.amounts.iter().rev() {
            part_count = part_count
                .checked_add(remaining / amount)
                .ok_or(Error::AmountOverflow)?;
            remaining %= amount;
        }

        if remaining != 0 {
            let representable = self
                .value
                .checked_sub(remaining)
                .ok_or(Error::AmountOverflow)?;
            return Err(Error::CannotSplitAmount(self.value, representable));
        }

        Ok(part_count)
    }

    /// Split into parts using the available denominations
    ///
    /// Uses a greedy algorithm starting from the largest denomination,
    /// taking as many of each denomination as possible before moving
    /// to the next smaller one.
    ///
    /// Returns an error if the amount cannot be fully represented
    /// with the available denominations.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "only `/` and `%` by a denomination, and zero denominations are rejected in `split_part_count`"
    )]
    pub fn split(&self, fee_and_amounts: &FeeAndAmounts) -> Result<Vec<Self>, Error> {
        let part_count = self.split_part_count(fee_and_amounts)?;
        if part_count > MAX_SPLIT_PARTS {
            return Err(Error::SplitTooManyParts(self.value, part_count));
        }

        let parts: Vec<Self> = fee_and_amounts
            .amounts
            .iter()
            .rev()
            .fold((Vec::new(), self.value), |(mut acc, total), &amount| {
                let count = total / amount;
                for _ in 0..count {
                    acc.push(Self::from(amount));
                }
                (acc, total % amount)
            })
            .0;

        Ok(parts)
    }

    /// Split into parts that are powers of two by target
    pub fn split_targeted(
        &self,
        target: &SplitTarget,
        fee_and_amounts: &FeeAndAmounts,
    ) -> Result<Vec<Self>, Error> {
        let mut parts = match target {
            SplitTarget::None => self.split(fee_and_amounts)?,
            SplitTarget::Value(amount) => {
                if amount.eq(&Amount::ZERO) {
                    return Err(Error::InvalidAmount(
                        "SplitTarget::Value amount must be greater than zero".to_owned(),
                    ));
                }

                if self.le(amount) {
                    return self.split(fee_and_amounts);
                }

                let mut parts_total = Amount::ZERO;
                let mut parts = Vec::new();

                // The powers of two that are need to create target value
                let parts_of_value = amount.split(fee_and_amounts)?;

                while parts_total.lt(self) {
                    for part in parts_of_value.iter().copied() {
                        if (part.checked_add(parts_total).ok_or(Error::AmountOverflow)?).le(self) {
                            parts.push(part);
                        } else {
                            let amount_left =
                                self.checked_sub(parts_total).ok_or(Error::AmountOverflow)?;
                            parts.extend(amount_left.split(fee_and_amounts)?);
                        }

                        parts_total = Amount::try_sum(parts.clone().iter().copied())?;

                        if parts_total.eq(self) {
                            break;
                        }
                    }
                }

                parts
            }
            SplitTarget::Values(values) => {
                let values_total: Amount = Amount::try_sum(values.clone())?;

                match self.cmp(&values_total) {
                    Ordering::Equal => values.clone(),
                    Ordering::Less => {
                        return Err(Error::SplitValuesGreater);
                    }
                    Ordering::Greater => {
                        let extra = self
                            .checked_sub(values_total)
                            .ok_or(Error::AmountOverflow)?;
                        let mut extra_amount = extra.split(fee_and_amounts)?;
                        let mut values = values.clone();

                        values.append(&mut extra_amount);
                        values
                    }
                }
            }
        };

        parts.sort();
        Ok(parts)
    }

    /// Splits into the available denominations, inflating the total until the
    /// parts still cover their own swap fee.
    ///
    /// Two searches run and the smaller total wins, because neither one finds
    /// the other's answer. The one-unit walk, bounded by
    /// [`MAX_SPLIT_WITH_FEE_STEPS`], is exact on a dense keyset and is the only
    /// one that reaches a total of mixed denominations. It also inflates by at
    /// least the fee on every step, so on a sparse keyset it steps over the
    /// one-part total that `smallest_covering_denomination_multiple` solves
    /// for.
    ///
    /// A candidate total is a probe and not an answer, so the walk steps past
    /// one it cannot use: over [`MAX_SPLIT_PARTS`], or with a fee too large to
    /// price in a `u64`. Only the split this returns carries the bound. The
    /// first over-bound candidate is kept, because it is the reason no total
    /// works when neither search finds one.
    ///
    /// The total can pass the amount by far more than the fee it pays, because
    /// [`MAX_SPLIT_PARTS`] can forbid every total near the amount: on
    /// `[1, 10894]` at 7 ppk, the exact total for 4182 needs more one-unit
    /// parts than a split may hold, so one 10894 part is the only answer left.
    /// A caller that debits the sender must bound the total it accepts.
    pub fn split_with_fee(&self, fee_and_amounts: &FeeAndAmounts) -> Result<Vec<Self>, Error> {
        let mut target = *self;
        let mut over_bound: Option<Error> = None;
        let mut walk: Option<(u64, Vec<Self>)> = None;

        for _ in 0..MAX_SPLIT_WITH_FEE_STEPS {
            let without_fee_part_count = target.split_part_count(fee_and_amounts)?;
            let Some(new_amount) = fee_and_amounts
                .fee
                .checked_mul(without_fee_part_count)
                .map(|total_fee_ppk| Amount::from(total_fee_ppk.div_ceil(1000)))
                .and_then(|fee| target.checked_add(fee))
            else {
                break;
            };

            match new_amount.split(fee_and_amounts) {
                Ok(split) => {
                    let net_amount = (split.len() as u64)
                        .checked_mul(fee_and_amounts.fee)
                        .map(|split_fee_ppk| Amount::from(split_fee_ppk.div_ceil(1000)))
                        .and_then(|split_fee| new_amount.checked_sub(split_fee));

                    if net_amount.is_some_and(|net_amount| net_amount >= target) {
                        walk = Some((new_amount.value, split));
                        break;
                    }
                }
                Err(error @ Error::SplitTooManyParts(_, _)) => {
                    over_bound = over_bound.or(Some(error));
                }
                Err(error) => return Err(error),
            }

            let Some(next_target) = target.checked_add(Amount::ONE) else {
                break;
            };
            target = next_target;
        }

        let multiple = self.smallest_covering_denomination_multiple(fee_and_amounts)?;

        match (walk, multiple) {
            (Some((walk_total, _)), Some(multiple)) if multiple < walk_total => {
                Self::from(multiple).split(fee_and_amounts)
            }
            (Some((_, split)), _) => Ok(split),
            (None, Some(multiple)) => Self::from(multiple).split(fee_and_amounts),
            (None, None) => Err(match over_bound {
                Some(error) => error,
                None => Error::SplitWithFeeDidNotConverge(self.value),
            }),
        }
    }

    /// Smallest total built out of one denomination whose own split nets
    /// `self`, across every denomination the keyset offers.
    fn smallest_covering_denomination_multiple(
        &self,
        fee_and_amounts: &FeeAndAmounts,
    ) -> Result<Option<u64>, Error> {
        let mut smallest: Option<u64> = None;

        for &denomination in fee_and_amounts.amounts.iter() {
            if let Some(total) = self.smallest_covering_multiple(denomination, fee_and_amounts)? {
                smallest = Some(smallest.map_or(total, |current| current.min(total)));
            }
        }

        Ok(smallest)
    }

    /// Smallest multiple of `denomination` whose own split still nets `self`.
    ///
    /// A part of this denomination nets `denomination - fee / 1000`, so one at
    /// or below the per-part fee never gets closer and gives `None`. The
    /// greedy split of a multiple can hold more parts than the multiple has,
    /// or fail outright, so every candidate goes through
    /// [`Self::split_part_count`] before it counts as covering.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "`u128` cannot overflow at 1000 times a `u64`, and the divisor is positive"
    )]
    fn smallest_covering_multiple(
        &self,
        denomination: u64,
        fee_and_amounts: &FeeAndAmounts,
    ) -> Result<Option<u64>, Error> {
        let fee_ppk = u128::from(fee_and_amounts.fee);
        let scaled_denomination = u128::from(denomination) * 1000;
        if scaled_denomination <= fee_ppk {
            return Ok(None);
        }

        let needed = u128::from(self.value) * 1000 + 999;
        let start = needed.div_ceil(scaled_denomination - fee_ppk);
        if start > u128::from(MAX_SPLIT_PARTS) {
            return Ok(None);
        }
        let mut count = u64::try_from(start).map_err(|_| Error::AmountOverflow)?;

        for _ in 0..MAX_SPLIT_WITH_FEE_STEPS {
            let Some(total) = count.checked_mul(denomination) else {
                return Ok(None);
            };
            let total = Self::from(total);

            let part_count = match total.split_part_count(fee_and_amounts) {
                Ok(part_count) => part_count,
                Err(Error::CannotSplitAmount(_, _)) => {
                    count = count.checked_add(1).ok_or(Error::AmountOverflow)?;
                    continue;
                }
                Err(error) => return Err(error),
            };

            if part_count <= MAX_SPLIT_PARTS {
                let fee = part_count
                    .checked_mul(fee_and_amounts.fee)
                    .ok_or(Error::AmountOverflow)?
                    .div_ceil(1000);
                if let Some(net) = total.value.checked_sub(fee) {
                    if net >= self.value {
                        return Ok(Some(total.value));
                    }
                }
            }

            count = count.checked_add(1).ok_or(Error::AmountOverflow)?;
            if count > MAX_SPLIT_PARTS {
                return Ok(None);
            }
        }

        Ok(None)
    }

    /// Checked addition for Amount. Returns None if overflow occurs.
    pub fn checked_add(self, other: Amount<()>) -> Option<Amount<()>> {
        self.value
            .checked_add(other.value)
            .map(|v| Amount { value: v, unit: () })
    }

    /// Checked subtraction for Amount. Returns None if overflow occurs.
    pub fn checked_sub(self, other: Amount<()>) -> Option<Amount<()>> {
        self.value
            .checked_sub(other.value)
            .map(|v| Amount { value: v, unit: () })
    }

    /// Checked multiplication for Amount. Returns None if overflow occurs.
    pub fn checked_mul(self, other: Amount<()>) -> Option<Amount<()>> {
        self.value
            .checked_mul(other.value)
            .map(|v| Amount { value: v, unit: () })
    }

    /// Checked division for Amount. Returns None if overflow occurs.
    pub fn checked_div(self, other: Amount<()>) -> Option<Amount<()>> {
        self.value
            .checked_div(other.value)
            .map(|v| Amount { value: v, unit: () })
    }

    /// Subtracts `other` from `self`, returning zero if the result would be negative.
    pub fn saturating_sub(self, other: Self) -> Self {
        self.checked_sub(other).unwrap_or(Self::ZERO)
    }

    /// Adds `other` to `self`, clamping at [`u64::MAX`] instead of overflowing.
    ///
    /// For infallible getters where the operands are already bounded; prefer
    /// [`Self::checked_add`] anywhere an error can be returned.
    pub fn saturating_add(self, other: Self) -> Self {
        Amount {
            value: self.value.saturating_add(other.value),
            unit: (),
        }
    }

    /// Try sum to check for overflow
    pub fn try_sum<I>(iter: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = Self>,
    {
        iter.into_iter().try_fold(Amount::ZERO, |acc, x| {
            acc.checked_add(x).ok_or(Error::AmountOverflow)
        })
    }

    /// Convert unit
    pub fn convert_unit(
        &self,
        current_unit: &CurrencyUnit,
        target_unit: &CurrencyUnit,
    ) -> Result<Amount<()>, Error> {
        Amount::new(self.value, current_unit.clone())
            .convert_to(target_unit)
            .map(Into::into)
    }

    /// Convert to u64
    pub fn to_u64(self) -> u64 {
        self.value
    }

    /// Convert to i64
    pub fn to_i64(self) -> Option<i64> {
        if self.value <= i64::MAX as u64 {
            Some(self.value as i64)
        } else {
            None
        }
    }

    /// Create from i64, returning None if negative
    pub fn from_i64(value: i64) -> Option<Self> {
        if value >= 0 {
            Some(Amount {
                value: value as u64,
                unit: (),
            })
        } else {
            None
        }
    }
}

impl Default for Amount<()> {
    fn default() -> Self {
        Amount::ZERO
    }
}

impl Default for &Amount<()> {
    fn default() -> Self {
        &Amount::ZERO
    }
}

impl Amount<CurrencyUnit> {
    /// Create a new Amount with an explicit unit
    ///
    /// This is the primary constructor for typed amounts. It works with all
    /// CurrencyUnit variants including Custom.
    ///
    /// # Example
    /// ```
    /// # use cashu::{Amount, nuts::CurrencyUnit};
    /// let sat_amount = Amount::new(1000, CurrencyUnit::Sat);
    /// let custom = Amount::new(50, CurrencyUnit::custom("BTC"));
    /// ```
    pub fn new(value: u64, unit: CurrencyUnit) -> Self {
        Self { value, unit }
    }

    /// Get the numeric value
    ///
    /// # Example
    /// ```
    /// # use cashu::{Amount, nuts::CurrencyUnit};
    /// let amount = Amount::new(1000, CurrencyUnit::Sat);
    /// assert_eq!(amount.value(), 1000);
    /// ```
    pub fn value(&self) -> u64 {
        self.value
    }

    /// Convert to u64
    pub fn to_u64(self) -> u64 {
        self.value
    }

    /// Convert to i64
    pub fn to_i64(self) -> Option<i64> {
        if self.value <= i64::MAX as u64 {
            Some(self.value as i64)
        } else {
            None
        }
    }

    /// Get a reference to the unit
    ///
    /// # Example
    /// ```
    /// # use cashu::{Amount, nuts::CurrencyUnit};
    /// let amount = Amount::new(1000, CurrencyUnit::Sat);
    /// assert_eq!(amount.unit(), &CurrencyUnit::Sat);
    /// ```
    pub fn unit(&self) -> &CurrencyUnit {
        &self.unit
    }

    /// Consume self and return both value and unit
    ///
    /// # Example
    /// ```
    /// # use cashu::{Amount, nuts::CurrencyUnit};
    /// let amount = Amount::new(1000, CurrencyUnit::Sat);
    /// let (value, unit) = amount.into_parts();
    /// assert_eq!(value, 1000);
    /// assert_eq!(unit, CurrencyUnit::Sat);
    /// ```
    pub fn into_parts(self) -> (u64, CurrencyUnit) {
        (self.value, self.unit)
    }

    /// Checked addition with unit verification
    ///
    /// Returns an error if units don't match or if overflow occurs.
    ///
    /// # Example
    /// ```
    /// # use cashu::{Amount, nuts::CurrencyUnit};
    /// let a = Amount::new(100, CurrencyUnit::Sat);
    /// let b = Amount::new(50, CurrencyUnit::Sat);
    /// let sum = a.checked_add(&b).unwrap();
    /// assert_eq!(sum.value(), 150);
    ///
    /// // Different units cause an error
    /// let c = Amount::new(100, CurrencyUnit::Msat);
    /// assert!(a.checked_add(&c).is_err());
    /// ```
    pub fn checked_add(&self, other: &Self) -> Result<Self, Error> {
        if self.unit != other.unit {
            return Err(Error::UnitMismatch(self.unit.clone(), other.unit.clone()));
        }
        self.value
            .checked_add(other.value)
            .map(|v| Amount::new(v, self.unit.clone()))
            .ok_or(Error::AmountOverflow)
    }

    /// Checked subtraction with unit verification
    ///
    /// Returns an error if units don't match or if underflow occurs.
    ///
    /// # Example
    /// ```
    /// # use cashu::{Amount, nuts::CurrencyUnit};
    /// let a = Amount::new(100, CurrencyUnit::Sat);
    /// let b = Amount::new(30, CurrencyUnit::Sat);
    /// let diff = a.checked_sub(&b).unwrap();
    /// assert_eq!(diff.value(), 70);
    /// ```
    pub fn checked_sub(&self, other: &Self) -> Result<Self, Error> {
        if self.unit != other.unit {
            return Err(Error::UnitMismatch(self.unit.clone(), other.unit.clone()));
        }
        self.value
            .checked_sub(other.value)
            .map(|v| Amount::new(v, self.unit.clone()))
            .ok_or(Error::AmountOverflow)
    }

    /// Convert to a different unit
    ///
    /// Millisatoshis converted to satoshis are rounded down. Use
    /// [`Self::convert_to_ceil`] when the converted amount must cover the
    /// entire original amount.
    ///
    /// # Example
    /// ```
    /// # use cashu::{Amount, nuts::CurrencyUnit};
    /// let sat = Amount::new(1000, CurrencyUnit::Sat);
    /// let msat = sat.convert_to(&CurrencyUnit::Msat).unwrap();
    /// assert_eq!(msat.value(), 1_000_000);
    /// assert_eq!(msat.unit(), &CurrencyUnit::Msat);
    /// ```
    pub fn convert_to(&self, target_unit: &CurrencyUnit) -> Result<Self, Error> {
        if &self.unit == target_unit {
            return Ok(self.clone());
        }

        let converted_value = match (&self.unit, target_unit) {
            (CurrencyUnit::Sat, CurrencyUnit::Msat) => self
                .value
                .checked_mul(MSAT_IN_SAT)
                .ok_or(Error::AmountOverflow)?,
            (CurrencyUnit::Msat, CurrencyUnit::Sat) => self.value / MSAT_IN_SAT,
            _ => return Err(Error::CannotConvertUnits),
        };

        Ok(Amount::new(converted_value, target_unit.clone()))
    }

    /// Convert to a different unit, rounding up any fractional target units.
    ///
    /// Millisatoshis converted to satoshis are rounded up. Same-unit
    /// conversions and satoshi-to-millisatoshi conversions remain exact.
    /// For outgoing payments, add the principal and fees before converting
    /// so the combined total is rounded only once.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported unit conversions or if the converted
    /// amount would overflow.
    ///
    /// # Example
    /// ```
    /// # use cashu::{Amount, nuts::CurrencyUnit};
    /// let msat = Amount::new(1_001, CurrencyUnit::Msat);
    /// let sat = msat.convert_to_ceil(&CurrencyUnit::Sat).unwrap();
    /// assert_eq!(sat, Amount::new(2, CurrencyUnit::Sat));
    /// ```
    pub fn convert_to_ceil(&self, target_unit: &CurrencyUnit) -> Result<Self, Error> {
        match (&self.unit, target_unit) {
            (CurrencyUnit::Msat, CurrencyUnit::Sat) => Ok(Self::new(
                self.value.div_ceil(MSAT_IN_SAT),
                CurrencyUnit::Sat,
            )),
            _ => self.convert_to(target_unit),
        }
    }

    /// Returns a string representation that includes the unit
    pub fn display_with_unit(&self) -> String {
        format!("{} {}", self.value, self.unit)
    }

    /// Convert to millisatoshis and return the raw u64 value
    ///
    /// Returns an error if the unit cannot be converted to Msat
    /// (i.e., the unit is not Sat or Msat).
    pub fn to_msat(&self) -> Result<u64, Error> {
        self.convert_to(&CurrencyUnit::Msat).map(|a| a.value())
    }

    /// Convert to satoshis and return the raw u64 value
    ///
    /// Returns an error if the unit cannot be converted to Sat
    /// (i.e., the unit is not Sat or Msat).
    pub fn to_sat(&self) -> Result<u64, Error> {
        self.convert_to(&CurrencyUnit::Sat).map(|a| a.value())
    }
}

impl<U> fmt::Display for Amount<U> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(width) = f.width() {
            write!(f, "{:width$}", self.value, width = width)
        } else {
            write!(f, "{}", self.value)
        }
    }
}

impl From<u64> for Amount<()> {
    fn from(value: u64) -> Self {
        Amount { value, unit: () }
    }
}

impl From<&u64> for Amount<()> {
    fn from(value: &u64) -> Self {
        Amount {
            value: *value,
            unit: (),
        }
    }
}

impl From<Amount<()>> for u64 {
    fn from(value: Amount<()>) -> Self {
        value.value
    }
}

impl From<Amount<CurrencyUnit>> for Amount<()> {
    fn from(value: Amount<CurrencyUnit>) -> Self {
        Amount {
            value: value.value,
            unit: (),
        }
    }
}

impl AsRef<u64> for Amount<()> {
    fn as_ref(&self) -> &u64 {
        &self.value
    }
}

/// Convert offer to amount in unit
pub fn amount_for_offer(offer: &Offer, unit: &CurrencyUnit) -> Result<Amount, Error> {
    let offer_amount = offer.amount().ok_or(Error::AmountUndefined)?;

    let (amount, currency) = match offer_amount {
        lightning::offers::offer::Amount::Bitcoin { amount_msats } => {
            (amount_msats, CurrencyUnit::Msat)
        }
        lightning::offers::offer::Amount::Currency {
            iso4217_code,
            amount,
        } => (
            amount,
            CurrencyUnit::from_str(&String::from_utf8(iso4217_code.as_bytes().to_vec())?)
                .map_err(|_| Error::CannotConvertUnits)?,
        ),
    };

    Amount::new(amount, currency)
        .convert_to(unit)
        .map(Into::into)
        .map_err(|_err| Error::CannotConvertUnits)
}

/// Kinds of targeting that are supported
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub enum SplitTarget {
    /// Default target; least amount of proofs
    #[default]
    None,
    /// Target amount for wallet to have most proofs that add up to value
    Value(Amount),
    /// Specific amounts to split into **MUST** equal amount being split
    Values(Vec<Amount>),
}

/// Msats in sat
pub const MSAT_IN_SAT: u64 = 1000;

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    #[test]
    fn test_split_amount() {
        let fee_and_amounts = (0, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

        assert_eq!(
            Amount::from(1).split(&fee_and_amounts).unwrap(),
            vec![Amount::from(1)]
        );
        assert_eq!(
            Amount::from(2).split(&fee_and_amounts).unwrap(),
            vec![Amount::from(2)]
        );
        assert_eq!(
            Amount::from(3).split(&fee_and_amounts).unwrap(),
            vec![Amount::from(2), Amount::from(1)]
        );
        let amounts: Vec<Amount> = [8, 2, 1].iter().map(|a| Amount::from(*a)).collect();
        assert_eq!(Amount::from(11).split(&fee_and_amounts).unwrap(), amounts);
        let amounts: Vec<Amount> = [128, 64, 32, 16, 8, 4, 2, 1]
            .iter()
            .map(|a| Amount::from(*a))
            .collect();
        assert_eq!(Amount::from(255).split(&fee_and_amounts).unwrap(), amounts);
    }

    #[test]
    fn test_split_target_amount() {
        let fee_and_amounts = (0, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();
        let amount = Amount::from(65);

        let split = amount
            .split_targeted(&SplitTarget::Value(Amount::from(32)), &fee_and_amounts)
            .unwrap();
        assert_eq!(
            vec![Amount::from(1), Amount::from(32), Amount::from(32)],
            split
        );

        let amount = Amount::from(150);

        let split = amount
            .split_targeted(&SplitTarget::Value(Amount::from(50)), &fee_and_amounts)
            .unwrap();
        assert_eq!(
            vec![
                Amount::from(2),
                Amount::from(2),
                Amount::from(2),
                Amount::from(16),
                Amount::from(16),
                Amount::from(16),
                Amount::from(32),
                Amount::from(32),
                Amount::from(32)
            ],
            split
        );

        let amount = Amount::from(63);

        let split = amount
            .split_targeted(&SplitTarget::Value(Amount::from(32)), &fee_and_amounts)
            .unwrap();
        assert_eq!(
            vec![
                Amount::from(1),
                Amount::from(2),
                Amount::from(4),
                Amount::from(8),
                Amount::from(16),
                Amount::from(32)
            ],
            split
        );
    }

    #[test]
    fn test_split_with_fee() {
        let fee_and_amounts = (1, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();
        let amount = Amount::from(2);

        let split = amount.split_with_fee(&fee_and_amounts).unwrap();
        assert_eq!(split, vec![Amount::from(2), Amount::from(1)]);

        let amount = Amount::from(3);

        let split = amount.split_with_fee(&fee_and_amounts).unwrap();
        assert_eq!(split, vec![Amount::from(4)]);

        let amount = Amount::from(3);
        let fee_and_amounts = (1000, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

        let split = amount.split_with_fee(&fee_and_amounts).unwrap();
        // With fee_ppk=1000 (100%), amount 3 requires proofs totaling at least 5
        // to cover both the amount (3) and fees (~2 for 2 proofs)
        assert_eq!(split, vec![Amount::from(4), Amount::from(1)]);
    }

    #[test]
    fn test_split_with_fee_reported_issue() {
        let fee_and_amounts = (100, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();
        // Test the reported issue: mint 600, send 300 with fee_ppk=100
        let amount = Amount::from(300);

        let split = amount.split_with_fee(&fee_and_amounts).unwrap();

        // Calculate the total fee for the split
        let total_fee_ppk = (split.len() as u64) * fee_and_amounts.fee;
        let total_fee = Amount::from(total_fee_ppk.div_ceil(1000));

        // The split should cover the amount plus fees
        let split_total = Amount::try_sum(split.iter().copied()).unwrap();
        assert!(
            split_total >= amount.checked_add(total_fee).unwrap(),
            "Split total {} should be >= amount {} + fee {}",
            split_total,
            amount,
            total_fee
        );
    }

    #[test]
    fn test_split_with_fee_edge_cases() {
        // Test various amounts with fee_ppk=100
        let test_cases = vec![
            (Amount::from(1), 100),
            (Amount::from(10), 100),
            (Amount::from(50), 100),
            (Amount::from(100), 100),
            (Amount::from(200), 100),
            (Amount::from(300), 100),
            (Amount::from(500), 100),
            (Amount::from(600), 100),
            (Amount::from(1000), 100),
            (Amount::from(1337), 100),
            (Amount::from(5000), 100),
        ];

        for (amount, fee_ppk) in test_cases {
            let fee_and_amounts =
                (fee_ppk, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();
            let result = amount.split_with_fee(&fee_and_amounts);
            assert!(
                result.is_ok(),
                "split_with_fee failed for amount {} with fee_ppk {}: {:?}",
                amount,
                fee_ppk,
                result.err()
            );

            let split = result.unwrap();

            // Verify the split covers the required amount
            let split_total = Amount::try_sum(split.iter().copied()).unwrap();
            let fee_for_split = (split.len() as u64) * fee_ppk;
            let total_fee = Amount::from(fee_for_split.div_ceil(1000));

            // The net amount after fees should be at least the original amount
            let net_amount = split_total.checked_sub(total_fee);
            assert!(
                net_amount.is_some(),
                "Net amount calculation failed for amount {} with fee_ppk {}",
                amount,
                fee_ppk
            );
            assert!(
                net_amount.unwrap() >= amount,
                "Net amount {} is less than required {} for amount {} with fee_ppk {}",
                net_amount.unwrap(),
                amount,
                amount,
                fee_ppk
            );
        }
    }

    #[test]
    fn test_split_with_fee_high_fees() {
        // Test with very high fees
        let test_cases = vec![
            (Amount::from(10), 500),  // 50% fee
            (Amount::from(10), 1000), // 100% fee
            (Amount::from(10), 2000), // 200% fee
            (Amount::from(100), 500),
            (Amount::from(100), 1000),
            (Amount::from(100), 2000),
        ];

        for (amount, fee_ppk) in test_cases {
            let fee_and_amounts =
                (fee_ppk, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();
            let result = amount.split_with_fee(&fee_and_amounts);
            assert!(
                result.is_ok(),
                "split_with_fee failed for amount {} with fee_ppk {}: {:?}",
                amount,
                fee_ppk,
                result.err()
            );

            let split = result.unwrap();
            let split_total = Amount::try_sum(split.iter().copied()).unwrap();

            // With high fees, we just need to ensure we can cover the amount
            assert!(
                split_total > amount,
                "Split total {} should be greater than amount {} for fee_ppk {}",
                split_total,
                amount,
                fee_ppk
            );
        }
    }

    #[test]
    fn test_split_with_fee_recursion_limit() {
        // Test that the recursion doesn't go infinite
        // This tests the edge case where the method keeps adding Amount::ONE
        let amount = Amount::from(1);
        let fee_ppk = 10000;
        let fee_and_amounts = (fee_ppk, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

        let result = amount.split_with_fee(&fee_and_amounts);
        assert!(
            result.is_ok(),
            "split_with_fee should handle extreme fees without infinite recursion"
        );
    }

    /// A keyset offering only the smallest denomination must not make `split`
    /// allocate one element per satoshi.
    #[test]
    fn test_split_rejects_unbounded_part_count() {
        let fee_and_amounts = (0, vec![1u64]).into();
        let amount = Amount::from(MAX_SPLIT_PARTS + 1);

        match amount.split(&fee_and_amounts) {
            Err(Error::SplitTooManyParts(value, parts)) => {
                assert_eq!(value, MAX_SPLIT_PARTS + 1);
                assert!(parts > MAX_SPLIT_PARTS);
            }
            other => panic!("expected SplitTooManyParts, got {other:?}"),
        }

        // Just under the bound still succeeds.
        let amount = Amount::from(MAX_SPLIT_PARTS);
        let parts = amount.split(&fee_and_amounts).expect("within the bound");
        assert_eq!(parts.len() as u64, MAX_SPLIT_PARTS);
    }

    /// The intermediate count only prices the fee, so a keyset that forces a
    /// huge count must still send when the returned parts are few.
    #[test]
    fn test_split_with_fee_allows_a_large_intermediate_count() {
        let fee_and_amounts = (1, vec![1u64, 10_000]).into();
        let amount = Amount::from(9_990);

        let parts = amount
            .split_with_fee(&fee_and_amounts)
            .expect("the returned split is one part");
        assert_eq!(parts, vec![Amount::from(10_000)]);
    }

    /// A candidate the bound rejects is only a probe, so the walk must step
    /// past it: the next target inflates to one part of the large
    /// denomination, which covers the amount and its own fee.
    #[test]
    fn test_split_with_fee_steps_past_an_over_bound_candidate() {
        let fee_and_amounts = (1, vec![1u64, 10_000]).into();

        let parts = Amount::from(9_989)
            .split_with_fee(&fee_and_amounts)
            .expect("the target above 9989 inflates to a single 10000 part");
        assert_eq!(parts, vec![Amount::from(10_000)]);
    }

    /// The kept bound error must not outrank a later step that works. Every
    /// candidate here is over the bound until the walk reaches a target that
    /// inflates to one part.
    #[test]
    fn test_split_with_fee_prefers_a_later_step_to_the_kept_bound_error() {
        let fee_and_amounts = (1, vec![1u64, 5_000]).into();

        let parts = Amount::from(4_500)
            .split_with_fee(&fee_and_amounts)
            .expect("a target of 4995 inflates to a single 5000 part");
        assert_eq!(parts, vec![Amount::from(5_000)]);
    }

    /// The walk keeps the first over-bound candidate, so an amount no total
    /// can cover still names the bound rather than the convergence limit.
    #[test]
    fn test_split_with_fee_still_bounds_the_returned_parts() {
        let fee_and_amounts = (0, vec![1u64]).into();
        let amount = Amount::from(MAX_SPLIT_PARTS + 1);

        match amount.split_with_fee(&fee_and_amounts) {
            Err(Error::SplitTooManyParts(value, parts)) => {
                assert_eq!(value, MAX_SPLIT_PARTS + 1);
                assert_eq!(parts, MAX_SPLIT_PARTS + 1);
            }
            other => panic!("expected SplitTooManyParts, got {other:?}"),
        }
    }

    /// A sender that covers the redemption fee funds the total of this split,
    /// so a total that nets less than the amount pays the receiver short.
    #[test]
    fn test_split_with_fee_nets_the_amount() {
        for fee in [0u64, 100, 250, 500, 1000, 2000] {
            let fee_and_amounts: FeeAndAmounts =
                (fee, (0..14).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

            for amount in 1..=512u64 {
                let split = Amount::from(amount)
                    .split_with_fee(&fee_and_amounts)
                    .unwrap();
                let total = Amount::try_sum(split.iter().copied()).unwrap();
                let redemption_fee = Amount::from(((split.len() as u64) * fee).div_ceil(1000));
                let net = total.checked_sub(redemption_fee).unwrap();

                assert!(
                    net >= Amount::from(amount),
                    "{amount} at {fee} ppk is funded with {total} and nets {net}"
                );
            }
        }
    }

    /// A send pays the token out of the proofs it holds and swaps for the rest,
    /// so the greedy split of what is left must not add a part that the
    /// redemption fee did not price.
    #[test]
    fn test_split_of_a_remainder_adds_no_part() {
        let fee_and_amounts: FeeAndAmounts = (1000, vec![1, 3, 4, 11, 40]).into();

        for amount in 1..=200u64 {
            let split = Amount::from(amount)
                .split_with_fee(&fee_and_amounts)
                .unwrap();
            let total = Amount::try_sum(split.iter().copied()).unwrap();

            for direct in 1..=split.len() {
                let held = Amount::try_sum(split[..direct].iter().copied()).unwrap();
                let remainder = total.checked_sub(held).unwrap();
                let swapped = match remainder {
                    Amount::ZERO => Vec::new(),
                    remainder => remainder.split(&fee_and_amounts).unwrap(),
                };

                assert!(
                    direct + swapped.len() <= split.len(),
                    "{amount}: {direct} held parts and {swapped:?} swapped pass {split:?}"
                );
            }
        }
    }

    /// An unrepresentable amount fails as such, even when the greedy count
    /// also passes the bound.
    #[test]
    fn test_split_reports_unrepresentable_before_the_bound() {
        let fee_and_amounts = (0, vec![2u64]).into();
        let amount = Amount::from(2 * (MAX_SPLIT_PARTS + 1) + 1);

        match amount.split(&fee_and_amounts) {
            Err(Error::CannotSplitAmount(value, representable)) => {
                assert_eq!(value, 2 * (MAX_SPLIT_PARTS + 1) + 1);
                assert_eq!(representable, 2 * (MAX_SPLIT_PARTS + 1));
            }
            other => panic!("expected CannotSplitAmount, got {other:?}"),
        }

        match amount.split_with_fee(&fee_and_amounts) {
            Err(Error::CannotSplitAmount(value, _)) => {
                assert_eq!(value, 2 * (MAX_SPLIT_PARTS + 1) + 1);
            }
            other => panic!("expected CannotSplitAmount, got {other:?}"),
        }
    }

    /// The reported count is the whole split, not the prefix that happened to
    /// trip the bound: `2` alone already exceeds it here, and `1` adds one more.
    #[test]
    fn test_split_too_many_parts_reports_the_total_count() {
        let fee_and_amounts = (0, vec![1u64, 2]).into();
        let amount = Amount::from(2 * (MAX_SPLIT_PARTS + 1) + 1);

        match amount.split(&fee_and_amounts) {
            Err(Error::SplitTooManyParts(value, parts)) => {
                assert_eq!(value, 2 * (MAX_SPLIT_PARTS + 1) + 1);
                assert_eq!(parts, MAX_SPLIT_PARTS + 2);
            }
            other => panic!("expected SplitTooManyParts, got {other:?}"),
        }
    }

    /// The one-unit walk stalls on a sparse keyset, because every unit it adds
    /// buys exactly its own fee. Only the jump to a multiple of the large
    /// denomination converges.
    #[test]
    fn test_split_with_fee_converges_past_the_walk() {
        let fee_and_amounts = (1000, vec![1u64, 3000]).into();

        let parts = Amount::from(1)
            .split_with_fee(&fee_and_amounts)
            .expect("a multiple of 3000 covers its own fee");
        assert_eq!(parts, vec![Amount::from(3000)]);
    }

    /// The walk reaches a covering total before the one-part total a sparse
    /// keyset holds, so the smaller total must win. Here the walk accepts
    /// 8107 plus 6069, while one 6069 part already nets the amount.
    #[test]
    fn test_split_with_fee_takes_the_smaller_of_the_two_searches() {
        let fee_and_amounts = (1540, vec![1u64, 6069, 8107, 16460, 19581]).into();

        let parts = Amount::from(4_920)
            .split_with_fee(&fee_and_amounts)
            .expect("one 6069 part nets 6067");
        assert_eq!(parts, vec![Amount::from(6069)]);
    }

    /// The multiple search keeps the smallest covering total, not the first
    /// denomination that happens to work.
    #[test]
    fn test_split_with_fee_takes_the_smallest_covering_multiple() {
        let fee_and_amounts = (1000, vec![1u64, 3000, 9000]).into();

        let parts = Amount::from(1)
            .split_with_fee(&fee_and_amounts)
            .expect("both large denominations cover their own fee");
        assert_eq!(parts, vec![Amount::from(3000)]);
    }

    /// The part bound can forbid every total near the amount, and the smallest
    /// covering total then overpays by far more than the fee it pays. The
    /// exact total here, 4212, needs one one-unit part per unit.
    #[test]
    fn test_split_with_fee_overpays_when_the_bound_forbids_the_exact_total() {
        let fee_and_amounts = (7, vec![1u64, 10_894]).into();

        let parts = Amount::from(4_182)
            .split_with_fee(&fee_and_amounts)
            .expect("one 10894 part nets 10893");
        assert_eq!(parts, vec![Amount::from(10_894)]);
    }

    /// A fee of one unit per part never pays for itself on a `{1}` keyset:
    /// each step buys as many parts as it adds fee, and the one denomination
    /// is at the per-part fee, so neither the walk nor the fallback converges.
    #[test]
    fn test_split_with_fee_gives_up_when_it_cannot_converge() {
        let fee_and_amounts = (1000, vec![1u64]).into();

        let result = Amount::from(1).split_with_fee(&fee_and_amounts);

        match result {
            Err(Error::SplitWithFeeDidNotConverge(value)) => assert_eq!(value, 1),
            other => panic!("expected SplitWithFeeDidNotConverge, got {other:?}"),
        }
    }

    /// A fee so large that covering it needs more parts than a split may
    /// produce leaves the walk with no usable candidate, and the first
    /// over-bound one it kept names the reason.
    #[test]
    fn test_split_with_fee_rejects_a_fee_it_cannot_even_split() {
        let fee_and_amounts = (u64::MAX / 2, vec![1u64]).into();

        let result = Amount::from(1).split_with_fee(&fee_and_amounts);

        assert!(
            matches!(result, Err(Error::SplitTooManyParts(_, _))),
            "expected SplitTooManyParts, got {result:?}"
        );
    }

    #[test]
    fn test_split_values() {
        let fee_and_amounts = (0, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();
        let amount = Amount::from(10);

        let target = vec![Amount::from(2), Amount::from(4), Amount::from(4)];

        let split_target = SplitTarget::Values(target.clone());

        let values = amount
            .split_targeted(&split_target, &fee_and_amounts)
            .unwrap();

        assert_eq!(target, values);

        let target = vec![Amount::from(2), Amount::from(4), Amount::from(4)];

        let split_target = SplitTarget::Values(vec![Amount::from(2), Amount::from(4)]);

        let values = amount
            .split_targeted(&split_target, &fee_and_amounts)
            .unwrap();

        assert_eq!(target, values);

        let split_target = SplitTarget::Values(vec![Amount::from(2), Amount::from(10)]);

        let values = amount.split_targeted(&split_target, &fee_and_amounts);

        assert!(values.is_err())
    }

    #[test]
    #[should_panic]
    fn test_amount_addition() {
        let amount_one: Amount = u64::MAX.into();
        let amount_two: Amount = 1.into();

        let amounts = vec![amount_one, amount_two];

        let _total: Amount = Amount::try_sum(amounts).unwrap();
    }

    #[test]
    fn test_try_amount_addition() {
        let amount_one: Amount = u64::MAX.into();
        let amount_two: Amount = 1.into();

        let amounts = vec![amount_one, amount_two];

        let total = Amount::try_sum(amounts);

        assert!(total.is_err());
        let amount_one: Amount = 10000.into();
        let amount_two: Amount = 1.into();

        let amounts = vec![amount_one, amount_two];
        let total = Amount::try_sum(amounts).unwrap();

        assert_eq!(total, 10001.into());
    }

    #[test]
    fn test_amount_convert_to() {
        // Sat -> Msat
        let amount = Amount::new(1000, CurrencyUnit::Sat);
        let converted = amount.convert_to(&CurrencyUnit::Msat).unwrap();
        assert_eq!(converted.value(), 1000000);
        assert_eq!(converted.unit(), &CurrencyUnit::Msat);

        // Msat -> Sat
        let amount = Amount::new(1000, CurrencyUnit::Msat);
        let converted = amount.convert_to(&CurrencyUnit::Sat).unwrap();
        assert_eq!(converted.value(), 1);
        assert_eq!(converted.unit(), &CurrencyUnit::Sat);

        // Usd -> Usd identity conversion
        let amount = Amount::new(1, CurrencyUnit::Usd);
        let converted = amount.convert_to(&CurrencyUnit::Usd).unwrap();
        assert_eq!(converted.value(), 1);
        assert_eq!(converted.unit(), &CurrencyUnit::Usd);

        // Eur -> Eur identity conversion
        let amount = Amount::new(1, CurrencyUnit::Eur);
        let converted = amount.convert_to(&CurrencyUnit::Eur).unwrap();
        assert_eq!(converted.value(), 1);
        assert_eq!(converted.unit(), &CurrencyUnit::Eur);

        // Sat -> Eur should fail (no conversion path)
        let amount = Amount::new(1, CurrencyUnit::Sat);
        let converted = amount.convert_to(&CurrencyUnit::Eur);
        assert!(converted.is_err());

        // Sat -> Sat identity conversion
        let amount = Amount::new(500, CurrencyUnit::Sat);
        let converted = amount.convert_to(&CurrencyUnit::Sat).unwrap();
        assert_eq!(converted.value(), 500);
        assert_eq!(converted.unit(), &CurrencyUnit::Sat);

        // Msat -> Msat identity conversion
        let amount = Amount::new(5000, CurrencyUnit::Msat);
        let converted = amount.convert_to(&CurrencyUnit::Msat).unwrap();
        assert_eq!(converted.value(), 5000);
        assert_eq!(converted.unit(), &CurrencyUnit::Msat);
    }

    #[test]
    fn test_amount_conversion_rounding() {
        for (msat, floor, ceil) in [
            (0, 0, 0),
            (1, 0, 1),
            (999, 0, 1),
            (1_000, 1, 1),
            (1_001, 1, 2),
            (1_999, 1, 2),
            (2_000, 2, 2),
            (u64::MAX, u64::MAX / 1_000, u64::MAX / 1_000 + 1),
        ] {
            let amount = Amount::new(msat, CurrencyUnit::Msat);
            assert_eq!(
                amount.convert_to(&CurrencyUnit::Sat).unwrap(),
                Amount::new(floor, CurrencyUnit::Sat)
            );
            assert_eq!(
                amount.convert_to_ceil(&CurrencyUnit::Sat).unwrap(),
                Amount::new(ceil, CurrencyUnit::Sat)
            );
        }
    }

    #[test]
    fn test_amount_convert_to_ceil_exact_conversions_and_errors() {
        for unit in [CurrencyUnit::Sat, CurrencyUnit::Msat, CurrencyUnit::Usd] {
            let amount = Amount::new(u64::MAX, unit.clone());
            assert_eq!(amount.convert_to_ceil(&unit).unwrap(), amount);
        }

        let largest_sat = u64::MAX / MSAT_IN_SAT;
        for sat in [0, 1, largest_sat] {
            assert_eq!(
                Amount::new(sat, CurrencyUnit::Sat)
                    .convert_to_ceil(&CurrencyUnit::Msat)
                    .unwrap(),
                Amount::new(sat * MSAT_IN_SAT, CurrencyUnit::Msat)
            );
        }
        assert!(matches!(
            Amount::new(largest_sat + 1, CurrencyUnit::Sat).convert_to_ceil(&CurrencyUnit::Msat),
            Err(Error::AmountOverflow)
        ));
        for (from, to) in [
            (CurrencyUnit::Msat, CurrencyUnit::Usd),
            (CurrencyUnit::Usd, CurrencyUnit::Sat),
        ] {
            assert!(matches!(
                Amount::new(1, from).convert_to_ceil(&to),
                Err(Error::CannotConvertUnits)
            ));
        }
    }

    #[test]
    fn test_amount_to_msat() {
        let sat_amount = Amount::new(2, CurrencyUnit::Sat);
        assert_eq!(sat_amount.to_msat().unwrap(), 2000);

        let msat_amount = Amount::new(2500, CurrencyUnit::Msat);
        assert_eq!(msat_amount.to_msat().unwrap(), 2500);

        let usd_amount = Amount::new(1, CurrencyUnit::Usd);
        assert!(usd_amount.to_msat().is_err());
    }

    #[test]
    fn test_amount_to_sat() {
        let msat_amount = Amount::new(2000, CurrencyUnit::Msat);
        assert_eq!(msat_amount.to_sat().unwrap(), 2);

        let sat_amount = Amount::new(5, CurrencyUnit::Sat);
        assert_eq!(sat_amount.to_sat().unwrap(), 5);

        let usd_amount = Amount::new(1, CurrencyUnit::Usd);
        assert!(usd_amount.to_sat().is_err());
    }

    #[test]
    fn test_amount_from_typed_to_untyped() {
        // Test From<Amount<CurrencyUnit>> for Amount<()>
        let typed = Amount::new(1000, CurrencyUnit::Sat);
        let untyped: Amount<()> = typed.into();
        assert_eq!(u64::from(untyped), 1000);
    }

    /// Tests that the subtraction operator correctly computes the difference between amounts.
    ///
    /// This test verifies that the `-` operator for Amount produces the expected result.
    /// It's particularly important because the subtraction operation is used in critical
    /// code paths like `split_targeted`, where incorrect subtraction could lead to
    /// infinite loops or wrong calculations.
    ///
    /// Mutant testing: Catches mutations that replace the subtraction implementation
    /// with `Default::default()` (returning Amount::ZERO), which would cause infinite
    /// loops in `split_targeted` at line 138 where `*self - parts_total` is computed.
    #[test]
    fn test_amount_sub_operator() {
        let amount1 = Amount::from(100);
        let amount2 = Amount::from(30);

        let result = amount1.checked_sub(amount2).unwrap();
        assert_eq!(result, Amount::from(70));

        let amount1 = Amount::from(1000);
        let amount2 = Amount::from(1);

        let result = amount1.checked_sub(amount2).unwrap();
        assert_eq!(result, Amount::from(999));

        let amount1 = Amount::from(255);
        let amount2 = Amount::from(128);

        let result = amount1.checked_sub(amount2).unwrap();
        assert_eq!(result, Amount::from(127));
    }

    /// Tests that the subtraction operator panics when attempting to subtract
    /// a larger amount from a smaller amount (underflow).
    ///
    /// This test verifies the safety property that Amount subtraction will panic
    /// rather than wrap around on underflow. This is critical for preventing
    /// bugs where negative amounts could be interpreted as very large positive amounts.
    ///
    /// Mutant testing: Catches mutations that return a default value instead of
    /// reporting the underflow.
    #[test]
    fn test_amount_sub_underflow() {
        let amount1 = Amount::from(30);
        let amount2 = Amount::from(100);

        assert_eq!(amount1.checked_sub(amount2), None);
    }

    /// Tests that checked_add correctly computes the sum and returns the actual value.
    ///
    /// This is critical because checked_add is used in recursive functions like
    /// split_with_fee. If it returns Some(Amount::ZERO) instead of the actual sum,
    /// the recursion would never terminate.
    ///
    /// Mutant testing: Kills mutations that replace the implementation with
    /// `Some(Default::default())`, which would cause infinite loops in split_with_fee
    /// at line 198 where it recursively calls itself with incremented amounts.
    #[test]
    fn test_checked_add_returns_correct_value() {
        let amount1 = Amount::from(100);
        let amount2 = Amount::from(50);

        let result = amount1.checked_add(amount2);
        assert_eq!(result, Some(Amount::from(150)));

        let amount1 = Amount::from(1);
        let amount2 = Amount::from(1);

        let result = amount1.checked_add(amount2);
        assert_eq!(result, Some(Amount::from(2)));
        assert_ne!(result, Some(Amount::ZERO));

        let amount1 = Amount::from(1000);
        let amount2 = Amount::from(337);

        let result = amount1.checked_add(amount2);
        assert_eq!(result, Some(Amount::from(1337)));
    }

    /// Tests that checked_add returns None on overflow.
    #[test]
    fn test_checked_add_overflow() {
        let amount1 = Amount::from(u64::MAX);
        let amount2 = Amount::from(1);

        let result = amount1.checked_add(amount2);
        assert!(result.is_none());
    }

    /// Tests that try_sum correctly computes the total sum of amounts.
    ///
    /// This is critical because try_sum is used in loops like split_targeted at line 130
    /// to track progress. If it returns Ok(Amount::ZERO) instead of the actual sum,
    /// the loop condition `parts_total.eq(self)` would never be true, causing an infinite loop.
    ///
    /// Mutant testing: Kills mutations that replace the implementation with
    /// `Ok(Default::default())`, which would cause infinite loops.
    #[test]
    fn test_try_sum_returns_correct_value() {
        let amounts = vec![Amount::from(10), Amount::from(20), Amount::from(30)];
        let result = Amount::try_sum(amounts).unwrap();
        assert_eq!(result, Amount::from(60));
        assert_ne!(result, Amount::ZERO);

        let amounts = vec![Amount::from(1), Amount::from(1), Amount::from(1)];
        let result = Amount::try_sum(amounts).unwrap();
        assert_eq!(result, Amount::from(3));

        let amounts = vec![Amount::from(100)];
        let result = Amount::try_sum(amounts).unwrap();
        assert_eq!(result, Amount::from(100));

        let empty: Vec<Amount> = vec![];
        let result = Amount::try_sum(empty).unwrap();
        assert_eq!(result, Amount::ZERO);
    }

    /// Tests that try_sum returns error on overflow.
    #[test]
    fn test_try_sum_overflow() {
        let amounts = vec![Amount::from(u64::MAX), Amount::from(1)];
        let result = Amount::try_sum(amounts);
        assert!(result.is_err());
    }

    /// Tests that split returns a non-empty vec with actual values, not defaults.
    ///
    /// The split function is used in split_targeted's while loop (line 122).
    /// If split returns an empty vec or vec with Amount::ZERO when it shouldn't,
    /// the loop that extends parts with split results would never make progress,
    /// causing an infinite loop.
    ///
    /// Mutant testing: Kills mutations that replace split with `vec![]` or
    /// `vec![Default::default()]` which would cause infinite loops.
    #[test]
    fn test_split_returns_correct_values() {
        let fee_and_amounts = (0, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

        let amount = Amount::from(11);
        let result = amount.split(&fee_and_amounts).unwrap();
        assert!(!result.is_empty());
        assert_eq!(Amount::try_sum(result.iter().copied()).unwrap(), amount);

        let amount = Amount::from(255);
        let result = amount.split(&fee_and_amounts).unwrap();
        assert!(!result.is_empty());
        assert_eq!(Amount::try_sum(result.iter().copied()).unwrap(), amount);

        let amount = Amount::from(7);
        let result = amount.split(&fee_and_amounts).unwrap();
        assert_eq!(
            result,
            vec![Amount::from(4), Amount::from(2), Amount::from(1)]
        );
        for r in &result {
            assert_ne!(*r, Amount::ZERO);
        }
    }

    /// Tests that split produces correct decomposition for standard keysets.
    ///
    /// Verifies that the greedy algorithm correctly decomposes amounts
    /// using the available denominations.
    #[test]
    fn test_split_modulo_operation() {
        let fee_and_amounts = (0, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();

        let amount = Amount::from(15);
        let result = amount.split(&fee_and_amounts).unwrap();

        assert_eq!(
            result,
            vec![
                Amount::from(8),
                Amount::from(4),
                Amount::from(2),
                Amount::from(1)
            ]
        );

        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, amount);
    }

    /// Tests that split returns an error when the amount cannot be represented
    /// with the available denominations.
    #[test]
    fn test_split_cannot_represent_amount() {
        // Only denomination 32 available
        let fee_and_amounts: FeeAndAmounts = (0, vec![32]).into();

        // 100 cannot be exactly represented: 100 / 32 = 3, remainder 4
        // Result: [32, 32, 32] = 96, missing 4
        let amount = Amount::from(100);
        let result = amount.split(&fee_and_amounts);
        assert!(result.is_err());
        match result {
            Err(Error::CannotSplitAmount(requested, got)) => {
                assert_eq!(requested, 100);
                assert_eq!(got, 96); // Three 32s = 96, remainder 4 cannot be represented
            }
            _ => panic!("Expected CannotSplitAmount error"),
        }

        // 32 can be exactly represented
        let amount = Amount::from(32);
        let result = amount.split(&fee_and_amounts);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), vec![Amount::from(32)]);

        // 64 can now be represented as two 32s
        let amount = Amount::from(64);
        let result = amount.split(&fee_and_amounts);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), vec![Amount::from(32), Amount::from(32)]);

        // Missing denominations: only have 32 and 64, trying to split 100
        // 100 / 64 = 1, remainder 36
        // 36 / 32 = 1, remainder 4
        // Result: [64, 32] = 96, missing 4
        let fee_and_amounts: FeeAndAmounts = (0, vec![32, 64]).into();
        let amount = Amount::from(100);
        let result = amount.split(&fee_and_amounts);
        assert!(result.is_err());
        match result {
            Err(Error::CannotSplitAmount(requested, got)) => {
                assert_eq!(requested, 100);
                assert_eq!(got, 96);
            }
            _ => panic!("Expected CannotSplitAmount error"),
        }
    }

    #[test]
    fn test_split_amount_exceeds_keyset_capacity() {
        // Keyset with only denomination 32 — amount 100 leaves remainder 4
        // which cannot be represented, so split fails
        let fee_and_amounts: FeeAndAmounts = (0, vec![32]).into();

        let amount = Amount::from(100);
        let result = amount.split(&fee_and_amounts);
        assert!(result.is_err());
        match result {
            Err(Error::CannotSplitAmount(requested, got)) => {
                assert_eq!(requested, 100);
                // 100 / 32 = 3 with remainder 4, so got = 96
                assert_eq!(got, 96);
            }
            _ => panic!("Expected CannotSplitAmount error, got {:?}", result),
        }

        // Keyset {4, 16} — amount 50 leaves remainder 2
        // 50 / 16 = 3 remainder 2, 2 / 4 = 0 → got = 48
        let fee_and_amounts: FeeAndAmounts = (0, vec![4, 16]).into();
        let amount = Amount::from(50);
        let result = amount.split(&fee_and_amounts);
        assert!(result.is_err());
        match result {
            Err(Error::CannotSplitAmount(requested, got)) => {
                assert_eq!(requested, 50);
                assert_eq!(got, 48);
            }
            _ => panic!("Expected CannotSplitAmount error, got {:?}", result),
        }
    }

    /// Tests that From<u64> correctly converts values to Amount.
    ///
    /// This conversion is used throughout the codebase including in loops and split operations.
    /// If it returns Default::default() (Amount::ZERO) instead of the actual value,
    /// it can cause infinite loops where amounts are being accumulated or compared.
    ///
    /// Mutant testing: Kills mutations that replace From<u64> with `Default::default()`.
    #[test]
    fn test_from_u64_returns_correct_value() {
        let amount = Amount::from(100u64);
        assert_eq!(amount, Amount::from(100));
        assert_ne!(amount, Amount::ZERO);

        let amount = Amount::from(1u64);
        assert_eq!(amount, Amount::from(1));
        assert_eq!(amount, Amount::ONE);

        let amount = Amount::from(1337u64);
        assert_eq!(amount.to_u64(), 1337);
    }

    /// Tests that checked_mul returns the correct product value.
    ///
    /// This is critical for any multiplication operations. If it returns None
    /// or Some(Amount::ZERO) instead of the actual product, calculations will be wrong.
    ///
    /// Mutant testing: Kills mutations that replace checked_mul with None or Some(Default::default()).
    #[test]
    fn test_checked_mul_returns_correct_value() {
        let amount1 = Amount::from(10);
        let amount2 = Amount::from(5);
        let result = amount1.checked_mul(amount2);
        assert_eq!(result, Some(Amount::from(50)));
        assert_ne!(result, None);
        assert_ne!(result, Some(Amount::ZERO));

        let amount1 = Amount::from(100);
        let amount2 = Amount::from(20);
        let result = amount1.checked_mul(amount2);
        assert_eq!(result, Some(Amount::from(2000)));
        assert_ne!(result, Some(Amount::ZERO));

        let amount1 = Amount::from(7);
        let amount2 = Amount::from(13);
        let result = amount1.checked_mul(amount2);
        assert_eq!(result, Some(Amount::from(91)));

        // Test multiplication by zero
        let amount1 = Amount::from(100);
        let amount2 = Amount::ZERO;
        let result = amount1.checked_mul(amount2);
        assert_eq!(result, Some(Amount::ZERO));

        // Test multiplication by one
        let amount1 = Amount::from(42);
        let amount2 = Amount::ONE;
        let result = amount1.checked_mul(amount2);
        assert_eq!(result, Some(Amount::from(42)));

        // Test overflow
        let amount1 = Amount::from(u64::MAX);
        let amount2 = Amount::from(2);
        let result = amount1.checked_mul(amount2);
        assert!(result.is_none());
    }

    /// Tests that checked_div returns the correct quotient value.
    ///
    /// This is critical for division operations. If it returns None or
    /// Some(Amount::ZERO) instead of the actual quotient, calculations will be wrong.
    ///
    /// Mutant testing: Kills mutations that replace checked_div with None or Some(Default::default()).
    #[test]
    fn test_checked_div_returns_correct_value() {
        let amount1 = Amount::from(100);
        let amount2 = Amount::from(5);
        let result = amount1.checked_div(amount2);
        assert_eq!(result, Some(Amount::from(20)));
        assert_ne!(result, None);
        assert_ne!(result, Some(Amount::ZERO));

        let amount1 = Amount::from(1000);
        let amount2 = Amount::from(10);
        let result = amount1.checked_div(amount2);
        assert_eq!(result, Some(Amount::from(100)));
        assert_ne!(result, Some(Amount::ZERO));

        let amount1 = Amount::from(91);
        let amount2 = Amount::from(7);
        let result = amount1.checked_div(amount2);
        assert_eq!(result, Some(Amount::from(13)));

        // Test division by one
        let amount1 = Amount::from(42);
        let amount2 = Amount::ONE;
        let result = amount1.checked_div(amount2);
        assert_eq!(result, Some(Amount::from(42)));

        // Test integer division (truncation)
        let amount1 = Amount::from(10);
        let amount2 = Amount::from(3);
        let result = amount1.checked_div(amount2);
        assert_eq!(result, Some(Amount::from(3)));

        // Test division by zero
        let amount1 = Amount::from(100);
        let amount2 = Amount::ZERO;
        let result = amount1.checked_div(amount2);
        assert!(result.is_none());
    }

    /// Tests that Amount::convert_unit returns the correct converted value.
    ///
    /// This is critical for unit conversions. If it returns Ok(Amount::ZERO)
    /// instead of the actual converted value, all conversions will be wrong.
    ///
    /// Mutant testing: Kills mutations that replace convert_unit with Ok(Default::default()).
    #[test]
    fn test_convert_unit_returns_correct_value() {
        let amount = Amount::from(1000);
        let result = amount
            .convert_unit(&CurrencyUnit::Sat, &CurrencyUnit::Msat)
            .unwrap();
        assert_eq!(result, Amount::from(1_000_000));
        assert_ne!(result, Amount::ZERO);

        let amount = Amount::from(5000);
        let result = amount
            .convert_unit(&CurrencyUnit::Msat, &CurrencyUnit::Sat)
            .unwrap();
        assert_eq!(result, Amount::from(5));
        assert_ne!(result, Amount::ZERO);

        let amount = Amount::from(123);
        let result = amount
            .convert_unit(&CurrencyUnit::Sat, &CurrencyUnit::Sat)
            .unwrap();
        assert_eq!(result, Amount::from(123));

        let amount = Amount::from(456);
        let result = amount
            .convert_unit(&CurrencyUnit::Usd, &CurrencyUnit::Usd)
            .unwrap();
        assert_eq!(result, Amount::from(456));

        let amount = Amount::from(789);
        let result = amount
            .convert_unit(&CurrencyUnit::Eur, &CurrencyUnit::Eur)
            .unwrap();
        assert_eq!(result, Amount::from(789));

        // Test invalid conversion
        let amount = Amount::from(100);
        let result = amount.convert_unit(&CurrencyUnit::Sat, &CurrencyUnit::Eur);
        assert!(result.is_err());
    }

    /// Tests that Amount::to_i64() returns the correct value.
    ///
    /// Mutant testing: Kills mutations that replace the return value with:
    /// - None
    /// - Some(0)
    /// - Some(1)
    /// - Some(-1)
    ///
    /// Also catches mutation that replaces <= with > in the comparison.
    #[test]
    fn test_amount_to_i64_returns_correct_value() {
        // Test with value 100 (catches None, Some(0), Some(1), Some(-1) mutations)
        let amount = Amount::from(100);
        let result = amount.to_i64();
        assert_eq!(result, Some(100));
        assert!(result.is_some());
        assert_ne!(result, Some(0));
        assert_ne!(result, Some(1));
        assert_ne!(result, Some(-1));

        // Test with value 1000 (catches all constant mutations)
        let amount = Amount::from(1000);
        let result = amount.to_i64();
        assert_eq!(result, Some(1000));
        assert_ne!(result, None);
        assert_ne!(result, Some(0));
        assert_ne!(result, Some(1));
        assert_ne!(result, Some(-1));

        // Test with value 2 (specifically catches Some(1) mutation)
        let amount = Amount::from(2);
        let result = amount.to_i64();
        assert_eq!(result, Some(2));
        assert_ne!(result, Some(1));

        // Test with i64::MAX (should return Some(i64::MAX))
        // This catches the <= vs > mutation: if <= becomes >, this would return None
        let amount = Amount::from(i64::MAX as u64);
        let result = amount.to_i64();
        assert_eq!(result, Some(i64::MAX));
        assert!(result.is_some());

        // Test with i64::MAX + 1 (should return None)
        // This is the boundary case for the <= comparison
        let amount = Amount::from(i64::MAX as u64 + 1);
        let result = amount.to_i64();
        assert!(result.is_none());

        // Test with u64::MAX (should return None)
        let amount = Amount::from(u64::MAX);
        let result = amount.to_i64();
        assert!(result.is_none());

        // Edge case: 0 should return Some(0)
        let amount = Amount::from(0);
        let result = amount.to_i64();
        assert_eq!(result, Some(0));

        // Edge case: 1 should return Some(1)
        let amount = Amount::from(1);
        let result = amount.to_i64();
        assert_eq!(result, Some(1));
    }

    /// Tests the boundary condition for Amount::to_i64() at i64::MAX.
    ///
    /// This specifically tests the <= vs > mutation in the condition
    /// `if self.0 <= i64::MAX as u64`.
    #[test]
    fn test_amount_to_i64_boundary() {
        // Exactly at i64::MAX - should succeed
        let at_max = Amount::from(i64::MAX as u64);
        assert!(at_max.to_i64().is_some());
        assert_eq!(at_max.to_i64().unwrap(), i64::MAX);

        // One above i64::MAX - should fail
        let above_max = Amount::from(i64::MAX as u64 + 1);
        assert!(above_max.to_i64().is_none());

        // One below i64::MAX - should succeed
        let below_max = Amount::from(i64::MAX as u64 - 1);
        assert!(below_max.to_i64().is_some());
        assert_eq!(below_max.to_i64().unwrap(), i64::MAX - 1);
    }

    /// Tests Amount::from_i64 returns the correct value.
    ///
    /// Mutant testing: Catches mutations that:
    /// - Replace return with None
    /// - Replace return with Some(Default::default())
    /// - Replace >= with < in the condition
    #[test]
    fn test_amount_from_i64() {
        // Positive value - should return Some with correct value
        let result = Amount::from_i64(100);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), Amount::from(100));
        assert_ne!(result, None);
        assert_ne!(result, Some(Amount::ZERO));

        // Zero - boundary case for >= vs <
        // If >= becomes <, this would return None instead of Some
        let result = Amount::from_i64(0);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), Amount::ZERO);

        // Negative value - should return None
        let result = Amount::from_i64(-1);
        assert!(result.is_none());

        let result = Amount::from_i64(-100);
        assert!(result.is_none());

        // Large positive value
        let result = Amount::from_i64(i64::MAX);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), Amount::from(i64::MAX as u64));
        assert_ne!(result, Some(Amount::ZERO));

        // Value 1 - catches Some(Default::default()) mutation
        let result = Amount::from_i64(1);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), Amount::ONE);
        assert_ne!(result, Some(Amount::ZERO));
    }

    // Phase 2 tests: Amount<CurrencyUnit> methods

    #[test]
    fn test_amount_with_currency_unit() {
        let amount = Amount::new(1000, CurrencyUnit::Sat);
        assert_eq!(amount.value(), 1000);
        assert_eq!(amount.unit(), &CurrencyUnit::Sat);
    }

    #[test]
    fn test_amount_new_with_custom_unit() {
        let custom_unit = CurrencyUnit::Custom("BTC".into());
        let amount = Amount::new(50, custom_unit.clone());

        assert_eq!(amount.value(), 50);
        assert_eq!(amount.unit(), &custom_unit);
    }

    #[test]
    fn test_amount_into_parts() {
        let amount = Amount::new(1234, CurrencyUnit::Msat);
        let (value, unit) = amount.into_parts();

        assert_eq!(value, 1234);
        assert_eq!(unit, CurrencyUnit::Msat);
    }

    #[test]
    fn test_amount_with_unit_conversion() {
        let untyped: Amount<()> = Amount::from(100);
        let typed = untyped.with_unit(CurrencyUnit::Sat);

        assert_eq!(typed.value(), 100);
        assert_eq!(typed.unit(), &CurrencyUnit::Sat);
    }

    #[test]
    fn test_amount_with_unit_all_variants() {
        let untyped = Amount::from(500);

        let sat = untyped.with_unit(CurrencyUnit::Sat);
        assert_eq!(sat.unit(), &CurrencyUnit::Sat);

        let msat = untyped.with_unit(CurrencyUnit::Msat);
        assert_eq!(msat.unit(), &CurrencyUnit::Msat);

        let usd = untyped.with_unit(CurrencyUnit::Usd);
        assert_eq!(usd.unit(), &CurrencyUnit::Usd);

        let eur = untyped.with_unit(CurrencyUnit::Eur);
        assert_eq!(eur.unit(), &CurrencyUnit::Eur);

        let custom = untyped.with_unit(CurrencyUnit::Custom("TEST".into()));
        assert_eq!(custom.unit(), &CurrencyUnit::Custom("TEST".into()));
    }

    #[test]
    fn test_typed_amount_is_clone_not_copy() {
        let amount = Amount::new(100, CurrencyUnit::Sat);
        let cloned = amount.clone();
        // If this compiles, Clone works. Cannot test Copy directly without moving.
        assert_eq!(cloned.value(), 100);
        assert_eq!(cloned.unit(), &CurrencyUnit::Sat);
    }

    // Phase 3 tests: Protocol types verification

    #[test]
    fn test_untyped_amount_is_copy() {
        // Verify Amount<()> is Copy (required for protocol types)
        let amount: Amount<()> = Amount::from(100);
        let copy1 = amount;
        let copy2 = amount; // Should not move - verifies Copy
        assert_eq!(copy1, copy2);
    }

    #[test]
    fn test_amount_serialization_transparent() {
        // Verify Amount<()> serializes as just the number (protocol compatibility)
        let amount = Amount::from(1234);
        let json = serde_json::to_string(&amount).unwrap();
        assert_eq!(json, "1234");

        // Verify deserialization works
        let deserialized: Amount<()> = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, Amount::from(1234));
    }

    #[test]
    fn test_typed_amount_serialization() {
        // Verify Amount<CurrencyUnit> also serializes as just the number
        let amount = Amount::new(5678, CurrencyUnit::Sat);
        let json = serde_json::to_string(&amount).unwrap();
        assert_eq!(json, "5678");

        // Note: Cannot deserialize Amount<CurrencyUnit> directly
        // Unit must come from context (e.g., keyset)
    }

    #[test]
    fn test_protocol_type_pattern() {
        // Simulate protocol type usage pattern

        // Protocol layer: Amount<()> is Copy and serializes transparently
        let protocol_amount: Amount<()> = Amount::from(1000);
        let _copied = protocol_amount; // Copy works

        // Application layer: Convert to typed when needed
        let typed = protocol_amount.with_unit(CurrencyUnit::Sat);
        assert_eq!(typed.value(), 1000);

        // Back to protocol: Extract value
        let back_to_protocol = Amount::from(typed.value());
        assert_eq!(back_to_protocol, protocol_amount);
    }

    // Phase 4 tests: Unit-aware arithmetic

    #[test]
    fn test_typed_amount_checked_add() {
        let a = Amount::new(100, CurrencyUnit::Sat);
        let b = Amount::new(50, CurrencyUnit::Sat);

        let sum = a.checked_add(&b).unwrap();
        assert_eq!(sum.value(), 150);
        assert_eq!(sum.unit(), &CurrencyUnit::Sat);
    }

    #[test]
    fn test_typed_amount_add_unit_mismatch() {
        let sat = Amount::new(100, CurrencyUnit::Sat);
        let msat = Amount::new(100, CurrencyUnit::Msat);

        let result = sat.checked_add(&msat);
        assert!(result.is_err());

        match result.unwrap_err() {
            Error::UnitMismatch(u1, u2) => {
                assert_eq!(u1, CurrencyUnit::Sat);
                assert_eq!(u2, CurrencyUnit::Msat);
            }
            _ => panic!("Expected UnitMismatch error"),
        }
    }

    #[test]
    fn test_typed_amount_checked_sub() {
        let a = Amount::new(100, CurrencyUnit::Sat);
        let b = Amount::new(30, CurrencyUnit::Sat);

        let diff = a.checked_sub(&b).unwrap();
        assert_eq!(diff.value(), 70);
        assert_eq!(diff.unit(), &CurrencyUnit::Sat);
    }

    #[test]
    fn test_typed_amount_sub_unit_mismatch() {
        let sat = Amount::new(100, CurrencyUnit::Sat);
        let usd = Amount::new(30, CurrencyUnit::Usd);

        let result = sat.checked_sub(&usd);
        assert!(result.is_err());
    }

    #[test]
    fn test_typed_amount_convert_to() {
        // Sat to Msat
        let sat = Amount::new(1000, CurrencyUnit::Sat);
        let msat = sat.convert_to(&CurrencyUnit::Msat).unwrap();
        assert_eq!(msat.value(), 1_000_000);
        assert_eq!(msat.unit(), &CurrencyUnit::Msat);

        // Msat to Sat
        let msat = Amount::new(5000, CurrencyUnit::Msat);
        let sat = msat.convert_to(&CurrencyUnit::Sat).unwrap();
        assert_eq!(sat.value(), 5);
        assert_eq!(sat.unit(), &CurrencyUnit::Sat);

        // Same unit (optimization check)
        let sat = Amount::new(100, CurrencyUnit::Sat);
        let same = sat.convert_to(&CurrencyUnit::Sat).unwrap();
        assert_eq!(same.value(), 100);
        assert_eq!(same.unit(), &CurrencyUnit::Sat);
    }

    #[test]
    fn test_typed_amount_convert_invalid() {
        let sat = Amount::new(100, CurrencyUnit::Sat);
        let result = sat.convert_to(&CurrencyUnit::Eur);
        assert!(result.is_err());

        match result.unwrap_err() {
            Error::CannotConvertUnits => {}
            _ => panic!("Expected CannotConvertUnits error"),
        }
    }

    #[test]
    fn test_typed_amount_add_overflow() {
        let a = Amount::new(u64::MAX, CurrencyUnit::Sat);
        let b = Amount::new(1, CurrencyUnit::Sat);

        let result = a.checked_add(&b);
        assert!(result.is_err());

        match result.unwrap_err() {
            Error::AmountOverflow => {}
            _ => panic!("Expected AmountOverflow error"),
        }
    }

    #[test]
    fn test_typed_amount_sub_underflow() {
        let a = Amount::new(50, CurrencyUnit::Sat);
        let b = Amount::new(100, CurrencyUnit::Sat);

        let result = a.checked_sub(&b);
        assert!(result.is_err());

        match result.unwrap_err() {
            Error::AmountOverflow => {} // Underflow also returns AmountOverflow
            _ => panic!("Expected AmountOverflow error"),
        }
    }

    // Phase 5 tests: PartialOrd behavior for Amount<CurrencyUnit>

    /// Tests that equality works correctly for typed amounts with the same unit.
    #[test]
    fn test_typed_amount_equality_same_unit() {
        let a = Amount::new(100, CurrencyUnit::Sat);
        let b = Amount::new(100, CurrencyUnit::Sat);

        assert_eq!(a, b);
        assert!(a == b);

        let c = Amount::new(50, CurrencyUnit::Sat);
        assert_ne!(a, c);
        assert!(a != c);
    }

    /// Tests that equality returns false for typed amounts with different units.
    #[test]
    fn test_typed_amount_equality_different_units() {
        let sat = Amount::new(100, CurrencyUnit::Sat);
        let msat = Amount::new(100, CurrencyUnit::Msat);

        // Same value, different units - should NOT be equal
        assert_ne!(sat, msat);
        assert!(sat != msat);

        let usd = Amount::new(100, CurrencyUnit::Usd);
        assert_ne!(sat, usd);
        assert_ne!(msat, usd);
    }

    /// Tests that comparison operators work correctly for typed amounts with the same unit.
    #[test]
    fn test_typed_amount_comparison_same_unit() {
        let small = Amount::new(50, CurrencyUnit::Sat);
        let large = Amount::new(100, CurrencyUnit::Sat);

        // Greater than
        assert!(large > small);
        assert!(small <= large);

        // Less than
        assert!(small < large);
        assert!(large >= small);

        // Greater than or equal
        assert!(large >= small);
        assert!(large >= Amount::new(100, CurrencyUnit::Sat));

        // Less than or equal
        assert!(small <= large);
        assert!(small <= Amount::new(50, CurrencyUnit::Sat));

        // partial_cmp returns Some
        assert_eq!(large.partial_cmp(&small), Some(std::cmp::Ordering::Greater));
        assert_eq!(small.partial_cmp(&large), Some(std::cmp::Ordering::Less));
        assert_eq!(
            small.partial_cmp(&Amount::new(50, CurrencyUnit::Sat)),
            Some(std::cmp::Ordering::Equal)
        );
    }

    /// Tests that partial_cmp returns None for typed amounts with different units.
    /// This ensures that comparisons between different units are not accidentally valid.
    #[test]
    fn test_typed_amount_comparison_different_units_returns_none() {
        let sat = Amount::new(100, CurrencyUnit::Sat);
        let msat = Amount::new(50, CurrencyUnit::Msat);

        // partial_cmp should return None for different units
        assert_eq!(sat.partial_cmp(&msat), None);
        assert_eq!(msat.partial_cmp(&sat), None);

        // Different unit combinations
        let usd = Amount::new(100, CurrencyUnit::Usd);
        assert_eq!(sat.partial_cmp(&usd), None);
        assert_eq!(usd.partial_cmp(&sat), None);

        let eur = Amount::new(100, CurrencyUnit::Eur);
        assert_eq!(usd.partial_cmp(&eur), None);

        let custom = Amount::new(100, CurrencyUnit::Custom("BTC".into()));
        assert_eq!(sat.partial_cmp(&custom), None);
    }

    /// Tests that comparison operators return false when comparing different units.
    /// Since partial_cmp returns None, all comparisons should be false.
    #[test]
    fn test_typed_amount_comparison_operators_different_units() {
        let sat = Amount::new(100, CurrencyUnit::Sat);
        let msat = Amount::new(50, CurrencyUnit::Msat);

        // When partial_cmp returns None:
        // - > returns false
        // - < returns false
        // - >= returns false
        // - <= returns false

        assert!(sat.partial_cmp(&msat).is_none());
        assert!(msat.partial_cmp(&sat).is_none());

        // Even with same value, different units should return false
        let sat100 = Amount::new(100, CurrencyUnit::Sat);
        let msat100 = Amount::new(100, CurrencyUnit::Msat);

        assert!(sat100.partial_cmp(&msat100).is_none());
    }

    /// Tests that Amount<()> (untyped) has total ordering and implements Ord.
    #[test]
    fn test_untyped_amount_has_total_ordering() {
        use std::cmp::Ordering;

        let a: Amount<()> = Amount::from(50);
        let b: Amount<()> = Amount::from(100);
        let c: Amount<()> = Amount::from(50);

        // Ord::cmp is available for Amount<()>
        assert_eq!(a.cmp(&b), Ordering::Less);
        assert_eq!(b.cmp(&a), Ordering::Greater);
        assert_eq!(a.cmp(&c), Ordering::Equal);

        // PartialOrd returns Some (total ordering)
        assert_eq!(a.partial_cmp(&b), Some(Ordering::Less));
        assert_eq!(b.partial_cmp(&a), Some(Ordering::Greater));
        assert_eq!(a.partial_cmp(&c), Some(Ordering::Equal));
    }

    /// Tests that Amount<()> can be sorted (requires Ord).
    #[test]
    fn test_untyped_amount_sorting() {
        let mut amounts: Vec<Amount<()>> = vec![
            Amount::from(100),
            Amount::from(25),
            Amount::from(75),
            Amount::from(50),
        ];

        amounts.sort();

        assert_eq!(
            amounts,
            vec![
                Amount::from(25),
                Amount::from(50),
                Amount::from(75),
                Amount::from(100),
            ]
        );
    }

    #[test]
    fn test_amount_currency_unit_to_i64() {
        let amount = Amount::new(100, CurrencyUnit::Sat);
        assert_eq!(amount.to_i64(), Some(100));

        let amount = Amount::new(i64::MAX as u64, CurrencyUnit::Sat);
        assert_eq!(amount.to_i64(), Some(i64::MAX));

        let amount = Amount::new(i64::MAX as u64 + 1, CurrencyUnit::Sat);
        assert_eq!(amount.to_i64(), None);

        let amount = Amount::new(0, CurrencyUnit::Sat);
        assert_eq!(amount.to_i64(), Some(0));

        let amount = Amount::new(1, CurrencyUnit::Sat);
        assert_eq!(amount.to_i64(), Some(1));
    }

    #[test]
    fn test_display_with_unit() {
        let amount = Amount::new(100, CurrencyUnit::Sat);
        assert_eq!(amount.display_with_unit(), "100 sat");

        let amount = Amount::new(50, CurrencyUnit::Msat);
        assert_eq!(amount.display_with_unit(), "50 msat");

        let amount = Amount::new(100, CurrencyUnit::Usd);
        assert_eq!(amount.display_with_unit(), "100 usd");

        let amount = Amount::new(123, CurrencyUnit::Custom("BTC".into()));
        assert_eq!(amount.display_with_unit(), "123 btc");
    }

    /// Tests that saturating_sub correctly subtracts amounts without underflow.
    ///
    /// This is critical for any saturating subtraction operations. If it returns
    /// Default::default() (Amount::ZERO) always, or changes the comparison or
    /// subtraction operation, calculations will be wrong.
    ///
    /// Mutant testing: Kills mutations that:
    /// - Replace saturating_sub with Default::default()
    /// - Replace > with ==, <, or >= in the comparison
    /// - Replace - with + or / in the subtraction
    #[test]
    fn test_saturating_sub_normal_case() {
        // Normal subtraction: larger - smaller
        let amount1 = Amount::from(100);
        let amount2 = Amount::from(30);
        let result = amount1.saturating_sub(amount2);
        assert_eq!(result, Amount::from(70));
        assert_ne!(result, Amount::ZERO);

        // Another normal case
        let amount1 = Amount::from(1000);
        let amount2 = Amount::from(1);
        let result = amount1.saturating_sub(amount2);
        assert_eq!(result, Amount::from(999));

        // Edge case: subtraction resulting in 1
        let amount1 = Amount::from(2);
        let amount2 = Amount::from(1);
        let result = amount1.saturating_sub(amount2);
        assert_eq!(result, Amount::from(1));
        assert_ne!(result, Amount::ZERO);
    }

    /// Tests that saturating_sub returns ZERO when subtracting a larger amount.
    ///
    /// This catches mutations that change the comparison operator (>, ==, <, >=)
    /// or that don't return ZERO on underflow.
    #[test]
    fn test_saturating_sub_saturates_at_zero() {
        // Subtracting larger from smaller should return ZERO
        let amount1 = Amount::from(30);
        let amount2 = Amount::from(100);
        let result = amount1.saturating_sub(amount2);
        assert_eq!(result, Amount::ZERO);
        assert_ne!(result, Amount::from(30)); // Should not be the original value

        // Another case
        let amount1 = Amount::from(5);
        let amount2 = Amount::from(10);
        let result = amount1.saturating_sub(amount2);
        assert_eq!(result, Amount::ZERO);

        // Edge case: subtracting from zero
        let amount1 = Amount::ZERO;
        let amount2 = Amount::from(1);
        let result = amount1.saturating_sub(amount2);
        assert_eq!(result, Amount::ZERO);
    }

    /// Tests that saturating_sub returns ZERO when amounts are equal.
    ///
    /// This is a boundary case that catches comparison operator mutations.
    #[test]
    fn test_saturating_sub_equal_amounts() {
        // Equal amounts should return ZERO (other > self is false when equal)
        let amount1 = Amount::from(100);
        let amount2 = Amount::from(100);
        let result = amount1.saturating_sub(amount2);
        assert_eq!(result, Amount::ZERO);

        // Another equal case
        let amount1 = Amount::from(1);
        let amount2 = Amount::from(1);
        let result = amount1.saturating_sub(amount2);
        assert_eq!(result, Amount::ZERO);

        // Edge case: both zero
        let result = Amount::ZERO.saturating_sub(Amount::ZERO);
        assert_eq!(result, Amount::ZERO);
    }

    /// Tests that saturating_sub handles the edge case where other == self + 1.
    ///
    /// This catches the mutation where `>` is replaced with `>=`.
    /// If `other == self + 1`, then `other > self` is true, so we should return ZERO.
    /// But if changed to `other >= self`, it would incorrectly return 1.
    #[test]
    fn test_saturating_sub_edge_case_other_greater_by_one() {
        // When other is exactly one greater than self
        let amount1 = Amount::from(10);
        let amount2 = Amount::from(11); // amount2 = amount1 + 1
        let result = amount1.saturating_sub(amount2);
        // Should saturate to ZERO since other > self
        assert_eq!(result, Amount::ZERO);

        // Another case: subtracting 2 from 1
        let amount1 = Amount::from(1);
        let amount2 = Amount::from(2);
        let result = amount1.saturating_sub(amount2);
        assert_eq!(result, Amount::ZERO);

        // Edge case with zero: subtracting 1 from 0
        let amount1 = Amount::ZERO;
        let amount2 = Amount::from(1);
        let result = amount1.saturating_sub(amount2);
        assert_eq!(result, Amount::ZERO);
    }

    // =========================================================================
    // Tests for restricted/non-standard keysets (denomination reuse required)
    // =========================================================================
    //
    // These tests document the correct behavior for keysets where denominations
    // must be used more than once (e.g., a keyset with only denomination 1).
    // The current split() algorithm uses modulo which limits each denomination
    // to at most one use, causing CannotSplitAmount errors for these cases.

    /// Tests split() with a single-denomination keyset {1}.
    /// This is the exact scenario from the xsr mint bug where only denomination 1
    /// is available. Amounts > 1 require reusing the denomination multiple times.
    #[test]
    fn test_split_single_denomination_keyset() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1]).into();

        // Amount 1: trivially works (single use of denomination 1)
        let result = Amount::from(1).split(&fee_and_amounts).unwrap();
        assert_eq!(result, vec![Amount::from(1)]);

        // Amount 2: requires denomination 1 used twice
        let result = Amount::from(2).split(&fee_and_amounts).unwrap();
        assert_eq!(result, vec![Amount::from(1), Amount::from(1)]);

        // Amount 5: requires denomination 1 used five times
        let result = Amount::from(5).split(&fee_and_amounts).unwrap();
        assert_eq!(result, vec![Amount::from(1); 5]);

        // Amount 10: requires denomination 1 used ten times
        let result = Amount::from(10).split(&fee_and_amounts).unwrap();
        assert_eq!(result, vec![Amount::from(1); 10]);
    }

    /// Tests split() when a denomination must be reused with a two-denomination keyset {1, 5}.
    /// Amount 10 requires denomination 5 used twice, which the modulo approach cannot do.
    #[test]
    fn test_split_denomination_reuse_required() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1, 5]).into();

        // Amount 5: single use of denomination 5
        let result = Amount::from(5).split(&fee_and_amounts).unwrap();
        assert_eq!(result, vec![Amount::from(5)]);

        // Amount 10: requires denomination 5 used twice (10 % 5 = 0 discards remainder)
        let result = Amount::from(10).split(&fee_and_amounts).unwrap();
        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(10));
        assert_eq!(result, vec![Amount::from(5), Amount::from(5)]);

        // Amount 12: requires [5, 5, 1, 1]
        let result = Amount::from(12).split(&fee_and_amounts).unwrap();
        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(12));
        assert_eq!(
            result,
            vec![
                Amount::from(5),
                Amount::from(5),
                Amount::from(1),
                Amount::from(1),
            ]
        );
    }

    /// Tests split() with non-power-of-two denominations {1, 3, 5}.
    /// The greedy algorithm should still produce correct (if not optimal) results.
    #[test]
    fn test_split_non_power_of_two_keyset() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1, 3, 5]).into();

        // Amount 6: greedy takes 5, remainder 1 -> [5, 1]
        let result = Amount::from(6).split(&fee_and_amounts).unwrap();
        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(6));

        // Amount 9: greedy takes 5, remainder 4, takes 3, remainder 1 -> [5, 3, 1]
        let result = Amount::from(9).split(&fee_and_amounts).unwrap();
        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(9));

        // Amount 10: greedy takes 5, remainder 5, takes 5 -> [5, 5]
        // This fails with modulo because 10 % 5 = 0 after first take
        let result = Amount::from(10).split(&fee_and_amounts).unwrap();
        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(10));

        // Amount 15: greedy takes 5 three times -> [5, 5, 5]
        let result = Amount::from(15).split(&fee_and_amounts).unwrap();
        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(15));
    }

    /// Tests split() with a sparse keyset {1, 8} that has a gap between denominations.
    /// Amounts like 3 require multiple uses of denomination 1.
    #[test]
    fn test_split_sparse_power_of_two_keyset() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1, 8]).into();

        // Amount 3: no denomination 2 or 4, so needs [1, 1, 1]
        let result = Amount::from(3).split(&fee_and_amounts).unwrap();
        assert_eq!(result, vec![Amount::from(1); 3]);

        // Amount 9: takes 8, remainder 1 -> [8, 1]
        let result = Amount::from(9).split(&fee_and_amounts).unwrap();
        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(9));
        assert_eq!(result, vec![Amount::from(8), Amount::from(1)]);

        // Amount 17: needs [8, 8, 1]
        let result = Amount::from(17).split(&fee_and_amounts).unwrap();
        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(17));
        assert_eq!(
            result,
            vec![Amount::from(8), Amount::from(8), Amount::from(1)]
        );
    }

    /// Tests split() with a partial power-of-two keyset {1, 4, 16} (missing 2 and 8).
    /// Some amounts require denomination reuse to fill gaps.
    #[test]
    fn test_split_partial_power_of_two_keyset() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1, 4, 16]).into();

        // Amount 2: no denomination 2, needs [1, 1]
        let result = Amount::from(2).split(&fee_and_amounts).unwrap();
        assert_eq!(result, vec![Amount::from(1), Amount::from(1)]);

        // Amount 5: takes 4, remainder 1 -> [4, 1]
        let result = Amount::from(5).split(&fee_and_amounts).unwrap();
        assert_eq!(result, vec![Amount::from(4), Amount::from(1)]);

        // Amount 6: takes 4, remainder 2, needs two 1s -> [4, 1, 1]
        let result = Amount::from(6).split(&fee_and_amounts).unwrap();
        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(6));
        assert_eq!(
            result,
            vec![Amount::from(4), Amount::from(1), Amount::from(1)]
        );

        // Amount 20: takes 16, remainder 4 -> [16, 4]
        let result = Amount::from(20).split(&fee_and_amounts).unwrap();
        assert_eq!(result, vec![Amount::from(16), Amount::from(4)]);

        // Amount 8: no denomination 8, needs [4, 4]
        let result = Amount::from(8).split(&fee_and_amounts).unwrap();
        assert_eq!(result, vec![Amount::from(4), Amount::from(4)]);
    }

    /// Tests split() with a large amount on a single-denomination keyset {1}.
    /// Should produce many proofs of denomination 1.
    #[test]
    fn test_split_large_amount_single_denomination() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1]).into();

        let result = Amount::from(100).split(&fee_and_amounts).unwrap();
        assert_eq!(result.len(), 100);
        assert!(result.iter().all(|a| *a == Amount::from(1)));
        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(100));
    }

    /// Tests split() with amount 0. Should return an empty vec since no proofs are needed.
    #[test]
    fn test_split_zero_amount() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1]).into();

        let result = Amount::from(0).split(&fee_and_amounts).unwrap();
        assert!(result.is_empty());

        // Also with standard keyset
        let fee_and_amounts = (0, (0..32).map(|x| 2u64.pow(x)).collect::<Vec<_>>()).into();
        let result = Amount::from(0).split(&fee_and_amounts).unwrap();
        assert!(result.is_empty());
    }

    // =========================================================================
    // split_targeted() tests for restricted keysets
    // =========================================================================

    /// Tests split_targeted() with SplitTarget::None on a single-denomination keyset {1}.
    /// Should behave identically to split().
    #[test]
    fn test_split_targeted_none_single_denomination() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1]).into();

        let result = Amount::from(5)
            .split_targeted(&SplitTarget::None, &fee_and_amounts)
            .unwrap();
        assert_eq!(result, vec![Amount::from(1); 5]);

        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(5));
    }

    /// Tests split_targeted() with SplitTarget::Value(1) on a single-denomination keyset {1}.
    /// Requesting proofs of value 1 with only denomination 1 available.
    #[test]
    fn test_split_targeted_value_single_denomination() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1]).into();

        let result = Amount::from(5)
            .split_targeted(&SplitTarget::Value(Amount::from(1)), &fee_and_amounts)
            .unwrap();
        assert_eq!(result, vec![Amount::from(1); 5]);

        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(5));
    }

    /// Tests split_targeted() with SplitTarget::Values on a single-denomination keyset {1}.
    /// Specifying partial values, with the remainder split into 1s.
    #[test]
    fn test_split_targeted_values_single_denomination() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1]).into();

        // Request 3 out of 5 as explicit values, remainder should be split as [1, 1]
        let target = SplitTarget::Values(vec![Amount::from(1), Amount::from(1), Amount::from(1)]);
        let result = Amount::from(5)
            .split_targeted(&target, &fee_and_amounts)
            .unwrap();

        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(5));
        assert_eq!(result, vec![Amount::from(1); 5]);
    }

    /// Tests split_targeted() with SplitTarget::Value on a keyset {1, 5}.
    /// Requesting proofs of value 5 for amount 15 should produce three 5s.
    #[test]
    fn test_split_targeted_value_restricted_keyset() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1, 5]).into();

        let result = Amount::from(15)
            .split_targeted(&SplitTarget::Value(Amount::from(5)), &fee_and_amounts)
            .unwrap();

        let total = Amount::try_sum(result.iter().copied()).unwrap();
        assert_eq!(total, Amount::from(15));
        assert_eq!(
            result,
            vec![Amount::from(5), Amount::from(5), Amount::from(5)]
        );
    }

    /// Tests split_targeted() with SplitTarget::Value(0).
    /// A zero target value is invalid and must not enter the targeted split loop.
    #[test]
    fn test_split_targeted_value_zero_errors() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![1, 2, 4, 8, 16, 32]).into();

        let result =
            Amount::from(10).split_targeted(&SplitTarget::Value(Amount::ZERO), &fee_and_amounts);

        assert!(matches!(result, Err(Error::InvalidAmount(_))));
    }

    // =========================================================================
    // split_with_fee() tests for restricted keysets
    // =========================================================================

    /// Tests split_with_fee() on a single-denomination keyset {1} with fees.
    /// Must produce enough proofs to cover the amount plus the per-proof fee.
    #[test]
    fn test_split_with_fee_single_denomination() {
        let fee_and_amounts: FeeAndAmounts = (100, vec![1]).into();

        let amount = Amount::from(5);
        let result = amount.split_with_fee(&fee_and_amounts).unwrap();

        let total = Amount::try_sum(result.iter().copied()).unwrap();
        let total_fee_ppk = (result.len() as u64) * fee_and_amounts.fee;
        let total_fee = Amount::from(total_fee_ppk.div_ceil(1000));

        // The split must cover amount + fees
        assert!(
            total >= amount.checked_add(total_fee).unwrap(),
            "Split total {} should be >= amount {} + fee {}",
            total,
            amount,
            total_fee
        );

        // All proofs should be denomination 1
        assert!(result.iter().all(|a| *a == Amount::from(1)));
    }

    // =========================================================================
    // Regression test for the exact reported bug
    // =========================================================================

    /// Regression test: xsr mint keyset with only denomination 1.
    /// Minting amount 2 failed with CannotSplitAmount(2, 1) because the split
    /// algorithm could only use each denomination once via the modulo approach.
    #[test]
    fn test_split_xsr_mint_keyset_regression() {
        // This exactly reproduces the xsr mint's keyset: only one key for denomination 1
        let fee_and_amounts: FeeAndAmounts = (0, vec![1]).into();

        // This is the exact error case: CannotSplitAmount(2, 1)
        let amount = Amount::from(2);
        let result = amount.split(&fee_and_amounts);
        assert!(
            result.is_ok(),
            "split(2) with keyset {{1}} should succeed but got: {:?}",
            result.err()
        );
        let proofs = result.unwrap();
        assert_eq!(proofs, vec![Amount::from(1), Amount::from(1)]);

        // Also verify that a typical mint amount (e.g., 5 xsr) works
        let amount = Amount::from(5);
        let result = amount.split(&fee_and_amounts);
        assert!(
            result.is_ok(),
            "split(5) with keyset {{1}} should succeed but got: {:?}",
            result.err()
        );
        let proofs = result.unwrap();
        assert_eq!(proofs.len(), 5);
        assert_eq!(
            Amount::try_sum(proofs.iter().copied()).unwrap(),
            Amount::from(5)
        );
    }

    /// A keyset may advertise a zero denomination. Dividing by it panics, so
    /// the split rejects the keyset instead of trusting it.
    #[test]
    fn test_split_rejects_zero_denomination() {
        let fee_and_amounts: FeeAndAmounts = (0, vec![0, 1, 2]).into();

        assert!(matches!(
            Amount::from(3).split(&fee_and_amounts),
            Err(Error::InvalidAmount(_))
        ));
    }
}
