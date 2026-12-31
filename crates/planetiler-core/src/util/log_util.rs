//! Port of `util/LogUtil.java`: prepends `[stage] ` to log messages from the current thread.
//!
//! Java stores the stage in the SLF4J `MDC` (a thread-local map) and the log4j pattern prints it before each message.
//! Here the stage is a thread-local string, and [`fields`] is a `tracing-subscriber` field formatter that writes it
//! before each event's message:
//!
//! ```no_run
//! tracing_subscriber::fmt().fmt_fields(planetiler_core::util::log_util::fields()).init();
//! ```
//!
//! The `planetiler` binary also uses [`LogFormat`] for `H:MM:SS [stage] message` lines, and [`enabled`] so that
//! `--verbose` and `--quiet` change what gets logged.
//!
//! [`Stats::start_stage`](crate::stats::stats::Stats::start_stage) sets the stage, and
//! [`Worker`](crate::worker::worker::Worker) threads inherit the stage of the thread that started them as
//! `[parent:prefix]`, like Java.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant;

use tracing::{Level, Metadata};
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

use crate::config::arguments::Arguments;
use crate::util::ansi_colors;

/// Log target for lines shown without the time and stage, like the closing lines of a run.
pub const UNTIMED: &str = "planetiler::untimed";
/// Log target for the line saying where the output went, shown even with `--quiet`.
pub const RESULT: &str = "planetiler::result";

const QUIET: u8 = 0;
const NORMAL: u8 = 1;
const VERBOSE: u8 = 2;

static VERBOSITY: AtomicU8 = AtomicU8::new(NORMAL);

/// Sets how much gets logged from the `verbose` (`-v`) and `quiet` (`-q`) arguments. Anything that reads arguments
/// calls this first, so that they are known options.
pub fn configure_verbosity(arguments: &Arguments) {
    let verbose = arguments.get_boolean("verbose|-v", "log more details", false);
    let quiet = arguments.get_boolean("quiet|-q", "only log warnings, errors and where the output went", false);
    if verbose {
        VERBOSITY.store(VERBOSE, Ordering::Relaxed);
    } else if quiet {
        VERBOSITY.store(QUIET, Ordering::Relaxed);
    }
}

/// Returns true if an event should be logged given the verbosity.
pub fn enabled(metadata: &Metadata<'_>) -> bool {
    let level = *metadata.level();
    match VERBOSITY.load(Ordering::Relaxed) {
        QUIET => level <= Level::WARN || metadata.target() == RESULT,
        // debug logs of dependencies are too much
        VERBOSE => level <= Level::INFO || (level == Level::DEBUG && metadata.target().starts_with("planetiler")),
        _ => level <= Level::INFO,
    }
}

/// Formats log lines as `H:MM:SS [stage] message`, with the time since the program started and a `WRN` or `ERR` tag on
/// problems. [`UNTIMED`] and [`RESULT`] lines only get the message.
pub struct LogFormat {
    start: Instant,
}

impl Default for LogFormat {
    fn default() -> LogFormat {
        LogFormat { start: Instant::now() }
    }
}

impl<S, N> FormatEvent<S, N> for LogFormat
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        context: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        let target = event.metadata().target();
        if target != UNTIMED && target != RESULT {
            let seconds = self.start.elapsed().as_secs();
            write!(writer, "{}:{:02}:{:02} ", seconds / 3600, seconds / 60 % 60, seconds % 60)?;
            let level = *event.metadata().level();
            if level == Level::ERROR {
                write!(writer, "{} ", ansi_colors::red("ERR"))?;
            } else if level == Level::WARN {
                write!(writer, "{} ", ansi_colors::yellow("WRN"))?;
            }
        } else {
            // these read as plain text, so leave out the [stage] too
            let stage = STAGE.with(|s| s.borrow_mut().take());
            let result = context.field_format().format_fields(writer.by_ref(), event);
            STAGE.with(|s| *s.borrow_mut() = stage);
            result?;
            return writeln!(writer);
        }
        context.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

