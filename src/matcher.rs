// This file is part of the uutils grep package.
//
// For the full copyright and license information, please view the LICENSE
// file that was distributed with this source code.

use crate::{Config, RegexMode};
use memchr::memmem;
use onig::{RegexOptions, Region, SearchOptions, Syntax, SyntaxBehavior, SyntaxOperator};
use onig_sys::{
    ONIGERR_EMPTY_RANGE_IN_CHAR_CLASS, ONIGERR_MATCH_STACK_LIMIT_OVER,
    ONIGERR_RETRY_LIMIT_IN_MATCH_OVER, OnigEncCtype_ONIGENC_CTYPE_WORD, OnigEncoding,
    OnigEncodingASCII, OnigEncodingUTF8,
};
use std::io;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use uucore::error::{UResult, USimpleError};
use uucore::show_warning;

static ONIG_NEW_MUTEX: Mutex<()> = Mutex::new(());

#[derive(Debug, PartialEq, Eq)]
enum MatchError {
    RetryLimit,
    Other(String),
}

fn match_error_message(err: MatchError, mode: RegexMode) -> String {
    let pcre = if mode == RegexMode::Perl {
        "PCRE's "
    } else {
        ""
    };
    match err {
        MatchError::RetryLimit => format!("exceeded {pcre}backtracking limit"),
        MatchError::Other(message) => message,
    }
}

pub struct Matcher<'a> {
    config: &'a Config<'a>,
    byte_locale: bool,
    patterns: Vec<CompiledPattern>,
    /// One substring searcher per pattern, present only when *every* pattern is
    /// a plain literal that a raw byte search resolves exactly (see
    /// [`plain_literal`]). When set, a caller can decide a line matches by
    /// looking for any of these needles, bypassing the regex engine entirely.
    /// `None` as soon as a single pattern needs real regex evaluation.
    literal_searchers: Option<Vec<memmem::Finder<'static>>>,
}

impl<'a> Matcher<'a> {
    pub fn compile(config: &'a Config<'a>) -> UResult<Self> {
        // C and POSIX use single-byte characters. Keep UTF-8 matching for other locales.
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .into_iter()
            .find_map(|name| std::env::var_os(name).filter(|value| !value.is_empty()));
        let byte_locale = locale.is_some_and(|value| value == "C" || value == "POSIX");
        let encoding = regex_encoding(byte_locale);
        let mut patterns = Vec::with_capacity(config.patterns.len());
        for raw in config.patterns {
            patterns.push(CompiledPattern::compile(raw, config, encoding)?);
        }

        // If we can reduce the whole pattern set to literal needles, keep a
        // searcher for each so the driver can take a bulk substring-scan path.
        let needles: Option<Vec<Vec<u8>>> = config
            .patterns
            .iter()
            .map(|p| plain_literal(p, config.ignore_case, config.regex_mode))
            .collect();
        let literal_searchers = needles.filter(|n| !n.is_empty()).map(|n| {
            n.iter()
                .map(|w| memmem::Finder::new(w).into_owned())
                .collect()
        });

        Ok(Self {
            config,
            byte_locale,
            patterns,
            literal_searchers,
        })
    }

    /// Per-pattern substring searchers, present only when the pattern set is a
    /// pure set of literals (no regex needed). Used by the searcher to scan a
    /// whole buffer at once instead of testing line by line.
    pub fn literal_searchers(&self) -> Option<&[memmem::Finder<'static>]> {
        self.literal_searchers.as_deref()
    }

    fn to_io_error(&self, err: MatchError) -> io::Error {
        io::Error::other(match_error_message(err, self.config.regex_mode))
    }

    /// Decide whether `line` matches and return the positions to highlight.
    pub fn match_line(&self, line: &[u8]) -> io::Result<Option<Vec<(usize, usize)>>> {
        let mut any_seen = false;
        let mut any_selected = false;
        let mut positions = Vec::new();
        let mut iter = MatchIter::new(&self.patterns, line, self.byte_locale)
            .map_err(|e| self.to_io_error(e))?;
        while let Some((start, end)) = iter.next_match().map_err(|e| self.to_io_error(e))? {
            any_seen = true;
            // Drop matches that don't span the whole line if `-x` was requested.
            if self.config.line_regexp && !(start == 0 && end == line.len()) {
                continue;
            }
            // Drop matches that aren't word matches if `-w` was requested.
            if self.config.word_regexp && !self.is_word_match(line, start, end) {
                continue;
            }
            any_selected = true;
            // Drop zero-length matches from the output.
            if start != end {
                positions.push((start, end));
            }
        }

        let raw_matched = if self.config.line_regexp || self.config.word_regexp {
            // -w / -x are authoritative once matches are filtered. Zero-length
            // matches can select a line even though there is no span to output.
            any_selected
        } else {
            any_seen
        };

        if raw_matched != self.config.invert_match {
            Ok(Some(positions))
        } else {
            Ok(None)
        }
    }

    /// Cheap match check that doesn't enumerate positions.
    pub fn is_match(&self, line: &[u8]) -> io::Result<Option<Vec<(usize, usize)>>> {
        // `-w` / `-x` need positions to filter, so we fall back to `match_line`.
        if self.config.line_regexp || self.config.word_regexp {
            self.match_line(line)
        } else {
            for p in &self.patterns {
                if p.is_match(line).map_err(|e| self.to_io_error(e))? {
                    return Ok((!self.config.invert_match).then(Vec::new));
                }
            }
            Ok(self.config.invert_match.then(Vec::new))
        }
    }

