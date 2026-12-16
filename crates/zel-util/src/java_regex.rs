// Copyright 2026 The Bazel Authors. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A pure-Rust backtracking regular-expression engine with `java.util.regex.Pattern` semantics
//! (as used by `filter()`, `kind()`, `attr()` and friends in Bazel's query language).
//!
//! Supported: literals, `.`, character classes (ranges, negation, nesting, `&&` intersection,
//! POSIX and Unicode-category `\p{..}`), predefined classes (`\d \w \s \h \D \W \S \H`), anchors
//! (`^ $ \A \z \Z \b \B \G`), capturing / non-capturing / atomic / named groups, look-ahead and
//! look-behind, back-references, greedy / lazy / possessive quantifiers, inline flags
//! (`(?i) (?s) (?m) (?x) (?u) (?-i) (?i:...)`), `\Q..\E` quoting, and `\uXXXX`, `\xHH`, `\0nn`,
//! `\t \n \r \f \a \e \cX` escapes.

use std::fmt;

/// `PatternSyntaxException`-style error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegexError {
    pub description: String,
    pub index: Option<usize>,
    pub pattern: String,
}

impl fmt::Display for RegexError {
    /// Same layout as `PatternSyntaxException.getMessage()`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.description)?;
        if let Some(i) = self.index {
            write!(f, " near index {i}")?;
        }
        write!(f, "\n{}", self.pattern)?;
        if let Some(i) = self.index {
            // `index < pattern.length()` (UTF-16 units): no caret for errors at the end of the pattern.
            if i < self.pattern.encode_utf16().count() {
                write!(f, "\n{}^", " ".repeat(i))?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum ClassNode {
    Range(char, char),
    Pred(Pred),
    Union(Vec<ClassNode>),
    Intersect(Vec<ClassNode>),
    Negate(Box<ClassNode>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pred {
    Digit,
    NotDigit,
    Word,
    NotWord,
    UniWord,
    NotUniWord,
    Space,
    NotSpace,
    NotUniDigit,
    NotUniSpace,
    HSpace,
    NotHSpace,
    VSpace,
    NotVSpace,
    Lower,
    Upper,
    Ascii,
    Alpha,
    Alnum,
    Punct,
    Graph,
    Print,
    Blank,
    Cntrl,
    XDigit,
    UniLetter,
    UniUpper,
    UniLower,
    UniDigit,
    UniNumber,
    UniSpace,
    UniPunct,
    UniAlnum,
    JavaMirrored,
    Latin,
    JavaWhitespace,
    JavaLetter,
    JavaLetterOrDigit,
    JavaDigit,
    JavaUpper,
    JavaLower,
}

fn pred_matches(p: Pred, c: char) -> bool {
    use Pred::*;
    match p {
        Digit => c.is_ascii_digit(),
        NotDigit => !c.is_ascii_digit(),
        Word => c.is_ascii_alphanumeric() || c == '_',
        NotWord => !(c.is_ascii_alphanumeric() || c == '_'),
        UniWord => c.is_alphanumeric() || c == '_',
        NotUniWord => !(c.is_alphanumeric() || c == '_'),
        Space => matches!(c, ' ' | '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r'),
        NotSpace => !matches!(c, ' ' | '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r'),
        NotUniDigit => !pred_matches(UniDigit, c),
        NotUniSpace => !pred_matches(UniSpace, c),
        HSpace => matches!(
            c,
            ' ' | '\t' | '\u{A0}' | '\u{1680}' | '\u{180e}' | '\u{2000}'
                ..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
        ),
        NotHSpace => !pred_matches(HSpace, c),
        VSpace => matches!(
            c,
            '\n' | '\u{0B}' | '\u{0C}' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}'
        ),
        NotVSpace => !pred_matches(VSpace, c),
        Lower => c.is_ascii_lowercase(),
        Upper => c.is_ascii_uppercase(),
        Ascii => (c as u32) < 0x80,
        Alpha => c.is_ascii_alphabetic(),
        Alnum => c.is_ascii_alphanumeric(),
        Punct => c.is_ascii_punctuation(),
        Graph => c.is_ascii_graphic(),
        Print => c.is_ascii_graphic() || c == ' ',
        Blank => c == ' ' || c == '\t',
        Cntrl => c.is_ascii_control(),
        XDigit => c.is_ascii_hexdigit(),
        UniLetter => c.is_alphabetic() && !c.is_numeric(),
        UniUpper => c.is_uppercase(),
        UniLower => c.is_lowercase(),
        UniDigit => c.is_numeric() && c.is_ascii_digit() || (c.is_numeric() && !c.is_ascii()),
        UniNumber => c.is_numeric(),
        UniSpace => c.is_whitespace(),
        UniPunct => {
            c.is_ascii_punctuation()
                || (!c.is_ascii() && !c.is_alphanumeric() && !c.is_whitespace() && !c.is_control())
        }
        UniAlnum => c.is_alphanumeric(),
        JavaMirrored => is_mirrored(c),
        Latin => is_latin(c),
        JavaWhitespace => c.is_whitespace() && !matches!(c, '\u{A0}' | '\u{2007}' | '\u{202F}'),
        JavaLetter => c.is_alphabetic(),
        JavaLetterOrDigit => c.is_alphanumeric(),
        JavaDigit => c.is_numeric(),
        JavaUpper => c.is_uppercase(),
        JavaLower => c.is_lowercase(),
    }
}

/// `Character.isMirrored` (Unicode `Bidi_Mirrored`).
fn is_mirrored(c: char) -> bool {
    // U+226D is `Bidi_Mirrored` but missing from UnicodeData's mirrored field.
    c == '\u{226D}'
        || matches!(
            c,
            '\u{28}'..='\u{29}'
            | '\u{3C}'
            | '\u{3E}'
            | '\u{5B}'
            | '\u{5D}'
            | '\u{7B}'
            | '\u{7D}'
            | '\u{AB}'
            | '\u{BB}'
            | '\u{F3A}'..='\u{F3D}'
            | '\u{169B}'..='\u{169C}'
            | '\u{2039}'..='\u{203A}'
            | '\u{2045}'..='\u{2046}'
            | '\u{207D}'..='\u{207E}'
            | '\u{208D}'..='\u{208E}'
            | '\u{2140}'
            | '\u{2201}'..='\u{2204}'
            | '\u{2208}'..='\u{220D}'
            | '\u{2211}'
            | '\u{2215}'..='\u{2216}'
            | '\u{221A}'..='\u{221D}'
            | '\u{221F}'..='\u{2222}'
            | '\u{2224}'
            | '\u{2226}'
            | '\u{222B}'..='\u{2233}'
            | '\u{2239}'
            | '\u{223B}'..='\u{224C}'
            | '\u{2252}'..='\u{2255}'
            | '\u{225F}'..='\u{2260}'
            | '\u{2262}'
            | '\u{2264}'..='\u{226B}'
            | '\u{226E}'..='\u{228C}'
            | '\u{228F}'..='\u{2292}'
            | '\u{2298}'
            | '\u{22A2}'..='\u{22A3}'
            | '\u{22A6}'..='\u{22B8}'
            | '\u{22BE}'..='\u{22BF}'
            | '\u{22C9}'..='\u{22CD}'
            | '\u{22D0}'..='\u{22D1}'
            | '\u{22D6}'..='\u{22ED}'
            | '\u{22F0}'..='\u{22FF}'
            | '\u{2308}'..='\u{230B}'
            | '\u{2320}'..='\u{2321}'
            | '\u{2329}'..='\u{232A}'
            | '\u{2768}'..='\u{2775}'
            | '\u{27C0}'
            | '\u{27C3}'..='\u{27C6}'
            | '\u{27C8}'..='\u{27C9}'
            | '\u{27CB}'..='\u{27CD}'
            | '\u{27D3}'..='\u{27D6}'
            | '\u{27DC}'..='\u{27DE}'
            | '\u{27E2}'..='\u{27EF}'
            | '\u{2983}'..='\u{2998}'
            | '\u{299B}'..='\u{29A0}'
            | '\u{29A2}'..='\u{29AF}'
            | '\u{29B8}'
            | '\u{29C0}'..='\u{29C5}'
            | '\u{29C9}'
            | '\u{29CE}'..='\u{29D2}'
            | '\u{29D4}'..='\u{29D5}'
            | '\u{29D8}'..='\u{29DC}'
            | '\u{29E1}'
            | '\u{29E3}'..='\u{29E5}'
            | '\u{29E8}'..='\u{29E9}'
            | '\u{29F4}'..='\u{29F9}'
            | '\u{29FC}'..='\u{29FD}'
            | '\u{2A0A}'..='\u{2A1C}'
            | '\u{2A1E}'..='\u{2A21}'
            | '\u{2A24}'
            | '\u{2A26}'
            | '\u{2A29}'
            | '\u{2A2B}'..='\u{2A2E}'
            | '\u{2A34}'..='\u{2A35}'
            | '\u{2A3C}'..='\u{2A3E}'
            | '\u{2A57}'..='\u{2A58}'
            | '\u{2A64}'..='\u{2A65}'
            | '\u{2A6A}'..='\u{2A6D}'
            | '\u{2A6F}'..='\u{2A70}'
            | '\u{2A73}'..='\u{2A74}'
            | '\u{2A79}'..='\u{2AA3}'
            | '\u{2AA6}'..='\u{2AAD}'
            | '\u{2AAF}'..='\u{2AD6}'
            | '\u{2ADC}'
            | '\u{2ADE}'
            | '\u{2AE2}'..='\u{2AE6}'
            | '\u{2AEC}'..='\u{2AEE}'
            | '\u{2AF3}'
            | '\u{2AF7}'..='\u{2AFB}'
            | '\u{2AFD}'
            | '\u{2BFE}'
            | '\u{2E02}'..='\u{2E05}'
            | '\u{2E09}'..='\u{2E0A}'
            | '\u{2E0C}'..='\u{2E0D}'
            | '\u{2E1C}'..='\u{2E1D}'
            | '\u{2E20}'..='\u{2E29}'
            | '\u{2E55}'..='\u{2E5C}'
            | '\u{3008}'..='\u{3011}'
            | '\u{3014}'..='\u{301B}'
            | '\u{FE59}'..='\u{FE5E}'
            | '\u{FE64}'..='\u{FE65}'
            | '\u{FF08}'..='\u{FF09}'
            | '\u{FF1C}'
            | '\u{FF1E}'
            | '\u{FF3B}'
            | '\u{FF3D}'
            | '\u{FF5B}'
            | '\u{FF5D}'
            | '\u{FF5F}'..='\u{FF60}'
            | '\u{FF62}'..='\u{FF63}'
            | '\u{1D6DB}'
            | '\u{1D715}'
            | '\u{1D74F}'
            | '\u{1D789}'
            | '\u{1D7C3}'
        )
}

/// Unicode `Script=Latin` (assigned ranges, as in RE2's `unicode_groups.cc`).
fn is_latin(c: char) -> bool {
    matches!(
        c,
        '\u{41}'..='\u{5A}'
        | '\u{61}'..='\u{7A}'
        | '\u{AA}'
        | '\u{BA}'
        | '\u{C0}'..='\u{D6}'
        | '\u{D8}'..='\u{F6}'
        | '\u{F8}'..='\u{2B8}'
        | '\u{2E0}'..='\u{2E4}'
        | '\u{1D00}'..='\u{1D25}'
        | '\u{1D2C}'..='\u{1D5C}'
        | '\u{1D62}'..='\u{1D65}'
        | '\u{1D6B}'..='\u{1D77}'
        | '\u{1D79}'..='\u{1DBE}'
        | '\u{1E00}'..='\u{1EFF}'
        | '\u{2071}'
        | '\u{207F}'
        | '\u{2090}'..='\u{209C}'
        | '\u{212A}'..='\u{212B}'
        | '\u{2132}'
        | '\u{214E}'
        | '\u{2160}'..='\u{2188}'
        | '\u{2C60}'..='\u{2C7F}'
        | '\u{A722}'..='\u{A787}'
        | '\u{A78B}'..='\u{A7CA}'
        | '\u{A7D0}'..='\u{A7D1}'
        | '\u{A7D3}'
        | '\u{A7D5}'..='\u{A7D9}'
        | '\u{A7F2}'..='\u{A7FF}'
        | '\u{AB30}'..='\u{AB5A}'
        | '\u{AB5C}'..='\u{AB64}'
        | '\u{AB66}'..='\u{AB69}'
        | '\u{FB00}'..='\u{FB06}'
        | '\u{FF21}'..='\u{FF3A}'
        | '\u{FF41}'..='\u{FF5A}'
        | '\u{10780}'..='\u{10785}'
        | '\u{10787}'..='\u{107B0}'
        | '\u{107B2}'..='\u{107BA}'
        | '\u{1DF00}'..='\u{1DF1E}'
        | '\u{1DF25}'..='\u{1DF2A}'
    )
}

fn class_matches(n: &ClassNode, c: char, ci: Fold) -> bool {
    match n {
        ClassNode::Range(a, b) => {
            if *a <= c && c <= *b {
                return true;
            }
            if ci.on() {
                for alt in case_variants(c, ci) {
                    if *a <= alt && alt <= *b {
                        return true;
                    }
                }
            }
            false
        }
        ClassNode::Pred(p) => {
            if pred_matches(*p, c) {
                return true;
            }
            if ci.on()
                && matches!(
                    p,
                    Pred::Lower
                        | Pred::Upper
                        | Pred::UniLower
                        | Pred::UniUpper
                        | Pred::JavaLower
                        | Pred::JavaUpper
                )
            {
                // Unicode-aware properties fold Unicode case regardless of `(?u)`.
                let fold = if matches!(
                    p,
                    Pred::UniLower | Pred::UniUpper | Pred::JavaLower | Pred::JavaUpper
                ) {
                    Fold::Unicode
                } else {
                    ci
                };
                return case_variants(c, fold)
                    .into_iter()
                    .any(|x| pred_matches(*p, x));
            }
            false
        }
        ClassNode::Union(v) => v.iter().any(|x| class_matches(x, c, ci)),
        ClassNode::Intersect(v) => v.iter().all(|x| class_matches(x, c, ci)),
        ClassNode::Negate(x) => !class_matches(x, c, ci),
    }
}

/// Case folding mode: Java's `(?i)` folds ASCII only unless `(?u)` (or `(?U)`) is also set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fold {
    Off,
    Ascii,
    Unicode,
}

impl Fold {
    fn on(self) -> bool {
        self != Fold::Off
    }
}

fn case_variants(c: char, fold: Fold) -> Vec<char> {
    let mut v = Vec::new();
    if fold == Fold::Ascii {
        if c.is_ascii_alphabetic() {
            v.push(if c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            });
        }
        return v;
    }
    if fold == Fold::Off {
        return v;
    }
    for x in c.to_lowercase() {
        if x != c {
            v.push(x);
        }
    }
    for x in c.to_uppercase() {
        if x != c {
            v.push(x);
        }
    }
    v
}

#[derive(Debug, Clone)]
enum Node {
    Empty,
    Char(char, Fold),
    Any {
        dotall: bool,
        unix_lines: bool,
    },
    Class(ClassNode, Fold),
    LineStart {
        multiline: bool,
    },
    LineEnd {
        multiline: bool,
    },
    InputStart,
    InputEnd,
    InputEndZ,
    WordB(bool),
    NotWordB(bool),
    Concat(Vec<Node>),
    Alt(Vec<Node>),
    Group(Box<Node>, usize),
    NonCapture(Box<Node>),
    Atomic(Box<Node>),
    Repeat {
        node: Box<Node>,
        min: usize,
        max: usize,
        kind: RepKind,
    },
    Backref(usize, Fold),
    Look {
        node: Box<Node>,
        ahead: bool,
        negate: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepKind {
    Greedy,
    Lazy,
    Possessive,
}

/// A compiled pattern.
#[derive(Debug, Clone)]
pub struct Regex {
    root: Node,
    groups: usize,
    pattern: String,
}

#[derive(Clone, Copy)]
struct Flags {
    ci: bool,
    unicode_case: bool,
    dotall: bool,
    multiline: bool,
    comments: bool,
    unix_lines: bool,
    literal: bool,
    unicode_char_class: bool,
}

impl Flags {
    fn fold(&self) -> Fold {
        match (self.ci, self.unicode_case) {
            (false, _) => Fold::Off,
            (true, false) => Fold::Ascii,
            (true, true) => Fold::Unicode,
        }
    }
}

struct Parser<'a> {
    src: &'a [char],
    pos: usize,
    groups: usize,
    pattern: &'a str,
    flags: Flags,
    named: Vec<(String, usize)>,
}

const NO_MAX: usize = usize::MAX;

impl Parser<'_> {
    fn err<T>(&self, desc: &str, idx: usize) -> Result<T, RegexError> {
        Err(RegexError {
            description: desc.to_string(),
            index: Some(idx),
            pattern: self.pattern.to_string(),
        })
    }

    fn peek(&self) -> Option<char> {
        self.src.get(self.pos).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn skip_comments(&mut self) {
        if !self.flags.comments {
            return;
        }
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => self.pos += 1,
                Some('#') => {
                    while let Some(c) = self.peek() {
                        self.pos += 1;
                        if c == '\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn parse_alt(&mut self) -> Result<Node, RegexError> {
        let mut alts = vec![self.parse_concat()?];
        while self.eat('|') {
            alts.push(self.parse_concat()?);
        }
        Ok(if alts.len() == 1 {
            alts.pop().unwrap()
        } else {
            Node::Alt(alts)
        })
    }

    fn parse_concat(&mut self) -> Result<Node, RegexError> {
        let mut items: Vec<Node> = Vec::new();
        loop {
            self.skip_comments();
            match self.peek() {
                None | Some('|') | Some(')') => break,
                _ => {}
            }
            let atom_start = self.pos;
            let atom = self.parse_atom()?;
            let Some(atom) = atom else { continue };
            let node = self.parse_quant(atom, atom_start)?;
            items.push(node);
        }
        Ok(match items.len() {
            0 => Node::Empty,
            1 => items.pop().unwrap(),
            _ => Node::Concat(items),
        })
    }

    fn parse_quant(&mut self, atom: Node, atom_start: usize) -> Result<Node, RegexError> {
        self.skip_comments();
        let (min, max) = match self.peek() {
            Some('*') => {
                self.pos += 1;
                (0, NO_MAX)
            }
            Some('+') => {
                self.pos += 1;
                (1, NO_MAX)
            }
            Some('?') => {
                self.pos += 1;
                (0, 1)
            }
            Some('{') => {
                let save = self.pos;
                match self.try_parse_braces() {
                    Some(r) => r?,
                    None => {
                        self.pos = save;
                        return self.err("Illegal repetition", save);
                    }
                }
            }
            _ => return Ok(atom),
        };
        let kind = if self.eat('?') {
            RepKind::Lazy
        } else if self.eat('+') {
            RepKind::Possessive
        } else {
            RepKind::Greedy
        };
        let _ = atom_start;
        self.skip_comments();
        match self.peek() {
            Some(ch @ ('*' | '+' | '?')) => {
                return self.err(&format!("Dangling meta character '{ch}'"), self.pos);
            }
            Some('{') => {
                return self.err("Illegal repetition", self.pos);
            }
            _ => {}
        }
        Ok(Node::Repeat {
            node: Box::new(atom),
            min,
            max,
            kind,
        })
    }

    /// Parses `{n}`, `{n,}`, `{n,m}` at `self.pos`.
    #[allow(clippy::type_complexity)]
    fn try_parse_braces(&mut self) -> Option<Result<(usize, usize), RegexError>> {
        let start = self.pos;
        self.pos += 1;
        let n = self.parse_digits()?;
        let (min, max) = if self.eat(',') {
            if self.peek() == Some('}') {
                (n, NO_MAX)
            } else {
                let m = self.parse_digits()?;
                (n, m)
            }
        } else {
            (n, n)
        };
        if !self.eat('}') {
            return None;
        }
        if max < min {
            return Some(self.err("Illegal repetition range", start + 1));
        }
        Some(Ok((min, max)))
    }

    fn parse_digits(&mut self) -> Option<usize> {
        let start = self.pos;
        while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
            self.pos += 1;
        }
        if start == self.pos {
            return None;
        }
        self.src[start..self.pos]
            .iter()
            .collect::<String>()
            .parse()
            .ok()
    }

    fn parse_atom(&mut self) -> Result<Option<Node>, RegexError> {
        let start = self.pos;
        let c = self.src[self.pos];
        self.pos += 1;
        if self.flags.literal {
            return Ok(Some(Node::Char(c, self.flags.fold())));
        }
        Ok(Some(match c {
            '.' => Node::Any {
                dotall: self.flags.dotall,
                unix_lines: self.flags.unix_lines,
            },
            '^' => Node::LineStart {
                multiline: self.flags.multiline,
            },
            '$' => Node::LineEnd {
                multiline: self.flags.multiline,
            },
            '*' | '+' | '?' => {
                return self.err(&format!("Dangling meta character '{c}'"), start);
            }
            '{' => {
                return self.err("Illegal repetition", start);
            }
            '[' => {
                let cls = self.parse_class(start)?;
                Node::Class(cls, self.flags.fold())
            }
            '(' => return self.parse_group(start),
            '\\' => return self.parse_escape(start),
            _ => Node::Char(c, self.flags.fold()),
        }))
    }

    fn parse_group(&mut self, start: usize) -> Result<Option<Node>, RegexError> {
        let saved = self.flags;
        let node;
        if self.eat('?') {
            let Some(c) = self.peek() else {
                return self.err("Unknown group type", self.pos);
            };
            self.pos += 1;
            match c {
                ':' => {
                    node = Node::NonCapture(Box::new(self.parse_alt()?));
                }
                '>' => {
                    node = Node::Atomic(Box::new(self.parse_alt()?));
                }
                '=' | '!' => {
                    let n = self.parse_alt()?;
                    node = Node::Look {
                        node: Box::new(n),
                        ahead: true,
                        negate: c == '!',
                    };
                }
                '<' => match self.peek() {
                    Some('=') | Some('!') => {
                        let neg = self.peek() == Some('!');
                        self.pos += 1;
                        let n = self.parse_alt()?;
                        node = Node::Look {
                            node: Box::new(n),
                            ahead: false,
                            negate: neg,
                        };
                    }
                    _ => {
                        let name_start = self.pos;
                        while matches!(self.peek(), Some(ch) if ch.is_ascii_alphanumeric()) {
                            self.pos += 1;
                        }
                        let name: String = self.src[name_start..self.pos].iter().collect();
                        if name.is_empty() || !name.chars().next().unwrap().is_ascii_alphabetic() {
                            return self.err(
                                "capturing group name does not start with a Latin letter",
                                self.pos,
                            );
                        }
                        if !self.eat('>') {
                            return self
                                .err("named capturing group is missing trailing '>'", self.pos);
                        }
                        self.groups += 1;
                        let idx = self.groups;
                        self.named.push((name, idx));
                        let n = self.parse_alt()?;
                        node = Node::Group(Box::new(n), idx);
                    }
                },
                _ => {
                    // inline flags
                    self.pos -= 1;
                    let mut on = true;
                    let mut f = self.flags;
                    loop {
                        let Some(ch) = self.peek() else {
                            return self.err("Unknown inline modifier", self.pos);
                        };
                        self.pos += 1;
                        match ch {
                            '-' => on = false,
                            'i' => f.ci = on,
                            's' => f.dotall = on,
                            'm' => f.multiline = on,
                            'x' => f.comments = on,
                            'd' => f.unix_lines = on,
                            'u' => f.unicode_case = on,
                            'U' => {
                                f.unicode_char_class = on;
                                f.unicode_case = on;
                            }
                            ')' => {
                                // Applies to the rest of the enclosing group.
                                self.flags = f;
                                return Ok(None);
                            }
                            ':' => {
                                self.flags = f;
                                let n = self.parse_alt()?;
                                if !self.eat(')') {
                                    return self.err("Unclosed group", self.src.len());
                                }
                                self.flags = saved;
                                return Ok(Some(Node::NonCapture(Box::new(n))));
                            }
                            _ => return self.err("Unknown inline modifier", self.pos - 1),
                        }
                    }
                }
            }
        } else {
            self.groups += 1;
            let idx = self.groups;
            let n = self.parse_alt()?;
            node = Node::Group(Box::new(n), idx);
        }
        if !self.eat(')') {
            return self.err("Unclosed group", self.src.len());
        }
        let _ = start;
        self.flags = saved;
        Ok(Some(node))
    }

    fn parse_hex(&mut self, n: usize, at: usize) -> Result<char, RegexError> {
        let mut v = 0u32;
        for _ in 0..n {
            let Some(c) = self.peek().and_then(|c| c.to_digit(16)) else {
                return self.err("Illegal hexadecimal escape sequence", at);
            };
            self.pos += 1;
            v = v * 16 + c;
        }
        char::from_u32(v).map_or_else(|| self.err("Illegal hexadecimal escape sequence", at), Ok)
    }

    /// Escapes valid both inside and outside classes. Returns a char literal or a predicate.
    fn parse_escape_common(&mut self, start: usize, in_class: bool) -> Result<Esc, RegexError> {
        let Some(c) = self.peek() else {
            return self.err("Unexpected internal error", self.pos.saturating_sub(0));
        };
        self.pos += 1;
        let u = self.flags.unicode_char_class;
        Ok(match c {
            'd' => Esc::Pred(if u { Pred::UniDigit } else { Pred::Digit }),
            'D' => Esc::Pred(if u { Pred::NotUniDigit } else { Pred::NotDigit }),
            'w' => Esc::Pred(if u { Pred::UniWord } else { Pred::Word }),
            'W' => Esc::Pred(if u { Pred::NotUniWord } else { Pred::NotWord }),
            's' => Esc::Pred(if u { Pred::UniSpace } else { Pred::Space }),
            'S' => Esc::Pred(if u { Pred::NotUniSpace } else { Pred::NotSpace }),
            'h' => Esc::Pred(Pred::HSpace),
            'H' => Esc::Pred(Pred::NotHSpace),
            'v' => Esc::Pred(Pred::VSpace),
            'V' => Esc::Pred(Pred::NotVSpace),
            'p' | 'P' => {
                let neg = c == 'P';
                let name = if self.eat('{') {
                    let s = self.pos;
                    while matches!(self.peek(), Some(ch) if ch != '}') {
                        self.pos += 1;
                    }
                    let n: String = self.src[s..self.pos].iter().collect();
                    if !self.eat('}') {
                        return self.err("Unclosed character family", self.src.len());
                    }
                    n
                } else if let Some(ch) = self.peek() {
                    self.pos += 1;
                    ch.to_string()
                } else {
                    return self.err("Illegal character family", self.pos);
                };
                let Some(p) = property(&name) else {
                    return self.err(
                        &format!("Unknown character property name {{{name}}}"),
                        self.pos - 1,
                    );
                };
                if neg {
                    Esc::Node(ClassNode::Negate(Box::new(ClassNode::Pred(p))))
                } else {
                    Esc::Pred(p)
                }
            }
            't' => Esc::Ch('\t'),
            'n' => Esc::Ch('\n'),
            'r' => Esc::Ch('\r'),
            'f' => Esc::Ch('\u{0C}'),
            'a' => Esc::Ch('\u{07}'),
            'e' => Esc::Ch('\u{1B}'),
            '0' => {
                let mut v = 0u32;
                let mut n = 0;
                while n < 3 {
                    match self.peek().and_then(|c| c.to_digit(8)) {
                        Some(d) if v * 8 + d <= 0o377 => {
                            v = v * 8 + d;
                            self.pos += 1;
                            n += 1;
                        }
                        _ => break,
                    }
                }
                if n == 0 {
                    return self.err("Illegal octal escape sequence", self.pos);
                }
                Esc::Ch(char::from_u32(v).unwrap())
            }
            'x' => {
                if self.eat('{') {
                    let s = self.pos;
                    while matches!(self.peek(), Some(ch) if ch != '}') {
                        self.pos += 1;
                    }
                    let h: String = self.src[s..self.pos].iter().collect();
                    self.pos += 1;
                    match u32::from_str_radix(&h, 16).ok().and_then(char::from_u32) {
                        Some(ch) => Esc::Ch(ch),
                        None => return self.err("Illegal hexadecimal escape sequence", s),
                    }
                } else {
                    Esc::Ch(self.parse_hex(2, self.pos)?)
                }
            }
            'u' => Esc::Ch(self.parse_hex(4, self.pos)?),
            'c' => {
                let Some(ch) = self.peek() else {
                    return self.err("Illegal control escape sequence", self.pos);
                };
                self.pos += 1;
                Esc::Ch(char::from_u32((ch as u32) ^ 64).unwrap_or(ch))
            }
            'b' if in_class => {
                return self.err("Illegal/unsupported escape sequence", self.pos - 1)
            }
            c if c.is_ascii_alphabetic() => {
                if in_class {
                    return self.err("Illegal/unsupported escape sequence", self.pos - 1);
                }
                Esc::NotCommon(c)
            }
            c => {
                let _ = start;
                Esc::Ch(c)
            }
        })
    }

    fn parse_escape(&mut self, start: usize) -> Result<Option<Node>, RegexError> {
        if self.pos >= self.src.len() {
            return self.err("Unexpected internal error", self.pos);
        }
        let ci = self.flags.fold();
        let c = self.src[self.pos];
        // Back-references and quoting are outside-class only.
        if c.is_ascii_digit() && c != '0' {
            self.pos += 1;
            let mut n = c.to_digit(10).unwrap() as usize;
            while let Some(d) = self.peek().and_then(|c| c.to_digit(10)) {
                let nn = n * 10 + d as usize;
                if nn > self.groups {
                    break;
                }
                n = nn;
                self.pos += 1;
            }
            if n > self.groups {
                // Java: back-reference to a group that does not exist never matches
                // (it is a syntax error only for forward references at compile time in new JDKs).
                return Ok(Some(Node::Backref(n, ci)));
            }
            return Ok(Some(Node::Backref(n, ci)));
        }
        if c == 'k' {
            self.pos += 1;
            if !self.eat('<') {
                return self.err(
                    "\\k is not followed by '<' for named capturing group",
                    self.pos,
                );
            }
            let s = self.pos;
            while matches!(self.peek(), Some(ch) if ch != '>') {
                self.pos += 1;
            }
            let name: String = self.src[s..self.pos].iter().collect();
            self.pos += 1;
            let Some((_, idx)) = self.named.iter().find(|(n, _)| *n == name) else {
                return self.err(
                    &format!("named capturing group <{name}> does not exist"),
                    self.pos - 1,
                );
            };
            return Ok(Some(Node::Backref(*idx, ci)));
        }
        if c == 'Q' {
            self.pos += 1;
            let mut items = Vec::new();
            while self.pos < self.src.len() {
                if self.src[self.pos] == '\\' && self.src.get(self.pos + 1) == Some(&'E') {
                    self.pos += 2;
                    break;
                }
                items.push(Node::Char(self.src[self.pos], ci));
                self.pos += 1;
            }
            return Ok(Some(match items.len() {
                0 => return Ok(None),
                1 => items.pop().unwrap(),
                _ => Node::NonCapture(Box::new(Node::Concat(items))),
            }));
        }
        if c == 'E' {
            self.pos += 1;
            return self.err("Illegal/unsupported escape sequence", self.pos - 1);
        }
        match self.parse_escape_common(start, false)? {
            Esc::Ch(ch) => Ok(Some(Node::Char(ch, ci))),
            Esc::Pred(p) => Ok(Some(Node::Class(ClassNode::Pred(p), ci))),
            Esc::Node(n) => Ok(Some(Node::Class(n, ci))),
            Esc::NotCommon(ch) => Ok(Some(match ch {
                'A' => Node::InputStart,
                'z' => Node::InputEnd,
                'Z' => Node::InputEndZ,
                'G' => Node::InputStart,
                'b' => Node::WordB(self.flags.unicode_char_class),
                'B' => Node::NotWordB(self.flags.unicode_char_class),
                'R' => Node::Alt(vec![
                    Node::Concat(vec![
                        Node::Char('\r', Fold::Off),
                        Node::Char('\n', Fold::Off),
                    ]),
                    Node::Class(ClassNode::Pred(Pred::VSpace), Fold::Off),
                ]),
                _ => return self.err("Illegal/unsupported escape sequence", self.pos - 1),
            })),
        }
    }

    /// Parses a class body after the opening `[` (consumed). Returns the class node.
    fn parse_class(&mut self, start: usize) -> Result<ClassNode, RegexError> {
        let negate = self.eat('^');
        let mut items: Vec<ClassNode> = Vec::new();
        let mut intersect: Vec<ClassNode> = Vec::new();
        let mut first = true;
        loop {
            let Some(c) = self.peek() else {
                return self.err("Unclosed character class", self.src.len().saturating_sub(1));
            };
            match c {
                ']' if !first => {
                    self.pos += 1;
                    break;
                }
                '[' => {
                    self.pos += 1;
                    let inner = self.parse_class(self.pos - 1)?;
                    items.push(inner);
                }
                '&' if self.src.get(self.pos + 1) == Some(&'&') => {
                    self.pos += 2;
                    intersect.push(ClassNode::Union(std::mem::take(&mut items)));
                }
                _ => {
                    let lo = self.class_atom()?;
                    match lo {
                        ClassAtom::Ch(a) => {
                            // Range?
                            if self.peek() == Some('-')
                                && self
                                    .src
                                    .get(self.pos + 1)
                                    .is_some_and(|n| *n != ']' && *n != '[')
                                && !(self.src.get(self.pos + 1) == Some(&'&')
                                    && self.src.get(self.pos + 2) == Some(&'&'))
                            {
                                self.pos += 1;
                                let at = self.pos;
                                match self.class_atom()? {
                                    ClassAtom::Ch(b) => {
                                        if b < a {
                                            return self.err("Illegal character range", at);
                                        }
                                        items.push(ClassNode::Range(a, b));
                                    }
                                    ClassAtom::Node(_) => {
                                        return self.err("Illegal character range", at);
                                    }
                                }
                            } else {
                                items.push(ClassNode::Range(a, a));
                            }
                        }
                        ClassAtom::Node(n) => items.push(n),
                    }
                }
            }
            first = false;
        }
        let body = if intersect.is_empty() {
            ClassNode::Union(items)
        } else {
            if !items.is_empty() {
                intersect.push(ClassNode::Union(items));
            }
            if intersect.len() == 1 && matches!(&intersect[0], ClassNode::Union(u) if u.is_empty())
            {
                return self.err("Bad class syntax", start);
            }
            if intersect.len() == 1 {
                intersect.pop().unwrap()
            } else {
                ClassNode::Intersect(intersect)
            }
        };
        let _ = start;
        Ok(if negate {
            ClassNode::Negate(Box::new(body))
        } else {
            body
        })
    }

    fn class_atom(&mut self) -> Result<ClassAtom, RegexError> {
        let c = self.src[self.pos];
        self.pos += 1;
        if c == '\\' {
            if self.pos >= self.src.len() {
                return self.err("Unclosed character class", self.pos);
            }
            if self.peek() == Some('Q') {
                self.pos += 1;
                let mut v = Vec::new();
                while self.pos < self.src.len() {
                    if self.src[self.pos] == '\\' && self.src.get(self.pos + 1) == Some(&'E') {
                        self.pos += 2;
                        break;
                    }
                    v.push(ClassNode::Range(self.src[self.pos], self.src[self.pos]));
                    self.pos += 1;
                }
                return Ok(ClassAtom::Node(ClassNode::Union(v)));
            }
            return Ok(match self.parse_escape_common(self.pos - 1, true)? {
                Esc::Ch(ch) => ClassAtom::Ch(ch),
                Esc::Pred(p) => ClassAtom::Node(ClassNode::Pred(p)),
                Esc::Node(n) => ClassAtom::Node(n),
                Esc::NotCommon(_) => unreachable!(),
            });
        }
        Ok(ClassAtom::Ch(c))
    }
}

enum Esc {
    Ch(char),
    Pred(Pred),
    Node(ClassNode),
    NotCommon(char),
}

enum ClassAtom {
    Ch(char),
    Node(ClassNode),
}

fn property(name: &str) -> Option<Pred> {
    use Pred::*;
    let n = name.strip_prefix("Is").unwrap_or(name);
    Some(match name {
        "Lower" => Lower,
        "Upper" => Upper,
        "ASCII" => Ascii,
        "Alpha" => Alpha,
        "Digit" => Digit,
        "Alnum" => Alnum,
        "Punct" => Punct,
        "Graph" => Graph,
        "Print" => Print,
        "Blank" => Blank,
        "Cntrl" => Cntrl,
        "XDigit" => XDigit,
        "Space" => Space,
        "javaLowerCase" => JavaLower,
        "javaUpperCase" => JavaUpper,
        "javaWhitespace" => JavaWhitespace,
        "javaMirrored" => JavaMirrored,
        "javaLetter" => JavaLetter,
        "javaDigit" => JavaDigit,
        "javaLetterOrDigit" => JavaLetterOrDigit,
        "javaAlphabetic" => JavaLetter,
        "L" | "IsL" | "IsLetter" | "Letter" => UniLetter,
        "Lu" | "IsLu" | "IsUppercase" | "Uppercase" => UniUpper,
        "Ll" | "IsLl" | "IsLowercase" | "Lowercase" => UniLower,
        "N" | "Nd" | "IsN" | "IsNd" | "IsDigit" => {
            if name.ends_with('d') {
                UniDigit
            } else {
                UniNumber
            }
        }
        "P" | "IsP" | "IsPunctuation" => UniPunct,
        "Z" | "Zs" | "IsWhite_Space" | "IsWhiteSpace" => UniSpace,
        "IsAlphabetic" | "Alphabetic" => JavaLetter,
        "IsAlnum" => UniAlnum,
        "IsLatin" => Latin,
        _ => match n {
            "Alphabetic" => JavaLetter,
            _ => return None,
        },
    })
}

impl Regex {
    /// `Pattern.compile(pattern)`.
    pub fn new(pattern: &str) -> Result<Regex, RegexError> {
        let src: Vec<char> = pattern.chars().collect();
        let mut p = Parser {
            src: &src,
            pos: 0,
            groups: 0,
            pattern,
            flags: Flags {
                ci: false,
                unicode_case: false,
                dotall: false,
                multiline: false,
                comments: false,
                unix_lines: false,
                literal: false,
                unicode_char_class: false,
            },
            named: Vec::new(),
        };
        let root = p.parse_alt()?;
        if p.pos < src.len() {
            // Only an unmatched ')' can stop the top-level parse.
            return p.err("Unmatched closing ')'", p.pos.saturating_sub(1));
        }
        Ok(Regex {
            root,
            groups: p.groups,
            pattern: pattern.to_string(),
        })
    }

    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// `matcher.find()`: whether the pattern matches somewhere in `text`.
    pub fn is_match(&self, text: &str) -> bool {
        self.find(text).is_some()
    }

    /// `matcher.matches()`: whole-input match.
    pub fn full_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let mut caps = vec![None; self.groups + 1];
        let m = Matcher { chars: &chars };
        m.node(&self.root, 0, &mut caps, &mut |p, _| p == chars.len())
    }

    /// First match as `(start, end)` char offsets.
    pub fn find(&self, text: &str) -> Option<(usize, usize)> {
        let chars: Vec<char> = text.chars().collect();
        let m = Matcher { chars: &chars };
        for start in 0..=chars.len() {
            let mut caps = vec![None; self.groups + 1];
            let mut end = None;
            if m.node(&self.root, start, &mut caps, &mut |p, _| {
                end = Some(p);
                true
            }) {
                return Some((start, end.unwrap()));
            }
        }
        None
    }

    /// `matcher.replaceAll(replacement)`: replaces every non-overlapping match in `text`,
    /// expanding `$0`, `$1`..`$99`, `\$`, and `\\` in `replacement`.
    pub fn replace_all(&self, text: &str, replacement: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        let rep_chars: Vec<char> = replacement.chars().collect();
        let m = Matcher { chars: &chars };
        let mut out = String::with_capacity(text.len());
        let mut pos = 0usize;
        let mut last_append = 0usize;
        while pos <= chars.len() {
            let mut caps = vec![None; self.groups + 1];
            let mut end = None;
            let mut final_caps = None;
            if m.node(&self.root, pos, &mut caps, &mut |p, c| {
                end = Some(p);
                final_caps = Some(c.clone());
                true
            }) {
                let match_end = end.unwrap();
                let mut g = final_caps.unwrap();
                g[0] = Some((pos, match_end));
                for &ch in &chars[last_append..pos] {
                    out.push(ch);
                }
                append_java_replacement(&mut out, &chars, &g, &rep_chars);
                last_append = match_end;
                if match_end == pos {
                    if pos < chars.len() {
                        out.push(chars[pos]);
                        last_append = pos + 1;
                    }
                    pos += 1;
                } else {
                    pos = match_end;
                }
            } else {
                pos += 1;
            }
        }
        for &ch in &chars[last_append..] {
            out.push(ch);
        }
        out
    }
}

fn append_java_replacement(
    out: &mut String,
    chars: &[char],
    caps: &[Option<(usize, usize)>],
    rep: &[char],
) {
    let mut i = 0;
    while i < rep.len() {
        match rep[i] {
            '\\' => {
                i += 1;
                if i < rep.len() {
                    out.push(rep[i]);
                    i += 1;
                }
            }
            '$' => {
                i += 1;
                if i < rep.len() && rep[i].is_ascii_digit() {
                    let mut idx = (rep[i] as u8 - b'0') as usize;
                    i += 1;
                    while i < rep.len() && rep[i].is_ascii_digit() {
                        let next = idx * 10 + (rep[i] as u8 - b'0') as usize;
                        if next < caps.len() {
                            idx = next;
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    if let Some(Some((s, e))) = caps.get(idx) {
                        for &ch in &chars[*s..*e] {
                            out.push(ch);
                        }
                    }
                } else {
                    out.push('$');
                }
            }
            ch => {
                out.push(ch);
                i += 1;
            }
        }
    }
}

type Caps = Vec<Option<(usize, usize)>>;

struct Matcher<'a> {
    chars: &'a [char],
}

fn eq_ci(a: char, b: char, fold: Fold) -> bool {
    match fold {
        Fold::Off => a == b,
        Fold::Ascii => a == b || (a.is_ascii() && b.is_ascii() && a.eq_ignore_ascii_case(&b)),
        Fold::Unicode => {
            a == b || a.to_lowercase().eq(b.to_lowercase()) || a.to_uppercase().eq(b.to_uppercase())
        }
    }
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

impl Matcher<'_> {
    fn node(
        &self,
        n: &Node,
        pos: usize,
        caps: &mut Caps,
        k: &mut dyn FnMut(usize, &mut Caps) -> bool,
    ) -> bool {
        let cs = self.chars;
        match n {
            Node::Empty => k(pos, caps),
            Node::Char(c, ci) => {
                if pos < cs.len() && (cs[pos] == *c || (ci.on() && eq_ci(cs[pos], *c, *ci))) {
                    k(pos + 1, caps)
                } else {
                    false
                }
            }
            Node::Any { dotall, unix_lines } => {
                if pos >= cs.len() {
                    return false;
                }
                let c = cs[pos];
                let line_term = if *unix_lines {
                    c == '\n'
                } else {
                    matches!(c, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}')
                };
                if *dotall || !line_term {
                    k(pos + 1, caps)
                } else {
                    false
                }
            }
            Node::Class(cls, ci) => {
                if pos < cs.len() && class_matches(cls, cs[pos], *ci) {
                    k(pos + 1, caps)
                } else {
                    false
                }
            }
            Node::LineStart { multiline } => {
                let ok = pos == 0
                    || (*multiline
                        && pos <= cs.len()
                        && matches!(
                            cs[pos - 1],
                            '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}'
                        )
                        && !(cs[pos - 1] == '\r' && pos < cs.len() && cs[pos] == '\n')
                        && pos != cs.len());
                if ok {
                    k(pos, caps)
                } else {
                    false
                }
            }
            Node::LineEnd { multiline } => {
                let n = cs.len();
                let is_term =
                    |c: char| matches!(c, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}');
                let ok = if pos == n {
                    true
                } else if *multiline {
                    is_term(cs[pos]) && !(cs[pos] == '\n' && pos > 0 && cs[pos - 1] == '\r')
                } else {
                    // Before a final line terminator.
                    (pos == n - 1 && is_term(cs[pos]))
                        || (pos == n - 2 && cs[pos] == '\r' && cs[pos + 1] == '\n')
                };
                if ok {
                    k(pos, caps)
                } else {
                    false
                }
            }
            Node::InputStart => pos == 0 && k(pos, caps),
            Node::InputEnd => pos == cs.len() && k(pos, caps),
            Node::InputEndZ => {
                let n = cs.len();
                let is_term =
                    |c: char| matches!(c, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}');
                let ok = pos == n
                    || (pos == n - 1 && is_term(cs[pos]))
                    || (pos + 2 == n && cs[pos] == '\r' && cs[pos + 1] == '\n');
                ok && k(pos, caps)
            }
            Node::WordB(u) | Node::NotWordB(u) => {
                let check = |c: char| {
                    if *u {
                        c.is_alphanumeric() || c == '_'
                    } else {
                        is_word(c)
                    }
                };
                let before = pos > 0 && check(cs[pos - 1]);
                let after = pos < cs.len() && check(cs[pos]);
                let at = before != after;
                if at == matches!(n, Node::WordB(_)) {
                    k(pos, caps)
                } else {
                    false
                }
            }
            Node::Concat(items) => self.seq(items, 0, pos, caps, k),
            Node::Alt(alts) => {
                for a in alts {
                    let saved = caps.clone();
                    if self.node(a, pos, caps, k) {
                        return true;
                    }
                    *caps = saved;
                }
                false
            }
            Node::NonCapture(inner) => self.node(inner, pos, caps, k),
            Node::Group(inner, idx) => {
                let idx = *idx;
                let old = caps[idx];
                let r = self.node(inner, pos, caps, &mut |e, caps: &mut Caps| {
                    let prev = caps[idx];
                    caps[idx] = Some((pos, e));
                    if k(e, caps) {
                        true
                    } else {
                        caps[idx] = prev;
                        false
                    }
                });
                if !r {
                    caps[idx] = old;
                }
                r
            }
            Node::Atomic(inner) => {
                let mut end = None;
                if self.node(inner, pos, caps, &mut |e, _| {
                    end = Some(e);
                    true
                }) {
                    k(end.unwrap(), caps)
                } else {
                    false
                }
            }
            Node::Repeat {
                node,
                min,
                max,
                kind,
            } => match kind {
                RepKind::Greedy => self.rep_greedy(node, *min, *max, 0, pos, caps, k),
                RepKind::Lazy => self.rep_lazy(node, *min, *max, 0, pos, caps, k),
                RepKind::Possessive => {
                    let mut cur = pos;
                    let mut count = 0;
                    while count < *max {
                        let mut end = None;
                        let ok = self.node(node, cur, caps, &mut |e, _| {
                            end = Some(e);
                            true
                        });
                        if !ok {
                            break;
                        }
                        let e = end.unwrap();
                        count += 1;
                        if e == cur {
                            break;
                        }
                        cur = e;
                    }
                    if count < *min {
                        return false;
                    }
                    k(cur, caps)
                }
            },
            Node::Backref(idx, ci) => {
                let Some(Some((s, e))) = caps.get(*idx).copied() else {
                    return false;
                };
                let len = e - s;
                if pos + len > cs.len() {
                    return false;
                }
                for i in 0..len {
                    let (a, b) = (cs[s + i], cs[pos + i]);
                    if !(a == b || (ci.on() && eq_ci(a, b, *ci))) {
                        return false;
                    }
                }
                k(pos + len, caps)
            }
            Node::Look {
                node,
                ahead,
                negate,
            } => {
                let matched = if *ahead {
                    let mut c2 = caps.clone();
                    let r = self.node(node, pos, &mut c2, &mut |_, _| true);
                    if r && !*negate {
                        *caps = c2;
                    }
                    r
                } else {
                    // Look-behind: try every start position ending exactly at `pos`.
                    let mut found = false;
                    for start in (0..=pos).rev() {
                        let mut c2 = caps.clone();
                        if self.node(node, start, &mut c2, &mut |e, _| e == pos) {
                            found = true;
                            break;
                        }
                    }
                    found
                };
                if matched != *negate {
                    k(pos, caps)
                } else {
                    false
                }
            }
        }
    }

    fn seq(
        &self,
        items: &[Node],
        i: usize,
        pos: usize,
        caps: &mut Caps,
        k: &mut dyn FnMut(usize, &mut Caps) -> bool,
    ) -> bool {
        if i == items.len() {
            return k(pos, caps);
        }
        self.node(&items[i], pos, caps, &mut |p, caps: &mut Caps| {
            self.seq(items, i + 1, p, caps, k)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn rep_greedy(
        &self,
        node: &Node,
        min: usize,
        max: usize,
        count: usize,
        pos: usize,
        caps: &mut Caps,
        k: &mut dyn FnMut(usize, &mut Caps) -> bool,
    ) -> bool {
        if count < max {
            let saved = caps.clone();
            let r = self.node(node, pos, caps, &mut |p, caps: &mut Caps| {
                if p == pos && count >= min {
                    // Empty iteration: stop looping.
                    return false;
                }
                self.rep_greedy(node, min, max, count + 1, p, caps, k)
            });
            if r {
                return true;
            }
            *caps = saved;
        }
        if count >= min {
            return k(pos, caps);
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn rep_lazy(
        &self,
        node: &Node,
        min: usize,
        max: usize,
        count: usize,
        pos: usize,
        caps: &mut Caps,
        k: &mut dyn FnMut(usize, &mut Caps) -> bool,
    ) -> bool {
        if count >= min && k(pos, caps) {
            return true;
        }
        if count < max {
            return self.node(node, pos, caps, &mut |p, caps: &mut Caps| {
                if p == pos && count >= min {
                    return false;
                }
                self.rep_lazy(node, min, max, count + 1, p, caps, k)
            });
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(p: &str, s: &str) -> bool {
        Regex::new(p).unwrap().is_match(s)
    }

    #[test]
    fn case_insensitive_is_ascii_only_without_u() {
        assert!(f("(?i)abc", "ABC"));
        assert!(!f("(?i)é", "É"));
        assert!(f("(?iu)é", "É"));
        assert!(f("(?i)(?u)é", "É"));
        assert!(!f("(?i)k", "\u{212A}"));
        assert!(f("(?iu)k", "\u{212A}"));
        assert!(!f("(?u)é", "É"));
    }

    #[test]
    fn java_mirrored_and_latin() {
        assert!(f("^\\p{javaMirrored}$", "("));
        assert!(!f("^\\p{javaMirrored}$", "a"));
        assert!(f("^\\p{IsLatin}$", "é"));
        assert!(!f("^\\p{IsLatin}$", "λ"));
        assert!(!f("^\\p{IsLatin}$", "1"));
        assert!(f("^\\p{IsLatin}$", "\u{AB66}"));
        assert!(f("^\\p{IsLatin}$", "\u{1DF00}"));
        assert!(!f("^\\p{IsLatin}$", "\u{A7D2}"));
        assert!(f("^\\p{javaMirrored}$", "\u{226D}"));
        assert!(f("^\\p{javaMirrored}$", "\u{27CB}"));
        assert!(f("^\\p{javaMirrored}$", "\u{1D6DB}"));
        assert!(Regex::new("\\p{Latin}").is_err());
        assert!(f("(?i)^\\p{javaLowerCase}$", "É"));
    }

    #[test]
    fn basics() {
        assert!(f("abc", "xxabcxx"));
        assert!(!f("^abc", "xabc"));
        assert!(f("abc$", "xabc"));
        assert!(f("a.c", "abc"));
        assert!(f("a+b*", "aaa"));
        assert!(f("^(foo|bar)baz$", "barbaz"));
        assert!(!f("^(foo|bar)baz$", "bazbaz"));
        assert!(f("x{2,3}", "axxb"));
        assert!(!f("x{2,3}", "axb"));
        assert!(f("^x{2}$", "xx"));
        assert!(f("//foo:.*_test", "//foo:bar_test"));
        assert!(f("\\.cc$", "a/b.cc"));
        assert!(f("\\bmanual\\b", "[manual, no-sandbox]"));
        assert!(!f("\\bmanual\\b", "[manualx]"));
    }

    #[test]
    fn classes() {
        assert!(f("^[a-c]+$", "abcabc"));
        assert!(!f("^[^a-c]+$", "abd"));
        assert!(f("^[a-z&&[^aeiou]]+$", "xyz"));
        assert!(!f("^[a-z&&[^aeiou]]+$", "xya"));
        assert!(f("^\\w+$", "ab_9"));
        assert!(f("^\\p{Alpha}+$", "abc"));
        assert!(f("[]a]", "]"));
        assert!(f("[\\d-]", "-"));
        assert!(f("^[a\\-z]+$", "a-z"));
    }

    #[test]
    fn groups_and_backrefs() {
        assert!(f("^(a+)\\1$", "aaaa"));
        assert!(!f("^(a+)\\1$", "aaa"));
        assert!(f("(?i)ABC", "xabcx"));
        assert!(f("(?i:a)b", "Ab"));
        assert!(!f("(?i:a)b", "AB"));
        assert!(f("foo(?=bar)", "foobar"));
        assert!(!f("foo(?!bar)", "foobar"));
        assert!(f("(?<=foo)bar", "foobar"));
        assert!(!f("(?<!foo)bar", "foobar"));
        assert!(f("^(?<x>ab)\\k<x>$", "abab"));
        assert!(f("^(?:ab)+$", "ababab"));
    }

    #[test]
    fn quantifiers() {
        assert!(f("^a*?b$", "aaab"));
        assert!(!f("^a*+a$", "aaa"));
        assert!(f("^(a|ab)(c|bcd)$", "abcd"));
        assert!(f("^(a*)*$", "aaaa"));
        assert!(f("^(a?)*b$", "aab"));
    }

    #[test]
    fn quoting_and_escapes() {
        assert!(f("\\Qa.b\\E", "a.b"));
        assert!(!f("\\Qa.b\\E", "axb"));
        assert!(f("\\x41\\u0042", "AB"));
        assert!(f("a\\tb", "a\tb"));
    }

    #[test]
    fn syntax_errors() {
        let e = Regex::new("(ab").unwrap_err();
        // `PatternSyntaxException.getMessage()` has no caret when the index is past the pattern end.
        assert_eq!(e.to_string(), "Unclosed group near index 3\n(ab");
        let e = Regex::new("*a").unwrap_err();
        assert_eq!(
            e.to_string(),
            "Dangling meta character '*' near index 0\n*a\n^"
        );
        let e = Regex::new("[a").unwrap_err();
        assert_eq!(e.description, "Unclosed character class");
        let e = Regex::new("a)").unwrap_err();
        assert_eq!(e.description, "Unmatched closing ')'");
        assert!(Regex::new("a{2,1}").is_err());
        assert!(Regex::new("\\p{Nope}").is_err());
        let e = Regex::new("a**").unwrap_err();
        assert_eq!(e.description, "Dangling meta character '*'");
        let e = Regex::new("\\E").unwrap_err();
        assert_eq!(e.description, "Illegal/unsupported escape sequence");
        assert!(Regex::new("[&&]").is_err());
        assert!(f("^[a-z&&]+$", "abc"));
        assert!(!f("^[a-z&&]+$", "123"));
    }

    #[test]
    fn multiline_and_dotall() {
        assert!(f("(?m)^b$", "a\nb\nc"));
        assert!(!f("^b$", "a\nb\nc"));
        assert!(f("(?s)a.b", "a\nb"));
        assert!(!f("a.b", "a\nb"));
        assert!(f("a$", "a\n"));
    }

    #[test]
    fn unicode_character_class_flag_switches_word_digit_and_boundary() {
        assert!(!Regex::new("\\w+").unwrap().full_match("café_1"));
        assert!(Regex::new("(?U)\\w+").unwrap().full_match("café_1"));
        assert!(!Regex::new("(?U)(?-U)\\w+").unwrap().full_match("café_1"));
        assert!(!Regex::new("\\d+").unwrap().full_match("٤٢"));
        assert!(Regex::new("(?U)\\d+").unwrap().full_match("٤٢"));
    }
}
