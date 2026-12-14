//! Just enough TOML to read `[[mcp_servers]]` entries (Mistral Vibe), using only std.
//!
//! Values are converted to JSON text so the rest of lazyhub can treat them like the
//! JSON-based tools. Unsupported syntax makes the reader give up instead of guessing.

use crate::json::encode_str;

/// The `[[NAME]]` array-of-tables entries as JSON objects, in file order. A sub-table
/// `[NAME.sub]` belongs to the entry above it.
pub fn array_of_tables(text: &str, name: &str) -> Result<Vec<String>, String> {
    let mut entries: Vec<Vec<(String, String)>> = Vec::new();
    // where key = value lines go: None (elsewhere), Some((entry index, sub-table name))
    let mut target: Option<(usize, Option<String>)> = None;
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let t = strip_comment(line).trim().to_string();
        if t.is_empty() {
            continue;
        }
        if let Some(inner) = t.strip_prefix("[[").and_then(|r| r.strip_suffix("]]")) {
            if inner.trim() == name {
                entries.push(Vec::new());
                target = Some((entries.len() - 1, None));
            } else {
                target = None;
            }
            continue;
        }
        if let Some(inner) = t.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            let inner = inner.trim();
            target = match (inner.strip_prefix(&format!("{name}.")), entries.len()) {
                (Some(sub), n) if n > 0 => Some((n - 1, Some(sub.trim().to_string()))),
                _ => None,
            };
            continue;
        }
        let Some((key, value)) = t.split_once('=') else { continue };
        let key = unquote_key(key.trim());
        // a value may continue over several lines (multi-line arrays)
        let mut value = value.trim().to_string();
        while !balanced(&value) {
            match lines.next() {
                Some(next) => {
                    value.push(' ');
                    value.push_str(strip_comment(next).trim());
                }
                None => return Err(format!("unterminated value for {key}")),
            }
        }
        let json = value_to_json(&value).ok_or_else(|| format!("unsupported TOML value for {key}: {value}"))?;
        // `env.TOKEN = "x"` inside an entry is the same as `[mcp_servers.env]` + `TOKEN = "x"`
        let (key, target) = match (&target, key.split_once('.')) {
            (Some((i, None)), Some((sub, rest))) if !rest.contains('.') => {
                (unquote_key(rest.trim()), Some((*i, Some(unquote_key(sub.trim())))))
            }
            _ => (key, target.clone()),
        };
        match &target {
            Some((i, None)) => entries[*i].push((key, json)),
            Some((i, Some(sub))) => {
                let sub = sub.clone();
                let fields = &mut entries[*i];
                let existing = fields.iter().position(|(k, _)| *k == sub);
                let mut obj = existing.map(|p| fields.remove(p).1).unwrap_or_else(|| "{}".into());
                obj.pop(); // drop "}"
                if obj.len() > 1 {
                    obj.push(',');
                }
                obj.push_str(&format!("{}:{json}}}", encode_str(&key)));
                fields.push((sub, obj));
            }
            None => {
                if key == name && value.trim_start().starts_with('[') && value.trim() != "[]" {
                    return Err(format!("`{name} = [...]` written inline is not supported"));
                }
            }
        }
    }
    Ok(entries
        .into_iter()
        .map(|fields| {
            let inner: Vec<String> = fields.iter().map(|(k, v)| format!("{}:{v}", encode_str(k))).collect();
            format!("{{{}}}", inner.join(","))
        })
        .collect())
}

fn unquote_key(k: &str) -> String {
    let b = k.as_bytes();
    if b.len() >= 2 && (b[0] == b'"' || b[0] == b'\'') && b[b.len() - 1] == b[0] {
        k[1..k.len() - 1].to_string()
    } else {
        k.to_string()
    }
}

/// Remove a trailing comment, leaving '#' inside strings alone.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut esc = false;
    for (i, c) in line.char_indices() {
        match quote {
            Some(q) => {
                if esc {
                    esc = false;
                } else if c == '\\' && q == '"' {
                    esc = true;
                } else if c == q {
                    quote = None;
                }
            }
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return &line[..i],
            None => {}
        }
    }
    line
}

