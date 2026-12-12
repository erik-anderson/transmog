//! Match UTF-8 streams in original coordinates. Chunk boundaries are not
//! search boundaries: both the literal prefix and regex states survive them.
use super::{AppError, Matcher, check_canceled, index::storage_error};
use regex_automata::{
    nfa::thompson::{NFA, State},
    util::primitives::StateID,
};
use std::{
    collections::{HashSet, VecDeque},
    ops::Range,
    sync::atomic::AtomicBool,
};
use unicode_normalization::char::{decompose_canonical, is_combining_mark};

pub(super) const CHUNK: usize = 64 * 1024;

// Up to four bytes per scalar. Do not emit a hit until its following
// snippet is available, even if the last scalar straddles the scan frontier.
const CONTEXT: usize = 80 * 4;
pub(super) struct Source<'a> {
    text: &'a str,
    base: usize,
    complete: bool,
}

impl<'a> Source<'a> {
    pub(super) fn text(text: &'a str) -> Self {
        Self::part(text, 0, true)
    }

    pub(super) fn part(text: &'a str, base: usize, complete: bool) -> Self {
        Self {
            text,
            base,
            complete,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.base + self.text.len()
    }

    fn frontier(&self) -> usize {
        if self.complete {
            self.len()
        } else {
            self.len().saturating_sub(CONTEXT + 4)
        }
    }

    pub(super) fn bytes(&self, range: Range<usize>) -> Result<&'a [u8], AppError> {
        let start = range
            .start
            .checked_sub(self.base)
            .ok_or_else(storage_error)?;
        self.text
            .as_bytes()
            .get(start..range.end.checked_sub(self.base).ok_or_else(storage_error)?)
            .ok_or_else(storage_error)
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Position {
    pub byte: usize,
    pub utf16: usize,
}

impl std::ops::Add for Position {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Self {
            byte: self.byte + other.byte,
            utf16: self.utf16 + other.utf16,
        }
    }
}
impl std::ops::Sub for Position {
    type Output = Self;
    fn sub(self, other: Self) -> Self {
        Self {
            byte: self.byte - other.byte,
            utf16: self.utf16 - other.utf16,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Span {
    pub start: Position,
    pub end: Position,
}

type Emit<'a> = dyn FnMut(Span) -> Result<(), AppError> + 'a;

struct Output<'a> {
    record: Option<&'a mut Emit<'a>>,
    found: bool,
}

impl Output<'_> {
    fn push(&mut self, hit: Span) -> Result<(), AppError> {
        self.found = true;
        if let Some(emit) = self.record.as_mut() {
            emit(hit)?;
        }
        Ok(())
    }
    fn done(&self) -> bool {
        self.found && self.record.is_none()
    }
}

// Retain a scalar of context on each side for word, line and text
// assertions. Independent reads for snippets never disturb this window.
#[derive(Default)]
struct Window<'a> {
    base: usize,
    bytes: &'a [u8],
}

impl<'a> Window<'a> {
    fn load(
        &mut self,
        input: &'a Source<'_>,
        at: usize,
        canceled: &AtomicBool,
    ) -> Result<(), AppError> {
        if self.bytes.is_empty()
            || at.saturating_sub(4) < self.base
            || at.saturating_add(4).min(input.len()) > self.base + self.bytes.len()
        {
            check_canceled(canceled)?;
            self.base = at.saturating_sub(4);
            self.bytes = input.bytes(self.base..input.len().min(at.saturating_add(CHUNK + 4)))?;
        }
        Ok(())
    }

