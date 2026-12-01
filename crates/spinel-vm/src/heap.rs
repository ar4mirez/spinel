//! `Heap`: one per Ractor, with a precise non-moving mark-sweep collector.
//!
//! # The rule
//!
//! **A `Value` that Rust holds across an allocation must be in a [`HandleScope`].**
//!
//! It is not a convention. [`Heap`] has no method that allocates: allocation is
//! [`HandleScope::alloc`], which returns a [`Handle`] and never a bare pointer, and a
//! `Handle` is an index into the scope's root stack. So an object that the collector
//! cannot see is not a mistake a primitive can make — it is a program that does not
//! compile. A scope pops its own handles when it drops, and a nested scope's handle
//! cannot escape into its parent, because `Handle` borrows the scope it came from.
//!
//! # The collector
//!
//! Precise, non-moving, stop-the-world mark-sweep, as `docs/engine.md` specifies.
//! Precise because every root is known: today the root set is exactly the handle stack,
//! and the VM stack, frames, the current exception, and the per-heap tables each plug
//! into [`Heap::mark`] as their slice lands. Non-moving because it is the simplest
//! correct thing, and because handles make a moving collector a contained change later.
//! Nothing runs concurrently with Ruby code, so there is no write barrier.
//!
//! Objects up to 512 bytes come from size-classed free lists carved out of 64 KiB
//! blocks; anything larger gets its own allocation. Sweeping rebuilds the free lists
//! from every unmarked cell, so a dead object and a never-used cell take the same path.
//!
//! # Layout of a cell
//!
//! | offset | live object | free cell |
//! |---|---|---|
//! | 0 | `class` | next free cell |
//! | 8 | `len` | — |
//! | 12 | `flags` | zero: not allocated, which is what makes it free |
//! | 13 | `payload` | — |
//! | 14 | shape id | — |
//! | 16.. | `len` slots, or `len` bytes | — |

use std::alloc;
use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::Arc;

use crate::class::{ClassId, Classes, CrefId, Method};
use crate::shape::{ShapeId, Shapes};
use crate::value::{SymbolId, SymbolMap, SymbolSet, Value};

mod copy;
pub use copy::{ExportError, Imported, Msg, Refusal};
pub(crate) use copy::{Options, Stop, is_hidden};

/// Cell sizes, in bytes. Powers of two so the class index is one shift.
const SIZE_CLASSES: [usize; 5] = [32, 64, 128, 256, 512];
const CLASS_COUNT: usize = SIZE_CLASSES.len();
/// The smallest cell, and the shift that turns a cell size into a class index.
const MIN_CELL_SHIFT: u32 = 5;
/// Above this, an object gets its own allocation in the large-object list.
const MAX_CELL: usize = SIZE_CLASSES[CLASS_COUNT - 1];

/// One block holds cells of a single size.
const BLOCK_SIZE: usize = 64 * 1024;
const BLOCK_ALIGN: usize = 16;

/// The first collection happens after this much allocation, and it is the floor for
/// every threshold after it. A fixed threshold would collect constantly once the live
/// set passed it.
const MIN_GC_BYTES: usize = 1024 * 1024;

/// Set while an object is reachable in the current cycle, cleared as it is swept.
///
/// `docs/engine.md`'s `frozen` and `ractor-shareable` bits are [`FROZEN`] and
/// [`SHAREABLE`].
const MARKED: u8 = 0b1;

/// Set by `Object#freeze`, and never cleared: Ruby has no `unfreeze`.
///
/// One of the two bits `docs/engine.md` reserves in the header. It lives on the
/// object rather than in a side table because `frozen?` is asked on the hot
/// path of every mutating method, and a side table would be a lookup there.
///
/// On a String's byte buffer, a classless cell Ruby never sees, it says the
/// buffer is shared by more than one String and is never written again
/// (`strings.rs`, #619).
const FROZEN: u8 = 0b10;

/// Set on an object whose instance variables live in the heap's side table
/// rather than in its first slot — a `String`, an `Array`, anything whose
/// payload is its own representation. Gates the lookup, so tracing an object
/// that holds none stays a flag test.
const SIDE_IVARS: u8 = 0b100;

/// Set on a *chilled* String (#263): a literal in a file with no
/// `frozen_string_literal` comment. `frozen?` is false, but the first mutation
/// clears it and warns that the literal will be frozen in the future.
const CHILLED: u8 = 0b1000;

/// [`CHILLED`]'s twin for what `Symbol#to_s` answers, which warns in other
/// words.
const CHILLED_SYMBOL: u8 = 0b1_0000;

/// A String temporarily locked (#797), CRuby's `STR_TMPLOCK`: an
/// `IO::Buffer.for` block's String, whose bytes the buffer writes while
/// every mutator raises "can't modify string; temporarily locked".
///
/// Both chilled bits, a pair no chilled String carries, since a String is
/// unchilled before it is locked, as `rb_str_modify` unchills it first in
/// CRuby. Every flag bit is taken, and a pair costs no path a new bit would
/// not: whatever declines a chilled receiver — the light `String#<<`, the
/// cached instance-variable writes — declines a locked one, and the Ruby
/// half it falls back to meets the lock in `__unchill__`. [`HandleScope::chilled`]
/// and [`HandleScope::unchill`] see no chill in the pair, freezing keeps it,
/// and a copy never carries it.
pub(crate) const TMPLOCK: u8 = CHILLED | CHILLED_SYMBOL;

/// What freezing leaves of `flags`: frozen, and no longer chilled, though
/// still [`TMPLOCK`]ed if it was, as CRuby's `rb_obj_freeze` leaves
/// `STR_TMPLOCK` for `rb_str_unlocktmp` to clear.
pub(crate) const fn frozen_flags(flags: u8) -> u8 {
    if flags & TMPLOCK == TMPLOCK {
        flags | FROZEN
    } else {
        (flags | FROZEN) & !TMPLOCK
    }
}

/// Set on a `Hash` a `ruby2_keywords` method collected from its caller's
/// keywords (#200), so that splatting it back out passes them as keywords.
/// A header bit rather than an ivar because `Hash#inspect` must not show it
/// and `dup` must not copy it: the copy is a fresh cell, measured unmarked.
const KEYWORDS: u8 = 0b10_0000;

/// Set on a `Proc` made shareable (#118): by `Ractor.make_shareable`,
/// `Ractor.shareable_proc` or `shareable_lambda`, once its `self` and the
/// variables it reads outside itself were found shareable and its
/// environment was replaced by a copy holding only those. On a `Proc`,
/// always with [`FROZEN`]. `docs/engine.md`'s `ractor-shareable` bit: a
/// frozen `Proc` is not shareable without it, and one with it crosses
/// between Ractors as a copy where any other `Proc` is refused.
///
/// The one object that has it without [`FROZEN`] is `ENV` (#865), which
/// CRuby 4.0.9 shares unfrozen: its state is the process's environment, not
/// its own. A copy of an object with this bit is shareable whatever it
/// holds, keeps its singleton class, so each Ractor's `ENV` has `ENV`'s
/// methods, and carries none of the original's instance variables
/// (`heap/copy.rs`).
///
/// ponytail: `Proc#dup` and `#clone` make a cell without it, so the copy of
/// a shareable `Proc` is not shareable, where CRuby's is. Carrying it is a
/// line in the `Proc` copy when a program needs it.
const SHAREABLE: u8 = 0b100_0000;

/// Set from allocation until the cell is swept onto a free list.
///
/// The collector never reads it. It exists so that storing a `Value` can assert, in
/// debug builds and under Miri, that the object is still alive — see
/// [`HandleScope::storable`]. A cell that has never held an object has it clear,
/// because blocks arrive zeroed.
const ALLOCATED: u8 = 0b1000_0000;

/// How to read the bytes after the header — and so, whether the collector descends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Payload {
    /// `len` [`Value`]s. The collector traces every one.
    Slots,
    /// `len` raw bytes: a `String`'s characters, a bignum's limbs. Never traced.
    Bytes,
}

/// The 16 bytes in front of every heap object.
#[repr(C)]
struct Header {
    /// The object's class. `None` until bootstrap classes land in #8; traced when it
    /// is not, because a collector that cannot follow a class pointer is one that has
    /// to be rewritten to gain one.
    class: Option<Value>,
    /// `Value` slots, or bytes.
    len: u32,
    flags: u8,
    payload: Payload,
    /// Which instance variables the object holds, and at what index. Two
    /// bytes, already paid for by the alignment of `class`. [`ShapeId::NONE`]
    /// on an object whose class has a representation of its own — see
    /// `shape.rs`.
    shape: ShapeId,
}

// R1: the header is two words. Checked by the compiler, because every size class and
// every slot offset in this file is derived from it.
const _: () = {
    assert!(size_of::<Header>() == 16);
    assert!(align_of::<Header>() == 8);
};

/// One object's instance variables, as [`HandleScope::ivar_view`] found
/// them, beside every `GetIvar` site's cache: a frame's `self`, looked at
/// once for a run of instructions that read it rather than at every read.
///
/// Raw pointers, because what makes them good is not something a borrow can
/// say: the object keeps its shape and its storage, and no cache is filled,
/// for as long as nothing allocates, collects, assigns an instance variable
/// other than in place or runs the closure that fills caches. A run of the
/// interpreter's light instructions does none of those: the only write it
/// makes, [`HandleScope::cached_set_ivar`]'s or [`IvarView::write`]'s,
/// overwrites a slot of storage that stays where it was, in the shape it
/// had, and a read through the view after it reads the slot as it is then.
/// Nor does a primitive's light form a stretch answers in place, but for an
/// `attr_reader`'s miss, which fills that site's cache: the view is then
/// pointed at the caches again ([`HandleScope::refresh_ivar_view`]) rather
/// than made again.
pub(crate) struct IvarView {
    /// The object's shape, or [`IvarView::NOTHING`] when its instance
    /// variables are not in storage of its own: then nothing is answered.
    shape: ShapeId,
    values: *const Value,
    len: usize,
    caches: *const crate::callcache::IvarEntry,
    caches_len: usize,
}

impl IvarView {
    /// A shape no cache entry holds: entries are empty, `NONE`, or a shape
    /// that holds the name they found, which `ROOT` holds none of.
    const NOTHING: ShapeId = ShapeId::ROOT;

    /// What the site whose cache is `slot` reads: the value at the index its
    /// cache names, when the cache was filled for the shape this view saw.
    ///
    /// # Safety
    ///
    /// Nothing may have allocated, collected, assigned an instance variable
    /// other than through [`HandleScope::cached_set_ivar`], or filled a
    /// cache since [`HandleScope::ivar_view`] made this view, on the heap it
    /// was made from — or since [`HandleScope::refresh_ivar_view`] last
    /// pointed it at the caches, for a cache filled.
    #[inline(always)]
    pub(crate) unsafe fn read(&self, slot: u32) -> Option<Value> {
        let slot = slot as usize;
        if slot >= self.caches_len {
            return None;
        }
        // SAFETY: within the cache table, which the caller's promise keeps
        // where it was and as long as it was.
        let entry = unsafe { self.caches.add(slot).read() };
        let index = entry.index as usize;
        if (entry.shape != self.shape) | (index >= self.len) {
            return None;
        }
        // SAFETY: a shape other than `NOTHING` means `values` is the
        // object's storage of `len` slots, which the promise keeps live and
        // in place.
        Some(unsafe { self.values.add(index).read() })
    }

    /// The write the `SetIvar` site whose cache is `slot` makes of `value`,
    /// an immediate, to `object`, the object this view was made of, when
    /// its cache was filled for the shape this view saw and `object` is
    /// neither frozen nor chilled: [`HandleScope::cached_set_ivar`]'s
    /// overwrite in place, with one of the object's headers looked at
    /// rather than both (#750). Answers whether it wrote; when it did not,
    /// nothing changed.
    ///
    /// # Safety
    ///
    /// As for [`IvarView::read`], and `object` is the object
    /// [`HandleScope::ivar_view`] made this view of.
    #[inline(always)]
    pub(crate) unsafe fn write(&self, object: Value, slot: u32, value: Value) -> bool {
        let slot = slot as usize;
        if slot >= self.caches_len || !value.is_immediate() {
            return false;
        }
        // SAFETY: as in `read`.
        let entry = unsafe { self.caches.add(slot).read() };
        let index = entry.index as usize;
        if (entry.shape != self.shape) | (index >= self.len) {
            return false;
        }
        // A shape other than `NOTHING` came from a heap object's header.
        let Some(pointer) = object.as_heap() else {
            return false;
        };
        // SAFETY: the object the view was made of, which the promise keeps
        // live; one byte of its header.
        let flags = unsafe { (*pointer.cast::<Header>().as_ptr()).flags };
        if flags & (FROZEN | CHILLED | CHILLED_SYMBOL) != 0 {
            return false;
        }
        // SAFETY: as in `read`. The pointer is the storage's own, from
        // `Obj::slots`. An immediate needs no write barrier, and there is
        // none, as for `set_slot`.
        unsafe { self.values.cast_mut().add(index).write(value) };
        true
    }
}

/// A pointer to a live object, with the header arithmetic in one place.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Obj(NonNull<Header>);

impl Obj {
    fn header(self) -> *mut Header {
        self.0.as_ptr()
    }

    /// The payload, which begins one header past the start of the cell.
    fn slots(self) -> *mut Value {
        // SAFETY: every object is allocated with at least `size_of::<Header>()` bytes,
        // so one past the header is within the same allocation.
        unsafe { self.0.as_ptr().add(1) }.cast()
    }

    fn bytes(self) -> *mut u8 {
        self.slots().cast()
    }
}

/// One block of cells, all the same size.
struct Block {
    memory: NonNull<u8>,
    cell_size: usize,
}

/// What the heap is holding, for tests and for `GC.stat` in phase 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Objects that survived the last collection.
    pub live_objects: usize,
    /// Bytes those objects occupy, counting whole cells.
    pub live_bytes: usize,
    /// Collections since the heap was created.
    pub collections: u64,
    /// 64 KiB blocks the heap has taken from the allocator and not given back.
    pub blocks: usize,
    /// Objects too large for a size class, each with its own allocation.
    pub large_objects: usize,
    /// Objects allocated since the heap was created, live or not. Ruby spells this
    /// `GC.stat[:total_allocated_objects]`.
    pub total_allocated: u64,
}

/// One Ractor's object graph: its memory, its roots, and its collector.
///
/// Neither `Send` nor `Sync`, because it holds raw pointers into its own blocks. That
/// is the property that keeps "one `Heap` per Ractor" a fact rather than a rule, and it
/// is a claim worth checking rather than asserting:
///
/// ```compile_fail
/// fn needs_send<T: Send>() {}
/// needs_send::<spinel_vm::Heap>();
/// ```
///
/// ```compile_fail
/// fn needs_sync<T: Sync>() {}
/// needs_sync::<spinel_vm::Heap>();
/// ```
/// Parse a string `eval` was handed: its source, the file name and first
/// line it is reported at.
///
/// The flag says whether the string runs inside a method, where a `yield`
/// at its top level is valid. The encoding is the source's when it is not
/// UTF-8, by name. The flags are what each scope around the string declares
/// of the anonymous `*`, `**`, `&` and `...`, innermost first, as
/// `spinel_ast::forwarding` has them.
pub type Parser =
    fn(&str, &[u8], i64, bool, Option<&str>, &[u8]) -> Result<ParsedSource, ParseFailure>;

/// Serialize a source under packed options: kind 0 a parse, 1 a lex, 2
/// both, 3 the comments. `Err` names what was refused: another kind, or
/// options Prism cannot read. See [`PrismApi`].
pub type PrismDump = fn(i64, &[u8], &[u8]) -> Result<Vec<u8>, &'static str>;

/// Prism's serialization API (#837), which the prism gem's Ruby half reads
/// its trees from (`lib/prism/prism.rb`). Installed by `spinel-core` from
/// `spinel-parse`, as the [`Parser`] is, so Prism stays in one crate.
#[derive(Debug, Clone, Copy)]
pub struct PrismApi {
    /// Serialize a source; see [`PrismDump`].
    pub dump: PrismDump,
    /// Whether the source parses without errors under packed options;
    /// `None` for options Prism cannot read.
    pub success: fn(&[u8], &[u8]) -> Option<bool>,
    /// Query a string in the named encoding: kind 0 a local, 1 a constant,
    /// 2 a method name. 1 yes, 0 no, -1 an encoding Prism does not know;
    /// `None` for another kind.
    pub query: fn(i64, &[u8], &std::ffi::CStr) -> Option<i32>,
    /// The Prism release.
    pub version: fn() -> &'static str,
}

/// The libraries shipped inside the binary, by the name `require` is given:
/// the Ruby source, or `None` for a name that is not one of them.
pub type Libraries = fn(&str) -> Option<&'static str>;

/// What a [`Parser`] produced: the tree, and what the parser had to say about
/// the source on the way (#268).
#[derive(Debug, Clone)]
pub struct ParsedSource {
    pub program: spinel_ast::Program,
    /// Each warning as the line Ruby prints — `path:line: warning: message`,
    /// newline included — and whether only `-w` prints it.
    pub warnings: Vec<(String, bool)>,
}

/// Why a [`Parser`] produced no tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseFailure {
    /// A `SyntaxError`, with its message.
    Syntax(String),
    /// The parser has no lowering for something in the string yet.
    Unsupported,
}

/// How many class objects [`Heap`] remembers the ids of, in sets of two.
const CLASS_IDS: usize = 64;

