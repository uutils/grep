// This file is part of the uutils grep package.
//
// For the full copyright and license information, please view the LICENSE
// file that was distributed with this source code.

use crate::context_buffer::{ContextBuffer, LineView};
use crate::line_buffer::LineBuffer;
use crate::matcher::{Matcher, ctype_locale};
use crate::output::OutputWriter;
use crate::{BinaryMode, Config, DeviceMode, DirectoryMode};
use memchr::memmem::Finder;
use memchr::{memchr, memchr_iter, memrchr};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Seek as _, SeekFrom};
use std::mem::ManuallyDrop;
use std::ops::ControlFlow;
use std::path::Path;
use uucore::error::{ExitCode, FromIo, UResult};
use walkdir::WalkDir;

pub struct Searcher<'a> {
    config: &'a Config<'a>,
    writer: OutputWriter<'a>,
    matcher: Matcher<'a>,
    any_match: bool,
    had_error: bool,
    binary_notice_enabled: bool,

    // Per-session state
    session_context_buf: ContextBuffer,
    session_match_count: u64,
    session_after_remaining: usize,
    session_last_printed_line: u64, // 0 = nothing yet
    session_binary_detected: bool,
    /// A selected line was withheld because it is not valid UTF-8. Unlike a
    /// NUL byte this does not stop the output; it only makes the binary
    /// notice appear once the file is done.
    session_encoding_error: bool,
    /// The locale uses UTF-8, so an invalid-UTF-8 selected line is withheld
    /// while the search goes on. In a unibyte locale such a line instead marks
    /// the file binary and stops the output, as a NUL byte does.
    withhold_encoding_errors: bool,
    /// Byte offset, relative to where this session started reading, just past
    /// the terminator of the last selected line. Used to rewind standard input
    /// when `-m` stops the search early.
    session_last_match_end: u64,
}

/// The `-T` field width for an input of `size` bytes: the digits of its size.
fn padded_width(size: u64) -> usize {
    size.max(1).ilog10() as usize + 1
}

impl<'a> Searcher<'a> {
    pub fn new(config: &'a Config<'a>, matcher: Matcher<'a>, writer: OutputWriter<'a>) -> Self {
        Self {
            config,
            writer,
            matcher,
            any_match: false,
            had_error: false,
            binary_notice_enabled: config.binary_mode == BinaryMode::Binary
                && !config.quiet
                && !config.count
                && !config.files_with_matches
                && !config.files_without_match,

            session_context_buf: ContextBuffer::new(config.before_context),
            session_match_count: 0,
            session_after_remaining: 0,
            session_last_printed_line: 0,
            session_binary_detected: false,
            session_encoding_error: false,
            withhold_encoding_errors: locale_is_utf8(),
            session_last_match_end: 0,
        }
    }

    /// Search the given path.
    pub fn process_path(&mut self, lb: &mut LineBuffer, path: &Path) -> ControlFlow<()> {
        if path.is_dir() {
            match self.config.directory_mode {
                DirectoryMode::Skip => ControlFlow::Continue(()),
                // Yield the directory path itself; `process_file` will
                // report the OS error from trying to open it as a file.
                DirectoryMode::Read => self.process_file(lb, path),
                DirectoryMode::Recurse => self.process_dir(lb, path, false),
            }
        } else {
            // Top-level FIFOs/sockets/devices: read by default, drop only on `-D skip`.
            if self.config.device_mode == DeviceMode::Skip && Self::is_special_file(path) {
                return ControlFlow::Continue(());
            }
            self.process_file(lb, path)
        }
    }

    /// Recursive search of the current directory. This is used when `-r`
    /// is used without a path. In that case, GNU grep emits bare paths
    /// for which we need special handling.
    pub fn process_implicit_cwd(&mut self, lb: &mut LineBuffer) -> ControlFlow<()> {
        self.process_dir(lb, Path::new("."), true)
    }

