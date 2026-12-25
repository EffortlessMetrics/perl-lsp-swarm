//! Proof that a repeated group can split any text in only one way.
//!
//! Nested quantifiers backtrack catastrophically only when the same text can be
//! divided between the inner and the outer repetition in more than one way, as
//! in `(a+)+`. In `(?:\w+:)*` every repetition has to end with a `:` that `\w`
//! cannot match, so there is one division and matching stays linear.
//!
//! The check builds the position automaton of the repeated group, outer
//! repetition included, and requires that the next character always decides the
//! next step, also when two steps lead to the same position through different
//! repetitions (strong determinism). Character sets are over-approximated and
//! every construct that is not modelled ends the proof, so the only possible
//! error is to keep reporting a safe pattern.

use crate::syntax::event::{
    RegexEvent, RegexEventKind, RegexExtendedMode, RegexGroupKind, RegexQuantifier,
};

/// Larger groups are not analyzed. This also bounds the recursion depth.
const MAX_EVENTS: usize = 256;

/// Whether repeating the group in `events` with `outer` leaves one way to match
/// any text. `events` runs from the group's `GroupOpen` to its `GroupClose`.
pub(super) fn repetition_is_unambiguous(
    pattern: &str,
    events: &[RegexEvent],
    outer: RegexQuantifier,
) -> bool {
    if events.len() > MAX_EVENTS {
        return false;
    }
    let mut proof = Proof { pattern, events, next: 0, followers: Vec::new() };
    proof
        .item()
        .is_some_and(|group| proof.next == events.len() && proof.repeat(group, outer).is_some())
}

/// Over-approximated set of characters that one atom can match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CharSet {
    ascii: u128,
    /// Kinds of characters above ASCII, as `WORD`, `SPACE` and `OTHER` bits.
    non_ascii: u8,
}

/// Characters above ASCII that `\w` can match.
const WORD: u8 = 1;
/// Characters above ASCII that `\s`, `\h` and `\v` can match. None is in `WORD`.
const SPACE: u8 = 2;
const OTHER: u8 = 4;
const ALL: u8 = WORD | SPACE | OTHER;

impl CharSet {
    const EMPTY: Self = Self { ascii: 0, non_ascii: 0 };
    const ANY: Self = Self { ascii: u128::MAX, non_ascii: ALL };

    /// One literal character, in either case because `/i` may be in effect.
    fn literal(ch: char) -> Self {
        let mut set =
            Self::exact(ch.to_ascii_lowercase()).union(Self::exact(ch.to_ascii_uppercase()));
        // Under `/i` these also match the Kelvin sign and the long s.
        if matches!(ch, 'k' | 'K' | 's' | 'S') {
            set.non_ascii |= WORD;
        }
        set
    }

    fn exact(ch: char) -> Self {
        if ch.is_ascii() {
            Self { ascii: 1 << u32::from(ch), non_ascii: 0 }
        } else {
            Self { ascii: 0, non_ascii: ALL }
        }
    }

    fn ascii_matching(predicate: impl Fn(char) -> bool) -> Self {
        (0u8..128)
            .map(char::from)
            .filter(|ch| predicate(*ch))
            .fold(Self::EMPTY, |set, ch| set.union(Self::exact(ch)))
    }

    /// Everything outside `self`. `self` must list its ASCII members exactly.
    fn complement(self) -> Self {
        Self { ascii: !self.ascii, non_ascii: ALL }
    }

    fn union(self, other: Self) -> Self {
        Self { ascii: self.ascii | other.ascii, non_ascii: self.non_ascii | other.non_ascii }
    }

    fn overlaps(self, other: Self) -> bool {
        self.ascii & other.ascii != 0 || self.non_ascii & other.non_ascii != 0
    }

    /// The union, provided that no character is in both sets.
    fn disjoint_union(self, other: Self) -> Option<Self> {
        (!self.overlaps(other)).then(|| self.union(other))
    }
}

/// One analyzed part of the group.
struct Fragment {
    /// Characters that can start it.
    first: CharSet,
    /// Positions that can end it.
    last: Vec<usize>,
    nullable: bool,
}

impl Fragment {
    const fn empty() -> Self {
        Self { first: CharSet::EMPTY, last: Vec::new(), nullable: true }
    }
}

/// Every method returns `None` once uniqueness cannot be shown.
struct Proof<'a> {
    pattern: &'a str,
    events: &'a [RegexEvent],
    next: usize,
    /// For each position, the characters that already decide a next step.
    followers: Vec<CharSet>,
}

