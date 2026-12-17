//! Per-shader optimisation-profile tuning table (`Cache: PARTIAL`).
//!
//! Entries in `shader_tune_table.json` next to the executable, or named by
//! `LARP_SHADER_TUNE_JSON=<path>`, override the optimisation profile
//! ([`super::OptProfile`]) for one shader hash (exact 16-hex or 8-hex prefix).
//! Changing or adding an entry for hash `H` only changes [`super::rules_for`]
//! for `H`; every other shader's cache key stays bit-identical.
//!
//! `LARP_SHADER_TUNE_JSON=0|off|false|no` disables the JSON table. The
//! compiled-in `PROFILES` list and `LARP_SHADER_PROFILES` remain in force.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::{Feed, OptProfile};

/// One shader's tune vector. Only knobs backed by passes in this translator are
/// represented; unknown JSON knob names are ignored as metadata.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ShaderTuneVec {
    pub profile: Option<OptProfile>,
}

impl ShaderTuneVec {
    const EMPTY: Self = Self { profile: None };

    pub(crate) fn is_empty(&self) -> bool {
        *self == Self::EMPTY
    }

    /// Canonical per-hash digest contribution: a tag of its own (32) so adding an
    /// explicit entry for a hash updates that hash's rules even when its value
    /// matches the compiled default.
    pub(super) fn feed(&self, f: &mut Feed) {
        f.u64(32);
        f.u64(self.profile.map_or(0, OptProfile::tag));
    }
}

#[derive(Default)]
struct LoadedTable {
    exact: HashMap<u64, ShaderTuneVec>,
    prefix32: HashMap<u32, ShaderTuneVec>,
}

impl LoadedTable {
    fn lookup(&self, hash: u64) -> Option<ShaderTuneVec> {
        self.exact
            .get(&hash)
            .or_else(|| self.prefix32.get(&((hash >> 32) as u32)))
            .copied()
            .filter(|tv| !tv.is_empty())
    }
}

static LOADED: OnceLock<LoadedTable> = OnceLock::new();

const TUNE_JSON_NEXT_TO_EXE: &str = "shader_tune_table.json";

#[derive(Debug, PartialEq, Eq)]
struct TuneJson {
    path: PathBuf,
    next_to_exe: bool,
}

fn turned_off(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

fn tune_json_disabled(raw: Option<&OsStr>) -> bool {
    turned_off(raw.and_then(OsStr::to_str))
}

fn tune_json(raw: Option<&OsStr>, exe: Option<&Path>) -> Option<TuneJson> {
    if tune_json_disabled(raw) {
        return None;
    }
    let named = |path: PathBuf| {
        Some(TuneJson {
            path,
            next_to_exe: false,
        })
    };
    match raw.map(|v| v.to_str().map(str::trim).ok_or(v)) {
        Some(Err(not_unicode)) => named(PathBuf::from(not_unicode)),
        Some(Ok(v)) if !v.is_empty() => named(PathBuf::from(v)),
        _ => exe
            .and_then(Path::parent)
            .map(|dir| dir.join(TUNE_JSON_NEXT_TO_EXE))
            .filter(|p| p.is_file())
            .map(|path| TuneJson {
                path,
                next_to_exe: true,
            }),
    }
}

fn load_table(raw: Option<&OsStr>, exe: Option<&Path>) -> LoadedTable {
    if tune_json_disabled(raw) {
        return LoadedTable::default();
    }
    let Some(json) = tune_json(raw, exe) else {
        return LoadedTable::default();
    };
    let shown = json.path.display();
    match std::fs::read_to_string(&json.path) {
        Ok(text) => match parse_tune_json(&text) {
            Ok(table) => table,
            Err(err) => {
                if !json.next_to_exe {
                    eprintln!(
                        "larp-shader: failed to parse the shader tune table ({shown}): {err}; ignoring it"
                    );
                }
                LoadedTable::default()
            }
        },
        Err(err) => {
            eprintln!("larp-shader: failed to read the shader tune table ({shown}): {err}");
            LoadedTable::default()
        }
    }
}

fn loaded_table() -> &'static LoadedTable {
    LOADED.get_or_init(|| {
        let exe = std::env::current_exe().ok();
        load_table(
            std::env::var_os("LARP_SHADER_TUNE_JSON").as_deref(),
            exe.as_deref(),
        )
    })
}

