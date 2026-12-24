//! A small backtracking regex engine for flow var `pattern`s (Python `re.fullmatch` semantics
//! for the common syntax: literals, `.`, classes `[a-z\d]`/`[^...]`, `\d \w \s \D \W \S \b \B`,
//! `^ $ \A \Z`, groups `( )` `(?: )` `(?P<n> )`, alternation, and greedy/lazy `* + ? {n} {n,} {n,m}`).
//! The only approved crates are serde/serde_json/toml, so no regex crate.

#[derive(Debug, Clone)]
enum Item {
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

#[derive(Debug, Clone)]
enum Node {
    Char(char),
    Any,
    Class { items: Vec<Item>, neg: bool },
    Start,
    End,      // $ : end, or before a final \n
    StrEnd,   // \Z
    WordB(bool),
    Group(Vec<Vec<Node>>),
    Repeat { node: Box<Node>, min: usize, max: usize, greedy: bool },
}

#[derive(Debug)]
pub struct Regex {
    alts: Vec<Vec<Node>>,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_digit(c: char) -> bool {
    // Python's str \d is Unicode Nd; ASCII plus the common non-ASCII decimal blocks via is_numeric
    c.is_ascii_digit() || (!c.is_ascii() && c.is_numeric() && !c.is_alphabetic() && unicode_decimal(c))
}

fn unicode_decimal(c: char) -> bool {
    // Nd ranges start at a code point ending in 0 and span 10; approximate: the code point's
    // block of ten all numeric (excludes fractions/roman numerals which are No/Nl)
    let base = c as u32 - (c as u32 % 16 % 10);
    (0..10).all(|k| char::from_u32(base + k).is_some_and(|x| x.is_numeric()))
}

impl Item {
    fn hit(&self, c: char) -> bool {
        match self {
            Item::Range(a, b) => *a <= c && c <= *b,
            Item::Digit(p) => is_digit(c) == *p,
            Item::Word(p) => is_word(c) == *p,
            Item::Space(p) => c.is_whitespace() == *p,
        }
    }
}

struct Parser<'a> {
    s: Vec<char>,
    i: usize,
    _src: &'a str,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }
    fn next(&mut self) -> Option<char> {
        let c = self.peek();
        self.i += 1;
        c
    }
    fn err<T>(&self, m: &str) -> Result<T, String> {
        Err(format!("{m} at position {}", self.i))
    }

    fn alts(&mut self) -> Result<Vec<Vec<Node>>, String> {
        let mut out = vec![self.seq()?];
        while self.peek() == Some('|') {
            self.i += 1;
            out.push(self.seq()?);
        }
        Ok(out)
    }

    fn seq(&mut self) -> Result<Vec<Node>, String> {
        let mut v = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            let atom = self.atom()?;
            let atom = self.quant(atom)?;
            v.push(atom);
        }
        Ok(v)
    }

    fn quant(&mut self, atom: Node) -> Result<Node, String> {
        let (min, max) = match self.peek() {
            Some('*') => {
                self.i += 1;
                (0, usize::MAX)
            }
            Some('+') => {
                self.i += 1;
                (1, usize::MAX)
            }
            Some('?') => {
                self.i += 1;
                (0, 1)
            }
            Some('{') => {
                let save = self.i;
                self.i += 1;
                let a = self.num();
                let r = if self.peek() == Some('}') {
                    self.i += 1;
                    a.map(|a| (a, a))
                } else if self.peek() == Some(',') {
                    self.i += 1;
                    let b = self.num();
                    if self.peek() == Some('}') {
                        self.i += 1;
                        Some((a.unwrap_or(0), b.unwrap_or(usize::MAX)))
                    } else {
                        None
                    }
                } else {
                    None
                };
                match r {
                    Some(x) => x,
                    None => {
                        self.i = save; // a literal '{'
                        return Ok(atom);
                    }
                }
            }
            _ => return Ok(atom),
        };
        if matches!(atom, Node::Start | Node::End | Node::StrEnd | Node::WordB(_)) {
            // Python allows e.g. ^* oddly; keep it simple
        }
        if min > max {
            return self.err("min repeat greater than max repeat");
        }
        let greedy = if self.peek() == Some('?') {
            self.i += 1;
            false
        } else {
            true
        };
        if matches!(self.peek(), Some('*') | Some('+')) {
            return self.err("multiple repeat");
        }
        Ok(Node::Repeat { node: Box::new(atom), min, max, greedy })
    }

