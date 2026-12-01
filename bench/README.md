# Benchmarks

`scripts/bench.sh` runs everything here. A `bench/*.rb` is a Ruby program timed
on the release `spinel` (its header says how to run it on `ruby --yjit` for the
comparison), and a `bench/*.rs` is a `cargo bench` target. Their numbers go in
the pull request that changes them, not into the repo (`docs/roadmap.md`,
rule 7).

A `bench/*.sh` is a script of its own, run by name (`scripts/bench.sh install`)
and never as part of the run of everything: `install.sh` needs the network,
and `ractors.sh` CRuby and idle CPUs.

Five files are the exception, because a script writes them and a check fails
when they drift: `spec-status.md`, from `scripts/spec-status.sh`, and the
results behind the tables below.

## Installing a Rails app's lockfile (#91)

`install/rails/` holds the Gemfile `rails new` writes and the lockfile Bundler
resolves for it. `install.sh` installs it with `spinel install` cold (an empty
store, nothing cached) and warm (every gem stored, a fresh project), and again
with nothing to change, beside `curl` fetching the same `.gem` files and
`bundle install` cold and again; its header says what each case does.

```sh
bench/install.sh           # measure again and rewrite the table (RUNS=5 by default)
bench/install.sh --table   # re-render the table from install/results.tsv
bench/install.sh --check   # fail if the table is not what results.tsv renders to,
                           # the lockfile is not the one measured, or warm is not sub-second
```

Each case's median and fastest wall time are written to `install/results.tsv`,
and the table is rendered from that file; never edit either by hand. A cold
install's time is mostly the network's, so it moves with the connection from
one run to the next; compare it with the `curl` row of the same run. `cargo
test` runs the check.

<!-- install table: written by bench/install.sh; do not edit -->
Spinel at `0fcb55d`, `bench/install/rails/Gemfile.lock`: 121 gems installed, 118 of them fetched (131 MB unpacked); the median and the fastest of 5 runs each.
Bundler: `4.0.20, ruby 4.0.9 (2026-10-23 revision 3e93b23afc) +PRISM [x86_64-linux]`.

| case | median wall | fastest wall | median CPU |
|---|---:|---:|---:|
| curl, the same .gem files | 4.874 s | 3.521 s | 0.272 s |
| spinel install, cold | 8.155 s | 4.515 s | 1.378 s |
| spinel install, warm | 0.261 s | 0.252 s | 0.258 s |
| spinel install, again | 0.288 s | 0.265 s | 0.285 s |
| bundle install, cold | 51.230 s | 39.970 s | 161.773 s |
| bundle install, again | 0.476 s | 0.466 s | 0.471 s |
<!-- end install table -->

## The interpreter's baseline: a yjit-bench subset (#63)

Six benchmarks from [ruby-bench](https://github.com/ruby/ruby-bench) (formerly
yjit-bench), one for each thing an interpreter pays for: method calls (`fib`),
instance-variable reads (`getivar`), keyword arguments (`keyword_args`),
String appends (`str_concat`), Float arithmetic (`nbody`) and allocation
(`binarytrees`). They are copied unmodified into `yjit-bench/`, which says
where from and under what licence. The table is the pre-JIT number that
phase 6's JIT is measured from; the roadmap's target for it is within 1.5× of
`ruby --disable-yjit`.

```sh
scripts/bench.sh --yjit-bench         # measure again and rewrite the table
scripts/bench.sh --yjit-bench-table   # re-render the table from yjit-bench/results.tsv
scripts/bench.sh --yjit-bench-check   # fail if the table is not what results.tsv renders to
```

Every program runs through the same harness on both sides
(`yjit-bench/lib/harness/loader.rb`), pinned to one CPU with address
randomisation off where this machine has working `taskset` and `setarch` (the
line above the table says which applied), and under a 1.5 GB memory cap where
`systemd-run --user` works. The medians are written
to `yjit-bench/results.tsv`, and the table is rendered from that file; never
edit either by hand. The `results.tsv` committed now is one
`scripts/bench.sh --yjit-bench` run's output, started with the 1-minute load
under 2; one run on a shared machine moves by several percent from the next,
so a pull request that changes the table says what its other runs read.
`cargo test` runs the check.

<!-- yjit-bench table: written by scripts/bench.sh --yjit-bench; do not edit -->
Spinel at `c24323e`, against `ruby 4.0.9 (2026-10-23 revision 3e93b23afc) +PRISM [x86_64-linux]`. 1 warmup and the median of 5 timed iterations each, one CPU, ASLR off.