    fn character(&self, at: usize) -> char {
        let bytes = &self.bytes[at - self.base..];
        let length = match bytes[0] {
            0..=127 => return char::from(bytes[0]),
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            _ => 4,
        };
        std::str::from_utf8(&bytes[..length])
            .expect("validated Unicode")
            .chars()
            .next()
            .expect("one scalar")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Exact,
    Ascii,
    Unicode,
}

pub(super) struct Literal {
    pattern: Vec<char>,
    prefix: Vec<usize>,
    case: Case,
    ignore_diacritics: bool,
    contextual: bool,
}

impl Literal {
    pub(super) fn new(pattern: &str, case_sensitive: bool, ignore_diacritics: bool) -> Self {
        let contextual = !case_sensitive && pattern.contains(['ς', 'σ']);
        let pattern = pattern.chars().collect::<Vec<_>>();
        // KMP needs memory proportional to the query, even for an arbitrarily
        // long partial match split across many decoded chunks.
        let mut prefix = vec![0; pattern.len()];
        for i in 1..pattern.len() {
            let mut n = prefix[i - 1];
            while n > 0 && pattern[i] != pattern[n] {
                n = prefix[n - 1];
            }
            if pattern[i] == pattern[n] {
                n += 1;
            }
            prefix[i] = n;
        }
        Self {
            pattern,
            prefix,
            case: if case_sensitive {
                Case::Exact
            } else {
                Case::Unicode
            },
            ignore_diacritics,
            contextual,
        }
    }

    // A fixed repetition can create tens of thousands of simultaneous
    // starts in the VM. A single literal path, including uniform ASCII
    // pairs, needs only prefix matching. Leave assertions, mixed case,
    // Unicode alternatives and empty matches to the regex engine.
    fn path(nfa: &NFA, mut state: StateID) -> Option<Self> {
        let mut bytes = Vec::new();
        let mut case = None;
        for _ in 0..nfa.states().len() {
            let (byte, next, rule) = match nfa.state(state) {
                State::ByteRange { trans } if trans.start == trans.end => {
                    (trans.start, trans.next, Case::Exact)
                }
                State::Sparse(trans) => {
                    let [upper, lower] = trans.transitions.as_ref() else {
                        return None;
                    };
                    if upper.start != upper.end
                        || lower.start != lower.end
                        || !upper.start.is_ascii_uppercase()
                        || upper.start.to_ascii_lowercase() != lower.start
                        || upper.next != lower.next
                    {
                        return None;
                    }
                    (lower.start, lower.next, Case::Ascii)
                }
                State::Match { .. } if !bytes.is_empty() => {
                    let text = std::str::from_utf8(&bytes).ok()?;
                    let mut literal = Self::new(text, true, false);
                    literal.case = case.unwrap_or(Case::Exact);
                    return Some(literal);
                }
                _ => return None,
            };
            if byte.is_ascii_alphabetic() && *case.get_or_insert(rule) != rule {
                return None;
            }
            bytes.push(byte);
            state = next;
        }
        None
    }

    pub(super) fn from_regex(nfa: &NFA) -> Option<Matcher> {
        // Only specialize small sets of independent literal branches.
        // Avoid expanding nested alternatives or large dictionaries.
        let start = nfa.start_anchored();
        let starts: &[StateID] = match nfa.state(start) {
            State::BinaryUnion { alt1, alt2 } => &[*alt1, *alt2],
            State::Union { alternates } if (2..=8).contains(&alternates.len()) => alternates,
            _ => return Self::path(nfa, start).map(Matcher::Text),
        };
        let mut budget = nfa.states().len().saturating_mul(2);
        let mut literals = Vec::new();
        for &state in starts {
            let literal = Self::path(nfa, state)?;
            budget = budget.checked_sub(literal.pattern.len())?;
            literals.push(literal);
        }
        Some(Matcher::Alternatives(literals))
    }

    fn token(&self, token: char, starts: &mut VecDeque<Position>, span: Span) -> Option<Span> {
        while !starts.is_empty() && self.pattern[starts.len()] != token {
            let keep = self.prefix[starts.len() - 1];
            starts.drain(..starts.len() - keep);
        }
        if self.pattern[starts.len()] != token {
            return None;
        }
        starts.push_back(span.start);
        if starts.len() == self.pattern.len() {
            let start = starts[0];
            starts.clear();
            Some(Span {
                start,
                end: span.end,
            })
        } else {
            None
        }
    }

