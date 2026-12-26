//! Pure-Rust, encoder-only, flat-arena BPE token counter for `cl100k_base` and
//! `o200k_base`.
//!
//! Vocabularies are embedded as zstd-compressed compact binary blobs
//! (`assets/tiktoken/*.ktk.zst`: 4-byte LE token count followed by
//! `[len: u8, bytes...]` for rank `0..count`) and decoded on demand into a
//! contiguous byte arena plus a packed 8-byte-per-slot open-addressing hash
//! table. Pre-tokenization uses zero-allocation Unicode 16.0.0 scanners that
//! match OpenAI's `cl100k_base` and `o200k_base` regexes exactly without
//! `fancy-regex` or per-thread regex clones.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::io::Read;
use unicode_general_category::{get_general_category, GeneralCategory};

const CL100K_ZST: &[u8] = include_bytes!("../assets/tiktoken/cl100k.ktk.zst");
const O200K_ZST: &[u8] = include_bytes!("../assets/tiktoken/o200k.ktk.zst");

const CL100K_TABLE_CAP: usize = 262_144; // 100,256 tokens -> 38.2% load factor (2.0 MiB)
const O200K_TABLE_CAP: usize = 524_288; // 199,998 tokens -> 38.1% load factor (4.0 MiB)
const CL100K_RAW_LEN: usize = 744_090;
const O200K_RAW_LEN: usize = 1_597_672;

const RANK_NONE: u32 = u32::MAX;
const SMALL_PIECE_LIMIT: usize = 128;

/// Packed 8-byte open-addressing hash slot:
/// - bits `0..24`: byte offset inside `arena` (max 16 MiB)
/// - bits `24..48`: BPE merge rank (max 16M tokens)
/// - bits `48..56`: token length in bytes (max 255)
/// - bits `56..64`: 8-bit non-zero hash tag (`0` denotes an empty slot)
#[derive(Clone, Copy)]
#[repr(transparent)]
struct Slot(u64);

impl Slot {
    const EMPTY: Self = Self(0);

    #[inline(always)]
    fn new(offset: usize, rank: u32, len: u8, tag: u8) -> Self {
        debug_assert!(offset < (1 << 24));
        debug_assert!(rank < (1 << 24));
        debug_assert!(tag != 0);
        Self((offset as u64) | ((rank as u64) << 24) | ((len as u64) << 48) | ((tag as u64) << 56))
    }

