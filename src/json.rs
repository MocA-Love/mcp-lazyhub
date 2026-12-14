//! Just enough JSON for a message relay, using only the standard library.
//!
//! Values are kept as their exact source text. A message is a list of top-level fields whose
//! values stay raw, so whatever the hub does not touch is forwarded byte for byte.
//! Validation is iterative, so deeply nested input cannot overflow the stack.

/// Skip one JSON value starting at `i` (after whitespace). Returns the index just past it.
fn skip_value(s: &[u8], mut i: usize) -> Option<usize> {
    let mut stack: Vec<u8> = Vec::new(); // b'{' or b'['
    i = ws(s, i);
    loop {
        // parse a value at i
        match *s.get(i)? {
            b'{' => {
                i = ws(s, i + 1);
                if s.get(i) == Some(&b'}') {
                    i += 1;
                } else {
                    stack.push(b'{');
                    i = expect_key(s, i)?;
                    continue;
                }
            }
            b'[' => {
                i = ws(s, i + 1);
                if s.get(i) == Some(&b']') {
                    i += 1;
                } else {
                    stack.push(b'[');
                    continue;
                }
            }
            b'"' => i = skip_string(s, i)?,
            b't' => i = lit(s, i, b"true")?,
            b'f' => i = lit(s, i, b"false")?,
            b'n' => i = lit(s, i, b"null")?,
            b'-' | b'0'..=b'9' => i = skip_number(s, i)?,
            _ => return None,
        }
        // after a value: close containers or continue with the next element
        loop {
            let Some(&top) = stack.last() else { return Some(i) };
            i = ws(s, i);
            match (*s.get(i)?, top) {
                (b',', b'{') => {
                    i = expect_key(s, ws(s, i + 1))?;
                    break;
                }
                (b',', b'[') => {
                    i = ws(s, i + 1);
                    break;
                }
                (b'}', b'{') | (b']', b'[') => {
                    stack.pop();
                    i += 1;
                }
                _ => return None,
            }
        }
    }
}

/// Parse `"key" :` and return the index of the value that follows.
fn expect_key(s: &[u8], i: usize) -> Option<usize> {
    if s.get(i) != Some(&b'"') {
        return None;
    }
    let i = ws(s, skip_string(s, i)?);
    if s.get(i) != Some(&b':') {
        return None;
    }
    Some(ws(s, i + 1))
}

