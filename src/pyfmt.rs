//! Python-compatible formatting helpers: str()/repr() of values, json.dumps byte-for-byte
//! (stable hashes and state files), character-based
//! slicing (Python slices code points, not bytes), Path-ish helpers and local time.
use serde_json::Value as J;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// s[:n] in Python (code points).
pub fn head(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// s[-n:] in Python (code points).
pub fn tail(s: &str, n: usize) -> &str {
    if n == 0 {
        return "";
    }
    if s.len() <= n {
        return s; // fewer bytes than n => fewer chars than n
    }
    match s.char_indices().rev().nth(n - 1) {
        Some((i, _)) => &s[i..],
        None => s,
    }
}

/// bytes[-n:] (Python slices encoded bytes for the log tails).
pub fn tail_bytes(b: &[u8], n: usize) -> &[u8] {
    if b.len() <= n {
        b
    } else {
        &b[b.len() - n..]
    }
}

/// Python repr() of a str.
pub fn repr(s: &str) -> String {
    let q = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut o = String::with_capacity(s.len() + 2);
    o.push(q);
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if c == q => {
                o.push('\\');
                o.push(c)
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(o, "\\x{:02x}", c as u32);
            }
            c if (0x80..0xa0).contains(&(c as u32)) => {
                let _ = write!(o, "\\x{:02x}", c as u32);
            }
            c => o.push(c),
        }
    }
    o.push(q);
    o
}

/// repr of a list of str: ['a', 'b']
pub fn list_repr<S: AsRef<str>>(items: &[S]) -> String {
    let mut o = String::from("[");
    for (i, s) in items.iter().enumerate() {
        if i > 0 {
            o.push_str(", ");
        }
        o.push_str(&repr(s.as_ref()));
    }
    o.push(']');
    o
}

/// repr of a list of ints: [0, 1]
pub fn int_list_repr(items: &[i64]) -> String {
    let v: Vec<String> = items.iter().map(|i| i.to_string()).collect();
    format!("[{}]", v.join(", "))
}

/// Python float repr (shortest round-trip, Python's exponent rules).
pub fn float_repr(f: f64) -> String {
    if f.is_nan() {
        return "nan".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0".into() } else { "0.0".into() };
    }
    let s = format!("{:e}", f.abs());
    let (m, e) = s.split_once('e').unwrap();
    let exp: i32 = e.parse().unwrap();
    let digits: String = m.chars().filter(|c| *c != '.').collect();
    let n = digits.len() as i32;
    let mut out = String::new();
    if f < 0.0 {
        out.push('-');
    }
    if (-4..16).contains(&exp) {
        if exp >= 0 {
            if n <= exp + 1 {
                out.push_str(&digits);
                for _ in 0..(exp + 1 - n) {
                    out.push('0');
                }
                out.push_str(".0");
            } else {
                out.push_str(&digits[..(exp + 1) as usize]);
                out.push('.');
                out.push_str(&digits[(exp + 1) as usize..]);
            }
        } else {
            out.push_str("0.");
            for _ in 0..(-exp - 1) {
                out.push('0');
            }
            out.push_str(&digits);
        }
    } else {
        out.push_str(&digits[..1]);
        if n > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let _ = write!(out, "e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    out
}

/// Python str() of a JSON value (as json.loads would have produced it).
pub fn json_str(v: &J) -> String {
    match v {
        J::Null => "None".into(),
        J::Bool(b) => if *b { "True".into() } else { "False".into() },
        J::Number(n) => num_str(n),
        J::String(s) => s.clone(),
        J::Array(_) | J::Object(_) => json_repr(v),
    }
}

fn num_str(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        float_repr(n.as_f64().unwrap_or(0.0))
    }
}

/// Python repr() of a JSON value.
pub fn json_repr(v: &J) -> String {
    match v {
        J::String(s) => repr(s),
        J::Array(a) => {
            let v: Vec<String> = a.iter().map(json_repr).collect();
            format!("[{}]", v.join(", "))
        }
        J::Object(o) => {
            let v: Vec<String> = o.iter().map(|(k, x)| format!("{}: {}", repr(k), json_repr(x))).collect();
            format!("{{{}}}", v.join(", "))
        }
        other => json_str(other),
    }
}

pub struct DumpOpts<'a> {
    pub ensure_ascii: bool,
    pub sort_keys: bool,
    pub item_sep: &'a str,
    pub key_sep: &'a str,
    pub indent: Option<usize>,
}

/// json.dumps(v) with Python's defaults (", ", ": ", ensure_ascii).
pub fn dumps(v: &J) -> String {
    dumps_with(v, &DumpOpts { ensure_ascii: true, sort_keys: false, item_sep: ", ", key_sep: ": ", indent: None })
}

/// json.dumps(v, indent=1)
pub fn dumps_indent1(v: &J) -> String {
    dumps_with(v, &DumpOpts { ensure_ascii: true, sort_keys: false, item_sep: ",", key_sep: ": ", indent: Some(1) })
}

