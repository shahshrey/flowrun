//! Load, validate and expand a flow TOML file.
//!
//! The loader is strict: every unknown key, unknown dependency, dependency cycle, unknown agent,
//! unknown or missing var, missing prompt_file and leftover {{placeholder}} is an error at load
//! time, before any run state exists or any agent runs.
use crate::err::{Error, R};
use crate::pyfmt::{float_repr, list_repr, repr};
use crate::regex::Regex;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use toml::{Table, Value as T};

const TOP_KEYS: &[&str] = &["flow", "description", "context_file", "limits", "vars", "steps"];
const LIMIT_KEYS: &[&str] = &["time", "cost_usd"];
const STEP_KEYS: &[&str] = &[
    "id", "title", "after", "agent", "thread", "prompt", "prompt_file",
    "group", "on_fail", "finally",
    "check", "retry", "run", "for_each", "loop", "timeout", "when", "outputs", "decide",
    "provider", "model", "effort", "context",
];
const CHECK_KEYS: &[&str] = &["command", "question", "input", "text", "min_probability", "agent", "prompt",
    "provider", "model", "effort", "context", "max_attempts", "timeout"];
const DECIDE_KEYS: &[&str] = &["question", "input", "text", "choices"];
const RETRY_KEYS: &[&str] = &["max_attempts", "on_exhausted", "backoff"];
const FOR_EACH_KEYS: &[&str] = &[
    "flow", "items", "items_key", "item_vars", "max_items",
    "on_item_fail", "parallel", "count", "verify", "allow_empty",
];
const RUN_KEYS: &[&str] = &["command", "timeout", "retry_codes"];
const VAR_KEYS: &[&str] = &["description", "required", "pattern", "default"];

fn ferr<T>(m: String) -> R<T> {
    Err(Error::Flow(m))
}

/// Stringify a TOML value.
pub fn tstr(v: &T) -> String {
    match v {
        T::String(s) => s.clone(),
        T::Integer(i) => i.to_string(),
        T::Float(f) => float_repr(*f),
        T::Boolean(b) => if *b { "True".into() } else { "False".into() },
        T::Datetime(d) => d.to_string().replacen('T', " ", 1),
        other => trepr(other),
    }
}

/// Python-style repr of a TOML value.
pub fn trepr(v: &T) -> String {
    match v {
        T::String(s) => repr(s),
        T::Array(a) => format!("[{}]", a.iter().map(trepr).collect::<Vec<_>>().join(", ")),
        T::Table(t) => format!("{{{}}}", t.iter().map(|(k, x)| format!("{}: {}", repr(k), trepr(x))).collect::<Vec<_>>().join(", ")),
        other => tstr(other),
    }
}

fn truthy(v: Option<&T>) -> bool {
    match v {
        None => false,
        Some(T::String(s)) => !s.is_empty(),
        Some(T::Integer(i)) => *i != 0,
        Some(T::Float(f)) => *f != 0.0,
        Some(T::Boolean(b)) => *b,
        Some(T::Array(a)) => !a.is_empty(),
        Some(T::Table(t)) => !t.is_empty(),
        Some(T::Datetime(_)) => true,
    }
}

fn py_int(v: &T) -> R<i64> {
    match v {
        T::Integer(i) => Ok(*i),
        T::Float(f) => Ok(f.trunc() as i64),
        T::Boolean(b) => Ok(*b as i64),
        T::String(s) => s.trim().replace('_', "").parse::<i64>()
            .map_err(|_| Error::Other(format!("invalid literal for int() with base 10: {}", repr(s)))),
        other => Err(Error::Other(format!("int() argument must be a string or a number, not {}", trepr(other)))),
    }
}

/// '90s', '2m', '1h', 45 -> seconds.
pub fn parse_duration(v: Option<&T>, default: f64) -> R<f64> {
    let text = match v {
        None => return Ok(default),
        Some(T::String(s)) if s.is_empty() => return Ok(default),
        Some(T::Integer(i)) => return Ok(*i as f64),
        Some(T::Float(f)) => return Ok(*f),
        Some(other) => tstr(other),
    };
    let bad = || Error::Flow(format!("bad duration {} (use 30s, 2m or 1h)", v.map(trepr).unwrap_or_default()));
    let t = text.trim_matches(|c: char| c.is_whitespace());
    let (num, unit) = match t.char_indices().rev().find(|(_, c)| !c.is_whitespace()) {
        Some((i, c)) if matches!(c, 's' | 'm' | 'h') => (t[..i].trim_end(), c),
        _ => (t, ' '),
    };
    let ok = {
        let mut parts = num.splitn(2, '.');
        let a = parts.next().unwrap_or("");
        let b = parts.next();
        !a.is_empty() && a.chars().all(|c| c.is_ascii_digit()) && b.is_none_or(|b| !b.is_empty() && b.chars().all(|c| c.is_ascii_digit()))
    };
    if !ok {
        return Err(bad());
    }
    let n: f64 = num.parse().map_err(|_| bad())?;
    Ok(n * match unit {
        'm' => 60.0,
        'h' => 3600.0,
        _ => 1.0,
    })
}

/// Which CLI and model run this step, where it differs from the agent's own settings.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cli {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub context: Option<String>,
}

impl Cli {
    fn parse(t: &Table, w: &str) -> R<Cli> {
        let c = Cli { provider: opt_str(t, "provider", w)?, model: opt_str(t, "model", w)?, effort: opt_str(t, "effort", w)?, context: opt_str(t, "context", w)? };
        if let Some(x) = &c.context {
            crate::agents::check_context(x, w)?;
        }
        match &c.provider {
            Some(p) if !crate::agents::PROVIDERS.contains(&p.as_str()) =>
                ferr(format!("{w}: provider must be one of {}, got {}", crate::agents::PROVIDERS.join(", "), repr(p))),
            _ => Ok(c),
        }
    }
    pub fn text(&self) -> String {
        [("provider", &self.provider), ("model", &self.model), ("effort", &self.effort), ("context", &self.context)].iter()
            .filter_map(|(k, v)| v.as_ref().map(|v| format!("{k}={v}"))).collect::<Vec<_>>().join(" ")
    }
}

/// One question for a decision model: yes/no, or one of `choices`.
#[derive(Debug, Clone)]
pub struct Question {
    pub question: String,
    /// What the question is about: a file (relative to the run directory) or the text itself.
    pub input: Option<String>,
    pub text: Option<String>,
    pub choices: Vec<String>,
}

impl Question {
    fn texts_mut(&mut self) -> Vec<&mut String> {
        let mut v = vec![&mut self.question];
        v.extend(self.input.iter_mut());
        v.extend(self.text.iter_mut());
        v
    }
}

/// The question/input/text/choices keys shared by [steps.check] and [steps.decide].
fn question(t: &Table, w: &str) -> R<Option<Question>> {
    let (input, text) = (opt_str(t, "input", w)?, opt_str(t, "text", w)?);
    let Some(question) = opt_str(t, "question", w)? else {
        if input.is_some() || text.is_some() {
            return ferr(format!("{w}: input and text need a question"));
        }
        return Ok(None);
    };
    if input.is_some() == text.is_some() {
        return ferr(format!("{w}: a question needs either input = \"<file>\" or text = \"<text>\""));
    }
    if input.as_ref().is_some_and(|i| i.starts_with('$')) {
        return ferr(format!("{w}: input is not a shell string; write a path relative to the run directory, or {{{{run_dir}}}}/..."));
    }
    let choices = str_list_strict(t.get("choices"), "choices", w)?;
    let distinct: HashSet<&String> = choices.iter().collect();
    if t.contains_key("choices") && (choices.len() < 2 || distinct.len() != choices.len() || choices.iter().any(|c| c.is_empty() || c.contains("{{"))) {
        return ferr(format!("{w}: choices must be at least two different fixed texts, got {}", list_repr(&choices)));
    }
    Ok(Some(Question { question: question.split_whitespace().collect::<Vec<_>>().join(" "), input, text, choices }))
}