    fn find(
        &self,
        state: &mut LiteralState,
        input: &Source<'_>,
        canceled: &AtomicBool,
        output: &mut Output<'_>,
    ) -> Result<(), AppError> {
        let mut window = Window::default();
        let LiteralState {
            mut pos,
            mut starts,
            mut pending,
            mut prior_cased,
            mut look_from,
        } = std::mem::take(state);
        let mut lookahead = Window::default();
        let mut parts = Vec::new();
        'scan: while pos.byte < input.frontier() && !output.done() {
            window.load(input, pos.byte, canceled)?;
            let ch = window.character(pos.byte);
            let start = pos;
            pos.byte += ch.len_utf8();
            pos.utf16 += ch.len_utf16();
            let span = Span { start, end: pos };
            if ch.is_ascii() && !self.contextual {
                if let Some(hit) = pending.take() {
                    output.push(hit)?;
                }
                let token = if self.case == Case::Exact {
                    ch
                } else {
                    ch.to_ascii_lowercase()
                };
                pending = self.token(token, &mut starts, span);
                continue;
            }
            parts.clear();
            decompose(ch, self.ignore_diacritics, &mut parts);
            if parts.is_empty() {
                if let Some(hit) = &mut pending {
                    hit.end = pos;
                }
                continue;
            }
            for (i, &part) in parts.iter().enumerate() {
                let final_sigma = if self.contextual && part == 'Σ' && prior_cased {
                    let Some(next) = next_cased(
                        input,
                        &mut lookahead,
                        pos.byte.max(look_from),
                        &parts[i + 1..],
                        self.ignore_diacritics,
                        canceled,
                    )?
                    else {
                        // A word can span arbitrarily many chunks of ignorable
                        // characters. Resume looking at the first unseen scalar.
                        look_from = input.len();
                        pos = start;
                        break 'scan;
                    };
                    !next
                } else {
                    false
                };
                if self.contextual
                    && let Some(cased) = cased(part)
                {
                    prior_cased = cased;
                }
                let mut consume = |token| -> Result<(), AppError> {
                    if let Some(hit) = pending.take() {
                        output.push(hit)?;
                    }
                    pending = self.token(token, &mut starts, span);
                    Ok(())
                };
                if self.case == Case::Exact {
                    consume(part)?;
                } else if self.case == Case::Ascii {
                    consume(part.to_ascii_lowercase())?;
                } else if final_sigma {
                    consume('ς')?;
                } else {
                    part.to_lowercase().try_for_each(consume)?;
                }
            }
        }
        if input.complete
            && let Some(hit) = pending.take()
        {
            output.push(hit)?;
        }
        *state = LiteralState {
            pos,
            starts,
            pending,
            prior_cased,
            look_from,
        };
        Ok(())
    }
}

#[derive(Default)]
struct LiteralState {
    pos: Position,
    starts: VecDeque<Position>,
    pending: Option<Span>,
    prior_cased: bool,
    look_from: usize,
}

#[derive(Default)]
struct AlternativeState {
    pos: Position,
    prefixes: Vec<usize>,
    pending: VecDeque<(Position, Option<(usize, Position)>)>,
}

// Run literal alternatives together. A higher priority branch can finish
// later at the same start, so defer each decision for at most the length
// of the longest branch. Retain overlaps until the winner is known.
fn alternatives(
    literals: &[Literal],
    state: &mut AlternativeState,
    input: &Source<'_>,
    canceled: &AtomicBool,
    output: &mut Output<'_>,
) -> Result<(), AppError> {
    let width = literals
        .iter()
        .map(|literal| literal.pattern.len())
        .max()
        .expect("alternatives");
    let AlternativeState {
        mut pos,
        mut prefixes,
        mut pending,
    } = std::mem::take(state);
    prefixes.resize(literals.len(), 0);
    let mut window = Window::default();
    while pos.byte < input.frontier() || input.complete && !pending.is_empty() {
        if pos.byte < input.frontier() {
            window.load(input, pos.byte, canceled)?;
            let ch = window.character(pos.byte);
            pending.push_back((pos, None));
            pos.byte += ch.len_utf8();
            pos.utf16 += ch.len_utf16();
            for (priority, (literal, prefix)) in literals.iter().zip(&mut prefixes).enumerate() {
                let token = if literal.case == Case::Ascii {
                    ch.to_ascii_lowercase()
                } else {
                    ch
                };
                while *prefix > 0 && literal.pattern[*prefix] != token {
                    *prefix = literal.prefix[*prefix - 1];
                }
                if literal.pattern[*prefix] == token {
                    *prefix += 1;
                }
                if *prefix == literal.pattern.len() {
                    if output.record.is_none() {
                        output.found = true;
                        return Ok(());
                    }
                    if let Some(start) = pending.len().checked_sub(*prefix) {
                        let best = &mut pending[start].1;
                        if best.is_none_or(|(old, _)| priority < old) {
                            *best = Some((priority, pos));
                        }
                    }
                    *prefix = literal.prefix[*prefix - 1];
                }
            }
            if pending.len() < width {
                continue;
            }
        }
        if let Some((start, Some((_, end)))) = pending.pop_front() {
            check_canceled(canceled)?;
            output.push(Span { start, end })?;
            while pending
                .front()
                .is_some_and(|(position, _)| position.byte < end.byte)
            {
                pending.pop_front();
            }
        }
    }
    *state = AlternativeState {
        pos,
        prefixes,
        pending,
    };
    Ok(())
}

fn decompose(ch: char, strip: bool, output: &mut Vec<char>) {
    if strip {
        decompose_canonical(ch, |p| {
            if !is_combining_mark(p) {
                output.push(p);
            }
        });
    } else {
        output.push(ch);
    }
}

// Unicode lowercase has one locale-independent contextual rule, final
// sigma. Ignore arbitrarily long intervening sequences across I/O windows.
fn cased(ch: char) -> Option<bool> {
    if ch.is_ascii_alphabetic() {
        return Some(true);
    }
    // Use exactly the Unicode release and case properties of str::to_lowercase.
    // An ignorable scalar preserves the preceding context in both probes.
    if format!("{ch}Σ").to_lowercase().ends_with('ς') {
        Some(true)
    } else if format!("A{ch}Σ").to_lowercase().ends_with('ς') {
        None
    } else {
        Some(false)
    }
}

fn next_cased<'a>(
    input: &'a Source<'_>,
    window: &mut Window<'a>,
    mut at: usize,
    rest: &[char],
    strip: bool,
    canceled: &AtomicBool,
) -> Result<Option<bool>, AppError> {
    if let Some(value) = rest.iter().copied().find_map(cased) {
        return Ok(Some(value));
    }
    let mut parts = Vec::new();
    while at < input.len() {
        window.load(input, at, canceled)?;
        let ch = window.character(at);
        at += ch.len_utf8();
        parts.clear();
        decompose(ch, strip, &mut parts);
        if let Some(value) = parts.iter().copied().find_map(cased) {
            return Ok(Some(value));
        }
    }
    Ok(input.complete.then_some(false))
}