    /// Word-boundary check `-w`.
    /// NOTE that `-w` does not check both sides, unlike `\b` in a regex.
    /// Start/End-of-line count as non-words.
    fn is_word_match(&self, line: &[u8], start: usize, end: usize) -> bool {
        // SAFETY: Both built-in encodings supply these callbacks.
        unsafe {
            let encoding = &*regex_encoding(self.byte_locale);
            let mbc_to_code = encoding.mbc_to_code.unwrap_unchecked();
            let is_code_ctype = encoding.is_code_ctype.unwrap_unchecked();
            let line_end = line.as_ptr().add(line.len());

            if end < line.len() {
                let cp = mbc_to_code(line.as_ptr().add(end), line_end);
                if is_code_ctype(cp, OnigEncCtype_ONIGENC_CTYPE_WORD) != 0 {
                    return false;
                }
            }

            if start > 0 {
                let left_adjust = encoding.left_adjust_char_head.unwrap_unchecked();
                let head = left_adjust(line.as_ptr(), line.as_ptr().add(start - 1));
                let cp = mbc_to_code(head, line_end);
                if is_code_ctype(cp, OnigEncCtype_ONIGENC_CTYPE_WORD) != 0 {
                    return false;
                }
            }

            true
        }
    }
}

fn regex_encoding(byte_locale: bool) -> OnigEncoding {
    if byte_locale {
        &raw mut OnigEncodingASCII
    } else {
        &raw mut OnigEncodingUTF8
    }
}

/// Streaming k-way merge over compiled patterns
struct MatchIter<'a> {
    cursors: Vec<Cursor<'a>>,
    /// End of the last emitted match.
    last_end: usize,
}

impl<'a> MatchIter<'a> {
    fn new(
        patterns: &'a [CompiledPattern],
        line: &'a [u8],
        byte_locale: bool,
    ) -> Result<Self, MatchError> {
        let mut cursors = Vec::with_capacity(patterns.len());
        for pattern in patterns {
            let mut c = Cursor {
                pattern,
                line,
                byte_locale,
                offset: 0,
                pending: None,
            };
            c.refill()?;
            cursors.push(c);
        }
        Ok(Self {
            cursors,
            last_end: 0,
        })
    }

    fn next_match(&mut self) -> Result<Option<(usize, usize)>, MatchError> {
        // Discard stale pendings that fall before the last emit.
        for cursor in &mut self.cursors {
            if matches!(cursor.pending, Some((s, _)) if s < self.last_end) {
                cursor.offset = self.last_end;
                cursor.refill()?;
            }
        }

        // Pick the leftmost pending.
        // Tie-break by largest end so POSIX leftmost-longest holds across
        // patterns too (e.g. `-e a -e ab` against `ab` emits `ab`).
        let best_idx = self
            .cursors
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.pending.map(|p| (i, p)))
            .min_by_key(|&(_, (s, e))| (s, std::cmp::Reverse(e)))
            .map(|(i, _)| i);

        let Some(best_idx) = best_idx else {
            return Ok(None);
        };

        let (start, end) = self.cursors[best_idx].pending.unwrap();
        self.cursors[best_idx].refill()?;
        self.last_end = end;
        Ok(Some((start, end)))
    }
}

struct Cursor<'a> {
    pattern: &'a CompiledPattern,
    line: &'a [u8],
    byte_locale: bool,
    /// Where the next `search_leftmost` call should start.
    offset: usize,
    /// Pre-fetched next match for this pattern.
    /// `None` once the pattern is exhausted.
    pending: Option<(usize, usize)>,
}

impl Cursor<'_> {
    fn refill(&mut self) -> Result<(), MatchError> {
        if self.offset > self.line.len() {
            self.pending = None;
            return Ok(());
        }
        let Some((start, leftmost_end)) = self.pattern.search_leftmost(self.line, self.offset)?
        else {
            self.pending = None;
            return Ok(());
        };
        let end = self
            .pattern
            .longest_end_at(self.line, start)?
            .unwrap_or(leftmost_end);
        // Advance the next search past the match we just found.
        // Zero-length matches advance past one character to avoid spinning
        // forever. In a byte locale, every byte is a character.
        self.offset = if end > start {
            end
        } else if self.byte_locale {
            start + 1
        } else {
            start + utf8_char_step(self.line, start)
        };
        self.pending = Some((start, end));
        Ok(())
    }
}

/// Byte length to advance from `line[start]` after an empty match.
///
/// Valid UTF-8 characters use their full width. Invalid sequences follow
/// Unicode maximal-subpart recovery: consume the longest well-formed leading
/// prefix (so a 3-byte sequence whose third byte is invalid advances by 2),
/// and an invalid lead or a failed first continuation advances by 1.
fn utf8_char_step(line: &[u8], start: usize) -> usize {
    let Some((&lead, rest)) = line.get(start..).and_then(<[u8]>::split_first) else {
        return 1;
    };
    if !(0xc2..=0xf4).contains(&lead) {
        return 1;
    }

    let (mut lo, mut hi) = match lead {
        0xe0 => (0xa0, 0xbf),
        0xed => (0x80, 0x9f),
        0xf0 => (0x90, 0xbf),
        0xf4 => (0x80, 0x8f),
        _ => (0x80, 0xbf),
    };

    let mut len = 1;
    for &b in rest.iter().take(lead.leading_ones() as usize - 1) {
        if !(lo..=hi).contains(&b) {
            break;
        }
        len += 1;
        (lo, hi) = (0x80, 0xbf);
    }
    len
}