/// The first of the two entries of [`Heap`]'s `class_ids` the class object
/// at `address` is remembered in, the other being the one after it.
///
/// Two ways rather than one, and the set picked by every bit of the address
/// rather than by `(address >> 4) % CLASS_IDS` (#751). A class object is a
/// cell of 128 or 256 bytes, so the bits just above sixteen bytes take only
/// 8 or 4 values within a block, and which two classes landed on one entry
/// was settled by everything allocated before boot — the program's path and
/// source among it. Two that a loop alternates between then evicted each
/// other at every turn, each time reading the class's `@__id__` again:
/// `Thread` and `Fiber` in `Mutex#lock` (#765), or a program's `main` and
/// `Array` in yjit-bench `binarytrees`, which sent a call from every tree
/// node down the general path. The multiply is FxHash's, and its top bits
/// depend on every bit of the address.
#[inline(always)]
fn class_ids_set(address: usize) -> usize {
    const SETS: usize = CLASS_IDS / 2;
    let mixed = (address as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (mixed >> (64 - SETS.trailing_zeros())) as usize * 2
}

pub struct Heap {
    /// Whether any module holds an autoload entry (#709): the one test a
    /// constant read pays, kept first beside the fields the loop reads most.
    any_autoloads: bool,
    /// The root set. A [`HandleScope`] owns a contiguous run of it and truncates back
    /// to its base on drop, so this is `docs/engine.md`'s linked list of scopes with
    /// the links implied by the index.
    roots: Vec<Value>,
    blocks: Vec<Block>,
    /// Intrusive free-list heads, one per size class. The link lives in the first word
    /// of the free cell, where a live object keeps its class pointer.
    free: [*mut u8; CLASS_COUNT],
    large: Vec<(NonNull<Header>, alloc::Layout)>,
    /// Kept across collections so marking never allocates.
    mark_stack: Vec<Obj>,
    live_bytes: usize,
    live_objects: usize,
    bytes_since_gc: usize,
    next_gc: usize,
    collections: u64,
    total_allocated: u64,
    /// The program's classes, modules and method bodies, shared by every
    /// Ractor's heap, and the class lock that guards them (#117): see
    /// [`crate::vm`]. A root source of the heap that made it: see
    /// [`Heap::mark`].
    vm: Arc<crate::vm::Vm>,
    /// This heap's object for each class, by [`ClassId`](crate::class::ClassId):
    /// what an instance's header points at. A class is the table's, and its
    /// object is the heap's, so each Ractor has its own and the core
    /// library's hidden instance variables on it are its own. A root source.
    class_objects: Vec<Value>,
    /// Whether this heap made [`Heap::vm`] rather than joining it: the main
    /// Ractor's. The values the tables hold, other than the classes they
    /// hold by id, are its objects, so it is the heap that traces them.
    owns_vm: bool,
    /// This heap's part of the class lock: whether it is writing now.
    class_lock: crate::vm::Holder,
    /// Per heap, like everything else here. Two heaps that build the same
    /// object hand out different ids for it, which is fine because a shape id
    /// never leaves the heap that minted it.
    shapes: Shapes,
    /// This heap's inline caches, indexed by call-site id. Not a root
    /// source: an entry is two integers and a `Method`, whose body is a
    /// fixnum definition id the collector never traces.
    call_caches: crate::callcache::CallCaches,
    /// Which class each recently asked-about class object is, two entries to
    /// a set picked by its address (see [`class_ids_set`]): `class_of`
    /// otherwise reads the class's `@__id__` through
    /// its shape on every dispatch. Emptied by every collection, since a
    /// freed class's address can be another's afterwards, and checked
    /// against the class table on every hit.
    class_ids: [(usize, u32); CLASS_IDS],
    regexps: crate::regexp::Regexps,
    /// Every fiber this heap has made, and the vectors of those not running
    /// (#16). Traced: a suspended fiber's frames hold values nothing else does.
    fibers: crate::interp::FiberTable,
    /// The `MatchData` the last successful match produced, which is what `$~`
    /// and `$1` read.
    ///
    /// ponytail: one per heap. Ruby scopes `$~` to the method frame and to the
    /// thread; `back-references_spec.rb` has an example for the thread half.
    /// Give it a frame slot when frames carry their own specials, and a
    /// Ractor-local when threads arrive.
    last_match: Value,
    /// Instance-variable storage for the objects flagged `SIDE_IVARS`, by
    /// address. An entry lives exactly as long as its object: traced from it
    /// in `mark`, dropped with it before `sweep`. Addresses are stable
    /// because the collector does not move.
    side_ivars: HashMap<usize, Value>,
    /// `$!`: the exception currently being handled, or nil (#206).
    ///
    /// Beside `last_match` rather than in `globals` for the same reason: it is
    /// not a value an assignment put in a map. The unwinder sets it where a
    /// handler takes an exception, the compiler saves and restores it around a
    /// protected body, and a frame restores it when it is popped — so a method
    /// called from inside a `rescue` sees it and nothing after the clause does.
    ///
    /// ponytail: one per heap, like `last_match`. Ruby scopes it to the thread;
    /// give it a Ractor-local when threads arrive.
    errinfo: Value,
    /// What the exception now on its way out is about: its message, then two
    /// values — a `NameError`'s `@name` and `@receiver` (#173), a
    /// `FrozenError`'s receiver, an `UncaughtThrowError`'s tag and value, a
    /// `LocalJumpError`'s reason and exit value (#29).
    ///
    /// An `Error` holds only `String`s, because a `Value` parked in one is
    /// unrooted for the whole unwind. So the site that raises leaves the two
    /// values here, where the collector sees them, and the one place an
    /// `Error` becomes an object takes them back. The message is the claim
    /// check: an error swallowed in Rust leaves its note behind, and a later
    /// raise with different text must not inherit it.
    name_error: Option<(String, Value, Value)>,
    /// A warning a primitive owes, said once the primitive returns (#222).
    ///
    /// Saying one is a call to `Kernel#__warning__`, which needs the frame
    /// stack a primitive does not see from deep inside a helper — the regexp
    /// matcher is reached from half a dozen of them. So the helper leaves the
    /// text here and the dispatcher, which has the stack, says it.
    pending_warning: Option<String>,
    /// `main`, the top level's `self`: one per heap, so every evaluation —
    /// the core library's and each of the program's — shares it, and the
    /// singleton methods `core/object.rb` gives it (`to_s`, `include`) are
    /// there for all of them. Nil until the first evaluation makes it.
    main: Value,
    /// How a string `eval` parses (#38), installed by whoever has a parser —
    /// `spinel_core::boot`. This crate does not depend on Prism, so without
    /// one `eval` of a String is refused.
    parser: Option<Parser>,
    prism: Option<PrismApi>,
    /// The JIT (#120), when one is installed: see [`crate::jit`]. Boxed, as
    /// most heaps have none.
    pub(crate) jit: Option<Box<crate::jit::Jit>>,
    /// Where `require` keeps compiled files (#40): the project's
    /// `.spinel/bytecode/`, which `shims/setup.rb` registers. `None` outside
    /// a project, and then nothing is read or written.
    bytecode_cache: Option<Arc<Path>>,
    /// The project's `.spinel/require_map.bin` (#66), which `shims/setup.rb`
    /// loads: what every gem's and the standard library's directories held,
    /// so `require` passes over the entries that do not have a file without a
    /// look on disk. `None` outside a project or when there is no usable map.
    require_map: Option<Box<crate::require_map::RequireMap>>,
    /// See [`Libraries`]. Installed by `spinel_core::boot`, beside the parser.
    libraries: Option<Libraries>,
    /// Whether code this heap was meant to run did not all run — see
    /// [`HandleScope::mark_partial`].
    partial: bool,
    /// The program's name and arguments, as the embedder was given them:
    /// `$0` and `ARGV`.
    argv: Vec<String>,
    program_name: String,
    /// How many instructions one evaluation may run; `None` for no limit.
    /// See [`crate::interp::BUDGET`].
    budget: Option<u64>,
    /// This Ractor's global variables, by name (#166). A root source: see
    /// [`Heap::mark`].
    ///
    /// Per heap rather than process-global, which is `CLAUDE.md`'s rule: a
    /// global variable is the Ractor's own, as in CRuby. Two Ractors sharing
    /// one table is the shape that makes a Ractor unsafe; the class table is
    /// shared, behind the class lock, because classes are.
    ///
    /// The regexp specials are deliberately absent: `$~` and its family are
    /// read off `last_match` above, and the compiler routes them to
    /// [`Insn::LastMatch`](crate::Insn::LastMatch) before this table is
    /// reached. An entry here is therefore always something an assignment put
    /// there, which is what makes presence the right answer for `defined?`.
    /// The name is the key and a *slot* is the value, so `alias $b $a` can
    /// point two names at one cell. Ruby's global alias shares storage rather
    /// than copying: a later write through either name is visible through both.
    globals: SymbolMap<usize>,
    /// The cells. Never shrinks — a global's storage outlives the name that
    /// reached it, because an alias may still hold the slot after the original
    /// name was pointed somewhere else. Measured: `$a = 1; alias $b $a; alias
    /// $a $c; $b = 5` leaves `$b` on the cell `$a` used to name.
    global_slots: Vec<Option<Value>>,
    /// `alias $x $&`. A regexp special is not in the table above — it is
    /// derived from the last match — so an alias to one records *which*
    /// derivation, and reading the name runs it. Writing raises: these are
    /// read-only, and Ruby names the alias in the message.
    global_specials: SymbolMap<crate::bytecode::MatchRef>,
    /// Globals the runtime owns and a program may not assign: `$:` and
    /// `$LOADED_FEATURES` (#39). By name; `alias $new $old` copies the mark,
    /// because in CRuby the alias shares the old name's whole variable,
    /// setter included (#789).
    readonly_globals: SymbolSet,
    /// What a Ractor other than the main one keeps of the main one's (#117):
    /// see [`Foreign`]. Empty in the main Ractor's heap.
    foreign: Box<Foreign>,
    /// `--enable=frozen-string-literal` or `--disable=frozen-string-literal`,
    /// for every compile after it is set; `None` when neither was given.
    frozen_string_literal: Option<bool>,
    /// Globals whose assignment, or read, is a Ruby method rather than a cell
    /// (#268): bit 0 for writes, bit 1 for reads. `$,` warns when set, `$=`
    /// when read. The symbol is the name the hook was installed on, which an
    /// alias keeps: `alias $NR $.` assigns through `$.`'s rule (#789).
    hooked_globals: SymbolMap<(u8, SymbolId)>,
    /// `GC.disable`: an allocation past the threshold does not collect. An
    /// explicit collection still does, as CRuby's `GC.start` does (#36).
    gc_disabled: bool,
    /// `GC.stress`: every allocation collects first.
    gc_stress: bool,
    /// `GC.start` asked for a collection. The interpreter loop runs it at
    /// the next call or return, where it can let go of the handles it took
    /// for instructions that have finished — collecting inside the native
    /// would keep alive everything those stale handles still name.
    gc_requested: bool,
    /// Time spent collecting, for `GC.total_time` and `GC.stat(:time)`.
    gc_time: std::time::Duration,
    /// Objects allocated as of the last collection, so `GC.stat` can count
    /// what has been allocated since without walking the blocks.
    allocated_at_gc: u64,
    /// The entries of every `ObjectSpace::WeakMap` and `WeakKeyMap`, by the
    /// map object's address (#36). Held weakly, which is what makes them
    /// weak: `mark` never traces an entry, except the value of a
    /// `WeakKeyMap` entry whose key is alive. After marking, each live map
    /// drops the entries whose referents did not survive; a table goes with
    /// its map before `sweep`, as `side_ivars` does.
    weak: HashMap<usize, WeakTable>,
    /// `ObjectSpace.define_finalizer`'s callables, by the address of the
    /// object they finalize. The callables are roots; the object is not.
    finalizers: HashMap<usize, Vec<Value>>,
    /// Finalizers whose object a collection found dead, with its
    /// `object_id`, waiting for the interpreter to run them. The object is
    /// already swept: a finalizer is handed the id and never the object, so
    /// running one cannot resurrect it.
    pending_finalizers: Vec<(i64, Vec<Value>)>,
    /// `ObjectSpace.trace_object_allocations_start` calls not yet matched by
    /// a `_stop` (#690). While it is nonzero, every object Ruby can see is
    /// noted in `fresh_allocations` as it is allocated.
    allocation_tracing: u32,
    /// The events some enabled `TracePoint` of this Ractor waits for (#127),
    /// as the bits `interp.rs`'s `TRACE_LINE` and the rest name: the union
    /// `core/trace_point.rb` keeps current through `__trace_events__`. Zero
    /// while none is enabled. What the interpreter loop reads to look for
    /// events at every instruction, while it has `:line` or `:return`, and
    /// to look for them where a frame is pushed otherwise (#908).
    trace_events: u8,
    /// How many instructions the interpreter loop has sent the slow way, past
    /// its limit, rather than on to its fast paths: what a test reads to see
    /// which `TracePoint` events step every instruction (#908).
    #[cfg(test)]
    slow_steps: u64,
    /// Objects allocated since the interpreter last stamped them with where
    /// it was. The allocator cannot see the frame stack, so it leaves the
    /// address here and the loop, which can, files it under the instruction
    /// that allocated it — see `interp.rs`, `stamp_allocations`.
    fresh_allocations: Vec<usize>,
    /// Where each traced object was allocated, by address. Weak, like
    /// `side_ivars`: an entry goes with its object before `sweep`, so a later
    /// object in the same cell does not inherit it.
    allocation_sites: HashMap<usize, AllocationSite>,
    /// How many modules hold an autoload entry for each name, indexed by
    /// symbol, so a constant read only looks for an autoload shadowing what
    /// it found while there may be one for its name (#709). A Vec rather than
    /// a map: the read is one bounds-checked load, with no hashing.
    autoloads: Vec<u32>,
    /// The sum of `autoloads`.
    autoload_total: u32,
    /// The FFI state `Spinel::FFI` and `fiddle` use (#105): live closures
    /// and the calls suspended in one, waiting for Ruby's answer.
    ffi: crate::ffi::Ffi,
    /// The OpenSSL contexts `openssl`'s digests and HMACs hash in (#106).
    openssl: crate::openssl::Contexts,
    /// The libyaml emitters `Psych::Emitter`s write with (#108).
    psych: crate::psych::Emitters,
    /// The memory mapped `IO::Buffer`s read and write (#797).
    mappings: crate::iobuf::Mappings,
}

/// Where `ObjectSpace.trace_object_allocations` saw an object allocated
/// (#690): the program's file and line, the method running there and the
/// class it was found on, and how many collections had run.
#[derive(Debug, Clone)]
pub(crate) struct AllocationSite {
    pub(crate) path: std::sync::Arc<str>,
    pub(crate) line: i32,
    pub(crate) class: Option<crate::class::ClassId>,
    pub(crate) method: Option<SymbolId>,
    pub(crate) generation: u64,
}

/// One weak map's entries (#36): the identity of each key, its value, and
/// the `hash` a `WeakKeyMap` looked it up by.
#[derive(Debug, Default)]
pub(crate) struct WeakTable {
    /// A `WeakKeyMap`: the value is held for as long as its key lives — an
    /// ephemeron. A `WeakMap` holds both halves weakly, and an entry goes
    /// when either does.
    ephemeron: bool,
    entries: Vec<WeakEntry>,
    /// Where each key's entry is, by the key's bits: identity, which is
    /// stable because the collector does not move objects.
    by_key: HashMap<u64, usize>,
    /// Where the entries stored under each `hash` are, for a `WeakKeyMap`
    /// lookup; empty for a `WeakMap`, which never looks one up.
    by_hash: HashMap<i64, Vec<usize>>,
}

#[derive(Debug, Clone, Copy)]
struct WeakEntry {
    key: Value,
    value: Value,
    hash: i64,
}

impl WeakTable {
    pub(crate) fn get(&self, key: Value) -> Option<Value> {
        self.by_key
            .get(&key.to_bits())
            .map(|&index| self.entries[index].value)
    }

    pub(crate) fn insert(&mut self, key: Value, value: Value, hash: i64) {
        let entry = WeakEntry { key, value, hash };
        match self.by_key.get(&key.to_bits()) {
            Some(&index) => {
                let old = std::mem::replace(&mut self.entries[index], entry);
                if self.ephemeron && old.hash != hash {
                    self.unindex(old.hash, index);
                    self.by_hash.entry(hash).or_default().push(index);
                }
            }
            None => {
                let index = self.entries.len();
                self.by_key.insert(key.to_bits(), index);
                if self.ephemeron {
                    self.by_hash.entry(hash).or_default().push(index);
                }
                self.entries.push(entry);
            }
        }
    }

    pub(crate) fn remove(&mut self, key: Value) -> Option<Value> {
        let index = self.by_key.remove(&key.to_bits())?;
        let removed = self.entries.swap_remove(index);
        self.unindex(removed.hash, index);
        if let Some(moved) = self.entries.get(index).copied() {
            let from = self.entries.len();
            self.by_key.insert(moved.key.to_bits(), index);
            if let Some(slot) = self
                .by_hash
                .get_mut(&moved.hash)
                .and_then(|bucket| bucket.iter_mut().find(|slot| **slot == from))
            {
                *slot = index;
            }
        }
        Some(removed.value)
    }

    /// Take `index` out of the bucket for `hash`, and the bucket with it
    /// once it is empty.
    fn unindex(&mut self, hash: i64, index: usize) {
        if let Some(bucket) = self.by_hash.get_mut(&hash) {
            bucket.retain(|&slot| slot != index);
            if bucket.is_empty() {
                self.by_hash.remove(&hash);
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.by_key.clear();
        self.by_hash.clear();
    }

    /// Every entry, in the order they were added, apart from deletions.
    pub(crate) fn pairs(&self) -> impl Iterator<Item = (Value, Value)> + '_ {
        self.entries.iter().map(|entry| (entry.key, entry.value))
    }

    /// The keys a `WeakKeyMap` stored under `hash`.
    pub(crate) fn keys_with_hash(&self, hash: i64) -> impl Iterator<Item = Value> + '_ {
        self.by_hash
            .get(&hash)
            .into_iter()
            .flatten()
            .map(|&index| self.entries[index].key)
    }

    /// Drop the entries a collection left dangling.
    fn retain_live(&mut self) {
        let ephemeron = self.ephemeron;
        let before = self.entries.len();
        self.entries
            .retain(|entry| survived(entry.key) && (ephemeron || survived(entry.value)));
        if self.entries.len() != before {
            self.by_key.clear();
            self.by_hash.clear();
            for (index, entry) in self.entries.iter().enumerate() {
                self.by_key.insert(entry.key.to_bits(), index);
                if ephemeron {
                    self.by_hash.entry(entry.hash).or_default().push(index);
                }
            }
        }
    }
}

/// Whether `value` came through the mark phase alive: an immediate always
/// does, and a heap object does when it is marked.
fn survived(value: Value) -> bool {
    match value.as_heap() {
        // SAFETY: called between marking and sweeping, on values the heap
        // still holds, so the cell is one this heap allocated and has not
        // freed.
        Some(pointer) => unsafe { (*pointer.cast::<Header>().as_ptr()).flags & MARKED != 0 },
        None => true,
    }
}

/// `Object#object_id` for the object at `address`: the address with the four
/// alignment bits zero, so 0 mod 16, apart from every immediate's id.
pub(crate) fn object_id(address: usize) -> i64 {
    i64::try_from(address & !0xf).expect("a cell address fits in an i64")
}

/// What `GC.stat` reports (#36), beside [`Stats`]: the counts it derives.
#[derive(Debug, Clone, Copy)]
pub struct GcStat {
    pub stats: Stats,
    /// Cells every block holds, used or not.
    pub available_slots: usize,
    /// Objects allocated and not yet found dead: the last collection's
    /// survivors and everything allocated since.
    pub live_slots: usize,
    pub time: std::time::Duration,
}

/// Whether the object at `address` is marked, between marking and sweeping.
fn address_marked(address: usize) -> bool {
    // SAFETY: every address a side table keys is one of this heap's live
    // objects as of the previous cycle, and nothing has been freed yet in
    // this one.
    unsafe { (*(address as *const Header)).flags & MARKED != 0 }
}

/// The bytes `obj` occupies: its whole cell, or its own allocation when it is
/// too large for one.
fn cell_size(obj: Obj) -> usize {
    // SAFETY: called only on live objects of this heap.
    let header = unsafe { &*obj.header() };
    let size = Heap::object_size(header.payload, header.len);
    size_class(size).map_or(size, |index| SIZE_CLASSES[index])
}

/// The class index for an object needing `bytes` in total, or `None` for large objects.
fn size_class(bytes: usize) -> Option<usize> {
    if bytes > MAX_CELL {
        return None;
    }
    let cell = bytes.max(SIZE_CLASSES[0]).next_power_of_two();
    Some(cell.trailing_zeros() as usize - MIN_CELL_SHIFT as usize)
}

/// What a heap that is not the main Ractor's keeps beside the shared class
/// tables (#117), each traced as a root.
struct Foreign {
    /// The id of the Ractor this heap is: the main one's for a heap that
    /// owns its program.
    ractor: u32,
    /// Whether the heap let the class lock go ([`Heap::release_classes`])
    /// and has not taken it back: what dropping it while another Ractor
    /// runs needs to know.
    released: bool,
    /// What every heap of the program shares for its Ractors.
    program: Arc<crate::interp::ractor::Program>,
    /// Its copies of the main Ractor's objects, by the address of the
    /// original: a constant, a class's instance variable, a `define_method`
    /// body. Each beside a fingerprint of the original
    /// ([`Heap::fingerprint_of_cell`]), so a freed and reused address is not
    /// taken for the object it was.
    copies: HashMap<usize, (u64, Value)>,
    /// Its copies of the main Ractor's `define_method` bodies, by the
    /// address of the original, which the definitions table keeps alive:
    /// looked up before any barrier is taken (`HandleScope::local_proc`).
    procs: HashMap<usize, Value>,
    /// The objects of its own the singleton classes it made are attached
    /// to, by class index: the tables hold none of its objects.
    attached: HashMap<u32, Value>,
    /// The values the Ractors put in the tables as copies ([`Value::shared_ref`]),
    /// built here, by index.
    boxes: HashMap<u32, Value>,
    /// The hidden class instance variables it has taken from the main
    /// Ractor's class objects already, by class index and name.
    inherited: std::collections::HashSet<(u32, SymbolId)>,
    /// Set by a read of the tables that found a value it may not have, for
    /// the instruction that read it to raise `Ractor::IsolationError`.
    isolated: bool,
    /// The same, for a class's instance variable: kept apart, since a read
    /// of one happens inside other reads (`class_of` reads a class's
    /// `@__id__`) and must not take the other's.
    isolated_ivar: bool,
    /// Whether the constant read under way is the program's, which gets a
    /// copy only of what is shareable. Any other — the core library's, the
    /// VM's own — gets a copy of its own of whatever the main Ractor's
    /// constant holds (decision 4a).
    program_read: bool,
}

impl Default for Foreign {
    fn default() -> Foreign {
        Foreign {
            ractor: crate::interp::ractor::MAIN,
            released: false,
            program: Arc::default(),
            copies: HashMap::new(),
            procs: HashMap::new(),
            attached: HashMap::new(),
            boxes: HashMap::new(),
            inherited: std::collections::HashSet::new(),
            isolated: false,
            isolated_ivar: false,
            program_read: false,
        }
    }
}

impl Foreign {
    fn each_root(&self, mut f: impl FnMut(Value)) {
        for &(_, value) in self.copies.values() {
            f(value);
        }
        for &value in self
            .attached
            .values()
            .chain(self.boxes.values())
            .chain(self.procs.values())
        {
            f(value);
        }
    }
}

const fn block_layout() -> alloc::Layout {
    match alloc::Layout::from_size_align(BLOCK_SIZE, BLOCK_ALIGN) {
        Ok(l) => l,
        Err(_) => panic!("block layout is a constant and is valid"),
    }
}

impl Heap {
    /// A heap for a new program: its main Ractor's, with class tables of its
    /// own (#117).
    pub fn new() -> Heap {
        Heap::with_vm(Arc::new(crate::vm::Vm::new()), true)
    }

    /// A heap for another Ractor of the program `self` belongs to (#117): it
    /// shares this one's classes, modules and method bodies, and has an
    /// object of its own for each class. The rest of it is empty: no `main`
    /// object, no globals, and none of the core library's per-Ractor state,
    /// which whoever runs Ruby in it sets up.
    ///
    /// Called by a heap that is running, on its own OS thread; the new heap
    /// holds the class lock from here on, as a running one does, so it is to
    /// be run or released (`Heap::release_classes`) without delay.
    pub fn new_ractor(&mut self) -> Heap {
        self.scope().class_safe_point();
        if self.owns_vm {
            let me: *mut Heap = self;
            self.foreign.program.set_main_heap(me);
        }
        self.vm.lock().join(&self.class_lock);
        let mut heap = Heap::with_vm(Arc::clone(&self.vm), false);
        heap.foreign.program = Arc::clone(&self.foreign.program);
        heap.budget = self.budget;
        heap.parser = self.parser;
        heap.prism = self.prism;
        heap.jit = self.jit.as_ref().map(|jit| Box::new(jit.fresh()));
        heap.libraries = self.libraries;
        heap.bytecode_cache = self.bytecode_cache.clone();
        heap.frozen_string_literal = self.frozen_string_literal;
        heap.argv = self.argv.clone();
        heap.program_name = self.program_name.clone();
        let classes = heap.classes().len();
        heap.scope().materialize_class_objects(classes);
        heap
    }

    /// This heap stops using the class tables until
    /// [`Heap::reacquire_classes`]: it is about to wait, or it is done, and a
    /// write it was making ends. While the program has one Ractor, nothing,
    /// and nothing again for a heap that let it go already: the last of its
    /// threads to leave it for a call outside the per-Ractor lock lets it go
    /// for the heap (`threads::release`), and a Ractor's end lets it go
    /// whether or not one did.
    pub fn release_classes(&mut self) {
        if self.foreign.released {
            return;
        }
        if self.owns_vm && self.vm.is_shared() {
            let me: *mut Heap = self;
            self.foreign.program.set_main_heap(me);
        }
        if self.vm.is_shared() {
            self.foreign.released = true;
        }
        self.vm.lock().release(&mut self.class_lock);
    }

    /// Whether this heap let the class lock go and has not taken it back.
    pub(crate) fn classes_released(&self) -> bool {
        self.foreign.released
    }

    /// This heap is back from [`Heap::release_classes`], and may read the
    /// class tables again once no other Ractor is writing them.
    pub fn reacquire_classes(&mut self) {
        self.foreign.released = false;
        self.vm.lock().reacquire(&mut self.class_lock);
        let classes = self.classes().len();
        if self.class_objects.len() < classes {
            self.scope().materialize_class_objects(classes);
        }
    }

    fn with_vm(vm: Arc<crate::vm::Vm>, owns_vm: bool) -> Heap {
        Heap {
            roots: Vec::new(),
            blocks: Vec::new(),
            free: [ptr::null_mut(); CLASS_COUNT],
            large: Vec::new(),
            mark_stack: Vec::new(),
            live_bytes: 0,
            live_objects: 0,
            bytes_since_gc: 0,
            next_gc: MIN_GC_BYTES,
            collections: 0,
            total_allocated: 0,
            vm,
            class_objects: Vec::new(),
            owns_vm,
            class_lock: crate::vm::Holder::default(),
            shapes: Shapes::new(),
            call_caches: crate::callcache::CallCaches::new(),
            class_ids: [(0, 0); CLASS_IDS],
            regexps: crate::regexp::Regexps::new(),
            fibers: crate::interp::FiberTable::default(),
            last_match: Value::NIL,
            side_ivars: HashMap::new(),
            name_error: None,
            pending_warning: None,
            errinfo: Value::NIL,
            main: Value::NIL,
            parser: None,
            prism: None,
            jit: None,
            bytecode_cache: None,
            require_map: None,
            libraries: None,
            partial: false,
            autoloads: Vec::new(),
            autoload_total: 0,
            ffi: crate::ffi::Ffi::default(),
            openssl: crate::openssl::Contexts::default(),
            psych: crate::psych::Emitters::default(),
            mappings: crate::iobuf::Mappings::default(),
            any_autoloads: false,
            argv: Vec::new(),
            program_name: String::new(),
            budget: Some(crate::interp::BUDGET),
            globals: SymbolMap::default(),
            global_slots: Vec::new(),
            global_specials: SymbolMap::default(),
            readonly_globals: SymbolSet::default(),
            foreign: Box::default(),
            frozen_string_literal: None,
            hooked_globals: SymbolMap::default(),
            gc_disabled: false,
            gc_stress: false,
            gc_requested: false,
            gc_time: std::time::Duration::ZERO,
            allocated_at_gc: 0,
            weak: HashMap::new(),
            finalizers: HashMap::new(),
            pending_finalizers: Vec::new(),
            allocation_tracing: 0,
            trace_events: 0,
            #[cfg(test)]
            slow_steps: 0,
            fresh_allocations: Vec::new(),
            allocation_sites: HashMap::new(),
        }
    }

    /// The program's classes and modules, which every Ractor shares (#117).
    /// [`HandleScope::bootstrap`] fills it.
    #[inline]
    pub fn classes(&self) -> &Classes {
        // SAFETY: a running heap holds the class lock (`crate::vm`), and
        // `&self` rules out this heap's own `&mut` from `classes_mut`.
        unsafe { self.vm.classes() }
    }

    /// The method bodies the class table points at. Not traced: a definition
    /// id is a fixnum, which is the point of it being one.
    #[inline]
    pub fn definitions(&self) -> &crate::method::Definitions {
        // SAFETY: as `classes`.
        unsafe { self.vm.definitions() }
    }

    /// This heap's object for class `id`: what its instances' headers point
    /// at, and what Ruby sees as the class (#117). Every heap has one for
    /// every class in the table.
    #[inline]
    pub fn class_object(&self, id: crate::class::ClassId) -> Value {
        self.class_objects[id.index()]
    }

    /// Record this heap's object for the class the table just gave `id`.
    pub(crate) fn set_class_object(&mut self, id: crate::class::ClassId, object: Value) {
        debug_assert_eq!(
            id.index(),
            self.class_objects.len(),
            "class objects are made in id order"
        );
        self.class_objects.push(object);
    }

    /// A safe point for the class lock: this heap holds no borrow of the
    /// tables. One load and a branch while the program has one Ractor.
    #[inline]
    pub(crate) fn class_safe_point(&mut self) {
        if self.vm.is_shared() {
            self.class_safe_point_shared();
        }
    }

    /// [`Heap::class_safe_point`] once the program has another Ractor: the
    /// main heap says where it is before it may park, for another Ractor to
    /// read its constants meanwhile (`HandleScope::pull`).
    #[cold]
    #[inline(never)]
    fn class_safe_point_shared(&mut self) {
        if self.owns_vm {
            let me: *mut Heap = self;
            self.foreign.program.set_main_heap(me);
        }
        self.vm.lock().safe_point(&mut self.class_lock);
    }

    /// The compiled patterns and the literal cache. Unlike `definitions`, the
    /// cache *is* traced: a cached literal is reachable from nothing else, and
    /// Ruby hands the same object back every time the literal is evaluated.
    pub fn regexps(&self) -> &crate::regexp::Regexps {
        &self.regexps
    }

    pub fn regexps_mut(&mut self) -> &mut crate::regexp::Regexps {
        &mut self.regexps
    }

    pub(crate) fn fibers(&self) -> &crate::interp::FiberTable {
        &self.fibers
    }

    pub(crate) fn fibers_mut(&mut self) -> &mut crate::interp::FiberTable {
        &mut self.fibers
    }

    /// The last successful match, or nil.
    pub fn last_match(&self) -> Value {
        self.last_match
    }

    pub fn set_last_match(&mut self, value: Value) {
        self.last_match = value;
    }

    pub fn set_name_error(&mut self, message: &str, name: Value, receiver: Value) {
        self.name_error = Some((message.to_owned(), name, receiver));
    }

    /// The note for `message`, if the last one left was for it. Cleared either
    /// way.
    pub fn take_name_error(&mut self, message: &str) -> Option<(Value, Value)> {
        let (text, name, receiver) = self.name_error.take()?;
        (text == message).then_some((name, receiver))
    }

    pub fn set_pending_warning(&mut self, message: String) {
        self.pending_warning = Some(message);
    }

    pub fn take_pending_warning(&mut self) -> Option<String> {
        self.pending_warning.take()
    }

    /// `$!`: the exception being handled, or nil.
    pub fn errinfo(&self) -> Value {
        self.errinfo
    }

    pub fn set_errinfo(&mut self, value: Value) {
        self.errinfo = value;
    }

    pub fn main(&self) -> Value {
        self.main
    }

    pub fn set_main(&mut self, value: Value) {
        self.main = value;
    }

    /// A global's value, or `None` for a name nothing has assigned.
    ///
    /// `None` rather than `NIL`, because `$a = nil` is a global that exists and
    /// `defined?` has to tell the two apart.
    pub fn global(&self, name: SymbolId) -> Option<Value> {
        let slot = *self.globals.get(&name)?;
        self.global_slots[slot]
    }

    pub fn set_global(&mut self, name: SymbolId, value: Value) {
        let slot = self.global_slot(name);
        self.global_slots[slot] = Some(value);
    }

    /// The cell `name` reads and writes, created empty if it has none.
    ///
    /// A name that has never been assigned still gets a cell once something
    /// asks for one, because `alias $b $a` on an unassigned `$a` still has to
    /// bind the two together — measured, a later `$a = 1` is visible as `$b`.
    fn global_slot(&mut self, name: SymbolId) -> usize {
        if let Some(slot) = self.globals.get(&name) {
            return *slot;
        }
        let slot = self.global_slots.len();
        self.global_slots.push(None);
        self.globals.insert(name, slot);
        slot
    }

    /// Every name the globals table knows, for `Kernel#global_variables`:
    /// the assigned and aliased ones, those aliased to a regexp special, and
    /// those the core library put a rule on (`$!`, `$<`), which may never
    /// have been stored. In interning order, so the answer is stable.
    pub fn global_names(&self) -> Vec<SymbolId> {
        let mut names: Vec<SymbolId> = self
            .globals
            .keys()
            .chain(self.global_specials.keys())
            .chain(self.hooked_globals.keys())
            .chain(self.readonly_globals.iter())
            .copied()
            .collect();
        names.sort_unstable_by_key(|name| name.0);
        names.dedup();
        names
    }

    /// `alias $new $old`: point `new` at the cell `old` names.
    pub fn alias_global(&mut self, new: SymbolId, old: SymbolId) {
        let slot = self.global_slot(old);
        self.globals.insert(new, slot);
        // An alias replaces any read-only derivation the name had.
        self.global_specials.remove(&new);
        // And takes the old name's rules with its cell: CRuby's alias points
        // the new entry at the old one's variable, getter and setter both.
        // Measured on 4.0.9: after `alias $x $<`, `$x = 1` is
        // "$x is a read-only variable".
        if self.readonly_globals.contains(&old) {
            self.readonly_globals.insert(new);
        } else {
            self.readonly_globals.remove(&new);
        }
        match self.hooked_globals.get(&old).copied() {
            Some(hook) => {
                self.hooked_globals.insert(new, hook);
            }
            None => {
                self.hooked_globals.remove(&new);
            }
        }
    }

    /// `alias $new $&`: `new` reads the derivation and refuses writes.
    pub fn alias_global_special(&mut self, new: SymbolId, which: crate::bytecode::MatchRef) {
        self.global_specials.insert(new, which);
        self.globals.remove(&new);
        self.hooked_globals.remove(&new);
        self.readonly_globals.remove(&new);
    }

    /// Which regexp special `name` was aliased to, if it was.
    pub fn global_special(&self, name: SymbolId) -> Option<crate::bytecode::MatchRef> {
        self.global_specials.get(&name).copied()
    }

    /// Make `name` refuse assignment from now on.
    pub fn freeze_global(&mut self, name: SymbolId) {
        self.readonly_globals.insert(name);
    }

    pub fn global_is_readonly(&self, name: SymbolId) -> bool {
        self.readonly_globals.contains(&name)
    }

    /// Route `name` through `Kernel#__global_assign__`, and through
    /// `__global_read__` too when `reads`.
    pub fn hook_global(&mut self, name: SymbolId, reads: bool) {
        self.hooked_globals
            .insert(name, (if reads { 3 } else { 1 }, name));
    }

    /// Which of `name`'s accesses are hooked: bit 0 writes, bit 1 reads.
    pub fn global_hooks(&self, name: SymbolId) -> u8 {
        self.hooked_globals.get(&name).map_or(0, |&(bits, _)| bits)
    }

    /// The name `name`'s hook was installed on: itself, or what it aliases.
    pub fn global_hook_name(&self, name: SymbolId) -> SymbolId {
        self.hooked_globals
            .get(&name)
            .map_or(name, |&(_, owner)| owner)
    }

    /// The method bodies, to write: under the class lock once the program
    /// has more than one Ractor (#117).
    #[inline]
    pub fn definitions_mut(&mut self) -> &mut crate::method::Definitions {
        self.begin_class_write();
        // SAFETY: `write` made this heap the one writer, or there is one heap;
        // `&mut self` rules out any other borrow of the tables from it.
        unsafe { self.vm.definitions_mut() }
    }

    /// The heap's FFI state (#105): see [`crate::ffi`].
    pub fn ffi_mut(&mut self) -> &mut crate::ffi::Ffi {
        &mut self.ffi
    }

    /// The heap's mapped memory (#797): see [`crate::iobuf`].
    pub fn mappings_mut(&mut self) -> &mut crate::iobuf::Mappings {
        &mut self.mappings
    }

    /// The heap's OpenSSL contexts (#106): see [`crate::openssl`].
    pub fn openssl_mut(&mut self) -> &mut crate::openssl::Contexts {
        &mut self.openssl
    }

    /// The heap's libyaml emitters (#108): see [`crate::psych`].
    pub fn psych_mut(&mut self) -> &mut crate::psych::Emitters {
        &mut self.psych
    }

    /// What each call site last resolved to. Read on every `Send`, so the
    /// accessors are the whole interface: see [`crate::callcache`].
    pub fn call_caches(&self) -> &crate::callcache::CallCaches {
        &self.call_caches
    }

    pub fn call_caches_mut(&mut self) -> &mut crate::callcache::CallCaches {
        &mut self.call_caches
    }

    /// The class table, to write: under the class lock once the program
    /// has more than one Ractor (#117).
    #[inline]
    pub fn classes_mut(&mut self) -> &mut Classes {
        self.begin_class_write();
        // SAFETY: as `definitions_mut`.
        unsafe { self.vm.classes_mut() }
    }

    /// Make this heap the class tables' writer, as [`crate::vm::ClassLock::write`]
    /// does, answering whether it waited for other heaps, which may have
    /// defined classes meanwhile.
    #[inline]
    fn begin_class_write(&mut self) -> bool {
        self.vm.lock().write(&mut self.class_lock)
    }

    /// This heap's shape tree — what an object's instance variables are called
    /// and where they live. Not a root source: it holds symbols and indices,
    /// never a [`Value`].
    pub fn shapes(&self) -> &Shapes {
        &self.shapes
    }

    pub fn shapes_mut(&mut self) -> &mut Shapes {
        &mut self.shapes
    }

    /// Open the outermost handle scope. Everything that allocates goes through one.
    pub fn scope(&mut self) -> HandleScope<'_> {
        HandleScope {
            base: self.roots.len(),
            heap: self,
        }
    }

    pub fn stats(&self) -> Stats {
        Stats {
            live_objects: self.live_objects,
            live_bytes: self.live_bytes,
            collections: self.collections,
            blocks: self.blocks.len(),
            large_objects: self.large.len(),
            total_allocated: self.total_allocated,
        }
    }

    /// Total bytes for an object with this payload, header included, rounded so the
    /// next cell still starts eight-byte aligned.
    fn object_size(payload: Payload, len: u32) -> usize {
        let body = match payload {
            Payload::Slots => len as usize * size_of::<Value>(),
            Payload::Bytes => (len as usize).next_multiple_of(size_of::<Value>()),
        };
        size_of::<Header>() + body
    }

    /// Allocate, collecting first if this allocation crosses the threshold.
    ///
    /// Collection happens *before* the object exists, never after: a fresh object has
    /// no handle yet, so a collection between allocating it and rooting it would free
    /// the thing the caller is about to be handed.
    fn allocate(&mut self, class: Option<Value>, payload: Payload, len: u32) -> Value {
        let (obj, zeroed) = self.allocate_header(class, payload, len);
        // SAFETY: `allocate_header` made `len` slots or bytes after the
        // header, in a cell nothing else can reach yet.
        unsafe {
            match payload {
                // A zeroed slot is not a `Value` — #6 spent the niche on exactly that —
                // so the payload is filled before anything can trace it.
                Payload::Slots => {
                    let slots = obj.slots();
                    for i in 0..len as usize {
                        ptr::write(slots.add(i), Value::NIL);
                    }
                }
                // A reused cell still holds the dead object's bytes; a large
                // object's are the zeroes `large_object` asked for, and
                // writing them again would touch every page of a buffer that
                // may never be read past its first bytes.
                Payload::Bytes if !zeroed => ptr::write_bytes(obj.bytes(), 0, len as usize),
                Payload::Bytes => {}
            }
        }
        Value::heap(obj.0.cast())
    }

    /// [`Heap::allocate`] of an object of `len` slots holding `values` and
    /// then `nil`, each written once rather than filled with `nil` first.
    /// Every heap object among `values` must survive the collection this may
    /// start, as for any value held across an allocation.
    fn allocate_slots(&mut self, class: Option<Value>, values: &[Value], len: u32) -> Value {
        debug_assert!(values.len() <= len as usize, "more values than slots");
        let (obj, _) = self.allocate_header(class, Payload::Slots, len);
        // SAFETY: `allocate_header` made `len` slots after the header, in a
        // cell nothing else can reach yet, `values` lives outside the heap,
        // and there are no more of them than slots.
        unsafe {
            let slots = obj.slots();
            ptr::copy_nonoverlapping(values.as_ptr(), slots, values.len());
            for i in values.len()..len as usize {
                ptr::write(slots.add(i), Value::NIL);
            }
        }
        Value::heap(obj.0.cast())
    }

    /// The part of an allocation both of the above share: collect if this
    /// one crosses the threshold, take a cell, and write its header. The
    /// payload is the caller's to initialise before anything can trace it.
    /// Answers whether the payload came zeroed.
    #[inline(always)]
    fn allocate_header(&mut self, class: Option<Value>, payload: Payload, len: u32) -> (Obj, bool) {
        if !self.gc_disabled && (self.gc_stress || self.bytes_since_gc >= self.next_gc) {
            self.collect();
        }
        self.take_cell(class, payload, len)
    }

    /// [`Heap::allocate_slots`] of a classless object of `len` slots holding
    /// `values` and then `nil`, and an object of `class` whose first slot
    /// holds it and whose other slots hold `rest`: an object and the storage
    /// it keeps its elements in, an `Array`'s two cells. The threshold is
    /// checked once, before either, so nothing collects between the two and
    /// the storage needs no handle while the second is made; a collection
    /// the second would have started comes at the next allocation instead.
    /// Every heap object among `values` and `rest` must survive the
    /// collection this may start, as for any allocation, and `class` is a
    /// class object, which the heap's own table keeps.
    fn allocate_with_storage(
        &mut self,
        class: Value,
        rest: &[Value],
        values: &[Value],
        len: u32,
    ) -> Value {
        debug_assert!(values.len() <= len as usize, "more values than slots");
        if !self.gc_disabled && (self.gc_stress || self.bytes_since_gc >= self.next_gc) {
            self.collect();
        }
        let (storage, _) = self.take_cell(None, Payload::Slots, len);
        let outer = u32::try_from(rest.len() + 1).expect("a handful of slots");
        let (object, _) = self.take_cell(Some(class), Payload::Slots, outer);
        // SAFETY: `take_cell` made `len` slots after the storage's header and
        // `rest.len() + 1` after the object's, in cells nothing else can reach
        // yet; `values` and `rest` live outside the heap, and there are no
        // more of them than slots.
        unsafe {
            let slots = storage.slots();
            ptr::copy_nonoverlapping(values.as_ptr(), slots, values.len());
            for i in values.len()..len as usize {
                ptr::write(slots.add(i), Value::NIL);
            }
            let slots = object.slots();
            ptr::write(slots, Value::heap(storage.0.cast()));
            ptr::copy_nonoverlapping(rest.as_ptr(), slots.add(1), rest.len());
        }
        Value::heap(object.0.cast())
    }

    /// The rest of [`Heap::allocate_header`], once it has collected if it
    /// was going to: take a cell and write its header.
    #[inline(always)]
    fn take_cell(&mut self, class: Option<Value>, payload: Payload, len: u32) -> (Obj, bool) {
        let size = Heap::object_size(payload, len);
        self.bytes_since_gc += size;
        self.total_allocated += 1;

        // A large object's memory comes zeroed; only a reused cell needs it.
        let (cell, zeroed) = match size_class(size) {
            Some(class_index) => (self.cell_from_free_list(class_index), false),
            None => (self.large_object(size), true),
        };

        let obj = Obj(cell.cast());
        // One flag test when nothing is tracing (#690).
        if self.allocation_tracing != 0 {
            self.note_allocation(class, cell);
        }
        // SAFETY: `cell` is at least `size` bytes, eight-byte aligned, and owned by
        // this heap. Writing the whole header initialises it, including over a free
        // cell's link in the first word.
        unsafe {
            ptr::write(
                obj.header(),
                Header {
                    class,
                    len,
                    flags: ALLOCATED,
                    payload,
                    shape: ShapeId::NONE,
                },
            );
        }
        (obj, zeroed)
    }

    /// Leave a new object's address for the interpreter loop to stamp with
    /// where it was made (#690). A classless object is the storage of one
    /// that has a class, and Ruby never asks about it.
    #[cold]
    #[inline(never)]
    fn note_allocation(&mut self, class: Option<Value>, cell: NonNull<u8>) {
        if class.is_some() {
            self.fresh_allocations.push(cell.as_ptr() as usize);
        }
    }

    #[inline]
    fn cell_from_free_list(&mut self, class_index: usize) -> NonNull<u8> {
        if self.free[class_index].is_null() {
            self.add_block(class_index);
        }
        let cell = self.free[class_index];
        // SAFETY: `add_block` leaves a non-null head, and every cell on the list holds
        // its successor in the first word.
        self.free[class_index] = unsafe { ptr::read(cell.cast::<*mut u8>()) };
        NonNull::new(cell).expect("a free cell is never null")
    }

    /// Carve a fresh block into cells and push all of them onto the free list.
    fn add_block(&mut self, class_index: usize) {
        let cell_size = SIZE_CLASSES[class_index];
        // SAFETY: `block_layout` is a valid non-zero layout. Zeroed because `sweep`
        // reads the flags of every cell in a block, including cells that have never
        // held an object; zero reads as unmarked, which is what a free cell is.
        let memory = unsafe { alloc::alloc_zeroed(block_layout()) };
        let Some(memory) = NonNull::new(memory) else {
            alloc::handle_alloc_error(block_layout());
        };
        self.blocks.push(Block { memory, cell_size });

        // Backwards, so the head of the list is the lowest address and a run of
        // allocations walks the block forwards.
        let mut head = self.free[class_index];
        for i in (0..BLOCK_SIZE / cell_size).rev() {
            // SAFETY: `i * cell_size` stays inside the block by construction.
            let cell = unsafe { memory.as_ptr().add(i * cell_size) };
            unsafe { ptr::write(cell.cast::<*mut u8>(), head) };
            head = cell;
        }
        self.free[class_index] = head;
    }

    fn large_object(&mut self, size: usize) -> NonNull<u8> {
        let layout = alloc::Layout::from_size_align(size, BLOCK_ALIGN)
            .expect("an object size is a multiple of eight and far below isize::MAX");
        // SAFETY: `size` is non-zero, since it includes the header.
        let memory = unsafe { alloc::alloc_zeroed(layout) };
        let Some(memory) = NonNull::new(memory) else {
            alloc::handle_alloc_error(layout);
        };
        self.large.push((memory.cast(), layout));
        memory
    }

    /// Mark every object reachable from the roots, then reclaim the rest.
    pub fn collect(&mut self) {
        let started = std::time::Instant::now();
        self.class_ids = [(0, 0); CLASS_IDS];
        self.mark();
        self.trace_weak();
        self.queue_finalizers();
        self.sweep();
        self.gc_time += started.elapsed();
        self.allocated_at_gc = self.total_allocated;
        self.collections += 1;
        self.bytes_since_gc = 0;
        self.next_gc = self.live_bytes.saturating_mul(2).max(MIN_GC_BYTES);
    }

    fn mark(&mut self) {
        debug_assert!(self.mark_stack.is_empty());
        for i in 0..self.roots.len() {
            let root = self.roots[i];
            Heap::shade(&mut self.mark_stack, root);
        }
        // The second root source: a class object is reachable from its table
        // entry and a method body from its method table, and neither is on the
        // handle stack. `shade` takes the mark stack rather than the whole heap
        // so that this is two disjoint field borrows and not a table moved out
        // and put back — a walk that panicked halfway through the second shape
        // would leave the heap with no classes at all.
        // Each heap traces its own class objects. The tables hold a class by
        // id, which `shade` passes over; the other values they hold are the
        // main Ractor's, and only its heap traces them.
        for i in 0..self.class_objects.len() {
            Heap::shade(&mut self.mark_stack, self.class_objects[i]);
        }
        if self.owns_vm {
            // SAFETY: a collection runs inside this heap's allocation, which
            // holds the class lock and no `&mut` of the tables.
            let classes = unsafe { self.vm.classes() };
            classes.each_root(|value| Heap::shade(&mut self.mark_stack, value));
        }

        // Third root source: the regexp literal cache. `/foo/` evaluated twice
        // answers one object, so that object outlives every handle to it.
        let (regexps, mark_stack) = (&self.regexps, &mut self.mark_stack);
        regexps.each_root(|value| Heap::shade(mark_stack, value));
        // Sixth: the `Proc`s `define_method` turned into method bodies.
        if self.owns_vm {
            // SAFETY: as the class table's walk above.
            let definitions = unsafe { self.vm.definitions() };
            definitions.each_root(|value| Heap::shade(&mut self.mark_stack, value));
        }
        // Fifth: the vectors of every fiber that is not running.
        let (fibers, mark_stack) = (&self.fibers, &mut self.mark_stack);
        fibers.each_root(|value| Heap::shade(mark_stack, value));
        Heap::shade(&mut self.mark_stack, self.last_match);
        if let Some((_, name, receiver)) = self.name_error {
            Heap::shade(&mut self.mark_stack, name);
            Heap::shade(&mut self.mark_stack, receiver);
        }
        // `$!` outlives every handle to it the same way, and for the whole time
        // a handler is running.
        Heap::shade(&mut self.mark_stack, self.errinfo);
        Heap::shade(&mut self.mark_stack, self.main);
        // Eighth: this Ractor's copies of the main one's objects, and what
        // it keeps beside the shared tables (#117).
        let (foreign, mark_stack) = (&self.foreign, &mut self.mark_stack);
        foreign.each_root(|value| Heap::shade(mark_stack, value));
        if !self.owns_vm {
            let ractor = self.foreign.ractor;
            // SAFETY: as the class table's walk above.
            let definitions = unsafe { self.vm.definitions() };
            definitions.each_root_of(ractor, |value| Heap::shade(&mut self.mark_stack, value));
        }
        // Fourth root source: the global table. A global outlives every handle
        // to what it holds, by definition — that is what a global is.
        let (slots, mark_stack) = (&self.global_slots, &mut self.mark_stack);
        for value in slots.iter().flatten() {
            Heap::shade(mark_stack, *value);
        }
        // Seventh: finalizers, registered and queued. A finalizer that holds
        // its own object keeps it alive, which is CRuby's rule too; it runs
        // at exit instead.
        let (finalizers, mark_stack) = (&self.finalizers, &mut self.mark_stack);
        for value in finalizers.values().flatten() {
            Heap::shade(mark_stack, *value);
        }
        let (pending, mark_stack) = (&self.pending_finalizers, &mut self.mark_stack);
        for value in pending.iter().flat_map(|(_, callables)| callables) {
            Heap::shade(mark_stack, *value);
        }
        self.drain();
    }

    /// Trace everything the mark stack reaches.
    fn drain(&mut self) {
        // R3: a worklist, not recursion. A Ruby program can build a chain a million
        // objects deep, and a recursive tracer turns that into a stack overflow inside
        // the collector, with no Ruby frame to blame it on.
        while let Some(obj) = self.mark_stack.pop() {
            // SAFETY: only live objects of this heap are ever shaded, and `shade` marked
            // this one before pushing it.
            let header = unsafe { &*obj.header() };
            // Everything is read before anything is shaded: shading writes a
            // header's flags, and this object may be the one shaded.
            let (class, len, payload) = (header.class, header.len, header.payload);
            let side = header.flags & SIDE_IVARS != 0;
            if let Some(class) = class {
                Heap::shade(&mut self.mark_stack, class);
            }
            if side && let Some(storage) = self.side_ivars.get(&(obj.0.as_ptr() as usize)) {
                Heap::shade(&mut self.mark_stack, *storage);
            }
            if payload == Payload::Slots {
                let slots = obj.slots();
                for i in 0..len as usize {
                    // SAFETY: the payload holds `len` initialised `Value`s; `allocate`
                    // writes every one before the object is reachable.
                    let slot = unsafe { ptr::read(slots.add(i)) };
                    Heap::shade(&mut self.mark_stack, slot);
                }
            }
        }
    }

    /// The second root pass weak maps need (#36), after the strong one has
    /// drained.
    ///
    /// First the ephemerons: a `WeakKeyMap` value is reachable through its
    /// key, so one whose key survived is marked and traced — and tracing it
    /// may bring another map's key to life, which is why this repeats until
    /// a pass marks nothing. Then every surviving map lets go of the entries
    /// whose referents did not survive, so nothing reads a cell `sweep` is
    /// about to free.
    fn trace_weak(&mut self) {
        loop {
            let mut shaded = false;
            let (weak, mark_stack) = (&self.weak, &mut self.mark_stack);
            for (&owner, table) in weak {
                if !table.ephemeron || !address_marked(owner) {
                    continue;
                }
                for entry in &table.entries {
                    if survived(entry.key) && !survived(entry.value) {
                        Heap::shade(mark_stack, entry.value);
                        shaded = true;
                    }
                }
            }
            if !shaded {
                break;
            }
            self.drain();
        }
        for (&owner, table) in &mut self.weak {
            if address_marked(owner) {
                table.retain_live();
            }
        }
        // The fstrings `String#-@` made are held the same way (#384).
        self.regexps.retain_live_fstrings(survived);
    }

    /// Move the finalizers of every object that did not survive onto the
    /// queue the interpreter drains, with the id the object answered to.
    fn queue_finalizers(&mut self) {
        let dead: Vec<usize> = self
            .finalizers
            .keys()
            .copied()
            .filter(|&address| !address_marked(address))
            .collect();
        for address in dead {
            if let Some(callables) = self.finalizers.remove(&address) {
                self.pending_finalizers
                    .push((object_id(address), callables));
            }
        }
    }

    /// Mark `value` if it is an unmarked heap object, and queue it for tracing.
    ///
    /// Takes the mark stack rather than `&mut self`, so a root source held
    /// behind `&self` — the class table — can be walked without moving it out.
    fn shade(mark_stack: &mut Vec<Obj>, value: Value) {
        let Some(pointer) = value.as_heap() else {
            return;
        };
        let obj = Obj(pointer.cast());
        // SAFETY: precise collection — a `Value` with the heap tag in a root or a slot
        // is an object this heap allocated.
        let flags = unsafe { &mut (*obj.header()).flags };
        if *flags & MARKED == 0 {
            *flags |= MARKED;
            mark_stack.push(obj);
        }
    }

    /// Rebuild every free list from the unmarked cells, and free unmarked large objects.
    fn sweep(&mut self) {
        // Before any cell is relinked or freed: an entry whose object did not
        // survive goes with it, so a later object at the same address does
        // not inherit its instance variables.
        self.side_ivars.retain(|&address, _| {
            // SAFETY: an entry is only ever made for a live object of this
            // heap, and nothing has been freed yet in this cycle.
            unsafe { (*(address as *const Header)).flags & MARKED != 0 }
        });
        // A weak map's table goes with the map, for the same reason, and so
        // does what allocation tracing noted about an object (#690).
        self.weak.retain(|&address, _| address_marked(address));
        self.allocation_sites
            .retain(|&address, _| address_marked(address));
        self.fresh_allocations
            .retain(|&address| address_marked(address));
        self.free = [ptr::null_mut(); CLASS_COUNT];
        let mut live_bytes = 0;
        let mut live_objects = 0;

        for block_index in 0..self.blocks.len() {
            let Block { memory, cell_size } = self.blocks[block_index];
            let class_index = size_class(cell_size).expect("a block holds one size class");
            // The list's head in a local rather than in `self.free`, which a
            // write through a cell might alias for all the compiler knows: so
            // a free cell is two stores, not a load and three (#751).
            let mut head = self.free[class_index];
            let mut live = 0;
            // Backwards, so the rebuilt list runs forwards through the block;
            // by offset, stepped, rather than an index multiplied out.
            let mut offset = BLOCK_SIZE / cell_size * cell_size;
            while offset > 0 {
                offset -= cell_size;
                // SAFETY: `offset` stays inside the block by construction.
                let cell = unsafe { memory.as_ptr().add(offset) };
                let header = cell.cast::<Header>();
                // SAFETY: the block was zeroed, so a cell that never held an object
                // reads as unmarked rather than as uninitialised memory.
                let flags = unsafe { (*header).flags };
                if flags & MARKED != 0 {
                    unsafe { (*header).flags = flags & !MARKED };
                    live += 1;
                } else {
                    // A finalizer was queued before this loop began
                    // (`queue_finalizers`), so relinking the cell is all
                    // that is left: nothing runs here.
                    unsafe { (*header).flags = 0 };
                    unsafe { ptr::write(cell.cast::<*mut u8>(), head) };
                    head = cell;
                }
            }
            self.free[class_index] = head;
            live_bytes += live * cell_size;
            live_objects += live;
        }

        self.large.retain(|&(pointer, layout)| {
            // SAFETY: every entry is an allocation this heap made and has not freed.
            let flags = unsafe { (*pointer.as_ptr()).flags };
            if flags & MARKED != 0 {
                unsafe { (*pointer.as_ptr()).flags = flags & !MARKED };
                live_bytes += layout.size();
                live_objects += 1;
                true
            } else {
                // SAFETY: unreachable, so nothing can read it after this point, and the
                // layout is the one it was allocated with.
                unsafe {
                    (*pointer.as_ptr()).flags = 0;
                    alloc::dealloc(pointer.as_ptr().cast(), layout);
                }
                false
            }
        });

        // ponytail: a block whose cells are all free is kept rather than returned to
        // the allocator. Giving one back needs a per-block live count; worth writing
        // when a benchmark shows the heap staying large after an allocation spike.
        self.live_bytes = live_bytes;
        self.live_objects = live_objects;
    }
}