pub(super) struct Cursor<'a>(CursorState<'a>);

enum CursorState<'a> {
    Text(&'a Literal, LiteralState),
    Alternatives(&'a [Literal], AlternativeState),
    Regex(&'a regex::Regex, &'a NFA, Option<Box<RegexScan<'a>>>),
}

impl Matcher {
    pub(super) fn cursor(&self) -> Cursor<'_> {
        Cursor(match self {
            Self::Text(literal) => CursorState::Text(literal, LiteralState::default()),
            Self::Alternatives(literals) => {
                CursorState::Alternatives(literals, AlternativeState::default())
            }
            Self::Regex { fast, nfa } => CursorState::Regex(fast, nfa, None),
        })
    }

    pub(super) fn contains(
        &self,
        input: &Source<'_>,
        canceled: &AtomicBool,
    ) -> Result<bool, AppError> {
        self.cursor().contains(input, canceled)
    }
}

impl Cursor<'_> {
    // Retain the context before the earliest unresolved start, including
    // a greedy candidate that may need to rewind to an earlier position.
    pub(super) fn retain_from(&self) -> usize {
        let earliest = match &self.0 {
            CursorState::Text(_, state) => state
                .pending
                .map(|hit| hit.start)
                .or_else(|| state.starts.front().copied())
                .unwrap_or(state.pos),
            CursorState::Alternatives(_, state) => {
                state.pending.front().map_or(state.pos, |item| item.0)
            }
            CursorState::Regex(_, _, None) => Position::default(),
            CursorState::Regex(_, _, Some(state)) => state
                .active
                .iter()
                .map(|item| item.1)
                .chain(state.candidate.map(|hit| hit.start))
                .min_by_key(|p| p.byte)
                .unwrap_or(state.pos),
        };
        earliest.byte.saturating_sub(CONTEXT)
    }

    pub(super) fn find(
        &mut self,
        input: &Source<'_>,
        canceled: &AtomicBool,
        mut emit: impl FnMut(&Source<'_>, Span) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        let mut record = |span| emit(input, span);
        self.scan(
            input,
            canceled,
            &mut Output {
                record: Some(&mut record),
                found: false,
            },
        )
    }

    pub(super) fn contains(
        &mut self,
        input: &Source<'_>,
        canceled: &AtomicBool,
    ) -> Result<bool, AppError> {
        let mut output = Output {
            record: None,
            found: false,
        };
        self.scan(input, canceled, &mut output)?;
        Ok(output.found)
    }

    fn scan(
        &mut self,
        input: &Source<'_>,
        canceled: &AtomicBool,
        output: &mut Output<'_>,
    ) -> Result<(), AppError> {
        check_canceled(canceled)?;
        match &mut self.0 {
            CursorState::Text(literal, state) => literal.find(state, input, canceled, output),
            CursorState::Alternatives(literals, state) => {
                alternatives(literals, state, input, canceled, output)
            }
            CursorState::Regex(fast, _, None)
                if input.complete
                    && (input.len() <= 1024 || output.record.is_none() && input.len() <= CHUNK) =>
            {
                let text = input.text;
                if output.record.is_none() {
                    output.found = fast.is_match(text);
                    return Ok(());
                }
                let mut pos = Position::default();
                for hit in fast.find_iter(text) {
                    check_canceled(canceled)?;
                    let start = Position {
                        byte: hit.start(),
                        utf16: pos.utf16 + text[pos.byte..hit.start()].encode_utf16().count(),
                    };
                    pos = Position {
                        byte: hit.end(),
                        utf16: start.utf16 + hit.as_str().encode_utf16().count(),
                    };
                    output.push(Span { start, end: pos })?;
                }
                Ok(())
            }
            CursorState::Regex(_, nfa, state) => state
                .get_or_insert_with(|| Box::new(RegexScan::new(nfa)))
                .find(input, canceled, output),
        }
    }
}

// The contiguous regex API cannot continue an unbounded match across input
// slices. Walk the same ordered Thompson states over successive chunks, retaining
// each state's highest-priority start. No capture groups are needed.
struct RegexScan<'a> {
    nfa: &'a NFA,
    active: Vec<(StateID, Position)>,
    next: Vec<(StateID, Position)>,
    stack: Vec<StateID>,
    seen: Vec<usize>,
    generation: usize,
    steps: usize,
    pos: Position,
    candidate: Option<Span>,
    previous_end: Option<Position>,
    dead: DeadEnds,
}