    fn num(&mut self) -> Option<usize> {
        let st = self.i;
        while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
            self.i += 1;
        }
        if self.i == st {
            None
        } else {
            self.s[st..self.i].iter().collect::<String>().parse().ok()
        }
    }

    fn atom(&mut self) -> Result<Node, String> {
        let c = self.next().unwrap();
        Ok(match c {
            '.' => Node::Any,
            '^' => Node::Start,
            '$' => Node::End,
            '*' | '+' | '?' => return self.err("nothing to repeat"),
            '(' => {
                if self.peek() == Some('?') {
                    self.i += 1;
                    match self.next() {
                        Some(':') => {}
                        Some('P') if self.peek() == Some('<') => {
                            while let Some(c) = self.next() {
                                if c == '>' {
                                    break;
                                }
                            }
                        }
                        Some('<') => {
                            while let Some(c) = self.next() {
                                if c == '>' {
                                    break;
                                }
                            }
                        }
                        _ => return self.err("unsupported group syntax"),
                    }
                }
                let a = self.alts()?;
                if self.next() != Some(')') {
                    return self.err("missing ), unterminated subpattern");
                }
                Node::Group(a)
            }
            ')' => return self.err("unbalanced parenthesis"),
            '[' => self.class()?,
            '\\' => self.escape(false)?.unwrap_or_else(|| unreachable!()),
            c => Node::Char(c),
        })
    }

    fn escape_char(c: char) -> Option<char> {
        Some(match c {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'f' => '\u{c}',
            'v' => '\u{b}',
            'a' => '\u{7}',
            '0' => '\0',
            _ => return None,
        })
    }

    fn escape(&mut self, in_class: bool) -> Result<Option<Node>, String> {
        let c = match self.next() {
            Some(c) => c,
            None => return self.err("bad escape (end of pattern)"),
        };
        let cls = |it: Item| Node::Class { items: vec![it], neg: false };
        Ok(Some(match c {
            'd' => cls(Item::Digit(true)),
            'D' => cls(Item::Digit(false)),
            'w' => cls(Item::Word(true)),
            'W' => cls(Item::Word(false)),
            's' => cls(Item::Space(true)),
            'S' => cls(Item::Space(false)),
            'b' if !in_class => Node::WordB(true),
            'B' if !in_class => Node::WordB(false),
            'A' if !in_class => Node::Start,
            'Z' if !in_class => Node::StrEnd,
            'b' => Node::Char('\u{8}'),
            'x' => {
                let h: String = (0..2).filter_map(|_| self.next()).collect();
                Node::Char(u32::from_str_radix(&h, 16).ok().and_then(char::from_u32).ok_or("bad \\x escape")?)
            }
            'u' => {
                let h: String = (0..4).filter_map(|_| self.next()).collect();
                Node::Char(u32::from_str_radix(&h, 16).ok().and_then(char::from_u32).ok_or("bad \\u escape")?)
            }
            c if c.is_ascii_alphanumeric() => match Self::escape_char(c) {
                Some(x) => Node::Char(x),
                None => return self.err(&format!("bad escape \\{c}")),
            },
            c => Node::Char(c),
        }))
    }

    fn class(&mut self) -> Result<Node, String> {
        let mut neg = false;
        if self.peek() == Some('^') {
            neg = true;
            self.i += 1;
        }
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let c = match self.next() {
                Some(c) => c,
                None => return self.err("unterminated character set"),
            };
            if c == ']' && !first {
                break;
            }
            first = false;
            let lo = if c == '\\' {
                match self.escape(true)? {
                    Some(Node::Char(x)) => x,
                    Some(Node::Class { items: it, .. }) => {
                        items.extend(it);
                        continue;
                    }
                    _ => return self.err("bad escape in class"),
                }
            } else {
                c
            };
            if self.peek() == Some('-') && self.s.get(self.i + 1).is_some_and(|x| *x != ']') {
                self.i += 1;
                let hc = self.next().unwrap();
                let hi = if hc == '\\' {
                    match self.escape(true)? {
                        Some(Node::Char(x)) => x,
                        _ => return self.err("bad character range"),
                    }
                } else {
                    hc
                };
                if hi < lo {
                    return self.err("bad character range");
                }
                items.push(Item::Range(lo, hi));
            } else {
                items.push(Item::Range(lo, lo));
            }
        }
        Ok(Node::Class { items, neg })
    }
}

impl Regex {
    pub fn new(src: &str) -> Result<Regex, String> {
        let mut p = Parser { s: src.chars().collect(), i: 0, _src: src };
        let alts = p.alts()?;
        if p.i < p.s.len() {
            return p.err("unbalanced parenthesis");
        }
        Ok(Regex { alts })
    }

    /// re.fullmatch(pattern, text) is not None
    pub fn fullmatch(&self, text: &str) -> bool {
        let t: Vec<char> = text.chars().collect();
        let mut steps = 0usize;
        let n = t.len();
        m_alts(&self.alts, &t, 0, &mut steps, &mut |j, _| j == n)
    }
}

