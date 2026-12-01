//! The JIT against the interpreter (#120): the same programs, run once with
//! no JIT and once with it forced on, must answer the same; and tiered
//! (#121), at thresholds that leave each body interpreted for its first
//! entries and compiled after, the same again.
//!
//! The interpreter is the reference, so nothing here says what a program
//! answers, only that the two agree. What each case adds is a path through
//! compiled code: a bail-out at a send, at an overflow, at a redefined
//! operator, at a non-fixnum operand, for want of fuel. The JIT's own counts
//! show compiled code ran, so agreement is not two interpreters agreeing.
//!
//! Skipped under Miri, which cannot run Prism's C or Cranelift's code.
#![cfg(not(miri))]

use spinel_vm::jit::Stats;
use spinel_vm::{Heap, compile, interp};

/// How a run installs the JIT.
#[derive(Debug, Clone, Copy)]
enum Mode {
    Off,
    Force,
    /// Compiling a body on this entry.
    Tiered(u32),
}

/// What `source` answers, rendered, with the JIT forced on or not, and what
/// the JIT did.
fn run(source: &str, jit: bool, budget: Option<u64>) -> (Result<String, String>, Option<Stats>) {
    run_in(source, if jit { Mode::Force } else { Mode::Off }, budget)
}

/// What `source` answers, rendered, with the JIT installed as `mode` says,
/// and what the JIT did.
fn run_in(
    source: &str,
    mode: Mode,
    budget: Option<u64>,
) -> (Result<String, String>, Option<Stats>) {
    let parsed = spinel_parse::parse_file("(differential)", source.as_bytes());
    assert!(parsed.errors.is_empty(), "{source:?}: {:?}", parsed.errors);
    let iseq = compile::program(&parsed.program).expect("compiles");
    let mut heap = Heap::new();
    let mut scope = heap.scope();
    scope.bootstrap();
    spinel_core::boot(&mut scope);
    match mode {
        Mode::Off => {}
        Mode::Force => spinel_jit::install(&mut scope),
        Mode::Tiered(threshold) => spinel_jit::install_tiered(&mut scope, threshold),
    }
    if let Some(budget) = budget {
        scope.set_budget(Some(budget));
    }
    let mut frame = interp::Frame::new(iseq.locals.len());
    let answer = interp::eval_in(&mut scope, &mut frame, &iseq)
        .map(|value| interp::inspect(&mut scope, value))
        .map_err(|error| error.to_string());
    (answer, scope.jit_stats())
}

/// Run `source` both ways, check they agree, and answer the JIT's counts.
fn agree(source: &str) -> Stats {
    let (expected, none) = run(source, false, None);
    assert_eq!(none, None, "no JIT unless one is installed");
    let (got, stats) = run(source, true, None);
    assert_eq!(got, expected, "{source}");
    stats.expect("installed")
}

/// Agree, having run at least `at_least` instructions compiled.
fn agree_compiled(source: &str, at_least: u64) -> Stats {
    let stats = agree(source);
    assert!(
        stats.compiled > 0 && stats.ran >= at_least,
        "{source}\n  ran too little compiled: {stats:?}"
    );
    stats
}

const FIB: &str =
    "def fib(n)\n  if n < 2\n    n\n  else\n    fib(n - 1) + fib(n - 2)\n  end\nend\n";
const COUNT: &str =
    "def count(n)\n  i = 0\n  s = 0\n  while i < n\n    s = s + i\n    i += 1\n  end\n  s\nend\n";

#[test]
fn recursion_and_loops_run_compiled() {
    // `fib`'s test and branch are compiled, and it bails at each send.
    let stats = agree_compiled(&format!("{FIB}fib(15)"), 5_000);
    assert!(stats.entered >= 1_973, "a frame per call: {stats:?}");
    // The whole loop is compiled. It runs compiled until the first turn
    // check, a slice of 4,096 instructions, and the interpreter finishes it,
    // since compiled code is entered only at a body's first instruction.
    agree_compiled(&format!("{COUNT}count(10_000)"), 4_000);
    agree_compiled(
        "def depth(n) = n == 0 ? 0 : depth(n - 1) + 1\ndepth(3_000)",
        3_000,
    );
    agree_compiled(
        "def f(n)\n  i = 0\n  while true\n    i += 1\n    next if i < 5\n    break if i > n\n  end\n  i\nend\nf(100)",
        500,
    );
}