/// Return the literal bytes of `pattern` when a raw byte-for-byte substring
/// search is *exactly* equivalent to matching it, otherwise `None`.
///
/// We accept only ASCII, case-sensitive needles. That keeps the byte search in
/// agreement with the regex engine on every possible input, including bytes that
/// are not valid UTF-8: an ASCII byte can never be part of a multi-byte sequence,
/// so its presence is unambiguous. In the regex modes we also require that no
/// byte could ever act as a metacharacter; under `-F` the text is literal as-is.
fn plain_literal(pattern: &str, ignore_case: bool, mode: RegexMode) -> Option<Vec<u8>> {
    if ignore_case || pattern.is_empty() || !pattern.is_ascii() {
        return None;
    }
    // Every byte that carries special meaning in any of our regex syntaxes.
    // A needle without these reads the same as a literal in Basic/Extended/Perl.
    const SPECIAL: &[u8] = b".*[]^$\\+?{}()|";
    let plain = mode == RegexMode::Fixed || !pattern.bytes().any(|b| SPECIAL.contains(&b));
    plain.then(|| pattern.as_bytes().to_vec())
}

struct CompiledPattern {
    /// Default semantics. It's decently fast and used for searching.
    leftmost: OnigRegex,
    /// Compiled with `FIND_LONGEST`. If used for a search, it'll search the
    /// entire haystack to find the longest. This makes it unsuitable for searching,
    /// but it's perfect for a second, anchored match pass for POSIX semantics.
    longest_anchored: OnigRegex,
}

impl CompiledPattern {
    fn compile(pattern: &str, config: &Config, encoding: OnigEncoding) -> UResult<Self> {
        let mut syntax = *match config.regex_mode {
            RegexMode::Fixed => Syntax::asis(),
            RegexMode::Basic => Syntax::grep(),
            RegexMode::Extended => Syntax::gnu_regex(),
            RegexMode::Perl => Syntax::perl_ng(),
        };
        if config.regex_mode != RegexMode::Fixed {
            // GNU grep supports `{,n}` as an alias for `{0,n}`.
            syntax.enable_behavior(SyntaxBehavior::SYNTAX_BEHAVIOR_ALLOW_INTERVAL_LOW_ABBREV);
        }
        if matches!(config.regex_mode, RegexMode::Basic | RegexMode::Extended) {
            // GNU grep supports \` and \' as buffer anchors in BRE and ERE.
            syntax.enable_operators(SyntaxOperator::SYNTAX_OPERATOR_ESC_GNU_BUF_ANCHOR);
        }
        if config.regex_mode == RegexMode::Extended {
            // GNU grep -E reads an unmatched `)` as a literal.
            syntax.enable_behavior(SyntaxBehavior::SYNTAX_BEHAVIOR_ALLOW_UNMATCHED_CLOSE_SUBEXP);
            // In POSIX ERE, a backslash in a bracket expression is a literal: `[\]` is valid.
            syntax.disable_behavior(SyntaxBehavior::SYNTAX_BEHAVIOR_BACKSLASH_ESCAPE_IN_CC);
        }

        if matches!(config.regex_mode, RegexMode::Basic | RegexMode::Extended)
            && has_confusing_bracket(pattern.as_bytes())
        {
            return Err(USimpleError::new(
                2,
                "character class syntax is [[:space:]], not [:space:]".to_string(),
            ));
        }

        if config.regex_mode == RegexMode::Extended && has_empty_interval(pattern.as_bytes()) {
            return Err(USimpleError::new(
                2,
                "Invalid content of \\{\\}".to_string(),
            ));
        }

        // GNU grep reads an empty interval `{,}` (and `\{,\}` in a basic
        // regexp) as `{0,}`. Oniguruma takes it literally in ERE and rejects
        // it in BRE, so rewrite it before compiling. A `{,}` with nothing to
        // repeat is a no-op in ERE, and literal text in BRE.
        let filled_pattern = matches!(config.regex_mode, RegexMode::Basic | RegexMode::Extended)
            .then(|| normalize_empty_intervals(pattern, config.regex_mode == RegexMode::Extended))
            .flatten();
        let pattern = filled_pattern.as_deref().unwrap_or(pattern);

        let mut normalized_pattern = None;
        let pattern = if config.regex_mode == RegexMode::Extended {
            if let Some((op, rest)) = strip_leading_repeat_operator(pattern) {
                show_warning!("{op} at start of expression");
                normalized_pattern = Some(rest.to_string());
            }
            normalized_pattern.as_deref().unwrap_or(pattern)
        } else {
            pattern
        };

        let null_data_normalized = if config.null_data {
            Some(normalize_null_data_dollar(pattern, config.regex_mode))
        } else {
            None
        };
        let pattern = null_data_normalized.as_deref().unwrap_or(pattern);

        if config.regex_mode == RegexMode::Perl {
            // GNU grep supports `(?P<name>...)`.
            // Unfortunately, the onig crate defines the OP2 flag without the
            // necessary <<32 bit shift, so we need to hotpatch that here.
            const _: () =
                assert!(SyntaxOperator::SYNTAX_OPERATOR_QMARK_CAPITAL_P_NAME.bits() == 0x80000000);
            const FIXED: SyntaxOperator = SyntaxOperator::from_bits_retain(
                SyntaxOperator::SYNTAX_OPERATOR_QMARK_CAPITAL_P_NAME.bits() << 32,
            );
            syntax.enable_operators(FIXED);
        }

        let mut options = RegexOptions::REGEX_OPTION_NONE;
        if config.ignore_case {
            options |= RegexOptions::REGEX_OPTION_IGNORECASE;
        }
        // In GNU grep's Basic/Extended modes, `-z` makes newline ordinary data
        // for `.` and negated bracket expressions `[^...]`, but PCRE keeps its
        // existing non-DOTALL behavior. The GNU `pcre-context` test documents
        // this as current behavior until PCRE2.
        if config.null_data {
            options |= RegexOptions::REGEX_OPTION_SINGLELINE;
            if matches!(config.regex_mode, RegexMode::Basic | RegexMode::Extended) {
                options |= RegexOptions::REGEX_OPTION_MULTILINE;
                syntax.disable_behavior(SyntaxBehavior::SYNTAX_BEHAVIOR_NOT_NEWLINE_IN_NEGATIVE_CC);
            }
            if config.regex_mode != RegexMode::Fixed {
                syntax.enable_operators(SyntaxOperator::SYNTAX_OPERATOR_ESC_AZ_BUF_ANCHOR);
            }
        }

        fn compile_with(
            pattern: &str,
            syntax: &Syntax,
            options: RegexOptions,
            encoding: OnigEncoding,
        ) -> UResult<OnigRegex> {
            OnigRegex::compile(pattern, syntax, options, encoding).map_err(|err| {
                // A reversed range like `[b-a]` is ONIGERR_EMPTY_RANGE_IN_CHAR_CLASS.
                // GNU grep reports it simply as "Invalid range end" (no pattern
                // echoed), so translate this code to match its diagnostic.
                let message = match err.code {
                    ONIGERR_EMPTY_RANGE_IN_CHAR_CLASS => "Invalid range end".to_string(),
                    _ => format!("invalid pattern \"{pattern}\": {}", err.message),
                };
                USimpleError::new(2, message)
            })
        }

        let leftmost = compile_with(pattern, &syntax, options, encoding)?;
        let longest_anchored = compile_with(
            pattern,
            &syntax,
            options | RegexOptions::REGEX_OPTION_FIND_LONGEST,
            encoding,
        )?;
        Ok(Self {
            leftmost,
            longest_anchored,
        })
    }