/// True when brackets and braces outside strings are closed.
fn balanced(v: &str) -> bool {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut esc = false;
    for c in v.chars() {
        match quote {
            Some(q) => {
                if esc {
                    esc = false;
                } else if c == '\\' && q == '"' {
                    esc = true;
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                '[' | '{' => depth += 1,
                ']' | '}' => depth -= 1,
                _ => {}
            },
        }
    }
    depth <= 0 && quote.is_none()
}

fn value_to_json(v: &str) -> Option<String> {
    let mut p = P { s: v.trim().as_bytes(), i: 0 };
    let out = p.value()?;
    p.ws();
    (p.i == p.s.len()).then_some(out)
}

struct P<'a> {
    s: &'a [u8],
    i: usize,
}

impl P<'_> {
    fn ws(&mut self) {
        while matches!(self.s.get(self.i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }
    fn value(&mut self) -> Option<String> {
        self.ws();
        match *self.s.get(self.i)? {
            b'"' => self.basic_string(),
            b'\'' => {
                let start = self.i + 1;
                let end = start + self.s[start..].iter().position(|&c| c == b'\'')?;
                self.i = end + 1;
                Some(encode_str(std::str::from_utf8(&self.s[start..end]).ok()?))
            }
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                loop {
                    self.ws();
                    if self.s.get(self.i) == Some(&b']') {
                        self.i += 1;
                        return Some(format!("[{}]", items.join(",")));
                    }
                    items.push(self.value()?);
                    self.ws();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {}
                        _ => return None,
                    }
                }
            }
            b'{' => {
                self.i += 1;
                let mut fields = Vec::new();
                loop {
                    self.ws();
                    if self.s.get(self.i) == Some(&b'}') {
                        self.i += 1;
                        return Some(format!("{{{}}}", fields.join(",")));
                    }
                    let start = self.i;
                    while self.i < self.s.len() && self.s[self.i] != b'=' {
                        self.i += 1;
                    }
                    let key = unquote_key(std::str::from_utf8(&self.s[start..self.i]).ok()?.trim());
                    self.i += 1;
                    let v = self.value()?;
                    fields.push(format!("{}:{v}", encode_str(&key)));
                    self.ws();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {}
                        _ => return None,
                    }
                }
            }
            _ => {
                let start = self.i;
                while self.i < self.s.len() && !matches!(self.s[self.i], b',' | b']' | b'}' | b' ' | b'\t') {
                    self.i += 1;
                }
                let word = std::str::from_utf8(&self.s[start..self.i]).ok()?;
                match word {
                    "true" | "false" => Some(word.to_string()),
                    w if w.replace('_', "").parse::<f64>().is_ok_and(|f| f.is_finite()) && !w.contains(['i', 'n']) => {
                        Some(w.replace('_', ""))
                    }
                    _ => None,
                }
            }
        }
    }
    fn basic_string(&mut self) -> Option<String> {
        self.i += 1;
        let mut out = String::new();
        loop {
            let c = *self.s.get(self.i)?;
            self.i += 1;
            match c {
                b'"' => return Some(encode_str(&out)),
                b'\\' => {
                    let e = *self.s.get(self.i)?;
                    self.i += 1;
                    match e {
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'u' | b'U' => {
                            let n = if e == b'u' { 4 } else { 8 };
                            let hex = std::str::from_utf8(self.s.get(self.i..self.i + n)?).ok()?;
                            self.i += n;
                            out.push(char::from_u32(u32::from_str_radix(hex, 16).ok()?)?);
                        }
                        _ => return None,
                    }
                }
                _ => {
                    // copy a whole UTF-8 sequence
                    let start = self.i - 1;
                    let mut end = self.i;
                    while end < self.s.len() && (self.s[end] & 0xC0) == 0x80 {
                        end += 1;
                    }
                    out.push_str(std::str::from_utf8(&self.s[start..end]).ok()?);
                    self.i = end;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_vibe_servers() {
        let text = r#"
model = "x"
mcp_servers = []

[[mcp_servers]]
name = "demo" # a comment
transport = "stdio"
command = "python3"
args = [
    "-I",
    "/x/f.py", # path
]
startup_timeout_sec = 30

[mcp_servers.env]
K = "v #not a comment"

[[mcp_servers]]
name = 'web'
transport = "http"
url = "https://example.com"
env = { A = "1", "B" = 'two' }

[other]
name = "ignored"
"#;
        let got = array_of_tables(text, "mcp_servers").unwrap();
        assert_eq!(
            got[0],
            r#"{"name":"demo","transport":"stdio","command":"python3","args":["-I","/x/f.py"],"startup_timeout_sec":30,"env":{"K":"v #not a comment"}}"#
        );
        assert_eq!(got[1], r#"{"name":"web","transport":"http","url":"https://example.com","env":{"A":"1","B":"two"}}"#);
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn reads_dotted_keys_and_refuses_non_finite_numbers() {
        let got = array_of_tables("[[mcp_servers]]\nname = \"a\"\nenv.TOKEN = \"x\"\n", "mcp_servers").unwrap();
        assert_eq!(got[0], r#"{"name":"a","env":{"TOKEN":"x"}}"#);
        assert!(array_of_tables("[[mcp_servers]]\nname = \"a\"\nstartup_timeout_sec = inf\n", "mcp_servers").is_err());
    }

    #[test]
    fn refuses_inline_arrays_with_entries() {
        assert!(array_of_tables("mcp_servers = [{ name = \"a\" }]", "mcp_servers").is_err());
    }
}

/// A JSON value written as TOML (strings, numbers, booleans, arrays, inline tables).
pub fn json_to_toml(raw: &str) -> Option<String> {
    let t = raw.trim();
    if let Some(s) = crate::json::decode_str(t) {
        let mut out = String::from("\"");
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\t' => out.push_str("\\t"),
                '\r' => out.push_str("\\r"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
        return Some(out);
    }
    if let Some(items) = crate::json::items(t) {
        let parts: Option<Vec<String>> = items.iter().map(|i| json_to_toml(i)).collect();
        return Some(format!("[{}]", parts?.join(", ")));
    }
    if let Some(fields) = crate::json::fields(t) {
        let parts: Option<Vec<String>> =
            fields.iter().map(|(k, v)| json_to_toml(v).map(|v| format!("{} = {v}", json_to_toml(&encode_str(k)).unwrap()))).collect();
        return Some(format!("{{ {} }}", parts?.join(", ")));
    }
    match t {
        "true" | "false" => Some(t.to_string()),
        "null" => None,
        n if n.parse::<f64>().is_ok() => Some(n.to_string()),
        _ => None,
    }
}

/// Insert `key = value` lines into the `[[NAME]]` entry whose `name` is `entry`, right after
/// its header. Returns None if the entry is not found.
pub fn insert_into_entry(text: &str, table: &str, entry: &str, lines_to_add: &[String]) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + lines_to_add.len());
    let mut i = 0;
    let mut done = false;
    while i < lines.len() {
        let line = lines[i];
        out.push(line.to_string());
        if !done && strip_comment(line).trim() == format!("[[{table}]]") {
            // look ahead in this entry for its name
            let mut j = i + 1;
            let mut ours = false;
            while j < lines.len() && !strip_comment(lines[j]).trim().starts_with('[') {
                if let Some((k, v)) = strip_comment(lines[j]).split_once('=') {
                    if unquote_key(k.trim()) == "name" {
                        ours = value_to_json(v.trim()).and_then(|n| crate::json::decode_str(&n)).as_deref() == Some(entry);
                    }
                }
                j += 1;
            }
            if ours {
                out.extend(lines_to_add.iter().cloned());
                done = true;
            }
        }
        i += 1;
    }
    done.then(|| {
        let mut s = out.join("\n");
        if text.ends_with('\n') {
            s.push('\n');
        }
        s
    })
}

#[cfg(test)]
mod write_tests {
    use super::*;

    #[test]
    fn writes_values_back() {
        assert_eq!(json_to_toml(r#"["a","b\"c"]"#).unwrap(), r#"["a", "b\"c"]"#);
        assert_eq!(json_to_toml(r#"{"K":"v","n":2}"#).unwrap(), r#"{ "K" = "v", "n" = 2 }"#);
        let text = "[[mcp_servers]]\nname = \"a\"\ncommand = \"x\"\n\n[[mcp_servers]]\nname = \"b\"\n";
        let got = insert_into_entry(text, "mcp_servers", "b", &["disabled_tools = [\"t\"]".into()]).unwrap();
        assert_eq!(got, "[[mcp_servers]]\nname = \"a\"\ncommand = \"x\"\n\n[[mcp_servers]]\ndisabled_tools = [\"t\"]\nname = \"b\"\n");
        let back = array_of_tables(&got, "mcp_servers").unwrap();
        assert_eq!(back[1], r#"{"disabled_tools":["t"],"name":"b"}"#);
    }
}

// ---- `[TABLE.NAME]` tables (Codex's `[mcp_servers.NAME]`)

/// A key as TOML writes it: bare when it can be, quoted otherwise.
pub fn key(name: &str) -> String {
    if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        name.to_string()
    } else {
        json_to_toml(&encode_str(name)).unwrap_or_else(|| format!("{name:?}"))
    }
}

/// Split a dotted header like `mcp_servers."a.b".env` into its keys.
fn header_keys(inner: &str) -> Option<Vec<String>> {
    let mut keys = Vec::new();
    let mut rest = inner.trim();
    while !rest.is_empty() {
        let (k, after) = if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"')?;
            (r[..end].to_string(), &r[end + 1..])
        } else if let Some(r) = rest.strip_prefix('\'') {
            let end = r.find('\'')?;
            (r[..end].to_string(), &r[end + 1..])
        } else {
            let end = rest.find('.').unwrap_or(rest.len());
            (rest[..end].trim().to_string(), &rest[end..])
        };
        keys.push(k);
        rest = after.trim_start();
        match rest.strip_prefix('.') {
            Some(r) => rest = r.trim_start(),
            None if rest.is_empty() => {}
            None => return None,
        }
    }
    Some(keys)
}

/// For a `[...]` header line: the keys inside, or None if the line is not a table header.
fn table_header(line: &str) -> Option<Vec<String>> {
    let t = strip_comment(line).trim();
    if t.starts_with("[[") {
        return Some(vec![]); // an array of tables: some other table
    }
    let inner = t.strip_prefix('[')?.strip_suffix(']')?;
    header_keys(inner)
}

/// Every `[table.NAME]` (and its sub-tables) as (NAME, JSON object), in file order.
pub fn tables(text: &str, table: &str) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, Vec<(String, String)>)> = Vec::new();
    // where key = value lines go: (index in out, sub-table name)
    let mut target: Option<(usize, Option<String>)> = None;
    let mut in_parent = false; // directly under [table]
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let t = strip_comment(line).trim().to_string();
        if t.is_empty() {
            continue;
        }
        if t.starts_with('[') {
            let keys = table_header(&t).unwrap_or_default();
            in_parent = keys.len() == 1 && keys[0] == table;
            target = None;
            if keys.len() >= 2 && keys[0] == table {
                let name = keys[1].clone();
                let idx = match out.iter().position(|(n, _)| *n == name) {
                    Some(i) => i,
                    None => {
                        out.push((name, Vec::new()));
                        out.len() - 1
                    }
                };
                target = Some((idx, keys.get(2).cloned()));
            }
            continue;
        }
        let Some((k, v)) = t.split_once('=') else { continue };
        let mut value = v.trim().to_string();
        while !balanced(&value) {
            match lines.next() {
                Some(next) => {
                    value.push(' ');
                    value.push_str(strip_comment(next).trim());
                }
                None => return Err(format!("unterminated value for {}", k.trim())),
            }
        }
        let k = unquote_key(k.trim());
        let json = value_to_json(&value).ok_or_else(|| format!("unsupported TOML value for {k}: {value}"))?;
        if in_parent {
            // [mcp_servers] followed by `name = { command = ... }`
            out.push((k, Vec::new()));
            let i = out.len() - 1;
            out[i].1 = crate::json::fields(&json).ok_or_else(|| format!("{table}.{} is not a table", out[i].0))?;
            continue;
        }
        let Some((i, sub)) = &target else { continue };
        let (key, sub) = match (sub, k.split_once('.')) {
            (None, Some((s, rest))) if !rest.contains('.') => (unquote_key(rest.trim()), Some(unquote_key(s.trim()))),
            _ => (k.clone(), sub.clone()),
        };
        let fields = &mut out[*i].1;
        match sub {
            None => fields.push((key, json)),
            Some(sub) => {
                let existing = fields.iter().position(|(n, _)| *n == sub);
                let mut obj = existing.map(|p| fields.remove(p).1).unwrap_or_else(|| "{}".into());
                obj.pop();
                if obj.len() > 1 {
                    obj.push(',');
                }
                obj.push_str(&format!("{}:{json}}}", encode_str(&key)));
                fields.push((sub, obj));
            }
        }
    }
    Ok(out
        .into_iter()
        .map(|(name, fields)| {
            let inner: Vec<String> = fields.iter().map(|(k, v)| format!("{}:{v}", encode_str(k))).collect();
            (name, format!("{{{}}}", inner.join(",")))
        })
        .collect())
}

/// Line ranges [start, end) of `[table.NAME]` and its sub-tables. The first range also takes
/// the comment lines written right above it; trailing blank and comment lines that introduce
/// the next table are left out.
fn table_ranges(lines: &[&str], table: &str, name: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let ours = table_header(lines[i]).is_some_and(|k| k.len() >= 2 && k[0] == table && k[1] == name);
        if !ours {
            i += 1;
            continue;
        }
        let mut start = i;
        if ranges.is_empty() {
            while start > 0 && lines[start - 1].trim_start().starts_with('#') {
                start -= 1;
            }
        }
        // run on through the table's own sub-tables; stop at any other table
        let ours_at = |j: usize| table_header(lines[j]).is_some_and(|k| k.len() >= 2 && k[0] == table && k[1] == name);
        let mut end = i + 1;
        while end < lines.len() && (table_header(lines[end]).is_none() || ours_at(end)) {
            end += 1;
        }
        let mut trimmed = end;
        while trimmed > i + 1 && (lines[trimmed - 1].trim().is_empty() || lines[trimmed - 1].trim_start().starts_with('#')) {
            trimmed -= 1;
        }
        ranges.push((start, trimmed));
        i = end;
    }
    ranges
}

/// The text of `[table.NAME]` with its sub-tables and the comments right above it.
pub fn table_text(text: &str, table: &str, name: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let ranges = table_ranges(&lines, table, name);
    if ranges.is_empty() {
        return None;
    }
    let mut out = String::new();
    for (s, e) in ranges {
        for l in &lines[s..e] {
            out.push_str(l);
            out.push('\n');
        }
    }
    Some(out)
}

/// Replace `[table.NAME]` (all its parts) with `block`, in the place of its first part, or
/// append `block` when the table is not there. `None` removes it.
pub fn replace_table(text: &str, table: &str, name: &str, block: Option<&str>) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let ranges = table_ranges(&lines, table, name);
    let mut out: Vec<String> = Vec::new();
    let mut inserted = false;
    let mut i = 0;
    while i < lines.len() {
        if let Some(&(s, e)) = ranges.iter().find(|(s, _)| *s == i) {
            if !inserted {
                if let Some(b) = block {
                    out.extend(b.trim_end_matches('\n').lines().map(str::to_string));
                }
                inserted = true;
            }
            i = e.max(s + 1);
            continue;
        }
        out.push(lines[i].to_string());
        i += 1;
    }
    if !inserted {
        if let Some(b) = block {
            while out.last().is_some_and(|l| l.trim().is_empty()) {
                out.pop();
            }
            if !out.is_empty() {
                out.push(String::new());
            }
            out.extend(b.trim_end_matches('\n').lines().map(str::to_string));
        }
    }
    let mut s = out.join("\n");
    s.push('\n');
    s
}

#[cfg(test)]
mod table_tests {
    use super::*;

    const TEXT: &str = "model = \"x\"\n\n# fake server\n[mcp_servers.fake]\ncommand = \"py\"\nargs = [\"-I\", \"f.py\"]\nstartup_timeout_sec = 30\n\n[mcp_servers.fake.env]\nTOKEN = \"s\"\n\n# remote one\n[mcp_servers.\"web.x\"]\nurl = \"https://e.com\"\n\n[notice]\nhide = true\n";

    #[test]
    fn reads_tables() {
        let got = tables(TEXT, "mcp_servers").unwrap();
        assert_eq!(got[0], ("fake".into(), r#"{"command":"py","args":["-I","f.py"],"startup_timeout_sec":30,"env":{"TOKEN":"s"}}"#.into()));
        assert_eq!(got[1], ("web.x".into(), r#"{"url":"https://e.com"}"#.into()));
        let inline = tables("[mcp_servers]\nx = { command = \"c\", args = [\"a\"] }\n", "mcp_servers").unwrap();
        assert_eq!(inline[0], ("x".into(), r#"{"command":"c","args":["a"]}"#.into()));
    }

    #[test]
    fn replaces_and_restores_exactly() {
        let original = table_text(TEXT, "mcp_servers", "fake").unwrap();
        assert!(original.starts_with("# fake server\n[mcp_servers.fake]"));
        assert!(!original.contains("# remote one"));
        let hub = "[mcp_servers.fake]\ncommand = \"lazyhub\"\nargs = [\"connect\", \"fake\"]\n";
        let switched = replace_table(TEXT, "mcp_servers", "fake", Some(hub));
        assert!(switched.contains(hub) && !switched.contains("TOKEN"));
        assert!(switched.contains("# remote one\n[mcp_servers.\"web.x\"]"));
        assert_eq!(replace_table(&switched, "mcp_servers", "fake", Some(&original)), TEXT);
    }
}