    /// Search on standard input.
    pub fn process_stdin(&mut self, lb: &mut LineBuffer) -> ControlFlow<()> {
        // Turn the Stdin struct into a File to avoid monomorphization just for files VS stdin.
        // The cast is "unsafe" because we package a borrowed handle into an owned File.
        // SAFETY: To make that safe, we simply use ManuallyDrop.
        #[cfg(windows)]
        let mut stdin = {
            use std::os::windows::io::{AsRawHandle, FromRawHandle};
            let handle = io::stdin().as_raw_handle();
            // SAFETY: the stdin handle lives for the whole run; ManuallyDrop never closes it.
            ManuallyDrop::new(unsafe { File::from_raw_handle(handle) })
        };
        #[cfg(not(windows))]
        let mut stdin = {
            use std::os::fd::FromRawFd;
            // SAFETY: std keeps fd 0 open (reopens /dev/null); ManuallyDrop never closes it.
            ManuallyDrop::new(unsafe { File::from_raw_fd(0) })
        };

        let path = Path::new(self.config.label);

        // Like a named file, a regular file on stdin sizes the field from its
        // length; anything else (a pipe, a terminal) gets a fixed width.
        if self.writer.wants_padded_line_numbers() {
            let width = match stdin.metadata() {
                Ok(m) if m.is_file() => padded_width(m.len()),
                _ => 19,
            };
            self.writer.set_line_number_width(width);
        }

        // Where standard input was before we started buffering ahead of it.
        let start_offset = stdin.stream_position();

        let result = self.session_run(lb, path, &mut stdin);

        // `-m` stops mid-input, but we have read further than the last selected
        // line. Rewind so whoever reads standard input next sees the rest of it,
        // as GNU does. A pipe cannot seek; there is nothing to hand back then.
        if !self.session_can_match()
            && let Ok(start) = start_offset
        {
            let _ = stdin.seek(SeekFrom::Start(start + self.session_last_match_end));
        }

        self.record_result(self.config.label, result)
    }

    /// Flush output and produce the overall result.
    /// Returns true if any input matched.
    pub fn finish(mut self) -> UResult<()> {
        self.writer
            .flush()
            .map_err_context(|| "(standard output)".to_string())?;

        // With -q, a match yields exit status 0 even if an error (e.g. a
        // missing file) occurred earlier: GNU exits as soon as a line is
        // selected, so the error never affects the status.
        if self.config.quiet && self.any_match {
            Ok(())
        } else if self.had_error {
            Err(ExitCode::new(2))
        } else if self.any_match {
            Ok(())
        } else {
            Err(ExitCode::new(1)) // aka: no match
        }
    }