#[test]
fn an_answer_past_the_fixnum_range_bails_to_the_interpreters_bignum() {
    agree_compiled(
        "def inc(a) = a + 1\ndef dec(a) = a - 1\n\
         [inc(4611686018427387903), dec(-4611686018427387904), inc(1), dec(1)]",
        6,
    );
    // Overflow part-way through a compiled loop.
    agree_compiled(
        "def grow(x)\n  i = 0\n  while i < 70\n    x = x + x\n    i += 1\n  end\n  x\nend\ngrow(1)",
        300,
    );
}

#[test]
fn operands_that_are_not_two_fixnums_bail_with_their_operands() {
    agree_compiled(
        "def add(a, b) = a + b\ndef lt(a, b) = a < b\n\
         [add(1, 2), add('a', 'b'), add(1.5, 2), add([1], [2]), add(1, 2.5),\n\
          lt(1, 2), lt(1.0, 2), lt('a', 'b'), (lt(1, nil) rescue $!.class)]",
        6,
    );
}

#[test]
fn every_comparison_agrees_and_a_bail_writes_back_every_operand() {
    // The six answers are on the stack when `NewArray` bails.
    agree_compiled(
        "def cmp(a, b) = [a < b, a <= b, a > b, a >= b, a == b, a != b]\n\
         [cmp(1, 2), cmp(2, 1), cmp(2, 2), cmp(-5, 3), cmp(1, 'x')]",
        48,
    );
}

#[test]
fn a_redefined_operator_is_heard_by_compiled_code() {
    agree_compiled(
        "def plus(a) = a + 1\ndef lt(a) = a < 1\nbefore = [plus(1), lt(0)]\n\
         class Integer\n  def +(other) = 42\n  def <(other) = :less\nend\n\
         [before, plus(1), lt(0)]",
        4,
    );
    agree_compiled(
        "def same(a, b) = [a == b, a != b]\nbefore = same(1, 2)\n\
         class Integer\n  def ==(other) = true\nend\n[before, same(1, 2)]",
        4,
    );
}

#[test]
fn defaults_safe_navigation_and_short_circuits() {
    agree_compiled(
        "def opt(a, b = a + 1, c = b + 1) = [a, b, c]\n[opt(1), opt(1, 5), opt(1, 5, 9)]",
        6,
    );
    agree("def kw(a:, b: a + 2) = a + b\n[kw(a: 1), kw(a: 1, b: 3)]");
    agree_compiled(
        "def safe(x) = x&.succ\n[safe(nil), safe(1), safe(false)]",
        3,
    );
    agree_compiled(
        "def both(a, b) = a && b\ndef either(a, b) = a || b\n\
         [both(1, nil), both(nil, 1), both(1, 2), both(false, 1),\n\
          either(nil, 2), either(false, nil), either(1, 2)]",
        14,
    );
    agree_compiled(
        "def pick(a)\n  if a\n    1\n  elsif a.nil?\n    2\n  else\n    3\n  end\nend\n\
         [pick(true), pick(nil), pick(false), pick(0)]",
        4,
    );
}

#[test]
fn locals_holding_objects_move_as_the_interpreter_moves_them() {
    agree_compiled(
        "def swap(a, b)\n  t = a\n  a = b\n  b = t\n  [a, b]\nend\n\
         r = swap('x', [1])\nr[0] << 2\n[r, swap(nil, :s), swap(self, 1.5)]",
        10,
    );
    agree_compiled(
        "def chain(a)\n  x = y = a\n  [x, y]\nend\n[chain(1), chain('s')]",
        4,
    );
}

#[test]
fn blocks_exceptions_ensure_and_early_returns() {
    agree("[1, 2, 3].map { |x| x + 1 }");
    agree("def outer(k)\n  [1, 2].map { |x| x + k }\nend\nouter(10)");
    agree_compiled(
        "def early(n)\n  return n if n > 3\n  n + 10\nend\n[early(1), early(5)]",
        4,
    );
    agree(
        "def div(a, b) = a / b\nbegin\n  div(1, 0)\nrescue ZeroDivisionError => e\n  e.message\nend",
    );
    agree(
        "$log = []\ndef ens(a)\n  begin\n    a + 1\n  ensure\n    $log << a - 1\n  end\nend\n[ens(1), ens(2), $log]",
    );
    agree("def boom(a)\n  a + 1\n  raise 'no'\nend\n(boom(1) rescue $!.message)");
    agree(
        "def c(x)\n  case x\n  when 1 then :one\n  when 2 then :two\n  else :many\n  end\nend\n[c(1), c(2), c(3)]",
    );
}