/// json.dumps(v, sort_keys=True, ensure_ascii=False, separators=(",", ":")) (for_each identity)
pub fn dumps_canonical(v: &J) -> String {
    dumps_with(v, &DumpOpts { ensure_ascii: false, sort_keys: true, item_sep: ",", key_sep: ":", indent: None })
}

pub fn dumps_with(v: &J, o: &DumpOpts) -> String {
    let mut s = String::new();
    dump(v, o, 0, &mut s);
    s
}

fn json_float(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 { "Infinity".into() } else { "-Infinity".into() }
    } else {
        float_repr(f)
    }
}

fn dump(v: &J, o: &DumpOpts, level: usize, s: &mut String) {
    match v {
        J::Null => s.push_str("null"),
        J::Bool(b) => s.push_str(if *b { "true" } else { "false" }),
        J::Number(n) => {
            if n.is_f64() {
                s.push_str(&json_float(n.as_f64().unwrap()))
            } else {
                s.push_str(&num_str(n))
            }
        }
        J::String(x) => dump_str(x, o.ensure_ascii, s),
        J::Array(a) => {
            if a.is_empty() {
                s.push_str("[]");
                return;
            }
            s.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    s.push_str(o.item_sep);
                }
                newline(o, level + 1, s);
                dump(x, o, level + 1, s);
            }
            newline(o, level, s);
            s.push(']');
        }
        J::Object(m) => {
            if m.is_empty() {
                s.push_str("{}");
                return;
            }
            let mut items: Vec<(&String, &J)> = m.iter().collect();
            if o.sort_keys {
                items.sort_by(|a, b| a.0.cmp(b.0)); // Python sorts str by code point == UTF-8 byte order
            }
            s.push('{');
            for (i, (k, x)) in items.iter().enumerate() {
                if i > 0 {
                    s.push_str(o.item_sep);
                }
                newline(o, level + 1, s);
                dump_str(k, o.ensure_ascii, s);
                s.push_str(o.key_sep);
                dump(x, o, level + 1, s);
            }
            newline(o, level, s);
            s.push('}');
        }
    }
}

fn newline(o: &DumpOpts, level: usize, s: &mut String) {
    if let Some(ind) = o.indent {
        s.push('\n');
        for _ in 0..ind * level {
            s.push(' ');
        }
    }
}

fn dump_str(x: &str, ascii: bool, s: &mut String) {
    s.push('"');
    for c in x.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            '\n' => s.push_str("\\n"),
            '\r' => s.push_str("\\r"),
            '\t' => s.push_str("\\t"),
            '\u{8}' => s.push_str("\\b"),
            '\u{c}' => s.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(s, "\\u{:04x}", c as u32);
            }
            c if ascii && !(' '..='~').contains(&c) => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    let _ = write!(s, "\\u{:04x}", u);
                }
            }
            c => s.push(c),
        }
    }
    s.push('"');
}

/// str(p).replace("\\", "/")
pub fn posix(p: impl AsRef<str>) -> String {
    p.as_ref().replace('\\', "/")
}

pub fn pstr(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Python's text-mode read: universal newlines.
pub fn universal_newlines(s: String) -> String {
    if !s.contains('\r') {
        return s;
    }
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// Path.read_text(encoding="utf-8", errors="replace") with universal newlines.
pub fn read_text_lossy(p: &Path) -> std::io::Result<String> {
    let b = std::fs::read(p)?;
    Ok(universal_newlines(String::from_utf8_lossy(&b).into_owned()))
}

/// Path.write_text(text, encoding="utf-8"): text mode translates \n to os.linesep.
pub fn write_text(p: &Path, text: &str) -> std::io::Result<()> {
    if cfg!(windows) && text.contains('\n') {
        std::fs::write(p, text.replace('\n', "\r\n"))
    } else {
        std::fs::write(p, text)
    }
}

/// Path.with_suffix(suffix): replace the last suffix of the file name.
pub fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = stem_of(&name);
    p.with_file_name(format!("{stem}{suffix}"))
}

/// PurePath.stem / suffix semantics for a file name.
pub fn stem_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => &name[..i],
        _ => name,
    }
}

pub fn suffix_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => &name[i..],
        _ => "",
    }
}

