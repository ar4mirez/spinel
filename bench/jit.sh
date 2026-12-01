#!/usr/bin/env bash
#
# The JIT's warmup cost (#121): every yjit-bench program and every
# `bench/*.rb` run with the JIT off, tiered at a few call thresholds, and
# forced, taken in turns, so what compiling costs and what compiled code
# saves is read off one table rather than guessed.
#
#   bench/jit.sh                    measure and rewrite bench/jit/results.tsv
#                                   and the two JIT tables in bench/README.md
#   bench/jit.sh --table            re-render the tables from results.tsv
#   bench/jit.sh --check            fail if the tables are not results.tsv, or
#                                   a mode or a program is missing from it
#   RUNS=7 bench/jit.sh             more rounds (default 5)
#   THRESHOLDS="2 30" bench/jit.sh  the tiered thresholds measured (default
#                                   "10 100 1000")
#   BASELINE=path/to/spinel bench/jit.sh   also run another build, such as
#                                   main's, with its JIT off, in the same rounds;
#                                   BASELINE_NAME says what it is (default: the
#                                   file's name)
#
# A mode is how `spinel run` is started: `off` with `SPINEL_JIT` unset,
# `tiered N` with `SPINEL_JIT=tiered SPINEL_JIT_THRESHOLD=N`, and `force`
# with `SPINEL_JIT=force`, which is tiered at a threshold of 1.
#
# A yjit-bench program runs through `bench/yjit-bench/lib/harness/loader.rb`
# with one warmup iteration and five timed ones, as `scripts/bench.sh
# --yjit-bench` runs it: its *first* iteration, timed from inside the
# program, carries the compiling a threshold puts there, and its *steady*
# time, the median of the five after it, what compiled code then saves. A
# `bench/*.rb` program is timed whole, boot included, since its rows are many
# short timings each with its own warmup.
#
# The runs go round in turns — every program in every mode, then again — and
# the median of RUNS is kept, so a burst of load lands on every mode rather
# than on one. How far one program's readings in one mode moved from round to
# round is written beside them, as the median over every program and mode of
# the range of its rounds against their median: a gap between two modes
# smaller than that is noise. Each run is pinned to one CPU with address randomisation off
# and its memory capped, where this machine has the tools, as
# `scripts/bench.sh --yjit-bench` does. The header says how many CPUs the
# machine has and its 1-minute load average before, during (at the start of
# each round) and after, so a reading taken under load is marked as one.
#
# Numbers live in `bench/` (docs/roadmap.md, rule 7): results.tsv is written
# here and the tables are rendered from it, so neither is ever typed.
# `crates/spinel-cli/tests/jit_bench.rs` runs `--check`.

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
results="$repo_root/bench/jit/results.tsv"
readme="$repo_root/bench/README.md"
harness_dir="$repo_root/bench/yjit-bench"
yb_begin='<!-- jit yjit-bench table: written by bench/jit.sh; do not edit -->'
yb_end='<!-- end jit yjit-bench table -->'
rb_begin='<!-- jit bench table: written by bench/jit.sh; do not edit -->'
rb_end='<!-- end jit bench table -->'