#[test]
fn integer_multiplication_division_and_modulo_floor_and_bail_past_the_range() {
    agree_compiled(
        "def ops(a, b) = [a * b, a / b, a % b, -a]\n\
         [ops(7, 2), ops(-7, 2), ops(7, -2), ops(-7, -2), ops(6, 3), ops(0, 5),\n\
          ops(4611686018427387903, 1), ops(-4611686018427387904, 1)]",
        80,
    );
    // Past the fixnum range: a Bignum, which the interpreter makes.
    agree_compiled(
        "def mul(a, b) = a * b\ndef div(a, b) = a / b\ndef neg(a) = -a\n\
         [mul(4611686018427387903, 2), mul(3037000499, 3037000499), mul(-2147483648, 2147483648),\n\
          div(-4611686018427387904, -1), neg(-4611686018427387904), neg(4611686018427387903)]",
        12,
    );
    // A zero divisor raises in the interpreter.
    agree_compiled(
        "def div(a, b) = a / b\ndef mod(a, b) = a % b\n\
         [(div(1, 0) rescue $!.message), (mod(1, 0) rescue $!.class), div(9, 4), mod(-9, 4)]",
        6,
    );
    // A loop of them, compiled through.
    agree_compiled(
        "def digits(n)\n  s = 0\n  while n > 0\n    s = s * 3 + n % 10\n    n = n / 10\n  end\n  s\nend\n\
         [digits(123456789), digits(4611686018427387903)]",
        200,
    );
}

#[test]
fn float_arithmetic_on_flonums_and_the_doubles_that_need_the_heap() {
    agree_compiled(
        "def ops(a, b) = [a + b, a - b, a * b, a / b, a < b, a <= b, a > b, a >= b, a == b, a != b, -a]\n\
         [ops(1.5, 2.25), ops(-3.0, 0.5), ops(2.0, 2.0), ops(1.0e10, 3.0e-5)]",
        60,
    );
    // Answers no flonum holds: zero, minus zero, an infinity, NaN, the
    // extremes. Bail-outs, to the interpreter's heap `Float`.
    agree_compiled(
        "def sub(a, b) = a - b\ndef mul(a, b) = a * b\ndef div(a, b) = a / b\ndef neg(a) = -a\n\
         [sub(1.5, 1.5), neg(sub(1.5, 1.5)), mul(1.0e200, 1.0e200), div(1.0, 3.0e-300),\n\
          mul(1.0e-200, 1.0e-200), (div(0.5, 0.0) rescue $!.class), neg(2.5), mul(-1.5, 0.0)]",
        8,
    );
    // Mixed operands, `%`, and Floats past the band are the interpreter's.
    agree_compiled(
        "def add(a, b) = a + b\ndef mod(a, b) = a % b\ndef lt(a, b) = a < b\n\
         [add(1, 2.5), add(2.5, 1), mod(7.5, 2.0), lt(1.0, 2), lt(1.0e300, 1.0e301), add(1.0e300, 1.0)]",
        2,
    );
    agree_compiled(
        "def norm(x, y, z)\n  i = 0\n  s = 0.0\n  while i < 100\n    s = s + x * x + y * y - z / 3.0\n    i += 1\n  end\n  s\nend\nnorm(1.5, 2.5, 0.75)",
        2_000,
    );
}

#[test]
fn a_float_body_called_from_an_integer_loop_runs_compiled_at_every_call() {
    let stats = agree_compiled(
        "def dist(a, b) = a * a + b * b\n\
         def calls(n, x, y)\n  i = 0\n  last = nil\n  while i < n\n    last = dist(x, y)\n    i += 1\n  end\n  [i, last]\nend\n\
         calls(2_000, 1.5, 2.5)",
        2_000,
    );
    assert!(stats.entered >= 2_000, "a frame per call: {stats:?}");
}

