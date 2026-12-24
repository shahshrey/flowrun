//! Optional per-home config: `<FLOW_HOME>/flowrun.toml` (FLOW_CONFIG overrides the path).
//!
//! ```toml
//! flows_dir = "flows"              # relative to home; FLOW_FLOWS_DIR still wins
//! agents_dir = "agents"            # FLOW_AGENTS_DIR still wins
//! runs_root = "flow-runs"          # FLOW_RUNS_ROOT still wins
//! python = "C:/py/python.exe"      # FLOW_PYTHON still wins
//! protocol_file = "PROTOCOL.md"    # replaces the generic agent protocol block in prompts
//! clear_env = ["X"]                # removed from every step's inherited env (plus the built-ins)
//! [vars]                           # extra placeholders for every flow
//! notes = "{{home}}/notes"
//! [env]                            # extra env vars for every step
//! NOTES = "{{home}}/notes"
//! ```
//! Values in [vars] / [env] may use {{home}} {{run_dir}} {{run_id}} {{py}} (forward-slash paths) and
//! {{home_native}} (home exactly as the OS spells it), expanded per run. Unknown keys, wrong types,
//! unknown placeholders and [vars] that shadow a built-in placeholder are errors (exit 2).
use crate::err::{Error, R};
use crate::flow as fl;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const FILE: &str = "flowrun.toml";
const KEYS: &[&str] = &["agents_dir", "clear_env", "env", "flows_dir", "inherit_env", "max_parallel", "protocol_file", "provider", "python", "runs_root", "vars"];
/// Placeholders every flow gets from the engine: config [vars] must not shadow them.
pub const BUILTIN_VARS: &[&str] = &["home", "run_dir", "py", "run_id"];
/// Extra placeholder only available inside config [vars] / [env] values.
pub const CONFIG_ONLY_VARS: &[&str] = &["home_native"];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HomeCfg {
    pub path: Option<PathBuf>,
    pub flows_dir: Option<PathBuf>,
    pub agents_dir: Option<PathBuf>,
    pub runs_root: Option<PathBuf>,
    pub python: Option<String>,
    pub provider: Option<String>,
    pub max_parallel: Option<i64>,
    pub protocol: Option<String>,
    pub clear_env: Vec<String>,
    pub inherit_env: Option<Vec<String>>,
    pub vars: Vec<(String, String)>,
    pub env: Vec<(String, String)>,
}

fn cerr<T>(path: &Path, msg: impl AsRef<str>) -> R<T> {
    Err(Error::Config(format!("{}: {}", path.display(), msg.as_ref())))
}

fn string(path: &Path, key: &str, v: &toml::Value) -> R<String> {
    match v.as_str() {
        Some(s) => Ok(s.to_string()),
        None => cerr(path, format!("{key} must be a string, got {}", v.type_str())),
    }
}

fn under(home: &Path, p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    if pb.is_absolute() { pb } else { home.join(pb) }
}

fn table(path: &Path, key: &str, v: &toml::Value) -> R<Vec<(String, String)>> {
    let Some(t) = v.as_table() else { return cerr(path, format!("[{key}] must be a table, got {}", v.type_str())) };
    let mut out = vec![];
    for (k, x) in t {
        out.push((k.clone(), string(path, &format!("{key}.{k}"), x)?));
    }
    Ok(out)
}