impl Default for Heap {
    fn default() -> Heap {
        Heap::new()
    }
}

/// R7: the heap frees everything it allocated. A leak here is invisible to a test that
/// only checks liveness, so it is Miri that checks this one.
impl Drop for Heap {
    fn drop(&mut self) {
        // The main Ractor's heap, going while other Ractors may run (#117):
        // with them parked, it stops being where they read the main one's
        // constants, and lets the class lock go for good. While any is still
        // alive the tables hold its objects, so its memory stays, as the
        // process ends with it.
        if self.owns_vm && self.vm.is_shared() {
            if self.foreign.released {
                self.vm.lock().reacquire(&mut self.class_lock);
                self.foreign.released = false;
            }
            self.vm.lock().write(&mut self.class_lock);
            self.foreign.program.set_main_heap(ptr::null_mut());
            self.vm.lock().release(&mut self.class_lock);
            if self.foreign.program.has_ractors() && self.foreign.program.ractors().others_alive() {
                return;
            }
        } else if !self.owns_vm && !self.foreign.released && self.vm.is_shared() {
            // Another Ractor's heap, going while it holds the lock — its OS
            // thread unwinding, say — lets it go, or every write after it
            // would wait for it.
            self.vm.lock().release(&mut self.class_lock);
        }
        for block in &self.blocks {
            // SAFETY: allocated by `add_block` with this exact layout, and the heap is
            // the only owner.
            unsafe { alloc::dealloc(block.memory.as_ptr(), block_layout()) };
        }
        for &(pointer, layout) in &self.large {
            // SAFETY: allocated by `large_object` with this exact layout.
            unsafe { alloc::dealloc(pointer.as_ptr().cast(), layout) };
        }
    }
}