#[test]
fn a_redefined_float_or_integer_operator_is_heard_by_compiled_code() {
    agree_compiled(
        "def f(a, b) = [a * b, a / b, -a]\nbefore = [f(1.5, 2.0), f(6, 4)]\n\
         class Float\n  def *(o) = :times\n  def -@ = :neg\nend\n\
         class Integer\n  def /(o) = :over\nend\n[before, f(1.5, 2.0), f(6, 4)]",
        8,
    );
}

#[test]
fn symbols_floats_and_not_are_immediates() {
    agree_compiled(
        "def f(x) = [:a, :b, 2.5, -0.5, !x, !!x, x ? :yes : :no]\n\
         [f(nil), f(false), f(0), f(:s), f(1.5), f('str'), f([])]",
        20,
    );
    agree_compiled(
        "class Odd\n  def ! = :odd\nend\ndef f(x) = !x\n[f(Odd.new), f(nil), f(1)]",
        2,
    );
}

#[test]
fn a_blocks_enclosing_locals_are_read_and_written_in_place() {
    agree("def sum(a)\n  s = 0\n  a.each { |x| s = s + x }\n  s\nend\nsum([1, 2, 3, 40])");
    agree(
        "def nest(n)\n  t = 0\n  n.times { |i| n.times { |j| t = t + i * j } }\n  t\nend\nnest(20)",
    );
    agree(
        "def capture\n  x = 1\n  inc = -> { x = x + 1 }\n  get = -> { x }\n  inc.call\n  inc.call\n  [get.call, x]\nend\ncapture",
    );
    // A heap value written to an enclosing scope, then used there.
    agree(
        "def collect(a)\n  last = nil\n  a.each { |x| last = x }\n  [last, last.size]\nend\ncollect(['a', 'bb', 'ccc'])",
    );
    let stats = agree(
        "def total(n)\n  t = 0\n  i = 0\n  [1] .each { while i < n\n    t = t + i\n    i = i + 1\n  end }\n  t\nend\ntotal(1_000)",
    );
    assert!(
        stats.ran > 4_000,
        "the block's loop ran compiled: {stats:?}"
    );
}

#[test]
fn instance_variables_through_the_inline_caches() {
    let point = "class P\n  def initialize(x, y)\n    @x = x\n    @y = y\n  end\n\
                 def norm = @x * @x + @y * @y\n  def move(d)\n    @x = @x + d\n    @y = @y - d\n    self\n  end\n\
                 def x = @x\nend\n";
    agree_compiled(
        &format!("{point}p = P.new(3, 4)\n[p.norm, p.move(1).norm, p.move(1).move(2).norm, p.x]"),
        20,
    );
    // A second shape at the same sites, a heap value written, an ivar never
    // assigned, and a frozen receiver: each the interpreter's.
    agree_compiled(
        &format!(
            "{point}class Q < P\n  def initialize(x, y)\n    @z = 0\n    super\n  end\nend\n\
             a = P.new(1, 2)\nb = Q.new(1, 2)\n\
             r = [a.norm, b.norm, a.norm, b.move(3).norm, a.move(1.5).norm]\n\
             c = P.new('s', 't')\nr << (c.move(1) rescue $!.class)\n\
             f = P.new(1, 1).freeze\nr << (f.move(1) rescue $!.class) << f.norm\nr"
        ),
        20,
    );
    agree_compiled(
        "class C\n  def get = @never\n  def set(v)\n    @v = v\n    @v\n  end\nend\nc = C.new\n\
         [c.get, c.set(1), c.set(:a), c.set('s'), c.set(2.5), c.set(nil), C.new.set(nil)]",
        4,
    );
    // The first call fills the caches, at the bail-outs; the next run
    // compiled through.
    agree_compiled(
        "class Acc\n  def initialize\n    @n = 0\n  end\n  def run(k)\n    i = 0\n    while i < k\n      @n = @n + i\n      i += 1\n    end\n    @n\n  end\nend\n\
         a = Acc.new\n[a.run(1), a.run(500), a.run(10)]",
        3_000,
    );
    // Every kind of immediate is written in place: a flonum, a symbol, nil.
    agree_compiled(
        "class W\n  def initialize\n    @f = 0.0\n    @s = nil\n  end\n  def run(k)\n    i = 0\n    while i < k\n      @f = @f + 0.5\n      @s = :x\n      @s = nil\n      i += 1\n    end\n    [@f, @s]\n  end\nend\n\
         w = W.new\n[w.run(1), w.run(300)]",
        3_000,
    );
}