    #[inline(always)]
    fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline(always)]
    fn offset(self) -> usize {
        (self.0 & 0x00ff_ffff) as usize
    }

    #[inline(always)]
    fn rank(self) -> u32 {
        ((self.0 >> 24) & 0x00ff_ffff) as u32
    }

    #[inline(always)]
    fn len(self) -> usize {
        ((self.0 >> 48) & 0xff) as usize
    }

    #[inline(always)]
    fn tag(self) -> u8 {
        (self.0 >> 56) as u8
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SplitKind {
    Cl100k,
    O200k,
}

pub struct BpeCounter {
    arena: Box<[u8]>,
    slots: Box<[Slot]>,
    mask: usize,
    split: SplitKind,
}

impl BpeCounter {
    pub fn cl100k() -> Self {
        Self::from_zst(
            CL100K_ZST,
            CL100K_RAW_LEN,
            CL100K_TABLE_CAP,
            SplitKind::Cl100k,
        )
    }

    pub fn o200k() -> Self {
        Self::from_zst(O200K_ZST, O200K_RAW_LEN, O200K_TABLE_CAP, SplitKind::O200k)
    }

    fn from_zst(zst: &[u8], raw_cap: usize, table_cap: usize, split: SplitKind) -> Self {
        debug_assert!(table_cap.is_power_of_two());
        let mut raw = Vec::with_capacity(raw_cap);
        {
            let mut decoder =
                ruzstd::decoding::StreamingDecoder::new(zst).expect("valid embedded zstd vocab");
            decoder
                .read_to_end(&mut raw)
                .expect("decompress embedded zstd vocab");
        }
        assert!(raw.len() >= 4, "truncated vocab header");
        let count = u32::from_le_bytes(raw[0..4].try_into().unwrap());
        let arena = raw.into_boxed_slice();
        let mut slots = vec![Slot::EMPTY; table_cap].into_boxed_slice();
        let mask = table_cap - 1;

        let mut pos = 4usize;
        for rank in 0..count {
            let tok_len = arena[pos];
            pos += 1;
            let end = pos + tok_len as usize;
            let tok = &arena[pos..end];
            let h = hash_bytes(tok);
            let tag = hash_tag(h);
            let mut idx = (h as usize) & mask;
            while !slots[idx].is_empty() {
                idx = (idx + 1) & mask;
            }
            slots[idx] = Slot::new(pos, rank, tok_len, tag);
            pos = end;
        }
        debug_assert_eq!(pos, arena.len());

        Self {
            arena,
            slots,
            mask,
            split,
        }
    }

    #[inline(always)]
    fn lookup(&self, piece: &[u8]) -> u32 {
        let len = piece.len();
        if len > u8::MAX as usize {
            return RANK_NONE;
        }
        let h = hash_bytes(piece);
        let tag = hash_tag(h);
        let mut idx = (h as usize) & self.mask;
        loop {
            // SAFETY: `idx` is masked with `self.mask = self.slots.len() - 1`.
            let slot = self.slots[idx];
            if slot.is_empty() {
                return RANK_NONE;
            }
            if slot.tag() == tag && slot.len() == len {
                let off = slot.offset();
                if &self.arena[off..off + len] == piece {
                    return slot.rank();
                }
            }
            idx = (idx + 1) & self.mask;
        }
    }

    pub fn count_ordinary(&self, text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        let bytes = text.as_bytes();
        let mut total = 0usize;
        let mut pos = 0usize;
        match self.split {
            SplitKind::Cl100k => {
                while pos < bytes.len() {
                    let end = next_cl100k_piece(text, pos);
                    debug_assert!(end > pos);
                    total += self.count_piece(&bytes[pos..end]);
                    pos = end;
                }
            }
            SplitKind::O200k => {
                while pos < bytes.len() {
                    let end = next_o200k_piece(text, pos);
                    debug_assert!(end > pos);
                    total += self.count_piece(&bytes[pos..end]);
                    pos = end;
                }
            }
        }
        total
    }

    #[inline]
    fn count_piece(&self, piece: &[u8]) -> usize {
        let len = piece.len();
        if len <= 1 {
            return len;
        }
        if self.lookup(piece) != RANK_NONE {
            return 1;
        }
        if len < SMALL_PIECE_LIMIT {
            self.count_piece_small(piece)
        } else {
            self.count_piece_large(piece)
        }
    }

    /// Stack-allocated O(m*n) BPE merge for pieces < 128 bytes (zero heap alloc).
    fn count_piece_small(&self, piece: &[u8]) -> usize {
        let len = piece.len();
        let mut parts = [(0u16, RANK_NONE); SMALL_PIECE_LIMIT + 1];
        let mut n = len + 1;
        let mut min_rank = RANK_NONE;
        let mut min_idx = 0usize;

        for i in 0..len - 1 {
            let r = self.lookup(&piece[i..i + 2]);
            parts[i] = (i as u16, r);
            if r < min_rank {
                min_rank = r;
                min_idx = i;
            }
        }
        parts[len - 1] = ((len - 1) as u16, RANK_NONE);
        parts[len] = (len as u16, RANK_NONE);

        while min_rank != RANK_NONE {
            let i = min_idx;
            if i > 0 {
                let start = parts[i - 1].0 as usize;
                let end = parts[i + 2].0 as usize;
                parts[i - 1].1 = self.lookup(&piece[start..end]);
            }
            if i + 3 < n {
                let start = parts[i].0 as usize;
                let end = parts[i + 3].0 as usize;
                parts[i].1 = self.lookup(&piece[start..end]);
            } else {
                parts[i].1 = RANK_NONE;
            }
            parts.copy_within(i + 2..n, i + 1);
            n -= 1;

            min_rank = RANK_NONE;
            min_idx = 0;
            for (k, &(_, r)) in parts[..n - 2].iter().enumerate() {
                if r < min_rank {
                    min_rank = r;
                    min_idx = k;
                }
            }
        }
        n - 1
    }

    /// O(n log n) heap-based BPE merge for long pieces (>= 128 bytes), matching
    /// tiktoken's `_byte_pair_merge_large` tie-breaking (lowest rank, then
    /// leftmost start offset).
    fn count_piece_large(&self, piece: &[u8]) -> usize {
        #[derive(Eq, PartialEq, Clone, Copy)]
        struct Merge {
            start: usize,
            rank: u32,
        }
        impl Ord for Merge {
            #[inline]
            fn cmp(&self, other: &Self) -> Ordering {
                other
                    .rank
                    .cmp(&self.rank)
                    .then_with(|| other.start.cmp(&self.start))
            }
        }
        impl PartialOrd for Merge {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        struct State {
            prev: usize,
            end: usize,
            next_end: usize,
            next_rank: u32,
        }

        let len = piece.len();
        let mut state = Vec::with_capacity(len);
        state.push(State {
            prev: usize::MAX,
            end: 1,
            next_end: 2,
            next_rank: RANK_NONE,
        });
        let mut heap = BinaryHeap::with_capacity(len);
        for i in 0..len - 1 {
            let rank = self.lookup(&piece[i..i + 2]);
            if rank != RANK_NONE {
                heap.push(Merge { start: i, rank });
                state[i].next_rank = rank;
            }
            state.push(State {
                prev: i,
                end: i + 2,
                next_end: i + 3,
                next_rank: RANK_NONE,
            });
        }

        let mut merges = 0usize;
        while let Some(left) = heap.pop() {
            if left.rank == RANK_NONE {
                break;
            }
            if left.rank != state[left.start].next_rank {
                continue;
            }
            merges += 1;

            let left_start = left.start;
            let right_start = state[left_start].end;
            let right_end = state[left_start].next_end;
            let right_next_end = state[right_start].next_end;

            state[left_start].end = right_end;
            state[left_start].next_end = right_next_end;
            state[left_start].next_rank = RANK_NONE;
            if right_next_end <= len {
                let rank = self.lookup(&piece[left_start..right_next_end]);
                if rank != RANK_NONE {
                    heap.push(Merge {
                        start: left_start,
                        rank,
                    });
                    state[left_start].next_rank = rank;
                }
            }

            if right_end < len {
                state[right_end].prev = left_start;
            }

            if left_start > 0 {
                let prev_start = state[left_start].prev;
                state[prev_start].next_end = right_end;
                state[prev_start].next_rank = RANK_NONE;
                if right_end <= len {
                    let rank = self.lookup(&piece[prev_start..right_end]);
                    if rank != RANK_NONE {
                        heap.push(Merge {
                            start: prev_start,
                            rank,
                        });
                        state[prev_start].next_rank = rank;
                    }
                }
            }

            state[right_start].next_rank = RANK_NONE;
        }
        len - merges
    }
}

#[inline(always)]
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h
}

#[inline(always)]
fn hash_tag(h: u64) -> u8 {
    let t = ((h >> 56) ^ (h >> 48)) as u8;
    if t == 0 {
        1
    } else {
        t
    }
}

// ----- Unicode 16.0.0 character classification -------------------------------------------

#[inline(always)]
fn next_char_at(text: &str, pos: usize) -> Option<(char, usize)> {
    let bytes = text.as_bytes();
    let &b = bytes.get(pos)?;
    if b < 0x80 {
        return Some((b as char, 1));
    }
    let c = text[pos..].chars().next()?;
    Some((c, c.len_utf8()))
}

#[inline(always)]
fn is_letter(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphabetic();
    }
    matches!(
        get_general_category(c),
        GeneralCategory::UppercaseLetter
            | GeneralCategory::LowercaseLetter
            | GeneralCategory::TitlecaseLetter
            | GeneralCategory::ModifierLetter
            | GeneralCategory::OtherLetter
    )
}