impl fmt::Debug for Heap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Heap")
            .field("roots", &self.roots.len())
            .field("stats", &self.stats())
            .field("classes", self.classes())
            .finish()
    }
}

/// A rooted [`Value`]: an index into the heap's root stack, tied to the scope that
/// pushed it.
///
/// Covariant in `'h`, which is what makes the two directions differ. A parent scope's
/// handle is usable inside a nested scope, because the parent outlives it; a nested
/// scope's handle is not usable in the parent, because it does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handle<'h> {
    index: usize,
    scope: PhantomData<&'h ()>,
}

/// A run of the root stack. Everything that allocates does so through one.
///
/// Dropping the scope pops the handles it pushed. Nesting a scope reborrows the heap,
/// so the borrow checker does the rest: a nested scope's handles cannot outlive it, and
/// the parent cannot be touched while it is open.
///
/// A parent's handle works inside a nested scope, because the parent outlives it:
///
/// ```
/// use spinel_vm::{Heap, Payload};
///
/// let mut heap = Heap::new();
/// let mut outer = heap.scope();
/// let object = outer.alloc(None, Payload::Slots, 1);
/// {
///     let mut inner = outer.nested();
///     assert!(inner.get(object).as_heap().is_some());
/// }
/// ```
///
/// A nested scope's handle does not survive it. This is R4, and it is the whole point
/// of the type — so it is checked by the compiler rather than asserted in prose:
///
/// ```compile_fail
/// use spinel_vm::{Heap, Payload};
///
/// let mut heap = Heap::new();
/// let mut outer = heap.scope();
/// let escaped = {
///     let mut inner = outer.nested();
///     inner.alloc(None, Payload::Slots, 1)
/// };
/// outer.get(escaped);
/// ```
pub struct HandleScope<'h> {
    heap: &'h mut Heap,
    base: usize,
}