#[test]
fn a_heap_value_compiled_code_stores_in_a_local_outlives_a_collection() {
    // `x` is the only reference left to the String once `@a` is cleared, and
    // compiled code put it there; under `GC.stress` the next allocation
    // collects, before the loop has rooted anything else.
    agree_compiled(
        "class H\n  def initialize(s)\n    @a = s\n  end\n  def take\n    x = @a\n    @a = nil\n    y = 'q' * 64\n    [x, x.size]\n  end\nend\n\
         H.new('w' * 50).take\nh = H.new('z' * 100)\n50_000.times { |i| [i] }\n\
         GC.stress = true\nr = h.take\nGC.stress = false\n[r[0] == 'z' * 100, r[1]]",
        2,
    );
    // The same through an enclosing scope's local.
    agree_compiled(
        "def outer\n  o = 'k' * 80\n  r = nil\n  50_000.times { |i| [i] }\n  GC.stress = true\n  [1].each do\n    x = o\n    o = nil\n    y = 'q' * 64\n    r = [x == 'k' * 80, x.size]\n  end\n  GC.stress = false\n  r\nend\n\
         [outer, outer]",
        2,
    );
}

#[test]
fn threads_take_turns_through_compiled_loops() {
    agree_compiled(
        &format!(
            "{COUNT}threads = (1..3).map {{ |k| Thread.new {{ count(20_000 * k) }} }}\n\
             [count(5_000), threads.map(&:value)]"
        ),
        10_000,
    );
}

#[test]
fn compiled_code_charges_the_budget_instruction_for_instruction() {
    // A loop that never ends is stopped by the budget either way.
    let spin = "def spin\n  i = 0\n  while true\n    i += 1\n  end\nend\nspin";
    assert_eq!(
        run(spin, false, Some(100_000)).0,
        run(spin, true, Some(100_000)).0
    );
    assert!(run(spin, true, Some(100_000)).0.is_err());

    // The fewest instructions a program needs is the same compiled: compiled
    // code runs one exactly when the interpreter would have.
    the_fewest_instructions_agree(&format!("{COUNT}count(300)"), 2_000);
    // The same where the frames are pushed and popped by the interpreter's
    // call loop, which enters each one's compiled code on the fuel its
    // stretch has left (#931).
    the_fewest_instructions_agree(&format!("{FIB}fib(12)"), 1_000);
}