#[derive(Debug, Clone)]
pub struct Check {
    /// Script that must exit 0; empty when only an agent checks. Runs before the agent.
    pub command: Vec<String>,
    /// Yes/no question for a decision model; passes when P(yes) >= min_probability. Runs second.
    pub question: Option<Question>,
    pub min_probability: f64,
    /// Independent reviewer: a fresh session of this agent judges the step against `prompt`.
    pub agent: Option<String>,
    pub prompt: String,
    pub cli: Cli,
    pub max_attempts: i64,
    pub timeout: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct Retry {
    pub max_attempts: i64,
    pub on_exhausted: String, // "fail" | "continue"
    pub backoff: f64,    // base seconds for exponential backoff (0 = immediate)
}

#[derive(Debug, Clone)]
pub struct ForEach {
    pub flow: String,
    pub items: String,
    pub items_key: Option<String>,
    pub item_vars: Vec<(String, String)>,
    pub on_item_fail: String, // "continue" | "stop"
    pub max_items: i64,
    pub parallel: i64,
    pub count: Option<i64>,
    pub verify: Option<String>,
    pub allow_empty: bool,
}

#[derive(Debug, Clone)]
pub struct RunCmd {
    pub command: Vec<String>,
    pub timeout: f64,
    pub retry_codes: Vec<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Agent,
    Run,
    Loop,
    ForEach,
    Decide,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Agent => "agent",
            Kind::Run => "run",
            Kind::Loop => "loop",
            Kind::ForEach => "for_each",
            Kind::Decide => "decide",
        }
    }
}

/// What a step promises to report under one name in `[steps.outputs]`.
#[derive(Debug, Clone, PartialEq)]
pub enum OutType {
    Text,
    Number,
    Boolean,
    List,
    Choice(Vec<String>),
}

impl OutType {
    pub fn describe(&self) -> String {
        match self {
            OutType::Text => "text".into(),
            OutType::Number => "a number".into(),
            OutType::Boolean => "true or false".into(),
            OutType::List => "a list".into(),
            OutType::Choice(c) => format!("one of {}", list_repr(c)),
        }
    }
    pub fn accepts(&self, v: &serde_json::Value) -> bool {
        match self {
            OutType::Text => v.is_string(),
            OutType::Number => v.is_number(),
            OutType::Boolean => v.is_boolean(),
            OutType::List => v.is_array(),
            OutType::Choice(c) => v.as_str().is_some_and(|s| c.iter().any(|x| x == s)),
        }
    }
}

/// `when = "<left> == <right>"` (or `!=`): the step runs only if this holds.
#[derive(Debug, Clone)]
pub struct When {
    pub left: String,
    pub equal: bool,
    pub right: String,
}

impl When {
    pub fn text(&self) -> String {
        format!("{} {} {}", self.left, if self.equal { "==" } else { "!=" }, self.right)
    }
}

/// Replace every `{{steps.<id>.<output>}}`. Values are inserted as they are, never expanded again.
pub fn render_refs(text: &str, value: &mut dyn FnMut(&str, &str) -> R<String>) -> R<String> {
    render_parts(text, &mut |t| Ok(t.to_string()), value)
}

/// The same, with the text between the references going through `literal`.
pub fn render_parts(text: &str, literal: &mut dyn FnMut(&str) -> R<String>, value: &mut dyn FnMut(&str, &str) -> R<String>) -> R<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("{{") {
        let inner = &rest[i + 2..];
        if !inner.trim_start().starts_with("steps.") {
            let n = if inner.starts_with('{') { 1 } else { 2 }; // {{{steps.a.x}}} holds a reference
            out.push_str(&literal(&rest[..i + n])?);
            rest = &rest[i + n..];
            continue;
        }
        let Some(end) = inner.find("}}") else {
            return ferr(format!("unfinished placeholder {}", repr(crate::pyfmt::head(&rest[i..], 60))));
        };
        let name = inner[..end].trim();
        let parts: Vec<&str> = name.split('.').collect();
        let [_, id, output] = parts[..] else {
            return ferr(format!("bad placeholder {{{{{name}}}}}: write {{{{steps.<step id>.<output>}}}}"));
        };
        out.push_str(&literal(&rest[..i])?);
        out.push_str(&value(id, output)?);
        rest = &inner[end + 2..];
    }
    out.push_str(&literal(rest)?);
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct Step {
    pub id: String,
    pub title: String,
    pub after: Vec<String>,
    pub agent: Option<String>,
    pub cli: Cli,
    pub thread: Option<String>,
    pub prompt: String,
    pub group: Option<String>,
    pub on_fail: Option<String>,
    pub finally: bool,
    pub finally_group: Option<String>,
    pub check: Option<Check>,
    pub retry: Option<Retry>,
    pub for_each: Option<ForEach>,
    pub run: Option<RunCmd>,
    pub decide: Option<Question>,
    pub loop_steps: Vec<Step>,
    pub timeout: Option<f64>,
    pub when: Option<When>,
    pub outputs: Vec<(String, OutType)>,
}

impl Step {
    /// Every field that may use `{{steps.<id>.<output>}}` (loop steps render their own).
    pub fn texts_mut(&mut self) -> Vec<&mut String> {
        let mut v = vec![&mut self.title, &mut self.prompt];
        if let Some(c) = &mut self.check {
            v.push(&mut c.prompt);
            v.extend(c.command.iter_mut());
            v.extend(c.question.iter_mut().flat_map(|q| q.texts_mut()));
        }
        if let Some(r) = &mut self.run {
            v.extend(r.command.iter_mut());
        }
        v.extend(self.decide.iter_mut().flat_map(|q| q.texts_mut()));
        if let Some(fe) = &mut self.for_each {
            v.push(&mut fe.items);
            v.extend(fe.item_vars.iter_mut().map(|(_, x)| x));
        }
        v
    }
    pub fn agent(&self) -> Option<&str> {
        self.agent.as_deref().filter(|s| !s.is_empty())
    }
    pub fn thread(&self) -> Option<&str> {
        self.thread.as_deref().filter(|s| !s.is_empty())
    }
    pub fn kind(&self) -> Kind {
        if !self.loop_steps.is_empty() {
            Kind::Loop
        } else if self.for_each.is_some() {
            Kind::ForEach
        } else if self.run.is_some() {
            Kind::Run
        } else if self.decide.is_some() {
            Kind::Decide
        } else {
            Kind::Agent
        }
    }
    pub fn is_finally(&self) -> bool {
        self.finally
    }
}

/// `[limits]`: how much active time (seconds) and money a whole run may use.
#[derive(Debug, Clone, Default)]
pub struct Limits {
    pub time: Option<f64>,
    pub cost_usd: Option<f64>,
}

impl Limits {
    fn parse(v: &T, w: &str) -> R<Limits> {
        let t = as_table(w, v)?;
        keys(w, t, LIMIT_KEYS)?;
        let positive = |x: &f64| x.is_finite() && *x > 0.0;
        let time = t.get("time").map(|v| match parse_duration(Some(v), 0.0)? {
            x if positive(&x) => Ok(x),
            _ => ferr(format!("{w}: time must be more than 0, got {}", trepr(v))),
        });
        let cost_usd = t.get("cost_usd").map(|v| match v.as_float().or_else(|| v.as_integer().map(|i| i as f64)).filter(positive) {
            Some(x) => Ok(x),
            None => ferr(format!("{w}: cost_usd must be a number of dollars more than 0, got {}", trepr(v))),
        });
        Ok(Limits { time: time.transpose()?, cost_usd: cost_usd.transpose()? })
    }
}

#[derive(Debug, Clone)]
pub struct Flow {
    pub name: String,
    pub limits: Limits,
    pub description: String,
    #[allow(dead_code)]
    pub vars: Vec<(String, String)>,
    pub steps: Vec<Step>,
    pub path: PathBuf,
    pub prompt_files: Vec<(String, String)>,
}

pub fn keys(where_: &str, d: &Table, allowed: &[&str]) -> R<()> {
    let bad: BTreeSet<&str> = d.keys().map(|k| k.as_str()).filter(|k| !allowed.contains(k)).collect();
    if !bad.is_empty() {
        let mut al: Vec<&str> = allowed.to_vec();
        al.sort();
        let bad: Vec<&str> = bad.into_iter().collect();
        return ferr(format!("{where_}: unknown key(s) {}; allowed {}", list_repr(&bad), list_repr(&al)));
    }
    Ok(())
}

