//! Round Shotgun float and currency values using decimal rather than binary arithmetic.

use std::str::FromStr;

use bigdecimal::{BigDecimal, RoundingMode, ToPrimitive};
use serde_json::Number;

use super::read::ReadError;

/// Round a finite JSON number to the source field's decimal precision.
pub(super) fn round(value: &Number, data_type: &str) -> Result<f64, ReadError> {
    let finite = value
        .as_f64()
        .filter(|number| number.is_finite())
        .ok_or_else(|| ReadError::Fault("Decimal value must be finite".to_owned()))?;
    if finite == 0.0 {
        return Ok(finite);
    }
    let scale = if data_type == "currency" { 2 } else { 6 };
    let number = BigDecimal::from_str(&value.to_string())
        .map_err(|_| ReadError::Fault("Invalid decimal value".to_owned()))?;
    number
        .with_scale_round(scale, RoundingMode::HalfUp)
        .to_f64()
        .filter(|number| number.is_finite())
        .ok_or_else(|| ReadError::Fault("Rounded decimal value is out of range".to_owned()))
}
