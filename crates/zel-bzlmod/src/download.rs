//! Download support: URL fallback, `file://`, native `http://` and `https://` (via `ureq` +
//! `rustls`), repository cache, `--distdir`, checksum verification and `--downloader_config`
//! rewriting. Error messages follow Bazel's wording where known.

use crate::hash::{base64_encode, Algorithm, Checksum};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;
use zel_util::percent::percent_decode_lossy as percent_decode;

// ===========================================================================
// URL parsing
// ===========================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub scheme: String,
    pub userinfo: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    /// Path including query (always starts with '/' unless empty for non-hierarchical URLs).
    pub path_and_query: String,
}

impl Url {
    pub fn path(&self) -> &str {
        self.path_and_query.split('?').next().unwrap_or("")
    }

    pub fn host_header(&self) -> String {
        let h = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        match self.port {
            Some(p) if Some(p) != default_port(&self.scheme) => format!("{}:{}", h, p),
            _ => h,
        }
    }

    pub fn to_url_string(&self) -> String {
        let h = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let ui = self
            .userinfo
            .as_ref()
            .map(|u| format!("{}@", u))
            .unwrap_or_default();
        let port = self.port.map(|p| format!(":{}", p)).unwrap_or_default();
        format!(
            "{}://{}{}{}{}",
            self.scheme, ui, h, port, self.path_and_query
        )
    }

    /// Resolve a (possibly relative) redirect location against this URL.
    pub fn join(&self, loc: &str) -> Result<Url, String> {
        let mut u = if has_uri_scheme(loc) {
            str::parse::<Url>(loc)?
        } else if let Some(rest) = loc.strip_prefix("//") {
            str::parse::<Url>(&format!("{}://{}", self.scheme, rest))?
        } else {
            let mut u = self.clone();
            if loc.starts_with('/') {
                u.path_and_query = loc.to_string();
            } else if loc.starts_with('?') {
                u.path_and_query = format!("{}{}", self.path(), loc);
            } else {
                let dir = match self.path().rfind('/') {
                    Some(i) => &self.path()[..=i],
                    None => "/",
                };
                u.path_and_query = format!("{}{}", dir, loc);
            }
            if let Some(h) = u.path_and_query.find('#') {
                u.path_and_query.truncate(h);
            }
            return Ok(u);
        };
        if u.userinfo.is_none() && u.host == self.host && u.port == self.port {
            u.userinfo = self.userinfo.clone();
        }
        Ok(u)
    }
}

impl std::str::FromStr for Url {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (scheme, rest) = s
            .split_once(':')
            .ok_or_else(|| format!("Invalid URL (no scheme): {}", s))?;
        if scheme.is_empty()
            || !scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        {
            return Err(format!("Invalid URL scheme: {}", s));
        }
        let scheme = scheme.to_ascii_lowercase();
        let Some(rest) = rest.strip_prefix("//") else {
            return Ok(Url {
                scheme,
                userinfo: None,
                host: String::new(),
                port: None,
                path_and_query: rest.to_string(),
            });
        };
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..end];
        let mut tail = rest[end..].to_string();
        if let Some(h) = tail.find('#') {
            tail.truncate(h);
        }
        if tail.is_empty() {
            tail = "/".to_string();
        } else if tail.starts_with('?') {
            tail = format!("/{}", tail);
        }
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u.to_string()), h),
            None => (None, authority),
        };
        let (host, port) = if let Some(r) = hostport.strip_prefix('[') {
            let (h, after) = r
                .split_once(']')
                .ok_or_else(|| format!("Invalid URL (bad IPv6 host): {}", s))?;
            let port = match after.strip_prefix(':') {
                Some(p) if !p.is_empty() => Some(
                    p.parse::<u16>()
                        .map_err(|_| format!("Invalid port in URL: {}", s))?,
                ),
                _ => None,
            };
            (h.to_string(), port)
        } else if let Some((h, p)) = hostport.rsplit_once(':') {
            let port = if p.is_empty() {
                None
            } else {
                Some(
                    p.parse::<u16>()
                        .map_err(|_| format!("Invalid port in URL: {}", s))?,
                )
            };
            (h.to_string(), port)
        } else {
            (hostport.to_string(), None)
        };
        Ok(Url {
            scheme,
            userinfo,
            host,
            port,
            path_and_query: tail,
        })
    }
}

fn has_uri_scheme(s: &str) -> bool {
    let Some((scheme, _)) = s.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

fn file_url_to_path(u: &Url) -> Result<PathBuf, String> {
    if !u.host.is_empty() && u.host != "localhost" {
        return Err(format!(
            "Unsupported file URL host '{}': file:// URLs must be absolute paths",
            u.host
        ));
    }
    let p = percent_decode(u.path());
    if !p.starts_with('/') {
        return Err(format!(
            "file URL must have an absolute path: {}",
            u.to_url_string()
        ));
    }
    #[cfg(windows)]
    let p = {
        let b = p.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
            p[1..].to_string()
        } else {
            p
        }
    };
    Ok(PathBuf::from(p))
}

// ===========================================================================
// Minimal backtracking regex (enough for downloader_config rewrite rules)
// ===========================================================================

#[derive(Debug, Clone)]
enum Node {
    Lit(char),
    Any,
    Class(bool, Vec<(char, char)>),
    Start,
    End,
    Group(Vec<Vec<Node>>, Option<usize>),
    Repeat(Box<Node>, usize, usize, bool),
}

#[derive(Debug, Clone)]
pub struct Regex {
    alts: Vec<Vec<Node>>,
    groups: usize,
}

struct RParser<'a> {
    c: &'a [char],
    i: usize,
    groups: usize,
}

fn class_escape(c: char) -> Option<(bool, Vec<(char, char)>)> {
    let d = vec![('0', '9')];
    let w = vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')];
    let s = vec![(' ', ' '), ('\t', '\r')];
    match c {
        'd' => Some((false, d)),
        'D' => Some((true, d)),
        'w' => Some((false, w)),
        'W' => Some((true, w)),
        's' => Some((false, s)),
        'S' => Some((true, s)),
        _ => None,
    }
}

impl RParser<'_> {
    fn parse_alts(&mut self, depth: usize) -> Result<Vec<Vec<Node>>, String> {
        let mut alts = vec![self.parse_seq(depth)?];
        while self.i < self.c.len() && self.c[self.i] == '|' {
            self.i += 1;
            alts.push(self.parse_seq(depth)?);
        }
        Ok(alts)
    }
    fn parse_seq(&mut self, depth: usize) -> Result<Vec<Node>, String> {
        let mut seq = Vec::new();
        while self.i < self.c.len() {
            let ch = self.c[self.i];
            if ch == '|' || (ch == ')' && depth > 0) {
                break;
            }
            let atom = self.parse_atom(depth)?;
            let atom = self.parse_quant(atom)?;
            seq.push(atom);
        }
        Ok(seq)
    }
    fn parse_quant(&mut self, atom: Node) -> Result<Node, String> {
        if self.i >= self.c.len() {
            return Ok(atom);
        }
        let (min, max) = match self.c[self.i] {
            '*' => (0, usize::MAX),
            '+' => (1, usize::MAX),
            '?' => (0, 1),
            '{' => {
                let close = self.c[self.i..].iter().position(|&c| c == '}');
                let Some(close) = close else {
                    return Err(format!("Unclosed counted closure at index {}", self.i));
                };
                let body: String = self.c[self.i + 1..self.i + close].iter().collect();
                let (a, b) = match body.split_once(',') {
                    Some((a, b)) => (a, Some(b)),
                    None => (body.as_str(), None),
                };
                let min: usize = a
                    .parse()
                    .map_err(|_| format!("Illegal repetition at index {}", self.i))?;
                let max = match b {
                    None => min,
                    Some("") => usize::MAX,
                    Some(b) => b
                        .parse()
                        .map_err(|_| format!("Illegal repetition at index {}", self.i))?,
                };
                self.i += close;
                (min, max)
            }
            _ => return Ok(atom),
        };
        self.i += 1;
        let mut greedy = true;
        if self.i < self.c.len() && self.c[self.i] == '?' {
            greedy = false;
            self.i += 1;
        }
        if matches!(atom, Node::Start | Node::End) {
            return Ok(atom);
        }
        Ok(Node::Repeat(Box::new(atom), min, max, greedy))
    }
    fn parse_atom(&mut self, depth: usize) -> Result<Node, String> {
        let ch = self.c[self.i];
        let start = self.i;
        self.i += 1;
        match ch {
            '.' => Ok(Node::Any),
            '^' => Ok(Node::Start),
            '$' => Ok(Node::End),
            '*' | '+' | '?' => Err(format!(
                "Dangling meta character '{}' near index {}",
                ch, start
            )),
            '(' => {
                let mut idx = None;
                if self.c.get(self.i) == Some(&'?') && self.c.get(self.i + 1) == Some(&':') {
                    self.i += 2;
                } else {
                    self.groups += 1;
                    idx = Some(self.groups);
                }
                let alts = self.parse_alts(depth + 1)?;
                if self.c.get(self.i) != Some(&')') {
                    return Err(format!("Unclosed group near index {}", self.c.len()));
                }
                self.i += 1;
                Ok(Node::Group(alts, idx))
            }
            ')' => Err(format!("Unmatched closing ')' near index {}", start)),
            '[' => {
                let mut neg = false;
                if self.c.get(self.i) == Some(&'^') {
                    neg = true;
                    self.i += 1;
                }
                let mut ranges = Vec::new();
                let mut first = true;
                loop {
                    let Some(&c) = self.c.get(self.i) else {
                        return Err(format!(
                            "Unclosed character class near index {}",
                            self.c.len().saturating_sub(1)
                        ));
                    };
                    self.i += 1;
                    if c == ']' && !first {
                        break;
                    }
                    first = false;
                    let mut lo = c;
                    if c == '\\' {
                        let Some(&e) = self.c.get(self.i) else {
                            return Err("Unexpected end after backslash".to_string());
                        };
                        self.i += 1;
                        if let Some((n, r)) = class_escape(e) {
                            if !n {
                                ranges.extend(r);
                            }
                            continue;
                        }
                        lo = e;
                    }
                    if self.c.get(self.i) == Some(&'-')
                        && self.c.get(self.i + 1).map(|&c| c != ']').unwrap_or(false)
                    {
                        let mut hi = self.c[self.i + 1];
                        self.i += 2;
                        if hi == '\\' {
                            hi = *self.c.get(self.i).ok_or("Unexpected end after backslash")?;
                            self.i += 1;
                        }
                        if hi < lo {
                            return Err("Illegal character range".to_string());
                        }
                        ranges.push((lo, hi));
                    } else {
                        ranges.push((lo, lo));
                    }
                }
                Ok(Node::Class(neg, ranges))
            }
            '\\' => {
                let Some(&e) = self.c.get(self.i) else {
                    return Err("Unexpected internal error or trailing backslash".to_string());
                };
                self.i += 1;
                if let Some((n, r)) = class_escape(e) {
                    return Ok(Node::Class(n, r));
                }
                Ok(Node::Lit(match e {
                    't' => '\t',
                    'n' => '\n',
                    'r' => '\r',
                    o => o,
                }))
            }
            c => Ok(Node::Lit(c)),
        }
    }
}

type Caps = Vec<Option<(usize, usize)>>;

impl Regex {
    pub fn new(pattern: &str) -> Result<Regex, String> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut p = RParser {
            c: &chars,
            i: 0,
            groups: 0,
        };
        let alts = p.parse_alts(0)?;
        if p.i < chars.len() {
            return Err(format!("Unmatched closing ')' near index {}", p.i));
        }
        Ok(Regex {
            alts,
            groups: p.groups,
        })
    }

    /// Full-string match; returns capture groups (index 0 = whole match).
    pub fn full_match(&self, text: &str) -> Option<Vec<Option<String>>> {
        let s: Vec<char> = text.chars().collect();
        let mut caps: Caps = vec![None; self.groups + 1];
        let top = Node::Group(self.alts.clone(), None);
        let mut ok_caps = None;
        let matched = m_node(&s, &top, 0, &mut caps, &mut |p, c| {
            if p == s.len() {
                ok_caps = Some(c.clone());
                true
            } else {
                false
            }
        });
        if !matched {
            return None;
        }
        let caps = ok_caps?;
        let mut out = vec![Some(text.to_string())];
        for c in caps.iter().skip(1) {
            out.push(c.map(|(a, b)| s[a..b].iter().collect()));
        }
        Some(out)
    }
}

fn m_seq(
    s: &[char],
    nodes: &[Node],
    pos: usize,
    caps: &mut Caps,
    k: &mut dyn FnMut(usize, &mut Caps) -> bool,
) -> bool {
    let Some((first, rest)) = nodes.split_first() else {
        return k(pos, caps);
    };
    m_node(s, first, pos, caps, &mut |p, c| m_seq(s, rest, p, c, k))
}

fn m_node(
    s: &[char],
    n: &Node,
    pos: usize,
    caps: &mut Caps,
    k: &mut dyn FnMut(usize, &mut Caps) -> bool,
) -> bool {
    match n {
        Node::Lit(c) => s.get(pos) == Some(c) && k(pos + 1, caps),
        Node::Any => pos < s.len() && s[pos] != '\n' && k(pos + 1, caps),
        Node::Class(neg, ranges) => match s.get(pos) {
            Some(&c) => (ranges.iter().any(|&(a, b)| c >= a && c <= b) != *neg) && k(pos + 1, caps),
            None => false,
        },
        Node::Start => pos == 0 && k(pos, caps),
        Node::End => pos == s.len() && k(pos, caps),
        Node::Group(alts, idx) => {
            for alt in alts {
                let saved = caps.clone();
                let matched = m_seq(s, alt, pos, caps, &mut |p, c| {
                    let old = idx.map(|i| {
                        let o = c[i];
                        c[i] = Some((pos, p));
                        (i, o)
                    });
                    if k(p, c) {
                        true
                    } else {
                        if let Some((i, o)) = old {
                            c[i] = o;
                        }
                        false
                    }
                });
                if matched {
                    return true;
                }
                *caps = saved;
            }
            false
        }
        Node::Repeat(inner, min, max, greedy) => {
            m_rep(s, inner, *min, *max, *greedy, 0, pos, caps, k)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn m_rep(
    s: &[char],
    inner: &Node,
    min: usize,
    max: usize,
    greedy: bool,
    count: usize,
    pos: usize,
    caps: &mut Caps,
    k: &mut dyn FnMut(usize, &mut Caps) -> bool,
) -> bool {
    if count < min {
        return m_node(s, inner, pos, caps, &mut |p, c| {
            m_rep(s, inner, min, max, greedy, count + 1, p, c, k)
        });
    }
    if greedy {
        if count < max
            && m_node(s, inner, pos, caps, &mut |p, c| {
                if p == pos {
                    return false;
                }
                m_rep(s, inner, min, max, greedy, count + 1, p, c, k)
            })
        {
            return true;
        }
        k(pos, caps)
    } else {
        if k(pos, caps) {
            return true;
        }
        count < max
            && m_node(s, inner, pos, caps, &mut |p, c| {
                if p == pos {
                    return false;
                }
                m_rep(s, inner, min, max, greedy, count + 1, p, c, k)
            })
    }
}

fn percent_encode_segment(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{:02X}", b);
        }
    }
    out
}

fn escape_url_path(path: &str) -> String {
    path.split('/')
        .map(percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn expand_replacement(repl: &str, caps: &[Option<String>]) -> String {
    let mut out = String::new();
    let mut rest = repl;

    while !rest.is_empty() {
        if rest.starts_with('\\') && rest.len() >= 2 {
            let ch = rest.chars().nth(1).unwrap();
            out.push(ch);
            rest = &rest[1 + ch.len_utf8()..];
        } else if let Some(after) = rest.strip_prefix("${urlencode($") {
            if let Some(end) = after.find(")}") {
                let num_str = &after[..end];
                if let Ok(n) = num_str.parse::<usize>() {
                    if let Some(Some(g)) = caps.get(n) {
                        out.push_str(&escape_url_path(g));
                    }
                }
                rest = &after[end + 2..];
                continue;
            } else {
                out.push('$');
                rest = &rest[1..];
            }
        } else if let Some(after) = rest.strip_prefix("urlencode($") {
            if let Some(end) = after.find(')') {
                let num_str = &after[..end];
                if let Ok(n) = num_str.parse::<usize>() {
                    if let Some(Some(g)) = caps.get(n) {
                        out.push_str(&escape_url_path(g));
                    }
                }
                rest = &after[end + 1..];
                continue;
            } else {
                out.push('u');
                rest = &rest[1..];
            }
        } else if let Some(after) = rest.strip_prefix("${") {
            if let Some(end) = after.find('}') {
                let num_str = &after[..end];
                if let Ok(n) = num_str.parse::<usize>() {
                    if let Some(Some(g)) = caps.get(n) {
                        out.push_str(g);
                    }
                }
                rest = &after[end + 1..];
                continue;
            } else {
                out.push('$');
                rest = &rest[1..];
            }
        } else if rest.starts_with('$') && rest.len() >= 2 && rest.as_bytes()[1].is_ascii_digit() {
            let mut end = 2;
            let mut n = usize::from(rest.as_bytes()[1] - b'0');
            while end < rest.len() && rest.as_bytes()[end].is_ascii_digit() {
                let Some(next) = n
                    .checked_mul(10)
                    .and_then(|n| n.checked_add(usize::from(rest.as_bytes()[end] - b'0')))
                else {
                    break;
                };
                if next >= caps.len() {
                    break;
                }
                n = next;
                end += 1;
            }
            if let Some(Some(g)) = caps.get(n) {
                out.push_str(g);
            }
            rest = &rest[end..];
        } else {
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

// ===========================================================================
// Downloader config (--downloader_config)
// ===========================================================================

#[derive(Clone, Debug, Default)]
pub struct UrlRewriter {
    allow: Vec<String>,
    block: Vec<String>,
    rewrites: Vec<(String, Regex, String)>,
    pub all_blocked_message: Option<String>,
}

impl PartialEq for UrlRewriter {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            allow,
            block,
            rewrites,
            all_blocked_message,
        } = self;
        let Self {
            allow: o_allow,
            block: o_block,
            rewrites: o_rewrites,
            all_blocked_message: o_all_blocked_message,
        } = other;
        allow == o_allow
            && block == o_block
            && all_blocked_message == o_all_blocked_message
            && rewrites.len() == o_rewrites.len()
            && rewrites
                .iter()
                .zip(o_rewrites)
                .all(|((p1, _, r1), (p2, _, r2))| p1 == p2 && r1 == r2)
    }
}

impl Eq for UrlRewriter {}

impl UrlRewriter {
    /// Parse the contents of a downloader config file. `path` is used for error locations.
    pub fn parse(path: &str, contents: &str) -> Result<UrlRewriter, String> {
        let mut r = UrlRewriter::default();
        r.parse_into(path, contents)?;
        Ok(r)
    }

    /// Adds the directives of one config file (`UrlRewriterConfig.parseConfig`); several files
    /// share the allow/block/rewrite lists and the single `all_blocked_message`.
    pub fn parse_into(&mut self, path: &str, contents: &str) -> Result<(), String> {
        let r = self;
        let lines = contents
            .split_terminator('\n')
            .flat_map(|line| line.strip_suffix('\r').unwrap_or(line).split('\r'));
        for (n, line) in lines.enumerate() {
            // `Location.toString` omits a zero column.
            let loc = format!("{}:{}", path, n + 1);
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.is_empty() || parts[0].starts_with('#') {
                continue;
            }
            match parts[0] {
                "allow" | "block" => {
                    if parts.len() != 2 {
                        return Err(format!(
                            "{}: Only the host name is allowed after `{}`: {}",
                            loc, parts[0], line
                        ));
                    }
                    let h = parts[1].to_string();
                    if parts[0] == "allow" {
                        r.allow.push(h);
                    } else {
                        r.block.push(h);
                    }
                }
                "rewrite" => {
                    if parts.len() != 3 {
                        return Err(format!(
                            "{}: Only the matching pattern and rewrite pattern is allowed after `rewrite`: {}",
                            loc, line
                        ));
                    }
                    let re = Regex::new(parts[1]).map_err(|e| {
                        format!(
                            "{}: Invalid regex in `rewrite`: {} in `{}`",
                            loc,
                            e.replace(" near index ", " at index "),
                            parts[1]
                        )
                    })?;
                    r.rewrites
                        .push((parts[1].to_string(), re, parts[2].to_string()));
                }
                "all_blocked_message" => {
                    if parts.len() == 1 {
                        return Err(format!(
                            "{}: all_blocked_message must be followed by a message",
                            loc
                        ));
                    }
                    if r.all_blocked_message.is_some() {
                        return Err(format!(
                            "{}: At most one all_blocked_message directive is allowed",
                            loc
                        ));
                    }
                    let idx =
                        line.find("all_blocked_message").unwrap() + "all_blocked_message".len() + 1;
                    r.all_blocked_message = Some(line.get(idx..).unwrap_or("").to_string());
                }
                _ => return Err(format!("{}: Unable to parse: {}", loc, line)),
            }
        }
        Ok(())
    }

    /// `UrlRewriter.getDownloaderUrlRewriter`: `configs` are relative to the workspace root; an
    /// empty entry disables the rewriter.
    pub fn from_config_paths(
        workspace: &Path,
        configs: &[String],
    ) -> Result<Option<UrlRewriter>, String> {
        if configs.is_empty() || configs.iter().any(std::string::String::is_empty) {
            return Ok(None);
        }
        let abs: Vec<PathBuf> = configs
            .iter()
            .map(|c| {
                if Path::new(c).is_absolute() {
                    PathBuf::from(c)
                } else {
                    workspace.join(c)
                }
            })
            .collect();
        let missing: Vec<String> = abs
            .iter()
            .filter(|p| !p.exists())
            .map(|p| p.display().to_string())
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "Failed to parse downloader config: Unable to find downloader config file {}",
                missing.join(",")
            ));
        }
        let mut r = UrlRewriter::default();
        for (c, p) in configs.iter().zip(&abs) {
            let text = fs::read_to_string(p)
                .map_err(|e| format!("Failed to parse downloader config: {e}"))?;
            r.parse_into(c, &text)
                .map_err(|e| format!("Failed to parse downloader config at {e}"))?;
        }
        Ok(Some(r))
    }

    pub fn parse_file(path: &Path) -> Result<UrlRewriter, String> {
        let s = fs::read_to_string(path)
            .map_err(|e| format!("Failed to read downloader config {}: {}", path.display(), e))?;
        UrlRewriter::parse(&path.to_string_lossy(), &s)
    }

    fn host_matches(url: &Url, host: &str) -> bool {
        let h = url.host.as_str();
        h == host || h.ends_with(&format!(".{}", host))
    }

    /// Apply rewrite, then allow/block. May return an empty list.
    pub fn amend(&self, urls: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for u in urls {
            let Ok(parsed) = str::parse::<Url>(u) else {
                out.push(u.clone());
                continue;
            };
            if parsed.scheme != "http" && parsed.scheme != "https" {
                out.push(u.clone());
                continue;
            }
            let without_scheme = &u[parsed.scheme.len() + 3..];
            let mut candidates: Vec<String> = Vec::new();
            let mut matched = false;
            for (_, re, repl) in &self.rewrites {
                if let Some(caps) = re.full_match(without_scheme) {
                    matched = true;
                    let expanded = expand_replacement(repl, &caps);
                    let lower_exp = expanded.to_ascii_lowercase();
                    let s = if lower_exp.starts_with("http://") || lower_exp.starts_with("https://")
                    {
                        expanded
                    } else {
                        format!("{}://{}", parsed.scheme, expanded)
                    };
                    if !candidates.contains(&s) {
                        candidates.push(s);
                    }
                }
            }
            if !matched {
                candidates.push(u.clone());
            }
            for c in candidates {
                let Ok(cu) = str::parse::<Url>(&c) else {
                    continue;
                };
                if self.allow.iter().any(|h| Self::host_matches(&cu, h)) {
                    out.push(c);
                    continue;
                }
                let blocked = self
                    .block
                    .iter()
                    .any(|h| h == "*" || Self::host_matches(&cu, h));
                if !blocked {
                    out.push(c);
                }
            }
        }
        out
    }

    pub fn blocked_message(&self, original: &[String]) -> String {
        let mut m = format!(
            "Configured URL rewriter blocked all URLs: [{}]",
            original.join(", ")
        );
        if let Some(x) = &self.all_blocked_message {
            m.push_str(" - ");
            m.push_str(x);
        }
        m
    }
}

// ===========================================================================
// Repository cache
// ===========================================================================

/// `<root>/content_addressable/<algo>/<hex>/file` plus `id-<hash(canonical_id)>` markers.
#[derive(Clone, Debug)]
pub struct RepositoryCache {
    pub root: PathBuf,
}

impl RepositoryCache {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        RepositoryCache { root: root.into() }
    }

    pub fn entry_dir(&self, c: &Checksum) -> PathBuf {
        self.root
            .join("content_addressable")
            .join(c.algorithm.name())
            .join(c.hex())
    }

    pub fn entry_file(&self, c: &Checksum) -> PathBuf {
        self.entry_dir(c).join("file")
    }

    fn id_file(&self, c: &Checksum, canonical_id: &str) -> PathBuf {
        let h = crate::hash::to_hex(&c.algorithm.digest(canonical_id.as_bytes()));
        self.entry_dir(c).join(format!("id-{}", h))
    }

    /// Returns the cached file if present (and, when `canonical_id` is non-empty, if it was
    /// stored with that id). Verifies the checksum of the cached content.
    pub fn get(&self, c: &Checksum, canonical_id: &str) -> Result<Option<PathBuf>, String> {
        Ok(self.get_with_data(c, canonical_id)?.map(|(f, _)| f))
    }

    /// Like [`get`](Self::get), also returning the content that was read and verified, so a
    /// caller that wants the bytes does not read and hash the file a second time.
    pub fn get_with_data(
        &self,
        c: &Checksum,
        canonical_id: &str,
    ) -> Result<Option<(PathBuf, Vec<u8>)>, String> {
        let f = self.entry_file(c);
        if !f.is_file() {
            return Ok(None);
        }
        let data = fs::read(&f).map_err(|e| {
            format!(
                "Failed to read {}: {}\n\nPlease delete the directory {} and try again.",
                f.display(),
                e,
                self.entry_dir(c).display()
            )
        })?;
        if let Err(e) = c.verify(&data) {
            return Err(format!(
                "{}\n\nPlease delete the directory {} and try again.",
                e,
                self.entry_dir(c).display()
            ));
        }
        if !canonical_id.is_empty() && !self.id_file(c, canonical_id).exists() {
            return Ok(None);
        }
        open_for_mtime(&f)
            .and_then(|file| {
                file.set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::now()))
            })
            .map_err(|e| format!("Failed to touch {}: {}", f.display(), e))?;
        Ok(Some((f, data)))
    }

    pub fn put(&self, c: &Checksum, data: &[u8], canonical_id: &str) -> Result<(), String> {
        let dir = self.entry_dir(c);
        fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to create {}: {}", dir.display(), e))?;
        let tmp = dir.join(format!("tmp-{}-{}", std::process::id(), next_counter()));
        fs::write(&tmp, data).map_err(|e| format!("Failed to write {}: {}", tmp.display(), e))?;
        fs::rename(&tmp, dir.join("file"))
            .map_err(|e| format!("Failed to store cache entry {}: {}", dir.display(), e))?;
        if !canonical_id.is_empty() {
            let id_file = self.id_file(c, canonical_id);
            fs::write(&id_file, b"")
                .map_err(|e| format!("Failed to write {}: {}", id_file.display(), e))?;
        }
        Ok(())
    }
}