# Every program measured, as `kind<TAB>name<TAB>path`: the yjit-bench ones as
# `scripts/bench.sh` names them, then each `bench/*.rb`.
programs() {
  local f
  {
    for f in "$harness_dir"/benchmarks/*.rb "$harness_dir"/benchmarks/*/benchmark.rb; do
      [[ -f "$f" ]] || continue
      if [[ "$(basename "$f")" == benchmark.rb ]]; then
        printf 'yjit\t%s\t%s\n' "$(basename "$(dirname "$f")")" "$f"
      else
        printf 'yjit\t%s\t%s\n' "$(basename "$f" .rb)" "$f"
      fi
    done | LC_ALL=C sort
    for f in "$repo_root"/bench/*.rb; do
      [[ -f "$f" ]] || continue
      printf 'file\t%s\t%s\n' "$(basename "$f")" "$f"
    done | LC_ALL=C sort
  }
}

# One table from a results file, on standard output: `yjit` for the
# yjit-bench programs, `file` for the `bench/*.rb` ones.
render() {
  LC_ALL=C awk -F'\t' -v want="$2" '
    $1 == "spinel" { spinel = $2 }
    $1 == "baseline" { baseline = $2 }
    $1 == "machine" { machine = $2 }
    $1 == "runs" { runs = $2 }
    $1 == "spread" { spread = $2 }
    $1 == "modes" { for (i = 2; i <= NF; i++) mode[++modes] = $i }
    $1 == want {
      if (!($2 in seen)) { seen[$2] = 1; name[++n] = $2 }
      first[$2, $3] = $4; steady[$2, $3] = $5
    }
    END {
      line = "Spinel at `" spinel "`"
      if (baseline != "") line = line ", beside " baseline
      print line ". " toupper(substr(runs, 1, 1)) substr(runs, 2) "; " machine "."
      print ""
      if (spread != "") {
        print "From round to round, one program in one mode moved by a median of " spread " of its own time, so a gap between two modes smaller than that is noise."
        print ""
      }
      if (want == "yjit") {
        print "Each cell is the first iteration, then the median of the five after it, in milliseconds."
      } else {
        print "Each cell is the whole program, boot included, in milliseconds."
      }
      print ""
      head = "| " (want == "yjit" ? "benchmark" : "program")
      rule = "|---"
      for (m = 1; m <= modes; m++) { head = head " | " mode[m]; rule = rule "|---:" }
      print head " |"
      print rule "|"
      for (i = 1; i <= n; i++) {
        row = "| " name[i]
        for (m = 1; m <= modes; m++) {
          key = name[i] SUBSEP mode[m]
          if (want == "yjit") cell = sprintf("%.1f / %.1f", first[key], steady[key])
          else cell = sprintf("%.1f", first[key])
          row = row " | " cell
        }
        print row " |"
      }
    }
  ' "$1"
}

# bench/README.md with the text between both pairs of markers replaced by
# the tables.
spliced() {
  # The tables go through the environment: `awk -v` refuses a newline on macOS.
  YJIT_TABLE="$(render "$results" yjit)" FILE_TABLE="$(render "$results" file)" \
    awk -v yb="$yb_begin" -v ye="$yb_end" -v rb="$rb_begin" -v re="$rb_end" '
    $0 == yb { print; print ENVIRON["YJIT_TABLE"]; skipping = 1; found++; next }
    $0 == rb { print; print ENVIRON["FILE_TABLE"]; skipping = 1; found++; next }
    $0 == ye || $0 == re { skipping = 0 }
    !skipping { print }
    END { if (found != 2) exit 3 }
  ' "$readme"
}

write_table() {
  local out
  out="$(spliced)" || { echo "bench/jit.sh: no JIT table markers in $readme" >&2; return 1; }
  printf '%s\n' "$out" > "$readme"
}

check() {
  [[ -f "$results" ]] || { echo "bench/jit.sh: no $results; run bench/jit.sh" >&2; return 1; }
  local modes
  modes="$(awk -F'\t' '$1 == "modes" { $1 = ""; print }' "$results")"
  # Off and forced are the two ends every reading is between; at least one
  # threshold between them is the point of the table.
  if [[ " $modes " != *" off "* || " $modes " != *" force "* || " $modes " != *" tiered "* ]]; then
    echo "bench/jit.sh: results.tsv measures modes [$modes], without off, a tiered threshold and force; run bench/jit.sh" >&2
    return 1
  fi
  local want have
  want="$(programs | cut -f1,2 | tr '\t\n' ': ' | sed 's/ $//')"
  have="$(awk -F'\t' '($1 == "yjit" || $1 == "file") && !seen[$1, $2]++ { print $1 "\t" $2 }' "$results" |
    tr '\t\n' ': ' | sed 's/ $//')"
  if [[ "$want" != "$have" ]]; then
    echo "bench/jit.sh: results.tsv measures [$have], bench/ has [$want]; run bench/jit.sh" >&2
    return 1
  fi
  # Every program in every mode.
  local count expected
  count="$(awk -F'\t' '$1 == "yjit" || $1 == "file"' "$results" | wc -l | tr -d ' ')"
  expected=$(($(programs | wc -l) * $(awk -F'\t' '$1 == "modes" { print NF - 1 }' "$results")))
  if [[ "$count" -ne "$expected" ]]; then
    echo "bench/jit.sh: results.tsv has $count readings, not one per program and mode ($expected); run bench/jit.sh" >&2
    return 1
  fi
  if ! diff -u "$readme" <(spliced) >&2; then
    echo "bench/jit.sh: the JIT tables in bench/README.md are not what results.tsv renders to; run bench/jit.sh --table, never edit them by hand" >&2
    return 1
  fi
}

case "${1:-}" in
  --table) write_table; exit ;;
  --check) check; exit ;;
esac

runs="${RUNS:-5}"
thresholds="${THRESHOLDS:-10 100 1000}"
baseline="${BASELINE:-}"
[[ "$runs" =~ ^[1-9][0-9]*$ ]] || { echo "bench/jit.sh: RUNS must be a positive number" >&2; exit 1; }
for t in $thresholds; do
  [[ "$t" =~ ^[1-9][0-9]*$ ]] || { echo "bench/jit.sh: THRESHOLDS must be positive numbers" >&2; exit 1; }
done
if [[ -n "$baseline" && ! -x "$baseline" ]]; then
  echo "bench/jit.sh: BASELINE $baseline is not an executable" >&2
  exit 1
fi

(cd "$repo_root" && cargo build --release -p spinel-cli --quiet)
spinel="$repo_root/target/release/spinel"

load() { cut -d' ' -f1 /proc/loadavg 2> /dev/null || uptime | sed 's/.*average[s]*: *//; s/,.*//'; }
cpus() { getconf _NPROCESSORS_ONLN 2> /dev/null || nproc; }

# Pinning and the memory cap, as `scripts/bench.sh --yjit-bench` probes them.
pin=() cap=() pinning=""
cpu="${BENCH_CPU:-2}"
if command -v taskset > /dev/null && taskset -c "$cpu" true 2> /dev/null; then
  pin+=(taskset -c "$cpu"); pinning+=", one CPU"
fi
if command -v setarch > /dev/null && setarch "$(uname -m)" -R true 2> /dev/null; then
  pin+=(setarch "$(uname -m)" -R); pinning+=", ASLR off"
fi
if command -v systemd-run > /dev/null && systemd-run --user --scope -q true 2> /dev/null; then
  cap=(systemd-run --user --scope -q -p MemoryMax=1500M -p MemorySwapMax=0)
fi

modes=()
[[ -n "$baseline" ]] && modes+=(baseline)
modes+=(off)
for t in $thresholds; do modes+=("tiered $t"); done
modes+=(force)

# The command line that starts `spinel` in `mode`.
command_for() {
  local mode="$1"
  case "$mode" in
    baseline) printf '%s\0' env -u SPINEL_JIT -u SPINEL_JIT_THRESHOLD "$baseline" ;;
    off) printf '%s\0' env -u SPINEL_JIT -u SPINEL_JIT_THRESHOLD "$spinel" ;;
    force) printf '%s\0' env -u SPINEL_JIT_THRESHOLD SPINEL_JIT=force "$spinel" ;;
    tiered\ *) printf '%s\0' env SPINEL_JIT=tiered "SPINEL_JIT_THRESHOLD=${mode#tiered }" "$spinel" ;;
  esac
}