/// Path(s).is_absolute() with the host's rules (Windows: needs a drive and a root, or UNC).
pub fn is_abs(s: &str) -> bool {
    if cfg!(windows) {
        let b = s.as_bytes();
        (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\'))
            || ((s.starts_with("\\\\") || s.starts_with("//")) && s.len() > 2)
    } else {
        s.starts_with('/')
    }
}

/// str(Path(s)) on the host (Windows: forward slashes become backslashes).
pub fn path_str(s: &str) -> String {
    if cfg!(windows) {
        s.replace('/', "\\")
    } else {
        s.to_string()
    }
}

/// Path(p).resolve() without symlink resolution: absolute + lexically normalized, native separators.
pub fn resolve(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() || is_abs(&pstr(p)) {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if cfg!(windows) {
        PathBuf::from(pstr(&out).replace('/', "\\"))
    } else {
        out
    }
}

/// p, or p with .p2, .p3 ... before the suffix when it exists (loop passes re-run children).
pub fn unique(p: &Path) -> PathBuf {
    if !p.exists() {
        return p.to_path_buf();
    }
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (stem, suf) = (stem_of(&name).to_string(), suffix_of(&name).to_string());
    let mut i = 2;
    loop {
        let c = p.with_file_name(format!("{stem}.p{i}{suf}"));
        if !c.exists() {
            return c;
        }
        i += 1;
    }
}

/// re.sub(r"[^\w.-]+", "_", path)
pub fn safe_name(path: &str) -> String {
    let mut o = String::with_capacity(path.len());
    let mut in_bad = false;
    for c in path.chars() {
        if c.is_alphanumeric() || c == '_' || c == '.' || c == '-' {
            o.push(c);
            in_bad = false;
        } else if !in_bad {
            o.push('_');
            in_bad = true;
        }
    }
    o
}

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Local broken-down time (year, month, day, hour, minute, second) of a Unix timestamp.
pub fn local_time(ts: f64) -> (u32, u32, u32, u32, u32, u32) {
    crate::sys::local_time(ts)
}

/// Seconds as people write them: "3.2s", "45s", "1m 5s", "2h".
pub fn duration(secs: f64) -> String {
    let t = secs.max(0.0) as u64;
    if t < 60 {
        return format!("{:.1}", (secs.max(0.0) * 10.0).floor() / 10.0).trim_end_matches(".0").to_string() + "s";
    }
    let parts: Vec<String> = [(t / 3600, "h"), (t / 60 % 60, "m"), (t % 60, "s")].iter().filter(|(n, _)| *n > 0).map(|(n, u)| format!("{n}{u}")).collect();
    parts.join(" ")
}

/// Dollars; small amounts with more digits.
pub fn usd(v: f64) -> String {
    if v > 0.0 && v < 0.1 { format!("${v:.4}") } else { format!("${v:.2}") }
}

pub fn hms(ts: f64) -> String {
    let (_, _, _, h, mi, s) = local_time(ts);
    format!("{h:02}:{mi:02}:{s:02}")
}

pub fn ymd_hms(ts: f64) -> String {
    let (y, mo, d, h, mi, s) = local_time(ts);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

pub fn md_hm(ts: f64) -> String {
    let (_, mo, d, h, mi, _) = local_time(ts);
    format!("{mo:02}-{d:02} {h:02}:{mi:02}")
}

pub fn compact_stamp(ts: f64) -> String {
    let (y, mo, d, h, mi, s) = local_time(ts);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// Fast non-crypto randomness (ids, session uuids): std's per-process random SipHash keys.
pub fn rand_u64() -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static CTR: AtomicU64 = AtomicU64::new(0);
    let mut h = RandomState::new().build_hasher();
    h.write_u64(CTR.fetch_add(1, Ordering::Relaxed));
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.write_u32(std::process::id());
    h.finish()
}

pub fn uuid4() -> String {
    let a = rand_u64().to_le_bytes();
    let b = rand_u64().to_le_bytes();
    let mut x = [0u8; 16];
    x[..8].copy_from_slice(&a);
    x[8..].copy_from_slice(&b);
    x[6] = (x[6] & 0x0f) | 0x40;
    x[8] = (x[8] & 0x3f) | 0x80;
    let h: String = x.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_and_dollars() {
        let d: Vec<String> = [0.0, 3.0, 3.27, 59.99, 60.0, 100.5, 3605.0, 7200.0].iter().map(|x| duration(*x)).collect();
        assert_eq!(d, ["0s", "3s", "3.2s", "59.9s", "1m", "1m 40s", "1h 5s", "2h"]);
        assert_eq!([usd(0.0), usd(0.0036), usd(0.5), usd(12.0)], ["$0.00", "$0.0036", "$0.50", "$12.00"]);
    }
    use serde_json::json;

    #[test]
    fn python_compatible_json_and_repr() {
        assert_eq!(dumps(&json!({"a": "é", "b": [1, 2.5, null]})), r#"{"a": "\u00e9", "b": [1, 2.5, null]}"#);
        assert_eq!(dumps_canonical(&json!({"b": 1, "a": "é"})), r#"{"a":"é","b":1}"#);
        assert_eq!(dumps_indent1(&json!({"x": "1", "l": []})), "{\n \"x\": \"1\",\n \"l\": []\n}");
        assert_eq!(dumps(&json!("🚀")), r#""\ud83d\ude80""#);
        assert_eq!(float_repr(1e-5), "1e-05");
        assert_eq!(float_repr(1e16), "1e+16");
        assert_eq!(float_repr(0.1), "0.1");
        assert_eq!(float_repr(2.0), "2.0");
        assert_eq!(float_repr(123456.789), "123456.789");
        assert_eq!(repr("it's"), "\"it's\"");
        assert_eq!(list_repr(&["a", "b"]), "['a', 'b']");
        assert_eq!(head("héllo", 2), "hé");
        assert_eq!(tail("héllo", 4), "éllo");
        assert_eq!(safe_name("loop/w 1"), "loop_w_1");
        assert_eq!(with_suffix(Path::new("x/a.1.log"), ".prompt.md"), Path::new("x/a.1.prompt.md"));
    }
}