#[cfg(windows)]
fn open_for_mtime(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
    fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .open(path)
}

#[cfg(not(windows))]
fn open_for_mtime(path: &Path) -> std::io::Result<fs::File> {
    fs::File::open(path)
}

/// The retry knobs `resume_partial` needs.
pub(crate) struct ResumeConfig {
    pub(crate) retries: u32,
    pub(crate) retry_wait: Duration,
    pub(crate) retry_max_timeout: Duration,
}

/// Mid-body resume (`RetryingInputStream`): when a transfer broke off after some bytes and the
/// server advertised `Accept-Ranges: bytes`, re-request `Range: bytes=<offset>-` and append the
/// `206` continuation. Resuming needs a way to know the entity did not change: a strong `ETag`
/// (sent as `If-Range`) or a checksum (`verified_later`) that the assembled body is checked
/// against. Any other outcome is the original error. The attempts come out of the same budget
/// as the outer retry loop (`cfg.retries - attempt`).
/// One continuation request: extra headers and the attempt number.
pub(crate) type ResumeHop<'a> =
    dyn FnMut(&[(String, String)], u32) -> Result<SingleHopResponse, FetchError> + 'a;

pub(crate) fn resume_partial(
    cfg: &ResumeConfig,
    attempt: u32,
    checksum: Option<&Checksum>,
    mut err: FetchError,
    hop: &mut ResumeHop<'_>,
) -> Result<SingleHopResponse, FetchError> {
    let Some(partial) = err.partial.take() else {
        return Err(err);
    };
    let SingleHopResponse {
        code,
        reason,
        headers: resp_headers,
        mut body,
    } = *partial;
    let header = |h: &[(String, String)], k: &str| {
        h.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.clone())
    };
    let accepts_ranges = header(&resp_headers, "accept-ranges")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("bytes"));
    let etag = header(&resp_headers, "etag").filter(|v| !v.starts_with("W/"));
    // The checksum describes the decoded file, so it cannot vouch for an encoded body.
    let encoded = header(&resp_headers, "content-encoding")
        .is_some_and(|v| !v.trim().eq_ignore_ascii_case("identity"));
    if code != 200
        || body.is_empty()
        || !accepts_ranges
        || (etag.is_none() && (checksum.is_none() || encoded))
    {
        return Err(err);
    }
    // The total entity size, from `Content-Length` and later `Content-Range` totals.
    let mut total =
        header(&resp_headers, "content-length").and_then(|v| v.trim().parse::<u64>().ok());
    // `bytes <start>-<end>/<total>` -> (start, end, total)
    let parse_range = |r: &SingleHopResponse| -> Option<(usize, usize, Option<u64>)> {
        if r.code != 206 {
            return None;
        }
        let v = header(&r.headers, "content-range")?;
        let v = v.trim().strip_prefix("bytes ")?;
        let (span, tot) = v.split_once('/')?;
        let (start, end) = span.split_once('-')?;
        Some((
            start.trim().parse().ok()?,
            end.trim().parse().ok()?,
            tot.trim().parse().ok(),
        ))
    };
    // A continuation that names a different strong validator is another entity version.
    let same_entity = |h: &[(String, String)]| match (&etag, header(h, "etag")) {
        (Some(e), Some(n)) => *e == n,
        _ => true,
    };
    let mut finished_cleanly = false;
    let mut last_err = err;
    // Only failed continuations are charged, and they come out of the budget the outer retry
    // loop also draws on, so a flaky server cannot multiply the request count.
    // Every attempt may still try one continuation, so the final retry is never left without
    // recovery; the shared count only limits the extra ones.
    let budget = (cfg.retries + 1)
        .saturating_sub(attempt)
        .saturating_sub(RESUME_FAILURES.with(std::cell::Cell::get))
        .max(u32::from(cfg.retries > 0));
    let mut failures = 0u32;
    let mut hops = 0u32;
    while failures < budget && hops < 100_000 {
        if total.is_some_and(|n| body.len() as u64 >= n) {
            break;
        }
        hops += 1;
        let mut wait = cfg.retry_wait;
        if !cfg.retry_max_timeout.is_zero() {
            wait = wait.min(cfg.retry_max_timeout);
        }
        std::thread::sleep(wait);
        let mut h: Vec<(String, String)> =
            vec![("Range".to_string(), format!("bytes={}-", body.len()))];
        if let Some(e) = &etag {
            h.push(("If-Range".to_string(), e.clone()));
        }
        let mut failed = true;
        match hop(&h, attempt.saturating_add(failures + 1)) {
            Ok(r) => {
                if let Some((start, end, tot)) = parse_range(&r) {
                    // A complete continuation covers exactly its advertised span, and its
                    // total must agree with what is already known.
                    let consistent = same_entity(&r.headers)
                        && start == body.len()
                        && end
                            .checked_add(1)
                            .is_some_and(|e| start.checked_add(r.body.len()) == Some(e))
                        && tot.is_none_or(|t| total.is_none_or(|k| k == t))
                        && tot.or(total).is_none_or(|t| t >= (end as u64).saturating_add(1))
                        // An unknown total (`*`) is only safe with a checksum to verify.
                        && (tot.is_some() || total.is_some() || checksum.is_some());
                    if !consistent {
                        return Err(fe("Inconsistent Content-Range in resumed response", true));
                    }
                    total = total.or(tot);
                    failed = r.body.is_empty();
                    body.extend_from_slice(&r.body);
                    finished_cleanly = true;
                } else if r.code == 200 {
                    // The server ignored the range (or the entity changed): take the fresh body.
                    return Ok(r);
                } else if r.code == 403
                    || r.code == 408
                    || r.code == 429
                    || ((500..600).contains(&r.code) && r.code != 501 && r.code != 505)
                {
                    // Retryable statuses are retried like transport failures.
                    last_err = fe(format!("GET returned {}", r.code), true);
                } else {
                    return Err(last_err);
                }
            }
            Err(mut e) => {
                if let Some(p) = e.partial.take() {
                    // A truncated continuation must still lie within its advertised span.
                    let valid = same_entity(&p.headers)
                        && parse_range(&p).is_some_and(|(start, end, tot)| {
                            start == body.len()
                                && end.checked_add(1).is_some_and(|e| {
                                    start.checked_add(p.body.len()).is_some_and(|got| got <= e)
                                })
                                && tot.is_none_or(|t| total.is_none_or(|k| k == t))
                                && tot
                                    .or(total)
                                    .is_none_or(|t| t >= (end as u64).saturating_add(1))
                                && (tot.is_some() || total.is_some() || checksum.is_some())
                        });
                    if valid {
                        if total.is_none() {
                            total = parse_range(&p).and_then(|(_, _, t)| t);
                        }
                        // Progress is kept, but a transfer that broke off again still counts
                        // against the budget.
                        body.extend_from_slice(&p.body);
                    }
                }
                last_err = e;
            }
        }
        if failed {
            failures += 1;
            RESUME_FAILURES.with(|c| c.set(c.get() + 1));
        }
        if finished_cleanly && total.is_none_or(|n| body.len() as u64 >= n) {
            break;
        }
        finished_cleanly = false;
    }
    let complete = match total {
        Some(n) => body.len() as u64 == n,
        None => finished_cleanly,
    };
    if !complete {
        if let Some(n) = total {
            return Err(fe(
                format!(
                    "Download size mismatch: Content-Length was {} but got {} bytes",
                    n,
                    body.len()
                ),
                true,
            ));
        }
        return Err(fe(last_err.msg, true));
    }
    // Without a validator the pieces may come from different entity versions: let the
    // checksum decide, and retry the whole download if it disagrees.
    if etag.is_none() && checksum.is_some_and(|c| !c.matches(&body)) {
        return Err(fe("Resumed download failed checksum verification", true));
    }
    Ok(SingleHopResponse {
        code,
        reason,
        headers: resp_headers,
        body,
    })
}

/// Starts a fresh resume budget (one per fetched URL).
pub(crate) fn reset_resume_failures() {
    RESUME_FAILURES.with(|c| c.set(0));
}

fn resume_failures() -> u32 {
    RESUME_FAILURES.with(std::cell::Cell::get)
}

fn set_resume_failures(n: u32) {
    RESUME_FAILURES.with(|c| c.set(n));
}

thread_local! {
    /// Failed `Range` continuations of the URL currently being fetched.
    static RESUME_FAILURES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Whether `path` has other hard links (it may then share its inode with a cache entry).
fn is_shared_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).is_ok_and(|m| m.nlink() > 1)
    }
    #[cfg(not(unix))]
    {
        // No link count available: assume the output may share its inode with a cache entry.
        let _ = path;
        true
    }
}

/// Replaces `out` with a hardlink to `src` (`DownloadCache.get` with
/// `--experimental_repository_cache_hardlinks`); `false` means the caller must copy instead.
fn hardlink_output(src: &Path, out: &Path) -> bool {
    // `write_output` gives outputs mode 0644; a link inherits the entry's mode instead.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // A link shares the entry's mode, so only entries that are fine as an output are linked
        // (never relaxing the entry's permissions): no exec bits, not world-writable.
        match fs::metadata(src).map(|m| m.permissions().mode() & 0o777) {
            Ok(m) if m & 0o111 == 0 && m & 0o002 == 0 => {}
            _ => return false,
        }
    }
    if let Some(parent) = out.parent() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    let tmp = out.with_extension(format!(
        "zel-link-{}-{}",
        std::process::id(),
        next_counter()
    ));
    if fs::hard_link(src, &tmp).is_err() {
        return false;
    }
    if fs::rename(&tmp, out).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    true
}

fn next_counter() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static C: AtomicU64 = AtomicU64::new(0);
    C.fetch_add(1, Ordering::Relaxed)
}

// ===========================================================================
// Downloader
// ===========================================================================

/// One download request (what `repository_ctx.download` supplies).
#[derive(Clone, Debug, Default)]
pub struct DownloadRequest {
    pub urls: Vec<String>,
    pub output: PathBuf,
    /// Hex sha256 (may be empty).
    pub sha256: String,
    /// Subresource Integrity string (may be empty).
    pub integrity: String,
    pub headers: BTreeMap<String, String>,
    /// url -> {"type": "basic", "login", "password"} or {"type": "pattern", "pattern", "login", "password"}.
    pub auth: BTreeMap<String, BTreeMap<String, String>>,
    pub executable: bool,
    pub canonical_id: String,
    /// Used in error messages ("Failed to download `<context>`: download is disabled.").
    pub context: String,
    /// Optional archive type (`gz`, `tgz`, `tar.gz`, ...) used to suppress double gunzip.
    pub archive_type: String,
    /// The output is known not to be modified after the download (`download_and_extract`
    /// archives), so `--experimental_repository_cache_hardlinks` may link it
    /// (`DownloadManager`'s `mayHardlink`).
    pub may_hardlink: bool,
}

#[derive(Clone, Debug)]
pub struct DownloadResult {
    pub path: PathBuf,
    pub sha256: String,
    pub integrity: String,
    /// URL (after rewriting) that served the file; empty for cache/distdir/pre-existing hits.
    pub url: String,
    pub from_cache: bool,
}

#[cfg(test)]
type TestHttpsHopFn = Arc<
    dyn Fn(&Url, &[(String, String)], Option<&str>, u32) -> Result<SingleHopResponse, FetchError>
        + Send
        + Sync,
>;

/// Download and cache tuning flags shared by `BzlmodConfig` and `ExternalOptions`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadTuning {
    /// `--http_timeout_scaling` (raw value; non-positive or invalid counts as `1.0`).
    pub http_timeout_scaling: String,
    /// `--http_connector_retry_max_timeout`; zero means unbounded.
    pub http_connector_retry_max_timeout: Duration,
    /// `--experimental_repository_cache_hardlinks`.
    pub repository_cache_hardlinks: bool,
    /// `--repo_contents_cache_gc_max_age`.
    pub repo_contents_cache_gc_max_age: Duration,
    /// `--repo_contents_cache_gc_idle_delay`.
    pub repo_contents_cache_gc_idle_delay: Duration,
    /// `--http_max_parallel_downloads` (`HttpDownloader` fair semaphore size; also bounds concurrent
    /// registry requests during module discovery).
    pub http_max_parallel_downloads: usize,
}

impl Default for DownloadTuning {
    fn default() -> Self {
        DownloadTuning {
            http_timeout_scaling: "1.0".to_string(),
            http_connector_retry_max_timeout: Duration::ZERO,
            repository_cache_hardlinks: false,
            repo_contents_cache_gc_max_age: Duration::from_secs(14 * 86400),
            repo_contents_cache_gc_idle_delay: Duration::from_secs(5 * 60),
            http_max_parallel_downloads: DEFAULT_HTTP_MAX_PARALLEL_DOWNLOADS,
        }
    }
}

/// `--http_max_parallel_downloads` default (`CommonCommandOptions.httpMaxParallelDownloads`).
pub const DEFAULT_HTTP_MAX_PARALLEL_DOWNLOADS: usize = 8;

/// Process-wide counterpart of `HttpDownloader`'s `Semaphore(maxParallelDownloads, true)`: a fair
/// (FIFO) counting semaphore bounding concurrent HTTP downloads across all repository fetches and
/// `ctx.download(block = False)` calls. The limit is re-applied from the flag on every download.
pub(crate) struct DownloadLimiter {
    state: Mutex<LimiterState>,
    cv: Condvar,
}

struct LimiterState {
    max: usize,
    in_use: usize,
    next_ticket: u64,
    serving: u64,
}

pub(crate) struct DownloadPermit<'a>(&'a DownloadLimiter);

impl DownloadLimiter {
    pub(crate) const fn new(max: usize) -> Self {
        Self {
            state: Mutex::new(LimiterState {
                max,
                in_use: 0,
                next_ticket: 0,
                serving: 0,
            }),
            cv: Condvar::new(),
        }
    }

    /// Resizes the limiter; waiters re-check against the new size.
    pub(crate) fn set_max(&self, max: usize) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.max != max.max(1) {
            st.max = max.max(1);
            self.cv.notify_all();
        }
    }

    /// Blocks until a permit is free; waiters are served in arrival order.
    pub(crate) fn acquire(&self) -> DownloadPermit<'_> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ticket = st.next_ticket;
        st.next_ticket += 1;
        while ticket != st.serving || st.in_use >= st.max {
            st = self
                .cv
                .wait(st)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        st.serving += 1;
        st.in_use += 1;
        // The next ticket holder may also fit.
        self.cv.notify_all();
        DownloadPermit(self)
    }
}

impl Drop for DownloadPermit<'_> {
    fn drop(&mut self) {
        let mut st = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.in_use -= 1;
        self.0.cv.notify_all();
    }
}

pub(crate) static HTTP_DOWNLOAD_LIMITER: DownloadLimiter =
    DownloadLimiter::new(DEFAULT_HTTP_MAX_PARALLEL_DOWNLOADS);

impl DownloadTuning {
    pub fn timeout_scaling(&self) -> f64 {
        zel_options::converters::convert_double(self.http_timeout_scaling.trim())
            .ok()
            .filter(|f| f.is_finite() && *f > 0.0)
            .unwrap_or(1.0)
    }
}

#[derive(Clone)]
pub struct Downloader {
    pub repo_cache: Option<RepositoryCache>,
    pub distdirs: Vec<PathBuf>,
    pub disable_download: bool,
    /// Extra attempts after the first failure for transient errors (Bazel default: 5).
    pub retries: u32,
    pub retry_wait: Duration,
    pub rewriter: Option<UrlRewriter>,
    pub timeout: Duration,
    pub max_redirects: usize,
    /// `--http_timeout_scaling`: factor applied to every HTTP timeout (connect, read).
    pub timeout_scaling: f64,
    /// `--http_connector_retry_max_timeout`: upper bound for the connect timeout and the wait
    /// between retries; zero means unbounded.
    pub retry_max_timeout: Duration,
    /// `--experimental_repository_cache_hardlinks`: hardlink repository-cache hits.
    pub cache_hardlinks: bool,
    pub credential_helpers: Vec<(String, PathBuf)>,
    pub client_env: BTreeMap<String, String>,
    /// `--experimental_remote_downloader`.
    pub remote_downloader: Option<Arc<dyn crate::remote_downloader::RemoteDownloader>>,
    /// `--http_max_parallel_downloads`.
    pub max_parallel_downloads: usize,
    #[cfg(test)]
    pub(crate) extra_root_certs: Option<Vec<Vec<u8>>>,
    #[cfg(test)]
    pub(crate) https_hop_override: Option<TestHttpsHopFn>,
}

impl std::fmt::Debug for Downloader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Downloader")
            .field("repo_cache", &self.repo_cache)
            .field("distdirs", &self.distdirs)
            .field("disable_download", &self.disable_download)
            .field("retries", &self.retries)
            .field("retry_wait", &self.retry_wait)
            .field("rewriter", &self.rewriter)
            .field("timeout", &self.timeout)
            .field("max_redirects", &self.max_redirects)
            .field("timeout_scaling", &self.timeout_scaling)
            .field("retry_max_timeout", &self.retry_max_timeout)
            .field("cache_hardlinks", &self.cache_hardlinks)
            .field("credential_helpers", &self.credential_helpers)
            .field("client_env", &self.client_env)
            .field("remote_downloader", &self.remote_downloader)
            .field("max_parallel_downloads", &self.max_parallel_downloads)
            .finish()
    }
}