# One run of one program in one mode: `first<TAB>steady` in milliseconds.
once() {
  local kind="$1" path="$2" mode="$3"
  local cmd=() out started ended
  while IFS= read -r -d '' word; do cmd+=("$word"); done < <(command_for "$mode")
  cmd=(${cap[@]+"${cap[@]}"} ${pin[@]+"${pin[@]}"} "${cmd[@]}" run "$path")
  if [[ "$kind" == yjit ]]; then
    out="$(WARMUP_ITRS=1 BENCH_ITRS=5 timeout -k 5 600 "${cmd[@]}")" || {
      echo "bench/jit.sh: failed: $mode $path" >&2; echo "$out" >&2; return 1
    }
    printf '%s\t%s\n' \
      "$(sed -n 's/^itr #1 (warmup): \([0-9.]*\) ms$/\1/p' <<< "$out")" \
      "$(sed -n 's/^median_ms: //p' <<< "$out" | tail -1)"
  else
    started="$(date +%s%N)"
    timeout -k 5 600 "${cmd[@]}" > /dev/null || { echo "bench/jit.sh: failed: $mode $path" >&2; return 1; }
    ended="$(date +%s%N)"
    LC_ALL=C awk -v ns="$((ended - started))" 'BEGIN { printf "%.1f\t%.1f\n", ns / 1e6, ns / 1e6 }'
  fi
}

