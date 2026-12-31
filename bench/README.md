# Rust vs Java benchmarks

Machine: Apple Silicon, 15 cores, 48 GB RAM, macOS (Darwin 25.6).
Java: OpenJDK 25.0.4.1 (Homebrew), planetiler `d88cf89`.

- `java/` — Java-side benchmark programs that have no upstream equivalent, plus `MltReference.java` (encodes the
  tiles of an MVT mbtiles, dumped by `mlt_reference dump`, to MLT like Java Planetiler, for byte comparisons with the
  Rust `mlt_reference` binary, whose `bench` subcommand times MLT encoding alone; see PORTING.md "MLT output notes"), and
  `SnapRoundCases.java` (generates the expected `snapAndFixPolygon` / `GeometryPrecisionReducer` outputs in
  `crates/planetiler-core/tests/resources/snapround/`).
- `mlt-core-check/` — standalone crate (not in the workspace) that decodes MLT tiles with the official `mlt-core` crate
  and with the port's decoder and checks they agree.
- `RESULTS.md` — measured results and methodology; `results-detail.md` — full generated tables.
- `run_all.sh` (+ `lib.sh`) — runs the whole Java vs Rust suite sequentially on a quiet machine, alternating Java and
  Rust trials, then writes `bench/out/<timestamp>/summary.md` via `summarize.py`. Build first
  (`cargo build --release --workspace --bins`), then `bench/run_all.sh` or `bench/run_all.sh <bench>...`
  (`TRIALS`, `QUIET_LOAD`, `OUT` and input paths are configurable via env; see the scripts).
  The last trial's end-to-end outputs are kept as `bench/out/<timestamp>/e2e_<name>/{java,rust}.mbtiles` for
  correctness comparisons (see `docs/switzerland-parity.md`).
- `gen_bench_mbtiles.py` — deterministic BenchmarkMbtilesRead input (`/tmp/ptbench/bench.mbtiles`).

Component benchmarks are ports of `planetiler-benchmarks` with identical workloads:

```sh
# Rust
cargo run --release -p planetiler-benchmarks --bin <name> -- <args>
# Java
java -cp ../planetiler-ref/planetiler/planetiler-benchmarks/target/*-with-deps.jar com.onthegomap.planetiler.benchmarks.<Name> <args>
```

End-to-end runs use the same input extract and profile on both sides; see `RESULTS.md` for commands.

The OpenMapTiles sources are now `lake_centerline.parquet`, `water_polygons.parquet` and `natural_earth/` in
`$SOURCES` (run `planetiler --only-download --download_dir=$SOURCES` to fetch them, plus the Monaco extract). The
numbers in `RESULTS.md` were measured with the older shapefile and SQLite sources. A Java jar that predates the change
reads those older files, so point `DIST_JAR` at a current build to compare like with like.