impl Default for Downloader {
    fn default() -> Self {
        Downloader {
            repo_cache: None,
            distdirs: Vec::new(),
            disable_download: false,
            retries: 5,
            retry_wait: Duration::from_millis(100),
            rewriter: None,
            timeout: Duration::from_secs(60),
            max_redirects: 40,
            timeout_scaling: 1.0,
            retry_max_timeout: Duration::ZERO,
            cache_hardlinks: false,
            credential_helpers: Vec::new(),
            client_env: BTreeMap::new(),
            remote_downloader: None,
            max_parallel_downloads: DEFAULT_HTTP_MAX_PARALLEL_DOWNLOADS,
            #[cfg(test)]
            extra_root_certs: None,
            #[cfg(test)]
            https_hop_override: None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct FetchError {
    pub(crate) msg: String,
    pub(crate) retryable: bool,
    /// Response head and the body bytes received before the transfer broke off, so the caller can
    /// resume with a `Range` request (`RetryingInputStream`).
    pub(crate) partial: Option<Box<SingleHopResponse>>,
}

pub(crate) fn fe(msg: impl Into<String>, retryable: bool) -> FetchError {
    FetchError {
        msg: msg.into(),
        retryable,
        partial: None,
    }
}

fn fe_partial(msg: impl Into<String>, partial: SingleHopResponse) -> FetchError {
    FetchError {
        msg: msg.into(),
        retryable: true,
        partial: Some(Box::new(partial)),
    }
}

/// Build the effective checksum from `sha256`/`integrity`.
pub fn request_checksum(sha256: &str, integrity: &str) -> Result<Option<Checksum>, String> {
    match (sha256.is_empty(), integrity.is_empty()) {
        (true, true) => Ok(None),
        (false, false) => Err("Expected either 'sha256' or 'integrity', but not both".to_string()),
        (false, true) => {
            let h = sha256.trim();
            if h.len() != 64 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(format!("Invalid SHA-256 checksum '{}'", sha256));
            }
            Checksum::sha256_hex(h).map(Some)
        }
        (true, false) => Checksum::parse_integrity(integrity).map(Some),
    }
}

impl Downloader {
    pub fn new() -> Self {
        Downloader::default()
    }

    /// Download according to `req`, writing the result to `req.output`.
    pub fn download(&self, req: &DownloadRequest) -> Result<DownloadResult, String> {
        let _span = zel_util::phase_timing::span("repo_download");
        let checksum = request_checksum(&req.sha256, &req.integrity)?;
        let context = if req.context.is_empty() {
            req.urls.first().cloned().unwrap_or_default()
        } else {
            req.context.clone()
        };

        let finish =
            |data: &[u8], url: String, from_cache: bool| -> Result<DownloadResult, String> {
                let integrity = if !req.integrity.is_empty() {
                    req.integrity.clone()
                } else if let Some(c) = &checksum {
                    c.to_integrity()
                } else {
                    format!("sha256-{}", base64_encode(&crate::hash::sha256(data)))
                };
                Ok(DownloadResult {
                    path: req.output.clone(),
                    sha256: crate::hash::sha256_hex(data),
                    integrity,
                    url,
                    from_cache,
                })
            };

        // `DownloadManager.download` amends the URLs with the rewriter before looking in the
        // caches: the "main" URL (the first rewritten one) names the cache-hit event and the
        // distdir candidates, and a request whose URLs are all blocked cannot be downloaded.
        let urls: Vec<String> = match &self.rewriter {
            Some(r) => r.amend(&req.urls),
            None => req.urls.clone(),
        };
        let main_url = urls.first().cloned().unwrap_or_default();

        // 1. Already present with the right checksum.
        let mut cache_err: Option<String> = None;
        if let Some(c) = &checksum {
            if let Ok(existing) = fs::read(&req.output) {
                if c.matches(&existing) {
                    if (req.executable || !req.may_hardlink) && is_shared_file(&req.output) {
                        // The output may be a hardlink of the cache entry; neither chmod nor a
                        // later in-place write by the rule may touch it.
                        self.write_output(&req.output, &existing, req.executable)?;
                    } else {
                        self.set_mode(&req.output, req.executable)?;
                    }
                    return finish(&existing, String::new(), true);
                }
            }
            // 2. Repository cache (a corrupt entry falls through to re-download and repair).
            if let Some(cache) = &self.repo_cache {
                match cache.get(c, &req.canonical_id) {
                    Ok(Some(f)) => {
                        if let Ok(data) = fs::read(&f) {
                            // An executable output must not share its inode with the cache entry
                            // (chmod would change the entry too), so it is always copied.
                            if !(self.cache_hardlinks
                                && req.may_hardlink
                                && !req.executable
                                && hardlink_output(&f, &req.output))
                            {
                                self.write_output(&req.output, &data, req.executable)?;
                            }
                            // `DownloadCacheHitEvent(context, cacheKey, mainUrl)`.
                            return finish(&data, main_url, true);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        cache_err = Some(e);
                    }
                }
            }
            if urls.is_empty() {
                let mut message = String::from("Cache miss and no url specified");
                if !req.urls.is_empty() {
                    if let Some(r) = &self.rewriter {
                        message.push_str(" - ");
                        message.push_str(&r.blocked_message(&req.urls));
                    }
                }
                return Err(message);
            }
            // 3. distdir.
            let names = candidate_file_names(&main_url, &req.output);
            for dir in &self.distdirs {
                for n in &names {
                    let cand = dir.join(n);
                    if !cand.is_file() {
                        continue;
                    }
                    if let Ok(data) = fs::read(&cand) {
                        if c.matches(&data) {
                            if let Some(cache) = &self.repo_cache {
                                if let Err(e) = cache.put(c, &data, &req.canonical_id) {
                                    eprintln!(
                                        "WARNING: Failed to copy {} to repository cache: {}",
                                        cand.display(),
                                        e
                                    );
                                }
                            }
                            self.write_output(&req.output, &data, req.executable)?;
                            return finish(&data, String::new(), true);
                        }
                    }
                }
            }
        }

        if self.disable_download {
            if let Some(ce) = cache_err {
                return Err(ce);
            }
            return Err(format!(
                "Failed to download {}: download is disabled.",
                context
            ));
        }

        if urls.is_empty() && !req.urls.is_empty() {
            if let Some(r) = &self.rewriter {
                return Err(r.blocked_message(&req.urls));
            }
        }
        if urls.is_empty() {
            return Err(format!(
                "Error downloading [] to {}: no URLs given",
                req.output.display()
            ));
        }

        // `DownloadManager` hands the download to `GrpcRemoteDownloader` when
        // `--experimental_remote_downloader` is set; `file:` URLs never use it, and it falls back
        // to the HTTP downloader on failure only with `--experimental_remote_downloader_local_fallback`.
        if let Some(rd) = &self.remote_downloader {
            if !urls
                .iter()
                .any(|u| u.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("file:")))
            {
                match self.remote_download(rd.as_ref(), &urls, req, checksum.as_ref(), &context) {
                    Ok(data) => {
                        if req.output.is_dir() {
                            return Err(format!("{} (Is a directory)", req.output.display()));
                        }
                        self.write_output(&req.output, &data, req.executable)?;
                        if let Some(cache) = &self.repo_cache {
                            let key = match &checksum {
                                Some(c) => c.clone(),
                                None => Checksum {
                                    algorithm: Algorithm::Sha256,
                                    digest: crate::hash::sha256(&data).to_vec(),
                                },
                            };
                            if let Err(e) = cache.put(&key, &data, &req.canonical_id) {
                                eprintln!(
                                    "WARNING: Failed to copy {} to repository cache: {}",
                                    req.output.display(),
                                    e
                                );
                            }
                        }
                        return finish(&data, main_url, false);
                    }
                    Err(e) if rd.falls_back_locally() => {
                        eprintln!("WARNING: Remote Cache: {e}");
                    }
                    Err(e) => {
                        return Err(format!(
                            "Error downloading [{}] to {}: {}",
                            urls.join(", "),
                            req.output.display(),
                            e
                        ));
                    }
                }
            }
        }

        // `HttpDownloader.download` takes a fair permit around the HTTP transfer.
        HTTP_DOWNLOAD_LIMITER.set_max(self.max_parallel_downloads);
        let _permit = HTTP_DOWNLOAD_LIMITER.acquire();
        let mut attempt = 0u32;
        let mut wait = if self.retry_max_timeout.is_zero() {
            self.retry_wait
        } else {
            self.retry_wait.min(self.retry_max_timeout)
        };
        let mut url_resume_failures: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();
        loop {
            let mut last_err = String::new();
            let mut any_retryable = false;
            for url in &urls {
                // Each URL has its own resume budget, which outer retries keep drawing down.
                set_resume_failures(url_resume_failures.get(url).copied().unwrap_or(0));
                let fetched = self.fetch_one(url, req, attempt);
                url_resume_failures.insert(url.clone(), resume_failures());
                match fetched {
                    Ok(data) => {
                        if let Some(c) = &checksum {
                            if let Err(e) = c.verify(&data) {
                                let e = if !req.integrity.is_empty() {
                                    format!(
                                        "Checksum was {}-{} but wanted {}",
                                        c.algorithm.name(),
                                        base64_encode(&c.algorithm.digest(&data)),
                                        c.to_integrity()
                                    )
                                } else {
                                    e
                                };
                                record_warning(url, &e);
                                last_err = e;
                                continue;
                            }
                        }
                        if req.output.is_dir() {
                            let e = format!("{} (Is a directory)", req.output.display());
                            record_warning(url, &e);
                            last_err = e;
                            continue;
                        }
                        self.write_output(&req.output, &data, req.executable)?;
                        if let Some(cache) = &self.repo_cache {
                            let key = match &checksum {
                                Some(c) => c.clone(),
                                None => Checksum {
                                    algorithm: Algorithm::Sha256,
                                    digest: crate::hash::sha256(&data).to_vec(),
                                },
                            };
                            if let Err(e) = cache.put(&key, &data, &req.canonical_id) {
                                eprintln!(
                                    "WARNING: Failed to copy {} to repository cache: {}",
                                    req.output.display(),
                                    e
                                );
                            }
                        }
                        return finish(&data, url.clone(), false);
                    }
                    Err(e) => {
                        any_retryable |= e.retryable;
                        // Retries of HTTP-level failures are silent (`HttpConnector`); `DownloadManager`'s own
                        // retries (`UnknownHostException`) call the downloader again, which reports every URL
                        // failure of every pass (`HttpDownloader.recordFailure`).
                        let outer =
                            e.msg.starts_with("Unknown host") || e.msg == "Connection refused";
                        if outer || !(e.retryable && attempt < self.retries) {
                            record_warning(url, &e.msg);
                        }
                        last_err = e.msg;
                    }
                }
            }
            if any_retryable && attempt < self.retries {
                if !last_err.starts_with("Unknown host") && last_err != "Connection refused" {
                    std::thread::sleep(wait);
                    wait = self.next_retry_wait(wait);
                }
                attempt += 1;
                continue;
            }
            if let Some(ce) = cache_err {
                return Err(format!(
                    "Error downloading [{}] to {}: {} ({})",
                    urls.join(", "),
                    req.output.display(),
                    last_err,
                    ce
                ));
            }
            return Err(format!(
                "Error downloading [{}] to {}: {}",
                urls.join(", "),
                req.output.display(),
                last_err
            ));
        }
    }

    /// `GrpcRemoteDownloader.download`: asks the remote downloader for the file and verifies the
    /// checksum of what it returns.
    fn remote_download(
        &self,
        rd: &dyn crate::remote_downloader::RemoteDownloader,
        urls: &[String],
        req: &DownloadRequest,
        checksum: Option<&Checksum>,
        context: &str,
    ) -> Result<Vec<u8>, String> {
        let mut fetch = crate::remote_downloader::RemoteFetch {
            urls: urls.to_vec(),
            headers: req
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), vec![v.clone()]))
                .collect(),
            checksum_sri: checksum.map(Checksum::to_integrity),
            canonical_id: req.canonical_id.clone(),
            context: context.to_string(),
            ..Default::default()
        };
        if rd.sends_credentials() {
            for url in urls {
                let credentials = match str::parse::<Url>(url) {
                    Ok(parsed) => self
                        .headers_for(url, req, &parsed)
                        .map_err(|e| e.msg)?
                        .into_iter()
                        // Only what the credentials add on top of the request's own headers.
                        .filter(|(k, v)| req.headers.get(k) != Some(v))
                        .collect(),
                    Err(_) => Vec::new(),
                };
                fetch.url_credentials.push(credentials);
            }
        }
        let data = rd.download(&fetch)?;
        if let Some(c) = checksum {
            c.verify(&data)?;
        }
        Ok(data)
    }

    fn set_mode(&self, p: &Path, exec: bool) -> Result<(), String> {
        #[cfg(unix)]
        {
            let mode = if exec { 0o755 } else { 0o644 };
            fs::set_permissions(p, fs::Permissions::from_mode(mode))
                .map_err(|e| format!("Failed to chmod {}: {}", p.display(), e))
        }
        #[cfg(not(unix))]
        {
            let _ = (p, exec);
            Ok(())
        }
    }

    fn write_output(&self, out: &Path, data: &[u8], exec: bool) -> Result<(), String> {
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
        }
        let tmp = out.with_extension(format!("zel-tmp-{}-{}", std::process::id(), next_counter()));
        fs::write(&tmp, data).map_err(|e| format!("Failed to write {}: {}", tmp.display(), e))?;
        if let Err(e) = fs::rename(&tmp, out) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("Failed to write {}: {}", out.display(), e));
        }
        self.set_mode(out, exec)
    }

    fn connect_timeout_for(&self, attempt: u32) -> Duration {
        let secs = (1u64 << attempt.min(4)).min(10);
        // Scale first so the retry cap stays a hard upper bound.
        let mut t = self.scaled(Duration::from_secs(secs).min(self.timeout));
        if !self.retry_max_timeout.is_zero() {
            t = t.min(self.retry_max_timeout);
        }
        t
    }

    /// Applies `--http_timeout_scaling` (non-positive or non-finite factors count as 1.0).
    fn scaled(&self, d: Duration) -> Duration {
        let f = if self.timeout_scaling.is_finite() && self.timeout_scaling > 0.0 {
            self.timeout_scaling
        } else {
            1.0
        };
        if f == 1.0 {
            d
        } else {
            Duration::try_from_secs_f64(d.as_secs_f64() * f).unwrap_or(d)
        }
    }

    /// Wait before the next retry, doubling and bounded by `--http_connector_retry_max_timeout`.
    fn next_retry_wait(&self, wait: Duration) -> Duration {
        let next = wait.saturating_mul(2);
        if self.retry_max_timeout.is_zero() {
            next
        } else {
            next.min(self.retry_max_timeout)
        }
    }

    fn headers_for(
        &self,
        url: &str,
        req: &DownloadRequest,
        parsed: &Url,
    ) -> Result<Vec<(String, String)>, FetchError> {
        let mut h: Vec<(String, String)> = req
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let set_header = |hdrs: &mut Vec<(String, String)>, key: String, val: String| {
            hdrs.retain(|(ek, _)| !ek.eq_ignore_ascii_case(&key));
            hdrs.push((key, val));
        };
        // Mirrors `CredentialHelperCredentials.getRequestMetadata` +
        // `HttpConnectorMultiplexer.getHeaderFunction`:
        // - When a `--credential_helper` matches `url`, its headers override matching keys in
        //   `req.headers` (`buildKeepingLast`) and fallback credentials (`req.auth`, URL
        //   userinfo, `.netrc`) are never consulted — even if the helper returned `{}` or
        //   only non-`Authorization` headers; helper failures propagate as `FetchError`.
        // - Only when no `--credential_helper` matches `url` (`Ok(None)`) do we fall back to
        //   `req.auth` (`StaticCredentials`, overwriting `baseHeaders`), URL userinfo, and `.netrc`.
        if let Some(extra) = crate::netrc::resolve_credential_helper_headers(
            url,
            &self.credential_helpers,
            &self.client_env,
        )
        .map_err(|e| fe(e, false))?
        {
            for (k, _) in &extra {
                h.retain(|(existing, _)| !existing.eq_ignore_ascii_case(k));
            }
            h.extend(extra);
            return Ok(h);
        }
        let matched_auth = req.auth.get(url).or_else(|| {
            req.auth
                .iter()
                .find(|(k, _)| java_uri_equals(k, url))
                .map(|(_, v)| v)
        });
        if let Some(a) = matched_auth {
            let login = a.get("login").cloned().unwrap_or_default();
            let password = a.get("password").cloned().unwrap_or_default();
            match a.get("type").map(std::string::String::as_str) {
                Some("basic") => set_header(
                    &mut h,
                    "Authorization".into(),
                    format!(
                        "Basic {}",
                        base64_encode(format!("{}:{}", login, password).as_bytes())
                    ),
                ),
                Some("netrc") => {
                    let val = if !login.is_empty() {
                        format!(
                            "Basic {}",
                            base64_encode(format!("{}:{}", login, password).as_bytes())
                        )
                    } else {
                        format!("Bearer {}", password)
                    };
                    set_header(&mut h, "Authorization".into(), val);
                }
                Some("pattern") => {
                    let p = a.get("pattern").cloned().unwrap_or_default();
                    set_header(
                        &mut h,
                        "Authorization".into(),
                        p.replace("<login>", &login)
                            .replace("<password>", &password),
                    );
                }
                _ => {}
            }
            return Ok(h);
        }
        let has_auth = |hdrs: &[(String, String)]| {
            hdrs.iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        };
        if !has_auth(&h) {
            if let Some(ui) = &parsed.userinfo {
                h.push((
                    "Authorization".into(),
                    format!("Basic {}", base64_encode(percent_decode(ui).as_bytes())),
                ));
            }
        }
        if !has_auth(&h) {
            for (k, v) in crate::netrc::resolve_netrc_headers(url, &self.client_env) {
                h.push((k, v));
            }
        }
        Ok(h)
    }

    fn fetch_one(
        &self,
        url: &str,
        req: &DownloadRequest,
        attempt: u32,
    ) -> Result<Vec<u8>, FetchError> {
        let parsed = str::parse::<Url>(url).map_err(|e| fe(e, false))?;
        match parsed.scheme.as_str() {
            "file" => {
                let p = file_url_to_path(&parsed).map_err(|e| fe(e, false))?;
                fs::read(&p)
                    .map_err(|e| fe(format!("{} ({})", p.display(), java_io_reason(&e)), false))
            }
            "http" | "https" => self.http_or_https_get(&parsed, url, req, attempt),
            other => Err(fe(
                format!("Unsupported URL scheme '{}' in {}", other, url),
                false,
            )),
        }
    }

    fn https_single_hop(
        &self,
        url: &Url,
        headers: &[(String, String)],
        attempt: u32,
    ) -> Result<SingleHopResponse, FetchError> {
        #[cfg(test)]
        if let Some(hook) = &self.https_hop_override {
            let clean_url = url.to_url_string_without_userinfo();
            let resolved_proxy = resolve_proxy_url(&clean_url, &self.client_env);
            return hook(url, headers, resolved_proxy.as_deref(), attempt);
        }
        let connect_timeout = self.connect_timeout_for(attempt);
        native_ureq_single_hop(
            url,
            headers,
            &self.client_env,
            connect_timeout,
            self.scaled(self.timeout),
            None,
            UreqTlsOptions {
                cache: Some(&DOWNLOAD_TLS_CACHE),
                #[cfg(test)]
                extra_root_certs: self.extra_root_certs.as_deref(),
            },
        )
    }

    fn http_single_hop(
        &self,
        url: &Url,
        headers: &[(String, String)],
        attempt: u32,
    ) -> Result<SingleHopResponse, FetchError> {
        let proxy = resolve_http_proxy(&url.host, &self.client_env);
        if proxy.as_ref().is_some_and(|px| px.scheme != "http") {
            return self.https_single_hop(url, headers, attempt);
        }
        let connect_timeout = self.connect_timeout_for(attempt);
        http_single_hop_direct_or_http_proxy(
            url,
            headers,
            proxy.as_ref(),
            connect_timeout,
            self.scaled(self.timeout),
        )
    }

    fn single_hop(
        &self,
        url: &Url,
        headers: &[(String, String)],
        attempt: u32,
    ) -> Result<SingleHopResponse, FetchError> {
        if url.scheme == "http" {
            self.http_single_hop(url, headers, attempt)
        } else {
            self.https_single_hop(url, headers, attempt)
        }
    }

    /// One continuation request: `extra` (`Range`/`If-Range`) is added to the headers of every hop,
    /// and redirects are followed with per-hop credentials like the initial request.
    fn range_get(
        &self,
        start: &Url,
        orig_url: &str,
        req: &DownloadRequest,
        extra: &[(String, String)],
        attempt: u32,
    ) -> Result<SingleHopResponse, FetchError> {
        let mut url = start.clone();
        let mut current_url_str = orig_url.to_string();
        let mut visited: Vec<String> = vec![url.to_url_string()];
        for _ in 0..=self.max_redirects {
            let mut headers = self.headers_for(&current_url_str, req, &url)?;
            if is_compressed_extension(url.path()) {
                headers.retain(|(k, _)| !k.eq_ignore_ascii_case("accept-encoding"));
            }
            headers.extend(extra.iter().cloned());
            let resp = self.single_hop(&url, &headers, attempt)?;
            if matches!(resp.code, 301 | 302 | 303 | 307) {
                let loc = resp
                    .headers
                    .iter()
                    .rev()
                    .find(|(n, _)| n == "location")
                    .map(|(_, v)| v.clone())
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| fe("Redirect without Location header", false))?;
                // A strong ETag does not prove that a different URL serves the same entity, so
                // a continuation is only moved to another URL when the checksum verifies the
                // assembled body; otherwise this attempt fails and the download restarts.
                if request_checksum(&req.sha256, &req.integrity)
                    .ok()
                    .flatten()
                    .is_none()
                {
                    return Err(fe("Range continuation was redirected", true));
                }
                let next = url.join(&loc).map_err(|e| fe(e, false))?;
                if !matches!(next.scheme.as_str(), "http" | "https") {
                    return Err(fe("Redirect to unsupported scheme", false));
                }
                let next_str = next.to_url_string();
                if visited.contains(&next_str) {
                    return Err(fe("Redirect loop detected", false));
                }
                visited.push(next_str.clone());
                current_url_str = next_str;
                url = next;
                continue;
            }
            return Ok(resp);
        }
        Err(fe("Too many redirects", false))
    }

    fn http_or_https_get(
        &self,
        start: &Url,
        orig_url: &str,
        req: &DownloadRequest,
        attempt: u32,
    ) -> Result<Vec<u8>, FetchError> {
        let mut url = start.clone();
        let mut effective_orig_url = start.clone();
        let mut current_url_str = orig_url.to_string();
        let mut visited: Vec<String> = vec![start.to_url_string()];
        for _ in 0..=self.max_redirects {
            let mut headers = self.headers_for(&current_url_str, req, &url)?;
            if is_compressed_extension(url.path())
                || is_compressed_extension(effective_orig_url.path())
            {
                headers.retain(|(k, _)| !k.eq_ignore_ascii_case("accept-encoding"));
            }
            let resp = match url.scheme.as_str() {
                "http" | "https" => match self.single_hop(&url, &headers, attempt) {
                    Ok(r) => r,
                    Err(e) => {
                        let checksum = request_checksum(&req.sha256, &req.integrity).ok().flatten();
                        let cfg = ResumeConfig {
                            retries: self.retries,
                            retry_wait: self.retry_wait,
                            retry_max_timeout: self.retry_max_timeout,
                        };
                        resume_partial(&cfg, attempt, checksum.as_ref(), e, &mut |extra, att| {
                            self.range_get(&url, &current_url_str, req, extra, att)
                        })?
                    }
                },
                other => {
                    return Err(fe(
                        format!("Unsupported URL scheme '{}' in {}", other, current_url_str),
                        false,
                    ))
                }
            };
            let get = |k: &str| {
                resp.headers
                    .iter()
                    .rev()
                    .find(|(n, _)| n == k)
                    .map(|(_, v)| v.clone())
            };
            if matches!(resp.code, 301 | 302 | 303 | 307) {
                let loc = get("location").filter(|s| !s.is_empty()).ok_or_else(|| {
                    fe(
                        format!("Redirect {} without Location header", resp.code),
                        false,
                    )
                })?;
                let next = url.join(&loc).map_err(|e| fe(e, false))?;
                if !matches!(next.scheme.as_str(), "http" | "https") {
                    return Err(fe(
                        format!("Redirect to unsupported scheme '{}'", next.scheme),
                        false,
                    ));
                }
                let next_str = next.to_url_string();
                if visited.contains(&next_str) {
                    return Err(fe("Redirect loop detected", false));
                }
                visited.push(next_str.clone());
                if resp.code == 301 {
                    effective_orig_url = next.clone();
                }
                current_url_str = next_str;
                url = next;
                continue;
            }
            if resp.code != 200 && resp.code != 206 {
                let retryable = resp.code == 403
                    || resp.code == 408
                    || resp.code == 429
                    || ((500..600).contains(&resp.code) && resp.code != 501 && resp.code != 505);
                let msg = if resp.reason.is_empty() {
                    format!("GET returned {}", resp.code)
                } else {
                    format!("GET returned {} {}", resp.code, resp.reason)
                };
                return Err(fe(msg, retryable));
            }
            let mut body = resp.body;
            let is_gzip_ce = get("content-encoding").is_some_and(|v| {
                v.eq_ignore_ascii_case("gzip") || v.eq_ignore_ascii_case("x-gzip")
            });
            let orig_path = str::parse::<Url>(orig_url)
                .map(|u| u.path().to_string())
                .unwrap_or_default();
            let skip_gunzip = is_gz_extension(&orig_path)
                || is_gz_extension(effective_orig_url.path())
                || is_gz_extension(url.path())
                || is_gz_extension(&req.archive_type);
            if is_gzip_ce && !skip_gunzip {
                body = crate::archive::gunzip(&body)
                    .map_err(|e| fe(format!("Bad gzip content-encoding: {}", e), false))?;
            }
            return Ok(body);
        }
        Err(fe(
            format!(
                "Too many redirects (more than {}) fetching {}",
                self.max_redirects,
                start.to_url_string()
            ),
            false,
        ))
    }
}

#[derive(Debug)]
pub(crate) struct SingleHopResponse {
    pub(crate) code: u16,
    pub(crate) reason: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

fn tls_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| Arc::new(rustls_rustcrypto::provider()))
        .clone()
}

fn build_ureq_tls_config(
    #[cfg(test)] extra_root_certs: Option<&[Vec<u8>]>,
) -> ureq::tls::TlsConfig {
    let root_certs = {
        #[cfg(test)]
        if let Some(der_certs) = extra_root_certs {
            let certs: Vec<ureq::tls::Certificate<'static>> = der_certs
                .iter()
                .map(|der| ureq::tls::Certificate::from_der(der).to_owned())
                .collect();
            ureq::tls::RootCerts::new_with_certs(&certs)
        } else {
            load_system_or_webpki_root_certs()
        }
        #[cfg(not(test))]
        {
            load_system_or_webpki_root_certs()
        }
    };
    ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(tls_crypto_provider())
        .root_certs(root_certs)
        .build()
}

fn load_system_or_webpki_root_certs() -> ureq::tls::RootCerts {
    let native = rustls_native_certs::load_native_certs();
    if native.certs.is_empty() {
        return ureq::tls::RootCerts::WebPki;
    }
    let certs: Vec<ureq::tls::Certificate<'static>> = native
        .certs
        .into_iter()
        .map(|c| ureq::tls::Certificate::from_der(c.as_ref()).to_owned())
        .collect();
    ureq::tls::RootCerts::new_with_certs(&certs)
}

fn map_ureq_error(err: ureq::Error, url: &Url, clean_url: &str) -> FetchError {
    match err {
        ureq::Error::HostNotFound => fe(format!("Unknown host: {}", url.host), false),
        ureq::Error::InvalidProxyUrl => fe(format!("Invalid proxy URL for {clean_url}"), false),
        ureq::Error::Timeout(_) => fe("connect timed out".to_string(), true),
        ureq::Error::Tls(msg) => fe(format!("TLS error: {msg}"), false),
        ureq::Error::Rustls(e) => fe(format!("TLS error: {e}"), false),
        ureq::Error::Pem(e) => fe(format!("TLS error: {e}"), false),
        ureq::Error::Io(e) => {
            if e.kind() == std::io::ErrorKind::ConnectionRefused {
                fe("Connection refused".to_string(), true)
            } else if e.kind() == std::io::ErrorKind::TimedOut {
                fe("connect timed out".to_string(), true)
            } else if e
                .get_ref()
                .and_then(|r| r.downcast_ref::<rustls::Error>())
                .is_some()
            {
                fe(format!("TLS error: {e}"), false)
            } else {
                fe(format!("GET {clean_url} failed: {e}"), true)
            }
        }
        ureq::Error::BadUri(_) | ureq::Error::Http(_) => {
            fe(format!("GET {clean_url} failed: {err}"), false)
        }
        other => fe(format!("GET {clean_url} failed: {other}"), true),
    }
}