    fn process_dir(
        &mut self,
        lb: &mut LineBuffer,
        start: &Path,
        strip_root: bool,
    ) -> ControlFlow<()> {
        let start = Self::trim_trailing_slashes(start);
        let mut walker = WalkDir::new(start)
            .follow_links(self.config.follow_symlinks)
            .into_iter();

        while let Some(entry) = walker.next() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    self.had_error = true;
                    let path = err.path().unwrap_or(start);
                    let path = if strip_root {
                        Self::strip_dot_prefix(path)
                    } else {
                        path
                    };
                    if err.loop_ancestor().is_some() {
                        self.writer.report_recursive_loop(path);
                    } else {
                        let io_err = err.io_error().unwrap();
                        self.writer.report_io_error(path.as_os_str(), io_err);
                    }
                    continue;
                }
            };

            let file_type = entry.file_type();

            // We're only interested in files, so skip dirs.
            // If we have a --exclude-dir pattern, skip matching directories entirely.
            if file_type.is_dir() {
                // An exclude-dir pattern can match the directory's base name,
                // its path as walked, or a starting point as written. The one
                // exception is the implicit "." walked when `-r` is used
                // without a file operand: GNU never excludes it.
                let implicit_root = strip_root && entry.depth() == 0;
                let globs = &self.config.exclude_dir_globs;
                if !implicit_root
                    && (globs.skips(entry.file_name())
                        || globs.skips(entry.path().as_os_str())
                        || (entry.depth() == 0 && globs.skips(start.as_os_str())))
                {
                    walker.skip_current_dir();
                }
                continue;
            }

            // GNU `-r` doesn't follow symlinks.
            // With `-R` we already had walkdir resolve them.
            if file_type.is_symlink() {
                continue;
            }

            // Skip non-regular files unless `-D read` was given explicitly.
            if !file_type.is_file() && self.config.device_mode != DeviceMode::Read {
                continue;
            }

            // Handle include/exclude globs.
            let name = entry.file_name();
            if self.config.file_globs.skips(name) {
                continue;
            }

            let mut path = entry.path();
            if strip_root {
                path = Self::strip_dot_prefix(path);
            }

            self.process_file(lb, path)?;
        }

        ControlFlow::Continue(())
    }

    fn process_file(&mut self, lb: &mut LineBuffer, path: &Path) -> ControlFlow<()> {
        let result = File::open(path).and_then(|mut file| {
            if self.writer.wants_padded_line_numbers() {
                let file_size = file.metadata().map_or(0, |m| m.len());
                self.writer.set_line_number_width(padded_width(file_size));
            }
            self.session_run(lb, path, &mut file)
        });
        self.record_result(path.as_os_str(), result)
    }

    fn record_result(&mut self, label: &OsStr, result: io::Result<bool>) -> ControlFlow<()> {
        match result {
            Ok(true) => {
                self.any_match = true;

                // In quiet mode, all we want is the exit code, which means
                // we can stop searching as soon as we see the first match.
                if self.config.quiet {
                    return ControlFlow::Break(());
                }
            }
            Ok(false) => {}
            Err(err) => self.report_read_error(label, &err),
        }

        ControlFlow::Continue(())
    }

    fn session_any_match(&self) -> bool {
        self.session_match_count > 0
    }

    fn session_can_match(&self) -> bool {
        self.config
            .max_count
            .is_none_or(|max| self.session_match_count < max)
    }

    fn session_should_continue(&self) -> bool {
        self.session_can_match() || self.session_after_remaining > 0
    }

    fn session_suppress_normal_output(&self) -> bool {
        self.config.count || self.config.files_without_match || self.session_binary_detected
    }

    fn session_needs_match_positions(&self) -> bool {
        (self.config.word_regexp
            || self.config.line_regexp
            || self.config.only_matching
            || self.config.use_color)
            && !self.session_suppress_normal_output()
    }

    /// Should the trailing `Binary file ... matches` notice be emitted?
    /// Suppressed by `-c`, `-l`, `-L`, `-q` (all folded into
    /// [`Self::binary_notice_enabled`] at construction time).
    fn session_should_emit_binary_notice(&self) -> bool {
        self.binary_notice_enabled && self.session_binary_detected && self.session_any_match()
    }

    /// Checks encoding validity for a matching line. In a unibyte locale, an encoding
    /// error marks the input binary and may stop search. In a UTF-8 locale, it withholds
    /// the line without stopping search. Returns `false` if search should terminate.
    fn session_check_encoding(&mut self, line: &[u8], withhold: &mut bool) -> bool {
        if std::str::from_utf8(line).is_err() {
            if self.withhold_encoding_errors {
                *withhold =
                    self.config.binary_mode == BinaryMode::Binary && !self.session_binary_detected;
            } else if self.config.binary_mode != BinaryMode::WithoutMatch
                && !self.session_mark_binary_if(|| true)
            {
                return false;
            }
        }
        true
    }

    /// Whether the current configuration can use the buffer-at-a-time fast
    /// path. It applies only to pure-literal patterns and the simpler output
    /// modes — anything needing match positions, context, inversion, or special
    /// binary handling falls back to the line-at-a-time [`Self::session_run`].
    fn eligible_for_fast_path(&self) -> bool {
        // On Windows the line-at-a-time path strips a trailing CR before
        // matching; the fast path mirrors that only for printed output, so a
        // literal needle still behaves the same. Nothing else differs.
        self.matcher.literal_searchers().is_some()
            && !self.config.invert_match
            && !self.config.word_regexp
            && !self.config.line_regexp
            && !self.config.only_matching
            && !self.config.use_color
            // `has_context` also covers `-C 0`, which still emits `--` separators.
            && !self.config.has_context
            && !self.config.null_data
            && self.config.binary_mode != BinaryMode::WithoutMatch
            && self.config.max_count != Some(0)
    }

    /// Buffer-at-a-time driver for literal patterns. Instead of testing every
    /// line, it scans whole chunks with a substring searcher and only locates
    /// line boundaries around the matches it finds.
    fn session_run_fast(
        &mut self,
        lb: &mut LineBuffer,
        path: &Path,
        reader: &mut File,
    ) -> io::Result<bool> {
        lb.reset();
        self.session_match_count = 0;
        self.session_last_match_end = 0;
        if self.config.quiet
            || self.config.files_with_matches
            || self.config.files_without_match
            || self.config.count
        {
            self.fast_locate(lb, path, reader)
        } else {
            self.fast_print(lb, path, reader)
        }
    }

    /// Fast path for modes that only need to know *whether* / *how many* lines
    /// match: `-c`, `-l`, `-L`, `-q`. No per-line rendering, so no line numbers,
    /// byte offsets, or binary bookkeeping are required (the count of matching
    /// lines is unaffected by binary detection, and `-l`/`-L`/`-q` list files
    /// regardless).
    fn fast_locate(
        &mut self,
        lb: &mut LineBuffer,
        path: &Path,
        reader: &mut File,
    ) -> io::Result<bool> {
        let finders = self
            .matcher
            .literal_searchers()
            .expect("eligibility guarantees literal searchers");
        let max = self.config.max_count;
        // Existence is enough for these three; only `-c` needs the full tally.
        let stop_at_first =
            self.config.quiet || self.config.files_with_matches || self.config.files_without_match;

        let mut count: u64 = 0;
        let mut matched = false;
        let mut read_error = None;
        'outer: loop {
            let (chunk, chunk_off) = match lb.read_chunk(reader) {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(err) => {
                    read_error = Some(err);
                    break;
                }
            };
            let mut p = 0;
            while p < chunk.len() {
                let Some(rel) = leftmost_match(finders, &chunk[p..]) else {
                    break;
                };
                let (_, line_end) = line_bounds(chunk, p + rel);
                count += 1;
                matched = true;
                // Each line counts once: resume past this line's terminator.
                p = line_end + 1;
                self.session_last_match_end = chunk_off + p as u64;
                // Stop as soon as the limit is reached: reading on would block
                // on input that stays open, such as a pipe from `tail -f`.
                if stop_at_first || max.is_some_and(|mx| count >= mx) {
                    break 'outer;
                }
            }
        }

        self.session_match_count = count;
        if let Some(err) = read_error {
            self.report_read_error(path.as_os_str(), &err);
        }

        // `-l`/`-L` take precedence over `-c`, matching the line-at-a-time path.
        if self.config.quiet {
            // Exit status only.
        } else if self.config.files_with_matches {
            if matched {
                self.writer.write_filename(path)?;
            }
        } else if self.config.files_without_match {
            if !matched {
                self.writer.write_filename(path)?;
            }
        } else if self.config.count {
            self.writer.write_count(count, path)?;
        }
        Ok(matched)
    }

    /// Fast path that prints whole matching lines (optionally with `-n`, `-b`,
    /// filename prefixes, `-m`). Binary files are detected per chunk and reported
    /// with the usual notice instead of dumping their lines.
    fn fast_print(
        &mut self,
        lb: &mut LineBuffer,
        path: &Path,
        reader: &mut File,
    ) -> io::Result<bool> {
        let finders = self
            .matcher
            .literal_searchers()
            .expect("eligibility guarantees literal searchers");
        let max = self.config.max_count;
        let want_lineno = self.config.line_number;
        let detect_binary = self.config.binary_mode != BinaryMode::Text;
        let notice_enabled = self.binary_notice_enabled;

        let mut count: u64 = 0;
        let mut matched = false;
        let mut binary = false;
        // A matching line was withheld for not being valid UTF-8.
        let mut encoding_error = false;
        // Number of terminators in all previously consumed chunks (for `-n`).
        let mut base_lines: u64 = 0;

        // Set once `-m` is satisfied, so no further input is read.
        let mut reached_max = false;

        'outer: while let Some((chunk, chunk_off)) = lb.read_chunk(reader)? {
            let mut p = 0;
            // NUL scanned up to here; terminators counted up to `nl_cursor`.
            let mut nul_scanned = 0;
            let mut nl_cursor = 0;
            let mut nl_before = 0u64;

            while p < chunk.len() {
                let Some(rel) = leftmost_match(finders, &chunk[p..]) else {
                    break;
                };
                let (line_beg, line_end) = line_bounds(chunk, p + rel);

                // A NUL anywhere up to this line marks the file binary.
                if detect_binary && !binary {
                    if memchr(0, &chunk[nul_scanned..line_end]).is_some() {
                        binary = true;
                    }
                    nul_scanned = line_end;
                }

                let line = &chunk[line_beg..line_end];
                #[cfg(windows)]
                let line = if self.config.strip_cr && line.last() == Some(&b'\r') {
                    &line[..line.len() - 1]
                } else {
                    line
                };

                let encoding_error_line =
                    detect_binary && !binary && std::str::from_utf8(line).is_err();
                if encoding_error_line && !self.withhold_encoding_errors {
                    binary = true;
                }

                if binary {
                    // First match in a binary file: stop and emit the notice
                    // once at the end instead of dumping the line.
                    matched = true;
                    break 'outer;
                }

                // An invalid-UTF-8 matching line is withheld, but the search
                // goes on and the notice is emitted once at the end.
                if encoding_error_line {
                    encoding_error = true;
                } else {
                    let line_number = if want_lineno {
                        nl_before += count_terminators(&chunk[nl_cursor..line_beg]);
                        nl_cursor = line_beg;
                        base_lines + nl_before + 1
                    } else {
                        0
                    };
                    self.writer.write_line(
                        &LineView {
                            line,
                            line_number,
                            byte_offset: chunk_off + line_beg as u64,
                            is_match: true,
                            match_positions: &[],
                        },
                        path,
                    )?;
                }
                count += 1;
                matched = true;
                p = line_end + 1;
                self.session_last_match_end = chunk_off + p as u64;
                if max.is_some_and(|mx| count >= mx) {
                    reached_max = true;
                    break;
                }
            }

            // Carry NUL detection and the line tally across the chunk boundary.
            if detect_binary && !binary && memchr(0, &chunk[nul_scanned..]).is_some() {
                binary = true;
            }
            if want_lineno {
                base_lines += nl_before + count_terminators(&chunk[nl_cursor..]);
            }
            if reached_max {
                break;
            }
        }

        self.session_match_count = count;

        if (binary || encoding_error) && notice_enabled && matched {
            self.writer.report_binary_match(path);
        }
        Ok(matched)
    }

    fn session_run(
        &mut self,
        lb: &mut LineBuffer,
        path: &Path,
        reader: &mut File,
    ) -> io::Result<bool> {
        if self.eligible_for_fast_path() {
            return self.session_run_fast(lb, path, reader);
        }

        // Reset all session (per-file) state.
        self.session_context_buf.clear();
        self.session_match_count = 0;
        self.session_after_remaining = 0;
        self.session_last_printed_line = 0;
        self.session_binary_detected = false;
        self.session_encoding_error = false;
        self.session_last_match_end = 0;
        lb.reset();

        let mut line_number: u64 = 0;
        let mut read_error = None;

        loop {
            let (line, line_start) = match lb.read_line(reader) {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(err) => {
                    read_error = Some(err);
                    break;
                }
            };
            line_number += 1;
            // Offset of the next line. A final line without a terminator makes
            // this one byte past the input, which reads the same as its end.
            let after_line = line_start + line.len() as u64 + 1;

            // Handle `-U, --binary` On Windows.
            #[cfg(windows)]
            let line =
                if self.config.strip_cr && !self.config.null_data && line.last() == Some(&b'\r') {
                    &line[..line.len() - 1]
                } else {
                    line
                };

            // Any null byte flips us into binary mode.
            if !self.session_mark_binary_if(|| memchr(0, line).is_some()) {
                return Ok(false);
            }

            if let Some(positions) = self.session_match_line(line)? {
                let mut withhold = false;
                if !self.session_check_encoding(line, &mut withhold) {
                    return Ok(false);
                }
                self.session_encoding_error |= withhold;

                self.session_last_match_end = after_line;

                // Print the match and context, and update session state accordingly.
                if !self.session_handle_match(
                    path,
                    line_number,
                    line_start,
                    line,
                    &positions,
                    withhold,
                )? {
                    return Ok(true);
                }

                if self.session_should_emit_binary_notice() {
                    self.writer.report_binary_match(path);
                    return Ok(true);
                }
            } else {
                self.session_handle_nonmatch(path, line_number, line_start, line)?;
            }

            if !self.session_should_continue() {
                break;
            }
        }

        if let Some(err) = read_error {
            self.report_read_error(path.as_os_str(), &err);
        }
        self.session_finalize(path)
    }

    /// Report an error opening or reading `label`. A read error ends the file
    /// like end of input does: it is reported right away, and the lines read so far still count, so `-c` prints the count
    /// and `-L` the name, as GNU grep does.
    fn report_read_error(&mut self, label: &OsStr, err: &io::Error) {
        self.had_error = true;
        self.writer.report_io_error(label, err);
    }

    /// Mark the file as binary when `predicate` returns true.
    #[inline(always)]
    fn session_mark_binary_if(&mut self, predicate: impl FnOnce() -> bool) -> bool {
        if self.session_binary_detected || self.config.binary_mode == BinaryMode::Text {
            return true;
        }
        if !predicate() {
            return true;
        }
        self.session_binary_detected = true;
        self.config.binary_mode != BinaryMode::WithoutMatch
    }

    fn session_match_line(&self, line: &[u8]) -> io::Result<Option<Vec<(usize, usize)>>> {
        if !self.session_can_match() {
            Ok(None)
        } else if self.session_needs_match_positions() {
            self.matcher.match_line(line)
        } else {
            self.matcher.is_match(line)
        }
    }

    /// Returns false if this file's search is complete (e.g. `-q`, `-l`, `-L`).
    fn session_handle_match(
        &mut self,
        path: &Path,
        line_number: u64,
        byte_offset: u64,
        line: &[u8],
        positions: &[(usize, usize)],
        withhold: bool,
    ) -> io::Result<bool> {
        self.session_match_count += 1;

        if self.config.quiet {
            return Ok(false);
        }
        if self.config.files_with_matches {
            self.writer.write_filename(path)?;
            return Ok(false);
        }
        if self.config.files_without_match {
            return Ok(false);
        }

        if !self.session_suppress_normal_output() {
            self.session_write_match_with_context(
                path,
                &LineView {
                    line,
                    line_number,
                    byte_offset,
                    is_match: true,
                    match_positions: positions,
                },
                withhold,
            )?;
        }

        if !withhold {
            self.session_after_remaining = self.config.after_context;
        }
        Ok(true)
    }

    fn session_handle_nonmatch(
        &mut self,
        path: &Path,
        line_number: u64,
        byte_offset: u64,
        line: &[u8],
    ) -> io::Result<()> {
        if self.session_after_remaining > 0 {
            if !self.session_suppress_normal_output() {
                self.writer.write_line(
                    &LineView {
                        line,
                        line_number,
                        byte_offset,
                        is_match: false,
                        match_positions: &[],
                    },
                    path,
                )?;
                self.session_last_printed_line = line_number;
            }
            self.session_after_remaining -= 1;
        } else if self.config.before_context > 0
            && self.session_can_match()
            && !self.session_suppress_normal_output()
        {
            self.session_context_buf
                .push(line, line_number, byte_offset);
        }
        Ok(())
    }

    /// Write `view` preceded by its pending before-context. With `withhold`
    /// only the context is written, not the line itself.
    fn session_write_match_with_context(
        &mut self,
        path: &Path,
        view: &LineView<'_>,
        withhold: bool,
    ) -> io::Result<()> {
        let last_printed_line = self.session_last_printed_line;
        let mut context = self.session_context_buf.drain_iter().peekable();

        while context
            .peek()
            .is_some_and(|ctx| ctx.line_number <= last_printed_line)
        {
            context.next();
        }

        let group_start_line = context
            .peek()
            .map_or(view.line_number, |ctx| ctx.line_number);

        // Group separator between non-adjacent groups.
        // `last_printed_line == 0` means we haven't printed anything yet.
        //   = first group = skip the separator
        if self.config.has_context
            && last_printed_line > 0
            && group_start_line > last_printed_line + 1
        {
            self.writer.write_group_separator()?;
        }

        for ctx in context {
            self.writer.write_line(&ctx.view(), path)?;
            self.session_last_printed_line = ctx.line_number;
        }

        if withhold {
            return Ok(());
        }
        self.writer.write_line(view, path)?;
        self.session_last_printed_line = view.line_number;
        Ok(())
    }

    /// End-of-file bookkeeping: count / `-L` / binary notice.
    fn session_finalize(&mut self, path: &Path) -> io::Result<bool> {
        if !self.config.quiet {
            if self.config.count
                && !self.config.files_with_matches
                && !self.config.files_without_match
            {
                self.writer.write_count(self.session_match_count, path)?;
            }
            if self.config.files_without_match && !self.session_any_match() {
                self.writer.write_filename(path)?;
            }
            if self.session_should_emit_binary_notice()
                || (self.binary_notice_enabled && self.session_encoding_error)
            {
                self.writer.report_binary_match(path);
            }
        }
        Ok(self.session_any_match())
    }

    fn strip_dot_prefix(path: &Path) -> &Path {
        let bytes = path.as_os_str().as_encoded_bytes();

        #[cfg(windows)]
        let bytes = bytes
            .strip_prefix(b".\\")
            .or_else(|| bytes.strip_prefix(b"./"))
            .unwrap_or(bytes);

        #[cfg(not(windows))]
        let bytes = bytes.strip_prefix(b"./").unwrap_or(bytes);

        // SAFETY: We sliced off a pure ASCII prefix off of `path`.
        Path::new(unsafe { OsStr::from_encoded_bytes_unchecked(bytes) })
    }

    /// Reduce a run of trailing slashes on a directory operand to a single
    /// slash, as GNU grep does, so `tree//` walks as `tree/sub/...` rather
    /// than `tree//sub/...`. Slashes inside the operand are left alone, and
    /// so is an operand made only of slashes.
    fn trim_trailing_slashes(path: &Path) -> &Path {
        let bytes = path.as_os_str().as_encoded_bytes();
        let keep = match bytes.iter().rposition(|&b| b != b'/') {
            // Keep the last non-slash byte plus at most one slash after it.
            Some(last) => bytes.len().min(last + 2),
            None => bytes.len(),
        };

        // SAFETY: We only sliced off ASCII slashes from the end of `path`.
        Path::new(unsafe { OsStr::from_encoded_bytes_unchecked(&bytes[..keep]) })
    }

    fn is_special_file(path: &Path) -> bool {
        match std::fs::metadata(path) {
            Ok(m) => {
                let ft = m.file_type();
                !ft.is_file() && !ft.is_dir()
            }
            Err(_) => false,
        }
    }
}

