// This file is part of the uutils grep package.
//
// For the full copyright and license information, please view the LICENSE
// file that was distributed with this source code.

#[doc(hidden)]
pub mod context_buffer;
#[doc(hidden)]
pub mod line_buffer;
#[doc(hidden)]
pub mod matcher;
mod output;
mod searcher;

use crate::line_buffer::LineBuffer;
use crate::matcher::Matcher;
use crate::output::OutputWriter;
use crate::searcher::Searcher;
use clap::builder::{EnumValueParser, PossibleValue};
use clap::{Arg, ArgAction, Command, ValueEnum};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal as _, Read};
use std::path::Path;
use uucore::error::{ExitCode, UError, UResult, USimpleError, strip_errno};
use uucore::show_warning;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[doc(hidden)]
pub enum RegexMode {
    Fixed,
    Basic,
    Extended,
    Perl,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum BinaryMode {
    Binary,
    Text,
    WithoutMatch,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ColorMode {
    Always,
    Never,
    Auto,
}

/// The `--color` arguments. Like GNU grep, accept the synonyms in any case.
impl ValueEnum for ColorMode {
    fn value_variants<'a>() -> &'a [Self] {
        &[Self::Always, Self::Never, Self::Auto]
    }

    fn to_possible_value(&self) -> Option<PossibleValue> {
        Some(match self {
            Self::Always => PossibleValue::new("always").aliases(["yes", "force"]),
            Self::Never => PossibleValue::new("never").aliases(["no", "none"]),
            Self::Auto => PossibleValue::new("auto").aliases(["tty", "if-tty"]),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum DirectoryMode {
    Read,
    Skip,
    Recurse,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum DeviceMode {
    Default,
    Read,
    Skip,
}

#[doc(hidden)]
pub struct ColorConfig<'a> {
    pub matched_selected: &'a str,
    pub matched_context: &'a str,
    pub filename: &'a str,
    pub line_number: &'a str,
    pub byte_offset: &'a str,
    pub separator: &'a str,
    pub selected_line: &'a str,
    pub context_line: &'a str,

    pub reverse_video: bool,
    pub no_erase: bool,

    /// Whether `GREP_COLOR` still sets a match color after `GREP_COLORS`.
    pub uses_grep_color: bool,
}

/// Include and exclude patterns, in command-line order. As in GNU grep, the
/// last pattern that matches a name decides. If none matches, the name is
/// skipped only when the first pattern is an include.
#[doc(hidden)]
pub struct GlobSet {
    patterns: Vec<(bool, glob::Pattern)>,
}

#[doc(hidden)]
pub struct Config<'a> {
    // Searcher
    pub directory_mode: DirectoryMode,
    pub device_mode: DeviceMode,
    pub follow_symlinks: bool,
    pub file_globs: GlobSet,
    pub exclude_dir_globs: GlobSet,
    pub label: &'a OsStr,
    #[cfg(windows)]
    pub strip_cr: bool,
    pub binary_mode: BinaryMode,
    pub max_count: Option<u64>,
    pub before_context: usize,
    pub after_context: usize,
    pub has_context: bool,

    // Matcher
    pub patterns: &'a [&'a str],
    pub regex_mode: RegexMode,
    pub ignore_case: bool,
    pub invert_match: bool,
    pub word_regexp: bool,
    pub line_regexp: bool,

    // Output
    pub quiet: bool,
    pub count: bool,
    pub show_filename: bool,
    pub files_with_matches: bool,
    pub files_without_match: bool,
    pub only_matching: bool,
    pub byte_offset: bool,
    pub line_number: bool,
    pub initial_tab: bool,
    pub null_separator: bool,
    pub null_data: bool,
    pub line_buffered: bool,
    pub no_messages: bool,
    pub group_separator: Option<&'a str>,
    pub use_color: bool,
    pub color_config: ColorConfig<'a>,
}

/// GNU grep's diagnostic for an option it does not know: the long form is
/// `grep: unrecognized option '--frobnicate'`, a short one names the first flag
/// of the cluster, `grep: invalid option -- 'j'`, then the usage and help
/// lines. The "grep: " prefix is written here — not taken from argv[0] —
/// because on Windows the invoked binary is `grep.exe` and GNU grep never
/// varies its own name in diagnostics.
fn unknown_option_diagnostic(arg: &str) -> String {
    let option = if let Some(long) = arg.strip_prefix("--") {
        format!("unrecognized option '--{long}'")
    } else {
        let flags = arg.strip_prefix('-').unwrap_or(arg);
        format!(
            "invalid option -- '{}'",
            flags.chars().next().unwrap_or('-')
        )
    };
    format!(
        "grep: {option}\nUsage: grep [OPTION]... PATTERNS [FILE]...\nTry 'grep --help' for more information.\n"
    )
}

/// A file named by `-f` or `--exclude-from` that cannot be read is a usage
/// error for GNU grep: it exits 2, unlike the exit 1 of a search that found
/// nothing.
fn read_error(label: impl std::fmt::Display, err: &std::io::Error) -> Box<dyn UError> {
    USimpleError::new(2, format!("{label}: {}", strip_errno(err)))
}

/// Read a file named by `-f` or `--exclude-from`, where `-` means standard
/// input. An unreadable file is mapped to the usage error here so both callers
/// can simply use `?`.
fn read_pattern_file(path: &OsStr) -> UResult<String> {
    let (label, contents) = if path == "-" {
        let mut buf = String::new();
        (
            std::borrow::Cow::Borrowed("(standard input)"),
            std::io::stdin().read_to_string(&mut buf).map(|_| buf),
        )
    } else {
        (path.to_string_lossy(), std::fs::read_to_string(path))
    };
    contents.map_err(|err| read_error(label, &err))
}

#[uucore::main(no_signals)]
pub fn uumain(args: impl uucore::Args) -> UResult<()> {
    let args: Vec<_> = expand_num_shorthand(args).into_iter().collect();
    // An unknown option gets GNU grep's own diagnostic: one line naming the
    // option, then the usage and help lines, exit status 2 (#214). Everything
    // else keeps the general clap handling.
    let matches = match uu_app().try_get_matches_from(args.iter().cloned()) {
        Ok(matches) => matches,
        Err(err) if err.kind() == clap::error::ErrorKind::UnknownArgument => {
            match err.get(clap::error::ContextKind::InvalidArg) {
                Some(clap::error::ContextValue::String(arg)) => {
                    // clap reports a long option shorn of its `=value`; GNU
                    // quotes the whole argument as typed.
                    let full = if arg.starts_with("--") {
                        args.iter()
                            .map(std::ffi::OsStr::new)
                            .find_map(|a| {
                                let a = a.to_string_lossy();
                                a.starts_with(arg.as_str()).then(|| a.into_owned())
                            })
                            .unwrap_or_else(|| arg.clone())
                    } else {
                        arg.clone()
                    };
                    // The diagnostic is written by hand with grep's own
                    // "grep: " prefix, the way the rest of grep's messages
                    // are, so it stays "grep:" on Windows too, where
                    // argv[0]-derived util_name() would say "grep.exe:".
                    // ExitCode(2) prints nothing more and sets the status.
                    eprint!("{}", unknown_option_diagnostic(&full));
                    return Err(ExitCode::new(2));
                }
                _ => uucore::clap_localization::handle_clap_result_with_exit_code(
                    uu_app(),
                    args.iter().cloned(),
                    2,
                )?,
            }
        }
        Err(_) => uucore::clap_localization::handle_clap_result_with_exit_code(
            uu_app(),
            args.iter().cloned(),
            2,
        )?,
    };

    // GNU grep ignores a malformed legacy match color without a warning.
    let grep_color = std::env::var("GREP_COLOR")
        .ok()
        .filter(|value| is_color_value(value))
        .unwrap_or_default();
    let grep_colors = std::env::var("GREP_COLORS").unwrap_or_default();

    let patterns_or_files: Vec<_> = matches
        .get_many::<OsString>("patterns_or_files")
        .map_or(Default::default(), |v| v.collect());
    let extended_regexp = matches.get_flag("extended_regexp");
    let fixed_strings = matches.get_flag("fixed_strings");
    let basic_regexp = matches.get_flag("basic_regexp");
    let perl_regexp = matches.get_flag("perl_regexp");
    let regexp = matches.get_many::<String>("regexp").unwrap_or_default();
    let file_pattern = matches
        .get_many::<OsString>("file_pattern")
        .unwrap_or_default();
    let ignore_case = matches.get_flag("ignore_case");
    let word_regexp = matches.get_flag("word_regexp");
    let line_regexp = matches.get_flag("line_regexp");
    let null_data = matches.get_flag("null_data");
    let no_messages = matches.get_flag("no_messages");
    let invert_match = matches.get_flag("invert_match");
    let max_count = matches.get_one::<u64>("max_count").copied();
    let byte_offset = matches.get_flag("byte_offset");
    let line_number = matches.get_flag("line_number");
    let stdout_is_terminal = std::io::stdout().is_terminal();
    let line_buffered = matches.get_flag("line_buffered") || stdout_is_terminal;
    let with_filename = matches.get_flag("with_filename");
    let no_filename = matches.get_flag("no_filename");
    let label = matches
        .get_one::<OsString>("label")
        .map_or_else(|| OsStr::new("(standard input)"), |s| s.as_os_str());
    let only_matching = matches.get_flag("only_matching");
    let quiet = matches.get_flag("quiet");
    let binary_files = matches
        .get_one::<String>("binary_files")
        .map(String::as_str);
    let text = matches.get_flag("text");
    let skip_binary = matches.get_flag("skip_binary");
    let directories = matches.get_one::<String>("directories").map(String::as_str);
    let devices = matches.get_one::<String>("devices").map(String::as_str);
    let recursive = matches.get_flag("recursive");
    let dereference_recursive = matches.get_flag("dereference_recursive");
    let exclude_dir = matches
        .get_many::<String>("exclude_dir")
        .unwrap_or_default();
    let files_without_match = matches.get_flag("files_without_match");
    let files_with_matches = matches.get_flag("files_with_matches");
    let count = matches.get_flag("count");
    let initial_tab = matches.get_flag("initial_tab");
    let null = matches.get_flag("null");
    let before_context = matches.get_one::<usize>("before_context").copied();
    let after_context = matches.get_one::<usize>("after_context").copied();
    let context = matches.get_one::<usize>("context").copied();
    let group_separator = matches
        .get_one::<String>("group_separator")
        .map_or("--", |s| s.as_str());
    let no_group_separator = matches.get_flag("no_group_separator");
    // Color output requires an explicit --color option.
    let color = matches
        .get_one::<ColorMode>("color")
        .copied()
        .unwrap_or(ColorMode::Never);
    #[cfg(windows)]
    let binary = matches.get_flag("binary");

    let matcher_mode_count = [extended_regexp, fixed_strings, basic_regexp, perl_regexp]
        .into_iter()
        .filter(|matched| *matched)
        .count();
    if matcher_mode_count > 1 {
        return Err(USimpleError::new(
            2,
            "conflicting matchers specified".to_string(),
        ));
    }

    // With -e/-f given, ALL positionals are files.
    let has_explicit_patterns = regexp.len() != 0 || file_pattern.len() != 0;
    let (positional_pattern, file_args) = if has_explicit_patterns {
        (None, &patterns_or_files[..])
    } else {
        patterns_or_files
            .split_first()
            .map_or((None, &[][..]), |(p, rest)| (Some(*p), rest))
    };

    // An empty pattern set is a usage error only when no explicit pattern source was
    // given (`-e` / `-f`). An empty `-f` file is legitimate and simply matches nothing.
    let mut pattern_strings = Vec::new();
    let mut patterns = Vec::new();
    {
        for expr in regexp {
            for line in expr.split('\n') {
                patterns.push(line);
            }
        }

        for path in file_pattern {
            pattern_strings.push(read_pattern_file(path)?);
        }
        for contents in &pattern_strings {
            if !contents.is_empty() {
                let body = contents.strip_suffix('\n').unwrap_or(contents);
                for line in body.split('\n') {
                    patterns.push(line);
                }
            }
        }

        if let Some(pos) = positional_pattern {
            let pat = pos
                .to_str()
                .ok_or_else(|| USimpleError::new(2, "pattern must be valid UTF-8".to_string()))?;
            for line in pat.split('\n') {
                patterns.push(line);
            }
        }
    }
    if patterns.is_empty() && !has_explicit_patterns {
        return Err(USimpleError::new(
            2,
            "no PATTERN specified. Try 'grep --help' for more information.".to_string(),
        ));
    }

    // GNU grep drops exact duplicate patterns before choosing the matcher,
    // so `-P -e foo -e foo` is still a single pattern.
    {
        let mut seen = HashSet::new();
        patterns.retain(|pattern| seen.insert(*pattern));
    }

    // GNU grep's PCRE backend (-P) supports only a single pattern.
    if perl_regexp && patterns.len() > 1 {
        return Err(USimpleError::new(
            2,
            "the -P option only supports a single pattern".to_string(),
        ));
    }

    // Decoded options into enums
    let regex_mode = if fixed_strings {
        RegexMode::Fixed
    } else if extended_regexp {
        RegexMode::Extended
    } else if perl_regexp {
        RegexMode::Perl
    } else {
        RegexMode::Basic
    };
    let directory_mode = if recursive || dereference_recursive {
        DirectoryMode::Recurse
    } else {
        match directories {
            Some("skip") => DirectoryMode::Skip,
            Some("recurse") => DirectoryMode::Recurse,
            _ => DirectoryMode::Read,
        }
    };
    let binary_mode = if text {
        BinaryMode::Text
    } else if skip_binary {
        BinaryMode::WithoutMatch
    } else {
        match binary_files {
            Some("text") => BinaryMode::Text,
            Some("without-match") => BinaryMode::WithoutMatch,
            _ => BinaryMode::Binary,
        }
    };
    let device_mode = match devices {
        Some("read") => DeviceMode::Read,
        Some("skip") => DeviceMode::Skip,
        _ => DeviceMode::Default,
    };
    let (before_context, after_context, has_context) = {
        // "-o" overrides any context arguments
        if only_matching {
            (0, 0, false)
        } else {
            let fallback = context.unwrap_or(0);
            let before = before_context.unwrap_or(fallback);
            let after = after_context.unwrap_or(fallback);
            let has = context.is_some() || before_context.is_some() || after_context.is_some();

            (before, after, has)
        }
    };
    // --include, --exclude and --exclude-from in command-line order.
    let mut globs: Vec<(usize, bool, String)> = Vec::new();
    for (include, id) in [(true, "include"), (false, "exclude")] {
        if let (Some(values), Some(indices)) =
            (matches.get_many::<String>(id), matches.indices_of(id))
        {
            globs.extend(indices.zip(values).map(|(i, v)| (i, include, v.clone())));
        }
    }
    if let (Some(paths), Some(indices)) = (
        matches.get_many::<OsString>("exclude_from"),
        matches.indices_of("exclude_from"),
    ) {
        for (i, path) in indices.zip(paths) {
            let contents = read_pattern_file(path)?;
            for line in contents.lines() {
                let trimmed = line.trim_end();
                if !trimmed.is_empty() {
                    globs.push((i, false, trimmed.to_string()));
                }
            }
        }
    }
    globs.sort_by_key(|(i, _, _)| *i);
    let mut file_globs = GlobSet::with_capacity(globs.len());
    for (_, include, pattern) in &globs {
        file_globs.add(*include, pattern)?;
    }
    let exclude_dir_globs = {
        let mut patterns = GlobSet::with_capacity(exclude_dir.len());
        for pattern in exclude_dir {
            // GNU grep ignores trailing slashes in --exclude-dir (NEWS 2.19),
            // because the match is against the directory's bare name.
            let normalized = pattern.trim_end_matches('/');
            let pattern = if normalized.is_empty() {
                pattern.as_str()
            } else {
                normalized
            };
            patterns.add(false, pattern)?;
        }
        patterns
    };
    let show_filename = if with_filename {
        true
    } else if no_filename {
        false
    } else {
        match file_args {
            [] => directory_mode == DirectoryMode::Recurse,
            [one] if one.to_str() != Some("-") => {
                directory_mode == DirectoryMode::Recurse && Path::new(one).is_dir()
            }
            [_] => false,
            _ => true,
        }
    };
    let group_separator = (!no_group_separator).then_some(group_separator);
    let use_color = match color {
        ColorMode::Always => true,
        ColorMode::Never => false,
        // On Windows, an unset TERM allows color support, matching anstyle-query.
        ColorMode::Auto => {
            stdout_is_terminal
                && match std::env::var_os("TERM") {
                    Some(term) => term != "dumb",
                    None => cfg!(windows),
                }
        }
    };
    let color_config = ColorConfig::from_env(&grep_color, &grep_colors);
    // GNU grep treats GREP_COLOR as deprecated: when color output is active and
    // GREP_COLORS leaves it in charge of a match color, warn and point users at
    // the GREP_COLORS 'mt' capability.
    let warn_grep_color = use_color && color_config.uses_grep_color;

    let config = Config {
        // Searcher
        directory_mode,
        device_mode,
        follow_symlinks: dereference_recursive,
        file_globs,
        exclude_dir_globs,
        label,
        #[cfg(windows)]
        strip_cr: !binary,
        binary_mode,
        max_count,
        before_context,
        after_context,
        has_context,

        // Matcher
        patterns: &patterns,
        regex_mode,
        ignore_case,
        invert_match,
        word_regexp,
        line_regexp,

        // Output
        quiet,
        count,
        show_filename,
        files_with_matches,
        files_without_match,
        only_matching,
        byte_offset,
        line_number,
        initial_tab,
        null_separator: null,
        null_data,
        line_buffered,
        no_messages,
        group_separator,
        use_color,
        color_config,
    };

    let matcher = Matcher::compile(&config)?;

    // With -m 0, an empty pattern list, or -v and an empty pattern, no line can be
    // selected, so GNU grep exits as "no match" without opening any file.
    // -L still has to list every file (and report the ones it cannot read), so it
    // goes on searching.
    let nothing_selectable = config.max_count == Some(0)
        || (patterns.is_empty() && !invert_match)
        || (invert_match && patterns.iter().any(|pattern| pattern.is_empty()));
    if nothing_selectable && !files_without_match {
        return Err(ExitCode::new(1));
    }

    if warn_grep_color {
        show_warning!("GREP_COLOR='{grep_color}' is deprecated; use GREP_COLORS='mt={grep_color}'");
    }

    let writer = OutputWriter::new(&config);
    let mut searcher = Searcher::new(&config, matcher, writer);
    let mut lb = LineBuffer::new(if config.null_data { b'\0' } else { b'\n' });

    if file_args.is_empty() {
        if directory_mode != DirectoryMode::Recurse {
            _ = searcher.process_stdin(&mut lb);
        } else {
            _ = searcher.process_implicit_cwd(&mut lb);
        }
    } else {
        for f in file_args {
            let cf = if f.to_str() == Some("-") {
                searcher.process_stdin(&mut lb)
            } else {
                searcher.process_path(&mut lb, Path::new(f))
            };
            if cf.is_break() {
                break;
            }
        }
    }

    searcher.finish()
}

pub fn uu_app() -> Command {
    Command::new("grep")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Search for PATTERNS in each FILE.")
        .disable_help_flag(true)
        .disable_version_flag(true)
        // GNU grep accepts repeated options (booleans are idempotent, value
        // options take the last); make clap replace rather than error. Args
        // with ArgAction::Append (e.g. -e/-f/--include) still accumulate.
        .args_override_self(true)
        // Like getopt_long, accept any unambiguous prefix of a long option.
        .infer_long_args(true)
        .after_help(
            "When FILE is '-', read standard input.  If no FILE is given, read standard \
             input, but with -r, recursively search the working directory instead.  With \
             fewer than two FILEs, assume -h.  Exit status is 0 if any line is selected, \
             1 otherwise; if any error occurs and -q is not given, the exit status is 2.",
        )
        .arg(
            Arg::new("patterns_or_files")
                .help("Pattern (if no -e/-f) followed by files to search")
                .index(1)
                .num_args(0..)
                .value_parser(clap::value_parser!(OsString)),
        )
        .arg(
            Arg::new("extended_regexp")
                .short('E')
                .long("extended-regexp")
                .help("PATTERNS are extended regular expressions")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("fixed_strings")
                .short('F')
                .long("fixed-strings")
                .help("PATTERNS are strings")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("basic_regexp")
                .short('G')
                .long("basic-regexp")
                .help("PATTERNS are basic regular expressions")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("perl_regexp")
                .short('P')
                .long("perl-regexp")
                .help("PATTERNS are Perl regular expressions")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("regexp")
                .short('e')
                .long("regexp")
                .value_name("PATTERNS")
                .help("use PATTERNS for matching")
                .action(ArgAction::Append)
                .allow_hyphen_values(true),
        )
        .arg(
            Arg::new("file_pattern")
                .short('f')
                .long("file")
                .value_name("FILE")
                .value_parser(clap::builder::ValueParser::os_string())
                .help("take PATTERNS from FILE")
                .action(ArgAction::Append)
                .allow_hyphen_values(true),
        )
        .arg(
            Arg::new("ignore_case")
                .short('i')
                .long("ignore-case")
                .short_alias('y')
                .help("ignore case distinctions in patterns and data")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("no_ignore_case")
                .long("no-ignore-case")
                .help("do not ignore case distinctions (default)")
                .action(ArgAction::SetTrue)
                .overrides_with("ignore_case"),
        )
        .arg(
            Arg::new("word_regexp")
                .short('w')
                .long("word-regexp")
                .help("match only whole words")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("line_regexp")
                .short('x')
                .long("line-regexp")
                .help("match only whole lines")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("null_data")
                .short('z')
                .long("null-data")
                .help("a data line ends in 0 byte, not newline")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("no_messages")
                .short('s')
                .long("no-messages")
                .help("suppress error messages")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("invert_match")
                .short('v')
                .long("invert-match")
                .help("select non-matching lines")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("version")
                .short('V')
                .long("version")
                .help("display version information and exit")
                .action(ArgAction::Version),
        )
        .arg(
            Arg::new("help")
                .long("help")
                .help("display this help text and exit")
                .action(ArgAction::Help),
        )
        .arg(
            Arg::new("max_count")
                .short('m')
                .long("max-count")
                .value_name("NUM")
                .help("stop after NUM selected lines")
                .value_parser(clap::value_parser!(u64)),
        )
        .arg(
            Arg::new("byte_offset")
                .short('b')
                .long("byte-offset")
                .help("print the byte offset with output lines")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("line_number")
                .short('n')
                .long("line-number")
                .help("print line number with output lines")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("line_buffered")
                .long("line-buffered")
                .help("flush output on every line")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("with_filename")
                .short('H')
                .long("with-filename")
                .help("print file name with output lines")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("no_filename")
                .short('h')
                .long("no-filename")
                .help("suppress the file name prefix on output")
                .action(ArgAction::SetTrue)
                .overrides_with("with_filename"),
        )
        .arg(
            Arg::new("label")
                .long("label")
                .value_name("LABEL")
                .value_parser(clap::builder::ValueParser::os_string())
                .help("use LABEL as the standard input file name prefix")
                .allow_hyphen_values(true),
        )
        .arg(
            Arg::new("only_matching")
                .short('o')
                .long("only-matching")
                .help("show only nonempty parts of lines that match")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("quiet")
                .short('q')
                .long("quiet")
                .alias("silent")
                .help("suppress all normal output")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("binary_files")
                .long("binary-files")
                .value_name("TYPE")
                .help("assume that binary files are TYPE; TYPE is 'binary', 'text', or 'without-match'")
                .value_parser(["binary", "text", "without-match"]),
        )
        .arg(
            Arg::new("text")
                .short('a')
                .long("text")
                .help("equivalent to --binary-files=text")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("skip_binary")
                .short('I')
                .help("equivalent to --binary-files=without-match")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("directories")
                .short('d')
                .long("directories")
                .value_name("ACTION")
                .help("how to handle directories; ACTION is 'read', 'recurse', or 'skip'")
                .value_parser(["read", "skip", "recurse"]),
        )
        .arg(
            Arg::new("devices")
                .short('D')
                .long("devices")
                .value_name("ACTION")
                .help("how to handle devices, FIFOs and sockets; ACTION is 'read' or 'skip'")
                .value_parser(["read", "skip"]),
        )
        .arg(
            Arg::new("recursive")
                .short('r')
                .long("recursive")
                .help("like --directories=recurse")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("dereference_recursive")
                .short('R')
                .long("dereference-recursive")
                .help("likewise, but follow all symlinks")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("include")
                .long("include")
                .value_name("GLOB")
                .help("search only files that match GLOB (a file pattern)")
                .action(ArgAction::Append)
                .allow_hyphen_values(true),
        )
        .arg(
            Arg::new("exclude")
                .long("exclude")
                .value_name("GLOB")
                .help("skip files that match GLOB")
                .action(ArgAction::Append)
                .allow_hyphen_values(true),
        )
        .arg(
            Arg::new("exclude_from")
                .long("exclude-from")
                .value_name("FILE")
                .value_parser(clap::builder::ValueParser::os_string())
                .help("skip files that match any file pattern from FILE")
                .action(ArgAction::Append)
                .allow_hyphen_values(true),
        )
        .arg(
            Arg::new("exclude_dir")
                .long("exclude-dir")
                .value_name("GLOB")
                .help("skip directories that match GLOB")
                .action(ArgAction::Append)
                .allow_hyphen_values(true),
        )
        .arg(
            Arg::new("files_without_match")
                .short('L')
                .long("files-without-match")
                .help("print only names of FILEs with no selected lines")
                .action(ArgAction::SetTrue)
                .overrides_with("files_with_matches"),
        )
        .arg(
            Arg::new("files_with_matches")
                .short('l')
                .long("files-with-matches")
                .help("print only names of FILEs with selected lines")
                .action(ArgAction::SetTrue)
                .overrides_with("files_without_match"),
        )
        .arg(
            Arg::new("count")
                .short('c')
                .long("count")
                .help("print only a count of selected lines per FILE")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("initial_tab")
                .short('T')
                .long("initial-tab")
                .help("make tabs line up (if needed)")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("null")
                .short('Z')
                .long("null")
                .help("print 0 byte after FILE name")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("before_context")
                .short('B')
                .long("before-context")
                .value_name("NUM")
                .help("print NUM lines of leading context")
                .value_parser(clap::value_parser!(usize)),
        )
        .arg(
            Arg::new("after_context")
                .short('A')
                .long("after-context")
                .value_name("NUM")
                .help("print NUM lines of trailing context")
                .value_parser(clap::value_parser!(usize)),
        )
        .arg(
            Arg::new("context")
                .short('C')
                .long("context")
                .value_name("NUM")
                .help("print NUM lines of output context")
                .value_parser(clap::value_parser!(usize)),
        )
        .arg(
            Arg::new("group_separator")
                .long("group-separator")
                .value_name("SEP")
                .help("print SEP on line between matches with context")
                .default_value("--")
                .allow_hyphen_values(true),
        )
        .arg(
            Arg::new("no_group_separator")
                .long("no-group-separator")
                .help("do not print separator for matches with context")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("color")
                .long("color")
                .alias("colour")
                .value_name("WHEN")
                .help("use markers to highlight the matching strings; WHEN is 'always', 'never', or 'auto'")
                .value_parser(EnumValueParser::<ColorMode>::new())
                .ignore_case(true)
                .default_missing_value("auto")
                .num_args(0..=1)
                .require_equals(true),
        )
        .arg(
            Arg::new("binary")
                .short('U')
                .long("binary")
                .help("do not strip CR characters at EOL (MSDOS/Windows)")
                .action(ArgAction::SetTrue),
        )
}

/// Expand GNU grep's `-NUM` shorthand to `-C NUM`.
///
/// Note that `-a12b` means `-a -C 12 -b`.
fn expand_num_shorthand(args: impl Iterator<Item = OsString>) -> Vec<OsString> {
    const SHORT_OPTS_WITH_VALUE: &[u8] = b"efmABCDd";

    // Rebuild a single option argument out of `prefix` and `bytes`.
    fn option(prefix: &str, bytes: &[u8]) -> OsString {
        let mut buf = Vec::with_capacity(prefix.len() + bytes.len());
        buf.extend_from_slice(prefix.as_bytes());
        buf.extend_from_slice(bytes);
        // SAFETY: `bytes` is a subslice of an OsStr's encoded bytes
        // that starts and ends on ASCII code point boundary.
        unsafe { OsString::from_encoded_bytes_unchecked(buf) }
    }

    let mut out: Vec<OsString> = args.collect();
    let mut i = 1; // argv[0] is the executable name

    while i < out.len() {
        let arg = out[i].as_encoded_bytes();

        // Narrow down to `-flags` (and `--options`) and strip the leading `-` for easier matching.
        let Some(arg) = arg.strip_prefix(b"-") else {
            // Not a flag, skip.
            i += 1;
            continue;
        };

        // No more options after `--`.
        if arg == b"-" {
            break;
        }

        // Skip --long options, and the next argument if it is their value.
        if let Some(name) = arg.strip_prefix(b"-") {
            i += 1 + usize::from(long_option_takes_next_arg(name));
            continue;
        }

        // Find the first byte that isn't a plain short option: a digit to
        // translate, or a byte that claims the rest of the argument (an option
        // taking a value like -ePATTERN, or something that's no option at all).
        let Some(at) = arg
            .iter()
            .position(|b| b.is_ascii_digit() || !b.is_ascii() || SHORT_OPTS_WITH_VALUE.contains(b))
        else {
            // Plain short options only.
            i += 1;
            continue;
        };

        if !arg[at].is_ascii_digit() {
            // Nothing to rewrite. A value option with nothing
            // attached takes the next argument instead.
            let consumes_next = at + 1 == arg.len() && SHORT_OPTS_WITH_VALUE.contains(&arg[at]);
            i += 1 + usize::from(consumes_next);
            continue;
        }

        // Translate -aNUMb to -a -C NUM -b. option() only deals with ASCII and
        // we don't need to deal with anything else either, so the translation
        // stops at the byte that claims the rest of the argument.
        let end = arg[at..]
            .iter()
            .position(|b| !b.is_ascii() || SHORT_OPTS_WITH_VALUE.contains(b))
            .map_or(arg.len(), |n| at + n);
        let (options, rest) = arg.split_at(end);
        let consumes_next = rest.len() == 1 && SHORT_OPTS_WITH_VALUE.contains(&rest[0]);
        let mut expanded = Vec::with_capacity(options.len() + 1);

        for chunk in options.chunk_by(|a, b| a.is_ascii_digit() == b.is_ascii_digit()) {
            let prefix = if chunk[0].is_ascii_digit() { "-C" } else { "-" };
            expanded.push(option(prefix, chunk));
        }

        // The tail holds the value option with its value, if any.
        if !rest.is_empty() {
            expanded.push(option("-", rest));
        }

        let len = expanded.len();
        out.splice(i..=i, expanded);
        i += len + usize::from(consumes_next);
    }

    out
}

/// Every long option with its aliases, and whether it reads its value from the
/// next argument. Keep in sync with `uu_app()`; `long_option_table_matches_uu_app`
/// checks it.
const LONG_OPTS: &[(&[&str], bool)] = &[
    (&["extended-regexp"], false),
    (&["fixed-strings"], false),
    (&["basic-regexp"], false),
    (&["perl-regexp"], false),
    (&["regexp"], true),
    (&["file"], true),
    (&["ignore-case"], false),
    (&["no-ignore-case"], false),
    (&["word-regexp"], false),
    (&["line-regexp"], false),
    (&["null-data"], false),
    (&["no-messages"], false),
    (&["invert-match"], false),
    (&["version"], false),
    (&["help"], false),
    (&["max-count"], true),
    (&["byte-offset"], false),
    (&["line-number"], false),
    (&["line-buffered"], false),
    (&["with-filename"], false),
    (&["no-filename"], false),
    (&["label"], true),
    (&["only-matching"], false),
    (&["quiet", "silent"], false),
    (&["binary-files"], true),
    (&["text"], false),
    (&["directories"], true),
    (&["devices"], true),
    (&["recursive"], false),
    (&["dereference-recursive"], false),
    (&["include"], true),
    (&["exclude"], true),
    (&["exclude-from"], true),
    (&["exclude-dir"], true),
    (&["files-without-match"], false),
    (&["files-with-matches"], false),
    (&["count"], false),
    (&["initial-tab"], false),
    (&["null"], false),
    (&["before-context"], true),
    (&["after-context"], true),
    (&["context"], true),
    (&["group-separator"], true),
    (&["no-group-separator"], false),
    (&["color", "colour"], false),
    (&["binary"], false),
];

/// Whether the long option `name` (the part after `--`) reads its value from
/// the next argument. `name` may be abbreviated the way clap's
/// `infer_long_args` resolves it: an exact name wins, otherwise the prefix must
/// select a single option. Anything clap will reject is reported as `false`.
fn long_option_takes_next_arg(name: &[u8]) -> bool {
    let starts_with_name = |opt: &&str| opt.as_bytes().starts_with(name);
    if let Some((_, takes_value)) = LONG_OPTS
        .iter()
        .find(|(names, _)| names.iter().any(|n| n.as_bytes() == name))
    {
        return *takes_value;
    }
    let mut prefixed = LONG_OPTS
        .iter()
        .filter(|(names, _)| names.iter().any(starts_with_name));
    match (prefixed.next(), prefixed.next()) {
        (Some((_, takes_value)), None) => *takes_value,
        _ => false,
    }
}

impl Default for GlobSet {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobSet {
    /// Create an empty GlobSet.
    pub fn new() -> Self {
        Self {
            patterns: Vec::new(),
        }
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            patterns: Vec::with_capacity(capacity),
        }
    }

    fn add(&mut self, include: bool, pattern: &str) -> UResult<()> {
        let compiled_pattern = glob::Pattern::new(pattern)
            .map_err(|e| USimpleError::new(2, format!("invalid glob '{pattern}': {e}")))?;
        self.patterns.push((include, compiled_pattern));
        Ok(())
    }

    pub fn skips(&self, name: &OsStr) -> bool {
        let last_match = name.to_str().and_then(|name| {
            self.patterns
                .iter()
                .rev()
                .find(|(_, pattern)| pattern.matches(name))
        });
        match last_match {
            Some((include, _)) => !include,
            None => self.patterns.first().is_some_and(|(include, _)| *include),
        }
    }
}

fn is_color_value(value: &str) -> bool {
    value.bytes().all(|b| b.is_ascii_digit() || b == b';')
}

impl<'a> ColorConfig<'a> {
    fn from_env(grep_color: &'a str, grep_colors: &'a str) -> Self {
        let mut config = Self {
            matched_selected: "01;31",
            matched_context: "01;31",
            filename: "35",
            line_number: "32",
            byte_offset: "32",
            separator: "36",
            selected_line: "",
            context_line: "",
            reverse_video: false,
            no_erase: false,
            uses_grep_color: false,
        };

        // Which match colors still come from GREP_COLOR.
        let mut selected_from_grep_color = false;
        let mut context_from_grep_color = false;
        if !grep_color.is_empty() {
            config.matched_selected = grep_color;
            config.matched_context = grep_color;
            selected_from_grep_color = true;
            context_from_grep_color = true;
        }

        // GNU grep retains prior settings and stops at an empty assignment key
        // or invalid value.
        for item in grep_colors.split(':') {
            if let Some((key, value)) = item.split_once('=') {
                if key.is_empty() || !is_color_value(value) {
                    break;
                }
                match key {
                    // `mt` sets matched text in any line; equivalent to ms + mc.
                    "mt" => {
                        config.matched_selected = value;
                        config.matched_context = value;
                        selected_from_grep_color = false;
                        context_from_grep_color = false;
                    }
                    "ms" => {
                        config.matched_selected = value;
                        selected_from_grep_color = false;
                    }
                    "mc" => {
                        config.matched_context = value;
                        context_from_grep_color = false;
                    }
                    "fn" => config.filename = value,
                    "ln" => config.line_number = value,
                    "bn" => config.byte_offset = value,
                    "se" => config.separator = value,
                    "sl" => config.selected_line = value,
                    "cx" => config.context_line = value,
                    "rv" => config.reverse_video = true,
                    "ne" => config.no_erase = true,
                    _ => {}
                }
            } else {
                match item {
                    "rv" => config.reverse_video = true,
                    "ne" => config.no_erase = true,
                    _ => {}
                }
            }
        }

        config.uses_grep_color = selected_from_grep_color || context_from_grep_color;
        config
    }
}

#[cfg(test)]
mod long_option_tests {
    use super::*;

    #[test]
    fn long_option_table_matches_uu_app() {
        let app = uu_app();
        let mut expected: Vec<(Vec<&str>, bool)> = app
            .get_arguments()
            .filter_map(|arg| {
                let mut names = vec![arg.get_long()?];
                names.extend(arg.get_all_aliases().unwrap_or_default());
                let takes_value = arg.get_action().takes_values() && !arg.is_require_equals_set();
                Some((names, takes_value))
            })
            .collect();
        let mut actual: Vec<(Vec<&str>, bool)> = LONG_OPTS
            .iter()
            .map(|(names, takes_value)| (names.to_vec(), *takes_value))
            .collect();
        expected.sort_unstable();
        actual.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[test]
    fn takes_next_arg() {
        let cases: &[(&[u8], bool)] = &[
            (b"regexp", true),
            (b"reg", true),
            (b"colo", false),
            // An exact name wins over the longer option it is a prefix of.
            (b"binary", false),
            (b"binary-f", true),
            // Ambiguous prefixes and unknown names are rejected by clap.
            (b"e", false),
            (b"ex", false),
            (b"nope", false),
            (b"reg=x", false),
        ];
        for (name, expected) in cases {
            assert_eq!(long_option_takes_next_arg(name), *expected, "{name:?}");
        }
    }
}