    /// Find the leftmost match starting at or after `offset`.
    fn search_leftmost(
        &self,
        line: &[u8],
        offset: usize,
    ) -> Result<Option<(usize, usize)>, MatchError> {
        let mut region = Region::new();
        let res = self.leftmost.search(line, offset, Some(&mut region))?;
        Ok(res.and(region.pos(0)))
    }

    /// Given a known leftmost start `start`, return the longest extent
    /// of a match anchored exactly there = POSIX leftmost-longest end.
    fn longest_end_at(&self, line: &[u8], start: usize) -> Result<Option<usize>, MatchError> {
        let mut region = Region::new();
        self.longest_anchored
            .match_at(line, start, Some(&mut region))?;
        Ok(region.pos(0).map(|(_, end)| end))
    }

    /// True if any match exists in `line` (including zero-length).
    fn is_match(&self, line: &[u8]) -> Result<bool, MatchError> {
        Ok(self.leftmost.search(line, 0, None)?.is_some())
    }
}

struct OnigRegex {
    raw: onig_sys::OnigRegex,
}

// SAFETY: Oniguruma compiled regexes are immutable after construction, and this
// wrapper owns and frees the raw pointer exactly once. This mirrors `onig::Regex`.
unsafe impl Send for OnigRegex {}
// SAFETY: Searches only read the compiled regex. Capture storage is caller-owned
// through `Region`, so sharing the compiled regex across threads is safe.
unsafe impl Sync for OnigRegex {}

impl OnigRegex {
    fn compile(
        pattern: &str,
        syntax: &Syntax,
        options: RegexOptions,
        encoding: OnigEncoding,
    ) -> Result<Self, OnigError> {
        let pattern = pattern.as_bytes();
        let mut raw = null_mut();
        let mut error = onig_sys::OnigErrorInfo {
            enc: null_mut(),
            par: null_mut(),
            par_end: null_mut(),
        };
        // SAFETY: This reads Oniguruma's process default case-folding bitset.
        let mut case_fold_flag = unsafe { onig_sys::onig_get_default_case_fold_flag() };
        if options.contains(RegexOptions::REGEX_OPTION_IGNORECASE) {
            case_fold_flag &= !onig_sys::INTERNAL_ONIGENC_CASE_FOLD_MULTI_CHAR;
        }

        let mut compile_info = onig_sys::OnigCompileInfo {
            num_of_elements: 5,
            pattern_enc: encoding,
            target_enc: encoding,
            syntax: syntax as *const Syntax as *mut Syntax as *mut onig_sys::OnigSyntaxType,
            option: options.bits(),
            case_fold_flag,
        };

        let _guard = ONIG_NEW_MUTEX.lock().unwrap();
        // SAFETY: `pattern` supplies a valid start/end pointer pair for the
        // duration of the call, and `compile_info` uses Oniguruma's built-in
        // encoding plus a syntax value borrowed from the safe wrapper.
        let result = unsafe {
            onig_sys::onig_new_deluxe(
                &mut raw,
                pattern.as_ptr(),
                pattern.as_ptr().add(pattern.len()),
                &mut compile_info,
                &mut error,
            )
        };
        if result == onig_sys::ONIG_NORMAL as i32 {
            Ok(Self { raw })
        } else {
            Err(OnigError::new(result, &error))
        }
    }

