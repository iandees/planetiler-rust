//! Port of `planetiler-dist` `Main.java`: main entry-point for the planetiler binary, which delegates to individual
//! tasks based on the first argument (`openmaptiles` by default).
//!
//! ```text
//! planetiler [task] [--option=value ...]
//! planetiler --area=monaco --download                  # openmaptiles
//! planetiler custom --schema=path/to/schema.yml
//! planetiler path/to/schema.yml                         # same as custom --schema=...
//! planetiler example-toilets --osm-path=monaco.osm.pbf
//! planetiler verify schema.yml [--watch]               # check a schema against its examples
//! planetiler check output.pmtiles                     # look for invalid polygons and other problems
//! planetiler compare a.mbtiles b.mbtiles
//! ```

// see the `mimalloc` feature in Cargo.toml
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod benchmark_mapping;

use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::process::ExitCode;

use anyhow::bail;
use planetiler_core::config::arguments::Arguments;
use planetiler_core::util::{edit_distance, log_util};
use tracing_subscriber::filter::{EnvFilter, dynamic_filter_fn};
use tracing_subscriber::layer::{Filter, Layer, SubscriberExt};
use tracing_subscriber::registry::Registry;
use tracing_subscriber::util::SubscriberInitExt;

/// Where to report bugs.
const ISSUES_URL: &str = "https://github.com/iandees/planetiler-rust/issues";

type EntryPoint = fn(&[String]) -> anyhow::Result<ExitCode>;

fn ok(result: anyhow::Result<()>) -> anyhow::Result<ExitCode> {
    result.map(|()| ExitCode::SUCCESS)
}

fn openmaptiles(args: &[String]) -> anyhow::Result<ExitCode> {
    ok(openmaptiles_arguments(args).and_then(|arguments| planetiler_openmaptiles::open_map_tiles_main::run(&arguments)))
}

/// The arguments of the OpenMapTiles task, which writes PMTiles unless an output is set.
fn openmaptiles_arguments(args: &[String]) -> anyhow::Result<Arguments> {
    Ok(Arguments::from_args_or_config_file(args)?
        .with_default("output|mbtiles|-o", Path::new("data").join("output.pmtiles").display()))
}

fn custom(args: &[String]) -> anyhow::Result<ExitCode> {
    ok(planetiler_custommap::configured_map_main::main(args))
}

/// The native Shortbread profile. The YAML version of the schema is still there as `custom --schema=shortbread.yml`.
fn shortbread(args: &[String]) -> anyhow::Result<ExitCode> {
    ok(planetiler_shortbread::shortbread_main::main(args))
}

fn shortbread_1_1(args: &[String]) -> anyhow::Result<ExitCode> {
    shortbread(&shortbread_1_1_args(args))
}

/// The version goes first, so that a `--shortbread_version` option of the user wins.
fn shortbread_1_1_args(args: &[String]) -> Vec<String> {
    std::iter::once("--shortbread_version=1.1".to_string()).chain(args.iter().cloned()).collect()
}

