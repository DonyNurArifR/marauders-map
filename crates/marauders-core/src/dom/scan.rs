//! Attribute counting ahead of the tokenizer (PLAN 4.5 step 8). Owner: rust-extract.
//!
//! html5ever compares each new attribute name with every earlier one of the same
//! tag, so a tag with many attributes costs quadratic time inside the tokenizer,
//! before any tree callback runs. [`Scanner`] follows the tokenizer states of
//! html5ever 0.40.1 and counts attribute starts, on start and end tags, so the
//! bytes are refused before the tokenizer sees them.
//!
//! html5ever also interns tag and attribute names longer than seven bytes in one
//! process-wide table with a fixed hash and 4096 chained buckets, so names chosen
//! to collide cost quadratic time. The scanner limits how many distinct ones a
//! document has. It never limits the length of a tag, a name or a value.
//!
//! The scanner does not guess what the tree builder decides. It stops after a
//! start tag that can change the tokenizer state, and before a CDATA opener, and
//! the caller reads the answer from the parser itself.

#[cfg(test)]
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::hash::{BuildHasher, RandomState};

/// The tokenizer state between two tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Data,
    /// RCDATA and RAWTEXT, which end at the same place.
    Rawtext,
    Script,
    Plaintext,
}

/// Why the scanner stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
    /// A start tag that may switch the state ends just before `upto`. The caller
    /// parses up to there and calls [`Scanner::set_mode`].
    StartTag {
        upto: usize,
    },
    /// `<![CDATA[` begins at `upto`. The caller parses up to there and calls
    /// [`Scanner::cdata`].
    Cdata {
        upto: usize,
    },
    End,
}

/// More attributes than allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refused {
    TagAttributes,
    TotalAttributes,
    LongNames,
}

/// Longest name that `string_cache` keeps inline, outside its table.
const INLINE_NAME_BYTES: usize = 7;