    fn search(
        &self,
        line: &[u8],
        offset: usize,
        region: Option<&mut Region>,
    ) -> Result<Option<usize>, MatchError> {
        debug_assert!(offset <= line.len());
        // SAFETY: `offset` is bounded by `line.len()`, all byte pointers are
        // derived from `line`, and `region_ptr` preserves `onig::Region`'s
        // transparent representation over `OnigRegion`.
        let result = unsafe {
            let start = line.as_ptr().add(offset);
            let end = line.as_ptr().add(line.len());
            onig_sys::onig_search(
                self.raw,
                line.as_ptr(),
                end,
                start,
                end,
                region_ptr(region),
                SearchOptions::SEARCH_OPTION_NONE.bits(),
            )
        };
        onig_match_result(result)
    }

    fn match_at(
        &self,
        line: &[u8],
        offset: usize,
        region: Option<&mut Region>,
    ) -> Result<Option<usize>, MatchError> {
        debug_assert!(offset <= line.len());
        // SAFETY: `offset` is bounded by `line.len()`, all byte pointers are
        // derived from `line`, and `region_ptr` preserves `onig::Region`'s
        // transparent representation over `OnigRegion`.
        let result = unsafe {
            let at = line.as_ptr().add(offset);
            onig_sys::onig_match(
                self.raw,
                line.as_ptr(),
                line.as_ptr().add(line.len()),
                at,
                region_ptr(region),
                SearchOptions::SEARCH_OPTION_NONE.bits(),
            )
        };
        onig_match_result(result)
    }
}

impl Drop for OnigRegex {
    fn drop(&mut self) {
        // SAFETY: `raw` was returned by a successful `onig_new_deluxe` call and
        // is owned by this wrapper.
        unsafe { onig_sys::onig_free(self.raw) }
    }
}

struct OnigError {
    code: i32,
    message: String,
}

impl OnigError {
    fn new(code: i32, info: *const onig_sys::OnigErrorInfo) -> Self {
        Self {
            code,
            message: onig_error_message(code, info),
        }
    }
}

fn region_ptr(region: Option<&mut Region>) -> *mut onig_sys::OnigRegion {
    region.map_or(null_mut(), |r| {
        r as *mut Region as *mut onig_sys::OnigRegion
    })
}

fn onig_match_result(result: i32) -> Result<Option<usize>, MatchError> {
    if result >= 0 {
        Ok(Some(result as usize))
    } else if result == onig_sys::ONIG_MISMATCH {
        Ok(None)
    } else if result == ONIGERR_RETRY_LIMIT_IN_MATCH_OVER
        || result == ONIGERR_MATCH_STACK_LIMIT_OVER
    {
        Err(MatchError::RetryLimit)
    } else {
        Err(MatchError::Other(onig_error_message(result, null())))
    }
}

fn onig_error_message(code: i32, info: *const onig_sys::OnigErrorInfo) -> String {
    let mut buff = [0; onig_sys::ONIG_MAX_ERROR_MESSAGE_LEN as usize];
    // SAFETY: `buff` has Oniguruma's max message size; `info` is only read when set.
    let len = unsafe { onig_sys::onig_error_code_to_str(buff.as_mut_ptr(), code, info) };
    String::from_utf8_lossy(&buff[..len as usize]).into_owned()
}

fn strip_leading_repeat_operator(pattern: &str) -> Option<(&'static str, &str)> {
    match pattern.as_bytes().first()? {
        b'?' => Some(("?", &pattern[1..])),
        b'*' => Some(("*", &pattern[1..])),
        b'+' => Some(("+", &pattern[1..])),
        b'{' => strip_leading_interval_repeat(pattern).map(|rest| ("{...}", rest)),
        _ => None,
    }
}

fn strip_leading_interval_repeat(pattern: &str) -> Option<&str> {
    let close = pattern.as_bytes().iter().position(|&b| b == b'}')?;
    let body = &pattern[1..close];
    let is_interval = !body.is_empty()
        && body.bytes().all(|b| b.is_ascii_digit() || b == b',')
        && body.bytes().any(|b| b.is_ascii_digit());
    is_interval.then_some(&pattern[close + 1..])
}

/// Whether the extended `pattern` has an empty interval `{}` after something it
/// could repeat. GNU grep rejects it; a `{}` at the start of the pattern or of
/// an alternative or group, or after `^`, is literal text.
fn has_empty_interval(pattern: &[u8]) -> bool {
    let mut i = 0;
    let mut after_atom = false;
    while i < pattern.len() {
        match pattern[i] {
            b'{' if after_atom && pattern.get(i + 1) == Some(&b'}') => return true,
            b'\\' => {
                i += 1;
                if i < pattern.len() {
                    after_atom = true;
                    i += 1;
                }
                continue;
            }
            b'[' => {
                i = scan_bracket(pattern, i + 1).1;
                after_atom = true;
                continue;
            }
            b'(' | b'|' | b'^' => {
                after_atom = false;
            }
            _ => {
                after_atom = true;
            }
        }
        i += 1;
    }
    false
}