fn verify_schema(args: &[String]) -> anyhow::Result<ExitCode> {
    let passed = planetiler_custommap::validator::main(args)?;
    Ok(if passed { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn example_bikeroutes(args: &[String]) -> anyhow::Result<ExitCode> {
    ok(planetiler_examples::bike_route_overlay::main(args))
}

fn example_toilets(args: &[String]) -> anyhow::Result<ExitCode> {
    ok(planetiler_examples::toilets_overlay::main(args))
}

fn example_toilets_lowlevel(args: &[String]) -> anyhow::Result<ExitCode> {
    if Arguments::from_args(args).help_requested() {
        println!("example-toilets-lowlevel takes no options; set them with PLANETILER_ environment variables.");
        return Ok(ExitCode::SUCCESS);
    }
    ok(planetiler_examples::toilets_overlay_low_level_api::main(args))
}

fn example_overture(args: &[String]) -> anyhow::Result<ExitCode> {
    ok(planetiler_examples::overture::main(args))
}

fn example_qa(args: &[String]) -> anyhow::Result<ExitCode> {
    ok(planetiler_examples::osm_qa_tiles::main(args))
}

fn benchmark_mapping(args: &[String]) -> anyhow::Result<ExitCode> {
    if help_for_path(args, "benchmark-mapping --osm-path=<file> [--iterations=<n>]") {
        return Ok(ExitCode::SUCCESS);
    }
    ok(benchmark_mapping::main(args))
}

fn benchmark_longlongmap(_args: &[String]) -> anyhow::Result<ExitCode> {
    bail!("run `cargo run --release -p planetiler-benchmarks --bin long_long_map_bench -- [args]` instead")
}

fn first_path(args: &[String], usage: &str) -> anyhow::Result<std::path::PathBuf> {
    match args.iter().find(|a| !a.starts_with('-')) {
        Some(path) => Ok(path.into()),
        None => bail!("usage: {usage}"),
    }
}

fn help_for_path(args: &[String], usage: &str) -> bool {
    let help = Arguments::from_args(args).help_requested();
    if help {
        println!("Usage: {usage}");
    }
    help
}

fn verify_mbtiles(args: &[String]) -> anyhow::Result<ExitCode> {
    if help_for_path(args, "verify-mbtiles path/to/output.mbtiles") {
        return Ok(ExitCode::SUCCESS);
    }
    let path = first_path(args, "verify-mbtiles path/to/output.mbtiles")?;
    let errors = planetiler_core::mbtiles::verify::Verify::main(&path)?;
    Ok(if errors > 0 { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

fn verify_monaco(args: &[String]) -> anyhow::Result<ExitCode> {
    if help_for_path(args, "verify-monaco path/to/output.mbtiles") {
        return Ok(ExitCode::SUCCESS);
    }
    let path = first_path(args, "verify-monaco path/to/output.mbtiles")?;
    ok(planetiler_openmaptiles::util::verify_monaco::main(&path))
}

fn stats(args: &[String]) -> anyhow::Result<ExitCode> {
    ok(planetiler_core::util::tile_size_stats::main(args))
}

fn top_osm_tiles(args: &[String]) -> anyhow::Result<ExitCode> {
    ok(planetiler_core::util::top_osm_tiles::main(args))
}

fn check(args: &[String]) -> anyhow::Result<ExitCode> {
    let code = planetiler_core::check::main(args)?;
    Ok(ExitCode::from(code as u8))
}

fn compare(args: &[String]) -> anyhow::Result<ExitCode> {
    let code = planetiler_core::util::compare_archives::main(args)?;
    Ok(ExitCode::from(code as u8))
}

fn version(_args: &[String]) -> anyhow::Result<ExitCode> {
    println!("{}\n{} {}", version_line(), std::env::consts::OS, std::env::consts::ARCH);
    Ok(ExitCode::SUCCESS)
}

/// Task names, mirroring Java's `ENTRY_POINTS`.
const ENTRY_POINTS: &[(&str, EntryPoint)] = &[
    ("generate-openmaptiles", openmaptiles),
    ("openmaptiles", openmaptiles),
    ("generate-custom", custom),
    ("custom", custom),
    ("generate-shortbread", shortbread),
    ("shortbread", shortbread),
    ("generate-shortbread-1.1", shortbread_1_1),
    ("shortbread-1.1", shortbread_1_1),
    ("verify", verify_schema),
    ("verify-custom", verify_schema),
    ("verify-schema", verify_schema),
    ("example-bikeroutes", example_bikeroutes),
    ("example-toilets", example_toilets),
    ("example-toilets-lowlevel", example_toilets_lowlevel),
    ("example-overture", example_overture),
    ("overture", example_overture),
    ("example-qa", example_qa),
    ("osm-qa", example_qa),
    ("benchmark-mapping", benchmark_mapping),
    ("benchmark-longlongmap", benchmark_longlongmap),
    ("verify-mbtiles", verify_mbtiles),
    ("verify-monaco", verify_monaco),
    ("stats", stats),
    ("top-osm-tiles", top_osm_tiles),
    ("check", check),
    ("validate", check),
    ("compare", compare),
    ("version", version),
];

const DEFAULT_TASK: EntryPoint = openmaptiles;

/// Tasks that build a map, where naming one without any options shows its help.
const PROFILES: &[&str] = &[
    "generate-openmaptiles",
    "openmaptiles",
    "generate-custom",
    "custom",
    "generate-shortbread",
    "shortbread",
    "generate-shortbread-1.1",
    "shortbread-1.1",
    "example-bikeroutes",
    "example-toilets",
    "example-overture",
    "overture",
    "example-qa",
    "osm-qa",
];

/// What `planetiler --help` prints.
const OVERVIEW: &str = "\
Build a map of Monaco:
  planetiler --area=monaco --output=monaco.pmtiles

Usage: planetiler [profile or command] [options]

Profiles:
  openmaptiles   OpenMapTiles schema (default)
  shortbread     Shortbread 1.0 schema
  shortbread-1.1 Shortbread 1.1 schema
  <schema.yml>   your own schema in YAML

Common options:
      --area=<name>             region to build: monaco, massachusetts, germany, planet, ...
      --osm-path=<file>         use a local .osm.pbf instead
      --bounds=<w,s,e,n|planet> only build tiles inside these bounds
  -o, --output=<file>           .pmtiles or .mbtiles
  -f, --force                   overwrite the output
      --offline                 don't download anything
  -v, --verbose                 log details of each stage, and the causes of errors
  -q, --quiet                   only log warnings, errors and where the output went

Other commands:
  check <archive>        check a tile archive for problems like invalid polygons
  compare <a> <b>        compare two tile archives
  stats --input=<a>      tile size statistics for an archive
  verify <schema.yml>    run a YAML schema's tests
  version                show the version

Options for a profile or command:  planetiler <profile or command> --help
Docs, questions and issues:        https://github.com/iandees/planetiler-rust
";

/// Picks the task for `args` (Java `Main.main` dispatch) and returns it with the remaining arguments, or `None` to show
/// the overview. `configured` says whether options are set in the environment, which makes a run without arguments
/// meaningful (like a docker container configured with environment variables).
fn dispatch(mut args: Vec<String>, configured: bool) -> Result<Option<(EntryPoint, Vec<String>)>, String> {
    // `planetiler help <task>` is the same as `planetiler <task> --help`
    if args.len() == 2 && args[0] == "help" {
        args = vec![args.remove(1), "--help".to_string()];
    }
    let overview = match args.as_slice() {
        [] => !configured,
        [only] => matches!(only.as_str(), "--help" | "-help" | "-h" | "help"),
        _ => false,
    };
    if overview {
        return Ok(None);
    }
    let mut task = DEFAULT_TASK;
    if let Some(first) = args.first() {
        let maybe_task = first.trim().to_lowercase();
        let alone = args.len() == 1 && !configured;
        if maybe_task.ends_with(".yml") || maybe_task.ends_with(".yaml") {
            task = custom;
            args[0] = format!("--schema={}", args[0]);
            if alone {
                args.push("--help".to_string());
            }
        } else if let Some((name, entry)) = ENTRY_POINTS.iter().find(|(name, _)| *name == maybe_task) {
            args.remove(0);
            task = *entry;
            if alone && PROFILES.contains(name) {
                args.push("--help".to_string());
            }
        } else if !maybe_task.contains('=') && !maybe_task.starts_with('-') && !maybe_task.is_empty() {
            let closest = edit_distance::closest(&maybe_task, ENTRY_POINTS.iter().map(|(n, _)| *n))
                .map_or(String::new(), |c| format!(" (did you mean {c}?)"));
            return Err(format!("unknown profile or command: {maybe_task}{closest}, see planetiler --help"));
        }
    }
    Ok(Some((task, args)))
}

/// Returns true if options are set in `PLANETILER_` environment variables.
fn configured_in_environment() -> bool {
    // these get set to build planetiler, not to configure a run
    const BUILD: &[&str] = &["PLANETILER_VERSION", "PLANETILER_GITHASH", "PLANETILER_BUILD_TIMESTAMP"];
    std::env::vars_os()
        .any(|(key, _)| key.to_str().is_some_and(|key| key.starts_with("PLANETILER_") && !BUILD.contains(&key)))
}

/// One-line description of this build, printed by `--version`.
fn version_line() -> String {
    let info = planetiler_core::util::build_info::BuildInfo::get();
    let mut line = format!("planetiler {}", info.version.as_deref().unwrap_or("unknown"));
    let details: Vec<String> = [
        info.githash.as_ref().map(|hash| format!("git {hash}")),
        info.build_time_string().map(|time| format!("built {time}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !details.is_empty() {
        line.push_str(&format!(" ({})", details.join(", ")));
    }
    line
}

/// Logs to stdout. `--verbose` and `--quiet` set how much, and the `RUST_LOG` environment variable overrides them.
fn init_logging() {
    let layer = tracing_subscriber::fmt::layer()
        .event_format(log_util::LogFormat::default())
        // `[stage]` prefixes like Java, and messages written verbatim (progress logs embed ANSI colors)
        .fmt_fields(log_util::fields());
    let filter: Box<dyn Filter<Registry> + Send + Sync> = match EnvFilter::try_from_default_env() {
        Ok(filter) => Box::new(filter),
        Err(_) => Box::new(dynamic_filter_fn(|metadata, _| log_util::enabled(metadata))),
    };
    tracing_subscriber::registry().with(layer.with_filter(filter)).init();
}

fn main() -> ExitCode {
    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("{}", version_line());
        return ExitCode::SUCCESS;
    }
    init_logging();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (task, args) = match dispatch(args, configured_in_environment()) {
        Ok(Some(result)) => result,
        Ok(None) => {
            print!("{}\n\n{OVERVIEW}", version_line());
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    // --verbose adds the chain of causes to errors
    let flags = Arguments::from_env_or_args(&args).silence();
    let verbose = flags.get_boolean("verbose|-v", "", false);
    match std::panic::catch_unwind(AssertUnwindSafe(|| task(&args))).unwrap_or_else(|_| {
        // the panic message has been printed by now
        Err(anyhow::anyhow!(
            "planetiler crashed, this may be a bug. Please report it with the logs above to {ISSUES_URL} ({})",
            version_line()
        ))
    }) {
        Ok(code) => code,
        Err(e) => {
            if verbose {
                tracing::error!("{e:?}");
            } else {
                tracing::error!("{e:#}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_version_line() {
        assert!(version_line().starts_with(&format!("planetiler {}", env!("CARGO_PKG_VERSION"))));
    }

    #[test]
    fn openmaptiles_writes_pmtiles_by_default() {
        let output = |a: &[&str]| openmaptiles_arguments(&args(a)).unwrap().get_arg("output|mbtiles");
        assert_eq!(Some(Path::new("data").join("output.pmtiles").display().to_string()), output(&[]));
        assert_eq!(Some("x.mbtiles".to_string()), output(&["--mbtiles=x.mbtiles"]));
    }

    #[test]
    fn shortbread_1_1_keeps_a_version_set_by_the_user() {
        let version = |a: &[&str]| Arguments::from_args(&shortbread_1_1_args(&args(a))).get_arg("shortbread_version");
        assert_eq!(Some("1.1".to_string()), version(&[]));
        assert_eq!(Some("1.0".to_string()), version(&["--shortbread_version=1.0"]));
    }

    fn run(a: &[&str]) -> (EntryPoint, Vec<String>) {
        dispatch(args(a), false).unwrap().unwrap()
    }

    #[test]
    fn dispatch_default_task() {
        let (task, rest) = run(&["--area=monaco"]);
        assert_eq!(task as usize, openmaptiles as EntryPoint as usize);
        assert_eq!(args(&["--area=monaco"]), rest);
    }

    #[test]
    fn dispatch_named_task() {
        let (task, rest) = run(&["Example-Toilets", "--osm-path=x"]);
        assert_eq!(task as usize, example_toilets as EntryPoint as usize);
        assert_eq!(args(&["--osm-path=x"]), rest);
    }

    #[test]
    fn dispatch_yaml() {
        let (task, rest) = run(&["schema.yml", "--x=y"]);
        assert_eq!(task as usize, custom as EntryPoint as usize);
        assert_eq!(args(&["--schema=schema.yml", "--x=y"]), rest);
    }

    #[test]
    fn dispatch_overview() {
        for a in [&[][..], &["--help"], &["-h"], &["help"]] {
            assert!(dispatch(args(a), false).unwrap().is_none(), "{a:?}");
        }
        // options set in the environment make a bare run meaningful
        assert!(dispatch(args(&[]), true).unwrap().is_some());
    }

    #[test]
    fn dispatch_help_for_a_task() {
        let help_args = args(&["--help"]);
        assert_eq!(help_args, run(&["help", "compare"]).1);
        assert_eq!(help_args, run(&["openmaptiles"]).1);
        assert_eq!(args(&["--schema=a.yml", "--help"]), run(&["a.yml"]).1);
        assert_eq!(args(&[]), run(&["version"]).1);
        assert_eq!(args(&[]), dispatch(args(&["openmaptiles"]), true).unwrap().unwrap().1);
    }

    #[test]
    fn dispatch_unknown() {
        let error = dispatch(args(&["shortbred"]), false).unwrap_err();
        assert_eq!("unknown profile or command: shortbred (did you mean shortbread?), see planetiler --help", error);
        // key=value args are passed through to the default task
        assert!(run(&["area=monaco"]).1.len() == 1);
    }

    #[test]
    fn profiles_are_tasks() {
        for profile in PROFILES {
            assert!(ENTRY_POINTS.iter().any(|(name, _)| name == profile), "{profile}");
        }
    }
}