impl<'h> HandleScope<'h> {
    /// Root a `Value` that is already reachable, so it survives the next collection.
    pub fn root(&mut self, value: Value) -> Handle<'h> {
        self.storable(value);
        let index = self.heap.roots.len();
        self.heap.roots.push(value);
        Handle {
            index,
            scope: PhantomData,
        }
    }

    /// Allocate an object with `len` slots or bytes, rooted in this scope.
    ///
    /// `class` is a handle rather than a `Value` because this call can collect: an
    /// unrooted class passed by value would be a class pointer into a free cell.
    pub fn alloc(&mut self, class: Option<Handle<'h>>, payload: Payload, len: u32) -> Handle<'h> {
        let class = class.map(|handle| self.get(handle));
        let value = self.heap.allocate(class, payload, len);
        self.root(value)
    }

    /// Allocate an object of `len` slots holding `values` and then `nil`,
    /// rooted in this scope: [`HandleScope::alloc`] and a `set_slot` for each
    /// value, in one copy.
    ///
    /// The allocation can collect before the copy, so every heap object
    /// among `values` must be reachable from a root already, as it must be
    /// for any `Value` held across an allocation.
    ///
    /// # Panics
    ///
    /// If `values` is longer than `len`.
    pub fn alloc_slots(
        &mut self,
        class: Option<Handle<'h>>,
        values: &[Value],
        len: u32,
    ) -> Handle<'h> {
        assert!(values.len() <= len as usize, "more values than slots");
        let class = class.map(|handle| self.get(handle));
        let value = self.heap.allocate_slots(class, values, len);
        // The check is a debug build's; a release build kept the empty loop.
        if cfg!(debug_assertions) {
            for &slot in values {
                self.storable(slot);
            }
        }
        self.root(value)
    }

    /// An object of class `class` whose first slot is a fresh classless
    /// object of `len` slots holding `values` and then `nil`, and whose other
    /// slots hold `rest`, rooted in this scope: an `Array` and its storage,
    /// made as [`Heap::allocate_with_storage`] makes them, under one handle,
    /// the object's, which keeps the storage too. The class is read from
    /// this heap's table of class objects, which roots every one, so it
    /// needs no handle.
    ///
    /// The allocation can collect before either cell is made, so every heap
    /// object among `values` and `rest` must be rooted, as for
    /// [`HandleScope::alloc_slots`].
    pub(crate) fn alloc_with_storage(
        &mut self,
        class: crate::class::ClassId,
        rest: &[Value],
        values: &[Value],
        len: u32,
    ) -> Handle<'h> {
        assert!(values.len() <= len as usize, "more values than slots");
        let class = self.heap.class_object(class);
        let value = self.heap.allocate_with_storage(class, rest, values, len);
        // As in `alloc_slots`.
        if cfg!(debug_assertions) {
            for &slot in values.iter().chain(rest) {
                self.storable(slot);
            }
        }
        self.root(value)
    }

    /// A scope whose handles are popped when it drops, and cannot escape into this one.
    pub fn nested(&mut self) -> HandleScope<'_> {
        HandleScope {
            base: self.heap.roots.len(),
            heap: self.heap,
        }
    }

    pub fn get(&self, handle: Handle<'h>) -> Value {
        self.heap.roots[handle.index]
    }

    /// The root-stack index `handle` names: what crosses the extension ABI
    /// (#103) in its place, so that an extension holds an index and never a
    /// pointer.
    pub(crate) fn handle_index(&self, handle: Handle<'h>) -> usize {
        handle.index
    }

    /// The value at root-stack index `index`, when that is one of this
    /// scope's own handles: the way back from [`HandleScope::handle_index`],
    /// for an index an extension handed back, which is checked rather than
    /// trusted.
    pub(crate) fn rooted_at(&self, index: usize) -> Option<Value> {
        (self.base..self.heap.roots.len())
            .contains(&index)
            .then(|| self.heap.roots[index])
    }

    /// Repoint an object's class. The header field the collector traces.
    ///
    /// Two callers, both of which Ruby has and neither of which is "reopening a
    /// class": bootstrap, which allocates `Class` before it can point anything at
    /// it, and `singleton_class_of`, where an object's class *becoming* its
    /// singleton is the whole mechanism.
    pub fn set_class(&mut self, handle: Handle<'h>, class: Value) {
        self.storable(class);
        let object = self.object(handle);
        // SAFETY: the handle roots a live object of this heap, and `storable`
        // checked that the class it is about to point at is live too.
        unsafe { (*object.header()).class = Some(class) }
    }

    /// The program's classes and modules, shared by every Ractor (#117).
    #[inline]
    pub fn classes(&self) -> &Classes {
        self.heap.classes()
    }

    /// What the program this heap belongs to keeps for its Ractors (#117).
    pub(crate) fn program(&self) -> &crate::interp::ractor::Program {
        &self.heap.foreign.program
    }

    pub(crate) fn program_arc(&self) -> Arc<crate::interp::ractor::Program> {
        Arc::clone(&self.heap.foreign.program)
    }

    /// The id of the Ractor this heap is.
    pub(crate) fn ractor_id(&self) -> u32 {
        self.heap.foreign.ractor
    }

    /// Whether this heap is the main Ractor's.
    pub(crate) fn is_main_ractor(&self) -> bool {
        self.heap.owns_vm
    }

    /// The heap itself, to read: what [`Heap::export`] copies out of.
    pub(crate) fn heap_ref(&self) -> &Heap {
        self.heap
    }

    /// A heap for Ractor `id`, joining this one's program: see
    /// [`Heap::new_ractor`].
    pub(crate) fn new_ractor_heap(&mut self, id: u32) -> Heap {
        let mut heap = self.heap.new_ractor();
        heap.foreign.ractor = id;
        heap
    }

    /// A copy of `value`, an object of the main Ractor's heap that the
    /// shared tables hold, built in this heap (#117): what a Ractor other
    /// than the main one reads in its place. `None` when `shareable_only`
    /// and it is not shareable, or a class of it may not be copied.
    ///
    /// The main heap is read while it is parked: this heap makes itself the
    /// class tables' writer first, which parks every other heap at a safe
    /// point or finds it waiting, and the main one says where it is before
    /// it does either (`Vm::main_heap`). An object copied once is the same
    /// copy the next time, whichever read reaches it.
    ///
    /// ponytail: a `Hash` copied this way keeps the codes its keys had, which
    /// a key hashed by identity no longer has here; the one copied as a
    /// message is rehashed (`core/ractor.rb`). Rehash these too when one
    /// turns up: it needs Ruby code run from inside a constant read.
    pub(crate) fn pull(
        &mut self,
        value: Value,
        shareable_only: bool,
        refusals: &[Refusal],
    ) -> Option<Value> {
        if self.heap.begin_class_write() {
            self.catch_up_classes();
        }
        let main = self.heap.foreign.program.main_heap();
        if main.is_null() {
            return None;
        }
        // SAFETY: the main heap is parked or waiting (see above), recorded
        // itself before it did, and outlives every other heap (the CLI ends
        // the process with it; `Heap::drop` of a main heap with Ractors
        // left keeps its memory).
        let main: &Heap = unsafe { &*main };
        let known: HashMap<usize, Value> = self
            .heap
            .foreign
            .copies
            .iter()
            .filter(|&(&address, &(print, _))| {
                let original = Value::heap(
                    NonNull::new(ptr::with_exposed_provenance_mut(address))
                        .expect("a remembered address is not null"),
                );
                main.fingerprint_of_cell(original) == print
            })
            .map(|(&address, &(_, copy))| (address, copy))
            .collect();
        let options = Options {
            refusals,
            shareable_only,
            known: Some(&known),
        };
        let (msg, sources) = main.export(value, &options, None).ok()?;
        let prints: Vec<u64> = sources
            .iter()
            .map(|&address| {
                main.fingerprint_of_cell(Value::heap(
                    NonNull::new(ptr::with_exposed_provenance_mut(address))
                        .expect("an exported address is not null"),
                ))
            })
            .collect();
        let imported = self.import(&msg);
        for &value in &imported.frozen {
            let handle = self.root(value);
            self.freeze(handle);
        }
        for ((&address, print), &copy) in sources.iter().zip(prints).zip(&imported.nodes) {
            self.heap.foreign.copies.insert(address, (print, copy));
        }
        Some(imported.root)
    }

    /// A `define_method` body as this heap runs it (#117): its own, or a
    /// copy of the main Ractor's when that one is shareable (#118). `None`
    /// for any other, which CRuby refuses: "defined with an un-shareable
    /// Proc in a different Ractor". A body the core library wrote, as the
    /// `Struct` and `Data` accessors are, stands for CRuby's C and runs
    /// anywhere, as a copy whose captured variables are its own.
    pub(crate) fn local_proc(&mut self, block: Value, owner: u32) -> Option<Value> {
        if owner == self.heap.foreign.ractor {
            return Some(block);
        }
        if owner != crate::interp::ractor::MAIN {
            return None;
        }
        // Copied once, it is that copy from then on, with no barrier: the
        // definitions table holds the main Ractor's `Proc` for as long as
        // the program runs, so its address names it alone.
        let address = block.as_heap()?.as_ptr() as usize;
        if let Some(&copy) = self.heap.foreign.procs.get(&address) {
            return Some(copy);
        }
        let copy = self.pull(block, false, &[])?;
        let pointer = copy.as_heap()?;
        // SAFETY: a live object of this heap, just made.
        let shareable = unsafe { (*Obj(pointer.cast()).header()).flags & SHAREABLE != 0 };
        // A `Proc`'s first slot is its body (`interp.rs`, `PROC_BODY`).
        let core = match self.definitions().get(self.slot_of(copy, 0)) {
            Some(crate::method::Definition::Iseq(iseq)) => iseq
                .path
                .as_deref()
                .is_some_and(|path| path.starts_with("<internal:")),
            _ => false,
        };
        if !shareable && !core {
            return None;
        }
        self.heap.foreign.procs.insert(address, copy);
        Some(copy)
    }

    /// Whether a read of the tables just found a value this Ractor may not
    /// have, clearing it. See [`HandleScope::shared_to_local`].
    pub(crate) fn take_isolated(&mut self) -> bool {
        std::mem::take(&mut self.heap.foreign.isolated)
    }

    /// Say whether the constant reads from here are the program's: see
    /// `Foreign::program_read`.
    pub(crate) fn set_program_read(&mut self, program: bool) {
        self.heap.foreign.program_read = program;
    }

    /// Whether the read under way is the program's: see
    /// `Foreign::program_read`.
    pub(crate) fn program_read(&self) -> bool {
        self.heap.foreign.program_read
    }

    /// [`HandleScope::take_isolated`] for a class's instance variable.
    pub(crate) fn take_isolated_ivar(&mut self) -> bool {
        std::mem::take(&mut self.heap.foreign.isolated_ivar)
    }

    /// Note a refusal, for the instruction that read the tables to raise.
    pub(crate) fn set_isolated(&mut self) {
        self.heap.foreign.isolated = true;
    }

    /// The object of this heap's own that singleton class `id`, which this
    /// heap made, is attached to.
    pub(crate) fn set_local_attached(&mut self, id: crate::class::ClassId, object: Value) {
        self.storable(object);
        self.heap.foreign.attached.insert(id.index() as u32, object);
    }

    /// Hidden class instance variable `name` of class `id`, as the main
    /// Ractor's heap holds it, copied: what another Ractor starts its own
    /// from (decision 3a). Once per class and name; `None` when the main one
    /// holds none or it cannot be copied.
    pub(crate) fn inherit_ivar(
        &mut self,
        id: crate::class::ClassId,
        name: SymbolId,
    ) -> Option<Value> {
        if !self
            .heap
            .foreign
            .inherited
            .insert((id.index() as u32, name))
        {
            return None;
        }
        self.main_class_ivar(id, name, false)
    }

    /// Class `id`'s instance variable `name` in the main Ractor's heap,
    /// copied here: `None` when it holds none, and `None` with the
    /// isolation flag set when `shareable_only` and it is not shareable.
    pub(crate) fn main_class_ivar(
        &mut self,
        id: crate::class::ClassId,
        name: SymbolId,
        shareable_only: bool,
    ) -> Option<Value> {
        if self.heap.begin_class_write() {
            self.catch_up_classes();
        }
        let main = self.heap.foreign.program.main_heap();
        if main.is_null() {
            return None;
        }
        // SAFETY: as in `pull`.
        let main_heap: &Heap = unsafe { &*main };
        let object = *main_heap.class_objects.get(id.index())?;
        let value = main_heap.ivar_of_cell(object, name)?;
        if value.is_immediate() {
            return Some(value);
        }
        if let Some(id) = main_heap.class_id_of_cell(value) {
            return Some(self.class_object(id));
        }
        let copied = self.pull(value, shareable_only, &[]);
        if copied.is_none() && shareable_only {
            self.heap.foreign.isolated_ivar = true;
        }
        copied
    }

    /// See [`Heap::make_shareable`]. `root` is rooted by the caller.
    pub(crate) fn make_shareable(
        &mut self,
        root: Value,
        unshareable: &[crate::class::ClassId],
    ) -> (Vec<Value>, Option<Stop>) {
        self.heap.make_shareable(root, unshareable)
    }

    /// Mark the object `handle` roots shareable and frozen: a `Proc` made
    /// shareable (#118). See [`SHAREABLE`].
    pub(crate) fn set_shareable(&mut self, handle: Handle<'h>) {
        let object = self.object(handle);
        // SAFETY: the handle roots a live object of this heap.
        unsafe { (*object.header()).flags |= FROZEN | SHAREABLE };
    }

    /// Mark the object `handle` roots shareable and leave it as frozen as it
    /// was: `ENV` (#865), which every Ractor may use while it changes, as
    /// CRuby's may. See [`SHAREABLE`].
    pub(crate) fn share(&mut self, handle: Handle<'h>) {
        let object = self.object(handle);
        // SAFETY: the handle roots a live object of this heap.
        unsafe { (*object.header()).flags |= SHAREABLE };
    }

    /// See [`Heap::release_classes`].
    pub(crate) fn release_classes(&mut self) {
        self.heap.release_classes();
    }

    /// See [`Heap::reacquire_classes`].
    pub(crate) fn reacquire_classes(&mut self) {
        self.heap.reacquire_classes();
    }

    /// See [`Heap::classes_released`].
    pub(crate) fn classes_released(&self) -> bool {
        self.heap.classes_released()
    }

    /// This heap's object for class `id`: see [`Heap::class_object`].
    #[inline]
    pub fn class_object(&self, id: crate::class::ClassId) -> Value {
        self.heap.class_object(id)
    }

    pub(crate) fn set_class_object(&mut self, id: crate::class::ClassId, object: Value) {
        self.heap.set_class_object(id, object);
    }

    /// A value the class tables hold, as this heap sees it (#117). The
    /// tables hold a class by id ([`Value::class_ref`]), and this is this
    /// heap's own object for it; a value a Ractor put in them as a copy
    /// ([`Value::shared_ref`]) is this heap's copy of it. In a Ractor other
    /// than the main one, an object of the main one's is a copy of it when
    /// it is shareable, and otherwise nil, with the read marked refused
    /// ([`HandleScope::take_isolated`]) for the instruction to raise
    /// `Ractor::IsolationError`. Anything else is itself.
    #[inline]
    pub fn shared_to_local(&mut self, value: Value) -> Value {
        let Some(index) = value.as_class_ref() else {
            if value.as_shared_ref().is_some() || (!self.heap.owns_vm && !value.is_immediate()) {
                return self.foreign_to_local(value);
            }
            return value;
        };
        if index as usize >= self.heap.class_objects.len() {
            self.catch_up_classes();
        }
        self.class_object(crate::class::ClassId::from_index(index))
    }

    #[cold]
    #[inline(never)]
    fn foreign_to_local(&mut self, value: Value) -> Value {
        if let Some(index) = value.as_shared_ref() {
            if let Some(&copy) = self.heap.foreign.boxes.get(&index) {
                return copy;
            }
            let Some(msg) = self.heap.foreign.program.ractors().shared_box(index) else {
                return Value::NIL;
            };
            let imported = self.import(&msg);
            for &frozen in &imported.frozen {
                let handle = self.root(frozen);
                self.freeze(handle);
            }
            self.heap.foreign.boxes.insert(index, imported.root);
            return imported.root;
        }
        let core = !self.heap.foreign.program_read;
        let refusals = if core {
            Vec::new()
        } else {
            self.heap.foreign.program.ractors().shareable_refusals()
        };
        match self.pull(value, !core, &refusals) {
            Some(copy) => copy,
            None => {
                self.set_isolated();
                Value::NIL
            }
        }
    }

    /// A value about to go into the class tables, as they hold it: a class
    /// by id, anything else as it is. The inverse of
    /// [`HandleScope::shared_to_local`].
    ///
    /// In a Ractor other than the main one, an object that is not a class
    /// goes in as a copy every heap builds its own of, when it is shareable
    /// ([`Value::shared_ref`]); otherwise nil goes in, with the write marked
    /// refused ([`HandleScope::take_isolated`]). The tables hold no pointer
    /// into a heap but the main one's.
    ///
    /// A class object's class is `Class`, `Module`, a metaclass or a subclass
    /// of `Module`, each of which has `Class` or `Module` for its
    /// representation, so an object whose class has neither is no class and
    /// goes in as it is, once its class is remembered.
    #[inline]
    pub fn local_to_shared(&mut self, value: Value) -> Value {
        if value.is_immediate() {
            return value;
        }
        if !self.heap.owns_vm {
            return self.local_to_shared_slow(value);
        }
        if let Some(class) = self.remembered_class_of(value)
            && !is_class_repr(self.classes().repr(class))
        {
            return value;
        }
        self.local_to_shared_slow(value)
    }

    #[cold]
    fn local_to_shared_slow(&mut self, value: Value) -> Value {
        let mut scope = self.nested();
        let handle = scope.root(value);
        let class = scope.class_of(handle);
        let id = if class.is_some_and(|class| is_class_repr(scope.classes().repr(class))) {
            scope.class_id_of(handle)
        } else {
            None
        };
        if let Some(id) = id {
            return Value::class_ref(id.index() as u32);
        }
        if scope.heap.owns_vm {
            return value;
        }
        let refusals = scope.heap.foreign.program.ractors().shareable_refusals();
        let options = Options {
            refusals: &refusals,
            shareable_only: true,
            known: None,
        };
        match scope.heap.export(value, &options, None) {
            Ok((msg, _)) => scope.heap.foreign.program.ractors().add_shared_box(msg),
            Err(_) => {
                scope.set_isolated();
                Value::NIL
            }
        }
    }

    /// [`Classes::deprecated_const`], for a value as this heap sees it.
    pub fn deprecated_const(
        &mut self,
        name: SymbolId,
        value: Value,
    ) -> Option<crate::class::ClassId> {
        if !self.classes().deprecates(name) {
            return None;
        }
        let value = self.local_to_shared(value);
        self.classes().deprecated_const(name, value)
    }

    /// [`Classes::const_get`], as this heap sees the value.
    pub fn const_get(&mut self, cref: crate::class::CrefId, name: SymbolId) -> Option<Value> {
        let value = self.classes().const_get(cref, name)?;
        Some(self.shared_to_local(value))
    }

    /// [`Classes::const_get_here`], as this heap sees the value.
    pub fn const_get_here(&mut self, id: crate::class::ClassId, name: SymbolId) -> Option<Value> {
        let value = self.classes().const_get_here(id, name)?;
        Some(self.shared_to_local(value))
    }

    /// [`Classes::const_get_qualified`], as this heap sees the value.
    pub fn const_get_qualified(
        &mut self,
        id: crate::class::ClassId,
        name: SymbolId,
    ) -> Option<Value> {
        let value = self.classes().const_get_qualified(id, name)?;
        Some(self.shared_to_local(value))
    }

    /// [`Classes::const_qualified_owner`], as this heap sees the value.
    pub fn const_qualified_owner(
        &mut self,
        id: crate::class::ClassId,
        name: SymbolId,
    ) -> Option<(crate::class::ClassId, Value)> {
        let (owner, value) = self.classes().const_qualified_owner(id, name)?;
        Some((owner, self.shared_to_local(value)))
    }

    /// [`Classes::const_remove`], as this heap sees the value.
    pub fn const_remove(&mut self, id: crate::class::ClassId, name: SymbolId) -> Option<Value> {
        let value = self.classes_mut().const_remove(id, name)?;
        Some(self.shared_to_local(value))
    }

    /// [`Classes::cvar_get`], as this heap sees the value.
    pub fn cvar_get(
        &mut self,
        id: crate::class::ClassId,
        name: SymbolId,
    ) -> Result<Option<Value>, crate::class::ClassId> {
        Ok(self
            .classes()
            .cvar_get(id, name)?
            .map(|value| self.shared_to_local(value)))
    }

    /// [`Classes::cvar_remove`], as this heap sees the value.
    pub fn cvar_remove(&mut self, id: crate::class::ClassId, name: SymbolId) -> Option<Value> {
        let value = self.classes_mut().cvar_remove(id, name)?;
        Some(self.shared_to_local(value))
    }

    /// [`Classes::attached`], as this heap sees the value.
    pub fn attached(&mut self, id: crate::class::ClassId) -> Option<Value> {
        if !self.heap.owns_vm
            && let Some(&object) = self.heap.foreign.attached.get(&(id.index() as u32))
        {
            return Some(object);
        }
        Some(self.shared_to_local(self.classes().attached(id)?))
    }

    /// [`Classes::const_set`], with the value as the tables name it.
    pub fn const_set(&mut self, id: crate::class::ClassId, name: SymbolId, value: Value) {
        self.heap.foreign.isolated = false;
        let value = self.local_to_shared(value);
        if self.heap.foreign.isolated {
            return;
        }
        self.classes_mut().const_set(id, name, value);
    }

    /// [`Classes::const_set_at`], with the value as the tables name it.
    pub fn const_set_at(
        &mut self,
        id: crate::class::ClassId,
        name: SymbolId,
        value: Value,
        location: Option<(Arc<str>, i32)>,
    ) {
        self.heap.foreign.isolated = false;
        let value = self.local_to_shared(value);
        if self.heap.foreign.isolated {
            return;
        }
        self.classes_mut().const_set_at(id, name, value, location);
    }

    /// [`Classes::cvar_set`], with the value as the tables name it.
    pub fn cvar_set(&mut self, id: crate::class::ClassId, name: SymbolId, value: Value) {
        self.heap.foreign.isolated = false;
        let value = self.local_to_shared(value);
        if self.heap.foreign.isolated {
            return;
        }
        self.classes_mut().cvar_set(id, name, value);
    }

    /// How many classes this heap has an object for.
    pub(crate) fn class_objects_len(&self) -> usize {
        self.heap.class_objects.len()
    }

    /// See [`Heap::class_safe_point`]. Coming back from one, this heap may
    /// find classes another Ractor defined meanwhile, and makes its objects
    /// for them.
    #[inline]
    pub(crate) fn class_safe_point(&mut self) {
        self.heap.class_safe_point();
        self.catch_up_classes();
    }

    /// Give this heap its object for each class another Ractor's heap defined
    /// while this one waited for the class lock.
    #[inline]
    fn catch_up_classes(&mut self) {
        let classes = self.classes().len();
        if self.heap.class_objects.len() < classes {
            self.materialize_class_objects(classes);
        }
    }

    /// [`Classes::lookup`], answered from the method cache under this heap's
    /// read of the tables when the cache has it, so a program with several
    /// Ractors makes this heap the tables' writer, parking every other
    /// Ractor, only to fill the cache (#119).
    #[inline]
    pub fn lookup_method(&mut self, id: ClassId, name: SymbolId) -> Option<Method> {
        if let Some(hit) = self.classes().cached_lookup(id, name) {
            return hit;
        }
        self.classes_mut().lookup(id, name)
    }

    /// [`Classes::lookup_in`], read first as [`HandleScope::lookup_method`] is.
    #[inline]
    pub fn lookup_method_in(
        &mut self,
        id: ClassId,
        name: SymbolId,
        cref: CrefId,
    ) -> Option<Method> {
        match self.classes().refined_lookup(id, name, cref) {
            Some(found) => found,
            None => self.lookup_method(id, name),
        }
    }

    /// See [`Heap::classes_mut`]. A write that waited for other heaps catches
    /// up on the classes they defined before it hands out the table.
    #[inline]
    pub fn classes_mut(&mut self) -> &mut Classes {
        if self.heap.begin_class_write() {
            self.catch_up_classes_after_wait();
        }
        // SAFETY: as `Heap::classes_mut`, whose check `begin_class_write` just
        // made.
        unsafe { self.heap.vm.classes_mut() }
    }

    /// [`HandleScope::catch_up_classes`], out of line: only a write that
    /// waited for another heap needs it.
    #[cold]
    #[inline(never)]
    fn catch_up_classes_after_wait(&mut self) {
        self.catch_up_classes();
    }

    /// This heap's shape tree.
    pub fn shapes(&self) -> &Shapes {
        self.heap.shapes()
    }

    pub fn shapes_mut(&mut self) -> &mut Shapes {
        self.heap.shapes_mut()
    }

    /// The method bodies this heap's class table points at.
    pub fn definitions(&self) -> &crate::method::Definitions {
        self.heap.definitions()
    }

    /// What each call site last resolved to. See [`crate::callcache`].
    pub fn call_caches(&self) -> &crate::callcache::CallCaches {
        self.heap.call_caches()
    }

    /// The class of a heap object, when the class object is one whose id
    /// is remembered (see [`Heap`]'s `class_ids`): what `class_of` answers,
    /// without rooting `value` or reading the class's `@__id__`.
    ///
    /// `value` must be a live object of this heap. Reading its header cannot
    /// collect, so it needs no handle.
    pub(crate) fn remembered_class_of(&self, value: Value) -> Option<crate::class::ClassId> {
        let object = Obj(value.as_heap()?.cast());
        // SAFETY: a live object of this heap, per the contract above.
        let class = unsafe { (*object.header()).class }?;
        let address = class.as_heap().map_or(0, |p| p.as_ptr() as usize);
        let id = crate::class::ClassId::from_index(self.remembered_class_id(address)?);
        // This heap's own objects answer it, with no read of the class table:
        // a heap has an object for a class only once the table has the class.
        (self.heap.class_objects.get(id.index()) == Some(&class)).then_some(id)
    }

    /// A heap object's payload kind and slot count, without a handle; `None`
    /// for an immediate. Under [`HandleScope::remembered_class_of`]'s rule.
    #[inline]
    pub(crate) fn layout_of(&self, value: Value) -> Option<(Payload, u32)> {
        let object = Obj(value.as_heap()?.cast());
        // SAFETY: a live object of this heap, per the contract above.
        let header = unsafe { &*object.header() };
        Some((header.payload, header.len))
    }

    /// The class object a heap object's header names; `None` for an
    /// immediate, or an object built before classes were. Under
    /// [`HandleScope::remembered_class_of`]'s rule: `value` is a live object
    /// of this heap, and the read cannot collect.
    #[inline]
    pub(crate) fn class_object_of(&self, value: Value) -> Option<Value> {
        let object = Obj(value.as_heap()?.cast());
        // SAFETY: a live object of this heap, per the contract above.
        unsafe { (*object.header()).class }
    }

    /// The first `N` slots of `value`, under the rule above — a live object
    /// of this heap, and a read that cannot collect — so without a handle,
    /// and under one check rather than one each: what a primitive reading
    /// its operands' fixed fields where they stand on the stack takes.
    /// `None` for an immediate, or an object that holds bytes or fewer than
    /// `N` slots.
    #[inline]
    pub(crate) fn slots_of<const N: usize>(&self, value: Value) -> Option<[Value; N]> {
        let object = Obj(value.as_heap()?.cast());
        // SAFETY: a live object of this heap, per the contract above.
        let header = unsafe { &*object.header() };
        if header.payload != Payload::Slots || (header.len as usize) < N {
            return None;
        }
        // SAFETY: `N` slots, every one initialised by `allocate`.
        Some(unsafe { ptr::read(object.slots().cast::<[Value; N]>()) })
    }

    /// Every slot of `value`, under the rule above — a live object of this
    /// heap, and a read that cannot collect: the `&self` borrow keeps a
    /// write, and so an allocation, from happening while the slice is held.
    /// `None` for an immediate or an object that holds bytes.
    #[inline]
    pub(crate) fn slice_of(&self, value: Value) -> Option<&[Value]> {
        let object = Obj(value.as_heap()?.cast());
        // SAFETY: a live object of this heap, per the contract above.
        let header = unsafe { &*object.header() };
        if header.payload != Payload::Slots {
            return None;
        }
        // SAFETY: `len` slots, every one initialised by `allocate`, and
        // `&self` keeps them from being written while they are borrowed.
        Some(unsafe { std::slice::from_raw_parts(object.slots(), header.len as usize) })
    }

    /// [`HandleScope::is_keywords`] for `value` under the rule above;
    /// `false` for an immediate.
    #[inline]
    pub(crate) fn is_keywords_of(&self, value: Value) -> bool {
        let Some(pointer) = value.as_heap() else {
            return false;
        };
        let object = Obj(pointer.cast());
        // SAFETY: a live object of this heap, per the contract above.
        let flags = unsafe { (*object.header()).flags };
        flags & KEYWORDS != 0
    }

    /// A byte object's length and whether it is frozen, for `value` under
    /// the rule above; `None` for an immediate or an object of slots.
    #[inline]
    pub(crate) fn bytes_layout_of(&self, value: Value) -> Option<(usize, bool)> {
        let object = Obj(value.as_heap()?.cast());
        // SAFETY: a live object of this heap, per the contract above.
        let header = unsafe { &*object.header() };
        (header.payload == Payload::Bytes)
            .then_some((header.len as usize, header.flags & FROZEN != 0))
    }

    /// [`HandleScope::bytes`] for `value` under the rule above; `None` for an
    /// immediate or an object of slots.
    #[inline]
    pub(crate) fn bytes_of(&self, value: Value) -> Option<&[u8]> {
        let object = Obj(value.as_heap()?.cast());
        // SAFETY: a live object of this heap, per the contract above.
        let header = unsafe { &*object.header() };
        if header.payload != Payload::Bytes {
            return None;
        }
        // SAFETY: `len` bytes were allocated and zeroed after the header,
        // and `&self` keeps a write from happening while they are borrowed.
        Some(unsafe { std::slice::from_raw_parts(object.bytes(), header.len as usize) })
    }

    /// [`HandleScope::bytes_mut`] for `value` under the rule above; `None`
    /// for an immediate or an object of slots.
    #[inline]
    pub(crate) fn bytes_mut_of(&mut self, value: Value) -> Option<&mut [u8]> {
        let object = Obj(value.as_heap()?.cast());
        // SAFETY: a live object of this heap, per the contract above.
        let header = unsafe { &*object.header() };
        if header.payload != Payload::Bytes {
            return None;
        }
        // SAFETY: `len` bytes were allocated after the header, and
        // `&mut self` makes this the only reference to them.
        Some(unsafe { std::slice::from_raw_parts_mut(object.bytes(), header.len as usize) })
    }

    /// Whether `value` is frozen or chilled, under the rule above: what a
    /// write to a String asks first, in one read of its flags. `false` for
    /// an immediate, whose flags this does not keep.
    #[inline]
    pub(crate) fn is_frozen_or_chilled_of(&self, value: Value) -> bool {
        let Some(pointer) = value.as_heap() else {
            return false;
        };
        let object = Obj(pointer.cast());
        // SAFETY: a live object of this heap, per the contract above.
        let flags = unsafe { (*object.header()).flags };
        flags & (FROZEN | CHILLED | CHILLED_SYMBOL) != 0
    }

    /// The class id remembered for the class object at `address`, if any.
    #[inline]
    pub(crate) fn remembered_class_id(&self, address: usize) -> Option<u32> {
        let set = class_ids_set(address);
        let ids = &self.heap.class_ids;
        if ids[set].0 == address {
            return Some(ids[set].1);
        }
        (ids[set + 1].0 == address).then_some(ids[set + 1].1)
    }

    /// The id of the class or module `value` is the object of, when it is
    /// remembered: [`HandleScope::remembered_class_of`]'s lookup, for the
    /// class object itself rather than for an instance of it.
    pub(crate) fn remembered_class_id_of(&self, value: Value) -> Option<crate::class::ClassId> {
        let address = value.as_heap()?.as_ptr() as usize;
        let id = crate::class::ClassId::from_index(self.remembered_class_id(address)?);
        // As `remembered_class_of`.
        (self.heap.class_objects.get(id.index()) == Some(&value)).then_some(id)
    }

    /// Remember `id` for the class object at `address`, in the first entry
    /// of its set, the one it displaces moving to the second: of two
    /// classes on one set, both are kept, and of three the one remembered
    /// longest ago goes.
    pub(crate) fn remember_class_id(&mut self, address: usize, id: u32) {
        let set = class_ids_set(address);
        let ids = &mut self.heap.class_ids;
        if ids[set].0 != address {
            ids[set + 1] = ids[set];
        }
        ids[set] = (address, id);
    }

    pub fn call_caches_mut(&mut self) -> &mut crate::callcache::CallCaches {
        self.heap.call_caches_mut()
    }

    /// The definition `body` names, when it is Ruby code, entered in the
    /// call caches: its run's base and the [`Entered`] a frame holds it by.
    /// One step, so that neither table's borrow needs an `Arc` clone to
    /// outlast the other's.
    ///
    /// [`Entered`]: crate::callcache::Entered
    pub(crate) fn enter_body(&mut self, body: Value) -> Option<(u32, crate::callcache::Entered)> {
        let heap = &mut *self.heap;
        // SAFETY: as `Heap::definitions`; the borrow ends before any write.
        match unsafe { heap.vm.definitions() }.get(body)? {
            crate::method::Definition::Iseq(iseq) => Some(heap.call_caches.enter(iseq)),
            _ => None,
        }
    }

    /// See [`HandleScope::classes_mut`].
    #[inline]
    pub fn definitions_mut(&mut self) -> &mut crate::method::Definitions {
        if self.heap.begin_class_write() {
            self.catch_up_classes_after_wait();
        }
        // SAFETY: as `Heap::definitions_mut`, whose check `begin_class_write`
        // just made.
        unsafe { self.heap.vm.definitions_mut() }
    }

    /// The heap's FFI state (#105): see [`crate::ffi`].
    pub fn ffi_mut(&mut self) -> &mut crate::ffi::Ffi {
        self.heap.ffi_mut()
    }

    /// The heap's mapped memory (#797): see [`crate::iobuf`].
    pub fn mappings_mut(&mut self) -> &mut crate::iobuf::Mappings {
        self.heap.mappings_mut()
    }

    /// The heap's OpenSSL contexts (#106): see [`crate::openssl`].
    pub fn openssl_mut(&mut self) -> &mut crate::openssl::Contexts {
        self.heap.openssl_mut()
    }

    /// The heap's libyaml emitters (#108): see [`crate::psych`].
    pub fn psych_mut(&mut self) -> &mut crate::psych::Emitters {
        self.heap.psych_mut()
    }

    /// The heap's compiled patterns and literal cache.
    pub fn regexps(&self) -> &crate::regexp::Regexps {
        self.heap.regexps()
    }

    pub fn regexps_mut(&mut self) -> &mut crate::regexp::Regexps {
        self.heap.regexps_mut()
    }

    pub(crate) fn fibers(&self) -> &crate::interp::FiberTable {
        self.heap.fibers()
    }

    pub(crate) fn fibers_mut(&mut self) -> &mut crate::interp::FiberTable {
        self.heap.fibers_mut()
    }

    pub fn last_match(&self) -> Value {
        self.heap.last_match()
    }

    pub fn set_last_match(&mut self, value: Value) {
        self.heap.set_last_match(value);
    }

    pub fn set_name_error(&mut self, message: &str, name: Value, receiver: Value) {
        self.heap.set_name_error(message, name, receiver);
    }

    pub fn take_name_error(&mut self, message: &str) -> Option<(Value, Value)> {
        self.heap.take_name_error(message)
    }

    pub fn set_pending_warning(&mut self, message: String) {
        self.heap.set_pending_warning(message);
    }

    /// Whether a primitive has left a warning for its caller to say.
    #[must_use]
    pub fn has_pending_warning(&self) -> bool {
        self.heap.pending_warning.is_some()
    }

    pub fn take_pending_warning(&mut self) -> Option<String> {
        self.heap.take_pending_warning()
    }

    pub fn errinfo(&self) -> Value {
        self.heap.errinfo()
    }

    /// Install what string `eval` parses with (#38).
    /// `--enable=frozen-string-literal`: every file and `eval` compiled from
    /// now on freezes the literals it does not say anything about;
    /// `--disable=frozen-string-literal` leaves them plain, not chilled.
    pub fn set_frozen_string_literal(&mut self, setting: Option<bool>) {
        self.heap.frozen_string_literal = setting;
    }

    pub fn frozen_string_literal(&self) -> Option<bool> {
        self.heap.frozen_string_literal
    }

    /// Compile every body this heap runs from now on, on its first entry,
    /// with the backend `factory` makes (#120), and a new Ractor's heap with
    /// one of its own: the JIT forced on, [`HandleScope::set_jit_tiered`]
    /// with a threshold of 1.
    pub fn set_jit(&mut self, factory: crate::jit::Factory) {
        self.set_jit_tiered(factory, 1);
    }

    /// Compile each body this heap runs from now on once it has been
    /// entered `threshold` times, on that entry, with the backend `factory`
    /// makes (#121); the entries before it run interpreted. A new Ractor's
    /// heap gets the same threshold and counts its own entries. A threshold
    /// of 0 is read as 1.
    pub fn set_jit_tiered(&mut self, factory: crate::jit::Factory, threshold: u32) {
        self.heap.jit = Some(Box::new(crate::jit::Jit::new(factory, threshold)));
    }

    /// What the JIT has done in this heap, or `None` when none is installed.
    #[must_use]
    pub fn jit_stats(&self) -> Option<crate::jit::Stats> {
        self.heap.jit.as_ref().map(|jit| jit.stats())
    }

    pub(crate) fn jit_installed(&self) -> bool {
        self.heap.jit.is_some()
    }

    pub(crate) fn jit_mut(&mut self) -> Option<&mut crate::jit::Jit> {
        self.heap.jit.as_deref_mut()
    }

    pub(crate) fn jit_ref(&self) -> Option<&crate::jit::Jit> {
        self.heap.jit.as_deref()
    }

    pub fn set_parser(&mut self, parser: Parser) {
        self.heap.parser = Some(parser);
    }

    pub(crate) fn parser(&self) -> Option<Parser> {
        self.heap.parser
    }

    /// Install Prism's serialization API for `require "prism"`.
    pub fn set_prism(&mut self, prism: PrismApi) {
        self.heap.prism = Some(prism);
    }

    pub(crate) fn prism(&self) -> Option<PrismApi> {
        self.heap.prism
    }

    /// Read and write compiled files in `dir` from now on (#40). `None`
    /// turns the cache off.
    pub fn set_bytecode_cache(&mut self, dir: Option<PathBuf>) {
        self.heap.bytecode_cache = dir.map(Arc::from);
    }

    pub fn bytecode_cache(&self) -> Option<Arc<Path>> {
        self.heap.bytecode_cache.clone()
    }

    /// Use `map` for `require` from now on (#66). `None` stops using one.
    pub fn set_require_map(&mut self, map: Option<crate::require_map::RequireMap>) {
        self.heap.require_map = map.map(Box::new);
    }

    pub(crate) fn require_map_mut(&mut self) -> Option<&mut crate::require_map::RequireMap> {
        self.heap.require_map.as_deref_mut()
    }

    /// Install the table of libraries shipped inside the binary.
    pub fn set_libraries(&mut self, libraries: Libraries) {
        self.heap.libraries = Some(libraries);
    }

    pub(crate) fn library(&self, name: &str) -> Option<&'static str> {
        self.heap.libraries.and_then(|find| find(name))
    }

    /// Record that a file this heap was meant to load did not finish, so a
    /// name it would have defined may be missing. `spec/spinel/runner.rb`
    /// marks a heap whose fixture failed, through `__mark_partial__`;
    /// `defined?` then refuses rather than answer `nil`.
    pub fn mark_partial(&mut self) {
        self.heap.partial = true;
    }

    pub(crate) fn partial(&self) -> bool {
        self.heap.partial
    }

    /// One more module (`added`) or one fewer holds an autoload for `name`.
    /// See `Heap::autoloads`.
    pub(crate) fn mark_autoloads(&mut self, name: SymbolId, added: bool) {
        let index = name.0 as usize;
        let heap = &mut *self.heap;
        if heap.autoloads.len() <= index {
            if !added {
                return;
            }
            heap.autoloads.resize(index + 1, 0);
        }
        let count = &mut heap.autoloads[index];
        if added {
            *count += 1;
            heap.autoload_total += 1;
        } else if *count > 0 {
            *count -= 1;
            heap.autoload_total -= 1;
        }
        heap.any_autoloads = heap.autoload_total > 0;
    }

    /// Whether any name has an autoload: the one test a constant read pays.
    #[inline(always)]
    pub(crate) fn any_autoloads(&self) -> bool {
        self.heap.any_autoloads
    }

    #[inline(always)]
    pub(crate) fn autoloads(&self, name: SymbolId) -> bool {
        self.heap
            .autoloads
            .get(name.0 as usize)
            .is_some_and(|&count| count > 0)
    }

    /// The program name and arguments `$0` and `ARGV` start as. Set before
    /// `spinel_core::boot`, which reads them.
    pub fn set_argv(&mut self, program_name: &str, argv: &[String]) {
        self.heap.program_name = program_name.to_owned();
        self.heap.argv = argv.to_vec();
    }

    /// Limit each evaluation to `budget` instructions, or lift the limit.
    /// A spec runner keeps the default, so a loop that never ends is a
    /// reported failure; a program runs without one.
    pub fn set_budget(&mut self, budget: Option<u64>) {
        self.heap.budget = budget;
    }

    pub(crate) fn budget(&self) -> Option<u64> {
        self.heap.budget
    }

    pub(crate) fn argv(&self) -> (String, Vec<String>) {
        (self.heap.program_name.clone(), self.heap.argv.clone())
    }

    pub fn set_errinfo(&mut self, value: Value) {
        self.heap.set_errinfo(value);
    }

    pub fn main(&self) -> Value {
        self.heap.main()
    }

    pub fn set_main(&mut self, value: Value) {
        self.heap.set_main(value);
    }

    /// This heap's global of that name, or `None` if nothing assigned it.
    pub fn global(&self, name: SymbolId) -> Option<Value> {
        self.heap.global(name)
    }

    pub fn set_global(&mut self, name: SymbolId, value: Value) {
        self.storable(value);
        self.heap.set_global(name, value);
    }

    pub fn global_names(&self) -> Vec<SymbolId> {
        self.heap.global_names()
    }

    pub fn alias_global(&mut self, new: SymbolId, old: SymbolId) {
        self.heap.alias_global(new, old);
    }

    pub fn alias_global_special(&mut self, new: SymbolId, which: crate::bytecode::MatchRef) {
        self.heap.alias_global_special(new, which);
    }

    pub fn global_special(&self, name: SymbolId) -> Option<crate::bytecode::MatchRef> {
        self.heap.global_special(name)
    }

    pub fn freeze_global(&mut self, name: SymbolId) {
        self.heap.freeze_global(name);
    }

    pub fn global_is_readonly(&self, name: SymbolId) -> bool {
        self.heap.global_is_readonly(name)
    }

    pub fn hook_global(&mut self, name: SymbolId, reads: bool) {
        self.heap.hook_global(name, reads);
    }

    pub fn global_hooks(&self, name: SymbolId) -> u8 {
        self.heap.global_hooks(name)
    }

    pub fn global_hook_name(&self, name: SymbolId) -> SymbolId {
        self.heap.global_hook_name(name)
    }

    /// Point a handle at a different object. The old one loses this root.
    pub fn set(&mut self, handle: Handle<'h>, value: Value) {
        self.storable(value);
        self.heap.roots[handle.index] = value;
    }

    /// Assert that a `Value` about to be stored still refers to a live object.
    ///
    /// Reading a `Value` out of the heap is always safe; the object is live at the
    /// moment it is read. Keeping that bare `Value` across a collection and storing it
    /// afterwards is not, and it is the one way to reach a dangling pointer without
    /// writing `unsafe` — the mistake this catches. Debug builds and Miri pay one
    /// masked load for it; release builds pay nothing.
    ///
    /// It is `debug_assert`-shaped on purpose. A release build cannot afford a check on
    /// every store, and the discipline that prevents the mistake is the borrow checker
    /// on [`HandleScope`], not this.
    #[inline]
    fn storable(&self, value: Value) {
        if cfg!(debug_assertions) {
            if let Some(pointer) = value.as_heap() {
                // SAFETY: reading one byte of a header. The API gives no way to make a
                // heap `Value` except from this heap, so the pointer is a cell of it.
                let flags = unsafe { (*pointer.cast::<Header>().as_ptr()).flags };
                assert!(
                    flags & ALLOCATED != 0,
                    "storing {value:?}, which was collected"
                );
            }
        }
    }

    /// Force a collection. Everything not reachable from a live handle is freed.
    pub fn collect(&mut self) {
        self.heap.collect();
    }

    pub fn stats(&self) -> Stats {
        self.heap.stats()
    }

    /// `GC.stat`'s numbers (#36).
    pub fn gc_stat(&self) -> GcStat {
        let heap = &*self.heap;
        let since = heap.total_allocated - heap.allocated_at_gc;
        GcStat {
            stats: heap.stats(),
            available_slots: heap
                .blocks
                .iter()
                .map(|block| BLOCK_SIZE / block.cell_size)
                .sum(),
            live_slots: heap.live_objects + usize::try_from(since).unwrap_or(usize::MAX),
            time: heap.gc_time,
        }
    }

    /// `GC.start`: collect at the interpreter's next call or return, where
    /// the loop can first let go of handles it no longer needs.
    pub(crate) fn request_collection(&mut self) {
        self.heap.gc_requested = true;
    }

    /// Whether a collection was asked for, forgetting that it was.
    pub(crate) fn take_collection_request(&mut self) -> bool {
        std::mem::take(&mut self.heap.gc_requested)
    }

    /// Whether a collection has been asked for, without taking the request.
    pub(crate) fn collection_requested(&self) -> bool {
        self.heap.gc_requested
    }

    /// `GC.disable` with `true`, `GC.enable` with `false`; answers whether
    /// collection was disabled before.
    pub(crate) fn set_gc_disabled(&mut self, disabled: bool) -> bool {
        std::mem::replace(&mut self.heap.gc_disabled, disabled)
    }

    pub(crate) fn set_gc_stress(&mut self, stress: bool) {
        self.heap.gc_stress = stress;
    }

    pub(crate) fn gc_stress(&self) -> bool {
        self.heap.gc_stress
    }

    /// The weak table of the map object `owner`, made empty on first use.
    pub(crate) fn weak_table(&mut self, owner: Handle<'h>, ephemeron: bool) -> &mut WeakTable {
        let address = self.address(owner);
        self.heap.weak.entry(address).or_insert_with(|| WeakTable {
            ephemeron,
            ..WeakTable::default()
        })
    }

    /// The callables finalizing `object`, oldest first; empty when it has none.
    pub(crate) fn finalizers(&self, object: Handle<'h>) -> &[Value] {
        self.heap
            .finalizers
            .get(&self.address(object))
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn add_finalizer(&mut self, object: Handle<'h>, callable: Value) {
        let address = self.address(object);
        self.heap
            .finalizers
            .entry(address)
            .or_default()
            .push(callable);
    }

    /// `ObjectSpace.undefine_finalizer`.
    pub(crate) fn remove_finalizers(&mut self, object: Handle<'h>) {
        let address = self.address(object);
        self.heap.finalizers.remove(&address);
    }

    pub(crate) fn has_pending_finalizers(&self) -> bool {
        !self.heap.pending_finalizers.is_empty()
    }

    /// The finalizers a collection queued, with the id each is handed —
    /// and, when `everything` is set, every one still registered, which is
    /// what the program's end runs. Either way the heap forgets them.
    pub(crate) fn take_finalizers(&mut self, everything: bool) -> Vec<(i64, Vec<Value>)> {
        let mut taken = std::mem::take(&mut self.heap.pending_finalizers);
        if everything {
            let mut registered: Vec<_> = self.heap.finalizers.drain().collect();
            // By address, so a run at exit is the same from one run to the next.
            registered.sort_by_key(|&(address, _)| address);
            taken.extend(
                registered
                    .into_iter()
                    .map(|(address, callables)| (object_id(address), callables)),
            );
        }
        taken
    }

    /// Every object this heap holds that Ruby can see — one with a class —
    /// in no promised order, for `ObjectSpace.each_object` (#36).
    ///
    /// Not only the live ones: an object that became garbage after the last
    /// collection is still in its cell, intact, and is reported, as CRuby's
    /// walk reports one. The caller roots what it keeps before allocating,
    /// since a collection would free those.
    pub(crate) fn objects(&self) -> Vec<Value> {
        let heap = &*self.heap;
        let mut out = Vec::new();
        let mut visit = |header: *mut Header| {
            // SAFETY: a block is zeroed on arrival and a swept cell has its
            // flags cleared, so `ALLOCATED` says the header was written by
            // `allocate` and the cell has not been freed since.
            let header = unsafe { &*header };
            if header.flags & ALLOCATED != 0 && header.class.is_some() {
                out.push(Value::heap(NonNull::from(header).cast::<()>()));
            }
        };
        for block in &heap.blocks {
            for i in 0..BLOCK_SIZE / block.cell_size {
                // SAFETY: `i * cell_size` stays inside the block by construction.
                visit(unsafe { block.memory.as_ptr().add(i * block.cell_size) }.cast());
            }
        }
        for &(pointer, _) in &heap.large {
            visit(pointer.as_ptr());
        }
        out
    }

    /// `ObjectSpace.trace_object_allocations_start` and `_stop` (#690): they
    /// nest, and a `_stop` with none left to match does nothing.
    pub(crate) fn trace_allocations(&mut self, start: bool) {
        let depth = &mut self.heap.allocation_tracing;
        *depth = if start {
            depth.saturating_add(1)
        } else {
            depth.saturating_sub(1)
        };
    }

    /// Whether allocation tracing is on.
    pub(crate) fn tracing_allocations(&self) -> bool {
        self.heap.allocation_tracing != 0
    }

    /// The `TracePoint` events this Ractor's enabled ones wait for (#127):
    /// see `Heap::trace_events`.
    pub(crate) fn trace_events(&self) -> u8 {
        self.heap.trace_events
    }

    /// Set what [`HandleScope::trace_events`] answers.
    pub(crate) fn set_trace_events(&mut self, events: u8) {
        self.heap.trace_events = events;
    }

    /// See `Heap::slow_steps`: counted by the interpreter loop, read by
    /// tests.
    #[cfg(test)]
    pub(crate) fn slow_steps(&mut self) -> &mut u64 {
        &mut self.heap.slow_steps
    }

    /// Whether objects allocated since the loop last looked are waiting to
    /// be told where they were made.
    pub(crate) fn has_fresh_allocations(&self) -> bool {
        !self.heap.fresh_allocations.is_empty()
    }

    /// File every object allocated since the last call under `site`.
    pub(crate) fn stamp_allocations(&mut self, site: &AllocationSite) {
        let heap = &mut *self.heap;
        for address in heap.fresh_allocations.drain(..) {
            heap.allocation_sites.insert(address, site.clone());
        }
    }

    /// Where `object` was allocated, if tracing saw it.
    pub(crate) fn allocation_site(&self, object: Handle<'h>) -> Option<&AllocationSite> {
        self.heap.allocation_sites.get(&self.address(object))
    }

    /// `ObjectSpace.trace_object_allocations_clear`.
    pub(crate) fn clear_allocation_sites(&mut self) {
        self.heap.allocation_sites.clear();
        self.heap.fresh_allocations.clear();
    }

    /// `ObjectSpace.memsize_of` (#690): the cell, and the storage it owns —
    /// the classless objects in its slots, an Array's elements and an
    /// object's instance variables, and its side-table ivars. What a class
    /// keeps in Rust, its method table, is not counted.
    pub(crate) fn memsize(&self, handle: Handle<'h>) -> usize {
        let obj = self.object(handle);
        let mut total = cell_size(obj);
        self.each_storage(obj, |storage| total += cell_size(storage));
        total
    }

    /// The objects `handle` holds a strong reference to (#690), as `mark`
    /// traces them: its class, then what its slots name, looking through the
    /// classless storage objects Ruby never sees — an environment, an
    /// Array's elements, an object's instance variables — to the objects in
    /// them. Immediates are left out; an object named twice appears twice.
    ///
    /// `skip` names one of the object's own slots not to follow: an
    /// `Array`'s storage, whose slots past its length still hold what was
    /// shifted out, so the caller reads its live elements instead.
    pub(crate) fn references(&self, handle: Handle<'h>, skip: Option<usize>) -> Vec<Value> {
        let obj = self.object(handle);
        let mut out = Vec::new();
        // SAFETY: `object` checked that the handle names a live heap object.
        if let Some(class) = unsafe { (*obj.header()).class } {
            out.push(class);
        }
        let mut pending = vec![obj];
        let mut seen = std::collections::HashSet::new();
        if let Some(storage) = self.side_storage(obj) {
            pending.push(storage);
        }
        while let Some(next) = pending.pop() {
            // SAFETY: every object queued is live: `obj`, or one a live
            // object's slot names.
            let header = unsafe { &*next.header() };
            if header.payload != Payload::Slots {
                continue;
            }
            for i in 0..header.len as usize {
                if next == obj && skip == Some(i) {
                    continue;
                }
                // SAFETY: a slots payload holds `len` initialised values.
                let value = unsafe { ptr::read(next.slots().add(i)) };
                let Some(pointer) = value.as_heap() else {
                    continue;
                };
                let held = Obj(pointer.cast());
                // SAFETY: a heap value in a live slot is a live object.
                if unsafe { (*held.header()).class }.is_some() {
                    out.push(value);
                } else if seen.insert(pointer.as_ptr() as usize) {
                    pending.push(held);
                }
            }
        }
        out
    }

    /// Call `visit` with each classless object `obj` owns: those in its
    /// slots, and its side-table ivar storage.
    fn each_storage(&self, obj: Obj, mut visit: impl FnMut(Obj)) {
        // SAFETY: `obj` is a live object of this heap.
        let header = unsafe { &*obj.header() };
        if header.payload == Payload::Slots {
            for i in 0..header.len as usize {
                // SAFETY: a slots payload holds `len` initialised values.
                let value = unsafe { ptr::read(obj.slots().add(i)) };
                if let Some(pointer) = value.as_heap() {
                    let held = Obj(pointer.cast());
                    // SAFETY: a heap value in a live slot is a live object.
                    if unsafe { (*held.header()).class }.is_none() {
                        visit(held);
                    }
                }
            }
        }
        if let Some(storage) = self.side_storage(obj) {
            visit(storage);
        }
    }

    /// The side-table ivar storage of `obj`, if it has one.
    fn side_storage(&self, obj: Obj) -> Option<Obj> {
        // SAFETY: `obj` is a live object of this heap.
        if unsafe { (*obj.header()).flags } & SIDE_IVARS == 0 {
            return None;
        }
        let storage = self.heap.side_ivars.get(&(obj.0.as_ptr() as usize))?;
        storage.as_heap().map(|pointer| Obj(pointer.cast()))
    }

    /// Forget every handle past the first `len`, as dropping a nested scope
    /// would. The interpreter loop uses it between instructions, where no
    /// handle it took is still in use, and roots what its stack and frames
    /// hold again straight after.
    ///
    /// # Panics
    ///
    /// If `len` is below this scope's own base: those handles are a parent's.
    pub(crate) fn release_roots(&mut self, len: usize) {
        assert!(len >= self.base, "releasing a parent scope's handles");
        self.heap.roots.truncate(len);
    }

    /// Exchange the root stack for `roots`, answering the one there was. Each
    /// thread of the heap has a root stack of its own, parked with it while
    /// another runs, so the handles its loop and primitives hold stay its own
    /// (`threads.rs`).
    pub(crate) fn swap_roots(&mut self, roots: Vec<Value>) -> Vec<Value> {
        std::mem::replace(&mut self.heap.roots, roots)
    }

    /// This scope's heap, for the OS thread of another of its threads to run
    /// on while this one waits to be handed it back (`threads.rs`).
    pub(crate) fn heap_ptr(&mut self) -> *mut Heap {
        &mut *self.heap
    }

    /// How many handles are rooted, across every open scope.
    pub fn rooted(&self) -> usize {
        self.heap.roots.len()
    }

    fn object(&self, handle: Handle<'h>) -> Obj {
        let value = self.get(handle);
        Obj(value
            .as_heap()
            .expect("a handle from `alloc` is a heap object")
            .cast())
    }

    /// The slot count, or byte count, the object was allocated with.
    pub fn len(&self, handle: Handle<'h>) -> u32 {
        // SAFETY: the handle roots a live object of this heap.
        unsafe { (*self.object(handle).header()).len }
    }

    pub fn payload(&self, handle: Handle<'h>) -> Payload {
        // SAFETY: as above.
        unsafe { (*self.object(handle).header()).payload }
    }

    pub fn class(&self, handle: Handle<'h>) -> Option<Value> {
        // SAFETY: as above.
        unsafe { (*self.object(handle).header()).class }
    }

    /// Which instance variables the object holds. [`ShapeId::NONE`] when it
    /// cannot hold any — see `shape.rs`, and `interp.rs`'s `ivar_get`.
    pub fn shape(&self, handle: Handle<'h>) -> ShapeId {
        // SAFETY: as above.
        unsafe { (*self.object(handle).header()).shape }
    }

    /// Slot `index` of `object`, read without a handle: for an object the
    /// caller already holds reachable, as a frame holds its environment and
    /// the ones it links to, and a read that cannot collect.
    ///
    /// # Panics
    ///
    /// As [`HandleScope::slot`], and if `object` is not a heap object.
    #[inline]
    pub(crate) fn slot_of(&self, object: Value, index: usize) -> Value {
        let object = Obj(object.as_heap().expect("a heap object").cast());
        self.check_slot(object, index);
        // SAFETY: a heap `Value` the caller holds reachable is a live cell of
        // this heap; bounds and payload kind checked.
        unsafe { ptr::read(object.slots().add(index)) }
    }

    /// Store into slot `index` of `object` without a handle, under
    /// [`HandleScope::slot_of`]'s rule. Cannot collect, so a bare `Value` is
    /// safe to pass, and once stored it is as reachable as `object` is.
    ///
    /// # Panics
    ///
    /// As [`HandleScope::slot_of`].
    pub(crate) fn set_slot_of(&mut self, object: Value, index: usize, value: Value) {
        let object = Obj(object.as_heap().expect("a heap object").cast());
        self.check_slot(object, index);
        self.storable(value);
        // SAFETY: as above. No write barrier, as for `set_slot`.
        unsafe { ptr::write(object.slots().add(index), value) }
    }

    /// A look at `object`'s instance variables and at the sites' caches, for
    /// [`IvarView::read`] to answer [`Insn::GetIvar`] from without going back
    /// to either: see there for how long it stays true. `storage` is as for
    /// [`HandleScope::cached_ivar`].
    ///
    /// [`Insn::GetIvar`]: crate::bytecode::Insn::GetIvar
    pub(crate) fn ivar_view(&self, object: Value, storage: usize) -> IvarView {
        let caches = self.heap.call_caches.ivars();
        let mut view = IvarView {
            shape: IvarView::NOTHING,
            values: ptr::null(),
            len: 0,
            caches: caches.as_ptr(),
            caches_len: caches.len(),
        };
        let Some(pointer) = object.as_heap() else {
            return view;
        };
        let object = Obj(pointer.cast());
        // SAFETY: as in `cached_ivar`.
        let header = unsafe { &*object.header() };
        if (header.shape == ShapeId::NONE)
            | (header.flags & SIDE_IVARS != 0)
            | (header.payload != Payload::Slots)
            | (storage >= header.len as usize)
        {
            return view;
        }
        // SAFETY: as in `cached_ivar`.
        let values = unsafe { ptr::read(object.slots().add(storage)) };
        let Some(values) = values.as_heap() else {
            return view;
        };
        let values = Obj(values.cast());
        // SAFETY: as in `cached_ivar`.
        let storage = unsafe { &*values.header() };
        if storage.payload != Payload::Slots {
            return view;
        }
        view.shape = header.shape;
        view.values = values.slots();
        view.len = storage.len as usize;
        view
    }

    /// [`HandleScope::ivar_view`] of `object` as compiled code reads it, for
    /// a frame whose sites' caches start at `base` (#120): see
    /// [`crate::jit::Ivars`] for how long it stays true.
    pub(crate) fn jit_ivars(&self, object: Value, storage: usize, base: u32) -> crate::jit::Ivars {
        let view = self.ivar_view(object, storage);
        let caches = self.heap.call_caches.ivars();
        let Some(caches) = caches.get(base as usize..) else {
            return crate::jit::Ivars::NONE;
        };
        let writable = object.as_heap().is_some_and(|pointer| {
            // SAFETY: a heap `Value` the caller holds reachable, as the
            // frame's `self` is; one byte of its header.
            let flags = unsafe { (*pointer.cast::<Header>().as_ptr()).flags };
            flags & (FROZEN | CHILLED | CHILLED_SYMBOL) == 0
        });
        crate::jit::Ivars {
            shape: u64::from(view.shape.0),
            values: view.values.cast_mut(),
            len: view.len as u64,
            caches: caches.as_ptr(),
            caches_len: caches.len() as u64,
            writable: u64::from(writable),
        }
    }

    /// The locals of `env`, a heap environment, as [`crate::jit::Locals`]:
    /// its slots past the first `skip`, which hold its links. `None` for a
    /// value that is not an object of slots, or has fewer than `skip`.
    pub(crate) fn jit_locals(&self, env: Value, skip: usize) -> Option<crate::jit::Locals> {
        let object = Obj(env.as_heap()?.cast());
        // SAFETY: a heap `Value` the caller holds reachable is a live cell
        // of this heap, and every cell starts with a header.
        let header = unsafe { &*object.header() };
        let len = (header.len as usize).checked_sub(skip)?;
        if header.payload != Payload::Slots {
            return None;
        }
        Some(crate::jit::Locals {
            // In bounds: `skip` is below the object's length.
            values: object.slots().wrapping_add(skip),
            len: len as u64,
        })
    }

    /// `view` pointed at the sites' caches as they are now, after a cache
    /// was filled, or may have been, since [`HandleScope::ivar_view`] made
    /// it: what [`IvarView::read`] and [`IvarView::write`] then ask is that
    /// nothing else in their promise happened since it was made.
    #[inline(always)]
    pub(crate) fn refresh_ivar_view(&self, view: &mut IvarView) {
        let caches = self.heap.call_caches.ivars();
        view.caches = caches.as_ptr();
        view.caches_len = caches.len();
    }

    /// What the [`Insn::GetIvar`] site whose cache is `slot` reads from
    /// `object`, when `object` wears the shape that cache holds: two headers
    /// and two slots read, and no handle taken, since nothing here allocates.
    /// `None` for everything else — an immediate, another shape, storage in
    /// the side table — which the full read answers and then caches.
    ///
    /// `storage` is the slot an object with instance variables keeps their
    /// storage in, which `interp.rs` owns.
    ///
    /// `object` must be reachable for the length of the call, as the frame's
    /// `self` is.
    ///
    /// [`Insn::GetIvar`]: crate::bytecode::Insn::GetIvar
    #[inline]
    pub(crate) fn cached_ivar(&self, object: Value, slot: u32, storage: usize) -> Option<Value> {
        let entry = self.heap.call_caches.ivar(slot);
        let object = Obj(object.as_heap()?.cast());
        // SAFETY: a heap `Value` is a cell of this heap, live because the
        // caller holds it reachable, and every cell starts with a header.
        let header = unsafe { &*object.header() };
        // `|` rather than `||`: one branch for the lot, since a site's
        // answer is the same nearly every time and each `||` would be a
        // branch of its own.
        if (entry.shape == ShapeId::NONE)
            | (header.shape != entry.shape)
            | (header.flags & SIDE_IVARS != 0)
            | (header.payload != Payload::Slots)
            | (storage >= header.len as usize)
        {
            return None;
        }
        // SAFETY: a slot within the object's length, read as `slot` reads one.
        let values = unsafe { ptr::read(object.slots().add(storage)) };
        let values = Obj(values.as_heap()?.cast());
        // SAFETY: the storage is reachable from the object, so live.
        let header = unsafe { &*values.header() };
        let index = entry.index as usize;
        if (header.payload != Payload::Slots) | (index >= header.len as usize) {
            return None;
        }
        // SAFETY: as above, within the storage's length.
        Some(unsafe { ptr::read(values.slots().add(index)) })
    }

    /// [`HandleScope::cached_ivar`]'s write, for an [`Insn::SetIvar`] site:
    /// `value` stored where `object` already keeps the name, when it wears
    /// the shape the site's cache holds and is neither frozen nor chilled.
    /// False, with nothing written, for everything else — a name the object
    /// does not hold yet, which is a transition, a frozen object's
    /// `FrozenError`, storage in the side table — which the full write
    /// answers. Overwriting a slot changes no shape and grows no storage, so
    /// it cannot collect.
    ///
    /// `object` must be reachable for the length of the call, as the frame's
    /// `self` is, and `value` must be one the caller holds rooted or that is
    /// immediate.
    ///
    /// [`Insn::SetIvar`]: crate::bytecode::Insn::SetIvar
    #[inline]
    pub(crate) fn cached_set_ivar(
        &mut self,
        object: Value,
        slot: u32,
        storage: usize,
        value: Value,
    ) -> bool {
        let entry = self.heap.call_caches.ivar(slot);
        let Some(object) = object.as_heap() else {
            return false;
        };
        let object = Obj(object.cast());
        // SAFETY: as in `cached_ivar`.
        let header = unsafe { &*object.header() };
        if (entry.shape == ShapeId::NONE)
            | (header.shape != entry.shape)
            | (header.flags & (SIDE_IVARS | FROZEN | CHILLED | CHILLED_SYMBOL) != 0)
            | (header.payload != Payload::Slots)
            | (storage >= header.len as usize)
        {
            return false;
        }
        // SAFETY: as in `cached_ivar`.
        let values = unsafe { ptr::read(object.slots().add(storage)) };
        let Some(values) = values.as_heap() else {
            return false;
        };
        let values = Obj(values.cast());
        // SAFETY: as in `cached_ivar`.
        let header = unsafe { &*values.header() };
        let index = entry.index as usize;
        if (header.payload != Payload::Slots) | (index >= header.len as usize) {
            return false;
        }
        self.storable(value);
        // SAFETY: within the storage's length, as `set_slot` writes one. No
        // write barrier, as for `set_slot`.
        unsafe { ptr::write(values.slots().add(index), value) };
        true
    }

    /// Whether the object's instance variables are kept in the side table.
    pub(crate) fn has_side_ivars(&self, handle: Handle<'h>) -> bool {
        // SAFETY: as above.
        unsafe { (*self.object(handle).header()).flags & SIDE_IVARS != 0 }
    }

    /// The storage object behind a side-table object's instance variables,
    /// or nil before the first is written.
    pub(crate) fn side_ivars(&self, handle: Handle<'h>) -> Value {
        let address = self.object(handle).0.as_ptr() as usize;
        self.heap
            .side_ivars
            .get(&address)
            .copied()
            .unwrap_or(Value::NIL)
    }

    /// Give the object side-table storage. Cannot collect.
    pub(crate) fn set_side_ivars(&mut self, handle: Handle<'h>, storage: Value) {
        self.storable(storage);
        let object = self.object(handle);
        // SAFETY: as above.
        unsafe { (*object.header()).flags |= SIDE_IVARS }
        self.heap
            .side_ivars
            .insert(object.0.as_ptr() as usize, storage);
    }

    /// Record a transition. Cannot collect; the caller has already written the
    /// value the new shape describes.
    pub fn set_shape(&mut self, handle: Handle<'h>, shape: ShapeId) {
        let object = self.object(handle);
        // SAFETY: as above.
        unsafe { (*object.header()).shape = shape }
    }

    /// # Panics
    ///
    /// If the object holds bytes, or `index` is past its length.
    pub fn slot(&self, handle: Handle<'h>, index: usize) -> Value {
        let object = self.object(handle);
        self.check_slot(object, index);
        // SAFETY: bounds and payload kind checked; `allocate` initialised every slot.
        unsafe { ptr::read(object.slots().add(index)) }
    }

    /// [`HandleScope::set_slot`] of an immediate — a count, a flag — which
    /// is never a pointer to check, into `object` under
    /// [`HandleScope::remembered_class_of`]'s rule: a live object of this
    /// heap, which the write, unable to collect, needs no handle for.
    /// Inlined, for a primitive whose every call writes one.
    ///
    /// # Panics
    ///
    /// As `set_slot`, and if `object` is immediate or `value` is not.
    #[inline(always)]
    pub(crate) fn set_immediate_slot_of(&mut self, object: Value, index: usize, value: Value) {
        assert!(value.is_immediate(), "{value:?} is not an immediate");
        let object = Obj(object
            .as_heap()
            .expect("an object to write a slot of")
            .cast());
        self.check_slot(object, index);
        // SAFETY: a live object of this heap, per the contract above, and
        // `check_slot` checked the payload kind and the bound; an immediate
        // needs no liveness check.
        unsafe { ptr::write(object.slots().add(index), value) }
    }

    /// Store into a slot. Cannot collect, so a bare `Value` is safe to pass.
    ///
    /// # Panics
    ///
    /// If the object holds bytes, or `index` is past its length.
    pub fn set_slot(&mut self, handle: Handle<'h>, index: usize, value: Value) {
        let object = self.object(handle);
        self.check_slot(object, index);
        self.storable(value);
        // SAFETY: as above. No write barrier: the collector is stop-the-world and
        // non-generational, so nothing depends on noticing this store.
        unsafe { ptr::write(object.slots().add(index), value) }
    }

    #[inline]
    fn check_slot(&self, object: Obj, index: usize) {
        // SAFETY: the handle roots a live object of this heap.
        let header = unsafe { &*object.header() };
        assert_eq!(
            header.payload,
            Payload::Slots,
            "object holds bytes, not slots"
        );
        assert!(
            index < header.len as usize,
            "slot {index} is past the object's {} slots",
            header.len
        );
    }

    /// # Panics
    ///
    /// If the object holds slots.
    pub fn bytes(&self, handle: Handle<'h>) -> &[u8] {
        let object = self.object(handle);
        // SAFETY: the handle roots a live object of this heap.
        let header = unsafe { &*object.header() };
        assert_eq!(
            header.payload,
            Payload::Bytes,
            "object holds slots, not bytes"
        );
        // SAFETY: `len` bytes were allocated and zeroed after the header.
        unsafe { std::slice::from_raw_parts(object.bytes(), header.len as usize) }
    }

    /// # Panics
    ///
    /// If the object holds slots.
    /// The cell's address, which is what `Object#object_id` is derived from.
    ///
    /// Stable only while the collector does not move objects. Phase 6's moving
    /// GC replaces this with a side table keyed by the id already handed out.
    #[must_use]
    pub fn address(&self, handle: Handle<'h>) -> usize {
        self.object(handle).header() as usize
    }

    /// Mark the object frozen. Idempotent, and one-way: Ruby has no `unfreeze`.
    /// A frozen String is no longer chilled.
    pub fn freeze(&mut self, handle: Handle<'h>) {
        let object = self.object(handle);
        // SAFETY: `handle` is rooted, so the cell it names is live.
        let flags = unsafe { &mut (*object.header()).flags };
        *flags = frozen_flags(*flags);
    }

    /// Mark a String chilled (#263): by a literal, or by `Symbol#to_s` when
    /// `symbol` is set.
    pub fn chill(&mut self, handle: Handle<'h>, symbol: bool) {
        let object = self.object(handle);
        let bit = if symbol { CHILLED_SYMBOL } else { CHILLED };
        // SAFETY: `handle` is rooted, so the cell it names is live.
        unsafe { (*object.header()).flags |= bit };
    }

    /// Clear the object's chilled mark, answering what it was: `None` for an
    /// object that was not chilled, `Some(true)` for one `Symbol#to_s` made.
    pub fn unchill(&mut self, handle: Handle<'h>) -> Option<bool> {
        let object = self.object(handle);
        // SAFETY: as above.
        let flags = unsafe { &mut (*object.header()).flags };
        let was = *flags & (CHILLED | CHILLED_SYMBOL);
        if was == TMPLOCK {
            return None;
        }
        *flags &= !(CHILLED | CHILLED_SYMBOL);
        (was != 0).then_some(was & CHILLED_SYMBOL != 0)
    }

    /// Whether the object is chilled, and so `+@` copies it: `None` when it
    /// is not, `Some(true)` when `Symbol#to_s` made it. A [`TMPLOCK`]ed
    /// String is not.
    #[must_use]
    pub fn chilled(&self, handle: Handle<'h>) -> Option<bool> {
        let object = self.object(handle);
        // SAFETY: as above.
        let flags = unsafe { (*object.header()).flags };
        let chill = flags & (CHILLED | CHILLED_SYMBOL);
        (chill != 0 && chill != TMPLOCK).then_some(flags & CHILLED_SYMBOL != 0)
    }

    /// Whether the String is [`TMPLOCK`]ed (#797).
    #[must_use]
    pub fn is_tmplocked(&self, handle: Handle<'h>) -> bool {
        let object = self.object(handle);
        // SAFETY: as above.
        unsafe { (*object.header()).flags & TMPLOCK == TMPLOCK }
    }

    /// Lock or unlock a String (#797), `rb_str_locktmp` and
    /// `rb_str_unlocktmp`. The caller has unchilled it and checked it was
    /// not already in the state asked for.
    pub fn set_tmplocked(&mut self, handle: Handle<'h>, locked: bool) {
        let object = self.object(handle);
        // SAFETY: as above.
        let flags = unsafe { &mut (*object.header()).flags };
        if locked {
            *flags |= TMPLOCK;
        } else {
            *flags &= !TMPLOCK;
        }
    }

    /// Mark a `Hash` as a keywords hash (#200). One-way: a marked hash is
    /// only ever unmarked by being copied.
    pub fn mark_keywords(&mut self, handle: Handle<'h>) {
        let object = self.object(handle);
        // SAFETY: `handle` is rooted, so the cell it names is live.
        unsafe { (*object.header()).flags |= KEYWORDS };
    }

    /// Whether [`HandleScope::mark_keywords`] has been called on this object.
    #[must_use]
    pub fn is_keywords(&self, handle: Handle<'h>) -> bool {
        let object = self.object(handle);
        // SAFETY: as above.
        unsafe { (*object.header()).flags & KEYWORDS != 0 }
    }

    /// Whether [`HandleScope::freeze`] has been called on this object.
    #[must_use]
    pub fn is_frozen(&self, handle: Handle<'h>) -> bool {
        let object = self.object(handle);
        // SAFETY: as above.
        unsafe { (*object.header()).flags & FROZEN != 0 }
    }

    pub fn bytes_mut(&mut self, handle: Handle<'h>) -> &mut [u8] {
        let object = self.object(handle);
        // SAFETY: the handle roots a live object of this heap.
        let header = unsafe { &*object.header() };
        assert_eq!(
            header.payload,
            Payload::Bytes,
            "object holds slots, not bytes"
        );
        // SAFETY: as above, and `&mut self` makes this the only reference.
        unsafe { std::slice::from_raw_parts_mut(object.bytes(), header.len as usize) }
    }

    /// Copy `len` bytes from `from` at `from_start` into `to` at `to_start`:
    /// two byte objects, or one, the ranges overlapping or not. Cannot
    /// collect. What `bytes` and `bytes_mut` cannot say together, since each
    /// borrows the whole scope: a String's slice copied once, buffer to
    /// buffer, rather than out into a `Vec` and back (#619).
    ///
    /// # Panics
    ///
    /// If either object holds slots, or either range is past its length.
    #[inline]
    pub fn copy_bytes(
        &mut self,
        from: Handle<'h>,
        from_start: usize,
        to: Handle<'h>,
        to_start: usize,
        len: usize,
    ) {
        let (from, to) = (self.get(from), self.get(to));
        self.copy_bytes_of(from, from_start, to, to_start, len);
    }

    /// [`HandleScope::copy_bytes`] between objects named by value, under
    /// [`HandleScope::remembered_class_of`]'s rule: each a live object of
    /// this heap, which the copy, unable to collect, needs no handle for.
    ///
    /// # Panics
    ///
    /// As `copy_bytes`, and if either is immediate.
    #[inline]
    pub(crate) fn copy_bytes_of(
        &mut self,
        from: Value,
        from_start: usize,
        to: Value,
        to_start: usize,
        len: usize,
    ) {
        let object = |value: Value| Obj(value.as_heap().expect("a byte object").cast());
        let source = object(from);
        let target = object(to);
        for (object, start) in [(source, from_start), (target, to_start)] {
            // SAFETY: a live object of this heap, per the contract above.
            let header = unsafe { &*object.header() };
            assert_eq!(
                header.payload,
                Payload::Bytes,
                "object holds slots, not bytes"
            );
            assert!(
                start
                    .checked_add(len)
                    .is_some_and(|end| end <= header.len as usize),
                "{start}..+{len} is past the object's {} bytes",
                header.len
            );
        }
        // SAFETY: both ranges were checked to lie within the `len` bytes
        // allocated after their objects' headers, and `ptr::copy` allows them
        // to overlap. No reference to either object's bytes is live: `&mut
        // self` excludes one from `bytes`, and none is made here.
        unsafe {
            ptr::copy(
                source.bytes().add(from_start),
                target.bytes().add(to_start),
                len,
            )
        }
    }
}