/// Look up the tuning vector for `hash` (exact 16-hex match, then 8-hex prefix).
pub(super) fn tune_for(hash: u64) -> Option<ShaderTuneVec> {
    if hash == 0 {
        return None;
    }
    loaded_table().lookup(hash).filter(|tv| !tv.is_empty())
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency JSON parser for `LARP_SHADER_TUNE_JSON`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum JVal {
    Null,
    Bool(bool),
    Num(i64),
    Float,
    Str(String),
    Arr(Vec<JVal>),
    Obj(Vec<(String, JVal)>),
}

const MAX_DEPTH: usize = 64;

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn nested(&mut self, parse: fn(&mut Self) -> Result<JVal, String>) -> Result<JVal, String> {
        if self.depth == MAX_DEPTH {
            return Err(format!("nested deeper than {MAX_DEPTH} at byte {}", self.pos));
        }
        self.depth += 1;
        let val = parse(self);
        self.depth -= 1;
        val
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_val(&mut self) -> Result<JVal, String> {
        match self.peek() {
            Some(b'{') => self.nested(Self::parse_obj),
            Some(b'[') => self.nested(Self::parse_arr),
            Some(b'"') => self.parse_str().map(JVal::Str),
            Some(b't') => self.expect_lit(b"true", JVal::Bool(true)),
            Some(b'f') => self.expect_lit(b"false", JVal::Bool(false)),
            Some(b'n') => self.expect_lit(b"null", JVal::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_num(),
            other => Err(format!("unexpected token {other:?} at byte {}", self.pos)),
        }
    }

    fn expect_lit(&mut self, lit: &[u8], val: JVal) -> Result<JVal, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid literal at byte {}", self.pos))
        }
    }

    fn parse_str(&mut self) -> Result<String, String> {
        self.skip_ws();
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(format!("expected '\"' at byte {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos).ok_or("unterminated escape")?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        _ => out.push(esc as char),
                    }
                }
                _ => out.push(b as char),
            }
        }
        Err("unterminated string".to_string())
    }

    fn parse_num(&mut self) -> Result<JVal, String> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while self.pos < self.bytes.len()
            && matches!(
                self.bytes[self.pos],
                b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
            )
        {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|e| e.to_string())?;
        if let Ok(v) = s.parse::<i64>() {
            Ok(JVal::Num(v))
        } else if s.parse::<f64>().is_ok() {
            Ok(JVal::Float)
        } else {
            Err(format!("invalid number {s:?}"))
        }
    }

    fn parse_arr(&mut self) -> Result<JVal, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JVal::Arr(items));
        }
        loop {
            items.push(self.parse_val()?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JVal::Arr(items));
                }
                other => return Err(format!("expected ',' or ']' in array, got {other:?}")),
            }
        }
    }

    fn parse_obj(&mut self) -> Result<JVal, String> {
        self.pos += 1; // '{'
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JVal::Obj(entries));
        }
        loop {
            let k = self.parse_str()?;
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' after key {k:?}"));
            }
            self.pos += 1;
            let v = self.parse_val()?;
            entries.push((k, v));
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JVal::Obj(entries));
                }
                other => return Err(format!("expected ',' or '}}' in object, got {other:?}")),
            }
        }
    }
}

fn parse_hash_key(raw: &str) -> Option<(Option<u64>, Option<u32>)> {
    let mut s = raw.trim();
    if let Some((_, rhs)) = s.split_once(':') {
        s = rhs.trim();
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        s = hex;
    }
    if s.len() == 16 {
        u64::from_str_radix(s, 16).ok().map(|v| (Some(v), None))
    } else if s.len() == 8 {
        u32::from_str_radix(s, 16).ok().map(|v| (None, Some(v)))
    } else {
        None
    }
}

fn parse_vec(fields: &[(String, JVal)]) -> Result<ShaderTuneVec, String> {
    let mut tv = ShaderTuneVec::default();
    for (k, v) in fields {
        if matches!(v, JVal::Null) {
            continue;
        }
        match k.as_str() {
            "profile" | "opt_profile" | "opt" => {
                let JVal::Str(s) = v else {
                    return Err("profile must be string".into());
                };
                tv.profile = Some(
                    OptProfile::parse(s).ok_or_else(|| format!("bad profile {s:?}"))?,
                );
            }
            // Other knobs belong to passes this translator does not have; they
            // are metadata here rather than silently applied.
            _ => {}
        }
    }
    Ok(tv)
}