thread_local! {
    static STAGE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Prepends `[stage] ` to all subsequent logs from this thread.
pub fn set_stage(stage: &str) {
    STAGE.with(|s| *s.borrow_mut() = Some(stage.to_string()));
}

/// Removes `[stage] ` from subsequent logs from this thread.
pub fn clear_stage() {
    STAGE.with(|s| *s.borrow_mut() = None);
}

/// Returns the current stage that is prepended to logs from this thread.
pub fn get_stage() -> Option<String> {
    STAGE.with(|s| s.borrow().clone())
}

/// Prepends `[parent:child] ` to all subsequent logs from this thread (just `[child] ` when there is no parent), with
/// a leading `parent` (and optional `_`) removed from `child`.
pub fn set_stage_with_parent(parent: Option<&str>, child: &str) {
    match parent {
        None => set_stage(child),
        Some(parent) => {
            let child = child.strip_prefix(parent).map_or(child, |rest| rest.strip_prefix('_').unwrap_or(rest));
            set_stage(&format!("{parent}:{child}"));
        }
    }
}

/// The `[stage] ` prefix for log messages from this thread, or an empty string when no stage is set.
pub fn prefix() -> String {
    STAGE.with(|s| s.borrow().as_deref().map_or(String::new(), |stage| format!("[{stage}] ")))
}

/// A field formatter for `tracing_subscriber::fmt` that prepends [`prefix`] to event messages and writes messages
/// verbatim: progress logs embed ANSI colors, which the default field formatter escapes.
pub fn fields() -> StageFields {
    StageFields
}

/// See [`fields`].
#[derive(Debug, Default, Clone, Copy)]
pub struct StageFields;

impl<'writer> FormatFields<'writer> for StageFields {
    fn format_fields<R: RecordFields>(&self, mut writer: Writer<'writer>, fields: R) -> std::fmt::Result {
        let mut visitor = Visitor { writer: &mut writer, first: true, result: Ok(()) };
        fields.record(&mut visitor);
        visitor.result
    }
}

struct Visitor<'a, 'writer> {
    writer: &'a mut Writer<'writer>,
    first: bool,
    result: std::fmt::Result,
}

impl tracing::field::Visit for Visitor<'_, '_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if self.result.is_err() {
            return;
        }
        let separator = if self.first { "" } else { " " };
        self.first = false;
        self.result = if field.name() == "message" {
            write!(self.writer, "{separator}{}{value:?}", prefix())
        } else {
            write!(self.writer, "{separator}{field}={value:?}")
        };
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::fmt::MakeWriter;

    use super::*;

    #[test]
    fn stage() {
        clear_stage();
        assert_eq!(None, get_stage());
        assert_eq!("", prefix());
        set_stage("osm_pass1");
        assert_eq!(Some("osm_pass1".to_string()), get_stage());
        assert_eq!("[osm_pass1] ", prefix());
        std::thread::spawn(|| assert_eq!(None, get_stage())).join().unwrap();
        clear_stage();
        assert_eq!(None, get_stage());
    }

    #[test]
    fn stage_with_parent() {
        set_stage_with_parent(None, "child");
        assert_eq!(Some("child".to_string()), get_stage());
        set_stage_with_parent(Some("osm_pass1"), "osm_pass1_process");
        assert_eq!(Some("osm_pass1:process".to_string()), get_stage());
        set_stage_with_parent(Some("osm_pass1"), "osm_pass1process");
        assert_eq!(Some("osm_pass1:process".to_string()), get_stage());
        set_stage_with_parent(Some("download"), "osm");
        assert_eq!(Some("download:osm".to_string()), get_stage());
        clear_stage();
    }

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Buffer {
        type Writer = Buffer;

        fn make_writer(&'a self) -> Buffer {
            self.clone()
        }
    }

    #[test]
    fn log_format() {
        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .event_format(LogFormat::default())
            .fmt_fields(fields())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            set_stage("stage");
            tracing::info!("message");
            tracing::info!(target: UNTIMED, "closing");
            clear_stage();
        });
        let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert_eq!("0:00:00 [stage] message\nclosing\n", output);
    }

    #[test]
    fn formats_stage_prefix() {
        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .without_time()
            .with_level(false)
            .with_target(false)
            .with_ansi(false)
            .fmt_fields(fields())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            clear_stage();
            tracing::info!("before");
            set_stage("stage");
            tracing::info!("in \u{1b}[32mstage\u{1b}[0m");
            tracing::info!(key = 1, "with field");
            clear_stage();
        });
        let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert_eq!("before\n[stage] in \u{1b}[32mstage\u{1b}[0m\n[stage] with field key=1\n", output);
    }
}