/// What distinguishes one shared `ureq::Agent` from another: everything `native_ureq_single_hop`
/// puts in its configuration.
#[derive(Clone, PartialEq, Eq, Hash)]
struct AgentKey {
    proxy: Option<String>,
    connect_timeout: Duration,
    io_timeout: Duration,
    global_timeout: Option<Duration>,
    /// Whether the agent sends the default `User-Agent` (also on proxy `CONNECT`); a request that
    /// brings its own `User-Agent` uses an agent without one.
    default_user_agent: bool,
}

/// The TLS configuration of one registry context plus the HTTP agents built on it. The agents
/// live and die with the trust roots they were built from, so keep-alive connections are shared
/// within a resolution but never across contexts with different roots.
#[derive(Default)]
pub struct TlsCache {
    tls: OnceLock<ureq::tls::TlsConfig>,
    agents: std::sync::Mutex<std::collections::HashMap<AgentKey, ureq::Agent>>,
}

impl TlsCache {
    #[cfg(test)]
    pub(crate) fn is_initialized(&self) -> bool {
        self.tls.get().is_some()
    }
}

/// The TLS configuration and HTTP agents of repository downloads, shared by every download so
/// that keep-alive connections are reused (the JDK's `HttpURLConnection` keeps its connections in
/// one pool for the whole server in Bazel). Building a fresh agent per request meant a new
/// connection, a new TLS handshake and a reload of the trust roots for each download.
static DOWNLOAD_TLS_CACHE: std::sync::LazyLock<TlsCache> =
    std::sync::LazyLock::new(TlsCache::default);

struct UreqTlsOptions<'a> {
    cache: Option<&'a TlsCache>,
    #[cfg(test)]
    extra_root_certs: Option<&'a [Vec<u8>]>,
}

fn native_ureq_single_hop(
    url: &Url,
    headers: &[(String, String)],
    client_env: &BTreeMap<String, String>,
    connect_timeout: Duration,
    io_timeout: Duration,
    global_timeout: Option<Duration>,
    tls: UreqTlsOptions<'_>,
) -> Result<SingleHopResponse, FetchError> {
    for (k, v) in headers {
        if k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
            return Err(fe("Invalid header containing newline", false));
        }
    }
    let clean_url = url.to_url_string_without_userinfo();
    let resolved_proxy = match resolve_proxy_url(&clean_url, client_env) {
        Some(proxy_str) => Some(
            ureq::Proxy::new(&proxy_str)
                .map_err(|e| fe(format!("Invalid proxy URL '{proxy_str}': {e}"), false))?,
        ),
        None => None,
    };

    let has_user_agent = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"));

    #[cfg(test)]
    let tls_cache = if tls.extra_root_certs.is_some() {
        None
    } else {
        tls.cache
    };
    #[cfg(not(test))]
    let tls_cache = tls.cache;
    let tls_config = match tls_cache {
        Some(cache) => cache
            .tls
            .get_or_init(|| {
                build_ureq_tls_config(
                    #[cfg(test)]
                    None,
                )
            })
            .clone(),
        None => build_ureq_tls_config(
            #[cfg(test)]
            tls.extra_root_certs,
        ),
    };
    let mut cfg = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        // Always set `.proxy(...)` explicitly so ambient server-process proxy env vars are
        // never consulted (`ProxyHelper` in Bazel only reads `clientEnv`).
        .proxy(resolved_proxy)
        .accept_encoding(ureq::config::AutoHeaderValue::None)
        // The agent is shared between requests, so the default `User-Agent` is added per request
        // below rather than configured on it.
        .user_agent(ureq::config::AutoHeaderValue::None)
        // ureq keeps 3 idle connections per host by default; downloads run up to 8 at a time.
        .max_idle_connections(64)
        .max_idle_connections_per_host(32)
        .tls_config(tls_config);
    if !connect_timeout.is_zero() {
        cfg = cfg.timeout_connect(Some(connect_timeout));
    }
    if !io_timeout.is_zero() {
        cfg = cfg
            .timeout_per_read(Some(io_timeout))
            .timeout_per_write(Some(io_timeout))
            .timeout_recv_response(Some(io_timeout));
    }
    if let Some(gt) = global_timeout.filter(|d| !d.is_zero()) {
        cfg = cfg.timeout_global(Some(gt));
    }
    let agent = match tls_cache {
        // One agent per distinct configuration, so keep-alive connections are reused across
        // requests like the JDK's `HttpURLConnection` pool does in Bazel. Without a shared TLS
        // configuration (tests with their own roots) every request gets its own agent.
        Some(cache) => {
            let key = AgentKey {
                proxy: resolve_proxy_url(&clean_url, client_env),
                connect_timeout,
                io_timeout,
                global_timeout,
                default_user_agent: !has_user_agent,
            };
            let mut agents = cache.agents.lock().unwrap();
            agents
                .entry(key)
                .or_insert_with(|| ureq::Agent::new_with_config(cfg.build()))
                .clone()
        }
        None => ureq::Agent::new_with_config(cfg.build()),
    };

    let mut req = agent.get(&clean_url);
    if !has_user_agent {
        req = req.header("User-Agent", "bazel/9.3.2");
    }
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.call().map_err(|e| map_ureq_error(e, url, &clean_url))?;
    let code = resp.status().as_u16();
    let reason = resp.status().canonical_reason().unwrap_or("").to_string();
    let mut resp_headers = Vec::new();
    for (k, v) in resp.headers() {
        if let Ok(val) = v.to_str() {
            resp_headers.push((k.as_str().to_ascii_lowercase(), val.to_string()));
        }
    }
    let body = if matches!(code, 301 | 302 | 303 | 307 | 308) {
        Vec::new()
    } else {
        let mut buf = Vec::new();
        if let Err(e) = resp.into_body().into_reader().read_to_end(&mut buf) {
            return Err(fe_partial(
                format!("GET {clean_url} failed: {e}"),
                SingleHopResponse {
                    code,
                    reason,
                    headers: resp_headers,
                    body: buf,
                },
            ));
        }
        buf
    };
    Ok(SingleHopResponse {
        code,
        reason,
        headers: resp_headers,
        body,
    })
}

fn http_single_hop_direct_or_http_proxy(
    url: &Url,
    headers: &[(String, String)],
    proxy: Option<&Url>,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<SingleHopResponse, FetchError> {
    let (connect_host, connect_port, request_target, proxy_auth) = match proxy {
        Some(px) => (
            px.host.clone(),
            px.port.unwrap_or(80),
            url.to_url_string_without_userinfo(),
            px.userinfo.as_ref().and_then(|ui| {
                ui.contains(':')
                    .then(|| format!("Basic {}", base64_encode(percent_decode(ui).as_bytes())))
            }),
        ),
        None => (
            url.host.clone(),
            url.port.unwrap_or(80),
            url.path_and_query.clone(),
            None,
        ),
    };
    let addr_str = format!("{}:{}", connect_host, connect_port);
    let addrs: Vec<_> = addr_str
        .to_socket_addrs()
        .map_err(|_| fe(format!("Unknown host: {}", connect_host), false))?
        .collect();
    let mut stream = None;
    let mut last = String::from("no addresses");
    for a in addrs {
        match TcpStream::connect_timeout(&a, connect_timeout) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => {
                last = if e.kind() == std::io::ErrorKind::ConnectionRefused {
                    "Connection refused".to_string()
                } else if e.kind() == std::io::ErrorKind::TimedOut {
                    "connect timed out".to_string()
                } else {
                    format!("{}: {}", addr_str, e)
                }
            }
        }
    }
    let stream = stream.ok_or_else(|| fe(last, true))?;
    if !io_timeout.is_zero() {
        let _ = stream.set_read_timeout(Some(io_timeout));
        let _ = stream.set_write_timeout(Some(io_timeout));
    }
    let mut w = stream.try_clone().map_err(|e| fe(e.to_string(), true))?;
    let mut reqs = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\n",
        request_target,
        url.host_header()
    );
    if !headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
    {
        reqs.push_str("User-Agent: bazel/9.3.2\r\n");
    }
    reqs.push_str("Accept: */*\r\nConnection: close\r\n");
    if let Some(pa) = proxy_auth {
        let _ = write!(reqs, "Proxy-Authorization: {}\r\n", pa);
    }
    for (k, v) in headers {
        if k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
            return Err(fe("Invalid header containing newline", false));
        }
        let _ = write!(reqs, "{}: {}\r\n", k, v);
    }
    reqs.push_str("\r\n");
    w.write_all(reqs.as_bytes())
        .map_err(|e| fe(format!("{}: {}", addr_str, e), true))?;
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    r.read_line(&mut line)
        .map_err(|e| fe(format!("{}: {}", addr_str, e), true))?;
    let status_line = line.trim_end().to_string();
    let mut it = status_line.splitn(3, ' ');
    let version = it.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(fe(
            format!("Invalid HTTP response from {}: '{}'", addr_str, status_line),
            true,
        ));
    }
    let code: u16 = it
        .next()
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| fe(format!("Invalid HTTP status line: '{}'", status_line), true))?;
    let reason = it.next().unwrap_or("").to_string();
    let mut hdrs: Vec<(String, String)> = Vec::new();
    loop {
        line.clear();
        let n = r
            .read_line(&mut line)
            .map_err(|e| fe(format!("{}: {}", addr_str, e), true))?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            hdrs.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    if code != 200 && code != 206 {
        return Ok(SingleHopResponse {
            code,
            reason,
            headers: hdrs,
            body: Vec::new(),
        });
    }
    let get = |k: &str| {
        hdrs.iter()
            .rev()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    };
    let chunked = get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    let mut body = Vec::new();
    let partial = |reason: &str, headers: &[(String, String)], body: Vec<u8>| SingleHopResponse {
        code,
        reason: reason.to_string(),
        headers: headers.to_vec(),
        body,
    };
    if chunked {
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) => {
                    return Err(fe_partial(
                        "Premature end of chunked body".to_string(),
                        partial(&reason, &hdrs, body),
                    ))
                }
                Err(e) => {
                    return Err(fe_partial(
                        format!("Error reading chunk: {}", e),
                        partial(&reason, &hdrs, body),
                    ))
                }
                Ok(_) => {}
            }
            let size_s = line.trim().split(';').next().unwrap_or("").to_string();
            let size = usize::from_str_radix(&size_s, 16)
                .map_err(|_| fe(format!("Invalid chunk size '{}'", size_s), true))?;
            if size == 0 {
                break;
            }
            // Bytes of an unfinished chunk are real entity bytes and are kept for resumption.
            let start_idx = body.len();
            let read = r.by_ref().take(size as u64).read_to_end(&mut body);
            let got = body.len() - start_idx;
            if let Err(e) = read {
                return Err(fe_partial(
                    format!("Premature end of chunked body: {}", e),
                    partial(&reason, &hdrs, body),
                ));
            }
            if got < size {
                return Err(fe_partial(
                    "Premature end of chunked body".to_string(),
                    partial(&reason, &hdrs, body),
                ));
            }
            let mut crlf = [0u8; 2];
            if let Err(e) = r.read_exact(&mut crlf) {
                return Err(fe_partial(
                    format!("Premature end of chunked body: {}", e),
                    partial(&reason, &hdrs, body),
                ));
            }
        }
    } else {
        // `read_to_end` keeps the bytes read before an error, which the caller may resume from.
        if let Err(e) = r.read_to_end(&mut body) {
            return Err(fe_partial(
                format!("Error reading body: {}", e),
                partial(&reason, &hdrs, body),
            ));
        }
        // An unparseable `Content-Length` is ignored (`HttpStream` only checks a valid one).
        if let Some(n) = get("content-length").and_then(|cl| cl.parse::<u64>().ok()) {
            if body.len() as u64 != n {
                let msg = format!(
                    "Download size mismatch: Content-Length was {} but got {} bytes",
                    n,
                    body.len()
                );
                if (body.len() as u64) < n {
                    return Err(fe_partial(msg, partial(&reason, &hdrs, body)));
                }
                return Err(fe(msg, true));
            }
        }
    }
    Ok(SingleHopResponse {
        code,
        reason,
        headers: hdrs,
        body,
    })
}

/// Performs a single-hop HTTP or HTTPS GET without following redirects, strictly respecting
/// `client_env` proxy settings (`ProxyHelper.createProxyIfNeeded`).
pub(crate) fn native_http_get_single_hop(
    url: &Url,
    headers: &[(String, String)],
    client_env: &BTreeMap<String, String>,
    connect_timeout: Duration,
    io_timeout: Duration,
    global_timeout: Option<Duration>,
    tls_cache: Option<&TlsCache>,
) -> Result<SingleHopResponse, FetchError> {
    if url.scheme == "http" {
        let proxy = resolve_http_proxy(&url.host, client_env);
        if proxy.as_ref().is_none_or(|px| px.scheme == "http") {
            return http_single_hop_direct_or_http_proxy(
                url,
                headers,
                proxy.as_ref(),
                connect_timeout,
                io_timeout,
            );
        }
    }
    native_ureq_single_hop(
        url,
        headers,
        client_env,
        connect_timeout,
        io_timeout,
        global_timeout,
        UreqTlsOptions {
            cache: tls_cache,
            #[cfg(test)]
            extra_root_certs: None,
        },
    )
}

fn is_compressed_extension(path: &str) -> bool {
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "bz2" | "gz" | "jar" | "tgz" | "war" | "xz" | "zip"
    )
}

fn is_gz_extension(path_or_type: &str) -> bool {
    let ext = match path_or_type.rsplit_once('.') {
        Some((_, e)) => e,
        None => path_or_type,
    };
    ext.eq_ignore_ascii_case("gz") || ext.eq_ignore_ascii_case("tgz")
}

fn select_proxy_env(scheme: &str, client_env: &BTreeMap<String, String>) -> Option<String> {
    if scheme.eq_ignore_ascii_case("https") {
        client_env
            .get("https_proxy")
            .or_else(|| client_env.get("HTTPS_PROXY"))
            .cloned()
    } else {
        client_env
            .get("http_proxy")
            .or_else(|| client_env.get("HTTP_PROXY"))
            .cloned()
    }
}

fn host_bypassed_by_no_proxy(host: &str, client_env: &BTreeMap<String, String>) -> bool {
    let Some(np) = client_env
        .get("no_proxy")
        .filter(|s| !s.is_empty())
        .or_else(|| client_env.get("NO_PROXY").filter(|s| !s.is_empty()))
    else {
        return false;
    };
    let h = host.to_ascii_lowercase();
    for raw in np.split(',') {
        let trimmed = raw.trim().to_ascii_lowercase();
        let pat = trimmed
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&trimmed);
        if pat.is_empty() {
            continue;
        }
        if pat == "*" {
            return true;
        }
        if let Some(suf) = pat.strip_prefix('.') {
            if !suf.is_empty() && h.ends_with(&format!(".{suf}")) {
                return true;
            }
        } else if h == pat || h.ends_with(&format!(".{pat}")) {
            return true;
        }
    }
    false
}

/// Resolves the single-hop proxy URL for `url` using Bazel `ProxyHelper.createProxyIfNeeded`
/// semantics, consulting ONLY `client_env` (never ambient server process env vars).
pub(crate) fn resolve_proxy_url(
    url: &str,
    client_env: &BTreeMap<String, String>,
) -> Option<String> {
    let parsed = str::parse::<Url>(url).ok()?;
    if !parsed.host.is_empty() && host_bypassed_by_no_proxy(&parsed.host, client_env) {
        return None;
    }
    let proxy = select_proxy_env(&parsed.scheme, client_env)?;
    if proxy.is_empty() {
        return None;
    }
    if let Some(rest) = proxy.strip_prefix("socks://") {
        Some(format!("socks5://{rest}"))
    } else if proxy.contains("://") {
        Some(proxy)
    } else {
        Some(format!("http://{proxy}"))
    }
}

fn resolve_http_proxy(host: &str, client_env: &BTreeMap<String, String>) -> Option<Url> {
    if host_bypassed_by_no_proxy(host, client_env) {
        return None;
    }
    let raw = select_proxy_env("http", client_env)?;
    if raw.is_empty() {
        return None;
    }
    let normalized = if let Some(rest) = raw.strip_prefix("socks://") {
        format!("socks5://{rest}")
    } else if raw.contains("://") {
        raw
    } else {
        format!("http://{raw}")
    };
    str::parse::<Url>(&normalized).ok().filter(|u| {
        !u.host.is_empty()
            && matches!(
                u.scheme.as_str(),
                "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
            )
    })
}

impl Url {
    pub(crate) fn to_url_string_without_userinfo(&self) -> String {
        let mut u = self.clone();
        u.userinfo = None;
        u.to_url_string()
    }

    pub(crate) fn basic_auth_header_for_userinfo(&self) -> Option<(String, String)> {
        self.userinfo.as_ref().map(|ui| {
            (
                "Authorization".to_string(),
                format!("Basic {}", base64_encode(percent_decode(ui).as_bytes())),
            )
        })
    }
}

/// File names to look for in distdirs (`DownloadManager.getCandidateFileNames`): the base name of
/// the main URL's path (when it differs from the output's) and the output's base name.
fn candidate_file_names(main_url: &str, output: &Path) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    let out_name = output
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if let Ok(p) = str::parse::<Url>(main_url) {
        if let Some(b) = p.path().rsplit('/').next() {
            let b = percent_decode(b);
            if !b.is_empty() && b != out_name {
                v.push(b);
            }
        }
    }
    if !out_name.is_empty() {
        v.push(out_name);
    }
    v
}