/// Load the config for `home`. No file (and no FLOW_CONFIG) -> defaults.
pub fn load(home: &Path, flow_config: Option<&str>) -> R<HomeCfg> {
    let (path, required) = match flow_config.filter(|s| !s.trim().is_empty()) {
        Some(p) => (under(home, p), true),
        None => (home.join(FILE), false),
    };
    if !path.is_file() {
        if required {
            return cerr(&path, "FLOW_CONFIG points at a file that does not exist");
        }
        return Ok(HomeCfg::default());
    }
    let text = match std::fs::read(&path).map(String::from_utf8) {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => return cerr(&path, format!("not UTF-8: {e}")),
        Err(e) => return cerr(&path, e.to_string()),
    };
    let raw: toml::Table = match toml::from_str(&text) {
        Ok(t) => t,
        Err(e) => return cerr(&path, format!("invalid TOML: {}", e.to_string().trim_end())),
    };
    // paths in the file are relative to home, not to the file
    let unknown: Vec<&str> = raw.keys().map(String::as_str).filter(|k| !KEYS.contains(k)).collect();
    if !unknown.is_empty() {
        return cerr(&path, format!("unknown key(s) {}; allowed {}", unknown.join(", "), KEYS.join(", ")));
    }
    let mut c = HomeCfg { path: Some(path.clone()), ..Default::default() };
    for (k, v) in &raw {
        match k.as_str() {
            "flows_dir" => c.flows_dir = Some(under(home, &string(&path, k, v)?)),
            "agents_dir" => c.agents_dir = Some(under(home, &string(&path, k, v)?)),
            "runs_root" => c.runs_root = Some(under(home, &string(&path, k, v)?)),
            "provider" => {
                let p = string(&path, k, v)?;
                if !crate::agents::PROVIDERS.contains(&p.as_str()) {
                    return cerr(&path, format!("provider must be one of {}, got {p:?}", crate::agents::PROVIDERS.join(", ")));
                }
                c.provider = Some(p);
            }
            "max_parallel" => {
                let Some(n) = v.as_integer() else {
                    return cerr(&path, format!("max_parallel must be an integer, got {}", v.type_str()));
                };
                if n < 1 {
                    return cerr(&path, format!("max_parallel must be at least 1, got {n}"));
                }
                c.max_parallel = Some(n);
            }
            "python" => {
                let p = string(&path, k, v)?;
                if p.trim().is_empty() {
                    return cerr(&path, "python must not be empty");
                }
                // a bare command name stays a name; a relative path is relative to home
                let has_sep = p.contains('/') || p.contains('\\');
                c.python = Some(if has_sep { crate::pyfmt::pstr(&under(home, &p)) } else { p });
            }
            "protocol_file" => {
                let p = under(home, &string(&path, k, v)?);
                let t = match std::fs::read(&p).map(String::from_utf8) {
                    Ok(Ok(t)) => t,
                    Ok(Err(e)) => return cerr(&path, format!("protocol_file {}: not UTF-8: {e}", p.display())),
                    Err(e) => return cerr(&path, format!("protocol_file {}: {e}", p.display())),
                };
                c.protocol = Some(crate::pyfmt::universal_newlines(t));
            }
            "clear_env" => {
                let Some(a) = v.as_array() else { return cerr(&path, format!("clear_env must be a list of strings, got {}", v.type_str())) };
                for x in a {
                    let s = string(&path, "clear_env item", x)?;
                    if s.is_empty() || s.contains('=') {
                        return cerr(&path, format!("clear_env: invalid env var name {s:?}"));
                    }
                    c.clear_env.push(s);
                }
            }
            "inherit_env" => {
                let Some(a) = v.as_array() else { return cerr(&path, format!("inherit_env must be a list of strings, got {}", v.type_str())) };
                let mut list = vec![];
                for x in a {
                    let s = string(&path, "inherit_env item", x)?;
                    if s.is_empty() || s.contains('=') {
                        return cerr(&path, format!("inherit_env: invalid env var name {s:?}"));
                    }
                    list.push(s);
                }
                c.inherit_env = Some(list);
            }
            "vars" => c.vars = table(&path, k, v)?,
            "env" => c.env = table(&path, k, v)?,
            _ => unreachable!(),
        }
    }
    for (k, _) in &c.vars {
        if BUILTIN_VARS.contains(&k.as_str()) || CONFIG_ONLY_VARS.contains(&k.as_str()) {
            return cerr(&path, format!("[vars] {k} shadows a built-in placeholder ({})", BUILTIN_VARS.join(", ")));
        }
        let ok = k.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_') && k.chars().all(|ch| ch.is_alphanumeric() || ch == '_');
        if !ok {
            return cerr(&path, format!("[vars] {k:?} is not a valid placeholder name"));
        }
    }
    for (k, _) in &c.env {
        if k.is_empty() || k.contains('=') {
            return cerr(&path, format!("[env] invalid env var name {k:?}"));
        }
    }
    // Validate placeholders now (with dummy values) so a typo fails before any run exists.
    let dummy: Vec<(String, String)> = BUILTIN_VARS.iter().chain(CONFIG_ONLY_VARS).map(|k| (k.to_string(), String::new())).collect();
    c.expand(&dummy).map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
    Ok(c)
}