fn parse_tune_json(src: &str) -> Result<LoadedTable, String> {
    let mut p = Parser::new(src);
    let root = p.parse_val()?;
    if p.peek().is_some() {
        return Err(format!("trailing garbage at byte {}", p.pos));
    }
    let JVal::Obj(top) = root else {
        return Err("top-level JSON must be an object".into());
    };
    let entries: &[(String, JVal)] = if let Some((_, JVal::Obj(inner))) =
        top.iter().find(|(k, _)| k == "shaders")
    {
        inner.as_slice()
    } else {
        top.as_slice()
    };

    let mut tbl = LoadedTable::default();
    for (k, v) in entries {
        let Some((exact, pref)) = parse_hash_key(k) else {
            continue;
        };
        let JVal::Obj(fields) = v else {
            return Err(format!("entry for {k:?} must be an object"));
        };
        let knob_fields = if let Some((_, JVal::Obj(inner))) =
            fields.iter().find(|(fk, _)| fk == "knobs" || fk == "profile")
        {
            inner.as_slice()
        } else {
            fields.as_slice()
        };
        let tv = match parse_vec(knob_fields) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("larp-shader: ignoring malformed tune entry for {k}: {err}");
                continue;
            }
        };
        if tv.is_empty() {
            continue;
        }
        if let Some(h) = exact {
            tbl.exact.insert(h, tv);
        } else if let Some(p32) = pref {
            tbl.prefix32.insert(p32, tv);
        }
    }
    Ok(tbl)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exact_prefix_flat_and_enveloped_profiles() {
        let js = r#"{
            "schema": "larp.shader_tune_table.v1",
            "shaders": {
                "b7a81f5b": {"profile": "BalancedSinkRemat"},
                "4a399c41deadbeef": {
                    "knobs": {"profile": "Aggressive", "licm_mode": "Off"},
                    "note": "absent pass knob ignored"
                },
                "1111222233334444": {"licm_mode": "Off"}
            }
        }"#;
        let tbl = parse_tune_json(js).unwrap();
        assert_eq!(
            tbl.lookup(0xb7a8_1f5b_1234_5678).and_then(|t| t.profile),
            Some(OptProfile::BalancedSinkRemat)
        );
        assert_eq!(
            tbl.lookup(0x4a39_9c41_dead_beef).and_then(|t| t.profile),
            Some(OptProfile::Aggressive)
        );
        assert_eq!(tbl.lookup(0x1111_2222_3333_4444), None);
        assert_eq!(tbl.lookup(0x9999_8888_7777_6666), None);
    }

    #[test]
    fn malformed_entry_does_not_poison_other_hashes() {
        let mixed = r#"{
            "b7a81f5b": {"profile": "NotAProfile"},
            "4a399c41": {"profile": 42},
            "59b1ba49": {"profile": "NoHoist"}
        }"#;
        let tbl = parse_tune_json(mixed).unwrap();
        assert_eq!(tbl.lookup(0xb7a8_1f5b_0000_0000), None);
        assert_eq!(tbl.lookup(0x4a39_9c41_0000_0000), None);
        assert_eq!(
            tbl.lookup(0x59b1_ba49_0000_0000).and_then(|t| t.profile),
            Some(OptProfile::NoHoist)
        );
    }

    #[test]
    fn empty_object_entry_does_not_change_a_hash() {
        let tbl = parse_tune_json(r#"{"shaders":{"0123456789abcdef":{}}}"#).unwrap();
        assert_eq!(tbl.lookup(0x0123_4567_89ab_cdef), None);
    }

    #[test]
    fn tune_for_hash_zero_is_none() {
        assert_eq!(tune_for(0), None);
    }

    #[test]
    fn json_file_is_named_or_next_to_exe_unless_turned_off() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("larp-tune-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("larp.exe");
        let next_to = dir.join(TUNE_JSON_NEXT_TO_EXE);
        let found = |path: &Path| {
            Some(TuneJson {
                path: path.to_path_buf(),
                next_to_exe: true,
            })
        };
        let named = |path: &str| {
            Some(TuneJson {
                path: PathBuf::from(path),
                next_to_exe: false,
            })
        };
        assert_eq!(tune_json(None, Some(&exe)), None);
        std::fs::write(&next_to, "{}").unwrap();
        assert_eq!(tune_json(None, Some(&exe)), found(&next_to));
        assert_eq!(tune_json(Some(OsStr::new("  ")), Some(&exe)), found(&next_to));
        assert_eq!(tune_json(Some(OsStr::new("0")), Some(&exe)), None);
        assert_eq!(tune_json(Some(OsStr::new(" OFF ")), Some(&exe)), None);
        assert_eq!(
            tune_json(Some(OsStr::new(" other.json ")), Some(&exe)),
            named("other.json")
        );
        assert_eq!(tune_json(None, None), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn named_and_next_to_exe_files_load_entries() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("larp-tune-load-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("larp.exe");
        let next_to = dir.join(TUNE_JSON_NEXT_TO_EXE);
        let content = r#"{"shaders":{"0123456789abcdef":{"profile":"NoFixed"}}}"#;
        std::fs::write(&next_to, content).unwrap();
        let from_exe = load_table(None, Some(&exe));
        assert_eq!(
            from_exe.lookup(0x0123_4567_89ab_cdef).and_then(|t| t.profile),
            Some(OptProfile::NoFixed)
        );
        let named_path = dir.join("named.json");
        std::fs::write(&named_path, content).unwrap();
        let named = load_table(Some(named_path.as_os_str()), None);
        assert_eq!(
            named.lookup(0x0123_4567_89ab_cdef).and_then(|t| t.profile),
            Some(OptProfile::NoFixed)
        );
        let disabled = load_table(Some(OsStr::new("0")), Some(&exe));
        assert_eq!(disabled.lookup(0x0123_4567_89ab_cdef), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_past_limit_is_refused() {
        let nested = |depth: usize| {
            format!(
                "{{\"note\": {}{}, \"shaders\": {{}}}}",
                "[".repeat(depth),
                "]".repeat(depth)
            )
        };
        assert!(parse_tune_json(&nested(MAX_DEPTH - 1)).is_ok());
        let err = parse_tune_json(&nested(MAX_DEPTH)).err().expect("one level too deep");
        assert!(err.starts_with("nested deeper than 64"), "{err}");
    }
}