type K<'k> = &'k mut dyn FnMut(usize, &mut usize) -> bool;

fn m_alts(alts: &[Vec<Node>], t: &[char], i: usize, st: &mut usize, k: K) -> bool {
    for a in alts {
        if m_seq(a, t, i, st, k) {
            return true;
        }
    }
    false
}

fn m_seq(nodes: &[Node], t: &[char], i: usize, st: &mut usize, k: K) -> bool {
    *st += 1;
    if *st > 5_000_000 {
        return false; // catastrophic backtracking guard
    }
    let Some((first, rest)) = nodes.split_first() else { return k(i, st) };
    match first {
        Node::Repeat { node, min, max, greedy } => rep(node, *min, *max, *greedy, 0, usize::MAX, rest, t, i, st, k),
        Node::Group(alts) => m_alts(alts, t, i, st, &mut |j, st| m_seq(rest, t, j, st, k)),
        n => match single(n, t, i) {
            Some(j) => m_seq(rest, t, j, st, k),
            None => false,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn rep(node: &Node, min: usize, max: usize, greedy: bool, count: usize, last: usize, rest: &[Node], t: &[char],
       i: usize, st: &mut usize, k: K) -> bool {
    let can_more = count < max && last != i; // no progress -> stop iterating (empty loop guard)
    let more = |st: &mut usize, k: K| -> bool {
        if !can_more {
            return false;
        }
        match node {
            Node::Group(alts) => m_alts(alts, t, i, st, &mut |j, st| rep(node, min, max, greedy, count + 1, i, rest, t, j, st, k)),
            n => match single(n, t, i) {
                Some(j) => rep(node, min, max, greedy, count + 1, i, rest, t, j, st, k),
                None => false,
            },
        }
    };
    if count < min {
        if !can_more && count > 0 {
            return m_seq(rest, t, i, st, k); // zero-width body: remaining mins match empty
        }
        return more(st, k);
    }
    if greedy {
        more(st, k) || m_seq(rest, t, i, st, k)
    } else {
        m_seq(rest, t, i, st, k) || more(st, k)
    }
}

fn single(n: &Node, t: &[char], i: usize) -> Option<usize> {
    match n {
        Node::Char(c) => (t.get(i) == Some(c)).then_some(i + 1),
        Node::Any => t.get(i).filter(|c| **c != '\n').map(|_| i + 1),
        Node::Class { items, neg } => {
            let c = *t.get(i)?;
            (items.iter().any(|it| it.hit(c)) != *neg).then_some(i + 1)
        }
        Node::Start => (i == 0).then_some(i),
        Node::End => (i == t.len() || (i + 1 == t.len() && t[i] == '\n')).then_some(i),
        Node::StrEnd => (i == t.len()).then_some(i),
        Node::WordB(want) => {
            let a = i > 0 && is_word(t[i - 1]);
            let b = i < t.len() && is_word(t[i]);
            ((a != b) == *want).then_some(i)
        }
        Node::Group(_) | Node::Repeat { .. } => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::Regex;
    fn fm(p: &str, s: &str) -> bool {
        Regex::new(p).unwrap().fullmatch(s)
    }
    #[test]
    fn basics() {
        assert!(fm(r"^\d{4}$", "2026"));
        assert!(!fm(r"^\d{4}$", "26"));
        assert!(!fm(r"^\d{4}$", "12345"));
        assert!(fm(r"^[1-5]$", "3"));
        assert!(!fm(r"^[1-5]$", "6"));
        assert!(fm(r"^[a-z0-9]+(-[a-z0-9]+)*$", "a-note"));
        assert!(!fm(r"^[a-z0-9]+(-[a-z0-9]+)*$", "a--note"));
        assert!(fm(r"(a|ab)(c|bcd)(d*)", "abcd"));
        assert!(fm(r"x*?y", "xxy"));
        assert!(fm(r"(?:ab)+", "abab"));
        assert!(!fm(r"(?:ab)+", "aba"));
        assert!(fm(r"[^,]+", "abc"));
        assert!(fm(r"\w+\s\w+", "hé llo"));
        assert!(fm(r"(a*)*b", "aaab"));
        assert!(!fm(r"(a*)*b", "aaaaaaaaaaaaaaaaaaaaaaaaaaac"));
        assert!(fm(r"a{2,}", "aaa"));
        assert!(fm(r"a{,2}", "aa"));
        assert!(fm(r"x{", "x{"));
        assert!(Regex::new("(ab").is_err());
        assert!(Regex::new("*a").is_err());
    }
}
