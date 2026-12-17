//! JSON boundaries shared with earlier MusicDL releases.

use serde_json::Value;

/// Write integral media measurements in their original JSON number form.
pub fn legacy_number_spelling(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(legacy_number_spelling),
        Value::Object(fields) => fields.values_mut().for_each(legacy_number_spelling),
        Value::Number(number) if number.is_f64() => {
            if let Some(integer) = number
                .as_f64()
                .filter(|value| value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0)
            {
                *number = (integer as i64).into();
            }
        }
        _ => {}
    }
}
