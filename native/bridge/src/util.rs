//! Small helpers shared by the bridge modules.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Formats milliseconds since the epoch like JavaScript's `toISOString`.
pub fn iso_from_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86400);
    let rest = secs.rem_euclid(86400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z", rest / 3600, rest % 3600 / 60, rest % 60)
}

pub fn iso_now() -> String {
    iso_from_ms(now_ms() as i64)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::getrandom(&mut bytes).expect("the system random source failed");
    bytes
}

/// A random version 4 UUID in lowercase, like `crypto.randomUUID`.
pub fn uuid_v4() -> String {
    let mut b = random_bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex(&b);
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// JavaScript truthiness.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `a || b` for JSON values.
pub fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if truthy(a) {
        a
    } else {
        b
    }
}

pub fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object().and_then(|o| o.get(key))
}

pub fn get_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    get(value, key).and_then(Value::as_str)
}

/// `t.status?.state` and friends.
pub fn status_field<'a>(terminal: &'a Value, key: &str) -> Option<&'a str> {
    get(terminal, "status").and_then(|s| get_str(s, key))
}

pub fn object(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    value.as_object_mut().unwrap()
}

/// Length in UTF-16 code units, which is what JavaScript's `length` counts.
pub fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Characters JavaScript's `trim` removes: Unicode white space plus the BOM.
pub fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// `Number.isSafeInteger` for a JSON value.
pub fn safe_integer(value: Option<&Value>) -> Option<i64> {
    const MAX: f64 = 9007199254740991.0;
    let number = value?.as_number()?;
    if let Some(i) = number.as_i64() {
        return (i.unsigned_abs() <= MAX as u64).then_some(i);
    }
    let f = number.as_f64()?;
    (f.fract() == 0.0 && f.abs() <= MAX).then_some(f as i64)
}

/// The same number JSON-equal to JavaScript's: integral floats print as integers.
pub fn js_number(value: &Value) -> Value {
    match value.as_f64() {
        Some(f) if value.is_f64() && f.fract() == 0.0 && f.abs() <= 9007199254740991.0 => Value::from(f as i64),
        _ => value.clone(),
    }
}

/// Last path segment, splitting on both separators, like the bridge did in JavaScript.
pub fn last_segment(path: &str) -> Option<String> {
    path.replace('\\', "/").split('/').filter(|s| !s.is_empty()).last().map(str::to_string)
}

pub fn machine_of(address: &str) -> &str {
    address.split_once('/').map_or("", |(machine, _)| machine)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_matches_javascript() {
        assert_eq!(iso_from_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_from_ms(7), "1970-01-01T00:00:00.007Z");
        assert_eq!(iso_from_ms(1767268800000), "2026-01-01T12:00:00.000Z");
        assert_eq!(iso_from_ms(951782400123), "2000-02-29T00:00:00.123Z");
    }

    #[test]
    fn uuid_has_the_version_layout() {
        let id = uuid_v4();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
    }
}