/// Offset of the earliest occurrence of any needle in `hay`, or `None`.
fn leftmost_match(finders: &[Finder<'static>], hay: &[u8]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for finder in finders {
        if let Some(pos) = finder.find(hay) {
            best = Some(best.map_or(pos, |b| b.min(pos)));
            if best == Some(0) {
                break; // Can't start any earlier.
            }
        }
    }
    best
}

/// Count line terminators in `bytes`.
fn count_terminators(bytes: &[u8]) -> u64 {
    memchr_iter(b'\n', bytes).count() as u64
}

/// Byte range `[start, end)` of the line containing `pos` in `buf`, excluding
/// the trailing terminator. `start` follows the previous terminator (or 0);
/// `end` is the next terminator (or end of buffer).
fn line_bounds(buf: &[u8], pos: usize) -> (usize, usize) {
    let start = memrchr(b'\n', &buf[..pos]).map_or(0, |i| i + 1);
    let end = memchr(b'\n', &buf[pos..]).map_or(buf.len(), |i| pos + i);
    (start, end)
}

/// Whether the character encoding of the locale is UTF-8. With no locale set it
/// is "C", which is unibyte.
fn locale_is_utf8() -> bool {
    ctype_locale().is_some_and(|value| {
        let value = value.to_string_lossy().to_ascii_lowercase();
        value.contains("utf-8") || value.contains("utf8")
    })
}