impl HomeCfg {
    /// Expand [vars] and [env] against `builtins` (home, run_dir, py, run_id, home_native).
    /// Returns (vars, env).
    pub fn expand(&self, builtins: &[(String, String)]) -> R<(Vec<(String, String)>, Vec<(String, String)>)> {
        let values: HashMap<String, String> = builtins.iter().cloned().collect();
        let mut vars = vec![];
        for (k, v) in &self.vars {
            vars.push((k.clone(), fl::sub(v, &values, &format!("[vars] {k}"))?));
        }
        let mut env = vec![];
        for (k, v) in &self.env {
            env.push((k.clone(), fl::sub(v, &values, &format!("[env] {k}"))?));
        }
        Ok((vars, env))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("flowrun-hc-{}", crate::pyfmt::rand_u64()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn msg(home: &Path, text: &str) -> String {
        std::fs::write(home.join(FILE), text).unwrap();
        match load(home, None) {
            Err(Error::Config(m)) => m,
            other => panic!("expected config error, got {other:?}"),
        }
    }

    #[test]
    fn missing_file_is_defaults_but_missing_flow_config_is_an_error() {
        let h = tmp();
        assert_eq!(load(&h, None).unwrap(), HomeCfg::default());
        assert!(matches!(load(&h, Some("nope.toml")), Err(Error::Config(m)) if m.contains("does not exist")));
        let _ = std::fs::remove_dir_all(h);
    }

    #[test]
    fn full_config_parses_and_expands() {
        let h = tmp();
        let abs = if cfg!(windows) { "C:/abs/agents" } else { "/abs/agents" };
        std::fs::write(h.join("P.md"), "proto\r\nline\n").unwrap();
        std::fs::write(h.join(FILE), "flows_dir = \"custom/flows\"\nagents_dir = \"C:/abs/agents\"\nruns_root = \"runs\"\npython = \"py/python.exe\"\nprotocol_file = \"P.md\"\nclear_env = [\"A\", \"B\"]\n[vars]\nnotes = \"{{home}}/notes\"\nrid = \"{{ run_id }}:{{run_dir}}\"\n[env]\nNOTES = \"{{home}}/notes\"\nHN = \"{{home_native}}\"\nPYV = \"{{py}}\"\n".replace("C:/abs/agents", abs)).unwrap();
        let c = load(&h, None).unwrap();
        assert_eq!(c.flows_dir, Some(h.join("custom/flows")));
        assert_eq!(c.agents_dir, Some(PathBuf::from(abs)));
        assert_eq!(c.runs_root, Some(h.join("runs")));
        assert_eq!(c.python, Some(crate::pyfmt::pstr(&h.join("py/python.exe"))));
        assert_eq!(c.protocol.as_deref(), Some("proto\nline\n"));
        assert_eq!(c.clear_env, vec!["A", "B"]);
        let b: Vec<(String, String)> = [("home", "C:/h"), ("run_dir", "C:/m"), ("py", "C:/p"), ("run_id", "r1"), ("home_native", "C:\\h")]
            .iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let (v, e) = c.expand(&b).unwrap();
        assert_eq!(v, vec![("notes".into(), "C:/h/notes".into()), ("rid".into(), "r1:C:/m".into())]);
        assert_eq!(e, vec![("NOTES".to_string(), "C:/h/notes".to_string()), ("HN".into(), "C:\\h".into()), ("PYV".into(), "C:/p".into())]);
        let _ = std::fs::remove_dir_all(h);
    }

    #[test]
    fn strict_errors() {
        let h = tmp();
        assert!(msg(&h, "flow_dir = \"x\"\n").contains("unknown key(s) flow_dir"));
        assert!(msg(&h, "python = 3\n").contains("python must be a string, got integer"));
        assert!(msg(&h, "clear_env = \"X\"\n").contains("clear_env must be a list"));
        assert!(msg(&h, "inherit_env = \"X\"\n").contains("inherit_env must be a list"));
        assert!(msg(&h, "max_parallel = 0\n").contains("max_parallel must be at least 1"));
        assert!(msg(&h, "provider = \"nope\"\n").contains("provider must be one of"));
        assert!(msg(&h, "[vars]\nhome = \"x\"\n").contains("[vars] home shadows a built-in"));
        assert!(msg(&h, "[vars]\nrun_dir = \"x\"\n").contains("shadows"));
        assert!(msg(&h, "[env]\nX = \"{{nope}}\"\n").contains("[env] X: unknown placeholder {{nope}}"));
        assert!(msg(&h, "[vars]\nx = 1\n").contains("vars.x must be a string"));
        assert!(msg(&h, "protocol_file = \"missing.md\"\n").contains("protocol_file"));
        assert!(msg(&h, "not toml ===\n").contains("invalid TOML"));
        let _ = std::fs::remove_dir_all(h);
    }
}