| benchmark | Spinel | `ruby --disable-yjit` | Spinel ÷ interpreter | within 1.5× | `ruby --yjit` |
|---|---:|---:|---:|:---:|---:|
| binarytrees | 870.0 ms | 315.9 ms | 2.75× | no | 171.1 ms |
| fib | 372.2 ms | 196.6 ms | 1.89× | no | 22.0 ms |
| getivar | 73.3 ms | 75.3 ms | 0.97× | yes | 78.2 ms |
| keyword_args | 242.6 ms | 186.3 ms | 1.30× | yes | 29.2 ms |
| nbody | 125.2 ms | 82.6 ms | 1.52× | no | 29.1 ms |
| str_concat | 82.8 ms | 78.6 ms | 1.05× | yes | 33.0 ms |
<!-- end yjit-bench table -->

## Ractors in parallel (#119)

`ractors/benchmark.rb` is one fixed amount of CPU-bound work — method calls,
objects with instance variables, blocks, an Array, a Hash and a String —
cut into as many equal parts as there are Ractors, each part run by a Ractor
of its own. Run with no Ractor, then 1, 2 and 4, on Spinel and on CRuby, its
time falls as Ractors are added when they run in parallel; the speedup is
against 1 Ractor. The time is the program's own, from the first Ractor made to
the last one's value, so boot is not part of it.

```sh
bench/ractors.sh           # measure again and rewrite the table (RUNS=7, UNITS=960 by default)
bench/ractors.sh --table   # re-render the table from ractors/results.tsv
bench/ractors.sh --check   # fail if the table is not what results.tsv renders to, a case
                           # is missing, or Spinel's time does not fall from 1 Ractor to 2 to 4
```

The runs go round in turns, every case on both engines and then again, and
each case's fastest run is written to `ractors/results.tsv`, as the
`bench/*.rb` programs keep their fastest: the time with nothing else
interfering. The table is rendered from that file; never edit either by hand.
Parallel Ractors need idle CPUs, so the line above the table says how many the
machine has and its load average before and after the run: a reading taken
under load is marked as one. `cargo test` runs the check.

<!-- ractors table: written by bench/ractors.sh; do not edit -->
Spinel at `8a999cf`, against `ruby 4.0.9 (2026-10-23 revision 3e93b23afc) +PRISM [x86_64-linux]`. 960 units of work, the fastest of 7 runs each, taken in turns; 8 CPUs, 1-minute load average 8.75 before and 8.03 after.

| Ractors | Spinel | Spinel speedup | CRuby | CRuby speedup |
|---|---:|---:|---:|---:|
| none (main only) | 2052.5 ms | – | 208.5 ms | – |
| 1 | 2064.3 ms | 1.00× | 215.0 ms | 1.00× |
| 2 | 1022.2 ms | 2.02× | 131.9 ms | 1.63× |
| 4 | 661.2 ms | 3.12× | 91.2 ms | 2.36× |
<!-- end ractors table -->

## The JIT's warmup cost (#121)

`SPINEL_JIT=tiered` compiles a body once it has been entered
`SPINEL_JIT_THRESHOLD` times (30 unless it says; `docs/engine.md`, "JIT"),
and `SPINEL_JIT=force` on its first entry. `jit.sh` runs every yjit-bench
program and every `bench/*.rb` with the JIT off, tiered at a few thresholds
and forced, and, given `BASELINE=path/to/spinel`, another build with its JIT
off in the same rounds, such as main's, to show the JIT left off costs
nothing.

```sh
bench/jit.sh                                  # measure again and rewrite both tables (RUNS=5 by default)
RUNS=3 THRESHOLDS="10 30 1000" bench/jit.sh   # fewer rounds, other thresholds
bench/jit.sh --table                          # re-render the tables from jit/results.tsv
bench/jit.sh --check                          # fail if they are not what results.tsv renders to,
                                              # or a program or a mode is missing from it
```

A yjit-bench program's warmup is its first iteration, timed from inside the
program by the same harness `scripts/bench.sh --yjit-bench` uses, which is
where a threshold puts the compiling, and its steady state the median of the
five iterations after it, which is what compiled code then saves. A
`bench/*.rb` is timed whole, boot included. The runs go round in turns, every
program in every mode and then again, the median of the rounds is written to
`jit/results.tsv`, and the tables are rendered from that file; never edit
either by hand. The line above each table says the machine's CPUs and its
1-minute load average before and after, so a reading taken under load is
marked as one, and a JIT mode is compared only with the other modes of the
same table. `cargo test` runs the check.

<!-- jit yjit-bench table: written by bench/jit.sh; do not edit -->
Spinel at `a9b975e`, beside `baseline`, main at `0ad7ec8` with its JIT off. The median of 3 runs each, taken in turns, one CPU, ASLR off; 8 CPUs, 1-minute load average 6.56 before and 5.12 after.

Each cell is the first iteration, then the median of the five after it, in milliseconds.