/// The fewest instructions `source` needs is the same with the JIT forced,
/// with more than `ran` of them run compiled.
fn the_fewest_instructions_agree(source: &str, ran: u64) {
    let passes = |jit: bool, budget: u64| run(source, jit, Some(budget)).0.is_ok();
    let (mut low, mut high) = (1u64, 1_000_000u64);
    assert!(passes(false, high));
    while low < high {
        let middle = u64::midpoint(low, high);
        if passes(false, middle) {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    assert!(
        passes(true, low),
        "{source}\nthe JIT needs more than the {low} the interpreter does"
    );
    assert!(
        !passes(true, low - 1),
        "{source}\nthe JIT ran in fewer than the {low} the interpreter needs"
    );
    let (_, stats) = run(source, true, Some(low));
    let stats = stats.unwrap();
    assert!(stats.ran > ran, "{source}\n{stats:?}");
}

#[test]
fn constants_are_read_through_their_sites_caches() {
    agree_compiled(
        "K = 5\nmodule Mod\n  K = 7\n  def self.get = K\nend\ndef get_k = K\n\
         class Node\n  def initialize(l, r)\n    @l = l\n    @r = r\n  end\n\
         def check = @l ? 1 + @l.check + @r.check : 1\nend\n\
         def make(d) = d == 0 ? Node.new(nil, nil) : Node.new(make(d - 1), make(d - 1))\n\
         [get_k, get_k, Mod.get, Mod.get, make(4).check, make(4).check, ::K, Mod::K]",
        100,
    );
    // A body that starts with a constant read runs compiled once its cache
    // holds it: three instructions a call, two of them reads.
    // So it runs as many instructions compiled as its twin that adds two
    // literals, but for the first call's, which fills the cache.
    let literal = agree_compiled(
        "K = 3\ndef k = 3 + 3\ndef run = 200.times { k }\nrun\nk",
        500,
    );
    let read = agree_compiled(
        "K = 3\ndef k = K + K\ndef run = 200.times { k }\nrun\nk",
        500,
    );
    assert!(
        read.ran + 3 >= literal.ran,
        "the reads ran compiled: {read:?} against {literal:?}"
    );
    // A constant assigned between two reads, one removed, and one read
    // under two lexical scopes.
    agree_compiled(
        "def get = [C, C + 1]\nC = 1\na = get\nObject.send(:remove_const, :C)\nC = 2\nb = get\n\
         Object.send(:remove_const, :C)\nc = (get rescue $!.class)\n\
         class A\n  K = :a\nend\nclass B\n  K = :b\nend\nK = :top\nblk = proc { K }\n\
         code = 'def k = K'\nA.class_eval(code)\nB.class_eval(code)\n\
         [a, b, c, A.new.k, B.new.k, A.new.k, A.class_eval(&blk), B.class_eval(&blk), blk.call]",
        4,
    );
    // A name with an autoload is the interpreter's to load; once loaded,
    // the read is compiled like any other.
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("differential-autoload");
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    let zed = dir.join("zed.rb");
    std::fs::write(&zed, "Zed = 42\n").expect("the autoloaded file");
    agree(&format!(
        "K2 = 3\nautoload :Zed, {:?}\ndef get = [K2, Zed]\n[get, get, get]",
        zed.display().to_string()
    ));
    // An autoload of another name leaves a read the cache answers compiled.
    let read = agree_compiled(
        "autoload :Unused, '/nonexistent/unused'\nK = 3\ndef k = K + K\ndef run = 200.times { k }\nrun\nk",
        500,
    );
    assert!(
        read.ran + 3 >= literal.ran,
        "the reads ran compiled with an autoload elsewhere: {read:?} against {literal:?}"
    );
}

#[test]
fn a_constant_compiled_code_stores_in_a_local_outlives_a_collection() {
    agree_compiled(
        "S = 'x' * 50\ndef take\n  x = S\n  Object.send(:remove_const, :S)\n  y = 'q' * 64\n  [x == 'x' * 50, x.size]\nend\n\
         50_000.times { |i| [i] }\nGC.stress = true\nr = take\nGC.stress = false\nr",
        2,
    );
}

/// The measured table `spinel-vm`'s own end-to-end test holds the interpreter
/// to, with the JIT forced on: every row's methods, and the core library's
/// methods each calls, compiled on first entry.
#[test]
fn the_eval_table_answers_the_same_with_the_jit_forced() {
    eval_table(Mode::Force);
}

/// The same table tiered at a threshold of 1, which is forced by another
/// door.
#[test]
fn the_eval_table_answers_the_same_tiered_at_1() {
    eval_table(Mode::Tiered(1));
}

/// And at 2, where every body runs interpreted once and is compiled on its
/// second entry: each of a row's bodies that is entered twice meets its
/// code mid-program.
#[test]
fn the_eval_table_answers_the_same_tiered_at_2() {
    eval_table(Mode::Tiered(2));
}

/// Held by each run of the table: its rows ask what the process's file
/// descriptors are (a closed pipe's number handed out again), which a second
/// table running on another thread of this process would change under them.
static EVAL_TABLE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn eval_table(mode: Mode) {
    const TABLE: &str = include_str!("../../spinel-vm/tests/eval.txt");
    let _alone = EVAL_TABLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut checked = 0;
    let mut ran = 0;
    let mut wrong = Vec::new();
    for (index, line) in TABLE.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (source, want) = line.split_once("  #=> ").expect("a measured row");
        checked += 1;
        let (got, stats) = run_in(source, mode, None);
        ran += stats.expect("installed").ran;
        if got.as_deref() != Ok(want) {
            wrong.push(format!(
                "eval.txt:{}: {source}\n  ruby: {want}\n  jit ({mode:?}):  {got:?}",
                index + 1
            ));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    assert!(checked > 1_500, "the table lost its rows: {checked}");
    assert!(
        ran > 100_000,
        "compiled code barely ran ({mode:?}): {ran} instructions"
    );
}

/// Programs that each reach compiled code a different way, tiered at
/// thresholds from 2 up: each answers as the interpreter does, and the
/// higher the threshold, the more entries ran interpreted.
#[test]
fn tiered_thresholds_answer_as_the_interpreter_does() {
    let programs = [
        format!("{FIB}fib(15)"),
        format!("{COUNT}[count(10), count(10_000), count(3)]"),
        "def inc(a) = a + 1\n(1..50).map { |i| inc(i == 40 ? 4611686018427387903 : i) }".to_owned(),
        "def add(a, b) = a + b\n[1, 'a', 1.5, [1]].flat_map { |x| 20.times.map { add(x, x) } }.uniq"
            .to_owned(),
        "def plus(a) = a + 1\nbefore = 10.times.map { plus(1) }\n\
         class Integer\n  def +(other) = 42\nend\n[before, 10.times.map { plus(1) }]"
            .to_owned(),
        "K = 5\nclass Node\n  def initialize(l, r)\n    @l = l\n    @r = r\n  end\n\
         def check = @l ? K + @l.check + @r.check : 1\nend\n\
         def make(d) = d == 0 ? Node.new(nil, nil) : Node.new(make(d - 1), make(d - 1))\n\
         [make(6).check, make(6).check]"
            .to_owned(),
    ];
    for source in &programs {
        let (expected, _) = run_in(source, Mode::Off, None);
        let mut cold_before = 0;
        for threshold in [2, 3, 10, 100] {
            let (got, stats) = run_in(source, Mode::Tiered(threshold), None);
            assert_eq!(got, expected, "threshold {threshold}: {source}");
            let stats = stats.expect("installed");
            assert!(
                stats.cold >= cold_before,
                "threshold {threshold} ran fewer entries interpreted than a lower one: {source}\n{stats:?}"
            );
            cold_before = stats.cold;
        }
    }
    // `fib(15)` enters `fib` 1,973 times: interpreted for the first nine,
    // compiled on the tenth, and entered compiled for each of the rest.
    let (_, forced) = run_in(&format!("{FIB}fib(15)"), Mode::Force, None);
    let (_, tiered) = run_in(&format!("{FIB}fib(15)"), Mode::Tiered(10), None);
    let (forced, tiered) = (forced.unwrap(), tiered.unwrap());
    assert_eq!(forced.entered, 1_973, "{forced:?}");
    assert_eq!(
        (tiered.compiled, tiered.cold, tiered.entered),
        (1, 9, 1_964),
        "{tiered:?}"
    );
    // A body entered fewer times than the threshold is never compiled.
    let (_, never) = run_in("def f(a) = a + 1\n[f(1), f(2)]", Mode::Tiered(1_000), None);
    let never = never.unwrap();
    assert_eq!((never.compiled, never.entered), (0, 0), "{never:?}");
}

/// The fewest instructions a program needs is the same tiered as
/// interpreted: entries before the threshold run interpreted and charge as
/// they always did, and those after run compiled and charge the same.
#[test]
fn tiered_code_charges_the_budget_instruction_for_instruction() {
    for source in [
        format!("{FIB}fib(12)"),
        format!("{COUNT}5.times {{ count(300) }}"),
    ] {
        let passes = |mode: Mode, budget: u64| run_in(&source, mode, Some(budget)).0.is_ok();
        let (mut low, mut high) = (1u64, 1_000_000u64);
        assert!(passes(Mode::Off, high));
        while low < high {
            let middle = u64::midpoint(low, high);
            if passes(Mode::Off, middle) {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        for threshold in [2, 3] {
            let mode = Mode::Tiered(threshold);
            assert!(
                passes(mode, low),
                "{source}\n{mode:?} needs more than {low}"
            );
            assert!(
                !passes(mode, low - 1),
                "{source}\n{mode:?} ran in fewer than {low}"
            );
            let (_, stats) = run_in(&source, mode, Some(low));
            assert!(
                stats.unwrap().ran > 0,
                "{source}\n{mode:?} ran nothing compiled"
            );
        }
    }
}