/// Rewrite GNU's empty interval `{,}` (`\{,\}` in a basic regexp) to
/// `{0,}`, or to nothing when it has no atom to repeat in an extended regexp.
/// In a basic regexp an empty interval with nothing to repeat is literal text
/// (drop the backslashes so Oniguruma reads it the same way). Returns `None`
/// when the pattern has no empty interval.
fn normalize_empty_intervals(pattern: &str, extended: bool) -> Option<String> {
    let bytes = pattern.as_bytes();
    let mut out = String::new();
    let mut copied = 0;
    let mut changed = false;
    let mut after_atom = false;
    let mut i = 0;
    while i < bytes.len() {
        let (matched_len, replacement): (usize, Option<&str>) = if extended {
            if bytes[i..].starts_with(b"{,}") {
                if after_atom || i == 0 {
                    (3, Some("{0,}"))
                } else {
                    (3, Some(""))
                }
            } else {
                (0, None)
            }
        } else if bytes[i..].starts_with(b"\\{,\\}") {
            if after_atom {
                (5, Some("\\{0,\\}"))
            } else {
                (5, Some("{,}"))
            }
        } else {
            (0, None)
        };

        if let Some(replacement) = replacement {
            if !changed {
                out.clear();
                changed = true;
            }
            out.push_str(&pattern[copied..i]);
            out.push_str(replacement);
            copied = i + matched_len;
            i += matched_len;
            // An empty interval without an atom stays non-repeatable (ERE),
            // while a repeat of an atom leaves one behind.
            if !(extended && !after_atom) {
                after_atom = true;
            }
            continue;
        }

        match bytes[i] {
            b'[' => {
                i = scan_bracket(bytes, i + 1).1;
                after_atom = true;
            }
            b'\\' => {
                let next = bytes.get(i + 1).copied();
                i += 2;
                // In BRE, `\(`, `\)` and `\|` are group and alternation
                // operators; every other escape is a repeatable atom.
                after_atom = extended || !matches!(next, Some(b'(' | b'|'));
            }
            _ if extended && matches!(bytes[i], b'(' | b'|') => {
                i += 1;
                after_atom = false;
            }
            // `^` is an anchor at the start of an expression (or branch) and
            // literal text after an atom, so it does not change the state.
            b'^' if extended => i += 1,
            _ => {
                i += 1;
                after_atom = true;
            }
        }
    }
    if changed {
        out.push_str(&pattern[copied..]);
        Some(out)
    } else {
        None
    }
}

/// True when `pattern` holds a bracket expression that looks like a misspelled
/// character class, e.g. `[:space:]` instead of `[[:space:]]`. GNU grep rejects
/// those: a bracket whose first and last characters are colons, that holds at
/// least one other character, and that contains no range, class, equivalence
/// class or collating element.
fn has_confusing_bracket(pattern: &[u8]) -> bool {
    let mut i = 0;
    while i < pattern.len() {
        match pattern[i] {
            b'\\' => i += 2,
            b'[' => {
                let (confusing, next) = scan_bracket(pattern, i + 1);
                if confusing {
                    return true;
                }
                i = next;
            }
            _ => i += 1,
        }
    }
    false
}

/// Scan the body of a bracket expression starting at `start` (just past the
/// `[`). Returns whether it is a misspelled character class and the index just
/// past its closing `]`.
fn scan_bracket(pattern: &[u8], start: usize) -> (bool, usize) {
    const FIRST_IS_COLON: u8 = 1;
    const LAST_IS_COLON: u8 = 2;
    const HAS_OTHER: u8 = 4;
    const HAS_RANGE_OR_CLASS: u8 = 8;

    let mut i = start;
    if pattern.get(i) == Some(&b'^') {
        i += 1;
    }
    let body_start = i;
    let mut state = if pattern.get(i) == Some(&b':') {
        FIRST_IS_COLON
    } else {
        0
    };
    while i < pattern.len() {
        let c = pattern[i];
        // A `]` right at the start of the body is an ordinary character.
        if c == b']' && i != body_start {
            return (state == FIRST_IS_COLON | LAST_IS_COLON | HAS_OTHER, i + 1);
        }
        // Only the character just before the closing `]` counts as the last one.
        state &= !LAST_IS_COLON;
        // `[:alpha:]`, `[.a.]` and `[=a=]` inside the bracket.
        if c == b'[' && matches!(pattern.get(i + 1), Some(b':' | b'.' | b'=')) {
            let delimiter = pattern[i + 1];
            if let Some(end) = find_bracket_subexpr_end(pattern, i + 2, delimiter) {
                state |= HAS_RANGE_OR_CLASS;
                i = end;
                continue;
            }
        }
        // `x-y` is a range, but the `-` of `[x-]` is an ordinary character.
        if pattern.get(i + 1) == Some(&b'-')
            && matches!(pattern.get(i + 2), Some(&other) if other != b']')
        {
            state |= HAS_RANGE_OR_CLASS;
            i += 3;
            continue;
        }
        state |= if c == b':' { LAST_IS_COLON } else { HAS_OTHER };
        i += 1;
    }
    // Unterminated bracket: the regex engine reports that on its own.
    (false, pattern.len())
}

/// Index just past the `:]`, `.]` or `=]` closing a `[: [. [=` subexpression
/// whose body starts at `start`.
fn find_bracket_subexpr_end(pattern: &[u8], start: usize, delimiter: u8) -> Option<usize> {
    (start..pattern.len().saturating_sub(1))
        .find(|&i| pattern[i] == delimiter && pattern[i + 1] == b']')
        .map(|i| i + 2)
}