#[cfg(test)]
mod tests {
    #[test]
    fn download_limiter_bounds_concurrency_and_resizes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let limiter = Arc::new(DownloadLimiter::new(2));
        let cur = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (l, c, p) = (limiter.clone(), cur.clone(), peak.clone());
                std::thread::spawn(move || {
                    let _permit = l.acquire();
                    let now = c.fetch_add(1, Ordering::SeqCst) + 1;
                    p.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    c.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        // A resize applies to later acquisitions; zero is clamped to one.
        limiter.set_max(0);
        let first = limiter.acquire();
        drop(first);
        let _second = limiter.acquire();
    }

    use super::*;
    use crate::hash::{sha1_hex, sha256_hex};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn tmpdir(name: &str) -> PathBuf {
        let p =
            std::env::temp_dir().join(format!("zel-download-test-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn file_url(p: &Path) -> String {
        crate::file_url_for_path(p)
    }

    fn req(urls: Vec<String>, out: PathBuf) -> DownloadRequest {
        DownloadRequest {
            urls,
            output: out,
            ..Default::default()
        }
    }

    fn quick() -> Downloader {
        Downloader {
            retries: 0,
            retry_wait: Duration::from_millis(1),
            timeout: Duration::from_secs(5),
            ..Default::default()
        }
    }

    /// Serve `n` connections with a handler returning raw response bytes for (path, request text).
    fn serve(
        n: usize,
        handler: impl Fn(&str, &str) -> Vec<u8> + Send + 'static,
    ) -> (u16, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            for _ in 0..n {
                let Ok((mut s, _)) = l.accept() else { return };
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    let k = s.read(&mut tmp).unwrap_or(0);
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..k]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&buf).to_string();
                let path = text.split_whitespace().nth(1).unwrap_or("/").to_string();
                seen2.lock().unwrap().push(text.clone());
                let resp = handler(&path, &text);
                let _ = s.write_all(&resp);
            }
        });
        (port, seen)
    }

    /// Loopback connections may be forbidden in sandboxes; network tests skip then.
    fn net_ok() -> bool {
        match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => TcpStream::connect(l.local_addr().unwrap()).is_ok(),
            Err(_) => false,
        }
    }

    fn ok(body: &[u8]) -> Vec<u8> {
        let mut r =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        r.extend_from_slice(body);
        r
    }

    #[test]
    fn url_parsing() {
        let u = str::parse::<Url>("http://user:pw@Example.com:8080/a/b?x=1#frag").unwrap();
        assert_eq!(u.host, "Example.com");
        assert_eq!(u.port, Some(8080));
        assert_eq!(u.userinfo.as_deref(), Some("user:pw"));
        assert_eq!(u.path_and_query, "/a/b?x=1");
        assert_eq!(u.path(), "/a/b");
        let u = str::parse::<Url>("https://h").unwrap();
        assert_eq!(u.path_and_query, "/");
        let u = str::parse::<Url>("http://[::1]:99/x").unwrap();
        assert_eq!(u.host, "::1");
        assert_eq!(u.host_header(), "[::1]:99");
        assert!(str::parse::<Url>("nonsense").is_err());
        assert!(str::parse::<Url>("http://h:abc/").is_err());
        let base = str::parse::<Url>("http://h/a/b/c").unwrap();
        assert_eq!(base.join("/z").unwrap().path_and_query, "/z");
        assert_eq!(base.join("d").unwrap().path_and_query, "/a/b/d");
        assert_eq!(base.join("https://o/p").unwrap().host, "o");
        assert_eq!(base.join("//o2/p").unwrap().host, "o2");

        // `HttpUtils.mergeUrls` userInfo inheritance across redirects.
        let authed = str::parse::<Url>("http://alice:secret@lol.example/a").unwrap();
        assert_eq!(
            authed.join("/hi").unwrap().to_url_string(),
            "http://alice:secret@lol.example/hi"
        );
        assert_eq!(
            authed
                .join("http://lol.example/hi")
                .unwrap()
                .to_url_string(),
            "http://alice:secret@lol.example/hi"
        );
        assert_eq!(
            authed
                .join("https://lol.example/hi")
                .unwrap()
                .to_url_string(),
            "https://alice:secret@lol.example/hi"
        );
        assert_eq!(
            authed
                .join("https://bob:other@lol.example/hi")
                .unwrap()
                .to_url_string(),
            "https://bob:other@lol.example/hi"
        );
        assert_eq!(
            authed
                .join("http://new.example/hi")
                .unwrap()
                .to_url_string(),
            "http://new.example/hi"
        );
        assert_eq!(
            authed
                .join("http://lol.example:81/hi")
                .unwrap()
                .to_url_string(),
            "http://lol.example:81/hi"
        );
        let authed_port = str::parse::<Url>("http://alice:secret@lol.example:8080/a").unwrap();
        assert_eq!(
            authed_port
                .join("https://lol.example:8080/b")
                .unwrap()
                .to_url_string(),
            "https://alice:secret@lol.example:8080/b"
        );
        assert_eq!(
            authed_port
                .join("https://lol.example:8443/b")
                .unwrap()
                .to_url_string(),
            "https://lol.example:8443/b"
        );
        let authed_80 = str::parse::<Url>("http://alice:secret@lol.example:80/a").unwrap();
        assert_eq!(
            authed_80
                .join("https://lol.example/b")
                .unwrap()
                .to_url_string(),
            "https://lol.example/b"
        );
    }

    #[derive(Debug)]
    struct MockRemoteDownloader {
        result: Result<Vec<u8>, String>,
        fallback: bool,
        propagate: bool,
        seen: Mutex<Vec<crate::remote_downloader::RemoteFetch>>,
    }

    impl crate::remote_downloader::RemoteDownloader for MockRemoteDownloader {
        fn download(&self, f: &crate::remote_downloader::RemoteFetch) -> Result<Vec<u8>, String> {
            self.seen.lock().unwrap().push(f.clone());
            self.result.clone()
        }
        fn falls_back_locally(&self) -> bool {
            self.fallback
        }
        fn sends_credentials(&self) -> bool {
            self.propagate
        }
    }

    fn mock(result: Result<Vec<u8>, String>, fallback: bool) -> Arc<MockRemoteDownloader> {
        Arc::new(MockRemoteDownloader {
            result,
            fallback,
            propagate: false,
            seen: Mutex::new(Vec::new()),
        })
    }

    #[test]
    fn remote_downloader_serves_the_download_and_receives_checksum_and_canonical_id() {
        let d = tmpdir("remote_dl_ok");
        let rd = mock(Ok(b"hello".to_vec()), false);
        let dl = Downloader {
            remote_downloader: Some(rd.clone()),
            ..quick()
        };
        // The URL is unreachable: only the remote downloader can serve it.
        let mut r = req(vec!["http://127.0.0.1:1/f.txt".into()], d.join("out/f.txt"));
        r.sha256 = sha256_hex(b"hello");
        r.canonical_id = "cid".into();
        r.headers.insert("Accept".into(), "x".into());
        let res = dl.download(&r).unwrap();
        assert_eq!(fs::read(d.join("out/f.txt")).unwrap(), b"hello");
        assert_eq!(res.url, "http://127.0.0.1:1/f.txt");
        let seen = rd.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].canonical_id, "cid");
        assert_eq!(
            seen[0].checksum_sri.as_deref(),
            Some(format!("sha256-{}", base64_encode(&crate::hash::sha256(b"hello"))).as_str())
        );
        assert_eq!(seen[0].headers["Accept"], vec!["x"]);
    }

    #[test]
    fn remote_downloader_failure_is_an_error_unless_local_fallback_is_enabled() {
        let d = tmpdir("remote_dl_fail");
        let failing = |fallback| {
            Arc::new(MockRemoteDownloader {
                result: Err("boom".into()),
                fallback,
                propagate: false,
                seen: Mutex::new(Vec::new()),
            })
        };
        let (port, _) = serve(1, |_, _| {
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nlocal".to_vec()
        });
        let url = format!("http://127.0.0.1:{port}/f.txt");

        let strict = Downloader {
            remote_downloader: Some(failing(false)),
            ..quick()
        };
        let err = strict
            .download(&req(vec![url.clone()], d.join("a/f.txt")))
            .unwrap_err();
        assert!(err.contains("boom"), "{err}");

        let lenient = Downloader {
            remote_downloader: Some(failing(true)),
            ..quick()
        };
        lenient
            .download(&req(vec![url], d.join("b/f.txt")))
            .unwrap();
        assert_eq!(fs::read(d.join("b/f.txt")).unwrap(), b"local");
    }

    #[test]
    fn remote_downloader_is_skipped_for_file_urls_and_checksum_mismatches_fail() {
        let d = tmpdir("remote_dl_file");
        fs::write(d.join("src.txt"), b"hello").unwrap();
        let rd = mock(Ok(b"nope".to_vec()), false);
        let dl = Downloader {
            remote_downloader: Some(rd.clone()),
            ..quick()
        };
        dl.download(&req(vec![file_url(&d.join("src.txt"))], d.join("o/f.txt")))
            .unwrap();
        assert!(rd.seen.lock().unwrap().is_empty());
        // URL schemes are case-insensitive.
        let upper = file_url(&d.join("src.txt")).replacen("file:", "FILE:", 1);
        dl.download(&req(vec![upper], d.join("o/h.txt"))).unwrap();
        assert!(rd.seen.lock().unwrap().is_empty());

        let mut r = req(vec!["http://127.0.0.1:1/x".into()], d.join("o/g.txt"));
        r.sha256 = sha256_hex(b"hello");
        assert!(dl.download(&r).is_err());
        assert!(!d.join("o/g.txt").exists());
    }

    #[test]
    fn file_download_and_checksum() {
        let d = tmpdir("file");
        fs::write(d.join("src.txt"), b"hello").unwrap();
        let sha = sha256_hex(b"hello");
        let mut r = req(vec![file_url(&d.join("src.txt"))], d.join("out/dl.txt"));
        r.sha256 = sha.clone();
        r.executable = true;
        let res = quick().download(&r).unwrap();
        assert_eq!(res.sha256, sha);
        assert_eq!(fs::read(d.join("out/dl.txt")).unwrap(), b"hello");
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(d.join("out/dl.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert!(res.integrity.starts_with("sha256-"));

        // bad checksum
        let mut r = req(vec![file_url(&d.join("src.txt"))], d.join("out/bad.txt"));
        r.sha256 = sha256_hex(b"other");
        let e = quick().download(&r).unwrap_err();
        assert!(e.starts_with("Error downloading ["), "{}", e);
        assert!(e.contains("Checksum was "), "{}", e);
        assert!(e.contains(&format!("but wanted {}", r.sha256)), "{}", e);
        assert!(!d.join("out/bad.txt").exists());
    }

    #[test]
    fn integrity_and_conflicts() {
        let d = tmpdir("integrity");
        fs::write(d.join("s"), b"abc").unwrap();
        let mut r = req(vec![file_url(&d.join("s"))], d.join("o"));
        r.integrity = format!("sha256-{}", base64_encode(&crate::hash::sha256(b"abc")));
        quick().download(&r).unwrap();
        r.sha256 = sha256_hex(b"abc");
        assert!(quick().download(&r).unwrap_err().contains("not both"));
        r.sha256 = "zz".into();
        r.integrity.clear();
        assert!(quick()
            .download(&r)
            .unwrap_err()
            .contains("Invalid SHA-256"));
    }

    #[test]
    fn url_fallback() {
        let d = tmpdir("fallback");
        fs::write(d.join("good"), b"data").unwrap();
        let r = req(
            vec![
                file_url(&d.join("missing")),
                "ftp://x/y".to_string(),
                file_url(&d.join("good")),
            ],
            d.join("o"),
        );
        let res = quick().download(&r).unwrap();
        assert_eq!(res.url, file_url(&d.join("good")));
        // all fail
        let r = req(
            vec![file_url(&d.join("m1")), file_url(&d.join("m2"))],
            d.join("o2"),
        );
        let e = quick().download(&r).unwrap_err();
        assert!(e.starts_with("Error downloading ["), "{}", e);
        assert!(quick().download(&req(vec![], d.join("o3"))).is_err());
    }

    #[test]
    fn repository_cache_roundtrip() {
        let d = tmpdir("cache");
        fs::write(d.join("s"), b"cached").unwrap();
        let sha = sha256_hex(b"cached");
        let dl = Downloader {
            repo_cache: Some(RepositoryCache::new(d.join("cache"))),
            ..quick()
        };
        let mut r = req(vec![file_url(&d.join("s"))], d.join("o1"));
        r.sha256 = sha.clone();
        dl.download(&r).unwrap();
        let entry = d
            .join("cache/content_addressable/sha256")
            .join(&sha)
            .join("file");
        assert_eq!(fs::read(&entry).unwrap(), b"cached");
        // delete the source; second download must hit cache
        fs::remove_file(d.join("s")).unwrap();
        let mut r2 = req(vec![file_url(&d.join("s"))], d.join("o2"));
        r2.sha256 = sha;
        let res = dl.download(&r2).unwrap();
        assert!(res.from_cache);
        assert_eq!(fs::read(d.join("o2")).unwrap(), b"cached");
        // download disabled but cached ok
        let dl2 = Downloader {
            disable_download: true,
            ..dl.clone()
        };
        r2.output = d.join("o3");
        dl2.download(&r2).unwrap();
        // corrupt cache entry gives error
        fs::write(&entry, b"corrupt").unwrap();
        r2.output = d.join("o4");
        let e = dl.download(&r2).unwrap_err();
        assert!(e.contains("Please delete the directory"), "{}", e);
    }

    #[test]
    fn cache_without_checksum_stores_by_computed_sha() {
        let d = tmpdir("cache-nosum");
        fs::write(d.join("s"), b"zzz").unwrap();
        let dl = Downloader {
            repo_cache: Some(RepositoryCache::new(d.join("cache"))),
            ..quick()
        };
        dl.download(&req(vec![file_url(&d.join("s"))], d.join("o")))
            .unwrap();
        assert!(d
            .join("cache/content_addressable/sha256")
            .join(sha256_hex(b"zzz"))
            .join("file")
            .exists());
    }

    #[test]
    fn canonical_id_cache_semantics() {
        let d = tmpdir("canon");
        let cache = RepositoryCache::new(d.join("cache"));
        let c = Checksum::sha256_hex(&sha256_hex(b"x")).unwrap();
        cache.put(&c, b"x", "").unwrap();
        assert!(cache.get(&c, "").unwrap().is_some());
        assert!(cache.get(&c, "idA").unwrap().is_none());
        cache.put(&c, b"x", "idA").unwrap();
        assert!(cache.get(&c, "idA").unwrap().is_some());
        assert!(cache.get(&c, "idB").unwrap().is_none());
    }

    #[test]
    fn repository_cache_touches_hits_and_reports_marker_errors() {
        let d = tmpdir("cache-touch");
        let cache = RepositoryCache::new(d.join("cache"));
        let c = Checksum::sha256_hex(&sha256_hex(b"x")).unwrap();
        cache.put(&c, b"x", "id").unwrap();
        let entry = cache.entry_file(&c);
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(60);
        open_for_mtime(&entry)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();
        assert!(cache.get(&c, "missing").unwrap().is_none());
        assert_eq!(fs::metadata(&entry).unwrap().modified().unwrap(), old);
        assert!(cache.get(&c, "id").unwrap().is_some());
        assert!(fs::metadata(&entry).unwrap().modified().unwrap() > old);
        assert_eq!(fs::read(&entry).unwrap(), b"x");
        open_for_mtime(&entry)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();
        assert!(cache.get(&c, "").unwrap().is_some());
        assert!(fs::metadata(&entry).unwrap().modified().unwrap() > old);
        let marker = cache.id_file(&c, "other");
        fs::create_dir(&marker).unwrap();
        assert!(cache
            .put(&c, b"x", "other")
            .unwrap_err()
            .contains("Failed to write"));
    }

    #[test]
    fn sha1_cache_dir() {
        let d = tmpdir("sha1");
        fs::write(d.join("s"), b"one").unwrap();
        let dl = Downloader {
            repo_cache: Some(RepositoryCache::new(d.join("cache"))),
            ..quick()
        };
        let mut r = req(vec![file_url(&d.join("s"))], d.join("o"));
        r.integrity = format!("sha1-{}", base64_encode(&crate::hash::sha1(b"one")));
        dl.download(&r).unwrap();
        assert!(d
            .join("cache/content_addressable/sha1")
            .join(sha1_hex(b"one"))
            .join("file")
            .exists());
    }

    #[test]
    fn distdir_lookup() {
        let d = tmpdir("distdir");
        fs::create_dir_all(d.join("dist")).unwrap();
        fs::write(d.join("dist/archive-1.0.tar.gz"), b"from distdir").unwrap();
        fs::write(d.join("dist/wrong-1.0.tar.gz"), b"tampered").unwrap();
        let dl = Downloader {
            distdirs: vec![d.join("dist")],
            disable_download: true,
            repo_cache: Some(RepositoryCache::new(d.join("cache"))),
            ..quick()
        };
        let mut r = req(
            vec!["https://example.com/x/archive-1.0.tar.gz?foo=1".into()],
            d.join("out"),
        );
        r.sha256 = sha256_hex(b"from distdir");
        let res = dl.download(&r).unwrap();
        assert!(res.from_cache);
        assert_eq!(fs::read(d.join("out")).unwrap(), b"from distdir");
        assert!(d
            .join("cache/content_addressable/sha256")
            .join(&r.sha256)
            .join("file")
            .exists());
        // checksum mismatch in distdir is ignored -> disabled download error
        let mut r = req(
            vec!["https://example.com/wrong-1.0.tar.gz".into()],
            d.join("out2"),
        );
        r.sha256 = sha256_hex(b"expected");
        r.context = "repository @foo".into();
        let e = dl.download(&r).unwrap_err();
        assert_eq!(
            e,
            "Failed to download repository @foo: download is disabled."
        );
    }

    #[test]
    fn disable_download_message_default_context() {
        let d = tmpdir("disabled");
        let dl = Downloader {
            disable_download: true,
            ..quick()
        };
        let e = dl
            .download(&req(vec!["http://h/f".into()], d.join("o")))
            .unwrap_err();
        assert_eq!(e, "Failed to download http://h/f: download is disabled.");
    }

    #[test]
    fn existing_output_with_matching_checksum_skips_download() {
        let d = tmpdir("existing");
        fs::write(d.join("o"), b"already").unwrap();
        let mut r = req(vec!["http://127.0.0.1:1/never".into()], d.join("o"));
        r.sha256 = sha256_hex(b"already");
        assert!(quick().download(&r).is_ok());
    }

    #[test]
    fn http_basic_and_headers_and_auth() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http");
        let (port, seen) = serve(2, |_, _| ok(b"body-bytes"));
        let url = format!("http://127.0.0.1:{}/file.bin", port);
        let mut r = req(vec![url.clone()], d.join("o"));
        r.headers.insert("X-Custom".into(), "v1".into());
        let mut a = BTreeMap::new();
        a.insert("type".to_string(), "basic".to_string());
        a.insert("login".to_string(), "u".to_string());
        a.insert("password".to_string(), "p".to_string());
        r.auth.insert(url.clone(), a);
        r.sha256 = sha256_hex(b"body-bytes");
        quick().download(&r).unwrap();
        assert_eq!(fs::read(d.join("o")).unwrap(), b"body-bytes");
        let reqtext = seen.lock().unwrap()[0].clone();
        assert!(reqtext.starts_with("GET /file.bin HTTP/1.1\r\n"));
        assert!(reqtext.contains("X-Custom: v1"));
        assert!(reqtext.contains(&format!("Authorization: Basic {}", base64_encode(b"u:p"))));

        // pattern auth
        let mut r = req(vec![url.clone()], d.join("o2"));
        let mut a = BTreeMap::new();
        a.insert("type".to_string(), "pattern".to_string());
        a.insert("pattern".to_string(), "Bearer <password>".to_string());
        a.insert("login".to_string(), "l".to_string());
        a.insert("password".to_string(), "tok".to_string());
        r.auth.insert(url, a);
        quick().download(&r).unwrap();
        assert!(seen.lock().unwrap()[1].contains("Authorization: Bearer tok"));
    }

    #[cfg(unix)]
    #[test]
    fn credential_helper_failure_propagates_and_matching_helper_never_falls_back_to_netrc() {
        use std::os::unix::fs::PermissionsExt;
        if !net_ok() {
            return;
        }
        let d = tmpdir("cred-helper-netrc");
        let netrc_path = d.join(".netrc");
        fs::write(
            &netrc_path,
            "machine 127.0.0.1 login netrc_user password netrc_pass\n",
        )
        .unwrap();
        let mut client_env = BTreeMap::new();
        client_env.insert("NETRC".to_string(), netrc_path.display().to_string());

        let write_helper = |name: &str, body: &str| -> PathBuf {
            let p = d.join(name);
            fs::write(&p, body).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let failing_helper = write_helper(
            "fail_helper.sh",
            "#!/bin/sh\ncat >/dev/null\necho 'helper boom' >&2\nexit 1\n",
        );
        let empty_helper =
            write_helper("empty_helper.sh", "#!/bin/sh\ncat >/dev/null\necho '{}'\n");

        let (port, seen) = serve(2, |_, _| ok(b"payload"));
        let url = format!("http://127.0.0.1:{port}/artifact.bin");

        // 1. Matching helper fails -> download fails immediately without contacting server or using .netrc.
        let dl_fail = Downloader {
            credential_helpers: vec![("127.0.0.1".to_string(), failing_helper.clone())],
            client_env: client_env.clone(),
            ..quick()
        };
        let err = dl_fail
            .download(&req(vec![url.clone()], d.join("out_fail")))
            .unwrap_err();
        assert!(
            err.contains("Credential helper") && err.contains("helper boom"),
            "unexpected error: {err}"
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "failed helper must not send HTTP request with .netrc fallback"
        );

        // 2. Matching helper succeeds with `{}` -> no Authorization header is sent (.netrc suppressed).
        let dl_empty = Downloader {
            credential_helpers: vec![("127.0.0.1".to_string(), empty_helper)],
            client_env: client_env.clone(),
            ..quick()
        };
        dl_empty
            .download(&req(vec![url.clone()], d.join("out_empty")))
            .unwrap();
        let req_empty = seen.lock().unwrap()[0].clone();
        assert!(
            !req_empty.to_ascii_lowercase().contains("authorization:"),
            "matching helper returning empty headers must not fall back to .netrc:\n{req_empty}"
        );

        // 3. Helper scoped only to another host -> `findCredentialHelper` is None, so .netrc is used.
        let dl_unmatched = Downloader {
            credential_helpers: vec![("other.example.com".to_string(), failing_helper)],
            client_env,
            ..quick()
        };
        dl_unmatched
            .download(&req(vec![url], d.join("out_netrc")))
            .unwrap();
        let req_netrc = seen.lock().unwrap()[1].clone();
        let expected_basic = format!(
            "Authorization: Basic {}",
            base64_encode(b"netrc_user:netrc_pass")
        );
        assert!(
            req_netrc.contains(&expected_basic),
            "unmatched helper scope should fall back to .netrc:\n{req_netrc}"
        );
    }

    #[test]
    fn http_chunked_redirect_and_404() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http2");
        let (port, _) = serve(6, |path, _| {
            match path {
            "/redir" => b"HTTP/1.1 302 Found\r\nLocation: /chunked\r\nContent-Length: 0\r\n\r\n".to_vec(),
            "/chunked" => b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\n\r\n".to_vec(),
            "/short" => b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nabc".to_vec(),
            _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
        }
        });
        let base = format!("http://127.0.0.1:{}", port);
        quick()
            .download(&req(vec![format!("{}/redir", base)], d.join("a")))
            .unwrap();
        assert_eq!(fs::read(d.join("a")).unwrap(), b"hello world");
        let e = quick()
            .download(&req(vec![format!("{}/nothing", base)], d.join("b")))
            .unwrap_err();
        assert!(e.contains("GET returned 404 Not Found"), "{}", e);
        let e = quick()
            .download(&req(vec![format!("{}/short", base)], d.join("c")))
            .unwrap_err();
        assert!(e.contains("size mismatch"), "{}", e);
        // fallback from 404 to chunked
        quick()
            .download(&req(
                vec![format!("{}/nothing", base), format!("{}/chunked", base)],
                d.join("e"),
            ))
            .unwrap();
        assert_eq!(fs::read(d.join("e")).unwrap(), b"hello world");
    }

    #[test]
    fn http_retries_on_5xx() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http-retry");
        let counter = Arc::new(Mutex::new(0));
        let c2 = counter.clone();
        let (port, _) = serve(3, move |_, _| {
            let mut c = c2.lock().unwrap();
            *c += 1;
            if *c < 3 {
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec()
            } else {
                ok(b"finally")
            }
        });
        let dl = Downloader {
            retries: 5,
            ..quick()
        };
        dl.download(&req(
            vec![format!("http://127.0.0.1:{}/x", port)],
            d.join("o"),
        ))
        .unwrap();
        assert_eq!(fs::read(d.join("o")).unwrap(), b"finally");
        assert_eq!(*counter.lock().unwrap(), 3);
    }

    #[test]
    fn http_connect_failure_and_redirect_loop() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http-fail");
        let e = quick()
            .download(&req(vec!["http://127.0.0.1:1/x".into()], d.join("o")))
            .unwrap_err();
        assert!(e.starts_with("Error downloading ["), "{}", e);
        let (port, _) = serve(30, |_, _| {
            b"HTTP/1.1 301 Moved\r\nLocation: /again\r\nContent-Length: 0\r\n\r\n".to_vec()
        });
        let dl = Downloader {
            max_redirects: 3,
            ..quick()
        };
        let e = dl
            .download(&req(
                vec![format!("http://127.0.0.1:{}/x", port)],
                d.join("o"),
            ))
            .unwrap_err();
        assert!(
            e.contains("Too many redirects") || e.contains("Redirect loop detected"),
            "{}",
            e
        );
    }

    #[test]
    fn http_rejects_308_and_allows_40_redirects() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http-redirect-cap");
        let (port, seen) = serve(83, |path, _| {
            if path == "/308" {
                return b"HTTP/1.1 308 Permanent Redirect\r\nLocation: /0\r\n\r\n".to_vec();
            }
            let n: usize = path[1..].parse().unwrap();
            if n == 40 {
                ok(b"done")
            } else {
                format!("HTTP/1.1 302 Found\r\nLocation: /{}\r\n\r\n", n + 1).into_bytes()
            }
        });
        let base = format!("http://127.0.0.1:{port}");
        let e = quick()
            .download(&req(vec![format!("{base}/308")], d.join("308")))
            .unwrap_err();
        assert!(e.contains("308"), "{e}");
        assert_eq!(seen.lock().unwrap().len(), 1);
        quick()
            .download(&req(vec![format!("{base}/0")], d.join("ok")))
            .unwrap();
        assert_eq!(fs::read(d.join("ok")).unwrap(), b"done");
        let dl = Downloader {
            max_redirects: 39,
            ..quick()
        };
        assert!(dl
            .download(&req(vec![format!("{base}/0")], d.join("too-many")))
            .unwrap_err()
            .contains("Too many redirects"));
    }

    #[test]
    fn http_content_length_checks_complete_body() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http-content-length");
        let (port, _) = serve(4, |path, _| {
            let length = match path {
                "/invalid" => "invalid",
                "/short" => "4",
                "/long" => "2",
                _ => "3",
            };
            format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\nabc").into_bytes()
        });
        for path in ["invalid", "exact"] {
            quick()
                .download(&req(
                    vec![format!("http://127.0.0.1:{port}/{path}")],
                    d.join(path),
                ))
                .unwrap();
            assert_eq!(fs::read(d.join(path)).unwrap(), b"abc");
        }
        for path in ["short", "long"] {
            let error = quick()
                .download(&req(
                    vec![format!("http://127.0.0.1:{port}/{path}")],
                    d.join(path),
                ))
                .unwrap_err();
            assert!(error.contains("Download size mismatch"), "{error}");
            assert!(!d.join(path).exists());
        }
    }

    #[test]
    fn http_resumes_broken_body_with_range_request() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http-range-resume");
        let (port, seen) = serve(2, |path, request| {
            assert_eq!(path, "/f");
            if let Some(range) = request
                .lines()
                .find_map(|l| l.strip_prefix("Range: bytes="))
            {
                assert_eq!(range.trim(), "3-");
                assert!(request.contains("If-Range: \"v1\""), "{request}");
                b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\ndef"
                    .to_vec()
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\n\r\nabc"
                    .to_vec()
            }
        });
        let mut dl = quick();
        dl.retries = 2;
        dl.download(&req(
            vec![format!("http://127.0.0.1:{port}/f")],
            d.join("out"),
        ))
        .unwrap();
        assert_eq!(fs::read(d.join("out")).unwrap(), b"abcdef");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn http_resume_continues_across_partial_ranges_and_retryable_status() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http-range-multi");
        let n = std::sync::atomic::AtomicUsize::new(0);
        let (port, _) = serve(4, move |_, request| {
            let i = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let range = request
                .lines()
                .find_map(|l| l.strip_prefix("Range: bytes="));
            match (i, range) {
                (0, None) => b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\n\r\nab"
                    .to_vec(),
                // A retryable status must not abort recovery.
                (1, Some("2-")) => {
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec()
                }
                // Breaks off again after two of its four bytes.
                (2, Some("2-")) => b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-5/6\r\nContent-Length: 4\r\n\r\ncd"
                    .to_vec(),
                (3, Some("4-")) => b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-5/6\r\nContent-Length: 2\r\n\r\nef"
                    .to_vec(),
                _ => b"HTTP/1.1 500 Unexpected\r\nContent-Length: 0\r\n\r\n".to_vec(),
            }
        });
        let mut dl = quick();
        dl.retries = 5;
        let r = dl.download(&req(
            vec![format!("http://127.0.0.1:{port}/f")],
            d.join("out"),
        ));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(fs::read(d.join("out")).unwrap(), b"abcdef");
    }

    #[test]
    fn http_resume_continues_after_short_complete_range() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http-range-short");
        let n = std::sync::atomic::AtomicUsize::new(0);
        let (port, _) = serve(3, move |_, _| {
            match n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nAccept-Ranges: bytes\r\nETag: \"v\"\r\n\r\nab"
                    .to_vec(),
                1 => b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-3/6\r\nContent-Length: 2\r\n\r\ncd"
                    .to_vec(),
                _ => b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-5/6\r\nContent-Length: 2\r\n\r\nef"
                    .to_vec(),
            }
        });
        let mut dl = quick();
        dl.retries = 3;
        dl.download(&req(
            vec![format!("http://127.0.0.1:{port}/f")],
            d.join("out"),
        ))
        .unwrap();
        assert_eq!(fs::read(d.join("out")).unwrap(), b"abcdef");
    }

    #[test]
    fn http_resume_follows_redirect_on_continuation() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http-range-redirect");
        let n = std::sync::atomic::AtomicUsize::new(0);
        let (port, _) = serve(3, move |path, _| {
            match (n.fetch_add(1, std::sync::atomic::Ordering::SeqCst), path) {
                (0, _) => b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nAccept-Ranges: bytes\r\nETag: \"v\"\r\n\r\nabc"
                    .to_vec(),
                (1, "/f") => b"HTTP/1.1 302 Found\r\nLocation: /moved\r\nContent-Length: 0\r\n\r\n".to_vec(),
                (2, "/moved") => b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\ndef"
                    .to_vec(),
                _ => b"HTTP/1.1 500 Unexpected\r\nContent-Length: 0\r\n\r\n".to_vec(),
            }
        });
        let mut dl = quick();
        dl.retries = 2;
        // The redirect is only followed because the checksum verifies the assembled body.
        let mut r = req(vec![format!("http://127.0.0.1:{port}/f")], d.join("out"));
        r.sha256 = crate::hash::sha256_hex(b"abcdef");
        dl.download(&r).unwrap();
        assert_eq!(fs::read(d.join("out")).unwrap(), b"abcdef");
    }

    #[test]
    fn http_resume_requires_validator_and_consistent_content_range() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http-range-validate");
        // No ETag and no checksum: a resume could splice two entity versions, so it is refused.
        let (port, seen) = serve(4, |_, _| {
            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nAccept-Ranges: bytes\r\n\r\nabc".to_vec()
        });
        let mut dl = quick();
        dl.retries = 3;
        let e = dl
            .download(&req(
                vec![format!("http://127.0.0.1:{port}/f")],
                d.join("a"),
            ))
            .unwrap_err();
        assert!(e.contains("Download size mismatch"), "{e}");
        assert!(seen.lock().unwrap().iter().all(|r| !r.contains("Range:")));
        // A continuation whose span ends before the advertised total is rejected.
        let n = std::sync::atomic::AtomicUsize::new(0);
        let (port, _) = serve(2, move |_, _| {
            if n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                b"HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nETag: \"v\"\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n"
                    .to_vec()
            } else {
                b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-4/6\r\nContent-Length: 2\r\n\r\nde"
                    .to_vec()
            }
        });
        let e = dl
            .download(&req(
                vec![format!("http://127.0.0.1:{port}/f")],
                d.join("b"),
            ))
            .unwrap_err();
        assert!(!d.join("b").exists(), "{e}");
    }

    #[test]
    fn http_resume_rejects_overlong_truncated_span_and_unknown_total() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http-range-span");
        for (i, (cr, tail)) in [
            // Body exceeds the advertised two-byte span.
            ("bytes 3-4/6", "def"),
            // Unknown total and no checksum.
            ("bytes 3-4/*", "de"),
        ]
        .into_iter()
        .enumerate()
        {
            let n = std::sync::atomic::AtomicUsize::new(0);
            let (port, _) = serve(2, move |_, _| {
                if n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    b"HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nETag: \"v\"\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n"
                        .to_vec()
                } else {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: {cr}\r\nContent-Length: {}\r\n\r\n{tail}",
                        tail.len()
                    )
                    .into_bytes()
                }
            });
            let mut dl = quick();
            dl.retries = 1;
            let out = d.join(format!("o{i}"));
            let _ = dl.download(&req(
                vec![format!("http://127.0.0.1:{port}/f")],
                out.clone(),
            ));
            assert!(!out.exists(), "case {i}");
        }
    }

    #[test]
    fn http_does_not_resume_without_accept_ranges() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http-no-range-resume");
        let (port, _) = serve(1, |_, _| {
            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc".to_vec()
        });
        let mut dl = quick();
        dl.retries = 0;
        let e = dl
            .download(&req(
                vec![format!("http://127.0.0.1:{port}/f")],
                d.join("out"),
            ))
            .unwrap_err();
        assert!(e.contains("Download size mismatch"), "{e}");
    }

    #[test]
    fn timeout_scaling_and_retry_cap_apply() {
        let mut dl = quick();
        dl.timeout = Duration::from_secs(60);
        assert_eq!(dl.connect_timeout_for(2), Duration::from_secs(4));
        dl.timeout_scaling = 2.5;
        assert_eq!(dl.connect_timeout_for(2), Duration::from_secs(10));
        assert_eq!(dl.scaled(Duration::from_secs(4)), Duration::from_secs(10));
        dl.timeout_scaling = -1.0;
        assert_eq!(dl.scaled(Duration::from_secs(4)), Duration::from_secs(4));
        dl.timeout_scaling = 1.0;
        dl.retry_max_timeout = Duration::from_secs(3);
        assert_eq!(dl.connect_timeout_for(3), Duration::from_secs(3));
        dl.timeout_scaling = 2.0;
        assert_eq!(dl.connect_timeout_for(3), Duration::from_secs(3));
        assert_eq!(
            dl.next_retry_wait(Duration::from_secs(2)),
            Duration::from_secs(3)
        );
        dl.retry_max_timeout = Duration::ZERO;
        assert_eq!(
            dl.next_retry_wait(Duration::from_secs(2)),
            Duration::from_secs(4)
        );
    }

    #[cfg(unix)]
    #[test]
    fn repository_cache_hit_is_hardlinked_when_enabled() {
        use std::os::unix::fs::MetadataExt;
        let d = tmpdir("cache-hardlink");
        let data = b"cached bytes";
        let sum = crate::hash::sha256_hex(data);
        let cache = RepositoryCache::new(d.join("cache"));
        let c = request_checksum(&sum, "").unwrap().unwrap();
        cache.put(&c, data, "").unwrap();
        // `may_hardlink == false`: the rule may modify the output, so it is never linked.
        for (hardlinks, executable, may) in [
            (true, false, true),
            (false, false, true),
            (true, true, true),
            (true, false, false),
        ] {
            let mut dl = quick();
            dl.repo_cache = Some(cache.clone());
            dl.cache_hardlinks = hardlinks;
            let out = d.join(format!("out-{hardlinks}-{executable}-{may}"));
            let mut r = req(vec!["http://unused.invalid/f".into()], out.clone());
            r.may_hardlink = may;
            r.sha256 = sum.clone();
            r.executable = executable;
            dl.download(&r).unwrap();
            assert_eq!(fs::read(&out).unwrap(), data);
            let linked = fs::metadata(&out).unwrap().ino()
                == fs::metadata(cache.entry_file(&c)).unwrap().ino();
            assert_eq!(
                linked,
                hardlinks && !executable && may,
                "{hardlinks} {executable} {may}"
            );
        }
    }

    #[test]
    fn https_unknown_host_is_clear_error() {
        let d = tmpdir("https");
        let dl = quick();
        let e = dl
            .download(&req(
                vec!["https://nonexistent.invalid/f".into()],
                d.join("o"),
            ))
            .unwrap_err();
        assert!(
            e.contains("Unknown host") || e.contains("failed"),
            "unexpected error: {}",
            e
        );
    }

    #[test]
    fn regex_engine() {
        let r = Regex::new("github.com/([^/]+)/([^/]+)/archive/(.+)\\.(tar\\.gz|zip)").unwrap();
        let c = r.full_match("github.com/a/b/archive/v1.0.tar.gz").unwrap();
        assert_eq!(c[1].as_deref(), Some("a"));
        assert_eq!(c[2].as_deref(), Some("b"));
        assert_eq!(c[3].as_deref(), Some("v1.0"));
        assert_eq!(c[4].as_deref(), Some("tar.gz"));
        assert!(r.full_match("github.com/a/b/archive/v1.0.rar").is_none());
        let r = Regex::new("a*b?c+").unwrap();
        assert!(r.full_match("aaabcc").is_some());
        assert!(r.full_match("").is_none());
        assert!(Regex::new("x{2,3}").unwrap().full_match("xxx").is_some());
        assert!(Regex::new("x{2,3}").unwrap().full_match("xxxx").is_none());
        assert!(Regex::new("[a-c]+|\\d+")
            .unwrap()
            .full_match("123")
            .is_some());
        assert!(Regex::new("(").is_err());
        assert!(Regex::new("[a").is_err());
        assert!(Regex::new("*a").is_err());
        assert!(Regex::new("a)").is_err());
        let r = Regex::new("(a|ab)(c|bcd)(d*)").unwrap();
        assert!(r.full_match("abcd").is_some());
        let r = Regex::new("(.*)-(.*)").unwrap();
        let c = r.full_match("a-b-c").unwrap();
        assert_eq!(c[1].as_deref(), Some("a-b"));
        let r = Regex::new("(.*?)-(.*)").unwrap();
        assert_eq!(r.full_match("a-b-c").unwrap()[1].as_deref(), Some("a"));
    }

    #[test]
    fn downloader_config() {
        let cfg = "# comment\n\
                   all_blocked_message See docs for more\n\
                   block mvnrepository.com\n\
                   allow good.mvnrepository.com\n\
                   rewrite repo.maven.apache.org/maven2/(.*) artifacts.example.com/libs/$1\n\
                   block github.com\n\
                   rewrite github.com/([^/]+)/([^/]+)/releases/download/(.*) mirror.example.com/gh/$1/$2/$3\n\
                   rewrite proxy.example.com/(.*) internal.proxy/fetch?url=${urlencode($1)}\n";
        let r = UrlRewriter::parse("cfg", cfg).unwrap();
        let out = r.amend(&[
            "https://repo.maven.apache.org/maven2/a/b/c.jar".to_string(),
            "https://mvnrepository.com/x".to_string(),
            "https://good.mvnrepository.com/x".to_string(),
            "https://github.com/o/r/releases/download/v1/f.tgz".to_string(),
            "https://github.com/o/r/archive/v1.tgz".to_string(),
            "https://proxy.example.com/some/path?query=val".to_string(),
            "file:///local/f".to_string(),
        ]);
        assert_eq!(
            out,
            vec![
                "https://artifacts.example.com/libs/a/b/c.jar",
                "https://good.mvnrepository.com/x",
                "https://mirror.example.com/gh/o/r/v1/f.tgz",
                "https://internal.proxy/fetch?url=some/path%3Fquery%3Dval",
                "file:///local/f"
            ]
        );
        let all = UrlRewriter::parse("c", "block *\n").unwrap();
        assert!(all.amend(&["http://a/b".to_string()]).is_empty());
        assert!(all.amend(&["file:///a".to_string()]).len() == 1);
        assert_eq!(
            r.blocked_message(&["https://mvnrepository.com/x".to_string()]),
            "Configured URL rewriter blocked all URLs: [https://mvnrepository.com/x] - See docs for more"
        );
    }

    #[test]
    fn downloader_config_errors() {
        assert!(UrlRewriter::parse("c", "block a b\n")
            .unwrap_err()
            .contains("Only the host name is allowed after `block`"));
        assert!(UrlRewriter::parse("c", "rewrite a\n").is_err());
        assert!(UrlRewriter::parse("c", "rewrite ( x\n")
            .unwrap_err()
            .contains("Invalid regex"));
        assert!(UrlRewriter::parse("c", "bogus x\n")
            .unwrap_err()
            .contains("Unable to parse"));
        assert!(UrlRewriter::parse("c", "all_blocked_message\n").is_err());
        assert!(UrlRewriter::parse("c", "all_blocked_message a\nall_blocked_message b\n").is_err());
        assert!(UrlRewriter::parse("c", "").is_ok());
    }

    #[test]
    fn downloader_config_preserves_case_and_line_endings() {
        let r = UrlRewriter::parse(
            "c",
            "block Example.com\rallow good.Example.com\r\nrewrite Source/(.*) Target/\\é$10\n",
        )
        .unwrap();
        assert_eq!(
            r.amend(&[
                "http://Example.com/a".into(),
                "http://example.com/a".into(),
                "http://good.Example.com/a".into(),
                "http://Source/x".into(),
                "http://source/x".into(),
            ]),
            vec![
                "http://example.com/a",
                "http://good.Example.com/a",
                "http://Target/éx0",
                "http://source/x",
            ]
        );
        assert!(UrlRewriter::parse("c", "block a\r\nallow b\rbogus\n")
            .unwrap_err()
            .starts_with("c:3:"));
    }

    #[test]
    fn downloader_config_rejects_non_utf8() {
        let d = tmpdir("config-non-utf8");
        fs::write(d.join("bad.cfg"), b"allow example.com\xff").unwrap();
        assert!(UrlRewriter::from_config_paths(&d, &["bad.cfg".into()]).is_err());
        assert!(UrlRewriter::parse_file(&d.join("bad.cfg")).is_err());
    }

    #[test]
    fn rewriter_applied_in_download_and_blocking() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("rewrite");
        fs::write(d.join("real"), b"mirrored").unwrap();
        let (port, _) = serve(1, |_, _| ok(b"from-mirror"));
        let cfg = format!("rewrite original.example/(.*) 127.0.0.1:{}/$1\n", port);
        let dl = Downloader {
            rewriter: Some(UrlRewriter::parse("c", &cfg).unwrap()),
            ..quick()
        };
        dl.download(&req(
            vec!["http://original.example/path/f".into()],
            d.join("o"),
        ))
        .unwrap();
        assert_eq!(fs::read(d.join("o")).unwrap(), b"from-mirror");
        let dl = Downloader {
            rewriter: Some(UrlRewriter::parse("c", "block *\n").unwrap()),
            ..quick()
        };
        let e = dl
            .download(&req(vec!["http://x.example/f".into()], d.join("o2")))
            .unwrap_err();
        assert!(
            e.starts_with("Configured URL rewriter blocked all URLs"),
            "{}",
            e
        );
    }

    #[test]
    fn rewriter_runs_before_cache_and_distdir_lookups() {
        let d = tmpdir("rewrite_before_cache");
        fs::create_dir_all(d.join("dist")).unwrap();
        // Only the rewritten URL's base name is a distdir candidate.
        fs::write(d.join("dist/mirrored.tar.gz"), b"from distdir").unwrap();
        fs::write(d.join("dist/original.tar.gz"), b"wrong file").unwrap();
        let dl = Downloader {
            distdirs: vec![d.join("dist")],
            disable_download: true,
            rewriter: Some(
                UrlRewriter::parse("c", "rewrite original.example/(.*)/original.tar.gz mirror.example/$1/mirrored.tar.gz\n")
                    .unwrap(),
            ),
            repo_cache: Some(RepositoryCache::new(d.join("cache"))),
            ..quick()
        };
        let mut r = req(
            vec!["http://original.example/p/original.tar.gz".into()],
            d.join("out"),
        );
        r.sha256 = sha256_hex(b"from distdir");
        let res = dl.download(&r).unwrap();
        assert!(res.from_cache);
        assert_eq!(fs::read(d.join("out")).unwrap(), b"from distdir");

        // A repository cache hit reports the rewritten main URL.
        let mut r = req(
            vec!["http://original.example/p/original.tar.gz".into()],
            d.join("out2"),
        );
        r.sha256 = sha256_hex(b"from distdir");
        let res = dl.download(&r).unwrap();
        assert!(res.from_cache);
        assert_eq!(res.url, "http://mirror.example/p/mirrored.tar.gz");

        // With a checksum, a cache miss with every URL blocked fails before the distdir and the
        // `--repository_disable_download` check.
        let dl = Downloader {
            distdirs: vec![d.join("dist")],
            disable_download: true,
            rewriter: Some(UrlRewriter::parse("c", "block *\n").unwrap()),
            repo_cache: Some(RepositoryCache::new(d.join("cache"))),
            ..quick()
        };
        let mut r = req(vec!["http://x.example/f".into()], d.join("out3"));
        r.sha256 = sha256_hex(b"not cached anywhere");
        let e = dl.download(&r).unwrap_err();
        assert!(
            e.starts_with(
                "Cache miss and no url specified - Configured URL rewriter blocked all URLs"
            ),
            "{e}"
        );
    }

    #[test]
    fn percent_decode_works() {
        assert_eq!(percent_decode("a%20b%2Fc"), "a b/c");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("%4"), "%4");
    }

    #[test]
    fn file_url_forms() {
        assert_eq!(
            file_url_to_path(&str::parse::<Url>("file:///a/b%20c").unwrap()).unwrap(),
            PathBuf::from("/a/b c")
        );
        assert_eq!(
            file_url_to_path(&str::parse::<Url>("file://localhost/a").unwrap()).unwrap(),
            PathBuf::from("/a")
        );
        assert!(file_url_to_path(&str::parse::<Url>("file://remote/a").unwrap()).is_err());
    }

    #[test]
    fn integrity_preserved_user_agent_timeout_and_credential_helper_priority() {
        let d = tmpdir("dl-parity");
        fs::write(d.join("payload"), b"hello-integrity").unwrap();
        let sha512_sri = format!(
            "sha512-{}",
            base64_encode(&crate::hash::sha512(b"hello-integrity"))
        );
        let dl = Downloader {
            repo_cache: Some(RepositoryCache::new(d.join("cache"))),
            timeout: Duration::from_secs(30),
            ..quick()
        };
        assert_eq!(dl.connect_timeout_for(0), Duration::from_secs(1));
        assert_eq!(dl.connect_timeout_for(1), Duration::from_secs(2));
        assert_eq!(dl.connect_timeout_for(2), Duration::from_secs(4));
        assert_eq!(dl.connect_timeout_for(3), Duration::from_secs(8));
        assert_eq!(dl.connect_timeout_for(4), Duration::from_secs(10));
        assert_eq!(dl.connect_timeout_for(9), Duration::from_secs(10));

        let mut r1 = req(vec![file_url(&d.join("payload"))], d.join("o1"));
        r1.integrity = sha512_sri.clone();
        let res1 = dl.download(&r1).unwrap();
        assert_eq!(res1.integrity, sha512_sri);

        // Cache hit also preserves caller-supplied SHA-512 integrity.
        let mut r2 = req(vec![file_url(&d.join("missing"))], d.join("o2"));
        r2.integrity = sha512_sri.clone();
        let res2 = dl.download(&r2).unwrap();
        assert!(res2.from_cache);
        assert_eq!(res2.integrity, sha512_sri);

        #[cfg(unix)]
        if net_ok() {
            use std::os::unix::fs::PermissionsExt;
            let helper = d.join("cred_helper.sh");
            fs::write(
                &helper,
                "#!/bin/sh\n[ \"$1\" = \"get\" ] || exit 2\necho '{\"headers\":{\"Authorization\":[\"Bearer FROM-HELPER\"],\"X-Helper\":[\"ok\"]}}'\n",
            )
            .unwrap();
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
            let netrc = d.join(".netrc");
            fs::write(&netrc, "machine 127.0.0.1 login netrc_u password netrc_p\n").unwrap();

            let (port, seen) = serve(1, |_, _| ok(b"authed-body"));
            let url = format!("http://127.0.0.1:{port}/pkg.tgz");
            let mut r = req(vec![url.clone()], d.join("authed_out"));
            r.headers.insert(
                "Authorization".to_string(),
                "Bearer FROM-STARLARK".to_string(),
            );
            r.headers
                .insert("X-Starlark-Keep".to_string(), "kept".to_string());
            let mut auth_entry = BTreeMap::new();
            auth_entry.insert("type".to_string(), "basic".to_string());
            auth_entry.insert("login".to_string(), "auth_u".to_string());
            auth_entry.insert("password".to_string(), "auth_p".to_string());
            r.auth.insert(url, auth_entry);

            let mut client_env = BTreeMap::new();
            client_env.insert("NETRC".to_string(), netrc.to_string_lossy().into_owned());
            let dl_http = Downloader {
                credential_helpers: vec![("127.0.0.1".to_string(), helper)],
                client_env: client_env.clone(),
                ..quick()
            };
            dl_http.download(&r).unwrap();
            let reqtext = seen.lock().unwrap()[0].clone();
            assert!(reqtext.contains("User-Agent: bazel/9.3.2\r\n"), "{reqtext}");
            assert!(
                reqtext.contains("Authorization: Bearer FROM-HELPER\r\n"),
                "{reqtext}"
            );
            assert!(!reqtext.contains("FROM-STARLARK"), "{reqtext}");
            assert!(reqtext.contains("X-Starlark-Keep: kept\r\n"), "{reqtext}");
            assert!(reqtext.contains("X-Helper: ok\r\n"), "{reqtext}");

            // Matching `--credential_helper` returning non-Authorization custom headers or `{}`
            // must NOT attach `.netrc` or Starlark `auth` `Authorization`, whereas a non-matching
            // `--credential_helper` (`other.example.com`) MUST still fall back to `.netrc`.
            let custom_only_helper = d.join("cred_helper_custom_only.sh");
            fs::write(
                &custom_only_helper,
                "#!/bin/sh\n[ \"$1\" = \"get\" ] || exit 2\necho '{\"headers\":{\"X-Custom-Auth\":[\"custom-only\"]}}'\n",
            )
            .unwrap();
            fs::set_permissions(&custom_only_helper, fs::Permissions::from_mode(0o755)).unwrap();

            let empty_helper = d.join("cred_helper_empty.sh");
            fs::write(
                &empty_helper,
                "#!/bin/sh\n[ \"$1\" = \"get\" ] || exit 2\necho '{}'\n",
            )
            .unwrap();
            fs::set_permissions(&empty_helper, fs::Permissions::from_mode(0o755)).unwrap();

            let (port2, seen2) = serve(3, |_, _| ok(b"body2"));
            let url2 = format!("http://127.0.0.1:{port2}/pkg2.tgz");

            // 1. Matching helper with custom header only (both Starlark `auth` and `.netrc` set).
            let mut r_custom = req(vec![url2.clone()], d.join("custom_only_out"));
            let mut fallback_auth = BTreeMap::new();
            fallback_auth.insert("type".to_string(), "basic".to_string());
            fallback_auth.insert("login".to_string(), "auth_u".to_string());
            fallback_auth.insert("password".to_string(), "auth_p".to_string());
            r_custom.auth.insert(url2.clone(), fallback_auth.clone());
            Downloader {
                credential_helpers: vec![("127.0.0.1".to_string(), custom_only_helper.clone())],
                client_env: client_env.clone(),
                ..quick()
            }
            .download(&r_custom)
            .unwrap();

            // 2. Matching helper returning `{}` (both Starlark `auth` and `.netrc` set).
            let mut r_empty = req(vec![url2.clone()], d.join("empty_helper_out"));
            r_empty.auth.insert(url2.clone(), fallback_auth);
            Downloader {
                credential_helpers: vec![("127.0.0.1".to_string(), empty_helper)],
                client_env: client_env.clone(),
                ..quick()
            }
            .download(&r_empty)
            .unwrap();

            // 3. Non-matching helper (`other.example.com`) falls back to `.netrc` for `127.0.0.1`.
            let r_non_match = req(vec![url2], d.join("non_match_out"));
            Downloader {
                credential_helpers: vec![("other.example.com".to_string(), custom_only_helper)],
                client_env,
                ..quick()
            }
            .download(&r_non_match)
            .unwrap();

            let reqs2 = seen2.lock().unwrap().clone();
            assert!(
                reqs2[0].contains("X-Custom-Auth: custom-only\r\n"),
                "{}",
                reqs2[0]
            );
            assert!(
                !reqs2[0].to_ascii_lowercase().contains("authorization:"),
                "matching custom-header helper must not attach fallback auth:\n{}",
                reqs2[0]
            );
            assert!(
                !reqs2[1].to_ascii_lowercase().contains("authorization:"),
                "matching empty helper must not attach fallback auth:\n{}",
                reqs2[1]
            );
            let expected_netrc_b64 = base64_encode(b"netrc_u:netrc_p");
            assert!(
                reqs2[2].contains(&format!("Authorization: Basic {expected_netrc_b64}\r\n")),
                "non-matching helper must still fall back to .netrc:\n{}",
                reqs2[2]
            );
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn blake3_cache_corrupt_repair_and_rewriter_full_scheme() {
        let d = tmpdir("b3-repair-rewriter");
        fs::write(d.join("src.bin"), b"blake3-payload").unwrap();
        let dl = Downloader {
            repo_cache: Some(RepositoryCache::new(d.join("cache"))),
            ..quick()
        };
        let b3_hex = crate::hash::blake3_hex(b"blake3-payload");
        let b3_sri = format!(
            "blake3-{}",
            base64_encode(&crate::hash::blake3(b"blake3-payload"))
        );
        let mut r = req(vec![file_url(&d.join("src.bin"))], d.join("out1"));
        r.integrity = b3_sri.clone();
        let res = dl.download(&r).unwrap();
        assert_eq!(res.integrity, b3_sri);
        let cached_file = d
            .join("cache/content_addressable/blake3")
            .join(&b3_hex)
            .join("file");
        assert_eq!(fs::read(&cached_file).unwrap(), b"blake3-payload");

        // Corrupt the cached file while source URL is still live -> re-downloads and repairs cache!
        fs::write(&cached_file, b"corrupted").unwrap();
        r.output = d.join("out2");
        let res2 = dl.download(&r).unwrap();
        assert!(!res2.from_cache);
        assert_eq!(fs::read(d.join("out2")).unwrap(), b"blake3-payload");
        assert_eq!(fs::read(&cached_file).unwrap(), b"blake3-payload");

        // URL rewriter with explicit scheme in replacement must not produce double scheme.
        let rw = UrlRewriter::parse(
            "cfg",
            "rewrite example.com/(.*) https://mirror.internal/cache/$1\n",
        )
        .unwrap();
        let amended = rw.amend(&["http://example.com/pkg/a.tar.gz".to_string()]);
        assert_eq!(amended, vec!["https://mirror.internal/cache/pkg/a.tar.gz"]);
    }

    #[test]
    fn gzip_encoding_redirect_auth_retry_codes_and_http_proxy() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("http-parity");

        // 1. Content-Encoding: gzip on .tar.gz must NOT gunzip the archive bytes, whereas .txt with x-gzip DOES gunzip.
        let gz_bytes = {
            // Minimal valid gzip wrapping "raw-tar"
            let payload = b"raw-tar";
            let mut g = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
            g.extend_from_slice(&[1, payload.len() as u8, 0, !(payload.len() as u8), 0xff]);
            g.extend_from_slice(payload);
            // Compute gzip CRC32 via archive helper or precomputed for "raw-tar" (0x3ef3ef7f -> check via uncompressed test)
            g
        };
        let _ = gz_bytes;
        // Build gzip via system gzip or exact CRC32: CRC32("hi") = 0xd89328e9? Let's compute standard IEEE CRC32 inline!
        let crc32_ieee = |data: &[u8]| -> u32 {
            let mut c = 0xffff_ffffu32;
            for &b in data {
                c ^= b as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        (c >> 1) ^ 0xedb8_8320
                    } else {
                        c >> 1
                    };
                }
            }
            !c
        };
        let make_gz = |payload: &[u8]| -> Vec<u8> {
            let mut g = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
            g.extend_from_slice(&[1, payload.len() as u8, 0, !(payload.len() as u8), 0xff]);
            g.extend_from_slice(payload);
            g.extend_from_slice(&crc32_ieee(payload).to_le_bytes());
            g.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            g
        };
        let gz_tar = make_gz(b"hello");
        let gz_tar_clone = gz_tar.clone();
        let (port_gz, _) = serve(4, move |path, _| {
            let enc = match path {
                "/pkg.tar.gz" => "GZIP",
                "/upper-gzip.txt" => "GZIP",
                "/mixed-xgzip.txt" => "X-GZip",
                _ => "x-gzip",
            };
            let mut resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Encoding: {enc}\r\nContent-Length: {}\r\n\r\n",
                gz_tar_clone.len()
            )
            .into_bytes();
            resp.extend_from_slice(&gz_tar_clone);
            resp
        });
        let r_tgz = req(
            vec![format!("http://127.0.0.1:{port_gz}/pkg.tar.gz")],
            d.join("pkg.tar.gz"),
        );
        quick().download(&r_tgz).unwrap();
        assert_eq!(
            fs::read(d.join("pkg.tar.gz")).unwrap(),
            gz_tar,
            ".tar.gz with Content-Encoding: GZIP must remain compressed"
        );
        let r_txt = req(
            vec![format!("http://127.0.0.1:{port_gz}/readme.txt")],
            d.join("readme.txt"),
        );
        quick().download(&r_txt).unwrap();
        assert_eq!(
            fs::read(d.join("readme.txt")).unwrap(),
            b"hello",
            "non-.gz path with Content-Encoding: x-gzip must be gunzipped"
        );
        for (idx, path) in ["/upper-gzip.txt", "/mixed-xgzip.txt"].iter().enumerate() {
            let out = d.join(format!("case-ce-{idx}.txt"));
            let r_case = req(
                vec![format!("http://127.0.0.1:{port_gz}{path}")],
                out.clone(),
            );
            quick().download(&r_case).unwrap();
            assert_eq!(
                fs::read(&out).unwrap(),
                b"hello",
                "case-insensitive Content-Encoding on {path} must be gunzipped"
            );
        }

        // 2. HTTP 403 is retried while HTTP 501 is NOT retried.
        let attempts_403 = Arc::new(Mutex::new(0usize));
        let a403 = attempts_403;
        let (port_403, _) = serve(2, move |_, _| {
            let mut n = a403.lock().unwrap();
            *n += 1;
            if *n == 1 {
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_vec()
            } else {
                ok(b"recovered-403")
            }
        });
        let mut dl_retry = quick();
        dl_retry.retries = 2;
        dl_retry
            .download(&req(
                vec![format!("http://127.0.0.1:{port_403}/f")],
                d.join("out403"),
            ))
            .unwrap();
        assert_eq!(fs::read(d.join("out403")).unwrap(), b"recovered-403");

        let attempts_501 = Arc::new(Mutex::new(0usize));
        let a501 = attempts_501.clone();
        let (port_501, _) = serve(1, move |_, _| {
            *a501.lock().unwrap() += 1;
            b"HTTP/1.1 501 Not Implemented\r\nContent-Length: 0\r\n\r\n".to_vec()
        });
        assert!(dl_retry
            .download(&req(
                vec![format!("http://127.0.0.1:{port_501}/f")],
                d.join("out501"),
            ))
            .is_err());
        assert_eq!(*attempts_501.lock().unwrap(), 1, "501 must not be retried");

        // 3. Per-redirect auth re-evaluation: initial URL redirects to target URL which has auth configured.
        let (port_target, seen_target) = serve(1, |_, _| ok(b"authed-body"));
        let target_url = format!("http://127.0.0.1:{port_target}/secret");
        let target_clone = target_url.clone();
        let (port_redir, seen_redir) = serve(1, move |_, _| {
            format!("HTTP/1.1 302 Found\r\nLocation: {target_clone}\r\nContent-Length: 0\r\n\r\n")
                .into_bytes()
        });
        let start_url = format!("http://127.0.0.1:{port_redir}/start");
        let mut r_redir = req(vec![start_url], d.join("authed"));
        let mut auth_entry = BTreeMap::new();
        auth_entry.insert("type".to_string(), "pattern".to_string());
        auth_entry.insert("pattern".to_string(), "Bearer <password>".to_string());
        auth_entry.insert("password".to_string(), "redir-tok-99".to_string());
        r_redir.auth.insert(target_url, auth_entry);
        quick().download(&r_redir).unwrap();
        assert!(
            !seen_redir.lock().unwrap()[0].contains("redir-tok-99"),
            "initial unauthed host must not receive target token"
        );
        assert!(
            seen_target.lock().unwrap()[0].contains("Bearer redir-tok-99"),
            "redirect target must receive its re-evaluated auth header"
        );

        // 4. HTTP proxy routing with Proxy-Authorization from client_env.
        let (port_proxy, seen_proxy) = serve(1, |_, _| ok(b"via-proxy"));
        let mut dl_proxy = quick();
        dl_proxy.client_env.insert(
            "http_proxy".to_string(),
            format!("http://puser:ppass@127.0.0.1:{port_proxy}"),
        );
        dl_proxy
            .download(&req(
                vec!["http://upstream.example.invalid:8080/item.bin".to_string()],
                d.join("proxied"),
            ))
            .unwrap();
        assert_eq!(fs::read(d.join("proxied")).unwrap(), b"via-proxy");
        let proxy_req = &seen_proxy.lock().unwrap()[0];
        assert!(
            proxy_req.starts_with("GET http://upstream.example.invalid:8080/item.bin HTTP/1.1"),
            "{proxy_req}"
        );
        assert!(
            proxy_req.contains("Proxy-Authorization: Basic "),
            "{proxy_req}"
        );

        let mut env_sub_only = BTreeMap::new();
        env_sub_only.insert("no_proxy".to_string(), ".example.com".to_string());
        assert!(host_bypassed_by_no_proxy("foo.example.com", &env_sub_only));
        assert!(!host_bypassed_by_no_proxy("example.com", &env_sub_only));
        let mut env_literal_and_sub = BTreeMap::new();
        env_literal_and_sub.insert("no_proxy".to_string(), "example.com".to_string());
        assert!(host_bypassed_by_no_proxy(
            "example.com",
            &env_literal_and_sub
        ));
        assert!(host_bypassed_by_no_proxy(
            "foo.example.com",
            &env_literal_and_sub
        ));
    }

    #[test]
    fn redirect_headers_and_credentials_match_bazel_multiplexer() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("redirect-hdrs");

        // 1. `baseHeaders` (`req.headers`) apply across redirect hops, and URL-specific `req.auth`
        // overwrites matching header names (`HttpConnectorMultiplexer.getHeaderFunction` /
        // `HttpConnectorMultiplexerTest.testHeaderComputationFunction`).
        let (port_h3, seen_h3) = serve(1, |_, _| ok(b"hop3-ok"));
        let h3_url = format!("http://127.0.0.1:{port_h3}/final");
        let h3_loc = h3_url.clone();
        let (port_h2, seen_h2) = serve(1, move |_, _| {
            format!("HTTP/1.1 302 Found\r\nLocation: {h3_loc}\r\nContent-Length: 0\r\n\r\n")
                .into_bytes()
        });
        let h2_url = format!("http://127.0.0.1:{port_h2}/mid");
        let h2_loc = h2_url;
        let (port_h1, seen_h1) = serve(1, move |_, _| {
            format!("HTTP/1.1 302 Found\r\nLocation: {h2_loc}\r\nContent-Length: 0\r\n\r\n")
                .into_bytes()
        });
        let h1_url = format!("http://127.0.0.1:{port_h1}/start");
        let mut r1 = req(vec![h1_url], d.join("out-base"));
        r1.headers
            .insert("Authorization".to_string(), "Basic anon-base".to_string());
        r1.headers.insert("Cookie".to_string(), "sid=1".to_string());
        let mut h3_auth = BTreeMap::new();
        h3_auth.insert("type".to_string(), "pattern".to_string());
        h3_auth.insert("pattern".to_string(), "Bearer <password>".to_string());
        h3_auth.insert("password".to_string(), "specific-tok".to_string());
        r1.auth.insert(h3_url, h3_auth);
        quick().download(&r1).unwrap();

        let req_h1 = &seen_h1.lock().unwrap()[0];
        let req_h2 = &seen_h2.lock().unwrap()[0];
        let req_h3 = &seen_h3.lock().unwrap()[0];
        assert!(
            req_h1.contains("Authorization: Basic anon-base\r\n"),
            "{req_h1}"
        );
        assert!(req_h1.contains("Cookie: sid=1\r\n"), "{req_h1}");
        assert!(
            req_h2.contains("Authorization: Basic anon-base\r\n"),
            "{req_h2}"
        );
        assert!(req_h2.contains("Cookie: sid=1\r\n"), "{req_h2}");
        assert!(
            req_h3.contains("Authorization: Bearer specific-tok\r\n"),
            "{req_h3}"
        );
        assert!(!req_h3.contains("anon-base"), "{req_h3}");
        assert_eq!(
            req_h3
                .lines()
                .filter(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                .count(),
            1,
            "{req_h3}"
        );
        assert!(req_h3.contains("Cookie: sid=1\r\n"), "{req_h3}");

        // 2. Per-URL `req.auth` on initial hop is NOT leaked to redirect target.
        let (port_only2, seen_only2) = serve(1, |_, _| ok(b"done"));
        let only2_url = format!("http://127.0.0.1:{port_only2}/dest");
        let only2_loc = only2_url;
        let (port_only1, seen_only1) = serve(1, move |_, _| {
            format!("HTTP/1.1 302 Found\r\nLocation: {only2_loc}\r\nContent-Length: 0\r\n\r\n")
                .into_bytes()
        });
        let only1_url = format!("http://127.0.0.1:{port_only1}/src");
        let mut r2 = req(vec![only1_url.clone()], d.join("out-per-url"));
        let mut only1_auth = BTreeMap::new();
        only1_auth.insert("type".to_string(), "pattern".to_string());
        only1_auth.insert("pattern".to_string(), "Bearer <password>".to_string());
        only1_auth.insert("password".to_string(), "hop1-only".to_string());
        r2.auth.insert(only1_url, only1_auth);
        quick().download(&r2).unwrap();
        assert!(seen_only1.lock().unwrap()[0].contains("Authorization: Bearer hop1-only\r\n"));
        assert!(!seen_only2.lock().unwrap()[0]
            .to_ascii_lowercase()
            .contains("authorization:"));

        // 3. URL `userinfo` is forwarded on same-origin redirects and dropped on cross-origin redirects
        // (`HttpUtils.mergeUrls`).
        let (port_ui2, seen_ui2) = serve(1, |_, _| ok(b"ui-done"));
        let ui2_url = format!("http://127.0.0.1:{port_ui2}/cross");
        let ui2_loc = ui2_url;
        let (port_ui1, seen_ui1) = serve(2, move |path, _| {
            if path == "/start" {
                b"HTTP/1.1 302 Found\r\nLocation: /same\r\nContent-Length: 0\r\n\r\n".to_vec()
            } else {
                format!("HTTP/1.1 302 Found\r\nLocation: {ui2_loc}\r\nContent-Length: 0\r\n\r\n")
                    .into_bytes()
            }
        });
        let ui_start = format!("http://alice:secret@127.0.0.1:{port_ui1}/start");
        quick()
            .download(&req(vec![ui_start], d.join("out-ui")))
            .unwrap();
        let expected_basic = format!(
            "Authorization: Basic {}\r\n",
            base64_encode(b"alice:secret")
        );
        let ui1_reqs = seen_ui1.lock().unwrap().clone();
        assert!(ui1_reqs[0].contains(&expected_basic), "{}", ui1_reqs[0]);
        assert!(ui1_reqs[1].contains(&expected_basic), "{}", ui1_reqs[1]);
        assert!(!seen_ui2.lock().unwrap()[0]
            .to_ascii_lowercase()
            .contains("authorization:"));

        // 4. `--credential_helper` takes precedence over both `req.headers` and `req.auth`
        // (`CredentialHelperCredentials` wrapping `StaticCredentials`).
        #[cfg(unix)]
        {
            let helper = d.join("cred-helper.sh");
            fs::write(
                &helper,
                b"#!/bin/sh\necho '{\"headers\":{\"Authorization\":[\"Bearer from-helper\"]}}'\n",
            )
            .unwrap();
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
            let (port_ch, seen_ch) = serve(1, |_, _| ok(b"helper-ok"));
            let ch_url = format!("http://127.0.0.1:{port_ch}/pkg");
            let mut r_ch = req(vec![ch_url.clone()], d.join("out-ch"));
            r_ch.headers.insert(
                "authorization".to_string(),
                "Basic from-headers".to_string(),
            );
            let mut ch_auth = BTreeMap::new();
            ch_auth.insert("type".to_string(), "basic".to_string());
            ch_auth.insert("login".to_string(), "u".to_string());
            ch_auth.insert("password".to_string(), "p".to_string());
            r_ch.auth.insert(ch_url, ch_auth);
            let mut dl_ch = quick();
            dl_ch.credential_helpers = vec![("127.0.0.1".to_string(), helper)];
            dl_ch.download(&r_ch).unwrap();
            let req_ch = &seen_ch.lock().unwrap()[0];
            assert!(
                req_ch.contains("Authorization: Bearer from-helper\r\n"),
                "{req_ch}"
            );
            assert!(!req_ch.contains("from-headers"), "{req_ch}");
            assert_eq!(
                req_ch
                    .lines()
                    .filter(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .count(),
                1,
                "{req_ch}"
            );
        }
    }

    fn make_test_https_cert_and_server_cfg() -> (Vec<u8>, Arc<rustls::ServerConfig>) {
        // Static Ed25519 test keypair (CA + server) so native HTTPS tests run on every platform
        // without external openssl/curl binaries.
        const CA_SEED: [u8; 32] = [
            176, 229, 137, 180, 254, 244, 219, 30, 37, 9, 141, 60, 0, 215, 212, 19, 114, 62, 28,
            146, 32, 36, 134, 210, 186, 121, 152, 212, 56, 68, 82, 32,
        ];
        const CA_PUB: [u8; 32] = [
            25, 47, 122, 61, 198, 12, 70, 231, 116, 176, 179, 81, 152, 37, 186, 106, 68, 48, 210,
            127, 8, 80, 53, 187, 219, 65, 7, 134, 31, 8, 45, 57,
        ];
        const SRV_SEED: [u8; 32] = [
            77, 176, 232, 241, 128, 211, 41, 39, 231, 173, 156, 62, 96, 242, 31, 154, 81, 245, 91,
            160, 189, 217, 147, 149, 199, 211, 167, 233, 236, 174, 92, 122,
        ];
        const SRV_PUB: [u8; 32] = [
            202, 57, 5, 10, 189, 48, 15, 95, 219, 211, 156, 88, 97, 134, 5, 10, 241, 40, 30, 105,
            190, 15, 118, 101, 67, 76, 134, 118, 110, 222, 251, 174,
        ];
        fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
            let mut out = vec![tag];
            if body.len() < 0x80 {
                out.push(body.len() as u8);
            } else if body.len() <= 0xFF {
                out.push(0x81);
                out.push(body.len() as u8);
            } else {
                out.push(0x82);
                out.push((body.len() >> 8) as u8);
                out.push((body.len() & 0xFF) as u8);
            }
            out.extend_from_slice(body);
            out
        }
        fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
            let mut b = Vec::new();
            for p in parts {
                b.extend_from_slice(p);
            }
            tlv(0x30, &b)
        }
        fn cn(name: &str) -> Vec<u8> {
            let atv = seq(&[
                vec![0x06, 0x03, 0x55, 0x04, 0x03],
                tlv(0x0C, name.as_bytes()),
            ]);
            seq(&[tlv(0x31, &atv)])
        }
        fn pkcs8(seed: &[u8; 32]) -> Vec<u8> {
            let mut v = vec![
                0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
                0x04, 0x20,
            ];
            v.extend_from_slice(seed);
            v
        }
        fn spki(pub_k: &[u8; 32]) -> Vec<u8> {
            let mut v = vec![
                0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
            ];
            v.extend_from_slice(pub_k);
            v
        }
        fn build_cert(
            serial: u8,
            issuer_cn: &str,
            issuer_seed: &[u8; 32],
            subject_cn: &str,
            subject_pub: &[u8; 32],
            is_ca: bool,
        ) -> Vec<u8> {
            let alg = vec![0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70];
            let mut exts = vec![
                seq(&[
                    vec![0x06, 0x03, 0x55, 0x1D, 0x13],
                    tlv(0x01, &[0xFF]),
                    tlv(
                        0x04,
                        &if is_ca {
                            seq(&[tlv(0x01, &[0xFF])])
                        } else {
                            seq(&[])
                        },
                    ),
                ]),
                seq(&[
                    vec![0x06, 0x03, 0x55, 0x1D, 0x0F],
                    tlv(0x01, &[0xFF]),
                    tlv(
                        0x04,
                        &tlv(0x03, if is_ca { &[0x01, 0x06] } else { &[0x07, 0x80] }),
                    ),
                ]),
            ];
            if !is_ca {
                let san = seq(&[tlv(0x82, b"localhost"), tlv(0x87, &[127, 0, 0, 1])]);
                exts.push(seq(&[vec![0x06, 0x03, 0x55, 0x1D, 0x11], tlv(0x04, &san)]));
                let eku = seq(&[vec![
                    0x06, 0x08, 0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01,
                ]]);
                exts.push(seq(&[vec![0x06, 0x03, 0x55, 0x1D, 0x25], tlv(0x04, &eku)]));
            }
            let tbs = seq(&[
                tlv(0xA0, &tlv(0x02, &[2])),
                tlv(0x02, &[serial]),
                alg.clone(),
                cn(issuer_cn),
                seq(&[tlv(0x17, b"200101000000Z"), tlv(0x17, b"491231235959Z")]),
                cn(subject_cn),
                spki(subject_pub),
                tlv(0xA3, &seq(&exts)),
            ]);
            let provider = tls_crypto_provider();
            let key = provider
                .key_provider
                .load_private_key(rustls::pki_types::PrivateKeyDer::Pkcs8(
                    pkcs8(issuer_seed).into(),
                ))
                .unwrap();
            let sig = key
                .choose_scheme(&[rustls::SignatureScheme::ED25519])
                .unwrap()
                .sign(&tbs)
                .unwrap();
            let mut sb = Vec::with_capacity(sig.len() + 1);
            sb.push(0);
            sb.extend_from_slice(&sig);
            seq(&[tbs, alg, tlv(0x03, &sb)])
        }

        let ca_der = build_cert(1, "ZelBzlmodCA", &CA_SEED, "ZelBzlmodCA", &CA_PUB, true);
        let srv_der = build_cert(2, "ZelBzlmodCA", &CA_SEED, "localhost", &SRV_PUB, false);
        let cfg = rustls::ServerConfig::builder_with_provider(tls_crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(srv_der)],
                rustls::pki_types::PrivateKeyDer::Pkcs8(pkcs8(&SRV_SEED).into()),
            )
            .unwrap();
        (ca_der, Arc::new(cfg))
    }

    fn serve_https<F>(
        n: usize,
        srv_cfg: Arc<rustls::ServerConfig>,
        handler: F,
    ) -> (u16, Arc<std::sync::Mutex<Vec<String>>>)
    where
        F: Fn(&str, &str) -> Vec<u8> + Send + 'static,
    {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            // Only connections that carry a request count towards `n`: a client that aborts the
            // handshake, or opens a connection it never uses, must not use up a slot meant for a
            // later request (the listener would close early and the client sees "Connection refused").
            let mut served = 0;
            while served < n {
                let Ok((mut tcp, _)) = l.accept() else {
                    break;
                };
                let mut conn = rustls::ServerConnection::new(srv_cfg.clone()).unwrap();
                {
                    let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
                    let mut req_buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(k) => {
                                req_buf.extend_from_slice(&chunk[..k]);
                                if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    if req_buf.is_empty() {
                        continue;
                    }
                    served += 1;
                    let raw = String::from_utf8_lossy(&req_buf).into_owned();
                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_string();
                    seen2.lock().unwrap().push(path.clone());
                    let resp = handler(&path, &raw);
                    let _ = stream.write_all(&resp);
                    let _ = stream.flush();
                }
                conn.send_close_notify();
                let _ = conn.write_tls(&mut tcp);
            }
        });
        (port, seen)
    }

    #[test]
    fn proxy_resolution_and_empty_https_proxy_ignore_ambient_env() {
        // Explicit empty `https_proxy=""` overrides `HTTPS_PROXY` and returns `None` even when
        // `no_proxy` is set (`ProxyHelper.createProxyIfNeeded`).
        let mut client_env = BTreeMap::new();
        client_env.insert("https_proxy".to_string(), String::new());
        client_env.insert(
            "HTTPS_PROXY".to_string(),
            "http://should-not-win:8080".to_string(),
        );
        client_env.insert("no_proxy".to_string(), "localhost,127.0.0.1".to_string());
        assert_eq!(
            resolve_proxy_url(
                "https://bcr.bazel.build/modules/foo/1.0/MODULE.bazel",
                &client_env
            ),
            None
        );

        // Unset `https_proxy` with `no_proxy` set also returns `None`.
        let mut unset_env = BTreeMap::new();
        unset_env.insert("no_proxy".to_string(), "localhost,127.0.0.1".to_string());
        assert_eq!(
            resolve_proxy_url("https://bcr.bazel.build/a", &unset_env),
            None
        );

        // Non-empty `https_proxy` respects `ProxyHelper` leading-dot subdomain-only `no_proxy`,
        // `socks://` normalization, and schemeless `host:port` normalization.
        let mut active_env = BTreeMap::new();
        active_env.insert(
            "https_proxy".to_string(),
            "http://corp-proxy.internal:8080".to_string(),
        );
        active_env.insert("no_proxy".to_string(), ".example.com,localhost".to_string());
        assert_eq!(
            resolve_proxy_url("https://sub.example.com/pkg.tgz", &active_env),
            None
        );
        assert_eq!(
            resolve_proxy_url("https://example.com/pkg.tgz", &active_env),
            Some("http://corp-proxy.internal:8080".to_string())
        );

        let mut socks_env = BTreeMap::new();
        socks_env.insert(
            "https_proxy".to_string(),
            "socks://127.0.0.1:1080".to_string(),
        );
        assert_eq!(
            resolve_proxy_url("https://bcr.bazel.build/a", &socks_env),
            Some("socks5://127.0.0.1:1080".to_string())
        );

        // Cross-platform native `ureq` single-hop check under ambient `http_proxy`/`https_proxy`
        // verifying ambient server-process proxy env vars are completely ignored.
        if net_ok() {
            let (port_direct, _) = serve(1, |_, _| {
                b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\n\r\n".to_vec()
            });
            let mut env_direct = client_env.clone();
            env_direct.insert("http_proxy".to_string(), String::new());
            env_direct.insert("no_proxy".to_string(), "other.example".to_string());
            let target =
                str::parse::<Url>(&format!("http://127.0.0.1:{port_direct}/step")).unwrap();
            let hop = native_ureq_single_hop(
                &target,
                &[],
                &env_direct,
                Duration::from_secs(5),
                Duration::from_secs(5),
                None,
                UreqTlsOptions {
                    cache: None,
                    extra_root_certs: None,
                },
            )
            .unwrap();
            assert_eq!(hop.code, 302);
            assert!(
                hop.headers
                    .iter()
                    .any(|(k, v)| k == "location" && v == "/next"),
                "headers: {:?}",
                hop.headers
            );
        }

        if std::env::var("ZEL_NATIVE_AMBIENT_SUBPROC").as_deref() == Ok("1") {
            assert_eq!(
                std::env::var("https_proxy").as_deref(),
                Ok("http://127.0.0.1:1")
            );
        } else {
            let exe = std::env::current_exe().unwrap();
            let sub = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "download::tests::proxy_resolution_and_empty_https_proxy_ignore_ambient_env",
                    "--nocapture",
                ])
                .env("ZEL_NATIVE_AMBIENT_SUBPROC", "1")
                .env("http_proxy", "http://127.0.0.1:1")
                .env("HTTP_PROXY", "http://127.0.0.1:1")
                .env("https_proxy", "http://127.0.0.1:1")
                .env("HTTPS_PROXY", "http://127.0.0.1:1")
                .output()
                .unwrap();
            assert!(
                sub.status.success(),
                "subprocess failed:\n{}\n{}",
                String::from_utf8_lossy(&sub.stdout),
                String::from_utf8_lossy(&sub.stderr)
            );
        }
    }

    #[test]
    fn relative_location_with_nested_scheme_stays_on_origin() {
        let base = str::parse::<Url>("https://origin.example:8443/dir/start").unwrap();
        let joined = base
            .join("/auth/step?next=https://other.example/landing#frag")
            .unwrap();
        assert_eq!(joined.scheme, "https");
        assert_eq!(joined.host, "origin.example");
        assert_eq!(joined.port, Some(8443));
        assert_eq!(
            joined.path_and_query,
            "/auth/step?next=https://other.example/landing"
        );
    }

    #[test]
    fn https_hop_by_hop_redirects_reevaluate_proxy_no_proxy_scheme_and_auth() {
        let d = tmpdir("https-hop-redirects");

        // 1. Bypassed `no_proxy` host -> redirects to proxied external host.
        let recorded_a = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let rec_a = recorded_a.clone();
        let ext_url = "https://external.cdn.test:18443/archive.tar.gz".to_string();
        let ext_url_c = ext_url.clone();
        let mut env_a = BTreeMap::new();
        env_a.insert(
            "https_proxy".to_string(),
            "http://127.0.0.1:18888".to_string(),
        );
        env_a.insert(
            "no_proxy".to_string(),
            "internal.corp,localhost".to_string(),
        );
        let dl_a = Downloader {
            client_env: env_a,
            https_hop_override: Some(Arc::new(move |url, _hdrs, proxy, _attempt| {
                let u = url.to_url_string_without_userinfo();
                rec_a
                    .lock()
                    .unwrap()
                    .push(format!("url={u}|proxy={}", proxy.unwrap_or("<none>")));
                if url.host == "internal.corp" {
                    Ok(SingleHopResponse {
                        code: 302,
                        reason: "Found".into(),
                        headers: vec![("location".into(), ext_url_c.clone())],
                        body: Vec::new(),
                    })
                } else {
                    Ok(SingleHopResponse {
                        code: 200,
                        reason: "OK".into(),
                        headers: Vec::new(),
                        body: b"payload-via-proxy-on-second-hop".to_vec(),
                    })
                }
            })),
            ..quick()
        };
        let start_a = "https://internal.corp:18080/initial.tar.gz".to_string();
        let out_a = d.join("out-a.bin");
        dl_a.download(&req(vec![start_a.clone()], out_a.clone()))
            .unwrap();
        assert_eq!(
            fs::read(&out_a).unwrap(),
            b"payload-via-proxy-on-second-hop"
        );
        assert_eq!(
            *recorded_a.lock().unwrap(),
            vec![
                format!("url={start_a}|proxy=<none>"),
                format!("url={ext_url}|proxy=http://127.0.0.1:18888"),
            ]
        );

        // 2. Proxied apex host (`bypass.test`) -> redirects to leading-dot `no_proxy` subdomain.
        let recorded_b = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let rec_b = recorded_b.clone();
        let sub_url = "https://sub.bypass.test:19080/sub-only.bin".to_string();
        let sub_url_c = sub_url.clone();
        let mut env_b = BTreeMap::new();
        env_b.insert(
            "https_proxy".to_string(),
            "http://127.0.0.1:19888".to_string(),
        );
        env_b.insert("no_proxy".to_string(), ".bypass.test".to_string());
        let dl_b = Downloader {
            client_env: env_b,
            https_hop_override: Some(Arc::new(move |url, _hdrs, proxy, _attempt| {
                let u = url.to_url_string_without_userinfo();
                rec_b
                    .lock()
                    .unwrap()
                    .push(format!("url={u}|proxy={}", proxy.unwrap_or("<none>")));
                if url.host == "bypass.test" {
                    Ok(SingleHopResponse {
                        code: 302,
                        reason: "Found".into(),
                        headers: vec![("location".into(), sub_url_c.clone())],
                        body: Vec::new(),
                    })
                } else {
                    Ok(SingleHopResponse {
                        code: 200,
                        reason: "OK".into(),
                        headers: Vec::new(),
                        body: b"payload-direct-from-subdomain".to_vec(),
                    })
                }
            })),
            ..quick()
        };
        let start_b = "https://bypass.test:19443/apex.bin".to_string();
        let out_b = d.join("out-b.bin");
        dl_b.download(&req(vec![start_b.clone()], out_b.clone()))
            .unwrap();
        assert_eq!(fs::read(&out_b).unwrap(), b"payload-direct-from-subdomain");
        assert_eq!(
            *recorded_b.lock().unwrap(),
            vec![
                format!("url={start_b}|proxy=http://127.0.0.1:19888"),
                format!("url={sub_url}|proxy=<none>"),
            ]
        );

        // 3. Cross-scheme `http://` -> `https://` -> `https://` (`no_proxy`) re-evaluates
        //    `http_proxy`, `https_proxy`, and `no_proxy` while isolating per-host `req.auth`!
        if !net_ok() {
            return;
        }
        let hop3_url = "https://direct.local:21443/final.bin".to_string();
        let hop3_c = hop3_url.clone();
        let hop2_url = "https://secure.remote:20443/step2".to_string();
        let hop2_c = hop2_url.clone();
        let (http_proxy_c_port, seen_http_proxy_c) = serve(1, move |_, raw_req| {
            assert!(
                raw_req.contains("Authorization: Bearer hop1-secret"),
                "hop 1 must receive its own auth header: {raw_req}"
            );
            format!("HTTP/1.1 302 Found\r\nLocation: {hop2_c}\r\nContent-Length: 0\r\n\r\n")
                .into_bytes()
        });
        let recorded_c = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let rec_c = recorded_c.clone();
        let mut env_c = BTreeMap::new();
        env_c.insert(
            "http_proxy".to_string(),
            format!("http://127.0.0.1:{http_proxy_c_port}"),
        );
        env_c.insert(
            "https_proxy".to_string(),
            "http://127.0.0.1:20888".to_string(),
        );
        env_c.insert("no_proxy".to_string(), "direct.local".to_string());
        let dl_c = Downloader {
            client_env: env_c,
            https_hop_override: Some(Arc::new(move |url, hdrs, proxy, _attempt| {
                let u = url.to_url_string_without_userinfo();
                rec_c
                    .lock()
                    .unwrap()
                    .push(format!("url={u}|proxy={}", proxy.unwrap_or("<none>")));
                let auth_val = hdrs
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                    .map(|(_, v)| v.as_str());
                if url.host == "secure.remote" {
                    assert_eq!(auth_val, Some("Bearer hop2-secret"));
                    Ok(SingleHopResponse {
                        code: 307,
                        reason: "Temporary Redirect".into(),
                        headers: vec![("location".into(), hop3_c.clone())],
                        body: Vec::new(),
                    })
                } else {
                    assert_eq!(
                        auth_val, None,
                        "auth from earlier hops must never leak to third host"
                    );
                    Ok(SingleHopResponse {
                        code: 200,
                        reason: "OK".into(),
                        headers: Vec::new(),
                        body: b"three-hop-cross-scheme-ok".to_vec(),
                    })
                }
            })),
            ..quick()
        };
        let hop1_url = "http://plain.remote:8080/step1".to_string();
        let mut req_c = req(vec![hop1_url.clone()], d.join("out-c.bin"));
        req_c.auth.insert(
            hop1_url,
            BTreeMap::from([
                ("type".to_string(), "pattern".to_string()),
                ("pattern".to_string(), "Bearer <password>".to_string()),
                ("password".to_string(), "hop1-secret".to_string()),
            ]),
        );
        req_c.auth.insert(
            hop2_url.clone(),
            BTreeMap::from([
                ("type".to_string(), "pattern".to_string()),
                ("pattern".to_string(), "Bearer <password>".to_string()),
                ("password".to_string(), "hop2-secret".to_string()),
            ]),
        );
        dl_c.download(&req_c).unwrap();
        assert_eq!(
            fs::read(d.join("out-c.bin")).unwrap(),
            b"three-hop-cross-scheme-ok"
        );
        assert_eq!(seen_http_proxy_c.lock().unwrap().len(), 1);
        assert_eq!(
            *recorded_c.lock().unwrap(),
            vec![
                format!("url={hop2_url}|proxy=http://127.0.0.1:20888"),
                format!("url={hop3_url}|proxy=<none>"),
            ]
        );
    }

    #[test]
    fn registry_tls_cache_reuses_trust_without_leaking_it() {
        if !net_ok() {
            return;
        }
        let (ca_der, server_config) = make_test_https_cert_and_server_cfg();
        let (port, _) = serve_https(5, server_config, |_, _| ok(b"cached"));
        let url = str::parse::<Url>(&format!("https://127.0.0.1:{port}/")).unwrap();
        let cache = TlsCache::default();
        let response = native_ureq_single_hop(
            &url,
            &[],
            &BTreeMap::new(),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Some(Duration::from_secs(5)),
            UreqTlsOptions {
                cache: Some(&cache),
                extra_root_certs: Some(std::slice::from_ref(&ca_der)),
            },
        )
        .unwrap();
        assert_eq!(response.body, b"cached");
        assert!(!cache.is_initialized());
        assert!(cache
            .tls
            .set(build_ureq_tls_config(Some(&[ca_der])))
            .is_ok());
        for _ in 0..2 {
            let response = native_http_get_single_hop(
                &url,
                &[],
                &BTreeMap::new(),
                Duration::from_secs(5),
                Duration::from_secs(5),
                Some(Duration::from_secs(5)),
                Some(&cache),
            )
            .unwrap();
            assert_eq!(response.body, b"cached");
        }
        let fresh_cache = TlsCache::default();
        for tls_cache in [Some(&fresh_cache), None] {
            let Err(error) = native_http_get_single_hop(
                &url,
                &[],
                &BTreeMap::new(),
                Duration::from_secs(5),
                Duration::from_secs(5),
                Some(Duration::from_secs(5)),
                tls_cache,
            ) else {
                panic!("an untrusted certificate was accepted");
            };
            assert!(error.msg.contains("TLS error"), "{}", error.msg);
        }
        assert!(fresh_cache.is_initialized());
    }

    #[test]
    fn native_https_loopback_tls_connect_proxy_4xx_5xx_mirror_fallback_and_max_redirects() {
        if !net_ok() {
            return;
        }
        let d = tmpdir("native-https-e2e");
        let (ca_der, srv_cfg) = make_test_https_cert_and_server_cfg();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let flaky_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let flaky_srv = flaky_hits;
        // Serve all 12 HTTPS requests in this end-to-end test:
        // 1: untrusted CA check (TLS handshake aborted by client)
        // 2-3: 301 /start -> 200 /landed via real HTTP CONNECT proxy
        // 4-5: 404 /404 -> mirror 200 /ok
        // 6-7: 503 /503 -> retry 200 /503
        // 8: 501 /501 (no retry)
        // 9: 302 /empty-loc (no retry)
        // 10-12: 302 /hop0 -> /hop1 -> /hop2 (max_redirects = 2)
        let (https_port, _) = serve_https(12, srv_cfg, move |path, _| {
            let n = hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            match path {
                "/start" => {
                    b"HTTP/1.1 301 Moved Permanently\r\nLocation: /landed\r\nContent-Length: 0\r\n\r\n"
                        .to_vec()
                }
                "/landed" => ok(b"tunnel-good"),
                "/404" => b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nnot found".to_vec(),
                "/ok" => ok(b"from-mirror"),
                "/503" => {
                    let f = flaky_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if f == 0 {
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec()
                    } else {
                        ok(b"recovered-503")
                    }
                }
                "/501" => b"HTTP/1.1 501 Not Implemented\r\nContent-Length: 0\r\n\r\n".to_vec(),
                "/empty-loc" => b"HTTP/1.1 302 Found\r\nLocation: \r\nContent-Length: 0\r\n\r\n".to_vec(),
                p if p.starts_with("/hop") => format!(
                    "HTTP/1.1 302 Found\r\nLocation: /hop-{n}\r\nContent-Length: 0\r\n\r\n"
                )
                .into_bytes(),
                _ => b"HTTP/1.1 500 Unexpected\r\nContent-Length: 0\r\n\r\n".to_vec(),
            }
        });

        // 0. Untrusted CA fails immediately with a TLS error (non-retryable).
        let untrusted_dl = Downloader {
            retries: 2,
            ..quick()
        };
        let tls_err = untrusted_dl
            .download(&req(
                vec![format!("https://127.0.0.1:{https_port}/landed")],
                d.join("untrusted.bin"),
            ))
            .unwrap_err();
        assert!(
            tls_err.contains("TLS error"),
            "expected TLS error for untrusted self-signed cert, got: {tls_err}"
        );

        // 1. Real HTTP CONNECT proxy tunneling HTTPS + relative 301 redirect -> 200 OK.
        let connect_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let connect_port = connect_listener.local_addr().unwrap().port();
        let connect_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let connect_seen_t = connect_seen.clone();
        // Every tunnel is served on its own thread. A tunnel stays open until the client closes
        // its end, and the client may keep the first one (the 301) open while it opens a second
        // for the redirect target; a proxy that served tunnels one after another would then
        // never accept the second CONNECT, the client would time out, and its retries would hit
        // a listener that is already gone ("Connection refused" on slow Windows runners).
        std::thread::spawn(move || {
            while let Ok((mut cli, _)) = connect_listener.accept() {
                connect_seen_t.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut b = [0u8; 1];
                    while cli.read_exact(&mut b).is_ok() {
                        head.push(b[0]);
                        if head.ends_with(b"\r\n\r\n") {
                            break;
                        }
                    }
                    let line = String::from_utf8_lossy(&head);
                    let Some(target) = line
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .map(str::to_string)
                    else {
                        return;
                    };
                    let Ok(mut up) = TcpStream::connect(&target) else {
                        return;
                    };
                    if cli
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .is_err()
                    {
                        return;
                    }
                    let (Ok(mut cli_r), Ok(mut up_w)) = (cli.try_clone(), up.try_clone()) else {
                        return;
                    };
                    let t = std::thread::spawn(move || {
                        let _ = std::io::copy(&mut cli_r, &mut up_w);
                        let _ = up_w.shutdown(std::net::Shutdown::Write);
                    });
                    let _ = std::io::copy(&mut up, &mut cli);
                    let _ = cli.shutdown(std::net::Shutdown::Write);
                    let _ = t.join();
                });
            }
        });
        let mut proxy_env = BTreeMap::new();
        proxy_env.insert(
            "https_proxy".to_string(),
            format!("http://127.0.0.1:{connect_port}"),
        );
        let proxy_dl = Downloader {
            client_env: proxy_env,
            extra_root_certs: Some(vec![ca_der.clone()]),
            retries: 2,
            ..quick()
        };
        proxy_dl
            .download(&req(
                vec![format!("https://127.0.0.1:{https_port}/start")],
                d.join("tunnel.bin"),
            ))
            .unwrap();
        assert_eq!(fs::read(d.join("tunnel.bin")).unwrap(), b"tunnel-good");
        assert_eq!(connect_seen.load(std::sync::atomic::Ordering::SeqCst), 2);

        let base_dl = Downloader {
            extra_root_certs: Some(vec![ca_der]),
            retries: 2,
            ..quick()
        };

        // 2. 404 Not Found on primary HTTPS URL is unrecoverable (no retries) and falls back to mirror.
        let before = hits.load(std::sync::atomic::Ordering::SeqCst);
        let _ = take_warnings();
        base_dl
            .download(&req(
                vec![
                    format!("https://127.0.0.1:{https_port}/404"),
                    format!("https://127.0.0.1:{https_port}/ok"),
                ],
                d.join("mirror.bin"),
            ))
            .unwrap();
        assert_eq!(fs::read(d.join("mirror.bin")).unwrap(), b"from-mirror");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst) - before,
            2,
            "404 must not retry before falling back to mirror"
        );
        let warnings = take_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("java.io.FileNotFoundException GET returned 404 Not Found")),
            "warnings: {warnings:?}"
        );

        // 3. 503 Service Unavailable IS retried and recovers on second attempt.
        let before = hits.load(std::sync::atomic::Ordering::SeqCst);
        base_dl
            .download(&req(
                vec![format!("https://127.0.0.1:{https_port}/503")],
                d.join("503.bin"),
            ))
            .unwrap();
        assert_eq!(fs::read(d.join("503.bin")).unwrap(), b"recovered-503");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst) - before, 2);

        // 4. 501 Not Implemented is permanent (not retried).
        let before = hits.load(std::sync::atomic::Ordering::SeqCst);
        let err_501 = base_dl
            .download(&req(
                vec![format!("https://127.0.0.1:{https_port}/501")],
                d.join("501.bin"),
            ))
            .unwrap_err();
        assert!(err_501.contains("501"), "{err_501}");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst) - before,
            1,
            "501 must not be retried"
        );

        // 5. Empty `Location:` header on 302 fails cleanly without retrying.
        let before = hits.load(std::sync::atomic::Ordering::SeqCst);
        let err_loc = base_dl
            .download(&req(
                vec![format!("https://127.0.0.1:{https_port}/empty-loc")],
                d.join("loc.bin"),
            ))
            .unwrap_err();
        assert!(
            err_loc.contains("Redirect 302 without Location header"),
            "{err_loc}"
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst) - before, 1);

        // 6. `max_redirects` limit is enforced on HTTPS redirect chains without retrying.
        let before = hits.load(std::sync::atomic::Ordering::SeqCst);
        let dl_cap = Downloader {
            max_redirects: 2,
            ..base_dl
        };
        let err_cap = dl_cap
            .download(&req(
                vec![format!("https://127.0.0.1:{https_port}/hop0")],
                d.join("cap.bin"),
            ))
            .unwrap_err();
        assert!(
            err_cap.contains("Too many redirects (more than 2)"),
            "{err_cap}"
        );
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst) - before,
            3,
            "max_redirects=2 must stop after initial hop + 2 redirects"
        );
    }
}