impl Proof<'_> {
    fn position(&mut self, set: CharSet) -> Fragment {
        self.followers.push(CharSet::EMPTY);
        Fragment { first: set, last: vec![self.followers.len() - 1], nullable: false }
    }

    /// Let every position in `from` be followed by `to`.
    fn link(&mut self, from: &[usize], to: CharSet) -> Option<()> {
        for position in from {
            let followers = self.followers.get_mut(*position)?;
            *followers = followers.disjoint_union(to)?;
        }
        Some(())
    }

    fn sequence(&mut self, left: Fragment, right: Fragment) -> Option<Fragment> {
        self.link(&left.last, right.first)?;
        let first =
            if left.nullable { left.first.disjoint_union(right.first)? } else { left.first };
        let mut last = right.last;
        if right.nullable {
            last.extend(left.last);
        }
        Some(Fragment { first, last, nullable: left.nullable && right.nullable })
    }

    fn alternative(left: Fragment, right: Fragment) -> Option<Fragment> {
        if left.nullable && right.nullable {
            return None;
        }
        let mut last = left.last;
        last.extend(right.last);
        Some(Fragment {
            first: left.first.disjoint_union(right.first)?,
            last,
            nullable: left.nullable || right.nullable,
        })
    }

    fn repeat(&mut self, body: Fragment, quantifier: RegexQuantifier) -> Option<Fragment> {
        if (quantifier.lower, quantifier.upper) == (1, Some(1)) {
            return Some(body);
        }
        if body.nullable || quantifier.upper == Some(0) {
            return None;
        }
        if quantifier.repeats_atom() {
            self.link(&body.last, body.first)?;
        }
        Some(Fragment { nullable: quantifier.lower == 0, ..body })
    }

    /// Alternatives up to the enclosing `GroupClose`, which is consumed.
    fn group_body(&mut self) -> Option<Fragment> {
        let mut finished: Option<Fragment> = None;
        let mut current = Fragment::empty();
        loop {
            match self.events.get(self.next)?.kind {
                kind @ (RegexEventKind::GroupClose(_) | RegexEventKind::Alternation) => {
                    self.next += 1;
                    let branch = std::mem::replace(&mut current, Fragment::empty());
                    let joined = match finished.take() {
                        Some(earlier) => Self::alternative(earlier, branch)?,
                        None => branch,
                    };
                    if matches!(kind, RegexEventKind::GroupClose(_)) {
                        return Some(joined);
                    }
                    finished = Some(joined);
                }
                RegexEventKind::Comment(_) | RegexEventKind::ModeChange => self.next += 1,
                _ => {
                    let item = self.item()?;
                    let item = self.quantified(item)?;
                    current = self.sequence(current, item)?;
                }
            }
        }
    }

    /// Apply the quantifier that follows `item`, if there is one.
    fn quantified(&mut self, item: Fragment) -> Option<Fragment> {
        while let Some(event) = self.events.get(self.next) {
            match event.kind {
                RegexEventKind::Comment(_) => self.next += 1,
                RegexEventKind::Quantifier(quantifier) => {
                    self.next += 1;
                    return self.repeat(item, quantifier);
                }
                _ => break,
            }
        }
        Some(item)
    }

    /// One atom or one whole group.
    fn item(&mut self) -> Option<Fragment> {
        let event = self.events.get(self.next)?;
        self.next += 1;
        let text = self.pattern.get(event.range.start..event.range.end)?;
        match event.kind {
            // `(*VERB)` is opened as a group too, but its text is not matched.
            RegexEventKind::GroupOpen(_) if text.starts_with("(*") => None,
            RegexEventKind::GroupOpen(
                RegexGroupKind::Lookahead
                | RegexGroupKind::NegativeLookahead
                | RegexGroupKind::Lookbehind
                | RegexGroupKind::NegativeLookbehind,
            ) => {
                self.skip_group()?;
                Some(Fragment::empty())
            }
            RegexEventKind::GroupOpen(RegexGroupKind::Special) => None,
            RegexEventKind::GroupOpen(_) => self.group_body(),
            RegexEventKind::Atom => match text {
                "^" | "$" => Some(Fragment::empty()),
                "." => Some(self.position(CharSet::ANY)),
                _ => {
                    let set = CharSet::literal(text.chars().next()?);
                    Some(self.position(set))
                }
            },
            RegexEventKind::Escape => match text.chars().nth(1)? {
                'b' | 'B' | 'A' | 'z' | 'Z' | 'G' | 'K' => Some(Fragment::empty()),
                ch => {
                    let set = escaped(ch)?.set();
                    Some(self.position(set))
                }
            },
            RegexEventKind::CharacterClass { closed: true } => {
                let set = class_set(text, event.mode.extended)?;
                Some(self.position(set))
            }
            RegexEventKind::UnicodeProperty { closed: true, .. } => {
                Some(self.position(CharSet::ANY))
            }
            _ => None,
        }
    }

    /// Skip a zero-width group, whose opener was just read.
    fn skip_group(&mut self) -> Option<()> {
        let mut depth = 1usize;
        while depth > 0 {
            match self.events.get(self.next)?.kind {
                RegexEventKind::GroupOpen(_) => depth += 1,
                RegexEventKind::GroupClose(_) => depth -= 1,
                _ => {}
            }
            self.next += 1;
        }
        Some(())
    }
}