/// Under `-z`, GNU grep's `$` matches only at the very end of the record, but
/// Oniguruma's `$` also matches before a final newline. Rewrite anchor `$` to `\z`.
fn normalize_null_data_dollar(pattern: &str, mode: RegexMode) -> String {
    if mode == RegexMode::Fixed || !pattern.contains(['$', '\\']) {
        return pattern.to_string();
    }

    let bytes = pattern.as_bytes();
    let mut out = Vec::with_capacity(pattern.len() + 8);
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if mode == RegexMode::Perl && bytes.get(i + 1) == Some(&b'Q') => {
                // `\Q...\E` is literal text: copy it untouched.
                let end = pattern[i..].find("\\E").map_or(bytes.len(), |n| i + n + 2);
                out.extend_from_slice(&bytes[i..end]);
                i = end;
            }
            b'\\' => {
                // Outside -P, `\A`, `\Z` and `\z` are plain letters; the `\z` operator
                // is enabled only for the rewrite.
                let next = bytes.get(i + 1);
                if mode == RegexMode::Perl || !matches!(next, Some(b'A' | b'Z' | b'z')) {
                    out.push(b'\\');
                }
                i += 1;
                if i < bytes.len() {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b'[' => {
                let end = bracket_end(bytes, i + 1, mode);
                out.extend_from_slice(&bytes[i..end]);
                i = end;
            }
            b'$' => {
                let is_anchor = mode != RegexMode::Basic || {
                    let rest = &bytes[i + 1..];
                    rest.is_empty() || rest.starts_with(b"\\)") || rest.starts_with(b"\\|")
                };
                out.extend_from_slice(if is_anchor { b"\\z" } else { b"\\$" });
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }

    // Only ASCII bytes were inserted or removed, so the result is still UTF-8.
    String::from_utf8(out).unwrap_or_else(|_| pattern.to_string())
}

/// Index just past the `]` closing the bracket expression whose body starts at `start`.
fn bracket_end(pattern: &[u8], start: usize, mode: RegexMode) -> usize {
    if mode != RegexMode::Perl {
        return scan_bracket(pattern, start).1;
    }
    // PCRE: a backslash escapes the next byte, and a leading `]` is literal.
    let mut i = start;
    if pattern.get(i) == Some(&b'^') {
        i += 1;
    }
    let body_start = i;
    while i < pattern.len() {
        match pattern[i] {
            b']' if i != body_start => return i + 1,
            b'\\' => i += 2,
            b'[' if pattern.get(i + 1) == Some(&b':') => {
                i = find_bracket_subexpr_end(pattern, i + 2, b':').unwrap_or(i + 1);
            }
            _ => i += 1,
        }
    }
    pattern.len()
}

#[cfg(test)]
mod tests {
    use super::{
        MatchError, has_confusing_bracket, match_error_message, normalize_empty_intervals,
        onig_match_result, plain_literal, utf8_char_step,
    };
    use crate::RegexMode;

    #[test]
    fn utf8_char_step_follows_maximal_subpart_recovery() {
        // Out of bounds or empty: 1, same as an invalid lead.
        assert_eq!(utf8_char_step(b"", 0), 1);
        assert_eq!(utf8_char_step(b"a", 1), 1);

        // ASCII and well-formed multi-byte sequences.
        assert_eq!(utf8_char_step(b"abc", 0), 1);
        assert_eq!(utf8_char_step("éx".as_bytes(), 0), 2); // c3 a9
        assert_eq!(utf8_char_step("€x".as_bytes(), 0), 3); // e2 82 ac
        assert_eq!(utf8_char_step("🦊x".as_bytes(), 0), 4);

        // Invalid lead bytes, including lone continuations and overlong
        // 2-byte leads, advance by 1.
        for lead in [0x00, 0x7f, 0x80, 0xbf, 0xc0, 0xc1, 0xf5, 0xff] {
            assert_eq!(
                utf8_char_step(&[lead, 0x80, 0x80, 0x80], 0),
                1,
                "lead {lead:#x}"
            );
        }

        // A 3-byte sequence whose third byte is not a continuation advances
        // by 2 (the well-formed 2-byte prefix).
        assert_eq!(utf8_char_step(&[0xe2, 0x82, 0x20, b'x'], 0), 2);

        // Restricted first-continuation ranges: a byte outside the range
        // stops at the lead (advance 1); a valid first byte and invalid
        // second advances 2.
        // U+0000..U+07FF must not be encoded as 0xe0 (overlong).
        assert_eq!(utf8_char_step(&[0xe0, 0x80, 0x80], 0), 1);
        assert_eq!(utf8_char_step(&[0xe0, 0xa0, 0x20], 0), 2);
        // UTF-16 surrogates (0xed 0xa0..0xbf).
        assert_eq!(utf8_char_step(&[0xed, 0xa0, 0x80], 0), 1);
        assert_eq!(utf8_char_step(&[0xed, 0x9f, 0x20], 0), 2);
        // 4-byte overlong (0xf0 0x80..0x8f) and above U+10FFFF (0xf4 0x90..).
        assert_eq!(utf8_char_step(&[0xf0, 0x80, 0x80, 0x80], 0), 1);
        assert_eq!(utf8_char_step(&[0xf0, 0x90, 0x20, 0x80], 0), 2);
        assert_eq!(utf8_char_step(&[0xf4, 0x90, 0x80, 0x80], 0), 1);
        assert_eq!(utf8_char_step(&[0xf4, 0x80, 0x20, 0x80], 0), 2);

        // An incomplete but well-formed prefix at the end of the buffer
        // still consumes that prefix.
        assert_eq!(utf8_char_step(&[0xe2, 0x82], 0), 2);
        assert_eq!(utf8_char_step(&[0xe2], 0), 1);
    }

    fn lit(p: &str, ic: bool, mode: RegexMode) -> Option<Vec<u8>> {
        plain_literal(p, ic, mode)
    }

    #[test]
    fn fixed_mode_takes_any_ascii_verbatim() {
        // Under -F every byte is literal, even regex metacharacters.
        assert_eq!(lit("abc", false, RegexMode::Fixed), Some(b"abc".to_vec()));
        assert_eq!(lit("a.*b", false, RegexMode::Fixed), Some(b"a.*b".to_vec()));
        assert_eq!(lit("a+b", false, RegexMode::Fixed), Some(b"a+b".to_vec()));
    }

    #[test]
    fn regex_modes_accept_metacharacter_free_literals() {
        for mode in [RegexMode::Basic, RegexMode::Extended, RegexMode::Perl] {
            assert_eq!(lit("ing", false, mode), Some(b"ing".to_vec()));
            assert_eq!(lit("Hello123", false, mode), Some(b"Hello123".to_vec()));
        }
    }

    #[test]
    fn regex_modes_reject_anything_with_a_metacharacter() {
        for mode in [RegexMode::Basic, RegexMode::Extended, RegexMode::Perl] {
            for p in [
                "a.b", "a*", "[ab]", "^a", "a$", "a\\b", "a+", "a?", "(a)", "a|b", "a{2}",
            ] {
                assert_eq!(lit(p, false, mode), None, "pattern {p:?} in {mode:?}");
            }
        }
    }

    #[test]
    fn rejects_empty_case_insensitive_and_non_ascii() {
        assert_eq!(lit("", false, RegexMode::Fixed), None);
        assert_eq!(lit("abc", true, RegexMode::Fixed), None); // -i
        assert_eq!(lit("abc", true, RegexMode::Basic), None);
        assert_eq!(lit("café", false, RegexMode::Fixed), None); // non-ASCII
        assert_eq!(lit("naïve", false, RegexMode::Basic), None);
    }

    #[test]
    fn normalizes_empty_intervals() {
        assert_eq!(
            normalize_empty_intervals("fo{,}", true).as_deref(),
            Some("fo{0,}")
        );
        assert_eq!(
            normalize_empty_intervals("(ab){,}x{,}", true).as_deref(),
            Some("(ab){0,}x{0,}")
        );
        assert_eq!(
            normalize_empty_intervals("fo\\{,\\}", false).as_deref(),
            Some("fo\\{0,\\}")
        );
        // No atom to repeat: ERE drops it, BRE keeps literal braces.
        assert_eq!(
            normalize_empty_intervals("a|{,}b", true).as_deref(),
            Some("a|b")
        );
        assert_eq!(
            normalize_empty_intervals("({,}a)", true).as_deref(),
            Some("(a)")
        );
        assert_eq!(
            normalize_empty_intervals("\\{,\\}", false).as_deref(),
            Some("{,}")
        );
        assert_eq!(
            normalize_empty_intervals("\\(\\{,\\}a\\|b\\)", false).as_deref(),
            Some("\\({,}a\\|b\\)")
        );
        // An empty interval at the start still goes through the leading-repeat
        // warning path, like `{0,}`.
        assert_eq!(
            normalize_empty_intervals("{,}a", true).as_deref(),
            Some("{0,}a")
        );
        for (p, extended) in [
            ("fo{,1}", true),
            ("[{,}]", true),
            ("\\{,}", true),
            ("fo{,}", false),
            ("fo{1,}", true),
            ("\\{\\}", true),
            ("[{,}]", false),
            ("a\\{,\\}", true),
            ("a\\{,\\}", false),
        ] {
            let expected = if p == "a\\{,\\}" && !extended {
                Some("a\\{0,\\}")
            } else {
                None
            };
            assert_eq!(
                normalize_empty_intervals(p, extended).as_deref(),
                expected,
                "pattern {p:?}, extended={extended}"
            );
        }
    }

    #[test]
    fn detects_misspelled_character_classes() {
        for p in [
            "[:digit:]",
            "[^:digit:]",
            "q[:punct:]w",
            "[:notaclass:]",
            "[:x:]",
            "ab[:blank:]",
        ] {
            assert!(has_confusing_bracket(p.as_bytes()), "pattern {p:?}");
        }
    }

    #[test]
    fn accepts_bracket_expressions_that_are_not_confusing() {
        for p in [
            "[[:digit:]]",    // the correct spelling
            "[::]",           // no character besides the colons
            "[:digit]",       // does not end with a colon
            "[:digit:qrs]",   // ends with an ordinary character
            "[:dig-it:]",     // holds a range
            "[:x[:digit:]:]", // holds a character class
            "[:x[.,.]:]",     // holds a collating element
            "[:x[=e=]:]",     // holds an equivalence class
            "\\[:digit:]",    // the bracket is escaped
            "[]:digit:]",     // starts with a literal ']'
            "[:digit:",       // unterminated
            "[a-z]+[0-9]",    // no colons at all
        ] {
            assert!(!has_confusing_bracket(p.as_bytes()), "pattern {p:?}");
        }
    }

    #[test]
    fn unexpected_onig_match_error_is_returned_not_a_panic() {
        assert_eq!(onig_match_result(5), Ok(Some(5)));
        assert_eq!(onig_match_result(onig_sys::ONIG_MISMATCH), Ok(None));
        let err = onig_match_result(onig_sys::ONIGERR_MEMORY).unwrap_err();
        assert!(matches!(err, MatchError::Other(_)));
        assert!(!match_error_message(err, RegexMode::Basic).is_empty());
        assert_eq!(
            match_error_message(MatchError::RetryLimit, RegexMode::Perl),
            "exceeded PCRE's backtracking limit"
        );
    }
}