#[inline(always)]
fn is_number(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_digit();
    }
    matches!(
        get_general_category(c),
        GeneralCategory::DecimalNumber
            | GeneralCategory::LetterNumber
            | GeneralCategory::OtherNumber
    )
}

/// Exact Unicode 16.0.0 `White_Space` (matching `regex-syntax` `\s`).
#[inline(always)]
fn is_whitespace(c: char) -> bool {
    if c.is_ascii() {
        return matches!(c, ' ' | '\t'..='\r');
    }
    matches!(
        c,
        '\u{0085}' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}' | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

#[inline(always)]
fn is_punct(c: char) -> bool {
    !is_whitespace(c) && !is_letter(c) && !is_number(c)
}

#[inline(always)]
fn is_o200k_prefix(c: char) -> bool {
    c != '\r' && c != '\n' && !is_letter(c) && !is_number(c)
}

/// `[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]`
#[inline(always)]
fn is_o200k_upper_or_shared(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_uppercase();
    }
    matches!(
        get_general_category(c),
        GeneralCategory::UppercaseLetter
            | GeneralCategory::TitlecaseLetter
            | GeneralCategory::ModifierLetter
            | GeneralCategory::OtherLetter
            | GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

/// `[\p{Ll}\p{Lm}\p{Lo}\p{M}]`
#[inline(always)]
fn is_o200k_lower_or_shared(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_lowercase();
    }
    matches!(
        get_general_category(c),
        GeneralCategory::LowercaseLetter
            | GeneralCategory::ModifierLetter
            | GeneralCategory::OtherLetter
            | GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

/// Matches `'(?i:[sdmt]|ll|ve|re)` (cl100k) and `(?i:'s|'t|'re|'ve|'m|'ll|'d)` (o200k),
/// including Unicode simple case-folding of `s` -> `ſ` (`U+017F`).
#[inline(always)]
fn match_contraction(text: &str, pos: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(pos) != Some(&b'\'') {
        return None;
    }
    let (c1, len1) = next_char_at(text, pos + 1)?;
    match c1 {
        's' | 'S' | '\u{017F}' | 'd' | 'D' | 'm' | 'M' | 't' | 'T' => Some(pos + 1 + len1),
        'l' | 'L' => match bytes.get(pos + 2) {
            Some(b'l' | b'L') => Some(pos + 3),
            _ => None,
        },
        'v' | 'V' | 'r' | 'R' => match bytes.get(pos + 2) {
            Some(b'e' | b'E') => Some(pos + 3),
            _ => None,
        },
        _ => None,
    }
}

// ----- cl100k_base pre-tokenizer ---------------------------------------------------------
//
// Pattern:
//   '(?i:[sdmt]|ll|ve|re)
//   |[^\r\n\p{L}\p{N}]?+\p{L}++
//   |\p{N}{1,3}+
//   | ?[^\s\p{L}\p{N}]++[\r\n]*+
//   |\s++$
//   |\s*[\r\n]
//   |\s+(?!\S)
//   |\s

fn next_cl100k_piece(text: &str, pos: usize) -> usize {
    let bytes = text.as_bytes();
    let len = bytes.len();

    // Branch 1: '(?i:[sdmt]|ll|ve|re)
    if bytes[pos] == b'\'' {
        if let Some(end) = match_contraction(text, pos) {
            return end;
        }
    }

    let (c0, len0) = next_char_at(text, pos).unwrap();

    // Branch 2: [^\r\n\p{L}\p{N}]?+\p{L}++
    if is_letter(c0) {
        let mut end = pos + len0;
        while let Some((c, clen)) = next_char_at(text, end) {
            if !is_letter(c) {
                break;
            }
            end += clen;
        }
        return end;
    }
    if c0 != '\r' && c0 != '\n' && !is_number(c0) {
        if let Some((c1, len1)) = next_char_at(text, pos + len0) {
            if is_letter(c1) {
                let mut end = pos + len0 + len1;
                while let Some((c, clen)) = next_char_at(text, end) {
                    if !is_letter(c) {
                        break;
                    }
                    end += clen;
                }
                return end;
            }
        }
    }

    // Branch 3: \p{N}{1,3}+
    if is_number(c0) {
        let mut end = pos + len0;
        for _ in 0..2 {
            let Some((c, clen)) = next_char_at(text, end) else {
                break;
            };
            if !is_number(c) {
                break;
            }
            end += clen;
        }
        return end;
    }

    // Branch 4: ` ?[^\s\p{L}\p{N}]++[\r\n]*+`
    let punct_start = if c0 == ' ' {
        next_char_at(text, pos + 1)
            .filter(|&(c1, _)| is_punct(c1))
            .map(|(_, len1)| pos + 1 + len1)
    } else if is_punct(c0) {
        Some(pos + len0)
    } else {
        None
    };
    if let Some(mut end) = punct_start {
        while let Some((c, clen)) = next_char_at(text, end) {
            if !is_punct(c) {
                break;
            }
            end += clen;
        }
        while end < len && matches!(bytes[end], b'\r' | b'\n') {
            end += 1;
        }
        return end;
    }

    // Branches 5..8: whitespace runs (\s++$ | \s*[\r\n] | \s+(?!\S) | \s)
    debug_assert!(is_whitespace(c0));
    let mut ws_end = pos;
    let mut prev_ws_start = pos;
    let mut last_nl_end = 0usize;
    while let Some((c, clen)) = next_char_at(text, ws_end) {
        if !is_whitespace(c) {
            break;
        }
        prev_ws_start = ws_end;
        ws_end += clen;
        if c == '\r' || c == '\n' {
            last_nl_end = ws_end;
        }
    }
    // Branch 5: \s++$
    if ws_end == len {
        return ws_end;
    }
    // Branch 6: \s*[\r\n]
    if last_nl_end > 0 {
        return last_nl_end;
    }
    // Branch 7: \s+(?!\S)
    if prev_ws_start > pos {
        return prev_ws_start;
    }
    // Branch 8: \s
    pos + len0
}

// ----- o200k_base pre-tokenizer ----------------------------------------------------------
//
// Pattern:
//   [^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]*[\p{Ll}\p{Lm}\p{Lo}\p{M}]+(?i:'s|'t|'re|'ve|'m|'ll|'d)?
//   |[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]+[\p{Ll}\p{Lm}\p{Lo}\p{M}]*(?i:'s|'t|'re|'ve|'m|'ll|'d)?
//   |\p{N}{1,3}
//   | ?[^\s\p{L}\p{N}]+[\r\n/]*
//   |\s*[\r\n]+
//   |\s+(?!\S)
//   |\s+

/// Greedy match of `U* L+` starting at `start` (exact backtracking semantics).
fn match_o200k_u_star_l_plus(text: &str, start: usize) -> Option<usize> {
    let mut cur = start;
    let mut last_in_l_end = 0usize;
    while let Some((c, clen)) = next_char_at(text, cur) {
        if !is_o200k_upper_or_shared(c) {
            break;
        }
        cur += clen;
        if is_o200k_lower_or_shared(c) {
            last_in_l_end = cur;
        }
    }
    if let Some((c, clen)) = next_char_at(text, cur) {
        if is_o200k_lower_or_shared(c) {
            let mut end = cur + clen;
            while let Some((c2, clen2)) = next_char_at(text, end) {
                if !is_o200k_lower_or_shared(c2) {
                    break;
                }
                end += clen2;
            }
            return Some(end);
        }
    }
    (last_in_l_end > 0).then_some(last_in_l_end)
}

/// Greedy match of `U+ L*` starting at `start`.
fn match_o200k_u_plus_l_star(text: &str, start: usize) -> Option<usize> {
    let (c0, len0) = next_char_at(text, start)?;
    if !is_o200k_upper_or_shared(c0) {
        return None;
    }
    let mut cur = start + len0;
    while let Some((c, clen)) = next_char_at(text, cur) {
        if !is_o200k_upper_or_shared(c) {
            break;
        }
        cur += clen;
    }
    while let Some((c, clen)) = next_char_at(text, cur) {
        if !is_o200k_lower_or_shared(c) {
            break;
        }
        cur += clen;
    }
    Some(cur)
}

fn next_o200k_piece(text: &str, pos: usize) -> usize {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let (c0, len0) = next_char_at(text, pos).unwrap();
    let prefix = is_o200k_prefix(c0);

    // Branch 1: P? U* L+ contraction?
    let b1 = if prefix {
        match_o200k_u_star_l_plus(text, pos + len0).or_else(|| match_o200k_u_star_l_plus(text, pos))
    } else {
        match_o200k_u_star_l_plus(text, pos)
    };
    if let Some(end) = b1 {
        return match_contraction(text, end).unwrap_or(end);
    }

    // Branch 2: P? U+ L* contraction?
    let b2 = if prefix {
        match_o200k_u_plus_l_star(text, pos + len0).or_else(|| match_o200k_u_plus_l_star(text, pos))
    } else {
        match_o200k_u_plus_l_star(text, pos)
    };
    if let Some(end) = b2 {
        return match_contraction(text, end).unwrap_or(end);
    }

    // Branch 3: \p{N}{1,3}
    if is_number(c0) {
        let mut end = pos + len0;
        for _ in 0..2 {
            let Some((c, clen)) = next_char_at(text, end) else {
                break;
            };
            if !is_number(c) {
                break;
            }
            end += clen;
        }
        return end;
    }

    // Branch 4: ` ?[^\s\p{L}\p{N}]+[\r\n/]*`
    let punct_start = if c0 == ' ' {
        next_char_at(text, pos + 1)
            .filter(|&(c1, _)| is_punct(c1))
            .map(|(_, len1)| pos + 1 + len1)
    } else if is_punct(c0) {
        Some(pos + len0)
    } else {
        None
    };
    if let Some(mut end) = punct_start {
        while let Some((c, clen)) = next_char_at(text, end) {
            if !is_punct(c) {
                break;
            }
            end += clen;
        }
        while end < len && matches!(bytes[end], b'\r' | b'\n' | b'/') {
            end += 1;
        }
        return end;
    }

    // Branches 5..7: whitespace runs (\s*[\r\n]+ | \s+(?!\S) | \s+)
    debug_assert!(is_whitespace(c0));
    let mut ws_end = pos;
    let mut prev_ws_start = pos;
    let mut last_nl_end = 0usize;
    while let Some((c, clen)) = next_char_at(text, ws_end) {
        if !is_whitespace(c) {
            break;
        }
        prev_ws_start = ws_end;
        ws_end += clen;
        if c == '\r' || c == '\n' {
            last_nl_end = ws_end;
        }
    }
    // Branch 5: \s*[\r\n]+
    if last_nl_end > 0 {
        return last_nl_end;
    }
    // Branch 6: \s+(?!\S)
    if ws_end == len {
        return ws_end;
    }
    if prev_ws_start > pos {
        return prev_ws_start;
    }
    // Branch 7: \s+
    ws_end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_and_large_bpe_mergers_agree() {
        let cl = BpeCounter::cl100k();
        let o2 = BpeCounter::o200k();
        for piece in [
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaa".as_slice(),
            b"0123456789abcdef0123456789abcdef",
            "안녕하세요반갑습니다테스트".as_bytes(),
            b"fn_super_long_identifier_name_without_spaces_1234567890",
            b"zzzzzzzzzzzzzzzzzz",
            "🚀🔥👨‍👩‍👧‍👦🇰🇷".as_bytes(),
        ] {
            assert_eq!(cl.count_piece_small(piece), cl.count_piece_large(piece));
            assert_eq!(o2.count_piece_small(piece), o2.count_piece_large(piece));
        }
    }

    #[test]
    fn embedded_vocabs_decode_every_rank() {
        for (enc, expected_count) in [
            (BpeCounter::cl100k(), 100_256u32),
            (BpeCounter::o200k(), 199_998u32),
        ] {
            let count = u32::from_le_bytes(enc.arena[0..4].try_into().unwrap());
            assert_eq!(count, expected_count);
            let mut pos = 4usize;
            for rank in 0..count {
                let len = enc.arena[pos] as usize;
                pos += 1;
                let tok = &enc.arena[pos..pos + len];
                assert_eq!(enc.lookup(tok), rank);
                pos += len;
            }
            assert_eq!(pos, enc.arena.len());
        }
    }
}