// Once an ordered alternative accepts, all remaining threads have higher
// priority. If they all die, their suffixes cannot match from those states,
// even with a different start. Remember those dead ends across rewinds.
// Reserve separate budgets for nearby and distant checkpoints. A long
// failed suffix must not crowd out the next few bytes after every hit.
#[derive(Default)]
struct DeadEnds {
    near: Checkpoints<8>,
    distant: Checkpoints<CHUNK>,
}

#[derive(Default)]
struct Checkpoints<const MIN_STRIDE: usize> {
    confirmed: HashSet<(usize, StateID)>,
    pending: Vec<(usize, StateID)>,
    first_block: usize,
    stride: usize,
}

impl<const MIN_STRIDE: usize> Checkpoints<MIN_STRIDE> {
    // A counted repeat can keep thousands of states alive at every byte.
    // Missing a cache entry costs work only. It never rejects a search or hit.
    const CAPACITY: usize = CHUNK * 2;

    fn aligned(&self, at: usize) -> bool {
        at.is_multiple_of(self.stride.max(MIN_STRIDE))
    }

    fn contains(&self, at: usize, state: StateID) -> bool {
        self.aligned(at) && self.confirmed.contains(&(at, state))
    }

    fn record(&mut self, at: usize, state: StateID) {
        if !self.aligned(at) {
            return;
        }
        // Different phases of a counted loop can reach the same offset
        // in different states. Thin uniformly to make room for later phases.
        if self.pending.len() + self.confirmed.len() == Self::CAPACITY
            && let Some(stride) = self.stride.max(MIN_STRIDE).checked_mul(2)
        {
            self.stride = stride;
            self.pending
                .retain(|(offset, _)| offset.is_multiple_of(stride));
            self.confirmed
                .retain(|(offset, _)| offset.is_multiple_of(stride));
        }
        if self.pending.len() + self.confirmed.len() < Self::CAPACITY && self.aligned(at) {
            self.pending.push((at, state));
        }
    }