/// Start tags after which the tree builder can leave the data state.
const SWITCHING: [&[u8]; 10] = [
    b"iframe",
    b"noembed",
    b"noframes",
    b"noscript",
    b"plaintext",
    b"script",
    b"style",
    b"textarea",
    b"title",
    b"xmp",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagState {
    Name,
    BeforeAttr,
    AttrName,
    AfterAttrName,
    BeforeValue,
    Quoted(u8),
    Unquoted,
    AfterQuoted,
    SelfClosing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Script {
    Data,
    EscapeStart,
    EscapeStartDash,
    /// `double`: inside a nested `<script` of an escaped section.
    Escaped {
        double: bool,
        dashes: u8,
    },
}

pub(super) struct Scanner<'a> {
    bytes: &'a [u8],
    pos: usize,
    mode: Mode,
    /// Name of the last switching start tag: the only end tag that leaves raw text.
    raw_name: &'static [u8],
    max_tag_attrs: usize,
    max_total_attrs: usize,
    total_attrs: usize,
    max_long_names: usize,
    /// Keyed hashes of the distinct interned names. A 64-bit collision only
    /// makes the count one short.
    long_names: HashSet<u64>,
    hasher: RandomState,
    /// The current name as html5ever interns it.
    name: Vec<u8>,
    /// The interned names themselves, when recording.
    #[cfg(test)]
    pub(super) names: BTreeSet<Vec<u8>>,
    /// `(is_end_tag, attribute starts)` of every complete tag, when recording.
    #[cfg(test)]
    pub(super) tags: Option<Vec<(bool, usize)>>,
}

fn is_space(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\x0C' | b'\r' | b' ')
}

fn ends_name(b: u8) -> bool {
    is_space(b) || b == b'/' || b == b'>'
}

impl<'a> Scanner<'a> {
    pub(super) fn new(
        body: &'a str,
        max_tag_attrs: usize,
        max_total_attrs: usize,
        max_long_names: usize,
    ) -> Self {
        Self {
            bytes: body.as_bytes(),
            pos: 0,
            mode: Mode::Data,
            raw_name: b"",
            max_tag_attrs,
            max_total_attrs,
            total_attrs: 0,
            max_long_names,
            long_names: HashSet::new(),
            hasher: RandomState::new(),
            name: Vec::new(),
            #[cfg(test)]
            names: BTreeSet::new(),
            #[cfg(test)]
            tags: None,
        }
    }

    pub(super) fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    /// The answer to [`Stop::Cdata`]: in foreign content this is a CDATA section,
    /// elsewhere a bogus comment.
    pub(super) fn cdata(&mut self, foreign: bool) {
        if foreign {
            self.skip_past(b"]]>");
        } else {
            self.skip_past(b">");
        }
    }

    pub(super) fn next_stop(&mut self) -> Result<Stop, Refused> {
        loop {
            let found = match self.mode {
                Mode::Data => self.data()?,
                Mode::Rawtext => self.rawtext()?,
                Mode::Script => self.script()?,
                Mode::Plaintext => {
                    self.pos = self.bytes.len();
                    None
                }
            };
            if let Some(stop) = found {
                return Ok(stop);
            }
            if self.pos >= self.bytes.len() {
                return Ok(Stop::End);
            }
        }
    }

    fn at(&self, i: usize) -> Option<u8> {
        self.bytes.get(i).copied()
    }

    fn rest(&self) -> &'a [u8] {
        self.bytes.get(self.pos..).unwrap_or_default()
    }

    /// Moves to the next `<`. Returns false at the end of input.
    fn seek_lt(&mut self) -> bool {
        let found = self.rest().iter().position(|&b| b == b'<');
        self.pos = found.map_or(self.bytes.len(), |i| self.pos + i);
        found.is_some()
    }

    fn skip_past(&mut self, end: &[u8]) {
        match self.rest().windows(end.len()).position(|w| w == end) {
            Some(i) => self.pos += i + end.len(),
            None => self.pos = self.bytes.len(),
        }
    }

    fn data(&mut self) -> Result<Option<Stop>, Refused> {
        if !self.seek_lt() {
            return Ok(None);
        }
        let open = self.pos;
        match self.at(open + 1) {
            Some(b'!') => return Ok(self.markup_declaration(open)),
            Some(b'?') => {
                self.pos = open + 1;
                self.skip_past(b">");
            }
            Some(b'/') => match self.at(open + 2) {
                Some(b) if b.is_ascii_alphabetic() => {
                    self.pos = open + 2;
                    self.tag(true)?;
                }
                // `</>` and bogus comments both end at the first `>`.
                Some(_) => {
                    self.pos = open + 2;
                    self.skip_past(b">");
                }
                None => self.pos = self.bytes.len(),
            },
            Some(b) if b.is_ascii_alphabetic() => {
                self.pos = open + 1;
                if let Some(name) = self.tag(false)? {
                    self.raw_name = name;
                    return Ok(Some(Stop::StartTag { upto: self.pos }));
                }
            }
            _ => self.pos = open + 1,
        }
        Ok(None)
    }

    fn markup_declaration(&mut self, open: usize) -> Option<Stop> {
        self.pos = open + 2;
        if self.rest().starts_with(b"--") {
            self.pos += 2;
            if self.rest().starts_with(b">") {
                self.pos += 1;
            } else if self.rest().starts_with(b"->") {
                self.pos += 2;
            } else {
                self.comment_end();
            }
        } else if self.rest().starts_with(b"[CDATA[") {
            self.pos += 7;
            return Some(Stop::Cdata { upto: open });
        } else {
            // A doctype ends at the first `>` in every state, quoted ids
            // included, and so does a bogus comment.
            self.skip_past(b">");
        }
        None
    }

    fn comment_end(&mut self) {
        let rest = self.rest();
        let end = (0..rest.len()).find_map(|i| {
            let tail = rest.get(i..)?;
            if tail.starts_with(b"-->") {
                Some(i + 3)
            } else if tail.starts_with(b"--!>") {
                Some(i + 4)
            } else {
                None
            }
        });
        self.pos = end.map_or(self.bytes.len(), |n| self.pos + n);
    }

    /// Scans one tag from the first letter of its name, through its `>`. Returns
    /// the name of a complete start tag that may switch the tokenizer state.
    /// Counts the tag or attribute name at `from..to`, in the form html5ever
    /// interns: ASCII lowercase, with NUL replaced by U+FFFD.
    fn intern(&mut self, from: usize, to: usize) -> Result<(), Refused> {
        let raw = self.bytes.get(from..to).unwrap_or_default();
        // A NUL grows to three bytes, so it can push a short name over.
        let nuls = raw.iter().fold(0, |n, &b| n + usize::from(b == 0));
        if raw.len() + 2 * nuls <= INLINE_NAME_BYTES {
            return Ok(());
        }
        self.name.clear();
        for &b in raw {
            if b == 0 {
                self.name.extend_from_slice("\u{fffd}".as_bytes());
            } else {
                self.name.push(b.to_ascii_lowercase());
            }
        }
        #[cfg(test)]
        if self.tags.is_some() {
            self.names.insert(self.name.clone());
        }
        // The set stays at most one over the limit.
        if self.long_names.insert(self.hasher.hash_one(&self.name))
            && self.long_names.len() > self.max_long_names
        {
            return Err(Refused::LongNames);
        }
        Ok(())
    }

    // One arm per transition, as the tokenizer states are written.
    #[allow(clippy::match_same_arms)]
    fn tag(&mut self, is_end: bool) -> Result<Option<&'static [u8]>, Refused> {
        let name_start = self.pos;
        let mut name_end = None;
        let mut state = TagState::Name;
        let mut attrs = 0usize;
        let mut attr_start = name_start;
        while let Some(b) = self.at(self.pos) {
            let i = self.pos;
            self.pos += 1;
            let mut new_attr = false;
            // A name is interned once its end is seen.
            if state == TagState::Name && ends_name(b) {
                self.intern(name_start, i)?;
            } else if state == TagState::AttrName && (ends_name(b) || b == b'=') {
                self.intern(attr_start, i)?;
            }
            state = match state {
                TagState::Name if ends_name(b) => {
                    name_end = Some(i);
                    match b {
                        b'/' => TagState::SelfClosing,
                        b'>' => return Ok(self.emit(is_end, attrs, name_start, name_end)),
                        _ => TagState::BeforeAttr,
                    }
                }
                TagState::Name => TagState::Name,
                TagState::Quoted(q) if b == q => TagState::AfterQuoted,
                TagState::Quoted(q) => TagState::Quoted(q),
                _ if b == b'>' => return Ok(self.emit(is_end, attrs, name_start, name_end)),
                TagState::BeforeValue if is_space(b) => TagState::BeforeValue,
                TagState::BeforeValue if b == b'"' || b == b'\'' => TagState::Quoted(b),
                TagState::BeforeValue => TagState::Unquoted,
                TagState::Unquoted if is_space(b) => TagState::BeforeAttr,
                TagState::Unquoted => TagState::Unquoted,
                TagState::AttrName | TagState::AfterAttrName if b == b'=' => TagState::BeforeValue,
                TagState::AttrName | TagState::AfterAttrName if is_space(b) => {
                    TagState::AfterAttrName
                }
                _ if b == b'/' => TagState::SelfClosing,
                TagState::AttrName => TagState::AttrName,
                _ if is_space(b) => TagState::BeforeAttr,
                TagState::BeforeAttr
                | TagState::AfterAttrName
                | TagState::AfterQuoted
                | TagState::SelfClosing => {
                    new_attr = true;
                    TagState::AttrName
                }
            };
            if new_attr {
                attr_start = i;
                attrs += 1;
                self.total_attrs += 1;
                if attrs > self.max_tag_attrs {
                    return Err(Refused::TagAttributes);
                }
                if self.total_attrs > self.max_total_attrs {
                    return Err(Refused::TotalAttributes);
                }
            }
        }
        Ok(None)
    }

    #[cfg_attr(not(test), allow(clippy::unused_self, unused_variables))]
    fn emit(
        &mut self,
        is_end: bool,
        attrs: usize,
        name_start: usize,
        name_end: Option<usize>,
    ) -> Option<&'static [u8]> {
        #[cfg(test)]
        if let Some(tags) = &mut self.tags {
            tags.push((is_end, attrs));
        }
        if is_end {
            return None;
        }
        let name = self.bytes.get(name_start..name_end?)?;
        SWITCHING.into_iter().find(|s| s.eq_ignore_ascii_case(name))
    }

    /// Whether `</name` plus a delimiter starts at `open`.
    fn closes_raw(&self, open: usize) -> bool {
        let name_end = open + 2 + self.raw_name.len();
        self.at(open + 1) == Some(b'/')
            && self
                .bytes
                .get(open + 2..name_end)
                .is_some_and(|n| n.eq_ignore_ascii_case(self.raw_name))
            && self.at(name_end).is_some_and(ends_name)
    }

    /// Scans the end tag that leaves raw text.
    fn close_raw(&mut self, open: usize) -> Result<(), Refused> {
        self.pos = open + 2;
        self.mode = Mode::Data;
        self.tag(true)?;
        Ok(())
    }

    fn rawtext(&mut self) -> Result<Option<Stop>, Refused> {
        while self.seek_lt() {
            if self.closes_raw(self.pos) {
                self.close_raw(self.pos)?;
                break;
            }
            self.pos += 1;
        }
        Ok(None)
    }

    /// The script data states, with the escaped and double escaped ones.
    #[allow(clippy::match_same_arms)]
    fn script(&mut self) -> Result<Option<Stop>, Refused> {
        let mut state = Script::Data;
        while let Some(b) = self.at(self.pos) {
            let i = self.pos;
            self.pos += 1;
            state = match (state, b) {
                (Script::Data, b'<') => {
                    if self.closes_raw(i) {
                        self.close_raw(i)?;
                        break;
                    }
                    if self.at(i + 1) == Some(b'!') {
                        self.pos = i + 2;
                        Script::EscapeStart
                    } else {
                        Script::Data
                    }
                }
                (Script::Data, _) => Script::Data,
                (Script::EscapeStart, b'-') => Script::EscapeStartDash,
                (Script::EscapeStartDash, b'-') => Script::Escaped {
                    double: false,
                    dashes: 2,
                },
                (Script::EscapeStart | Script::EscapeStartDash, _) => {
                    self.pos = i;
                    Script::Data
                }
                (Script::Escaped { double, dashes }, b'-') => Script::Escaped {
                    double,
                    dashes: dashes.saturating_add(1).min(2),
                },
                (Script::Escaped { dashes: 2, .. }, b'>') => Script::Data,
                (Script::Escaped { double: false, .. }, b'<') => {
                    if self.closes_raw(i) {
                        self.close_raw(i)?;
                        break;
                    }
                    Script::Escaped {
                        double: self.script_word(i + 1),
                        dashes: 0,
                    }
                }
                (Script::Escaped { double: true, .. }, b'<') => {
                    let leaves = self.at(i + 1) == Some(b'/') && self.script_word(i + 2);
                    Script::Escaped {
                        double: !leaves,
                        dashes: 0,
                    }
                }
                (Script::Escaped { double, .. }, _) => Script::Escaped { double, dashes: 0 },
            };
        }
        Ok(None)
    }

    /// Whether the word `script` and a delimiter start at `from`. The position
    /// moves past the letters and the delimiter that the states consume.
    fn script_word(&mut self, from: usize) -> bool {
        let letters = self
            .bytes
            .get(from..)
            .unwrap_or_default()
            .iter()
            .take_while(|b| b.is_ascii_alphabetic())
            .count();
        if letters == 0 {
            return false;
        }
        let end = from + letters;
        if !self.at(end).is_some_and(ends_name) {
            self.pos = end;
            return false;
        }
        self.pos = end + 1;
        self.bytes
            .get(from..end)
            .is_some_and(|w| w.eq_ignore_ascii_case(b"script"))
    }
}