thread_local! {
    static WARNINGS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Per-URL failure warnings (`WARNING: Download from <url> failed: class <exception> <message>`) recorded since the
/// last call, mirroring `HttpDownloader.recordFailure`.
pub fn take_warnings() -> Vec<String> {
    WARNINGS.with(|w| std::mem::take(&mut *w.borrow_mut()))
}

fn record_warning(url: &str, msg: &str) {
    let unrecoverable =
        "com.google.devtools.build.lib.bazel.repository.downloader.UnrecoverableHttpException";
    let class = if let Some(rest) = msg.strip_prefix("GET returned ") {
        let code: u32 = rest
            .split(' ')
            .next()
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        if code == 404 || code == 410 {
            "java.io.FileNotFoundException"
        } else if (code < 500 && code != 403 && code != 408 && code != 429)
            || code == 501
            || code == 505
        {
            unrecoverable
        } else {
            "java.io.IOException"
        }
    } else if msg == "Connection refused" {
        "java.net.ConnectException"
    } else if msg.starts_with("Checksum was")
        || msg.starts_with("Redirect loop")
        || msg.starts_with("Too many redirects")
        || msg.starts_with("Redirect ")
        || msg.starts_with("Unknown host")
        || msg.starts_with("TLS error:")
    {
        unrecoverable
    } else if msg.ends_with("(No such file or directory)")
        || msg.ends_with("(Permission denied)")
        || msg.ends_with("(Is a directory)")
    {
        "java.io.FileNotFoundException"
    } else {
        "java.io.IOException"
    };
    WARNINGS.with(|w| {
        w.borrow_mut().push(format!(
            "WARNING: Download from {url} failed: class {class} {msg}"
        ))
    });
}

/// The libc-style reason Java appends to `FileNotFoundException` messages.
fn java_io_reason(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "No such file or directory".to_string(),
        std::io::ErrorKind::PermissionDenied => "Permission denied".to_string(),
        _ => {
            let s = e.to_string();
            match s.find(" (os error") {
                Some(i) => s[..i].to_string(),
                None => s,
            }
        }
    }
}