impl Drop for HandleScope<'_> {
    fn drop(&mut self) {
        self.heap.roots.truncate(self.base);
    }
}

impl fmt::Debug for HandleScope<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HandleScope")
            .field("base", &self.base)
            .field("handles", &(self.heap.roots.len() - self.base))
            .finish()
    }
}

/// Whether a class with this representation has classes and modules for its
/// instances: `Class`, `Module`, and everything below them.
fn is_class_repr(repr: Option<crate::class::Builtin>) -> bool {
    matches!(
        repr,
        Some(crate::class::Builtin::Class | crate::class::Builtin::Module)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chain of `len` one-slot objects, rooted only at its head. Each link is
    /// allocated in a nested scope that immediately drops, so the only thing keeping
    /// it alive is the slot of the link before it — which is what makes this a test of
    /// tracing rather than of the root stack.
    fn chain<'h>(scope: &mut HandleScope<'h>, len: usize) -> (Handle<'h>, Handle<'h>) {
        let head = scope.alloc(None, Payload::Slots, 1);
        let cursor = scope.alloc(None, Payload::Slots, 1);
        let start = scope.get(head);
        scope.set(cursor, start);
        for _ in 0..len {
            let mut inner = scope.nested();
            let next = inner.alloc(None, Payload::Slots, 1);
            let next_value = inner.get(next);
            inner.set_slot(cursor, 0, next_value);
            inner.set(cursor, next_value);
        }
        (head, cursor)
    }

    /// Walk from `head`, counting the objects still readable.
    fn chain_len<'h>(scope: &mut HandleScope<'h>, head: Handle<'h>, cursor: Handle<'h>) -> usize {
        let start = scope.get(head);
        scope.set(cursor, start);
        let mut count = 1;
        loop {
            let next = scope.slot(cursor, 0);
            if next.is_nil() {
                return count;
            }
            scope.set(cursor, next);
            count += 1;
        }
    }

    // T1
    #[test]
    fn the_header_is_two_words() {
        assert_eq!(size_of::<Header>(), 16);
        assert_eq!(align_of::<Header>(), 8);
        // Every size class holds a header and at least one slot, or it is a class an
        // object can ask for and never fit in.
        for cell in SIZE_CLASSES {
            assert!(cell >= size_of::<Header>() + size_of::<Value>(), "{cell}");
            assert_eq!(cell % 16, 0, "{cell} would misalign the next cell");
        }
    }

    /// Side-table instance variables live exactly as long as their object: the
    /// storage is traced from an owner that holds bytes and has no slot to
    /// reach it by, and the entry goes when the owner does — so the next
    /// object at that address starts with none.
    #[test]
    fn side_ivars_are_traced_from_their_object_and_dropped_with_it() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let kept = scope.alloc(None, Payload::Bytes, 8);
        {
            let mut inner = scope.nested();
            let storage = inner.alloc(None, Payload::Slots, 2);
            inner.set_slot(storage, 0, Value::TRUE);
            let storage = inner.get(storage);
            inner.set_side_ivars(kept, storage);
            // A second owner that nothing keeps.
            let lost = inner.alloc(None, Payload::Bytes, 8);
            let storage = inner.alloc(None, Payload::Slots, 2);
            let storage = inner.get(storage);
            inner.set_side_ivars(lost, storage);
        }
        assert_eq!(scope.heap.side_ivars.len(), 2);
        scope.collect();
        assert_eq!(scope.heap.side_ivars.len(), 1);
        assert_eq!(scope.stats().live_objects, 2);
        assert!(scope.has_side_ivars(kept));
        let storage = scope.side_ivars(kept);
        let storage = scope.root(storage);
        assert_eq!(scope.slot(storage, 0), Value::TRUE);
    }

    /// What allocation tracing noted about an object goes with it, so a
    /// later object in its cell is not reported as made where the dead one
    /// was; and nothing is noted while tracing is off (#690).
    #[test]
    fn allocation_sites_go_with_their_object() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let class = scope.alloc(None, Payload::Slots, 1);
        let untraced = scope.alloc(Some(class), Payload::Slots, 1);
        assert!(!scope.has_fresh_allocations());
        scope.trace_allocations(true);
        let kept = scope.alloc(Some(class), Payload::Slots, 1);
        {
            let mut inner = scope.nested();
            inner.alloc(Some(class), Payload::Slots, 1);
            // Classless: storage, which Ruby never asks about.
            inner.alloc(None, Payload::Slots, 1);
        }
        let site = AllocationSite {
            path: std::sync::Arc::from("a.rb"),
            line: 3,
            class: None,
            method: None,
            generation: 0,
        };
        scope.stamp_allocations(&site);
        assert!(!scope.has_fresh_allocations());
        assert_eq!(scope.heap.allocation_sites.len(), 2);
        scope.trace_allocations(false);
        scope.trace_allocations(false);
        scope.collect();
        assert_eq!(scope.heap.allocation_sites.len(), 1);
        assert_eq!(scope.allocation_site(kept).map(|site| site.line), Some(3));
        assert!(scope.allocation_site(untraced).is_none());
        let reused = scope.alloc(Some(class), Payload::Slots, 1);
        assert!(!scope.has_fresh_allocations());
        assert!(scope.allocation_site(reused).is_none());
    }

    /// `alloc_slots` makes an object already holding its values, which
    /// survive the collection the allocation may start when they are rooted,
    /// and `slice_of` and `is_keywords_of` read an object where it stands
    /// (#751).
    #[test]
    fn alloc_slots_holds_its_values_and_reads_back_without_a_handle() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let first = scope.alloc(None, Payload::Slots, 1);
        let second = scope.alloc(None, Payload::Bytes, 3);
        let values = [
            scope.get(first),
            Value::fixnum(7).unwrap(),
            scope.get(second),
        ];
        scope.set_gc_stress(true);
        let object = scope.alloc_slots(None, &values, 3);
        let empty = scope.alloc_slots(None, &[], 0);
        let padded = scope.alloc_slots(None, &values[..1], 3);
        scope.set_gc_stress(false);
        scope.collect();
        let (object, empty, padded) = (scope.get(object), scope.get(empty), scope.get(padded));
        assert_eq!(scope.slice_of(object), Some(&values[..]));
        assert_eq!(
            scope.slice_of(padded),
            Some(&[values[0], Value::NIL, Value::NIL][..])
        );
        assert_eq!(scope.slice_of(empty), Some(&[][..]));
        assert_eq!(scope.slice_of(values[2]), None, "bytes are not slots");
        assert_eq!(scope.slice_of(Value::NIL), None);
        let handle = scope.root(object);
        assert!(!scope.is_keywords_of(object));
        scope.mark_keywords(handle);
        assert!(scope.is_keywords_of(object));
        assert!(!scope.is_keywords_of(Value::fixnum(1).unwrap()));
    }

    /// Two class objects on one set of the remembered class ids are both
    /// kept, so a loop alternating between them does not evict one at every
    /// turn; a third on the set displaces the one remembered longest ago,
    /// and remembering one again moves it in front (#751).
    #[test]
    fn two_classes_on_one_set_of_remembered_ids_are_both_kept() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        // Cell-aligned addresses on one set; never dereferenced.
        let first = 0x7f00_0000_0100_usize;
        let set = class_ids_set(first);
        let mut on_set = (1..)
            .map(|n| first + n * 128)
            .filter(|&a| class_ids_set(a) == set);
        let (second, third) = (on_set.next().unwrap(), on_set.next().unwrap());
        assert_eq!(set % 2, 0, "a set starts at an even entry");
        scope.remember_class_id(first, 1);
        scope.remember_class_id(second, 2);
        assert_eq!(scope.remembered_class_id(first), Some(1));
        assert_eq!(scope.remembered_class_id(second), Some(2));
        scope.remember_class_id(third, 3);
        assert_eq!(scope.remembered_class_id(first), None, "the oldest goes");
        assert_eq!(scope.remembered_class_id(second), Some(2));
        assert_eq!(scope.remembered_class_id(third), Some(3));
        scope.remember_class_id(second, 4);
        scope.remember_class_id(first, 1);
        assert_eq!(scope.remembered_class_id(second), Some(4));
        assert_eq!(scope.remembered_class_id(first), Some(1));
        assert_eq!(scope.remembered_class_id(third), None);
        // A collection forgets them all.
        scope.collect();
        assert_eq!(scope.remembered_class_id(first), None);
        assert_eq!(scope.remembered_class_id(second), None);
    }

    /// An object and its storage made together hold what they were given
    /// through collections, under the one handle the object has: the storage
    /// is kept by the object's first slot, with no handle of its own, and the
    /// class needs none either (#751).
    #[test]
    fn alloc_with_storage_keeps_both_cells_under_one_handle() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        scope.bootstrap();
        let class = crate::class::Builtin::Array.id();
        let element = scope.alloc(None, Payload::Bytes, 3);
        let values = [scope.get(element), Value::fixnum(7).unwrap()];
        let length = Value::fixnum(2).unwrap();
        scope.set_gc_stress(true);
        let exact = scope.alloc_with_storage(class, &[length], &values, 2);
        let padded = scope.alloc_with_storage(class, &[length], &values, 4);
        scope.set_gc_stress(false);
        scope.collect();
        let class_object = scope.class_object(class);
        for (object, room) in [(exact, 2), (padded, 4)] {
            let object = scope.get(object);
            assert_eq!(scope.class_object_of(object), Some(class_object));
            let [storage, held] = scope.slots_of::<2>(object).expect("two slots");
            assert_eq!(held, length);
            assert_eq!(
                scope.class_object_of(storage),
                None,
                "the storage has no class"
            );
            let mut want = vec![Value::NIL; room];
            want[..2].copy_from_slice(&values);
            assert_eq!(scope.slice_of(storage), Some(&want[..]));
        }
        assert_eq!(scope.bytes_of(values[0]), Some(&[0, 0, 0][..]));
    }

    /// A String's temporary lock (#797) is the pair of chilled bits, which
    /// reads as no chill, survives freezing, and is cleared by unlocking
    /// alone; a light form that declines a chilled receiver declines it.
    #[test]
    fn a_tmplock_is_no_chill_and_outlives_freezing() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let string = scope.alloc(None, Payload::Slots, 1);
        let value = scope.get(string);
        scope.chill(string, false);
        assert_eq!(scope.chilled(string), Some(false));
        assert_eq!(scope.unchill(string), Some(false));
        scope.set_tmplocked(string, true);
        assert!(scope.is_tmplocked(string));
        assert_eq!(scope.chilled(string), None, "a lock is not a chill");
        assert_eq!(scope.unchill(string), None, "and unchilling leaves it");
        assert!(scope.is_tmplocked(string));
        assert!(
            scope.is_frozen_or_chilled_of(value),
            "the light forms decline it"
        );
        scope.freeze(string);
        assert!(scope.is_frozen(string));
        assert!(scope.is_tmplocked(string), "freezing keeps the lock");
        scope.set_tmplocked(string, false);
        assert!(!scope.is_tmplocked(string));
        assert!(scope.is_frozen(string));
        assert_eq!(
            frozen_flags(CHILLED),
            FROZEN,
            "a chilled String thaws as it freezes"
        );
        assert_eq!(frozen_flags(TMPLOCK), FROZEN | TMPLOCK);
    }

    /// An object's size counts the classless storage it owns and not the
    /// objects with a class it points at, and its references look through
    /// that storage to what it holds (#690).
    #[test]
    fn memsize_and_references_look_through_storage() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let class = scope.alloc(None, Payload::Slots, 1);
        let held = scope.alloc(Some(class), Payload::Slots, 1);
        let storage = scope.alloc(None, Payload::Slots, 20);
        let value = scope.get(held);
        scope.set_slot(storage, 3, value);
        let owner = scope.alloc(Some(class), Payload::Slots, 2);
        let storage = scope.get(storage);
        scope.set_slot(owner, 0, storage);
        scope.set_slot(owner, 1, value);
        // 16 + 2 slots is a 32-byte cell, and 16 + 20 slots a 256-byte one.
        assert_eq!(scope.memsize(owner), 32 + 256);
        assert_eq!(scope.memsize(held), 32);
        let class = scope.get(class);
        assert_eq!(scope.references(owner, None), vec![class, value, value]);
        assert_eq!(scope.references(owner, Some(0)), vec![class, value]);
    }

    /// A weak map lets go of an entry once either half is unreachable, keeps
    /// one whose halves are both held or are immediates, and goes with its
    /// map (#36).
    #[test]
    fn weak_entries_clear_when_a_half_dies() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let map = scope.alloc(None, Payload::Slots, 1);
        let key = scope.alloc(None, Payload::Slots, 1);
        let value = scope.alloc(None, Payload::Slots, 1);
        let (key_value, value_value) = (scope.get(key), scope.get(value));
        {
            let mut inner = scope.nested();
            let lost_key = inner.alloc(None, Payload::Slots, 1);
            let lost_value = inner.alloc(None, Payload::Slots, 1);
            let (lost_key, lost_value) = (inner.get(lost_key), inner.get(lost_value));
            let table = inner.weak_table(map, false);
            table.insert(key_value, value_value, 0);
            table.insert(lost_key, value_value, 0);
            table.insert(key_value, value_value, 0);
            table.insert(Value::TRUE, lost_value, 0);
            table.insert(Value::NIL, Value::FALSE, 0);
            assert_eq!(table.len(), 4);
            // A second map that nothing keeps.
            let lost_map = inner.alloc(None, Payload::Slots, 1);
            inner
                .weak_table(lost_map, false)
                .insert(key_value, value_value, 0);
        }
        assert_eq!(scope.heap.weak.len(), 2);
        scope.collect();
        assert_eq!(scope.heap.weak.len(), 1);
        let table = scope.weak_table(map, false);
        assert_eq!(table.len(), 2);
        assert_eq!(table.get(key_value), Some(value_value));
        assert_eq!(table.get(Value::NIL), Some(Value::FALSE));
        assert_eq!(table.get(Value::TRUE), None);
        assert_eq!(scope.stats().live_objects, 3);
    }

    /// A `WeakKeyMap` value lives as long as its key, even when nothing else
    /// holds it — and through a chain, where one map's value is another's
    /// key, which is what the repeated pass in `trace_weak` is for.
    #[test]
    fn ephemeron_values_live_as_long_as_their_keys() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let first = scope.alloc(None, Payload::Slots, 1);
        let second = scope.alloc(None, Payload::Slots, 1);
        let key = scope.alloc(None, Payload::Slots, 1);
        let key_value = scope.get(key);
        let (middle, last) = {
            let mut inner = scope.nested();
            let middle = inner.alloc(None, Payload::Slots, 1);
            let last = inner.alloc(None, Payload::Slots, 1);
            let (middle, last) = (inner.get(middle), inner.get(last));
            // Added to the second map first, so one pass over the maps in
            // either order still has to come back for it.
            inner.weak_table(second, true).insert(middle, last, 7);
            inner.weak_table(first, true).insert(key_value, middle, 3);
            let dead_key = inner.alloc(None, Payload::Slots, 1);
            let dead_value = inner.alloc(None, Payload::Slots, 1);
            let (dead_key, dead_value) = (inner.get(dead_key), inner.get(dead_value));
            inner
                .weak_table(first, true)
                .insert(dead_key, dead_value, 3);
            (middle, last)
        };
        scope.collect();
        // The two maps, the key, and the chain it holds up.
        assert_eq!(scope.stats().live_objects, 5);
        assert_eq!(scope.weak_table(first, true).get(key_value), Some(middle));
        assert_eq!(scope.weak_table(first, true).len(), 1);
        assert_eq!(scope.weak_table(second, true).get(middle), Some(last));
        let hashed: Vec<Value> = scope.weak_table(first, true).keys_with_hash(3).collect();
        assert_eq!(hashed, [key_value]);
    }

    /// A finalizer is queued once its object is collected, with the id the
    /// object answered to, and the callable outlives the object: it is a
    /// root, the object is not. An object a finalizer holds is kept alive.
    #[test]
    fn finalizers_are_queued_once_their_object_is_collected() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let callable = scope.alloc(None, Payload::Slots, 1);
        let callable_value = scope.get(callable);
        let held = scope.alloc(None, Payload::Slots, 1);
        let id = {
            let mut inner = scope.nested();
            let doomed = inner.alloc(None, Payload::Slots, 1);
            inner.add_finalizer(doomed, callable_value);
            // Held only by its own finalizer.
            let selfish = inner.alloc(None, Payload::Slots, 1);
            let selfish_value = inner.get(selfish);
            inner.add_finalizer(selfish, selfish_value);
            inner.add_finalizer(held, callable_value);
            object_id(inner.address(doomed))
        };
        assert!(!scope.has_pending_finalizers());
        scope.collect();
        // The callable, the object kept by a handle, and the one its own
        // finalizer holds.
        assert_eq!(scope.stats().live_objects, 3);
        assert!(scope.has_pending_finalizers());
        let taken = scope.take_finalizers(false);
        assert_eq!(taken, [(id, vec![callable_value])]);
        // At exit, the rest: every one still registered.
        let mut rest = scope.take_finalizers(true);
        rest.sort_by_key(|(id, _)| *id);
        assert_eq!(rest.len(), 2);
        assert!(scope.take_finalizers(true).is_empty());
    }

    // T2
    #[test]
    fn size_classes_cover_their_range_exactly() {
        // Every byte count up to the largest cell lands in the smallest class that
        // holds it; one byte past it goes to the large-object space.
        for bytes in 1..=MAX_CELL {
            let index = size_class(bytes).expect("under the cap");
            let cell = SIZE_CLASSES[index];
            assert!(cell >= bytes, "{bytes} does not fit in {cell}");
            if index > 0 {
                assert!(
                    SIZE_CLASSES[index - 1] < bytes,
                    "{bytes} should have fitted in {}",
                    SIZE_CLASSES[index - 1]
                );
            }
        }
        assert_eq!(size_class(MAX_CELL + 1), None);
        assert_eq!(size_class(usize::MAX), None);

        // The slot counts the PRD promises, and the boundary each one implies.
        assert_eq!(
            SIZE_CLASSES.map(|cell| (cell - size_of::<Header>()) / size_of::<Value>()),
            [2, 6, 14, 30, 62]
        );
        assert_eq!(size_class(Heap::object_size(Payload::Slots, 2)), Some(0));
        assert_eq!(size_class(Heap::object_size(Payload::Slots, 3)), Some(1));
        assert_eq!(size_class(Heap::object_size(Payload::Slots, 62)), Some(4));
        assert_eq!(size_class(Heap::object_size(Payload::Slots, 63)), None);

        // Bytes round up to a whole word so the next cell stays aligned.
        assert_eq!(Heap::object_size(Payload::Bytes, 1), 24);
        assert_eq!(Heap::object_size(Payload::Bytes, 8), 24);
        assert_eq!(Heap::object_size(Payload::Bytes, 9), 32);
    }

    #[test]
    fn a_fresh_object_reads_as_nil_slots_or_zero_bytes() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();

        let slots = scope.alloc(None, Payload::Slots, 5);
        assert_eq!(scope.len(slots), 5);
        assert_eq!(scope.payload(slots), Payload::Slots);
        assert_eq!(scope.class(slots), None);
        for i in 0..5 {
            assert_eq!(scope.slot(slots, i), Value::NIL, "slot {i}");
        }

        let bytes = scope.alloc(None, Payload::Bytes, 5);
        assert_eq!(scope.payload(bytes), Payload::Bytes);
        assert_eq!(scope.bytes(bytes), &[0; 5]);
        scope.bytes_mut(bytes).copy_from_slice(b"hello");
        assert_eq!(scope.bytes(bytes), b"hello");
    }

    /// A large object's bytes are the zeroes its allocation asked for, which
    /// `allocate` does not write again: fresh, and in memory a freed large
    /// object had written all over.
    #[test]
    fn a_large_byte_object_reads_as_zero_bytes() {
        let mut heap = Heap::new();
        let len = MAX_CELL as u32 * 4;
        {
            let mut scope = heap.scope();
            let big = scope.alloc(None, Payload::Bytes, len);
            assert!(scope.bytes(big).iter().all(|&b| b == 0));
            scope.bytes_mut(big).fill(0xa5);
        }
        heap.collect();
        let mut scope = heap.scope();
        let again = scope.alloc(None, Payload::Bytes, len);
        assert!(scope.bytes(again).iter().all(|&b| b == 0));
    }

    /// `copy_bytes` between two objects, and within one whichever way the
    /// ranges overlap, as `copy_within` would (#619).
    #[test]
    fn copy_bytes_copies_between_objects_and_within_one() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let from = scope.alloc(None, Payload::Bytes, 8);
        scope.bytes_mut(from).copy_from_slice(b"abcdefgh");
        let to = scope.alloc(None, Payload::Bytes, 6);
        scope.copy_bytes(from, 2, to, 1, 4);
        assert_eq!(scope.bytes(to), b"\0cdef\0");
        scope.copy_bytes(from, 0, to, 0, 0);
        assert_eq!(scope.bytes(to), b"\0cdef\0");

        scope.copy_bytes(from, 0, from, 2, 5);
        assert_eq!(scope.bytes(from), b"ababcdeh");
        scope.copy_bytes(from, 3, from, 1, 5);
        assert_eq!(scope.bytes(from), b"abcdeheh");
    }

    #[test]
    #[should_panic(expected = "past the object's")]
    fn copy_bytes_refuses_a_range_past_the_end() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let from = scope.alloc(None, Payload::Bytes, 4);
        let to = scope.alloc(None, Payload::Bytes, 4);
        scope.copy_bytes(from, 1, to, 0, 4);
    }

    #[test]
    fn a_reused_cell_does_not_leak_the_dead_object_it_held() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        {
            let mut inner = scope.nested();
            let bytes = inner.alloc(None, Payload::Bytes, 8);
            inner.bytes_mut(bytes).copy_from_slice(b"secrets!");
        }
        scope.collect();
        let reused = scope.alloc(None, Payload::Bytes, 8);
        assert_eq!(scope.bytes(reused), &[0; 8]);
    }

    // T3
    #[test]
    fn large_objects_allocate_and_are_reclaimed() {
        // Comfortably past the largest size class either way.
        #[cfg(not(miri))]
        const LARGE_SLOTS: u32 = 10_000;
        #[cfg(miri)]
        const LARGE_SLOTS: u32 = 200;

        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let big = scope.alloc(None, Payload::Slots, LARGE_SLOTS);
        assert_eq!(scope.stats().large_objects, 1);
        assert_eq!(scope.stats().blocks, 0, "a large object needs no block");

        let marker = Value::fixnum(7).unwrap();
        scope.set_slot(big, LARGE_SLOTS as usize - 1, marker);
        scope.collect();
        assert_eq!(
            scope.slot(big, LARGE_SLOTS as usize - 1),
            marker,
            "a live large object survives"
        );
        assert_eq!(scope.stats().large_objects, 1);

        {
            let mut inner = scope.nested();
            inner.alloc(None, Payload::Bytes, 10 * MAX_CELL as u32);
            assert_eq!(inner.stats().large_objects, 2);
        }
        scope.collect();
        assert_eq!(scope.stats().large_objects, 1, "the unrooted one was freed");
    }

    // T4
    #[test]
    fn a_nested_scope_pops_its_own_handles_only() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let kept = scope.alloc(None, Payload::Slots, 1);
        assert_eq!(scope.rooted(), 1);
        {
            let mut inner = scope.nested();
            inner.alloc(None, Payload::Slots, 1);
            inner.alloc(None, Payload::Slots, 1);
            assert_eq!(inner.rooted(), 3);
            {
                let mut innermost = inner.nested();
                innermost.alloc(None, Payload::Slots, 1);
                assert_eq!(innermost.rooted(), 4);
            }
            assert_eq!(inner.rooted(), 3);
        }
        assert_eq!(scope.rooted(), 1);

        scope.collect();
        assert_eq!(
            scope.stats().live_objects,
            1,
            "only the outer handle rooted one"
        );
        assert_eq!(scope.slot(kept, 0), Value::NIL, "and it is still readable");
    }

    #[test]
    fn unreachable_objects_go_and_reachable_ones_stay() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let root = scope.alloc(None, Payload::Slots, 2);
        {
            let mut inner = scope.nested();
            // One is linked from the rooted object, the other is only in `inner`.
            let reachable = inner.alloc(None, Payload::Slots, 1);
            let value = inner.get(reachable);
            inner.set_slot(root, 0, value);
            inner.alloc(None, Payload::Slots, 1);
            inner.collect();
            assert_eq!(inner.stats().live_objects, 3, "nothing dropped yet");
        }
        scope.collect();
        assert_eq!(scope.stats().live_objects, 2, "the unlinked one went");

        // Dropping the link collects the second one too.
        scope.set_slot(root, 0, Value::NIL);
        scope.collect();
        assert_eq!(scope.stats().live_objects, 1);
    }

    #[test]
    fn a_class_pointer_keeps_its_class_alive() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let holder = scope.alloc(None, Payload::Slots, 1);
        {
            // A class is an ordinary heap object; #8 gives it a method table. After
            // this scope drops, the class is reachable *only* through the header of
            // its instance, which is the edge the collector has to follow.
            let mut inner = scope.nested();
            let class = inner.alloc(None, Payload::Slots, 1);
            let marker = Value::fixnum(99).unwrap();
            inner.set_slot(class, 0, marker);
            let instance = inner.alloc(Some(class), Payload::Slots, 1);
            let instance_value = inner.get(instance);
            inner.set_slot(holder, 0, instance_value);
        }
        scope.collect();
        assert_eq!(
            scope.stats().live_objects,
            3,
            "holder, instance, and its class"
        );

        let instance_value = scope.slot(holder, 0);
        let instance = scope.root(instance_value);
        let class_value = scope.class(instance).expect("the class pointer survived");
        let class = scope.root(class_value);
        assert_eq!(scope.slot(class, 0), Value::fixnum(99).unwrap());
    }

    /// The one way to reach a dangling pointer from safe code, and the assertion that
    /// stops it. Debug-only: a release build cannot afford a check on every store, and
    /// what prevents the mistake is `HandleScope`, not this.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "was collected")]
    fn storing_a_value_that_was_collected_is_caught() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let holder = scope.alloc(None, Payload::Slots, 1);
        let dangling = {
            let mut inner = scope.nested();
            let doomed = inner.alloc(None, Payload::Slots, 1);
            inner.get(doomed)
        };
        scope.collect();
        scope.set_slot(holder, 0, dangling);
    }

    // T5
    #[test]
    fn a_deep_chain_does_not_overflow_the_mark_stack() {
        // Recursion here would be a stack overflow inside the collector, with no Ruby
        // frame to blame it on. A million links is past any default stack.
        #[cfg(not(miri))]
        const LINKS: usize = 1_000_000;
        // Miri is checking the pointer arithmetic, not the depth, and it is four
        // orders of magnitude slower.
        #[cfg(miri)]
        const LINKS: usize = 256;
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let (head, cursor) = chain(&mut scope, LINKS);
        scope.collect();
        assert_eq!(chain_len(&mut scope, head, cursor), LINKS + 1);
        // The head and every link. `cursor` started on its own placeholder object and
        // moved off it, so that one is garbage — which is the collector agreeing that
        // a handle roots a slot, not an object.
        assert_eq!(
            scope.stats().live_objects,
            LINKS + 1,
            "the whole chain survived"
        );
    }

    #[test]
    fn a_cycle_is_traced_once_and_collected_together() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        {
            let mut inner = scope.nested();
            let a = inner.alloc(None, Payload::Slots, 1);
            let b = inner.alloc(None, Payload::Slots, 1);
            let (a_value, b_value) = (inner.get(a), inner.get(b));
            inner.set_slot(a, 0, b_value);
            inner.set_slot(b, 0, a_value);
            // Tracing terminates: the mark bit is set before the object is queued.
            inner.collect();
            assert_eq!(inner.stats().live_objects, 2);
        }
        // Unreachable, but pointing at each other. Reference counting would keep both
        // for ever; a tracing collector frees them together.
        scope.collect();
        assert_eq!(scope.stats().live_objects, 0);
    }

    // T6
    #[test]
    fn swept_cells_are_reused() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        let first = {
            let mut inner = scope.nested();
            let dead = inner.alloc(None, Payload::Slots, 1);
            inner.get(dead).as_heap()
        };
        scope.collect();
        let fresh = scope.alloc(None, Payload::Slots, 1);
        assert_eq!(
            scope.get(fresh).as_heap(),
            first,
            "the swept cell came back"
        );
        assert_eq!(scope.stats().blocks, 1, "and no second block was taken");
    }

    // T7
    #[test]
    // Crossing a 1 MiB threshold takes tens of thousands of allocations, and every
    // unsafe path it touches is covered by a test above that Miri does run.
    #[cfg_attr(miri, ignore)]
    fn allocation_alone_triggers_collection() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        assert_eq!(scope.stats().collections, 0);

        // Twice the initial threshold of garbage, with no `collect` call anywhere.
        let objects = 2 * MIN_GC_BYTES / SIZE_CLASSES[0];
        for _ in 0..objects {
            let mut inner = scope.nested();
            inner.alloc(None, Payload::Slots, 2);
        }
        let stats = scope.stats();
        assert!(stats.collections > 0, "{stats:?}");
        assert!(
            stats.live_bytes < MIN_GC_BYTES,
            "garbage was reclaimed: {stats:?}"
        );
    }

    #[test]
    // Crossing a 1 MiB threshold takes tens of thousands of allocations, and every
    // unsafe path it touches is covered by a test above that Miri does run.
    #[cfg_attr(miri, ignore)]
    fn the_threshold_grows_with_the_live_set_rather_than_thrashing() {
        let mut heap = Heap::new();
        let mut scope = heap.scope();
        // A live set well past the floor: every object stays rooted.
        let objects = 4 * MIN_GC_BYTES / SIZE_CLASSES[0];
        for _ in 0..objects {
            scope.alloc(None, Payload::Slots, 2);
        }
        let stats = scope.stats();
        // With a fixed threshold this would collect once per `MIN_GC_BYTES` for ever:
        // the live set never shrinks, so every collection frees nothing and runs again.
        assert!(
            stats.collections < 8,
            "{} collections for {objects} live objects: {stats:?}",
            stats.collections
        );
    }

    // T9 — the issue's definition of done.
    #[test]
    fn ten_million_objects_with_a_forced_gc_every_thousand() {
        #[cfg(not(miri))]
        const BATCHES: usize = 10_000;
        #[cfg(not(miri))]
        const PER_BATCH: usize = 1_000;
        // Under Miri the shape of the loop is what is being checked — allocate a
        // batch, drop its scope, collect, reuse the cells — not the count.
        #[cfg(miri)]
        const BATCHES: usize = 4;
        #[cfg(miri)]
        const PER_BATCH: usize = 8;

        let mut heap = Heap::new();
        let mut scope = heap.scope();

        // A small tree that must be intact at the end: four children reachable only
        // through the keeper's slots, so all 10,000 collections have to trace them
        // rather than merely leave them alone.
        let keeper = scope.alloc(None, Payload::Slots, 4);
        for i in 0..4 {
            let mut inner = scope.nested();
            let child = inner.alloc(None, Payload::Slots, 1);
            let marker = Value::fixnum(i as i64).unwrap();
            inner.set_slot(child, 0, marker);
            let child_value = inner.get(child);
            inner.set_slot(keeper, i, child_value);
        }

        for _ in 0..BATCHES {
            {
                let mut inner = scope.nested();
                for _ in 0..PER_BATCH {
                    inner.alloc(None, Payload::Slots, 2);
                }
            }
            scope.collect();
        }

        let stats = scope.stats();
        assert_eq!(stats.collections, BATCHES as u64);
        // Without this the test's name is the only evidence that ten million objects
        // were allocated, and an optimiser that elided the loop would still pass.
        assert_eq!(
            stats.total_allocated,
            (BATCHES * PER_BATCH + 5) as u64,
            "the batches, the keeper, and its four children"
        );
        assert_eq!(
            stats.live_objects, 5,
            "the keeper and its four children: {stats:?}"
        );
        // Ten million objects through a handful of blocks is the claim that the free
        // lists are reused rather than the heap growing.
        assert!(stats.blocks <= 2, "{stats:?}");

        for i in 0..4 {
            let child = scope.slot(keeper, i);
            let mut inner = scope.nested();
            let handle = inner.root(child);
            assert_eq!(inner.slot(handle, 0), Value::fixnum(i as i64).unwrap());
        }
    }
}