    fn commit(&mut self, end: usize) {
        if end / CHUNK > self.first_block {
            self.first_block = end / CHUNK;
            self.confirmed.retain(|(offset, _)| *offset > end);
        }
        self.confirmed.extend(self.pending.drain(..));
    }
}

impl DeadEnds {
    fn skip(&mut self, at: usize, state: StateID, candidate: Option<Span>, sample: bool) -> bool {
        if self.near.contains(at, state) || self.distant.contains(at, state) {
            return true;
        }
        if let Some(hit) = candidate
            && sample
        {
            if at - hit.end.byte <= CHUNK {
                self.near.record(at, state);
            } else {
                self.distant.record(at, state);
            }
        }
        false
    }

    fn commit(&mut self, end: usize) {
        self.near.commit(end);
        self.distant.commit(end);
    }
}

impl<'a> RegexScan<'a> {
    fn new(nfa: &'a NFA) -> Self {
        Self {
            nfa,
            active: vec![],
            next: vec![],
            stack: vec![],
            seen: vec![0; nfa.states().len()],
            generation: 0,
            steps: 0,
            pos: Position::default(),
            candidate: None,
            previous_end: None,
            dead: DeadEnds::default(),
        }
    }

    // Return true on the first accepting thread. Higher-priority threads
    // already added to 'next' can still extend or supersede that match.
    fn step(
        &mut self,
        state: StateID,
        start: Position,
        bytes: &[u8],
        at: usize,
        canceled: &AtomicBool,
    ) -> Result<bool, AppError> {
        self.stack.clear();
        self.stack.push(state);
        while let Some(id) = self.stack.pop() {
            // Count work, since a wide expression may visit thousands of
            // states for one byte before advancing the input cursor.
            self.steps = self.steps.wrapping_add(1);
            if self.steps.is_multiple_of(4096) {
                check_canceled(canceled)?;
            }
            if self.seen[id.as_usize()] == self.generation {
                continue;
            }
            self.seen[id.as_usize()] = self.generation;
            let next = match self.nfa.state(id) {
                State::Match { .. } => return Ok(true),
                State::Fail => continue,
                State::Look { look, next } => {
                    if self.nfa.look_matcher().matches(*look, bytes, at) {
                        self.stack.push(*next);
                    }
                    continue;
                }
                State::Union { alternates } => {
                    self.stack.extend(alternates.iter().rev().copied());
                    continue;
                }
                State::BinaryUnion { alt1, alt2 } => {
                    self.stack.extend([*alt2, *alt1]);
                    continue;
                }
                State::Capture { next, .. } => {
                    self.stack.push(*next);
                    continue;
                }
                State::ByteRange { trans } => trans.matches(bytes, at).then_some(trans.next),
                State::Sparse(trans) => trans.matches(bytes, at),
                State::Dense(trans) => trans.matches(bytes, at),
            };
            if let Some(next) = next {
                self.next.push((next, start));
            }
        }
        Ok(false)
    }