rev="$(git -C "$repo_root" rev-parse --short HEAD)"
# Only the engine decides the numbers; an edit under bench/ does not.
git -C "$repo_root" diff --quiet HEAD -- crates core lib stdlib || rev="$rev with local changes"
before="$(load)"
during=()
work="$(mktemp -d "${TMPDIR:-/tmp}/spinel-bench-jit.XXXXXX")"
trap 'rm -rf -- "$work"' EXIT
mapfile -t list < <(programs)
for round in $(seq "$runs"); do
  during+=("$(load)")
  echo "== round $round of $runs (load ${during[${#during[@]} - 1]})" >&2
  for entry in "${list[@]}"; do
    IFS=$'\t' read -r kind name path <<< "$entry"
    line="   $name:"
    for i in "${!modes[@]}"; do
      reading="$(once "$kind" "$path" "${modes[$i]}")"
      printf '%s\n' "$reading" >> "$work/$kind.$name.$i"
      line+=" ${modes[$i]} ${reading/$'\t'/ \/ }"
    done
    echo "$line" >&2
  done
done
after="$(load)"

# The median of a column of numbers.
median() {
  LC_ALL=C sort -n | LC_ALL=C awk '{ v[NR] = $1 } END { printf "%.1f", NR % 2 ? v[(NR + 1) / 2] : (v[NR / 2] + v[NR / 2 + 1]) / 2 }'
}

# How far apart a program's rounds were in one mode, as a percentage of their
# median, for the reading the table shows (steady for a yjit-bench program,
# whole for a `bench/*.rb`): the median of that over every program and mode.
spread="$(
  for entry in "${list[@]}"; do
    IFS=$'\t' read -r kind name path <<< "$entry"
    for i in "${!modes[@]}"; do
      cut -f2 "$work/$kind.$name.$i" | LC_ALL=C sort -n | LC_ALL=C awk '
        { v[NR] = $1 }
        END {
          if (NR < 2) exit
          m = NR % 2 ? v[(NR + 1) / 2] : (v[NR / 2] + v[NR / 2 + 1]) / 2
          if (m > 0) printf "%.1f\n", (v[NR] - v[1]) / m * 100
        }'
    done
  done | median
)"
lowest="$(printf '%s\n' "${during[@]}" | LC_ALL=C sort -n | head -1)"
highest="$(printf '%s\n' "${during[@]}" | LC_ALL=C sort -n | tail -1)"

baseline_name=""
if [[ -n "$baseline" ]]; then
  baseline_name="\`baseline\`, ${BASELINE_NAME:-$(basename "$baseline")} with its JIT off"
fi
{
  echo "# Written by bench/jit.sh. Medians in milliseconds; do not edit."
  printf 'spinel\t%s\n' "$rev"
  [[ -n "$baseline_name" ]] && printf 'baseline\t%s\n' "$baseline_name"
  printf 'machine\t%s CPUs, 1-minute load average %s before, %s to %s at the start of each round, and %s after\n' \
    "$(cpus)" "$before" "$lowest" "$highest" "$after"
  printf 'runs\tthe median of %s runs each, taken in turns%s\n' "$runs" "$pinning"
  [[ "$runs" -gt 1 && -n "$spread" ]] && printf 'spread\t%s%%\n' "$spread"
  printf 'modes'; printf '\t%s' "${modes[@]}"; printf '\n'
  printf '#\tkind\tprogram\tmode\tfirst\tsteady\n'
  for entry in "${list[@]}"; do
    IFS=$'\t' read -r kind name path <<< "$entry"
    for i in "${!modes[@]}"; do
      printf '%s\t%s\t%s\t%s\t%s\n' "$kind" "$name" "${modes[$i]}" \
        "$(cut -f1 "$work/$kind.$name.$i" | median)" "$(cut -f2 "$work/$kind.$name.$i" | median)"
    done
  done
} > "$work/results.tsv"
render "$work/results.tsv" yjit
render "$work/results.tsv" file
mkdir -p "$(dirname "$results")"
cp "$work/results.tsv" "$results"
write_table