/// What one escape or one bracketed-class member stands for.
#[derive(Clone, Copy)]
enum Member {
    Char(char),
    Set(CharSet),
}

impl Member {
    fn set(self) -> CharSet {
        match self {
            Self::Char(ch) => CharSet::literal(ch),
            Self::Set(set) => set,
        }
    }

    /// Exact ASCII members, without the case that `/i` might add.
    fn exact_set(self) -> CharSet {
        match self {
            Self::Char(ch) => CharSet::exact(ch),
            Self::Set(set) => set,
        }
    }
}

/// The meaning of `\ch`, or `None` for escapes that are not modelled, such as
/// `\1`, `\x41` and `\N{...}`.
fn escaped(ch: char) -> Option<Member> {
    let class = |non_ascii: u8, predicate: fn(char) -> bool| CharSet {
        non_ascii,
        ..CharSet::ascii_matching(predicate)
    };
    Some(match ch {
        'w' => Member::Set(class(WORD, |c| c.is_ascii_alphanumeric() || c == '_')),
        'd' => Member::Set(class(WORD, |c| c.is_ascii_digit())),
        's' => Member::Set(class(SPACE, |c| matches!(c, ' ' | '\t'..='\r'))),
        'h' => Member::Set(class(SPACE, |c| matches!(c, ' ' | '\t'))),
        'v' => Member::Set(class(SPACE, |c| matches!(c, '\n'..='\r'))),
        'W' | 'D' | 'S' | 'H' | 'V' => {
            Member::Set(escaped(ch.to_ascii_lowercase())?.set().complement())
        }
        'n' => Member::Char('\n'),
        't' => Member::Char('\t'),
        'r' => Member::Char('\r'),
        'f' => Member::Char('\u{c}'),
        'e' => Member::Char('\u{1b}'),
        'a' => Member::Char('\u{7}'),
        _ if ch.is_alphanumeric() => return None,
        _ => Member::Char(ch),
    })
}

/// The characters matched by a closed bracketed class, or `None` when it uses a
/// member that is not modelled.
fn class_set(text: &str, extended: RegexExtendedMode) -> Option<CharSet> {
    let body = text.strip_prefix('[')?.strip_suffix(']')?;
    let (negated, body) = match body.strip_prefix('^') {
        Some(rest) => (true, rest),
        None => (false, body),
    };
    // POSIX classes, and `/xx`, where blanks in the class are not members.
    if ["[:", "[=", "[."].iter().any(|posix| body.contains(posix))
        || matches!(extended, RegexExtendedMode::ExtraExtended)
    {
        return None;
    }

    let mut chars = body.chars().peekable();
    let mut set = CharSet::EMPTY;
    while let Some(member) = class_member(&mut chars) {
        let member = member?;
        let mut rest = chars.clone();
        if let (Member::Char(low), Some('-'), Some(high)) =
            (member, rest.next(), class_member(&mut rest))
        {
            let Member::Char(high) = high? else { return None };
            chars = rest;
            let range = CharSet::ascii_matching(|ch| (low..=high).contains(&ch));
            set = set.union(range);
            if !high.is_ascii() {
                set.non_ascii = ALL;
            }
            if !negated {
                let other_case = CharSet::ascii_matching(|ch| {
                    (low..=high).contains(&ch.to_ascii_lowercase())
                        || (low..=high).contains(&ch.to_ascii_uppercase())
                });
                set = set.union(other_case);
                if other_case.overlaps(CharSet::exact('k'))
                    || other_case.overlaps(CharSet::exact('s'))
                {
                    set.non_ascii |= WORD;
                }
            }
        } else {
            set = set.union(if negated { member.exact_set() } else { member.set() });
        }
    }
    Some(if negated { set.complement() } else { set })
}

/// The next class member: `None` at the end, `Some(None)` when not modelled.
fn class_member(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<Option<Member>> {
    let ch = chars.next()?;
    if ch != '\\' {
        return Some(Some(Member::Char(ch)));
    }
    Some(match chars.next() {
        // Inside a class `\b` is a backspace.
        Some('b') => Some(Member::Char('\u{8}')),
        Some(escape) => escaped(escape),
        None => None,
    })
}