    fn find(
        &mut self,
        input: &Source<'_>,
        canceled: &AtomicBool,
        output: &mut Output<'_>,
    ) -> Result<(), AppError> {
        let mut window = Window::default();
        let mut pos = self.pos;
        let mut candidate = self.candidate;
        let mut previous_end = self.previous_end;
        let mut dead = std::mem::take(&mut self.dead);
        while input.complete || pos.byte < input.frontier() {
            if pos.byte.is_multiple_of(4096) {
                check_canceled(canceled)?;
            }
            window.load(input, pos.byte, canceled)?;
            let at = pos.byte - window.base;
            let byte = window.bytes.get(at).copied();
            let boundary = byte.is_none_or(|b| b & 0xc0 != 0x80);
            if candidate.is_none() && boundary {
                self.active.push((self.nfa.start_anchored(), pos));
            }
            self.generation += 1;
            let stride = self.active.len().next_power_of_two().clamp(8, CHUNK);
            let sample = pos.byte.is_multiple_of(stride);
            for i in 0..self.active.len() {
                let (state, start) = self.active[i];
                if dead.skip(pos.byte, state, candidate, sample) {
                    continue;
                }
                if self.step(state, start, window.bytes, at, canceled)? {
                    if output.record.is_none() {
                        output.found = true;
                        return Ok(());
                    }
                    // A higher-priority path succeeded. Its states are not dead.
                    dead.near.pending.clear();
                    dead.distant.pending.clear();
                    candidate = Some(Span { start, end: pos });
                    break;
                }
            }
            self.active.clear();
            std::mem::swap(&mut self.active, &mut self.next);
            if self.active.is_empty()
                && let Some(hit) = candidate.take()
            {
                dead.commit(hit.end.byte);
                pos = hit.end;
                if hit.start != hit.end || Some(hit.end) != previous_end {
                    output.push(hit)?;
                    previous_end = Some(pos);
                }
                if hit.start == hit.end {
                    if pos.byte == input.len() {
                        break;
                    }
                    window.load(input, pos.byte, canceled)?;
                    let ch = window.character(pos.byte);
                    pos.byte += ch.len_utf8();
                    pos.utf16 += ch.len_utf16();
                }
                continue;
            }
            let Some(byte) = byte else {
                break;
            };
            if boundary {
                pos.utf16 += if byte >= 0xf0 { 2 } else { 1 };
            }
            pos.byte += 1;
        }
        self.pos = pos;
        self.candidate = candidate;
        self.previous_end = previous_end;
        self.dead = dead;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wide_fallback_cache_exhaustion_only_disables_skipping() {
        let mut dead = DeadEnds::default();
        let hit = Some(Span {
            start: Position::default(),
            end: Position::default(),
        });
        for offset in (8..=512).step_by(8) {
            for id in 0..4096 {
                assert!(!dead.skip(offset, StateID::must(id), hit, true));
            }
        }
        dead.commit(0);
        assert!(dead.near.confirmed.len() <= Checkpoints::<8>::CAPACITY);
        assert!(!dead.skip(8, StateID::must(0), None, true));
        assert!(dead.skip(512, StateID::must(0), None, true));
    }

    #[test]
    fn distant_checkpoints_cannot_starve_nearby_phases_on_a_338_mib_body() {
        let mut dead = DeadEnds::default();
        let hit = Some(Span {
            start: Position::default(),
            end: Position::default(),
        });
        for phase in 0..64 {
            let state = StateID::must(phase);
            for offset in (CHUNK * 2..338 * 1024 * 1024).step_by(CHUNK) {
                assert!(!dead.skip(offset, state, hit, true));
            }
            assert!(!dead.skip(8, state, hit, true));
            dead.commit(0);
        }
        for phase in 0..64 {
            assert!(dead.skip(8, StateID::must(phase), None, true));
        }
        assert!(dead.distant.confirmed.len() <= Checkpoints::<CHUNK>::CAPACITY);
    }

    #[test]
    fn counted_loop_phases_share_the_checkpoint_budget() {
        let value = "a".repeat(CHUNK * 3);
        let nfa = NFA::new("(?:a{32})*Z|a").unwrap();
        let mut engine = RegexScan::new(&nfa);
        let mut count = 0;
        engine
            .find(
                &Source::text(&value),
                &AtomicBool::new(false),
                &mut Output {
                    record: Some(&mut |_| {
                        count += 1;
                        Ok(())
                    }),
                    found: false,
                },
            )
            .unwrap();
        assert_eq!(count, value.len());
        assert!(engine.generation < 128 * value.len());
    }

    #[test]
    fn greedy_fallback_reuses_failed_suffixes() {
        let value = "a".repeat(CHUNK * 4);
        let nfa = NFA::new(".*Z|a").unwrap();
        let mut engine = RegexScan::new(&nfa);
        let mut count = 0;
        engine
            .find(
                &Source::text(&value),
                &AtomicBool::new(false),
                &mut Output {
                    record: Some(&mut |span| {
                        assert_eq!(span.start.byte, count);
                        count += 1;
                        Ok(())
                    }),
                    found: false,
                },
            )
            .unwrap();
        assert_eq!(count, value.len());
        assert!(engine.generation < 16 * value.len());
    }
}