/// Normalizes a URI string into a canonical key matching `java.net.URI.equals(Object)`:
/// - scheme and authority host are ASCII case-insensitive;
/// - percent-encoding hex digits (`%2f` vs `%2F`) are case-insensitive;
/// - explicit ports (even default ports like `:80` / `:443`), userinfo, path, query, and
///   fragment are otherwise compared case-sensitively.
pub fn canonical_java_uri_key(uri: &str) -> String {
    fn normalize_pct(s: &str, lowercase_non_pct: bool) -> String {
        let bytes = s.as_bytes();
        let mut out = String::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%'
                && i + 2 < bytes.len()
                && bytes[i + 1].is_ascii_hexdigit()
                && bytes[i + 2].is_ascii_hexdigit()
            {
                out.push('%');
                out.push((bytes[i + 1] as char).to_ascii_uppercase());
                out.push((bytes[i + 2] as char).to_ascii_uppercase());
                i += 3;
            } else {
                let ch = s[i..].chars().next().unwrap();
                if lowercase_non_pct {
                    out.push(ch.to_ascii_lowercase());
                } else {
                    out.push(ch);
                }
                i += ch.len_utf8();
            }
        }
        out
    }

    let (without_frag, frag) = match uri.split_once('#') {
        Some((pre, f)) => (pre, Some(f)),
        None => (uri, None),
    };
    let (scheme, after_scheme) = match without_frag.split_once(':') {
        Some((sc, rest))
            if !sc.is_empty()
                && sc.as_bytes()[0].is_ascii_alphabetic()
                && sc
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) =>
        {
            (Some(sc.to_ascii_lowercase()), rest)
        }
        _ => (None, without_frag),
    };

    let mut out = String::with_capacity(uri.len());
    if let Some(sc) = scheme {
        out.push_str(&sc);
        out.push(':');
    }
    if let Some(after_slashes) = after_scheme.strip_prefix("//") {
        out.push_str("//");
        let auth_end = after_slashes
            .find(['/', '?', '#'])
            .unwrap_or(after_slashes.len());
        let authority = &after_slashes[..auth_end];
        let path_and_query = &after_slashes[auth_end..];
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((u, hp)) => (Some(u), hp),
            None => (None, authority),
        };
        if let Some(u) = userinfo {
            out.push_str(&normalize_pct(u, false));
            out.push('@');
        }
        let (host, port) = if hostport.starts_with('[') {
            match hostport.find(']') {
                Some(idx) => (&hostport[..=idx], &hostport[idx + 1..]),
                None => (hostport, ""),
            }
        } else {
            match hostport.rsplit_once(':') {
                Some((h, _)) => (h, &hostport[h.len()..]),
                None => (hostport, ""),
            }
        };
        out.push_str(&normalize_pct(host, true));
        out.push_str(port);
        out.push_str(&normalize_pct(path_and_query, false));
    } else {
        out.push_str(&normalize_pct(after_scheme, false));
    }
    if let Some(f) = frag {
        out.push('#');
        out.push_str(&normalize_pct(f, false));
    }
    out
}

pub fn java_uri_equals(a: &str, b: &str) -> bool {
    a == b || canonical_java_uri_key(a) == canonical_java_uri_key(b)
}

#[cfg(test)]
mod static_credentials_uri_tests {
    use super::*;

    #[test]
    fn java_uri_equality_matches_static_credentials_rules() {
        assert!(java_uri_equals(
            "HTTPS://Example.COM/a%2fb?x=%3a#Frag%2f",
            "https://example.com/a%2Fb?x=%3A#Frag%2F"
        ));
        // Path case outside percent-escapes remains sensitive.
        assert!(!java_uri_equals(
            "https://example.com/Path",
            "https://example.com/path"
        ));
        // Explicit default port is preserved and distinct from omitted port, just like java.net.URI.
        assert!(!java_uri_equals(
            "https://example.com:443/a",
            "https://example.com/a"
        ));
        assert!(java_uri_equals(
            "HTTPS://EXAMPLE.COM:443/a",
            "https://example.com:443/a"
        ));
    }
}
