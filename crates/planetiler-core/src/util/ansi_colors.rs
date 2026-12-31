//! Port of `util/AnsiColors.java`: utilities for styling terminal output.
//!
//! Colors are on when stdout is a terminal or the `CI` environment variable is `true`, unless `NO_COLOR` is set
//! (<https://no-color.org/>) or `TERM=dumb`. [`set_use_colors`] overrides that (the `color` argument).

use std::io::IsTerminal;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

static USE_COLORS: LazyLock<AtomicBool> = LazyLock::new(|| {
    let var = |name| std::env::var(name).ok();
    AtomicBool::new(colors_by_default(std::io::stdout().is_terminal(), var("NO_COLOR"), var("TERM"), var("CI")))
});

fn colors_by_default(terminal: bool, no_color: Option<String>, term: Option<String>, ci: Option<String>) -> bool {
    // tests of NO_COLOR set it to "\0" to mean unset, like Java's
    let no_color = no_color.is_some_and(|v| !v.is_empty() && v != "\0");
    !no_color && term.as_deref() != Some("dumb") && (terminal || ci.as_deref() == Some("true"))
}

const COLOR_RESET: &str = "\u{1b}[0m";
const FG_RED: &str = "\u{1b}[31m";
const FG_GREEN: &str = "\u{1b}[32m";
const FG_YELLOW: &str = "\u{1b}[33m";
const FG_BLUE: &str = "\u{1b}[34m";
const REVERSE: &str = "\u{1b}[7m";
const BOLD: &str = "\u{1b}[1m";

/// Globally enable or disable colored output.
pub fn set_use_colors(colors: bool) {
    USE_COLORS.store(colors, Ordering::Relaxed);
}

/// Returns true if colored output is enabled.
pub fn use_colors() -> bool {
    USE_COLORS.load(Ordering::Relaxed)
}

fn color(fg: &str, string: &str) -> String {
    if use_colors() { format!("{fg}{string}{COLOR_RESET}") } else { string.to_string() }
}

pub fn red(string: &str) -> String {
    color(FG_RED, string)
}

pub fn green(string: &str) -> String {
    color(FG_GREEN, string)
}

pub fn yellow(string: &str) -> String {
    color(FG_YELLOW, string)
}

pub fn blue(string: &str) -> String {
    color(FG_BLUE, string)
}

pub fn red_background(string: &str) -> String {
    color(&format!("{REVERSE}{BOLD}{FG_RED}"), string)
}

pub fn green_background(string: &str) -> String {
    color(&format!("{REVERSE}{BOLD}{FG_GREEN}"), string)
}

pub fn red_bold(string: &str) -> String {
    color(&format!("{BOLD}{FG_RED}"), string)
}

pub fn green_bold(string: &str) -> String {
    color(&format!("{BOLD}{FG_GREEN}"), string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_only_for_people() {
        let some = |s: &str| Some(s.to_string());
        assert!(colors_by_default(true, None, None, None));
        assert!(colors_by_default(false, None, None, some("true")));
        assert!(colors_by_default(true, some(""), None, None));
        assert!(!colors_by_default(false, None, None, None));
        assert!(!colors_by_default(true, some("1"), None, None));
        assert!(!colors_by_default(true, None, some("dumb"), None));
    }
}