pub fn as_table<'a>(where_: &str, v: &'a T) -> R<&'a Table> {
    v.as_table().ok_or_else(|| Error::Flow(format!("{where_}: must be a table, got {}", trepr(v))))
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Expand {{ name }} placeholders; unknown names are errors.
pub fn sub(text: &str, values: &HashMap<String, String>, where_: &str) -> R<String> {
    if !text.contains("{{") {
        return Ok(text.to_string());
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let b = text.as_bytes();
    while i < text.len() {
        if b[i] == b'{' && b.get(i + 1) == Some(&b'{') {
            if let Some((name, end)) = match_placeholder(text, i) {
                match values.get(name) {
                    Some(v) => out.push_str(v),
                    None => return ferr(format!("{where_}: unknown placeholder {{{{{name}}}}}")),
                }
                i = end;
                continue;
            }
        }
        let c = text[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    Ok(out)
}

fn match_placeholder(text: &str, start: usize) -> Option<(&str, usize)> {
    let mut it = text[start + 2..].char_indices().peekable();
    let base = start + 2;
    while let Some((_, c)) = it.peek() {
        if c.is_whitespace() {
            it.next();
        } else {
            break;
        }
    }
    let (ns, c) = it.next()?;
    if !is_ident_start(c) {
        return None;
    }
    let mut ne = ns + c.len_utf8();
    while let Some(&(j, c)) = it.peek() {
        if is_word(c) || c == '-' {
            ne = j + c.len_utf8();
            it.next();
        } else {
            break;
        }
    }
    while let Some(&(_, c)) = it.peek() {
        if c.is_whitespace() {
            it.next();
        } else {
            break;
        }
    }
    let (j, c) = it.next()?;
    if c != '}' {
        return None;
    }
    let (_, c2) = it.next()?;
    if c2 != '}' {
        return None;
    }
    Some((&text[base + ns..base + ne], base + j + 2))
}

fn sub_all(v: &T, values: &HashMap<String, String>, where_: &str) -> R<T> {
    Ok(match v {
        T::String(s) => T::String(sub(s, values, where_)?),
        T::Array(a) => T::Array(a.iter().map(|x| sub_all(x, values, where_)).collect::<R<_>>()?),
        T::Table(t) => {
            let mut o = Table::new();
            for (k, x) in t {
                o.insert(k.clone(), sub_all(x, values, where_)?);
            }
            T::Table(o)
        }
        other => other.clone(),
    })
}

/// Flow vars + caller values + builtins -> final values. Unknown caller vars are errors.
pub fn resolve_vars(raw: &Table, given: &[(String, String)], builtins: &[(String, String)], name: &str) -> R<Vec<(String, String)>> {
    let mut spec: Vec<(String, Table)> = Vec::new();
    if let Some(v) = raw.get("vars") {
        if truthy(Some(v)) {
            for (k, x) in as_table(&format!("{name}: vars"), v)? {
                if let T::Table(t) = x {
                    keys(&format!("{name}: vars.{k}"), t, VAR_KEYS)?;
                    spec.push((k.clone(), t.clone()));
                } else {
                    let mut t = Table::new();
                    t.insert("default".into(), x.clone());
                    spec.push((k.clone(), t));
                }
            }
        }
    }
    let spec_names: BTreeSet<&str> = spec.iter().map(|(k, _)| k.as_str()).collect();
    let unknown: BTreeSet<&str> = given.iter().map(|(k, _)| k.as_str()).filter(|k| !spec_names.contains(k)).collect();
    if !unknown.is_empty() {
        return ferr(format!("{name}: unknown var(s) {}; flow declares {}",
                            list_repr(&unknown.into_iter().collect::<Vec<_>>()), list_repr(&spec_names.iter().collect::<Vec<_>>())));
    }
    let clash: BTreeSet<&str> = builtins.iter().map(|(k, _)| k.as_str()).filter(|k| spec_names.contains(k)).collect();
    if !clash.is_empty() {
        return ferr(format!("{name}: var(s) {} clash with builtin vars", list_repr(&clash.into_iter().collect::<Vec<_>>())));
    }
    let mut out: Vec<(String, String)> = builtins.to_vec();
    for (k, s) in &spec {
        let val = if let Some((_, g)) = given.iter().rev().find(|(gk, _)| gk == k) {
            g.clone()
        } else if let Some(d) = s.get("default") {
            tstr(d)
        } else if truthy(s.get("required")) {
            let desc = s.get("description").map(tstr).unwrap_or_default();
            return ferr(format!("{name}: required var {} not given ({desc})", repr(k)));
        } else {
            String::new()
        };
        if let Some(p) = s.get("pattern") {
            if truthy(Some(p)) {
                let pat = tstr(p);
                let re = Regex::new(&pat).map_err(|e| Error::Flow(format!("{name}: var {k}: bad pattern {pat}: {e}")))?;
                if !re.fullmatch(&val) {
                    return ferr(format!("{name}: var {k}={} does not match {pat}", repr(&val)));
                }
            }
        }
        out.push((k.clone(), val));
    }
    Ok(out)
}

fn step_id_ok(s: &str) -> bool {
    let mut cs = s.chars();
    matches!(cs.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && cs.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn str_list_strict(v: Option<&T>, field: &str, w: &str) -> R<Vec<String>> {
    match v {
        None => Ok(vec![]),
        Some(T::Array(a)) if a.iter().all(|x| x.is_str()) => Ok(a.iter().map(tstr).collect()),
        Some(other) => ferr(format!("{w}: {field} must be a list of strings, got {}", trepr(other))),
    }
}

fn opt_str(d: &Table, k: &str, w: &str) -> R<Option<String>> {
    match d.get(k) {
        None => Ok(None),
        Some(T::String(s)) => Ok(if s.is_empty() { None } else { Some(s.clone()) }),
        Some(v) => ferr(format!("{w}: {k} must be a string, got {}", trepr(v))),
    }
}

fn load_prompt_file(rel: &str, values: &HashMap<String, String>, flow_dir: &Path, where_: &str,
                    frozen: Option<&HashMap<String, String>>,
                    collected: &mut Vec<(String, String)>) -> R<String> {
    let raw_text = if let Some(m) = frozen {
        m.get(rel).cloned().ok_or_else(|| {
            Error::Flow(format!("{where_}: prompt_file {} missing from run snapshot prompts.json", repr(rel)))
        })?
    } else {
        let p = PathBuf::from(rel);
        let full = if p.is_absolute() {
            p
        } else if let Some(home) = values.get("home").filter(|h| !h.is_empty()) {
            PathBuf::from(home).join(&p)
        } else {
            flow_dir.join(&p)
        };
        let bytes = std::fs::read(&full)
            .map_err(|e| Error::Flow(format!("{where_}: prompt_file {}: {e}", full.display())))?;
        let text = String::from_utf8(bytes)
            .map_err(|e| Error::Flow(format!("{where_}: prompt_file {}: not UTF-8: {e}", full.display())))?;
        crate::pyfmt::universal_newlines(text)
    };
    if !collected.iter().any(|(k, _)| k == rel) {
        collected.push((rel.to_string(), raw_text.clone()));
    }
    sub(&raw_text, values, &format!("{where_} prompt_file"))
}

fn step(raw_in: &T, where_: &str, values: &HashMap<String, String>, flow_dir: &Path,
        frozen: Option<&HashMap<String, String>>, collected: &mut Vec<(String, String)>) -> R<Step> {
    let raw = as_table(where_, raw_in)?;
    keys(where_, raw, STEP_KEYS)?;
    let sid = match raw.get("id") {
        Some(v) if step_id_ok(&tstr(v)) => tstr(v),
        other => return ferr(format!("{where_}: step id missing or not lowercase-hyphen: {}", other.map(trepr).unwrap_or("None".into()))),
    };
    let w = format!("{where_} ({sid})");
    let raw_loop: Vec<T> = match raw.get("loop") {
        Some(T::Array(a)) => a.clone(),
        Some(v) if truthy(Some(v)) => vec![v.clone()],
        _ => vec![],
    };
    let mut without = raw.clone();
    without.remove("loop");
    let d = match sub_all(&T::Table(without), values, &w)? {
        T::Table(t) => t,
        _ => unreachable!(),
    };

    let agent = opt_str(&d, "agent", &w)?;
    let thread = opt_str(&d, "thread", &w)?;
    let group = opt_str(&d, "group", &w)?;
    let (finally, finally_group) = match d.get("finally") {
        None => (false, None),
        Some(T::Boolean(b)) => (*b, None),
        Some(T::String(s)) if !s.is_empty() => (true, Some(s.clone())),
        Some(T::String(_)) => (false, None),
        Some(v) => return ferr(format!("{w}: finally must be true, false, or a group id, got {}", trepr(v))),
    };
    let on_fail = opt_str(&d, "on_fail", &w)?;
    if let Some(ref of) = on_fail {
        if of != "stop_group" {
            return ferr(format!("{w}: on_fail must be \"stop_group\", got {}", repr(of)));
        }
        if group.is_none() {
            return ferr(format!("{w}: on_fail = \"stop_group\" requires group = \"<group id>\""));
        }
    }
    if group.is_some() && finally {
        return ferr(format!("{w}: a step cannot set both group and finally"));
    }

    let prompt_inline = d.get("prompt").map(tstr);
    let prompt_file = opt_str(&d, "prompt_file", &w)?;
    if prompt_inline.is_some() && prompt_file.is_some() {
        return ferr(format!("{w}: set either prompt or prompt_file, not both"));
    }
    let has_prompt = prompt_inline.is_some() || prompt_file.is_some();
    let prompt = if let Some(pf) = prompt_file {
        load_prompt_file(&pf, values, flow_dir, &w, frozen, collected)?
    } else {
        prompt_inline.unwrap_or_default()
    };

    let after = str_list_strict(d.get("after"), "after", &w)?;

    let mut st = Step {
        id: sid.clone(),
        title: d.get("title").map(tstr).unwrap_or_else(|| sid.clone()),
        after,
        agent,
        cli: Cli::parse(&d, &w)?,
        thread,
        prompt,
        group,
        on_fail,
        finally,
        finally_group,
        check: None,
        retry: None,
        for_each: None,
        run: None,
        decide: None,
        loop_steps: vec![],
        timeout: None,
        when: None,
        outputs: vec![],
    };
    if let Some(raw_when) = opt_str(raw, "when", &w)? {
        // split before vars are filled in, so a value can never change the comparison
        let (l, r, equal) = match (raw_when.split_once(" == "), raw_when.split_once(" != ")) {
            (Some((l, r)), None) => (l, r, true),
            (None, Some((l, r))) => (l, r, false),
            _ => return ferr(format!("{w}: when must be \"<value> == <value>\" or \"<value> != <value>\", got {}", repr(&raw_when))),
        };
        let side = |s: &str| sub(s.trim(), values, &w);
        st.when = Some(When { left: side(l)?, equal, right: side(r)? });
    }
    if let Some(ov) = d.get("outputs") {
        for (k, t) in as_table(&format!("{w} outputs"), ov)? {
            if !k.starts_with(is_ident_start) || !k.chars().all(is_word) {
                return ferr(format!("{w}: output name {} must use only letters, digits and _", repr(k)));
            }
            let ty = match t {
                T::String(s) if s == "text" => OutType::Text,
                T::String(s) if s == "number" => OutType::Number,
                T::String(s) if s == "boolean" => OutType::Boolean,
                T::String(s) if s == "list" => OutType::List,
                T::Array(a) if !a.is_empty() && a.iter().all(|x| x.is_str()) => OutType::Choice(a.iter().map(tstr).collect()),
                other => return ferr(format!("{w}: output {k} must be \"text\", \"number\", \"boolean\", \"list\" or a list of choices, got {}", trepr(other))),
            };
            st.outputs.push((k.clone(), ty));
        }
    }
    if d.contains_key("timeout") {
        st.timeout = Some(parse_duration(d.get("timeout"), 0.0)?);
    }
    if let Some(cv) = d.get("check") {
        let c = as_table(&format!("{w} check"), cv)?;
        keys(&format!("{w} check"), c, CHECK_KEYS)?;
        let cw = format!("{w} check");
        let command: Vec<String> = match c.get("command") {
            None => vec![],
            Some(T::Array(a)) if !a.is_empty() && a.iter().all(|x| x.is_str()) => a.iter().map(tstr).collect(),
            _ => return ferr(format!("{w}: check.command must be a non-empty list of strings")),
        };
        let agent = opt_str(c, "agent", &cw)?.filter(|a| !a.is_empty());
        let prompt = opt_str(c, "prompt", &cw)?.unwrap_or_default().trim().to_string();
        let question = question(c, &cw)?;
        if command.is_empty() && agent.is_none() && question.is_none() {
            return ferr(format!("{w}: check needs command = [...], question = \"...\" or agent = \"<name>\""));
        }
        let min_probability = match c.get("min_probability") {
            None => 0.5,
            Some(v) => {
                let p = v.as_float().or_else(|| v.as_integer().map(|i| i as f64)).unwrap_or(-1.0);
                if question.is_none() || !(0.0..=1.0).contains(&p) {
                    return ferr(format!("{w}: check.min_probability goes with a question and is from 0 to 1, got {}", trepr(v)));
                }
                p
            }
        };
        if agent.is_some() == prompt.is_empty() {
            return ferr(format!("{w}: check.agent and check.prompt (what the reviewer judges) go together"));
        }
        let cli = Cli::parse(c, &cw)?;
        if agent.is_none() && cli != Cli::default() {
            return ferr(format!("{w}: check.provider, model, effort and context need check.agent"));
        }
        st.check = Some(Check {
            command,
            question,
            min_probability,
            agent,
            prompt,
            cli,
            max_attempts: c.get("max_attempts").map(py_int).transpose()?.unwrap_or(1),
            timeout: c.get("timeout").map(|t| parse_duration(Some(t), 0.0)).transpose()?,
        });
    }
    if let Some(rv) = d.get("retry") {
        let r = as_table(&format!("{w} retry"), rv)?;
        keys(&format!("{w} retry"), r, RETRY_KEYS)?;
        let oe = r.get("on_exhausted").map(tstr).unwrap_or_else(|| "fail".into());
        if r.get("on_exhausted").is_some_and(|v| !v.is_str()) || (oe != "fail" && oe != "continue") {
            return ferr(format!("{w}: retry.on_exhausted must be fail or continue"));
        }
        st.retry = Some(Retry {
            max_attempts: r.get("max_attempts").map(py_int).transpose()?.unwrap_or(1),
            on_exhausted: oe,
            backoff: parse_duration(r.get("backoff"), 0.0)?,
        });
    }
    if let Some(dv) = d.get("for_each") {
        let fe = as_table(&format!("{w} for_each"), dv)?;
        keys(&format!("{w} for_each"), fe, FOR_EACH_KEYS)?;
        let oif = fe.get("on_item_fail").map(tstr).unwrap_or_else(|| "continue".into());
        if fe.get("on_item_fail").is_some_and(|v| !v.is_str()) || (oif != "continue" && oif != "stop") {
            return ferr(format!("{w}: for_each.on_item_fail must be continue or stop"));
        }
        if !truthy(fe.get("flow")) {
            return ferr(format!("{w}: for_each needs flow = \"<item flow name>\""));
        }
        if !fe.contains_key("items") {
            return ferr(format!("{w}: for_each needs items = \"<path to JSON with the item list>\""));
        }
        let max_items = fe.get("max_items").map(py_int).transpose()?.unwrap_or(10);
        let mut count = None;
        if let Some(cv) = fe.get("count") {
            let n: i64 = match tstr(cv).trim().parse() {
                Ok(n) => n,
                Err(_) => return ferr(format!("{w}: for_each.count must be an integer, got {}", trepr(cv))),
            };
            if n < 1 {
                return ferr(format!("{w}: for_each.count must be at least 1, got {n}"));
            }
            if n > max_items {
                return ferr(format!("{w}: for_each.count = {n} exceeds max_items = {max_items}; the batch would be refused (ask for at most {max_items})"));
            }
            count = Some(n);
        }
        let allow_empty = match fe.get("allow_empty") {
            None => false,
            Some(T::Boolean(b)) => *b,
            Some(v) => return ferr(format!("{w}: for_each.allow_empty must be true or false, got {}", trepr(v))),
        };
        if allow_empty && count.is_some() {
            return ferr(format!("{w}: for_each.allow_empty cannot be combined with for_each.count"));
        }
        let item_vars = match fe.get("item_vars") {
            Some(v) if truthy(Some(v)) => as_table(&format!("{w} for_each.item_vars"), v)?.iter().map(|(k, v)| (k.clone(), tstr(v))).collect(),
            _ => vec![],
        };
        st.for_each = Some(ForEach {
            flow: tstr(fe.get("flow").unwrap()),
            items: tstr(fe.get("items").unwrap()),
            items_key: fe.get("items_key").map(tstr),
            item_vars,
            on_item_fail: oif,
            max_items,
            parallel: fe.get("parallel").map(py_int).transpose()?.unwrap_or(2).max(1),
            count,
            verify: fe.get("verify").map(|v| tstr(v).trim().to_string()).filter(|s| !s.is_empty()),
            allow_empty,
        });
    }
    if let Some(ev) = d.get("run") {
        let rc = as_table(&format!("{w} run"), ev)?;
        keys(&format!("{w} run"), rc, RUN_KEYS)?;
        let cmd = match rc.get("command") {
            Some(T::Array(a)) if !a.is_empty() && a.iter().all(|x| x.is_str()) => a.iter().map(tstr).collect(),
            _ => return ferr(format!("{w}: run.command must be a non-empty list of strings")),
        };
        let codes = match rc.get("retry_codes") {
            None => vec![75],
            Some(T::Array(a)) => a.iter().map(py_int).collect::<R<_>>()?,
            Some(other) => return Err(Error::Other(format!("{w}: retry_codes is not a list: {}", trepr(other)))),
        };
        st.run = Some(RunCmd {
            command: cmd,
            timeout: parse_duration(rc.get("timeout"), 900.0)?,
            retry_codes: codes,
        });
    }
    if let Some(qv) = d.get("decide") {
        let dw = format!("{w} decide");
        let t = as_table(&dw, qv)?;
        keys(&dw, t, DECIDE_KEYS)?;
        match question(t, &dw)? {
            Some(q) => st.decide = Some(q),
            None => return ferr(format!("{dw}: needs question = \"...\"")),
        }
    }
    for (i, ch) in raw_loop.iter().enumerate() {
        st.loop_steps.push(step(ch, &format!("{w} loop step {}", i + 1), values, flow_dir, frozen, collected)?);
    }
    let mut kinds: Vec<&str> = vec![];
    for k in ["for_each", "run", "decide"] {
        if truthy(d.get(k)) {
            kinds.push(k);
        }
    }
    if !raw_loop.is_empty() {
        kinds.push("loop");
    }
    if !st.loop_steps.is_empty() && has_for_each(&st.loop_steps) {
        return ferr(format!("{w}: for_each inside a check loop is not supported (its items would not re-run per pass)"));
    }
    if kinds.len() > 1 {
        return ferr(format!("{w}: a step has at most one of for_each, run, decide, loop (has {})", list_repr(&kinds)));
    }
    let k = st.kind();
    if k == Kind::Agent && st.agent().is_none() && !st.is_finally() {
        return ferr(format!("{w}: agent step needs agent = \"<name>\" (or [steps.run])"));
    }
    if k == Kind::Agent && st.is_finally() && st.agent().is_none() {
        return ferr(format!("{w}: finally step needs agent or [steps.run]"));
    }
    if k != Kind::Agent && st.agent().is_some() {
        return ferr(format!("{w}: {} step must not set agent", k.name()));
    }
    if k != Kind::Agent && st.cli != Cli::default() {
        return ferr(format!("{w}: {} step must not set provider, model, effort or context", k.name()));
    }
    if k != Kind::Agent && (has_prompt || st.thread().is_some()) {
        return ferr(format!("{w}: {} step must not set prompt, prompt_file, or thread", k.name()));
    }
    if matches!(k, Kind::Loop | Kind::ForEach) {
        if st.is_finally() {
            return ferr(format!("{w}: a {} step cannot be a finally step (the steps inside it would not run after an abort)", k.name()));
        }
        if st.timeout.is_some() {
            return ferr(format!("{w}: a {} step has no timeout; set it on the steps that it runs", k.name()));
        }
    }
    if k == Kind::ForEach && (st.check.is_some() || st.retry.is_some()) {
        return ferr(format!("{w}: a {} step cannot have a check or retry (the engine would not run it)", k.name()));
    }
    if k == Kind::Loop && st.check.is_none() {
        return ferr(format!("{w}: a step with [[steps.loop]] needs a [steps.check] (the loop gate)"));
    }
    if !st.outputs.is_empty() && !matches!(k, Kind::Agent | Kind::Run) {
        return ferr(format!("{w}: outputs only work on agent and run steps"));
    }
    if let Some(q) = &st.decide {
        if st.check.is_some() {
            return ferr(format!("{w}: a decide step cannot have a check"));
        }
        let answer = if q.choices.is_empty() { OutType::Boolean } else { OutType::Choice(q.choices.clone()) };
        st.outputs = vec![("answer".into(), answer), ("probability".into(), OutType::Number)];
    }
    if st.check.is_some() && st.retry.is_some() {
        return ferr(format!("{w}: check cannot combine with retry"));
    }
    Ok(st)
}

fn has_for_each(steps: &[Step]) -> bool {
    steps.iter().any(|s| s.for_each.is_some() || has_for_each(&s.loop_steps))
}

/// A group is the set of steps that share `group = "<name>"`. `after` and `finally` may name a
/// group: here that becomes a dependency on each of its members. A plain `finally = true` step
/// (no group, no `after`) waits for every step that does not itself wait for it.
fn expand_groups(steps: &mut [Step], where_: &str) -> R<()> {
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for s in steps.iter() {
        if let Some(g) = &s.group {
            groups.entry(g.clone()).or_default().push(s.id.clone());
        }
    }
    if let Some(s) = steps.iter().find(|s| groups.contains_key(&s.id)) {
        return ferr(format!("{where_}: {} is both a step id and a group name", repr(&s.id)));
    }
    let plain: Vec<String> = steps.iter().filter(|s| s.is_finally() && s.finally_group.is_none() && s.after.is_empty()).map(|s| s.id.clone()).collect();
    for s in steps.iter_mut() {
        let mut named = std::mem::take(&mut s.after);
        if let Some(g) = &s.finally_group {
            if !groups.contains_key(g) {
                return ferr(format!("{where_}: step {} refers to unknown group {}", s.id, repr(g)));
            }
            named.push(g.clone());
        }
        for n in named {
            for id in groups.get(&n).cloned().unwrap_or_else(|| vec![n]) {
                if !s.after.contains(&id) {
                    s.after.push(id);
                }
            }
        }
        expand_groups(&mut s.loop_steps, &format!("{where_}/{}", s.id))?;
    }
    // plain finally steps wait for every step that does not (directly or not) wait for one of them
    let mut behind = plain.clone();
    while let Some(s) = steps.iter().find(|s| !behind.contains(&s.id) && s.after.iter().any(|a| behind.contains(a))) {
        behind.push(s.id.clone());
    }
    let before: Vec<String> = steps.iter().map(|s| s.id.clone()).filter(|x| !behind.contains(x)).collect();
    for s in steps.iter_mut().filter(|s| plain.contains(&s.id)) {
        s.after = before.clone();
    }
    Ok(())
}

type Scope = HashMap<String, Vec<(String, OutType)>>;

/// Each `{{steps.<id>.<output>}}` must name a declared output of a step that is sure to be settled:
/// one this step waits for (directly or not), or one its enclosing loop waits for.
fn check_refs(steps: &[Step], where_: &str, outer: &Scope) -> R<()> {
    let by_id: HashMap<&str, &Step> = steps.iter().map(|s| (s.id.as_str(), s)).collect();
    for s in steps {
        let mut before: HashSet<&str> = HashSet::new();
        let mut todo: Vec<&str> = s.after.iter().map(|x| x.as_str()).collect();
        while let Some(id) = todo.pop() {
            if before.insert(id) {
                todo.extend(by_id[id].after.iter().map(|x| x.as_str()));
            }
        }
        let mut scope: Scope = outer.iter().filter(|(k, _)| !by_id.contains_key(k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
        for id in before {
            scope.insert(id.to_string(), by_id[id].outputs.clone());
        }
        let w = format!("{where_}: step {}", s.id);
        let find = |id: &str, name: &str| -> R<OutType> {
            let Some(outs) = scope.get(id) else {
                return ferr(format!("{w} uses {{{{steps.{id}.{name}}}}} but does not wait for {} (add it to after)", repr(id)));
            };
            match outs.iter().find(|(k, _)| k == name) {
                Some((_, t)) => Ok(t.clone()),
                None => ferr(format!("{w} uses {{{{steps.{id}.{name}}}}} but step {id} declares outputs {}",
                                     list_repr(&outs.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>()))),
            }
        };
        let mut copy = s.clone();
        for t in copy.texts_mut() {
            render_refs(t, &mut |id, name| find(id, name).map(|_| String::new()))?;
        }
        let reviewer = s.check.iter().flat_map(|c| c.cli.model.iter().chain(&c.cli.effort));
        let batch = s.for_each.iter().flat_map(|f| std::iter::once(&f.flow).chain(&f.items_key).chain(&f.verify));
        for t in s.agent.iter().chain(&s.thread).chain(&s.cli.model).chain(&s.cli.effort).chain(reviewer).chain(batch) {
            render_refs(t, &mut |id, name| ferr(format!("{w}: {{{{steps.{id}.{name}}}}} cannot be used in agent, thread, model, effort or for_each flow, items_key and verify")))?;
        }
        if let Some(c) = &s.when {
            let mut types = vec![];
            for side in [&c.left, &c.right] {
                let mut ty = None;
                let shown = render_refs(side, &mut |id, name| {
                    ty = Some(find(id, name)?);
                    Ok(String::new())
                })?;
                types.push((ty.filter(|_| shown.is_empty()), side));
            }
            // a misspelled choice would silently never match
            for (a, b) in [(&types[0], &types[1]), (&types[1], &types[0])] {
                if let (Some(t), None) = (&a.0, &b.0) {
                    let ok = match t {
                        OutType::Choice(c) => c.contains(b.1),
                        OutType::Boolean => b.1 == "true" || b.1 == "false",
                        _ => true,
                    };
                    if !ok && !b.1.contains("{{") {
                        return ferr(format!("{w}: when compares {} with {}, but it is {}", a.1, repr(b.1), t.describe()));
                    }
                }
            }
        }
        check_refs(&s.loop_steps, &format!("{where_}/{}", s.id), &scope)?;
    }
    Ok(())
}

fn graph_checks(steps: &[Step], where_: &str, agents: Option<&HashSet<String>>) -> R<()> {
    let mut seen = HashSet::new();
    let dup: BTreeSet<&str> = steps.iter().filter(|s| !seen.insert(s.id.as_str())).map(|s| s.id.as_str()).collect();
    if !dup.is_empty() {
        return ferr(format!("{where_}: duplicate step ids {}", list_repr(&dup.into_iter().collect::<Vec<_>>())));
    }
    let known: HashSet<&str> = steps.iter().map(|s| s.id.as_str()).collect();
    for s in steps {
        for n in &s.after {
            if !known.contains(n.as_str()) {
                return ferr(format!("{where_}: step {} depends on unknown step {}", s.id, repr(n)));
            }
        }
        let checker = s.check.as_ref().and_then(|c| c.agent.as_deref());
        for a in s.agent().into_iter().chain(checker) {
            if agents.is_some_and(|ag| !ag.contains(a)) {
                return ferr(format!("{where_}: step {} uses unknown agent {}", s.id, repr(a)));
            }
        }
        if !s.loop_steps.is_empty() {
            graph_checks(&s.loop_steps, &format!("{where_}/{}", s.id), agents)?;
        }
    }
    topo(steps, where_)?;
    Ok(())
}

/// Stable topological order (file order where `after` allows); cycles are errors.
pub fn topo<'a>(steps: &'a [Step], where_: &str) -> R<Vec<&'a Step>> {
    let by_id: HashMap<&str, &Step> = steps.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut seen: HashMap<&str, u8> = HashMap::new();
    let mut out = vec![];
    fn visit<'a>(s: &'a Step, path: &mut Vec<&'a str>, by_id: &HashMap<&str, &'a Step>, seen: &mut HashMap<&'a str, u8>,
                 out: &mut Vec<&'a Step>, where_: &str) -> R<()> {
        match seen.get(s.id.as_str()) {
            Some(2) => return Ok(()),
            Some(1) => {
                let mut p = path.clone();
                p.push(&s.id);
                return ferr(format!("{where_}: dependency cycle {}", p.join(" -> ")));
            }
            _ => {}
        }
        seen.insert(&s.id, 1);
        path.push(&s.id);
        for n in &s.after {
            if let Some(x) = by_id.get(n.as_str()) {
                visit(x, path, by_id, seen, out, where_)?;
            }
        }
        path.pop();
        seen.insert(&s.id, 2);
        out.push(s);
        Ok(())
    }
    for s in steps {
        visit(s, &mut vec![], &by_id, &mut seen, &mut out, where_)?;
    }
    Ok(out)
}

pub fn load(path: &Path, given: &[(String, String)], builtins: &[(String, String)], agents: Option<&HashSet<String>>) -> R<Flow> {
    load_with_prompts(path, given, builtins, agents, None)
}

pub fn load_with_prompts(path: &Path, given: &[(String, String)], builtins: &[(String, String)],
                         agents: Option<&HashSet<String>>, frozen_prompts: Option<&HashMap<String, String>>) -> R<Flow> {
    let bytes = std::fs::read(path).map_err(|e| Error::Other(format!("{e}: {}", repr(&path.to_string_lossy()))))?;
    let text = String::from_utf8(bytes).map_err(|e| Error::Other(format!("'utf-8' codec can't decode {}: {e}", path.display())))?;
    let fname = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let raw: Table = toml::from_str(&text).map_err(|e| Error::Flow(format!("{fname}: TOML error: {}", e.to_string().trim_end())))?;
    let name = match raw.get("flow") {
        Some(v) if truthy(Some(v)) => tstr(v),
        _ => crate::pyfmt::stem_of(&fname).to_string(),
    };
    keys(&name, &raw, TOP_KEYS)?;
    let limits = raw.get("limits").map(|v| Limits::parse(v, &format!("{name} limits"))).transpose()?.unwrap_or_default();
    let vals = resolve_vars(&raw, given, builtins, &name)?;
    let values: HashMap<String, String> = vals.iter().cloned().collect();
    let flow_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut steps = vec![];
    let mut prompt_files = vec![];
    let flow_context = match raw.get("context_file") {
        None => None,
        Some(T::String(s)) if !s.is_empty() => {
            let expanded_path = sub(s, &values, &format!("{name} context_file"))?;
            Some(load_prompt_file(&expanded_path, &values, flow_dir, &format!("{name} context_file"), frozen_prompts, &mut prompt_files)?)
        }
        Some(T::String(_)) => None,
        Some(v) => return ferr(format!("{name}: context_file must be a string, got {}", trepr(v))),
    };
    if let Some(sv) = raw.get("steps") {
        if truthy(Some(sv)) {
            let arr = match sv {
                T::Array(a) => a.clone(),
                other => vec![other.clone()],
            };
            for (i, s) in arr.iter().enumerate() {
                steps.push(step(s, &format!("{name} step {}", i + 1), &values, flow_dir, frozen_prompts, &mut prompt_files)?);
            }
        }
    }
    if steps.is_empty() {
        return ferr(format!("{name}: no steps"));
    }
    if let Some(ref ctx) = flow_context {
        fn prepend_context(steps: &mut [Step], ctx: &str) {
            for s in steps {
                if s.kind() == Kind::Agent {
                    if s.prompt.is_empty() {
                        s.prompt = ctx.to_string();
                    } else {
                        s.prompt = format!("{ctx}\n\n{}", s.prompt);
                    }
                }
                // an agent step's reviewer sees the context as part of the step's own prompt
                if let Some(c) = s.check.as_mut().filter(|c| c.agent.is_some() && s.agent.is_none()) {
                    c.prompt = format!("{ctx}\n\n{}", c.prompt);
                }
                if !s.loop_steps.is_empty() {
                    prepend_context(&mut s.loop_steps, ctx);
                }
            }
        }
        prepend_context(&mut steps, ctx);
    }
    expand_groups(&mut steps, &name)?;
    graph_checks(&steps, &name, agents)?;
    check_refs(&steps, &name, &Scope::new())?;
    let description = sub(&raw.get("description").map(tstr).unwrap_or_default(), &values, &name)?;
    Ok(Flow { name, limits, description, vars: vals, steps, path: path.to_path_buf(), prompt_files })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(text: &str) -> (PathBuf, PathBuf) {
        let d = std::env::temp_dir().join(format!("flowrun-fl-{}", crate::pyfmt::rand_u64()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("f.toml");
        std::fs::write(&p, text).unwrap();
        (d, p)
    }

    fn b() -> Vec<(String, String)> {
        vec![("home".into(), "C:/h".into()), ("run_dir".into(), "C:/m".into()), ("py".into(), "C:/py".into()), ("run_id".into(), "r".into())]
    }

    fn try_load(text: &str, given: &[(&str, &str)]) -> R<Flow> {
        let (d, p) = tmp(text);
        let g: Vec<(String, String)> = given.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let agents: HashSet<String> = ["worker".to_string(), "checker".to_string()].into();
        let r = load(&p, &g, &b(), Some(&agents));
        let _ = std::fs::remove_dir_all(d);
        r
    }

    fn err_of(text: &str, given: &[(&str, &str)]) -> String {
        match try_load(text, given) {
            Err(Error::Flow(m)) => m,
            other => panic!("expected a flow error, got {other:?}"),
        }
    }

    #[test]
    fn unknown_dep_cycle_agent_and_var() {
        let base = r#"
flow = "f"
[vars.slot]
required = true
pattern = "^\\d{4}$"
[[steps]]
id = "a"
title = "A {{slot}}"
after = AFTER
agent = "AGENT"
[[steps]]
id = "b"
title = "B"
after = ["a"]
agent = "worker"
"#;
        let cases: &[(&str, &str, &[(&str, &str)], &str)] = &[
            ("[\"zz\"]", "worker", &[("slot", "2026")], "depends on unknown step 'zz'"),
            ("[\"b\"]", "worker", &[("slot", "2026")], "dependency cycle a -> b -> a"),
            ("[]", "nobody", &[("slot", "2026")], "uses unknown agent 'nobody'"),
            ("[]", "worker", &[], "required var 'slot' not given ()"),
            ("[]", "worker", &[("slot", "26")], "var slot='26' does not match ^\\d{4}$"),
            ("[]", "worker", &[("slot", "2026"), ("extra", "1")], "unknown var(s) ['extra']; flow declares ['slot']"),
        ];
        for (after, agent, vars, msg) in cases {
            let m = err_of(&base.replace("AFTER", after).replace("AGENT", agent), vars);
            assert!(m.contains(msg), "{m} !~ {msg}");
        }
        assert!(try_load(&base.replace("AFTER", "[]").replace("AGENT", "worker"), &[("slot", "2026")]).is_ok());
    }

    #[test]
    fn unknown_key_placeholder_and_prompt_file() {
        let m = err_of("flow = \"f\"\n[[steps]]\nid = \"a\"\nneeds = [\"b\"]\nagent = \"worker\"\n", &[]);
        assert!(m.contains("unknown key(s) ['needs']"), "{m}");
        let m = err_of("flow = \"f\"\n[[steps]]\nid = \"a\"\nprompt = \"uses {{nope}}\"\nagent = \"worker\"\n", &[]);
        assert_eq!(m, "f step 1 (a): unknown placeholder {{nope}}");
        let f = try_load("flow = \"f\"\n[vars]\nwho = \"x\"\n[[steps]]\nid = \"a\"\nprompt = \"home={{home}} dir={{ run_dir }} who={{who}} {{{who}}}\"\nagent = \"worker\"\n", &[("who", "y")]).unwrap();
        assert_eq!(f.steps[0].prompt, "home=C:/h dir=C:/m who=y {y}");

        let (d, p) = tmp("flow = \"f\"\n[vars]\nwho = \"Ada\"\n[[steps]]\nid = \"a\"\nagent = \"worker\"\nprompt_file = \"prompts/a.md\"\n");
        std::fs::create_dir_all(d.join("prompts")).unwrap();
        std::fs::write(d.join("prompts/a.md"), "Hello {{who}} in {{run_dir}}\r\n").unwrap();
        let builtins = vec![("home".into(), crate::pyfmt::pstr(&d)), ("run_dir".into(), "C:/m".into()), ("py".into(), "C:/py".into()), ("run_id".into(), "r".into())];
        let agents: HashSet<String> = ["worker".to_string()].into();
        let f = load(&p, &[], &builtins, Some(&agents)).unwrap();
        assert_eq!(f.steps[0].prompt, "Hello Ada in C:/m\n");
        // context_file prepends to every agent step (and loop steps) and is recorded in prompt_files
        std::fs::write(d.join("prompts/ctx.md"), "Shared context for {{who}}.").unwrap();
        let p2 = d.join("f2.toml");
        std::fs::write(&p2, "flow = \"f2\"\ncontext_file = \"prompts/ctx.md\"\n[vars]\nwho = \"Ada\"\n[[steps]]\nid = \"a\"\nagent = \"worker\"\nprompt = \"Do task.\"\n").unwrap();
        let f2 = load(&p2, &[], &builtins, Some(&agents)).unwrap();
        assert_eq!(f2.steps[0].prompt, "Shared context for Ada.\n\nDo task.");
        assert!(f2.prompt_files.iter().any(|(k, _)| k == "prompts/ctx.md"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn structural_rejections() {
        let rf = "flow = \"f\"\n[vars]\nmode = \"a == b\"\n[[steps]]\nid = \"t\"\nagent = \"worker\"\n[steps.outputs]\nkind = [\"bug\", \"idea\"]\nn = \"number\"\n[[steps]]\nid = \"u\"\nagent = \"worker\"\nEXTRA\n";
        for ok in ["after = [\"t\"]\nwhen = \"{{steps.t.kind}} == bug\"\nprompt = \"n is {{ steps.t.n }}\"", "when = \"{{mode}} != x\""] {
            try_load(&rf.replace("EXTRA", ok), &[]).unwrap();
        }
        for (extra, msg) in [
            ("prompt = \"{{steps.t.kind}}\"", "does not wait for 't'"),
            ("after = [\"t\"]\nprompt = \"{{steps.t.nope}}\"", "declares outputs"),
            ("after = [\"t\"]\nprompt = \"{{steps.t}}\"", "bad placeholder"),
            ("after = [\"t\"]\nthread = \"{{steps.t.kind}}\"", "cannot be used in agent, thread"),
            ("after = [\"t\"]\nwhen = \"{{steps.t.kind}} == bgu\"", "with 'bgu', but it is one of"),
            ("after = [\"t\"]\nwhen = \"{{steps.t.kind}}\"", "when must be"),
            ("[steps.outputs]\nx = \"int\"", "output x must be"),
        ] {
            let m = err_of(&rf.replace("EXTRA", extra), &[]);
            assert!(m.contains(msg), "{m} !~ {msg}");
        }
        let cl = "flow = \"f\"\n[vars]\nm = \"\"\n[[steps]]\nid = \"a\"\nagent = \"worker\"\nthread = \"t\"\nprovider = \"codex\"\n[[steps]]\nid = \"b\"\nEXTRA\n";
        let ok = try_load(&cl.replace("EXTRA", "agent = \"worker\"\nthread = \"t\"\nprovider = \"codex\"\nmodel = \"{{m}}\"\neffort = \"high\""), &[("m", "mm")]).unwrap();
        assert_eq!(ok.steps[1].cli.text(), "provider=codex model=mm effort=high");
        let unset = try_load(&cl.replace("EXTRA", "agent = \"worker\"\nmodel = \"{{m}}\""), &[]).unwrap();
        assert_eq!(unset.steps[1].cli, Cli::default(), "an empty var means: not set");
        for (extra, msg) in [
            ("agent = \"worker\"\ncontext = \"huge\"", "context must be default or long, got 'huge'"),
            ("agent = \"worker\"\nprovider = \"nope\"", "provider must be one of claude, codex"),
            ("model = \"x\"\n[steps.run]\ncommand = [\"x\"]", "run step must not set provider, model, effort or context"),
            ("agent = \"worker\"\n[steps.check]\ncommand = [\"x\"]\nmodel = \"x\"", "need check.agent"),
        ] {
            let m = err_of(&cl.replace("EXTRA", extra), &[]);
            assert!(m.contains(msg), "{m} !~ {msg}");
        }
        let ck = "flow = \"f\"\n[[steps]]\nid = \"a\"\nagent = \"worker\"\n[steps.check]\nEXTRA\n";
        for (extra, msg) in [
            ("max_attempts = 2", "check needs command = [...]"),
            ("agent = \"worker\"", "check.agent and check.prompt"),
            ("command = [\"x\"]\nprompt = \"p\"", "check.agent and check.prompt"),
            ("command = []", "check.command must be a non-empty list"),
            ("agent = \"worker\"\nprompt = \"p\"\nmodel = \"{{steps.x.y}}\"", "cannot be used in agent, thread, model"),
            ("agent = \"nobody\"\nprompt = \"p\"", "uses unknown agent 'nobody'"),
        ] {
            let m = err_of(&ck.replace("EXTRA", extra), &[]);
            assert!(m.contains(msg), "{m} !~ {msg}");
        }
        for (extra, msg) in [
            ("question = \"q\"", "needs either input"),
            ("question = \"q\"\ninput = \"a\"\ntext = \"b\"", "needs either input"),
            ("question = \"q\"\ninput = \"$RUN_DIR/a\"", "not a shell string"),
            ("question = \"q\"\ninput = \"a\"\nmin_probability = 2", "from 0 to 1"),
            ("command = [\"x\"]\nmin_probability = 0.9", "goes with a question"),
        ] {
            let m = err_of(&ck.replace("EXTRA", extra), &[]);
            assert!(m.contains(msg), "{m} !~ {msg}");
        }
        let dc = "flow = \"f\"\n[[steps]]\nid = \"d\"\n[steps.decide]\nquestion = \"q\"\ntext = \"t\"\nCH\n[[steps]]\nid = \"n\"\nafter = [\"d\"]\nagent = \"worker\"\nwhen = \"{{steps.d.answer}} == VAL\"\n";
        for (ch, val, msg) in [
            ("", "true", ""),
            ("choices = [\"a\", \"b\"]", "b", ""),
            ("", "yes", "it is true or false"),
            ("choices = [\"a\", \"b\"]", "c", "it is one of"),
            ("choices = [\"a\"]", "a", "at least two different"),
        ] {
            let text = dc.replace("CH", ch).replace("VAL", val);
            if msg.is_empty() {
                try_load(&text, &[]).unwrap();
            } else {
                let m = err_of(&text, &[]);
                assert!(m.contains(msg), "{m} !~ {msg}");
            }
        }
        let both = try_load(&ck.replace("EXTRA", "command = [\"x\"]\nagent = \"worker\"\nprompt = \" Good? \""), &[]).unwrap();
        assert_eq!(both.steps[0].check.as_ref().unwrap().prompt, "Good?");
        let fe_loop = "flow = \"f\"\n[[steps]]\nid = \"loop\"\n[steps.check]\ncommand = [\"c.py\"]\n[[steps.loop]]\nid = \"d\"\n[steps.loop.for_each]\nflow = \"x\"\nitems = \"x.json\"\n";
        assert!(err_of(fe_loop, &[]).contains("for_each inside a check loop"));
        assert!(err_of("flow = \"f\"\n[[steps]]\nid = \"d\"\n[steps.for_each]\nitems = \"x\"\n", &[]).contains("for_each needs flow"));
        assert!(err_of("flow = \"f\"\n[[steps]]\nid = \"Bad_Id\"\n", &[]).contains("step id missing or not lowercase-hyphen: 'Bad_Id'"));
        assert!(err_of("flow = \"x\"\n", &[]).contains("x: no steps"));
        assert!(err_of("flow = \"f\"\n[[steps]]\nid = \"a\"\n", &[]).contains("agent step needs agent"));
        assert!(err_of("flow = \"f\"\n[[steps]]\nid = \"a\"\nagent = \"worker\"\nafter = \"b\"\n", &[]).contains("after must be a list of strings"));
        assert!(err_of("flow = \"f\"\n[[steps]]\nid = \"a\"\nagent = \"worker\"\nprompt = \"x\"\nprompt_file = \"y\"\n", &[]).contains("not both"));
        assert!(err_of("flow = \"f\"\n[[steps]]\nid = \"a\"\nagent = \"worker\"\n[steps.run]\ncommand = [\"x\"]\n", &[]).contains("run step must not set agent"));
        assert!(err_of("flow = \"f\"\n[[steps]]\nid = \"a\"\nprompt = \"hi\"\n[steps.run]\ncommand = [\"x\"]\n", &[]).contains("run step must not set prompt"));
        let g = "flow = \"f\"\n[[steps]]\nid = \"m1\"\nagent = \"worker\"\ngroup = \"g\"\n[[steps]]\nid = \"m2\"\nagent = \"worker\"\ngroup = \"g\"\n[[steps]]\nid = \"last\"\nagent = \"worker\"\nEXTRA\n";
        for extra in ["after = [\"g\"]", "finally = \"g\"", "after = [\"m2\", \"g\"]"] {
            let mut after = try_load(&g.replace("EXTRA", extra), &[]).unwrap().steps[2].after.clone();
            after.sort();
            assert_eq!(after, vec!["m1", "m2"], "{extra}");
        }
        assert!(err_of(&g.replace("EXTRA", "finally = \"nope\""), &[]).contains("step last refers to unknown group 'nope'"));
        assert!(err_of(&g.replace("EXTRA", "after = [\"nope\"]"), &[]).contains("depends on unknown step 'nope'"));
        assert!(err_of(&g.replace("EXTRA", "after = [\"g\"]\ngroup = \"g\""), &[]).contains("dependency cycle"));
        assert!(err_of(&g.replace("\"last\"", "\"g\"").replace("EXTRA", ""), &[]).contains("'g' is both a step id and a group name"));
        let cnt = "flow = \"f\"\n[vars]\ncount = \"4\"\n[[steps]]\nid = \"d\"\n[steps.for_each]\nflow = \"i\"\nitems = \"x\"\nmax_items = 3\ncount = \"{{count}}\"\n";
        assert!(err_of(cnt, &[]).contains("for_each.count = 4 exceeds max_items = 3"));
        let ae = "flow = \"f\"\n[[steps]]\nid = \"d\"\n[steps.for_each]\nflow = \"i\"\nitems = \"x\"\nEXTRA\n";
        assert!(err_of(&ae.replace("EXTRA", "allow_empty = \"yes\""), &[]).contains("for_each.allow_empty must be true or false, got 'yes'"));
        assert!(err_of(&ae.replace("EXTRA", "allow_empty = true\ncount = \"2\""), &[]).contains("for_each.allow_empty cannot be combined with for_each.count"));
        assert!(err_of("flow = \"f\"\n[[steps]]\nid = \"a\"\ntimeout = \"5x\"\nagent = \"worker\"\n", &[]).contains("bad duration '5x'"));
    }

    #[test]
    fn bad_limits_are_load_errors() {
        let lf = "flow = \"f\"\nLIMITS\n[[steps]]\nid = \"a\"\nagent = \"worker\"\n";
        let of = |t: &str| try_load(&lf.replace("LIMITS", t), &[]).map(|f| (f.limits.time, f.limits.cost_usd)).unwrap();
        assert_eq!(of("[limits]\ntime = \"2h\"\ncost_usd = 5.0"), (Some(7200.0), Some(5.0)));
        assert_eq!(of("[limits]\ncost_usd = 5"), (None, Some(5.0)));
        assert_eq!(of("[limits]\ntime = 90"), (Some(90.0), None));
        assert_eq!(of(""), (None, None));
        for (bad, msg) in [
            ("[limits]\nhours = 2", "f limits: unknown key(s) ['hours']; allowed ['cost_usd', 'time']"),
            ("limits = 5", "f limits: must be a table"),
            ("[limits]\ntime = \"2 days\"", "bad duration '2 days'"),
            ("[limits]\ntime = \"0s\"", "f limits: time must be more than 0, got '0s'"),
            ("[limits]\ntime = \"\"", "time must be more than 0"),
            ("[limits]\ntime = -5", "time must be more than 0"),
            ("[limits]\ntime = inf", "time must be more than 0"),
            ("[limits]\ncost_usd = 0", "f limits: cost_usd must be a number of dollars more than 0, got 0"),
            ("[limits]\ncost_usd = -1.5", "cost_usd must be"),
            ("[limits]\ncost_usd = nan", "cost_usd must be"),
            ("[limits]\ncost_usd = \"5\"", "cost_usd must be"),
            ("[limits]\ncost_usd = true", "cost_usd must be"),
        ] {
            let m = err_of(&lf.replace("LIMITS", bad), &[]);
            assert!(m.contains(msg), "{m} !~ {msg}");
        }
    }

    #[test]
    fn example_flows_load() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("flows");
        let agents: HashSet<String> = ["writer".to_string(), "reviewer".to_string()].into();
        for n in ["batch", "batch-item", "hello", "review-loop"] {
            let given: Vec<(String, String)> = match n {
                "batch-item" => vec![("slug".into(), "a-note".into()), ("topic".into(), "C:/x".into()), ("out_dir".into(), "C:/x".into())],
                "review-loop" => vec![("topic".into(), "C:/x".into())],
                _ => vec![],
            };
            let f = load(&root.join(format!("{n}.toml")), &given, &b(), Some(&agents)).unwrap();
            assert!(!f.steps.is_empty());
        }
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration(Some(&T::String("2m".into())), 0.0).unwrap(), 120.0);
        assert_eq!(parse_duration(Some(&T::String(" 1.5 h ".into())), 0.0).unwrap(), 5400.0);
        assert_eq!(parse_duration(Some(&T::Integer(45)), 0.0).unwrap(), 45.0);
        assert_eq!(parse_duration(None, 7.0).unwrap(), 7.0);
        assert!(parse_duration(Some(&T::String("1.s".into())), 0.0).is_err());
    }
}