| benchmark | baseline | off | tiered 10 | tiered 30 | tiered 1000 | force |
|---|---:|---:|---:|---:|---:|---:|
| binarytrees | 733.7 / 986.0 | 896.1 / 907.9 | 956.5 / 994.0 | 1110.4 / 1089.6 | 1094.8 / 1106.7 | 1104.4 / 1041.9 |
| fib | 621.8 / 470.2 | 416.5 / 468.0 | 613.8 / 645.2 | 631.5 / 601.6 | 523.0 / 599.2 | 552.0 / 482.8 |
| getivar | 124.9 / 94.6 | 84.7 / 91.6 | 87.7 / 91.9 | 99.0 / 91.7 | 86.7 / 84.4 | 77.2 / 96.9 |
| keyword_args | 338.6 / 393.8 | 346.7 / 313.1 | 382.6 / 514.1 | 420.4 / 495.2 | 510.1 / 492.6 | 466.4 / 487.0 |
| nbody | 217.9 / 251.5 | 268.7 / 232.1 | 285.3 / 273.5 | 304.5 / 305.0 | 261.8 / 272.6 | 306.2 / 278.0 |
| str_concat | 139.5 / 135.1 | 129.6 / 133.3 | 112.6 / 111.7 | 119.7 / 119.1 | 126.5 / 138.9 | 111.0 / 125.1 |
<!-- end jit yjit-bench table -->

<!-- jit bench table: written by bench/jit.sh; do not edit -->
Spinel at `a9b975e`, beside `baseline`, main at `0ad7ec8` with its JIT off. The median of 3 runs each, taken in turns, one CPU, ASLR off; 8 CPUs, 1-minute load average 6.56 before and 5.12 after.

Each cell is the whole program, boot included, in milliseconds.

| program | baseline | off | tiered 10 | tiered 30 | tiered 1000 | force |
|---|---:|---:|---:|---:|---:|---:|
| allocations.rb | 24488.6 | 27237.0 | 26804.4 | 24326.4 | 25929.0 | 33069.6 |
| array_flatten.rb | 2554.1 | 2585.6 | 2806.4 | 2422.2 | 2239.6 | 2269.3 |
| array_index.rb | 3184.0 | 3185.4 | 3470.4 | 3314.0 | 4641.8 | 3533.1 |
| array_sample.rb | 14584.7 | 10023.5 | 9499.5 | 9472.7 | 12569.2 | 13230.8 |
| array_shift.rb | 613.8 | 556.0 | 520.4 | 560.1 | 559.8 | 642.6 |
| bigdecimal.rb | 17195.1 | 15405.9 | 15251.1 | 13049.2 | 14297.9 | 13966.6 |
| bytecode_cache.rb | 12210.6 | 16232.3 | 19246.2 | 16902.5 | 14484.8 | 28444.9 |
| hash_insert.rb | 2243.3 | 2082.2 | 2371.2 | 2873.9 | 1942.5 | 2196.3 |
| interp_loops.rb | 686.7 | 708.4 | 649.6 | 667.3 | 693.1 | 881.0 |
| io_gets.rb | 5215.2 | 4437.9 | 4918.7 | 5664.9 | 5309.3 | 5985.0 |
| io_write.rb | 1760.4 | 1637.4 | 1906.2 | 1590.2 | 1639.9 | 1896.3 |
| json.rb | 499.1 | 463.9 | 577.4 | 553.1 | 518.1 | 738.0 |
| numeric_eq.rb | 1257.0 | 943.3 | 1017.1 | 1084.7 | 1165.7 | 1242.9 |
| openssl.rb | 14896.0 | 10798.8 | 10388.3 | 9862.1 | 13425.0 | 12903.6 |
| psych.rb | 40570.6 | 36425.2 | 28897.7 | 39797.1 | 37576.0 | 30510.3 |
| queue_handoff.rb | 2754.9 | 2796.6 | 2854.4 | 2739.1 | 2786.2 | 3066.7 |
| require_map.rb | 62548.7 | 55350.5 | 59568.4 | 62768.7 | 54740.9 | 61286.0 |
| string_byteslice.rb | 428.4 | 391.8 | 459.3 | 422.1 | 458.4 | 570.3 |
| string_index.rb | 278.3 | 249.4 | 303.5 | 283.8 | 250.7 | 434.1 |
| string_loops.rb | 1175.2 | 942.6 | 926.5 | 876.7 | 803.6 | 1074.9 |
| string_tr.rb | 244.7 | 250.4 | 314.9 | 275.6 | 344.0 | 390.3 |
| zlib.rb | 4908.9 | 5056.7 | 6023.2 | 4795.1 | 5051.1 | 4727.7 |
<!-- end jit bench table -->