fn ws(s: &[u8], mut i: usize) -> usize {
    while matches!(s.get(i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        i += 1;
    }
    i
}

fn lit(s: &[u8], i: usize, word: &[u8]) -> Option<usize> {
    s[i..].starts_with(word).then_some(i + word.len())
}

fn skip_string(s: &[u8], mut i: usize) -> Option<usize> {
    i += 1; // opening quote
    loop {
        match *s.get(i)? {
            b'"' => return Some(i + 1),
            b'\\' => match *s.get(i + 1)? {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => i += 2,
                b'u' => {
                    let hex = s.get(i + 2..i + 6)?;
                    if !hex.iter().all(u8::is_ascii_hexdigit) {
                        return None;
                    }
                    i += 6;
                }
                _ => return None,
            },
            c if c < 0x20 => return None,
            _ => i += 1,
        }
    }
}

fn skip_number(s: &[u8], mut i: usize) -> Option<usize> {
    if s.get(i) == Some(&b'-') {
        i += 1;
    }
    match *s.get(i)? {
        b'0' => i += 1,
        b'1'..=b'9' => {
            while matches!(s.get(i), Some(b'0'..=b'9')) {
                i += 1;
            }
        }
        _ => return None,
    }
    if s.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while matches!(s.get(i), Some(b'0'..=b'9')) {
            i += 1;
        }
        if i == start {
            return None;
        }
    }
    if matches!(s.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(s.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let start = i;
        while matches!(s.get(i), Some(b'0'..=b'9')) {
            i += 1;
        }
        if i == start {
            return None;
        }
    }
    Some(i)
}

/// True if `raw` is exactly one valid JSON value (surrounding whitespace allowed).
pub fn valid(raw: &str) -> bool {
    let s = raw.as_bytes();
    matches!(skip_value(s, 0), Some(end) if ws(s, end) == s.len())
}

/// Decode a JSON string literal. `raw` must be a valid string value.
pub fn decode_str(raw: &str) -> Option<String> {
    let s = raw.trim().as_bytes();
    if s.first() != Some(&b'"') || skip_string(s, 0)? != s.len() {
        return None;
    }
    let body = &s[1..s.len() - 1];
    let mut out: Vec<u8> = Vec::with_capacity(body.len());
    let mut i = 0;
    while i < body.len() {
        if body[i] != b'\\' {
            out.push(body[i]);
            i += 1;
            continue;
        }
        let c = body[i + 1];
        i += 2;
        let ch = match c {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            _ => {
                let hi = u16::from_str_radix(std::str::from_utf8(&body[i..i + 4]).ok()?, 16).ok()?;
                i += 4;
                let mut units = vec![hi];
                if (0xD800..0xDC00).contains(&hi) && body.get(i..i + 2) == Some(b"\\u") {
                    let lo = u16::from_str_radix(std::str::from_utf8(&body[i + 2..i + 6]).ok()?, 16).ok()?;
                    if (0xDC00..0xE000).contains(&lo) {
                        units.push(lo);
                        i += 6;
                    }
                }
                let decoded = String::from_utf16_lossy(&units);
                out.extend_from_slice(decoded.as_bytes());
                continue;
            }
        };
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }
    String::from_utf8(out).ok()
}

/// Encode a string as a JSON literal (non-ASCII kept as UTF-8, like ensure_ascii=False).
pub fn encode_str(v: &str) -> String {
    let mut out = String::with_capacity(v.len() + 2);
    out.push('"');
    for c in v.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The fields of a JSON object as (decoded key, raw value). None if `raw` is not an object.
pub fn fields(raw: &str) -> Option<Vec<(String, String)>> {
    let s = raw.as_bytes();
    let mut i = ws(s, 0);
    if s.get(i) != Some(&b'{') {
        return None;
    }
    let mut out = Vec::new();
    i = ws(s, i + 1);
    if s.get(i) == Some(&b'}') {
        return (ws(s, i + 1) == s.len()).then_some(out);
    }
    loop {
        if s.get(i) != Some(&b'"') {
            return None;
        }
        let kend = skip_string(s, i)?;
        let key = decode_str(&raw[i..kend])?;
        i = ws(s, kend);
        if s.get(i) != Some(&b':') {
            return None;
        }
        let vstart = ws(s, i + 1);
        let vend = skip_value(s, vstart)?;
        // a repeated key keeps the last value, as Python's json does
        out.retain(|(k, _)| k != &key);
        out.push((key, raw[vstart..vend].to_string()));
        i = ws(s, vend);
        match s.get(i) {
            Some(b',') => i = ws(s, i + 1),
            Some(b'}') => return (ws(s, i + 1) == s.len()).then_some(out),
            _ => return None,
        }
    }
}

/// The items of a JSON array as raw values. None if `raw` is not an array.
pub fn items(raw: &str) -> Option<Vec<String>> {
    let s = raw.as_bytes();
    let mut i = ws(s, 0);
    if s.get(i) != Some(&b'[') {
        return None;
    }
    let mut out = Vec::new();
    i = ws(s, i + 1);
    if s.get(i) == Some(&b']') {
        return Some(out);
    }
    loop {
        let end = skip_value(s, i)?;
        out.push(raw[i..end].to_string());
        i = ws(s, end);
        match s.get(i) {
            Some(b',') => i = ws(s, i + 1),
            Some(b']') => return Some(out),
            _ => return None,
        }
    }
}

/// A canonical form for use as a map key: strings re-encoded, everything else without whitespace.
pub fn key(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with('"') {
        if let Some(s) = decode_str(t) {
            return encode_str(&s);
        }
    }
    compact(t)
}

pub fn compact(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_str = false;
    let mut esc = false;
    for c in raw.chars() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

/// Python truthiness of a JSON value.
pub fn truthy(raw: Option<&str>) -> bool {
    let Some(t) = raw.map(str::trim) else { return false };
    match t.as_bytes().first() {
        None => false,
        Some(b'n') | Some(b'f') => false,
        Some(b't') => true,
        Some(b'"') => t.len() > 2,
        Some(b'[') => items(t).is_some_and(|v| !v.is_empty()),
        Some(b'{') => fields(t).is_some_and(|v| !v.is_empty()),
        _ => t.parse::<f64>().map_or(true, |f| f != 0.0),
    }
}

/// Semantic equality: objects compare without regard to key order. Very deep documents are
/// compared by their compact text instead, so a hostile server cannot overflow the stack.
pub fn equal(a: &str, b: &str) -> bool {
    const MAX_DEPTH: usize = 64;
    if depth(a) > MAX_DEPTH || depth(b) > MAX_DEPTH {
        return compact(a) == compact(b);
    }
    deep_canon(a) == deep_canon(b)
}

/// Deepest nesting of arrays and objects, without recursion.
fn depth(raw: &str) -> usize {
    let (mut d, mut max, mut in_str, mut esc) = (0usize, 0usize, false, false);
    for c in raw.bytes() {
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            continue;
        }
        match c {
            b'"' => in_str = true,
            b'{' | b'[' => {
                d += 1;
                max = max.max(d);
            }
            b'}' | b']' => d = d.saturating_sub(1),
            _ => {}
        }
    }
    max
}

fn deep_canon(raw: &str) -> String {
    if let Some(mut f) = fields(raw) {
        f.sort_by(|x, y| x.0.cmp(&y.0));
        let inner: Vec<String> = f.iter().map(|(k, v)| format!("{}:{}", encode_str(k), deep_canon(v))).collect();
        return format!("{{{}}}", inner.join(","));
    }
    if let Some(v) = items(raw) {
        let inner: Vec<String> = v.iter().map(|x| deep_canon(x)).collect();
        return format!("[{}]", inner.join(","));
    }
    key(raw)
}

/// A JSON object kept as ordered (key, raw value) pairs.
#[derive(Clone, Debug, Default)]
pub struct Obj(pub Vec<(String, String)>);

impl Obj {
    pub fn parse(raw: &str) -> Option<Obj> {
        fields(raw).map(Obj)
    }
    pub fn parse_or_empty(raw: Option<&str>) -> Obj {
        raw.and_then(Obj::parse).unwrap_or_default()
    }
    pub fn get(&self, k: &str) -> Option<&str> {
        self.0.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.as_str())
    }
    pub fn has(&self, k: &str) -> bool {
        self.0.iter().any(|(kk, _)| kk == k)
    }
    pub fn str(&self, k: &str) -> Option<String> {
        self.get(k).and_then(decode_str)
    }
    pub fn obj(&self, k: &str) -> Obj {
        Obj::parse_or_empty(self.get(k))
    }
    pub fn with(&self, k: &str, v: impl Into<String>) -> Obj {
        let mut out = self.clone();
        let v = v.into();
        match out.0.iter_mut().find(|(kk, _)| kk == k) {
            Some(slot) => slot.1 = v,
            None => out.0.push((k.to_string(), v)),
        }
        out
    }
    pub fn raw(&self) -> String {
        let inner: Vec<String> = self.0.iter().map(|(k, v)| format!("{}:{}", encode_str(k), v)).collect();
        format!("{{{}}}", inner.join(","))
    }
    pub fn line(&self) -> Vec<u8> {
        let mut s = self.raw();
        s.push('\n');
        s.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_raw_values() {
        let o = Obj::parse(r#"{"id": 1.50, "params": {"a": [1, {"b": "\u00e9"}]}, "x": null}"#).unwrap();
        assert_eq!(o.get("id"), Some("1.50"));
        assert_eq!(o.get("params"), Some(r#"{"a": [1, {"b": "\u00e9"}]}"#));
        assert_eq!(o.with("id", "\"hub-1\"").raw(), r#"{"id":"hub-1","params":{"a": [1, {"b": "\u00e9"}]},"x":null}"#);
    }

    #[test]
    fn rejects_invalid() {
        for bad in ["{", "{\"a\":}", "[1,]", "{\"a\":1,}", "\"\u{1}\"", "01", "1.", "tru", "{\"a\" 1}", "[1 2]"] {
            assert!(!valid(bad), "{bad}");
        }
        for good in ["{}", "[]", "0", "-1.5e+3", "\"\\ud83d\\ude00\"", "{\"a\":[{},[]]}", " null "] {
            assert!(valid(good), "{good}");
        }
    }

    #[test]
    fn deep_nesting_does_not_overflow() {
        let deep = "[".repeat(1_000_000) + &"]".repeat(1_000_000);
        assert!(valid(&deep));
        let obj = "{\"a\":".repeat(5000) + "1" + &"}".repeat(5000);
        assert!(equal(&obj, &obj));
    }

    #[test]
    fn keys_and_truthiness() {
        assert_eq!(key("\"\\u0041\""), "\"A\"");
        assert_eq!(key(" 5 "), "5");
        assert!(!truthy(Some("\"\"")) && !truthy(Some("0")) && !truthy(Some("{}")) && !truthy(None));
        assert!(truthy(Some("\"c\"")) && truthy(Some("[0]")));
        assert!(equal(r#"{"a":1,"b":[2]}"#, r#"{"b": [2], "a": 1}"#));
        assert_eq!(decode_str(r#""\ud83d\ude00 é""#).unwrap(), "😀 é");
    }
}

#[cfg(test)]
mod compact_tests {
    #[test]
    fn compact_keeps_strings() {
        let raw = "{\n  \"a\": \"x  y\",\n  \"b\": [1, 2]\n}";
        assert_eq!(super::compact(raw), r#"{"a":"x  y","b":[1,2]}"#);
    }
}
