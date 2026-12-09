//! Kotlin-specific runtime hooks reached through fusevm's extension-op
//! dispatch.
//!
//! fusevm's ops are language-agnostic, so the Kotlin behaviors the universal
//! ops can't express are handled here — the value coercions below, the
//! frontend-owned object heap (`HeapObj`), and the in-flight exception a VM
//! with no unwind opcode cannot carry itself (see “Exception unwinding”):
//!
//! - **`KT_TO_STRING`** — Kotlin display form. fusevm's `Value::to_str` is
//!   Perl-flavored (`Bool` → `"1"`/`""`, whole `Double` → `"1"`); Kotlin needs
//!   `true`/`false` and `1.0`.
//! - **`KT_IDIV` / `KT_IMOD`** — truncating integer `/` and `%`. fusevm's native
//!   `Op::Div` is always-float, and Kotlin `Int` division truncates toward zero
//!   with an `ArithmeticException` on a zero divisor.
//!
//! Integer division by zero stores a message in `KT_ERROR` and halts the VM;
//! the runtime surfaces it as `kotlin: <reason>` on stderr (an uncaught
//! `ArithmeticException`).

use fusevm::{Frame, NumOp, VMResult, Value, VM};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::regex::{next_search, KRegex, Match};
use crate::unicode_jdk;

/// Coerce the top of stack to its Kotlin `toString()` form.
pub const KT_TO_STRING: u16 = 1;
/// Truncating integer division (`Int`/`Long` `/`).
pub const KT_IDIV: u16 = 2;
/// Remainder (`%`) with Kotlin sign rules (sign of the dividend).
pub const KT_IMOD: u16 = 3;
/// Per-statement debug line marker (`kotlin --dap` only). Stack-neutral: the
/// normal handler ignores it; the debug handler routes it to the DAP hook. Its
/// `line` rides in `chunk.lines` at the marker op's index.
pub const KT_DBG_LINE: u16 = 4;
/// Compile + register an inline `rust { ... }` FFI block. Pops the base64 block
/// body (a `Str`) and hands it to `fusevm::ffi::compile_and_register`.
pub const KT_FFI_COMPILE: u16 = 5;
/// Call an FFI-exported function by name. The `arg` payload is the argument
/// count; the stack holds the args (deepest first) with the function name (a
/// `Str`) on top. Dispatches through `fusevm::ffi::try_call` and pushes the
/// result.
pub const KT_FFI_CALL: u16 = 6;
/// Dispatch a Kotlin stdlib member/method on a receiver. The `arg` payload is
/// the argument count. Stack layout: `[recv, arg0 .. arg{n-1}, name]` with the
/// method/property name (a `Str`) on top. Pops all, computes the result, and
/// pushes it. Property reads (`"s".length`) dispatch with `n == 0`.
pub const KT_METHOD: u16 = 7;
/// `when`'s `is Type` runtime type check. Stack: `[value, typeName]`; pops both
/// and pushes a `Bool` — whether `value`'s runtime kind matches `typeName`.
pub const KT_IS: u16 = 8;
/// Coerce a `Char` (carried as its integer code unit) to its one-character
/// string form. Pops the code, pushes the `Str`.
pub const KT_CHR_STRING: u16 = 9;
/// Test the top of stack for Kotlin `null` (fusevm `Undef`). Pops the value,
/// pushes a `Bool`. Backs the `?.` / `?:` short-circuit checks.
pub const KT_ISNULL: u16 = 10;
/// Not-null assertion `!!`. Peeks the top of stack: leaves it unchanged when
/// non-null, or raises a `NullPointerException` (halting the VM) when it is
/// `null`.
pub const KT_NOTNULL: u16 = 11;
/// Construct a class instance. Stack: `[metaStr, v0 .. v{n-1}]` (`arg` = field
/// count `n`); `metaStr` is `"Name\x1f(d|c)\x1ffield0\x1f…"`. Pops all, allocates
/// an instance on the host heap, pushes its `Obj` handle.
pub const KT_NEW: u16 = 12;
/// Read a property off an instance. Stack: `[obj, nameStr]`; pushes the value.
pub const KT_GETFIELD: u16 = 13;
/// Write a property on an instance. Stack: `[obj, value, nameStr]`; pops all
/// three, mutates the field, pushes nothing (stack-neutral, statement position).
pub const KT_SETFIELD: u16 = 14;
/// Build a `List` from `arg` stack values `[v0 .. v{n-1}]`; pushes its handle.
pub const KT_LIST: u16 = 15;
/// Build a `Map` from `arg` `Pair` handles `[p0 .. p{n-1}]`; pushes its handle.
pub const KT_MAP: u16 = 16;
/// Build a `Set` from `arg` stack values `[v0 .. v{n-1}]`, keeping the first
/// occurrence of a repeat; pushes its handle.
pub const KT_SET: u16 = 36;
/// Build a `Pair` from `[first, second]`; pushes its handle.
pub const KT_PAIR: u16 = 17;
/// Indexed read `recv[index]`. Stack: `[recv, index]`; pushes the element/value.
pub const KT_INDEX_GET: u16 = 18;
/// Indexed write `recv[index] = value`. Stack: `[recv, index, value]`; pops all
/// three, pushes nothing (stack-neutral).
pub const KT_INDEX_SET: u16 = 19;
/// Allocate an empty (mutable) `List`; pushes its handle. Used as the
/// accumulator when the compiler inlines `.map`/`.filter`.
pub const KT_NEWLIST: u16 = 20;
/// Append to a `List`. Stack: `[list, value]`; pops both, pushes nothing.
pub const KT_LISTPUSH: u16 = 21;
/// Structural equality `a == b` over heap objects (and primitives). Stack:
/// `[a, b]`; pushes a `Bool`.
pub const KT_OBJEQ: u16 = 22;
/// Kotlin floating-point `/`: both operands coerced to `Double` and divided
/// under IEEE-754, so `x / 0.0` is a signed infinity and `0.0 / 0.0` is NaN.
///
/// Emitted when the operands are statically not both `Int`. fusevm's native
/// `Op::Div` cannot serve there — its shell/awk flavour has no infinities and
/// yields `Undef` for a zero divisor, which printed as `null`. `KT_IDIV` cannot
/// either: it branches on the *runtime* representation, so a `Double`-typed
/// value still holding an `Int` would take the integer path and truncate.
pub const KT_DDIV: u16 = 23;
/// Build a range value. Stack: `[start, end]`; the `arg` payload is the
/// [`RangeForm`] discriminant (`0` = `a..b`, `1` = `a until b`, `2` = `a downTo
/// b`). Pushes the range's handle.
pub const KT_RANGE: u16 = 24;
/// `range step n` — re-step a range into an `IntProgression`. Stack:
/// `[range, n]`; pushes a new handle. A non-positive `n` is an
/// `IllegalArgumentException`, as in Kotlin.
pub const KT_RANGE_STEP: u16 = 25;
/// `value in container`. Stack: `[value, container]`; pushes a `Bool`.
pub const KT_IN: u16 = 26;
/// Element count of an iterable (range / `List` / array), for the general
/// `for (v in iterable)` lowering. Stack: `[iterable]`; pushes an `Int`.
pub const KT_ITER_SIZE: u16 = 27;
/// Element `i` of an iterable, for the general `for` lowering. Stack:
/// `[iterable, i]`; pushes the element. `i` is always in range — the loop
/// bounds it with [`KT_ITER_SIZE`].
pub const KT_ITER_GET: u16 = 28;
/// Build an array from `arg` stack values `[v0 .. v{n-1}]`; pushes its handle.
/// The JVM element descriptor (which drives the `[I@…` / `[Ljava.lang.Integer;@…`
/// display form) is inferred from the values.
pub const KT_ARRAY: u16 = 29;
/// Allocate a zero-filled primitive array. Stack: `[n, descStr]` with the JVM
/// descriptor (`"[I"`, `"[D"`, `"[Z"`) on top; pushes its handle.
pub const KT_ARRAY_NEW: u16 = 30;
/// Dispatch a `kotlin.math` / `java.lang.Math` function. The `arg` payload is
/// the argument count. Stack: `[arg0 .. arg{n-1}, nameStr]` with the function
/// name on top; pushes the result.
pub const KT_MATH: u16 = 31;
/// Register a declared type's supertypes. Stack: `[nameStr, supersCsvStr]`;
/// pops both. The runtime consults the table for `is` checks on user classes,
/// `catch` matching of a user class extending a built-in throwable, and the
/// throwable display form. Emitted once per declared class, before `main`.
pub const KT_TYPE_REG: u16 = 32;
/// Build a subclass instance on top of its superclass instance. Stack:
/// `[baseObj, metaStr, v0 .. v{n-1}]` (`arg` = the subclass's OWN field count
/// `n`). The result carries the base's fields followed by the subclass's own,
/// under the subclass's runtime class tag.
pub const KT_EXTEND: u16 = 33;
/// The runtime class tag of a value: the declared name for a class instance /
/// `object` singleton, or the empty string for anything else. Stack: `[value]`;
/// pushes a `Str`. Backs the virtual method dispatch chain the compiler emits.
pub const KT_CLASSOF: u16 = 34;
/// Register a class's `toString()` override. Stack: `[tagStr, subNameIdx]`; the
/// index is the emitted `Owner#toString` subroutine's name-pool slot, which
/// [`KT_DISPLAY`] resolves with `Chunk::find_sub`. Emitted once per overriding
/// class, before `main`, and only in a program that declares one.
pub const KT_TOSTRING_REG: u16 = 35;
/// Register a class's `equals(Any?)` override. Stack: `[tagStr, subNameIdx]`,
/// exactly as [`KT_TOSTRING_REG`]. Consulted by [`equal_vm`], which is what
/// makes `==` — and every equality-based collection member — run the user body
/// instead of the built-in structural compare.
/// Register a class tag as an `enum` constant's. Stack: `[tagStr]`.
///
/// The parser lowers an `enum class` to an ordinary class plus one singleton per
/// constant, so almost nothing about it is special by the time it runs. Three
/// things still are, and all three need the tag: an enum's `toString()` is its
/// `name` (not `Class@hash`), it is `Comparable` by `ordinal`, and a constant
/// with a body is a SUBCLASS whose own tag has to answer the same way.
pub const KT_ENUM_REG: u16 = 37;
pub const KT_EQUALS_REG: u16 = 38;
/// Register a class's `hashCode()` override. Stack: `[tagStr, subNameIdx]`.
/// Consulted by `hash_vm`, so a `List`/`Set`/`Map` fold over an instance
/// picks up the user's answer the way the JVM's does.
pub const KT_HASH_REG: u16 = 39;
/// Build a `StringBuilder`. Stack: `[]`, `[initial]`, or `[capacity]` with
/// `arg` = the argument count; pushes the new builder's `Value::Obj` handle.
///
/// The two one-argument forms are told apart by the value: `StringBuilder(64)`
/// preallocates and starts EMPTY where `StringBuilder("64")` starts with that
/// text, which is the JVM's `(int)` / `(CharSequence)` overload split. Capacity
/// itself is unobservable here — nothing in Kotlin reads it back except
/// `capacity()`, whose exact growth policy is a JVM implementation detail — so
/// the int form just yields an empty builder.
pub const KT_BUILDER: u16 = 40;
/// Referential identity, `a === b`. Stack: `[a, b]`; pops both and pushes a
/// `Bool`. An extension op rather than a builtin because — unlike `==`, which
/// may re-enter the VM to run a user `equals` override — identity never calls
/// back into Kotlin: it is a handle comparison and nothing more.
pub const KT_IDENTITY: u16 = 41;

/// `KT_F32_ARITH`: one arithmetic operation performed at 32-bit `Float` width.
/// Stack `[lhs, rhs]`; the operator rides in the extension payload as one of
/// the [`f32_op`] codes.
///
/// Narrowing the `f64` result afterwards is NOT the same computation: a double
/// rounding can land a ulp away from the single one Kotlin performs.
/// `16777217.0f * 0.2f` is `3355443.2` in Kotlin and `3355443.4` if the product
/// is formed in `f64` and narrowed after. So a `Float` operation is done in
/// `f32` throughout, which is why it costs a host op rather than a native one —
/// the only Kotlin arithmetic in kotlinrs that does.
pub const KT_F32_ARITH: u16 = 42;

/// `KT_F32`: round the top of stack to 32-bit `Float` precision, leaving the
/// result in the `f64` every floating value is carried in. Backs `toFloat()`
/// and every widening of a `Double`-typed value into a `Float` position.
pub const KT_F32: u16 = 43;

/// `KT_BOX_F32`: box the `Float` on top of the stack, so that a value whose
/// 32-bit width the COMPILER knows keeps it in a position where only the value
/// can say.
///
/// A `Float` and a `Double` are the same `Value::Float` at run time and the
/// static type is what tells them apart, so a `Float` that outlives its static
/// type — put in a `List`, used as a `Map` value, passed to an `Any` parameter —
/// used to render through `Double`'s rules: `listOf(1.0f / 3.0f)` printed
/// `[0.3333333432674408]`. The box is a heap object carrying an `f32`, so the
/// width travels with the value, which is what the JVM's own boxing into
/// `java.lang.Float` does at exactly the same points.
///
/// It is a HEAP object and not a tagged handle the way [`CHAR_TAG`] is: a
/// `Char`'s payload is 16 bits and fits beside a 16-bit tag inside the `u32` a
/// `Value::Obj` carries, while an `f32`'s payload is the whole 32 bits and
/// leaves nothing for a tag.
pub const KT_BOX_F32: u16 = 45;

/// `KT_OBSERVE`: build the delegate `kotlin.properties.Delegates.observable` /
/// `vetoable` answers. Stack `[initial, handler]`; `arg` is `1` for the
/// vetoable form, whose handler returns whether to accept the write.
pub const KT_OBSERVE: u16 = 54;

/// `KT_REIFY`: bind (`arg == 0`, taking the type name off the stack) or unbind
/// (`arg == 1`) the type argument of the `reified` call being entered.
///
/// Kotlin's `reified` means the type argument is available AT RUN TIME inside
/// the body, which the JVM back end arranges by inlining the body at the call
/// site with the type substituted. This frontend reaches the same place without
/// an inliner, by passing the type: the call site binds the name here, the body
/// reads it through [`KT_REIFIED`], and the bind is undone when the call
/// returns. A stack rather than a slot, so a reified function may call another
/// one — or itself — without losing its own binding.
pub const KT_REIFY: u16 = 52;

/// `KT_REIFIED`: push the type name currently bound by [`KT_REIFY`], which is
/// what `T::class`, `x is T` and `x as T` inside a `reified` body read.
pub const KT_REIFIED: u16 = 53;

/// `KT_BOX_I64`: box the `Long` on top of the stack, for the reason
/// [`KT_BOX_F32`] boxes a `Float` — a width the COMPILER knows and the value
/// does not, entering a position that keeps no type.
///
/// `Int` and `Long` are one `Value::Int` at run time, so a `Long` that outlived
/// its static type was indistinguishable from an `Int`: `m[1] = "int"` then
/// `m[1L] = "long"` was ONE entry where the JVM has two, `listOf<Any>(1, 1L)
/// .distinct()` collapsed to one element, and `(1 as Any) == (1L as Any)` was
/// true where `Integer.equals(Long)` is false.
///
/// Only the ERASED positions box, which is why this does not cost the integer
/// path anything: `listOf(1, 2, 3)` holds `Int`s and boxes nothing, and every
/// native `Op::Add` still sees a `Value::Int`. What boxes is a `Long` put into a
/// container, a `Map` key, an `Any` binding, a parameter or return that is not
/// declared `Long`, or a lambda's result — the same list [`KT_BOX_F32`] has.
pub const KT_BOX_I64: u16 = 51;

/// `KT_BOX_NARROW`: box the `Byte` (`arg == 8`) or `Short` (`arg == 16`) on
/// top of the stack, for the reason [`KT_BOX_I64`] boxes a `Long`: all three
/// share `Value::Int` with `Int`, and on the JVM each boxes to its own class —
/// `java.lang.Byte` equals no `Integer`, so `(listOf(1) as List<Any>)[0] is
/// Byte` is false and `listOf<Any>(1.toByte(), 1).distinct()` keeps both.
/// The same erased positions box; arithmetic on a box reads its value and
/// answers an `Int`, as Kotlin's promotion does.
pub const KT_BOX_NARROW: u16 = 55;

/// `KT_YIELD`: suspend the running `sequence { … }` block, handing its argument
/// to whoever is pulling from it. Stack `[value]`; leaves the `Unit` the call
/// evaluates to.
///
/// This is a REAL suspension and not a collected value: the block stops where it
/// stands, its frames and operand stack are lifted off the VM and parked on the
/// coroutine, and the next pull puts them back and continues from the op after
/// this one. That is what makes `sequence { var i = 0; while (true) yield(i++) }
/// .take(5)` terminate — an implementation that ran the block to completion and
/// wrapped the results would be right for a finite builder and hang on the
/// infinite one laziness exists for.
pub const KT_YIELD: u16 = 48;

/// `KT_DELEG_GET` / `KT_DELEG_SET`: read and write a delegate this frontend
/// supplies rather than one a user class declares — currently the
/// `Delegates.observable`/`vetoable` pair. Stack `[delegate, thisRef, property]`
/// and `[delegate, thisRef, property, value]`, the `getValue`/`setValue` operands.
///
/// BUILTINS and not extension ops, for the reason [`KT_ITER_SRC`] gives: the
/// write runs the user's handler through a nested `vm.run()`, and an extension
/// op takes the extension handler out of the VM for the duration of the call.
pub const KT_DELEG_GET: u16 = 138;
/// See [`KT_DELEG_GET`].
pub const KT_DELEG_SET: u16 = 139;

/// `KT_ITER_SRC`: normalize the value a `for (v in …)` header evaluated to into
/// something the loop can index. Stack `[value]`; leaves it unchanged except
/// for a lazy `Sequence`, which is pulled into a `List`, and an `Iterator`, whose
/// REMAINING elements are pulled into one and which is left exhausted.
///
/// `for`-in walks a length and an index, and a `Sequence` has neither: it is a
/// pull, and its length is not known until it ends. Pulling it here — once, at
/// the loop's head, where the header expression is evaluated exactly once
/// anyway — is what lets the ordinary lowering iterate one. An endless sequence
/// hits the pipeline's own `GEN_PULL_CAP` diagnostic rather than looping
/// forever, which is what an endless `for` over one does on the reference.
///
/// A BUILTIN and not an `Op::Extended`, for the reason the note above the
/// builtin ids gives: `Op::Extended` takes the extension handler out of the VM
/// for the duration of the call, so a nested `vm.run()` started from one finds
/// no handler — and `KT_YIELD`, which the pull below has to reach, is an
/// extension op. Pulling a `sequence { … }` from an extension op answered an
/// empty list, silently.
pub const KT_ITER_SRC: u16 = 137;
/// `KT_ITER_SRC_LAZY`: [`KT_ITER_SRC`] for a loop whose header the compiler
/// could not prove indexable. A lazy source — a pipeline, an `iterator { … }`
/// cursor — is NOT pulled at the head: it becomes an iterator the loop pulls
/// once per pass with [`KT_ITER_PULL`], so the source's side effects
/// interleave with the body's. Every other value is [`KT_ITER_SRC`]'s.
pub const KT_ITER_SRC_LAZY: u16 = 151;
/// `KT_ITER_PULL`: [`KT_ITER_GET`] for the loop [`KT_ITER_SRC_LAZY`] set up.
/// Stack `[iterable, i]`; pushes element `i`, or for a lazy iterator its next
/// element — and the end marker [`KT_ITER_END`] tests for once it is dry. A
/// builtin because the pull runs the pipeline's lambdas and the block's
/// coroutine.
pub const KT_ITER_PULL: u16 = 152;
/// `KT_ITER_END`: whether the value on top is the end marker
/// [`KT_ITER_PULL`] answers for an exhausted lazy source. Stack `[value]`;
/// pushes a `Bool`.
pub const KT_ITER_END: u16 = 153;
/// `KT_OBJ_INIT_ENTER`: an `object`'s first-use initializer is about to run.
/// Stack `[nameStr]`; pushes whether to run it. An object whose initializer
/// already failed is not run again: the access raises
/// `NoClassDefFoundError: Could not initialize class …` instead, as the JVM's
/// erroneous-class state does.
pub const KT_OBJ_INIT_ENTER: u16 = 154;
/// `KT_OBJ_INIT_EXIT`: the initializer returned. Stack `[instance, nameStr]`;
/// leaves the instance and pushes whether it FAILED. An `Exception` in flight
/// is wrapped in an
/// `ExceptionInInitializerError` whose cause it is, and the object recorded
/// as failed; an `Error` propagates as it is.
pub const KT_OBJ_INIT_EXIT: u16 = 155;
/// `KT_ITER_MORE`: the loop test of a `for` over a collection. Stack
/// `[iterable, i, n0, m0]`, `n0` the size and `m0` the modification count
/// (`mod_count`) at the loop's head; pushes whether to run another pass. It is the JDK iterator's protocol over a size check: a
/// collection whose size the body changed ends the loop if the cursor now
/// sits at its end (`hasNext` is `cursor != size`) and otherwise raises
/// `ConcurrentModificationException`, which is what `next()`'s modification
/// check raises there.
pub const KT_ITER_MORE: u16 = 156;
/// `KT_DEPTH_GUARD`: the entry op of a function that can recurse. Past
/// [`MAX_CALL_DEPTH`] frames it raises `java.lang.StackOverflowError` — the
/// JVM's answer to unbounded recursion — and every frame entered while that
/// error unwinds returns at once instead of recursing again, by resuming at
/// the `LoadUndef; ReturnValue` stub the compiler places just before the
/// entry. Stack-neutral; one dispatched op on the ordinary path.
pub const KT_DEPTH_GUARD: u16 = 157;
/// `KT_MODCOUNT`: a collection's modification count — see `mod_count`.
/// Stack `[collection]`; pushes an `Int`.
pub const KT_MODCOUNT: u16 = 159;
/// `KT_UNSIGNED`: box an unsigned value. Stack `[value, typeName]`; the value
/// (an integer literal's bits, or any number) is converted to the named
/// `UByte`/`UShort`/`UInt`/`ULong` as `toUInt()` and its siblings convert.
pub const KT_UNSIGNED: u16 = 160;

/// How many VM frames a call chain may hold before `StackOverflowError`.
///
/// The JVM overflows a one-`Int`-parameter recursion near 45 000 frames
/// (measured on JRE 21.0.12.1), so this is far past any depth a program that
/// completes on the reference reaches: no finite recursion it finishes is
/// cut short here. What it bounds is the UNBOUNDED one, which used to grow
/// the frame stack until the process was killed. A million frames is about
/// 300 MB and 1.5 s in a debug build.
pub const MAX_CALL_DEPTH: usize = 1_000_000;

/// `KT_UNIT`: push `kotlin.Unit` — see `unit_value`. Stack `[]`.
pub const KT_UNIT: u16 = 158;

/// `KT_SEQ_NEW`: build the lazy `Sequence` a `sequence { … }` block denotes.
/// Stack `[blockClosure]`; pushes a `Gen` whose source is a fresh coroutine.
pub const KT_SEQ_NEW: u16 = 49;

/// `KT_COMPARE_REG`: publish a class's `compareTo` override, so the ordering
/// members can run it. Stack `[tagStr, subNameIdx]`, like [`KT_EQUALS_REG`].
///
/// `<` on a declaring class already resolves statically, but SORTING does not:
/// `listOf(Op(3), Op(1)).sorted()` reaches the runtime with two handles and no
/// static type at all, and without the registry it ordered them by heap slot.
pub const KT_COMPARE_REG: u16 = 47;

/// `KT_CLASS_REF`: the class object of the value below a static-type HINT.
/// Stack `[value, hintStr]`. Bit 0 of `arg` picks Kotlin's `::class` (a
/// `KClass`) from `javaClass` (a `java.lang.Class`); bit 1 says the hint came
/// from a `reified` binding, whose java class is the BOXED one.
///
/// The hint is the receiver's static type name, or the empty string where the
/// frontend could not name it, and it is what separates `1.javaClass` — `int`,
/// the PRIMITIVE class — from `val x: Any = 1; x.javaClass`, which is
/// `java.lang.Integer`. Only the compiler knows which was written; the runtime
/// value is the same `Value::Int` either way.
pub const KT_CLASS_REF: u16 = 46;

/// `KT_F32_STR`: `Float.toString` of the top of stack.
///
/// A separate op from [`KT_TO_STRING`] because the two disagree on the same
/// bits: `Float.toString` prints the shortest decimal that round-trips through
/// 32 bits and `Double.toString` the shortest through 64, so one `f64` holding
/// `1.0f / 3.0f` renders `0.33333334` here and `0.3333333432674408` there.
pub const KT_F32_STR: u16 = 44;

/// The [`KT_F32_ARITH`] operator codes, shared with the compiler. They ride in
/// the extension op's payload, which the handler receives as a `u8`.
pub mod f32_op {
    pub const ADD: u8 = 0;
    pub const SUB: u8 = 1;
    pub const MUL: u8 = 2;
    pub const DIV: u8 = 3;
    pub const REM: u8 = 4;
}

// ── Builtin ids (`Op::CallBuiltin`) ─────────────────────────────────────────
//
// These are a SEPARATE dispatch namespace from the `Op::Extended` ids above:
// `Op::CallBuiltin` routes through the VM's `builtin_table` (a stable `fn`
// table), which — unlike `Op::Extended`'s take/restore of the single extension
// handler — stays live across a *re-entrant* `vm.run()`. That re-entrancy is
// exactly what invoking a first-class lambda needs (run the lambda's body chunk
// while the enclosing run is paused), and it keeps every `KT_*` extension op
// usable *inside* a lambda body. Numeric overlap with the `KT_*` ids above is
// harmless — the two tables never share a lookup.

/// Build a closure value. Stack: `[cap0 .. cap{k-1}, name_idx, params, ncap]`
/// (top is `ncap`); the three trailing ints are the body's name-pool index, the
/// parameter count, and the capture count. Registers a heap closure carrying the
/// captured upvalue values (by value) and returns its `Value::Obj` handle.
pub const KT_MAKE_CLOSURE: u16 = 100;
/// Invoke a closure `f(args)`. Stack: `[closure, arg0 .. arg{n-1}]` with `argc`
/// = `n`. Runs the closure body through a nested `vm.run()` and pushes its
/// result; faults when the value is not a closure.
pub const KT_CLOSURE_CALL: u16 = 101;
/// Dispatch a higher-order collection method that takes a lambda value. Stack:
/// `[recv, extra0 .. extra{m-1}, closure, nameStr]` with the method name (a
/// `Str`) on top and `argc` = `m` (the count of non-closure leading args, e.g.
/// `fold`'s initial value). Iterates `recv`, invoking `closure` per element, and
/// pushes the method's result.
pub const KT_COLL_HOF: u16 = 102;
/// Dispatch an `it`-form scope function (`let`/`also`/`takeIf`) on any receiver.
/// Stack: `[recv, closure, nameStr]` with the name (a `Str`) on top. Invokes the
/// lambda with the receiver bound to `it` and pushes the scope function's result.
pub const KT_SCOPE_FN: u16 = 103;

/// Builtin id for `IntArray(n) { … }` / `Array(n) { … }` — the lambda-initializer
/// array constructors. Stack: `[n, descStr, closure]` with the closure on top;
/// the closure is invoked once per index and its result becomes that element.
pub const KT_ARRAY_INIT: u16 = 104;

/// Builtin id for `println(x)` (`argc` = 0 or 1). Only emitted in a program that
/// uses exceptions: unlike fusevm's native `Op::PrintLn`, it is *suppressed*
/// while an exception is unwinding, so nothing is printed between a `throw` and
/// its handler. An exception-free program keeps the native op.
pub const KT_PRINTLN: u16 = 105;
/// Builtin id for `print(x)` — see [`KT_PRINTLN`].
pub const KT_PRINT: u16 = 106;

/// Builtin id for the Kotlin display form of a value in a program that declares
/// a `toString()` override. Stack: `[value]`; pushes a `Str`.
///
/// It is a *builtin* rather than an [`Op::Extended`] because rendering an
/// instance means running the user's `toString()` body through a nested
/// `vm.run()`, and only the builtin table stays live across that re-entry. It
/// recurses through `List`/`Map`/`Pair` so an override is honoured for an
/// element too (`println(listOf(shape))`), which the VM-less
/// [`KT_TO_STRING`] cannot do. A program with no override never emits it and
/// keeps the single extension op it had.
///
/// [`Op::Extended`]: fusevm::Op::Extended
pub const KT_DISPLAY: u16 = 107;
/// Builtin id for `joinToString(sep)` in a program that declares a `toString()`
/// override — the [`KT_DISPLAY`] element rendering with a separator. Stack:
/// `[recv]` or `[recv, sep]` (`argc` distinguishes).
pub const KT_JOIN: u16 = 108;
/// The re-entrant twins of the `KT_METHOD` / `KT_SET` / `KT_IN` /
/// `KT_INDEX_GET` / `KT_INDEX_SET` extension ops.
///
/// Each reaches container equality, and container equality can run a user
/// `equals`/`hashCode` through a nested `vm.run()`. fusevm dispatches
/// `Op::Extended` by *taking* the handler out of the VM for the duration of the
/// call, so a nested run finds none and every extension op it executes silently
/// does nothing — the member body would read its receiver's fields as `Undef`.
/// The `builtin_table` is indexed in place and survives re-entry, so these live
/// there instead. `KT_INDEX_SET_VM` is a statement and answers `Undef`, which
/// its emission site pops.
pub const KT_METHOD_VM: u16 = 125;
pub const KT_SET_VM: u16 = 126;
pub const KT_IN_VM: u16 = 127;
pub const KT_INDEX_GET_VM: u16 = 128;
pub const KT_INDEX_SET_VM: u16 = 129;
pub const KT_MAP_VM: u16 = 130;

/// A Kotlin operator CONVENTION applied to a heap receiver. Stack:
/// `[lhs, rhs, nameStr]`, where `nameStr` is `plus`/`minus` (or the
/// `plusAssign`/`minusAssign` in-place forms).
///
/// Kotlin's operators are not instructions. `a + b` *means* `a.plus(b)`,
/// resolved against the left operand's type, so a `List`/`Set`/`Map` receiver
/// answers with a collection. Emitting `Op::Add` for one instead coerces the
/// object HANDLE to a number: that is what made `listOf(1, 2, 3) - 2` evaluate
/// to `-2.0`, a silent wrong answer of the worst kind, since a collection
/// operation came back as arithmetic. The `operator_apply` routine below holds
/// the per-receiver semantics.
///
/// A builtin rather than an `Op::Extended` for the same reason as its
/// neighbours above: element equality can run a user `equals`/`hashCode`
/// through a nested `vm.run()`, which an extension handler cannot host.
pub const KT_OPER_VM: u16 = 131;

/// The `kotlin` preconditions — `require`, `requireNotNull`, `check`,
/// `checkNotNull`, `error`, and `TODO`. Stack: `[subject?, message?, nameStr]`
/// with `argc` = how many of the two leading slots are present; the name on top
/// picks which contract applies.
///
/// One id for all six because they differ only in which throwable they raise
/// and what its default message says. A builtin rather than an `Op::Extended`
/// because the optional message is a LAMBDA — `require(ok) { expensive() }`
/// must not evaluate `expensive()` when the condition holds — and invoking one
/// needs the re-entrant builtin table.
pub const KT_PRECOND: u16 = 132;
/// Build or extend a `Comparator`. Stack: `[base?, sel0 .. sel{n-1}, nameStr]`
/// with `arg` = the selector count `n`; `nameStr` is one of `compareBy`,
/// `compareByDescending`, `thenBy`, `thenByDescending`, and the two `then…`
/// forms pop a base comparator beneath the selectors. Pushes the comparator.
///
/// A builtin rather than an `Op::Extended` because the comparator's selectors
/// are closures that `sortedWith` later invokes re-entrantly.
pub const KT_COMPARATOR: u16 = 133;
/// Build a lazy sequence. Stack: `[seed, step]`; pops both and pushes the
/// `HeapObj::Gen` handle. `step` is a one-parameter closure answering the next
/// element or Kotlin `null` to end the sequence.
pub const KT_GENSEQ: u16 = 134;
/// Build a READ-ONLY `List` literal — `listOf(…)` / `emptyList()`. Stack: `n`
/// elements; pushes the handle. Identical to [`KT_LIST`] except that it records
/// the receiver's implementation class, which its out-of-range diagnostic then
/// names; see the `ListImpl` table in this module.
pub const KT_LIST_RO: u16 = 135;
/// Record an already-built `List`'s implementation class. Stack: `[list, tag]`,
/// `tag` on top; pushes the list back.
///
/// [`KT_LIST_RO`] can only tag a list it BUILDS from stack elements, and the two
/// callers here produce theirs some other way: `buildList { … }` desugars to
/// `mutableListOf().apply { … }`, and the one-argument `listOfNotNull(x)`
/// overload to `listOf(x).filterNotNull()`. Both hand back a fresh, untagged
/// handle, so the class their out-of-range diagnostic should name is lost
/// unless it is applied afterwards.
pub const KT_LIST_TAG: u16 = 136;

/// Kotlin `==` over heap objects. Stack: `[a, b]`; pushes a `Bool`.
///
/// A **builtin**, not an `Op::Extended`, for one reason: a user `equals` body
/// runs through a nested `vm.run()`, and fusevm's extension dispatch *takes*
/// the handler out of the VM for the duration of a call — so every
/// `Op::Extended` the nested run executes would find no handler and silently do
/// nothing. The `builtin_table` survives re-entry, which is the same reason
/// [`KT_DISPLAY`] is a builtin. See [`equal_vm`].
pub const KT_OBJEQ_VM: u16 = 109;

/// Kotlin `a.compareTo(b)` for an ordering operator whose operands' static
/// types pick no native compare — a generic `T : Comparable<T>`, a user
/// `Comparable` reached through `Any`. Stack: `[a, b]`; pushes the sign of the
/// comparison as an `Int` (-1, 0, 1). A builtin for [`KT_OBJEQ_VM`]'s reason:
/// a user `compareTo` runs re-entrantly. See `compare_vm`.
pub const KT_COMPARE_VM: u16 = 140;

/// `maxOf`/`minOf` over arguments that are not all statically numeric.
/// Stack: `[arg0 .. argN-1, wantMax]`, `argc = N + 1`; pushes the chosen
/// ARGUMENT. All-numeric values at run time take the numeric overloads
/// (`java.lang.Math.max`'s NaN and signed-zero rules); anything else is the
/// `Comparable<T>` overload, `if (a >= b) a else b` in the stdlib, so the
/// earlier argument wins a tie. A builtin because a user `compareTo`
/// re-enters the VM.
pub const KT_EXTREMUM_VM: u16 = 141;

// ── Exception builtins (`try` / `catch` / `finally` / `throw`) ──────────────
//
// See the “Exception unwinding” section below for the protocol these implement.

/// Builtin id for constructing a throwable (`RuntimeException("boom")`). Stack:
/// `[fqnStr, message]` with the message on top (`Undef` for the no-arg form).
///
/// `argc` selects the form: 0 is `(message)`, 1 is `(message, cause)` with the
/// cause on top, and 2 is the one-argument call whose argument the compiler
/// could not type — a throwable there is the `(cause)` constructor, whose message
/// is the cause's `toString()`, and anything else is the message.
pub const KT_EXC_NEW: u16 = 110;

/// Record the cause a throwable SUBCLASS passed its built-in supertype
/// (`class AppEx(m: String, c: Throwable?) : Exception(m, c)`). Stack:
/// `[exc, cause]`; pushes `exc`. A cause that is not a throwable (the
/// `Exception(message)` form reaching here) records nothing.
pub const KT_EXC_CAUSE_SET: u16 = 142;
/// `lateinit var` support. `arg` 0 pushes the unset marker a `lateinit`
/// property starts out holding; `arg` 1 pops `[obj, nameStr]` and pushes
/// whether that property has been written — `this::name.isInitialized`. `arg` 2
/// pops `[value, nameStr]` and pushes the value back, raising on the marker —
/// the check a construction-time read of the property's slot makes, and a read
/// of a `lateinit` local or top-level property. `arg` 3 pops a value and pushes
/// whether it is NOT the marker — `::top.isInitialized` on a top-level one,
/// whose global the compiler has already loaded. Every
/// property READ ([`KT_GETFIELD`] and the dynamic fallback) raises
/// `UninitializedPropertyAccessException` on the marker, so it never escapes
/// into a program value.
pub const KT_LATEINIT: u16 = 143;
/// `kotlin.random.Random`. `arg` 0 pops a seed and pushes `Random(seed)`, the
/// stdlib's `XorWowRandom`; `arg` 1 pushes `Random.Default`.
pub const KT_RANDOM: u16 = 144;
/// Builtin id for a NON-LOCAL `return` out of a lambda. Stack: `[value,
/// target]`, `target` the sub name of the function the `return` leaves. Parks
/// the value and raises the marker the unwind checks carry out of the lambda
/// and every frame in between, as they carry an exception.
pub const KT_NLR_RAISE: u16 = 145;
/// Builtin id for the test a function containing such a `return` makes at its
/// own frame boundary. Stack: `[target]`; pushes whether the in-flight marker
/// is a non-local return aimed at `target`. Consumes nothing.
pub const KT_NLR_MATCH: u16 = 146;
/// Builtin id that ends a non-local return [`KT_NLR_MATCH`] claimed: clears
/// the in-flight marker and pushes the parked value, which the function then
/// returns.
pub const KT_NLR_TAKE: u16 = 147;
/// Extension op publishing one class's arithmetic operator convention
/// (`plus`/`minus`/`times`/`div`/`rem`). Stack: `[tagStr, nameStr,
/// subNameIdx]`. Consulted by [`KT_OPER_VM`] when an operand reached the
/// operator with no static type: `xs.fold(P(0)) { a, b -> a + b }`.
pub const KT_OPER_REG: u16 = 148;
/// `a < b` / `a > b` / `a <= b` / `a >= b` with a `String` operand — Kotlin's
/// `String.compareTo`, which orders by UTF-16 CODE UNIT. The native string ops
/// order a Rust `str` by UTF-8 byte, and the two disagree exactly where a
/// character in `U+E000..=U+FFFF` meets a supplementary one: `"\u{ffff}" <
/// "😀"` is `false` in Kotlin (`0xFFFF` against the high surrogate `0xD83D`)
/// and `true` by bytes. Stack: `[a, b]`; the payload picks the operator
/// (0 `<`, 1 `>`, 2 `<=`, 3 `>=`); pushes a `Bool`.
pub const KT_STR_ORDER: u16 = 149;
/// Builtin id for the `java.lang.System` statics and `kotlin.system.exitProcess`.
/// Stack: `[arg0 .. argN, nameStr]` with the member name on top; pushes the
/// result (`Undef` for a `Unit` member). `exit` flushes both streams and ends the
/// process with the given status, as the JVM does: no `finally` block runs.
pub const KT_SYSTEM: u16 = 150;
/// Builtin id for `throw e`: pops the throwable and makes it the in-flight
/// exception. Returns `Undef` (a `throw` expression's value is never observed).
pub const KT_EXC_THROW: u16 = 111;
/// Builtin id for the unwind check the compiler emits after each statement:
/// takes nothing and pushes a `Bool` — `true` while an exception is in flight.
pub const KT_EXC_PENDING: u16 = 112;
/// Builtin id for a `catch` type test. Pops the caught type's simple name and
/// pushes whether the in-flight exception is an instance of it (walking the JVM
/// throwable hierarchy). Does not consume the exception.
pub const KT_EXC_MATCH: u16 = 113;
/// Builtin id for consuming the in-flight exception once an arm matched: pushes
/// it and clears the in-flight slot so the handler body runs normally.
pub const KT_EXC_TAKE: u16 = 114;
/// Builtin id for the value-stack depth at `try` entry (pushes an `Int`).
pub const KT_EXC_DEPTH: u16 = 115;
/// Builtin id for truncating the value stack back to a depth recorded by
/// [`KT_EXC_DEPTH`]. Stack: `[depth]`. Discards whatever operands the statement
/// the exception abandoned had already pushed.
pub const KT_EXC_CUT: u16 = 116;
/// Builtin id for parking the in-flight exception across a `finally` body, so
/// the finalizer's own statements are not immediately unwound.
pub const KT_EXC_STASH: u16 = 117;
/// Builtin id for restoring the exception parked by [`KT_EXC_STASH`]. An
/// exception raised *by* the finalizer wins over the parked one — the JVM rule.
pub const KT_EXC_UNSTASH: u16 = 118;
/// Builtin id for reporting an exception no handler claimed: formats the JVM's
/// `Exception in thread "main" …` line and halts, so the process exits non-zero.
pub const KT_EXC_ABORT: u16 = 119;

/// `KT_AS`: the runtime half of `x as T` / `x as? T`. Stack (top-down):
/// `typeName, value`; `arg == 1` for the safe (`as?`) form.
///
/// The value itself is never converted — a cast does not change a
/// representation in Kotlin either — so all this does is check the type and
/// decide what a mismatch means: `ClassCastException` for `as`, null for `as?`.
/// The cast's real work is static, in the type the compiler gives the result.
pub const KT_AS: u16 = 120;

/// `KT_LAZY_NEW`: wrap a thunk closure in an unforced `by lazy` cell.
pub const KT_LAZY_NEW: u16 = 121;

/// `KT_RUN_CATCHING`: run a block and capture its outcome as a `Result`.
///
/// Stack: `closure`. The block's own frame already unwinds a raise back to
/// here — the pending slot is how this frontend carries an exception — so all
/// this does is read that slot, clear it, and package either outcome.
pub const KT_RUN_CATCHING: u16 = 123;

/// `KT_RESULT_HOF`: the lambda-taking `Result` members. Stack (top-down):
/// `nameStr, closure, result`.
pub const KT_RESULT_HOF: u16 = 124;

/// `KT_LAZY_GET`: read a `by lazy` cell, running its thunk the first time.
///
/// A BUILTIN rather than an extension op because forcing runs user code, and
/// only a builtin can re-enter the VM. A value that is not a cell passes
/// straight through, so the op is safe to emit on any read of a property the
/// compiler believes is lazy.
pub const KT_LAZY_GET: u16 = 122;

thread_local! {
    /// Set by a runtime fault (e.g. integer divide-by-zero) so the CLI can
    /// report it as an uncaught exception after `VM::run` returns.
    static KT_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };

    /// The host-side object heap. `Value::Obj(u32)` handles index into this
    /// `Vec`; the frontend owns the pointed-to object, fusevm only carries the
    /// handle. This is the same architecture the mature fusevm frontends use for
    /// their class/collection model. Reset per VM install so runs don't share
    /// object identity.
    static HEAP: RefCell<Vec<HeapObj>> = const { RefCell::new(Vec::new()) };

    /// Declared type name → its supertypes, nearest first, as published by
    /// [`KT_TYPE_REG`] before `main` runs. The flat instance record cannot carry
    /// a hierarchy, and three things need one: `is` on a user class, `catch` on a
    /// user class extending a built-in throwable, and the `Class: message`
    /// display form such a class inherits.
    static TYPES: RefCell<std::collections::HashMap<String, Vec<String>>> =
        RefCell::new(std::collections::HashMap::new());

    /// Throwable handle → its `cause`, for the throwables constructed with one.
    /// A side table rather than a field of [`HeapObj::Exc`] because a subclass
    /// instance carries its cause too, and every other throwable has none.
    static CAUSES: RefCell<std::collections::HashMap<u32, Value>> =
        RefCell::new(std::collections::HashMap::new());

    /// Class tag → the name-pool index of its `toString()` subroutine, as
    /// published by [`KT_TOSTRING_REG`]. Consulted by [`KT_DISPLAY`].
    static TOSTRING_SUBS: RefCell<std::collections::HashMap<String, u16>> =
        RefCell::new(std::collections::HashMap::new());

    /// Class tag → the name-pool index of its `equals(Any?)` subroutine, as
    /// published by [`KT_EQUALS_REG`]. Consulted by [`equal_vm`].
    static EQUALS_SUBS: RefCell<std::collections::HashMap<String, u16>> =
        RefCell::new(std::collections::HashMap::new());

    /// Class tag → the name-pool index of its `hashCode()` subroutine, as
    /// published by [`KT_HASH_REG`]. Consulted by [`hash_vm`].
    /// Class tag → the subroutine index of that class's `compareTo` override,
    /// published by [`KT_COMPARE_REG`]. Consulted by [`compare_vm`].
    static COMPARE_SUBS: RefCell<std::collections::HashMap<String, u16>> =
        RefCell::new(std::collections::HashMap::new());

    static HASHCODE_SUBS: RefCell<std::collections::HashMap<String, u16>> =
        RefCell::new(std::collections::HashMap::new());

    /// `(class tag, operator name)` → the subroutine index of that class's
    /// operator, as published by [`KT_OPER_REG`].
    static OPER_SUBS: RefCell<std::collections::HashMap<(String, String), u16>> =
        RefCell::new(std::collections::HashMap::new());

    /// Class tag → one character per OWN property, `'l'` where that property is
    /// declared `Long` and `'.'` otherwise, as published in the `KT_NEW` /
    /// `KT_EXTEND` metadata string. It exists for one job: a `data class`'s
    /// generated `hashCode` folds `Long` fields with a different formula than
    /// `Int` ones, and every Kotlin integer is the same `i64` at run time (see
    /// [`int_hash`]). The compiler knows the declared type, so it says so.
    /// The class tags that are `enum` constants', as published by
    /// [`KT_ENUM_REG`]. See that op for what still depends on knowing.
    static ENUM_CLASSES: RefCell<std::collections::HashSet<String>> =
        RefCell::new(std::collections::HashSet::new());

    static LONG_FIELDS: RefCell<std::collections::HashMap<String, String>> =
        RefCell::new(std::collections::HashMap::new());

    /// Heap handle → the iteration discipline of that `Map`/`Set`, for the
    /// collections that do NOT iterate in insertion order. See [`CollOrder`].
    ///
    /// A side table rather than a field on the heap variants: `HeapObj::Map`
    /// and `HeapObj::Set` are matched at ~70 sites that all want the entries
    /// and nothing else, and iteration order is a property of the collection's
    /// IDENTITY, not of its contents.
    static COLL_ORDER: RefCell<std::collections::HashMap<u32, CollOrder>> =
        RefCell::new(std::collections::HashMap::new());

    /// The `Comparator` a sorted `Set`/`Map` was built with —
    /// `sortedSetOf(cmp, …)`, `sortedMapOf(cmp, …)`, `TreeSet(cmp)`,
    /// `TreeMap(cmp)`. It decides both the order and which elements are the
    /// SAME one: a `TreeSet` treats two elements its comparator calls equal as
    /// one, whatever their `equals` says. A sorted collection with no entry
    /// orders naturally.
    static COLL_CMP: RefCell<std::collections::HashMap<u32, Value>> =
        RefCell::new(std::collections::HashMap::new());

    /// A `MatchResult.groups` list → the `Regex` it came from, whose group
    /// NAMES `groups["name"]` resolves through. The list is an ordinary one
    /// for every other reader.
    static MATCH_GROUPS: RefCell<std::collections::HashMap<u32, Rc<KRegex>>> =
        RefCell::new(std::collections::HashMap::new());

    /// The handles built by a READ-ONLY `Set`/`Map` literal — see
    /// [`COLL_LITERAL`]. What a list records in [`LIST_IMPL`], for the two
    /// collections that have no such tag of their own.
    static COLL_LITERAL_TAG: RefCell<std::collections::HashSet<u32>> =
        RefCell::new(std::collections::HashSet::new());

    /// The handles from [`COLL_ORDER`] whose stored sequence a mutation has
    /// left OUT of that order. See [`mark_unordered`].
    static COLL_UNORDERED: RefCell<std::collections::HashSet<u32>> =
        RefCell::new(std::collections::HashSet::new());

    /// Heap handle → which JVM `List` implementation that handle stands for,
    /// for the two that are not `java.util.ArrayList`. See [`ListImpl`].
    ///
    /// A side table for the same reason [`COLL_ORDER`] is one: `HeapObj::List`
    /// is matched at ~80 sites that want the elements and nothing else, and
    /// which class produced the list is a property of its IDENTITY.
    static LIST_IMPL: RefCell<std::collections::HashMap<u32, ListImpl>> =
        RefCell::new(std::collections::HashMap::new());
}

/// Which JVM class backs a Kotlin `List`, to the extent a program can observe
/// it — which is exactly one place: the message an out-of-range index raises.
///
/// Kotlin's `List` is an interface over at least four implementations, and each
/// one words the fault differently. Measured on JDK 21.0.12:
///
/// | receiver | class | fault |
/// | --- | --- | --- |
/// | `listOf()`, `emptyList()` | `kotlin.collections.EmptyList` | `IndexOutOfBoundsException: Empty list doesn't contain element at index 9.` |
/// | `listOf(1)` | `java.util.Collections$SingletonList` | `IndexOutOfBoundsException: Index: 9, Size: 1` |
/// | `listOf(1, 2)` | `java.util.Arrays$ArrayList` | `ArrayIndexOutOfBoundsException: Index 9 out of bounds for length 2` |
/// | `mutableListOf(1, 2)`, `map`, `filter`, `subList` | `java.util.ArrayList` | `IndexOutOfBoundsException: Index 9 out of bounds for length 2` |
///
/// So the SIZE decides as much as the constructor does, and it decides it twice
/// over: a read-only list of 0 or 1 elements is never the class its builder
/// nominally returns, because `optimizeReadOnlyList` collapses it. That is why
/// this is a provenance tag and not a size test — `listOf(1, 2)` and
/// `listOf(1, 2).toList()` are the same two elements and different classes.
///
/// An untagged handle is the `ArrayList` row, which is what every list this
/// runtime builds for a member result is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ListImpl {
    /// A `listOf(…)` / `emptyList()` LITERAL. Collapses to `EmptyList` at 0 and
    /// `SingletonList` at 1; at 2 or more it is `Arrays$ArrayList`, the one
    /// `List` whose `get` reaches a bare array and so raises the ARRAY
    /// subclass.
    Literal,
    /// The result of a member that ends in Kotlin's `optimizeReadOnlyList` —
    /// `toList`, `reversed`, `distinct`, `take`, `drop`, `takeLast`,
    /// `dropLast`, `slice`. Same collapse at 0 and 1, but at 2 or more it is
    /// the `ArrayList` the member built, NOT an array-backed one — which is the
    /// whole reason this is a second tag rather than a flag on [`Literal`].
    ///
    /// `listOfNotNull` used to be listed here and does not belong: the VARARG
    /// overload is `filterNotNull()`, a plain `ArrayList` that collapses at no
    /// size, and the ONE-argument overload is a [`Literal`]. Neither is this
    /// row, and nothing ever tagged it as one.
    ReadOnly,
    /// The `sorted…` family over a COLLECTION receiver. This row used to be
    /// listed under [`ReadOnly`], on the reading that a sorting member builds
    /// its own `ArrayList`; measured, it does not. `Iterable.sorted` takes the
    /// `Collection` fast path — `toTypedArray().apply { sort() }.asList()` —
    /// and `asList` hands back an `Arrays$ArrayList` wrapping that very array,
    /// so `listOf(2, 1).sorted()[9]` raises the ARRAY subclass exactly as a
    /// literal does. Verified on kotlinc 2.4.10 / JDK 21.0.12 for `sorted`,
    /// `sortedDescending`, `sortedBy`, `sortedByDescending` and `sortedWith`
    /// over `List`, `Set`, `Array` and `CharSequence` receivers.
    ///
    /// A RANGE receiver is the exception and stays [`ReadOnly`]: `IntRange` is
    /// an `Iterable` and not a `Collection`, so it misses that fast path and
    /// gets the `toMutableList().apply { sort() }` branch — a real `ArrayList`.
    Sorted,
    /// The list `buildList { … }` hands back. Kotlin's builder is neither of
    /// the two above and does not collapse at ANY size: it is a
    /// `kotlin.collections.builders.ListBuilder`, and its bounds check writes a
    /// lowercase, comma-separated message all of its own — `index: 9, size: 2`,
    /// where every other `List` here says `Index 9 out of bounds for length 2`.
    /// Measured on kotlinc 2.4.10 / JDK 21.0.12 at sizes 0, 1 and 2.
    Builder,
    /// `kotlin.collections.ArrayDeque` — a mutable list whose own members word
    /// their faults: an out-of-range index is `index: 9, size: 2` as the
    /// builder's is, and an empty `first`/`last`/`removeFirst`/`removeLast`
    /// is `ArrayDeque is empty.` Measured on kotlinc 2.4.10 / JDK 21.0.12.
    Deque,
    /// `java.util.LinkedList` — a mutable list that is also a `Deque`
    /// (`offer`/`poll`/`push`/`pop`/`peek`/…, whose empty throwing forms
    /// fault with a messageless `NoSuchElementException`), and whose index
    /// faults read `Index: 9, Size: 2` at every size. Measured on kotlinc
    /// 2.5.0 / JDK 21.0.13.1.
    Linked,
    /// `java.util.PriorityQueue` — a list holding the queue's binary-heap
    /// ARRAY, so iteration and `toString` show the heap order the JVM does;
    /// `add`/`poll`/`remove(x)` keep it a heap (see [`pq_member`]).
    PriorityQueue,
}

thread_local! {
    /// A `PriorityQueue`'s comparator, by list handle — absent for the
    /// natural ordering.
    static PQ_CMP: RefCell<std::collections::HashMap<u32, Value>> =
        RefCell::new(std::collections::HashMap::new());
}

/// Whether `v` is a `java.util.PriorityQueue` — see [`ListImpl::PriorityQueue`].
fn is_pq(v: &Value) -> bool {
    matches!(v, Value::Obj(id)
        if LIST_IMPL.with(|t| t.borrow().get(id).copied()) == Some(ListImpl::PriorityQueue))
}

/// `PriorityQueue`'s `compare(a, b)`: the comparator it was built with, or
/// the elements' natural order.
fn pq_compare(vm: &mut VM, cmp: &Option<Value>, a: &Value, b: &Value) -> Result<i64, String> {
    match cmp {
        Some(c) => compare_with(vm, c, a, b),
        None => Ok(match compare_vm(vm, a, b) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }),
    }
}

/// `PriorityQueue.siftUp(k, x)` over the heap array `es`.
fn pq_sift_up(
    vm: &mut VM,
    cmp: &Option<Value>,
    es: &mut [Value],
    mut k: usize,
    x: Value,
) -> Result<(), String> {
    while k > 0 {
        let parent = (k - 1) >> 1;
        let e = es[parent].clone();
        if pq_compare(vm, cmp, &x, &e)? >= 0 {
            break;
        }
        es[k] = e;
        k = parent;
    }
    es[k] = x;
    Ok(())
}

/// `PriorityQueue.siftDown(k, x)` over the first `n` slots of `es`.
fn pq_sift_down(
    vm: &mut VM,
    cmp: &Option<Value>,
    es: &mut [Value],
    mut k: usize,
    x: Value,
    n: usize,
) -> Result<(), String> {
    let half = n >> 1;
    while k < half {
        let mut child = (k << 1) + 1;
        let mut c = es[child].clone();
        let right = child + 1;
        if right < n && pq_compare(vm, cmp, &c, &es[right].clone())? > 0 {
            child = right;
            c = es[child].clone();
        }
        if pq_compare(vm, cmp, &x, &c)? <= 0 {
            break;
        }
        es[k] = c;
        k = child;
    }
    es[k] = x;
    Ok(())
}

/// The `PriorityQueue` members that differ from a list's — a port of
/// `java.util.PriorityQueue`'s `offer`, `poll`, `removeAt` and `heapify`.
/// `None` for every other member, which the list answers on the heap array.
fn pq_member(
    vm: &mut VM,
    recv: &Value,
    name: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    let Value::Obj(id) = recv else { return None };
    let cmp = PQ_CMP.with(|t| t.borrow().get(id).cloned());
    let mut es = with_obj(recv, |o| match o {
        HeapObj::List(items) => Some(items.clone()),
        _ => None,
    })
    .flatten()?;
    let store = |es: Vec<Value>| {
        with_obj_mut(recv, |o| {
            if let HeapObj::List(items) = o {
                *items = es;
            }
        });
    };
    let empty = || Err("java.util.NoSuchElementException".to_string());
    let run = |vm: &mut VM, es: &mut Vec<Value>| -> Result<Value, String> {
        match (name, args) {
            // The constructor's half that needs a VM. Its arguments are told
            // apart by VALUE, as the JDK's overloads are by type: an `Int` is
            // the initial capacity (which shapes nothing observable), a
            // closure or `compareBy` chain the comparator, and a collection
            // the source, heapified in place.
            ("#pqInit", ctor) => {
                let mut cmp = None;
                let mut src = Vec::new();
                for a in ctor {
                    let is_cmp = user_compare_sub(a).is_some()
                        || with_obj(a, |o| {
                            matches!(o, HeapObj::Closure { .. } | HeapObj::Comparator(_))
                        })
                        .unwrap_or(false);
                    if is_cmp {
                        cmp = Some(a.clone());
                    } else if let Some(items) = as_iterable(a) {
                        src = items;
                    }
                }
                if let Some(c) = &cmp {
                    PQ_CMP.with(|t| t.borrow_mut().insert(*id, c.clone()));
                }
                es.extend(src);
                let n = es.len();
                for i in (0..n / 2).rev() {
                    let x = es[i].clone();
                    pq_sift_down(vm, &cmp, es, i, x, n)?;
                }
                Ok(recv.clone())
            }
            ("add" | "offer", [x]) => {
                if matches!(x, Value::Undef) {
                    return Err("java.lang.NullPointerException".to_string());
                }
                es.push(x.clone());
                let k = es.len() - 1;
                pq_sift_up(vm, &cmp, es, k, x.clone())?;
                Ok(Value::Bool(true))
            }
            ("addAll", [src]) => {
                let items = sequence_items(src);
                let changed = !items.is_empty();
                for x in items {
                    es.push(x.clone());
                    let k = es.len() - 1;
                    pq_sift_up(vm, &cmp, es, k, x)?;
                }
                Ok(Value::Bool(changed))
            }
            ("peek", []) => Ok(es.first().cloned().unwrap_or(Value::Undef)),
            ("element", []) => es.first().cloned().map_or_else(empty, Ok),
            ("poll" | "remove", []) => {
                if es.is_empty() {
                    return if name == "poll" {
                        Ok(Value::Undef)
                    } else {
                        empty()
                    };
                }
                let result = es[0].clone();
                let x = es.pop().expect("non-empty");
                let n = es.len();
                if n > 0 {
                    pq_sift_down(vm, &cmp, es, 0, x, n)?;
                }
                Ok(result)
            }
            // `remove(o)`: the first element EQUAL to `o`, then `removeAt`.
            ("remove", [o]) => {
                let mut at = None;
                for (i, e) in es.iter().enumerate() {
                    if equal_vm(vm, o, e) {
                        at = Some(i);
                        break;
                    }
                }
                let Some(i) = at else {
                    return Ok(Value::Bool(false));
                };
                let s = es.len() - 1;
                let moved = es.pop().expect("non-empty");
                if i != s {
                    pq_sift_down(vm, &cmp, es, i, moved.clone(), s)?;
                    if identical(&es[i], &moved) {
                        pq_sift_up(vm, &cmp, es, i, moved)?;
                    }
                }
                Ok(Value::Bool(true))
            }
            _ => Err(String::new()),
        }
    };
    match run(vm, &mut es) {
        Err(e) if e.is_empty() => None,
        r => {
            store(es);
            Some(r)
        }
    }
}

/// Whether `v` is an `ArrayDeque` — see [`ListImpl::Deque`].
fn is_deque(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Obj(id)) if LIST_IMPL.with(|t| t.borrow().get(id).copied()) == Some(ListImpl::Deque))
}

/// Whether `v` is a `java.util.LinkedList` — see [`ListImpl::Linked`].
fn is_linked(v: &Value) -> bool {
    matches!(v, Value::Obj(id) if LIST_IMPL.with(|t| t.borrow().get(id).copied()) == Some(ListImpl::Linked))
}

/// How far a READ-ONLY `List` reached through a `MutableList` cast lets itself
/// be written — the JVM class behind it decides, not the Kotlin type. See
/// [`ListImpl`] for which class each tag and size is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RoList {
    /// `kotlin.collections.EmptyList` — not a `MutableList` at all; the cast
    /// itself fails on the JVM, so any write that reaches here is refused.
    Empty,
    /// `java.util.Collections$SingletonList`: no write of any kind, but the
    /// in-place reorderings are no-ops at size 1 and never ask.
    Singleton,
    /// `java.util.Arrays$ArrayList`: `set` and everything built on it work;
    /// a change of SIZE does not.
    Arrays,
    /// `kotlin.collections.builders.ListBuilder` after `build()`: every
    /// mutator checks first, and an in-place reordering of two or more
    /// elements writes through it.
    Builder,
}

const UOE: &str = "java.lang.UnsupportedOperationException";
/// `AbstractList.Itr.remove` — what a removal that walks an `Arrays$ArrayList`
/// with an iterator raises.
const UOE_REMOVE: &str = "java.lang.UnsupportedOperationException: remove";

/// The [`RoList`] class behind `recv`, or `None` for a list every write works on.
fn ro_list(recv: &Value) -> Option<RoList> {
    let Value::Obj(id) = recv else { return None };
    let tag = LIST_IMPL.with(|t| t.borrow().get(id).copied())?;
    let len = with_obj(recv, |o| match o {
        HeapObj::List(items) => Some(items.len()),
        _ => None,
    })
    .flatten()?;
    match (tag, len) {
        (ListImpl::Builder, _) => Some(RoList::Builder),
        (ListImpl::Literal | ListImpl::ReadOnly | ListImpl::Sorted, 0) => Some(RoList::Empty),
        (ListImpl::Literal | ListImpl::ReadOnly | ListImpl::Sorted, 1) => Some(RoList::Singleton),
        (ListImpl::Literal | ListImpl::Sorted, _) => Some(RoList::Arrays),
        _ => None,
    }
}

/// [`ro_list`] at a WRITE site. A `ReadOnly` list of two or more elements is
/// the `ArrayList` its member built, and stays one whatever size a write
/// leaves it at, so its tag — which reads the collapse off the CURRENT size —
/// is dropped at its first write.
fn ro_list_write(recv: &Value) -> Option<RoList> {
    let kind = ro_list(recv);
    if kind.is_none() {
        if let Value::Obj(id) = recv {
            LIST_IMPL.with(|t| {
                let mut t = t.borrow_mut();
                if t.get(id) == Some(&ListImpl::ReadOnly) {
                    t.remove(id);
                }
            });
        }
    }
    kind
}

/// The fault a mutating `MutableList` member raises on a read-only list, or
/// `None` when the JVM class behind it performs the call. Measured member by
/// member on kotlinc 2.4.21 / JRE 21.0.12.1: a removal that finds nothing to
/// remove, an `addAll` of nothing and a reordering of at most one element all
/// succeed even where every real change faults.
fn ro_list_fault(vm: &mut VM, recv: &Value, name: &str, args: &[Value]) -> Option<&'static str> {
    let kind = ro_list_write(recv)?;
    ro_list_fault_for(vm, kind, recv, name, args)
}

/// [`ro_list_fault`] for a list of the given class — a list's own, or the
/// backing list's for a `subList` view (see [`sublist_write`]).
fn ro_list_fault_for(
    vm: &mut VM,
    kind: RoList,
    recv: &Value,
    name: &str,
    args: &[Value],
) -> Option<&'static str> {
    let items = list_snapshot(recv).unwrap_or_default();
    let len = items.len();
    let arg_items = || args.last().and_then(list_snapshot).unwrap_or_default();
    let structural = matches!(
        name,
        "add"
            | "removeAt"
            | "removeFirst"
            | "removeLast"
            | "removeFirstOrNull"
            | "removeLastOrNull"
            | "addFirst"
            | "addLast"
            | "clear"
    );
    let reorder = matches!(name, "sort" | "sortDescending" | "reverse" | "shuffle");
    match kind {
        RoList::Builder => {
            let refuse = match name {
                "addAll" | "remove" | "removeAll" | "retainAll" | "set" => true,
                "removeFirst" | "removeLast" | "removeFirstOrNull" | "removeLastOrNull" => len > 0,
                "fill" => len > 0,
                _ if reorder => len > 1,
                _ => structural,
            };
            refuse.then_some(UOE)
        }
        RoList::Empty | RoList::Singleton | RoList::Arrays => {
            let arrays = kind == RoList::Arrays;
            let removal = if arrays { UOE_REMOVE } else { UOE };
            match name {
                "remove" if args.len() == 1 => position_eq(vm, &items, &args[0]).map(|_| removal),
                "addAll" => (!arg_items().is_empty()).then_some(UOE),
                "removeAll" | "retainAll" if args.len() == 1 => {
                    let other = arg_items();
                    let want = name == "retainAll";
                    let changes = items
                        .iter()
                        .any(|it| position_eq(vm, &other, it).is_some() != want);
                    changes.then_some(removal)
                }
                "set" | "fill" => (!arrays).then_some(UOE),
                _ if structural => Some(UOE),
                _ => None,
            }
        }
    }
}

/// [`ro_list_fault`] for a read-only `Set`/`Map` literal ([`COLL_LITERAL`]):
/// `setOf(x)` is a `java.util.Collections$SingletonSet` and `mapOf(k to v)` a
/// `SingletonMap`, which refuse every write that would change them — and
/// `add`/`put` even when it would not; from two elements up the literal is
/// the `LinkedHashSet`/`LinkedHashMap` the mutable builders build, and its tag
/// is dropped at its first write so a later size cannot re-collapse it.
/// Measured on kotlinc 2.4.21 / JRE 21.0.12.1.
fn ro_coll_fault(vm: &mut VM, recv: &Value, name: &str, args: &[Value]) -> Option<&'static str> {
    let Value::Obj(id) = recv else { return None };
    if !COLL_LITERAL_TAG.with(|t| t.borrow().contains(id)) {
        return None;
    }
    let (is_set, items, keys) = with_obj(recv, |o| match o {
        HeapObj::Set(items) => Some((true, items.clone(), Vec::new())),
        HeapObj::Map(entries) => Some((
            false,
            Vec::new(),
            entries.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
        )),
        _ => None,
    })
    .flatten()?;
    let len = if is_set { items.len() } else { keys.len() };
    if len >= 2 {
        COLL_LITERAL_TAG.with(|t| t.borrow_mut().remove(id));
        return None;
    }
    let arg_items = || args.last().and_then(as_iterable).unwrap_or_default();
    let refuse = if is_set {
        match name {
            "add" | "clear" => true,
            "addAll" => !arg_items().is_empty(),
            "remove" if args.len() == 1 => position_eq(vm, &items, &args[0]).is_some(),
            "removeAll" | "retainAll" if args.len() == 1 => {
                let other = arg_items();
                let want = name == "retainAll";
                items
                    .iter()
                    .any(|it| position_eq(vm, &other, it).is_some() != want)
            }
            _ => false,
        }
    } else {
        match name {
            "put" | "clear" | "putIfAbsent" | "compute" | "computeIfAbsent"
            | "computeIfPresent" | "merge" => true,
            "putAll" => args.first().is_some_and(|m| {
                with_obj(m, |o| !matches!(o, HeapObj::Map(e) if e.is_empty())).unwrap_or(true)
            }),
            "remove" if !args.is_empty() => position_eq(vm, &keys, &args[0]).is_some(),
            _ => false,
        }
    };
    refuse.then_some(UOE)
}

/// Which projection of its map a `keys`/`values`/`entries` view is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MapView {
    Keys,
    Values,
    Entries,
}

thread_local! {
    /// View handle → the map it projects. A view is still a SNAPSHOT for
    /// reads (see BUGS.md, "Collection VIEWS are snapshots"); this table is
    /// what lets a WRITE through one — `m.keys.remove(k)`, an `entries`
    /// iterator's `remove()` — reach the map, as Kotlin's live views do.
    static MAP_VIEWS: RefCell<std::collections::HashMap<u32, (Value, MapView)>> =
        RefCell::new(std::collections::HashMap::new());
}

thread_local! {
    /// `m.withDefault { … }` view → `(m, default)`. The view is a live copy of
    /// `m` for reads (see [`refresh_view`]); every member call on it is made on
    /// `m` itself, except `getValue`, which consults the default for an absent
    /// key — Kotlin's `MapWithDefault`/`MutableMapWithDefault`, which delegate
    /// everything else to the map they wrap.
    static DEFAULT_MAPS: RefCell<std::collections::HashMap<u32, (Value, Value)>> =
        RefCell::new(std::collections::HashMap::new());
}

fn default_map_of(view: &Value) -> Option<(Value, Value)> {
    let Value::Obj(id) = view else { return None };
    DEFAULT_MAPS.with(|t| t.borrow().get(id).cloned())
}

/// `map.withDefault(default)`: a new view over `map` — over the map a view
/// already wraps, since a second `withDefault` replaces the first default.
fn with_default(map: &Value, default: &Value) -> Value {
    let backing = default_map_of(map).map_or_else(|| map.clone(), |(m, _)| m);
    let entries = with_obj(&backing, |o| match o {
        HeapObj::Map(entries) => entries.clone(),
        _ => Vec::new(),
    })
    .unwrap_or_default();
    let view = alloc(HeapObj::Map(entries));
    if let Value::Obj(id) = view {
        track_view(&view, &backing);
        DEFAULT_MAPS.with(|t| t.borrow_mut().insert(id, (backing, default.clone())));
    }
    view
}

fn register_map_view(view: &Value, map: &Value, kind: MapView) {
    if let Value::Obj(id) = view {
        track_view(view, map);
        MAP_VIEWS.with(|t| t.borrow_mut().insert(*id, (map.clone(), kind)));
    }
}

fn map_view_of(view: &Value) -> Option<(Value, MapView)> {
    let Value::Obj(id) = view else { return None };
    MAP_VIEWS.with(|t| t.borrow().get(id).cloned())
}

/// Re-read the view's elements from its map, so the view and the map agree
/// after a write through either.
fn refresh_map_view(view: &Value, map: &Value, kind: MapView) {
    let entries = with_obj(map, |o| match o {
        HeapObj::Map(entries) => Some(entries.clone()),
        _ => None,
    })
    .flatten()
    .unwrap_or_default();
    let items: Vec<Value> = entries
        .into_iter()
        .map(|(k, v)| match kind {
            MapView::Keys => k,
            MapView::Values => v,
            MapView::Entries => alloc(HeapObj::Entry(k, v)),
        })
        .collect();
    with_obj_mut(view, |o| {
        if let HeapObj::List(xs) | HeapObj::Set(xs) = o {
            *xs = items;
        }
    });
}

/// A write through a map view — `keys`, `values` or `entries` — applied to the
/// map behind it. `remove(x)` drops the first entry whose projection is `x`
/// (`values.remove(v)` the first entry holding `v`), `removeAt(i)` (an
/// iterator's `remove()` over `values`) the `i`-th, `removeAll`/`retainAll`/
/// `clear` every entry they select, and `add`/`addAll` are refused as the JDK's
/// views refuse them. `None` for a value that is not a view.
fn map_view_write(
    vm: &mut VM,
    view: &Value,
    name: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    let (map, kind) = map_view_of(view)?;
    if !matches!(
        name,
        "add" | "addAll" | "remove" | "removeAt" | "removeAll" | "retainAll" | "clear"
    ) {
        return None;
    }
    if matches!(name, "add" | "addAll") {
        return Some(Err(UOE.to_string()));
    }
    refresh_map_view(view, &map, kind);
    let items = list_snapshot(view).unwrap_or_default();
    let keys: Vec<Value> = with_obj(&map, |o| match o {
        HeapObj::Map(entries) => Some(entries.iter().map(|(k, _)| k.clone()).collect()),
        _ => None,
    })
    .flatten()
    .unwrap_or_default();
    let doomed: Vec<usize> = match name {
        "remove" if args.len() == 1 => position_eq(vm, &items, &args[0]).into_iter().collect(),
        "removeAt" if args.len() == 1 => {
            let i = args[0].to_int();
            match usize::try_from(i).ok().filter(|i| *i < items.len()) {
                Some(i) => vec![i],
                None => {
                    return Some(Err(format!(
                    "java.lang.IndexOutOfBoundsException: Index {i} out of bounds for length {}",
                    items.len()
                )))
                }
            }
        }
        "removeAll" | "retainAll" if args.len() == 1 => {
            let other = as_iterable(&args[0]).unwrap_or_default();
            let want = name == "retainAll";
            let mut out = Vec::new();
            for (i, it) in items.iter().enumerate() {
                if position_eq(vm, &other, it).is_some() != want {
                    out.push(i);
                }
            }
            out
        }
        "clear" => (0..items.len()).collect(),
        _ => return None,
    };
    let answer = match name {
        "removeAt" => items.get(doomed[0]).cloned().unwrap_or(Value::Undef),
        "clear" => Value::Undef,
        _ => Value::Bool(!doomed.is_empty()),
    };
    for i in doomed {
        if let Err(e) = kt_method(vm, &map, "remove", std::slice::from_ref(&keys[i])) {
            return Some(Err(e));
        }
    }
    refresh_map_view(view, &map, kind);
    Some(Ok(answer))
}

/// [`map_view_write`] for the predicate forms — `removeIf { }`, `removeAll {
/// }`, `retainAll { }` — given which of the view's elements the predicate
/// keeps.
fn map_view_filter(vm: &mut VM, view: &Value, keep: &[bool]) -> Option<Result<Value, String>> {
    let (map, kind) = map_view_of(view)?;
    let keys: Vec<Value> = with_obj(&map, |o| match o {
        HeapObj::Map(entries) => Some(entries.iter().map(|(k, _)| k.clone()).collect()),
        _ => None,
    })
    .flatten()
    .unwrap_or_default();
    let mut removed = false;
    for (k, kept) in keys.iter().zip(keep) {
        if !kept {
            removed = true;
            if let Err(e) = kt_method(vm, &map, "remove", std::slice::from_ref(k)) {
                return Some(Err(e));
            }
        }
    }
    refresh_map_view(view, &map, kind);
    Some(Ok(Value::Bool(removed)))
}

thread_local! {
    /// `subList` view handle → `(backing list, fromIndex, toIndex)`. A WRITE
    /// through the view is applied to the backing list's range, so
    /// `xs.subList(1, 3).clear()` — the idiomatic range removal — removes from
    /// `xs`; a read re-copies the range first (see [`refresh_view`]).
    static SUBLISTS: RefCell<std::collections::HashMap<u32, (Value, usize, usize)>> =
        RefCell::new(std::collections::HashMap::new());
}

fn sublist_of(v: &Value) -> Option<(Value, usize, usize)> {
    let Value::Obj(id) = v else { return None };
    SUBLISTS.with(|t| t.borrow().get(id).cloned())
}

fn set_sublist(v: &Value, entry: Option<(Value, usize, usize)>) {
    if let Value::Obj(id) = v {
        SUBLISTS.with(|t| match entry {
            Some(e) => {
                track_view(v, &e.0);
                SUB_MOD.with(|m| m.borrow_mut().insert(*id, mod_count(&e.0)));
                t.borrow_mut().insert(*id, e);
            }
            None => {
                t.borrow_mut().remove(id);
            }
        });
    }
}

// ── Live views ──────────────────────────────────────────────────────────────
//
// A view (`subList`, `asList`, `asReversed`, a map's `keys`/`values`/
// `entries`) is a heap collection of its own holding a copy of its backing
// object. Every read of it goes through `with_obj`, which first re-copies it
// when the backing object has been written since the last copy, so the view
// reads live, as the JDK's do; an unchanged backing costs one table probe.

thread_local! {
    /// Whether any view exists; until one does, [`refresh_view`] returns at once.
    static VIEWS_LIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Backing object → its write count, bumped by [`with_obj_mut`].
    static BACKING_WRITES: RefCell<std::collections::HashMap<u32, u64>> =
        RefCell::new(std::collections::HashMap::new());
    /// View → the backing write count its elements were copied at.
    static VIEW_SEEN: RefCell<std::collections::HashMap<u32, u64>> =
        RefCell::new(std::collections::HashMap::new());
    /// `asReversed()` view → the list it reverses.
    static REVERSED_VIEWS: RefCell<std::collections::HashMap<u32, Value>> =
        RefCell::new(std::collections::HashMap::new());
    /// `subList` view → its backing list's `modCount` when the view was made
    /// or last wrote through: a structural change of the backing since then
    /// makes every later use of the view raise `ConcurrentModificationException`,
    /// as `ArrayList.SubList` does.
    static SUB_MOD: RefCell<std::collections::HashMap<u32, u64>> =
        RefCell::new(std::collections::HashMap::new());
}

fn backing_writes(id: u32) -> u64 {
    BACKING_WRITES.with(|t| t.borrow().get(&id).copied().unwrap_or(0))
}

/// Register `view` as a copy of `backing`, current as of now.
fn track_view(view: &Value, backing: &Value) {
    let (Value::Obj(v), Value::Obj(b)) = (view, backing) else {
        return;
    };
    VIEWS_LIVE.with(|l| l.set(true));
    BACKING_WRITES.with(|t| {
        t.borrow_mut().entry(*b).or_insert(0);
    });
    let seen = backing_writes(*b);
    VIEW_SEEN.with(|t| t.borrow_mut().insert(*v, seen));
}

/// Count a write of heap object `id`, when it backs a view.
fn note_backing_write(id: u32) {
    if VIEWS_LIVE.with(|l| l.get()) {
        BACKING_WRITES.with(|t| {
            if let Some(n) = t.borrow_mut().get_mut(&id) {
                *n += 1;
            }
        });
    }
}

/// Re-copy view `id` from its backing object when that has been written since
/// the last copy; a view of a view refreshes its own backing first. Skipped
/// while the heap is borrowed — a read nested inside another object's borrow
/// sees the last copy.
fn refresh_view(id: u32) {
    if !VIEWS_LIVE.with(|l| l.get()) {
        return;
    }
    let Some(seen) = VIEW_SEEN.with(|t| t.borrow().get(&id).copied()) else {
        return;
    };
    if HEAP.with(|h| h.try_borrow_mut().is_err()) {
        return;
    }
    let me = Value::Obj(id);
    let map_view = map_view_of(&me);
    let sub = sublist_of(&me);
    let reversed = REVERSED_VIEWS.with(|t| t.borrow().get(&id).cloned());
    let defaulted = default_map_of(&me).map(|(m, _)| m);
    let backing = match (&map_view, &sub, &reversed) {
        _ if defaulted.is_some() => defaulted.clone().unwrap(),
        (Some((map, _)), _, _) => map.clone(),
        (_, Some((list, _, _)), _) => list.clone(),
        (_, _, Some(list)) => list.clone(),
        _ => return,
    };
    let Value::Obj(b) = backing else { return };
    refresh_view(b);
    let now = backing_writes(b);
    if now == seen {
        return;
    }
    if defaulted.is_some() {
        let entries = with_obj(&backing, |o| match o {
            HeapObj::Map(entries) => entries.clone(),
            _ => Vec::new(),
        })
        .unwrap_or_default();
        HEAP.with(|h| {
            if let Some(HeapObj::Map(xs)) = h.borrow_mut().get_mut(id as usize) {
                *xs = entries;
            }
        });
    } else if let Some((map, kind)) = map_view {
        refresh_map_view(&me, &map, kind);
    } else {
        let all = list_snapshot(&backing).unwrap_or_default();
        let items = match sub {
            Some((_, from, to)) => {
                let to = to.min(all.len());
                all[from.min(to)..to].to_vec()
            }
            None => all.into_iter().rev().collect(),
        };
        with_obj_mut(&me, |o| {
            if let HeapObj::List(xs) = o {
                *xs = items;
            }
        });
    }
    VIEW_SEEN.with(|t| t.borrow_mut().insert(id, now));
}

/// `ConcurrentModificationException` for a use of a `subList` whose backing
/// list changed structurally since the view was made.
fn comod_check(v: &Value) -> Result<(), String> {
    match sublist_comodified(v) {
        true => Err("java.util.ConcurrentModificationException".to_string()),
        false => Ok(()),
    }
}

/// [`comod_check`] for `v` and every collection nested in it — what a render
/// walk of `v` would iterate.
fn comod_check_deep(v: &Value, depth: usize) -> Result<(), String> {
    if SUB_MOD.with(|m| m.borrow().is_empty()) || depth > RENDER_DEPTH_LIMIT {
        return Ok(());
    }
    comod_check(v)?;
    let children = with_obj(v, |o| match o {
        HeapObj::List(xs) | HeapObj::Set(xs) | HeapObj::Array { items: xs, .. } => xs.clone(),
        HeapObj::Map(entries) => entries
            .iter()
            .flat_map(|(k, v)| [k.clone(), v.clone()])
            .collect(),
        _ => Vec::new(),
    })
    .unwrap_or_default();
    children
        .iter()
        .try_for_each(|c| comod_check_deep(c, depth + 1))
}

/// Whether `v` is a `subList` whose backing list changed structurally since
/// the view was made — see [`SUB_MOD`].
fn sublist_comodified(v: &Value) -> bool {
    let Value::Obj(id) = v else { return false };
    let Some((parent, _, _)) = sublist_of(v) else {
        return false;
    };
    let Some(made) = SUB_MOD.with(|m| m.borrow().get(id).copied()) else {
        return false;
    };
    array_items(&parent).is_none() && mod_count(&parent) != made
}

/// The `MutableList` members that write, for [`sublist_write`].
fn is_list_write(name: &str) -> bool {
    matches!(
        name,
        "add"
            | "addAll"
            | "remove"
            | "removeAt"
            | "removeAll"
            | "retainAll"
            | "clear"
            | "set"
            | "sort"
            | "sortDescending"
            | "reverse"
            | "shuffle"
            | "fill"
            | "removeFirst"
            | "removeLast"
            | "removeFirstOrNull"
            | "removeLastOrNull"
            | "addFirst"
            | "addLast"
            | "replaceAll"
            | "removeIf"
            | "sortBy"
            | "sortByDescending"
            | "sortWith"
    )
}

/// The list an `asReversed()` view reverses — see [`REVERSED_VIEWS`].
fn reversed_of(view: &Value) -> Option<Value> {
    let Value::Obj(id) = view else { return None };
    REVERSED_VIEWS.with(|t| t.borrow().get(id).cloned())
}

/// [`sublist_write`] for an `asReversed()` view of a `MutableList`: the write
/// runs on the view and the backing list becomes the view's elements
/// reversed. A read-only view (of a read-only list) refuses it as its class
/// does.
fn reversed_write(
    vm: &mut VM,
    view: &Value,
    backing: &Value,
    name: &str,
    write: &mut dyn FnMut(&mut VM) -> Result<Value, String>,
) -> Option<Result<Value, String>> {
    if !is_list_write(name) || ro_list(view).is_some() {
        return None;
    }
    let Value::Obj(id) = view else { return None };
    let _ = list_snapshot(view);
    REVERSED_VIEWS.with(|t| t.borrow_mut().remove(id));
    let out = write(vm);
    let now: Vec<Value> = list_snapshot(view)
        .unwrap_or_default()
        .into_iter()
        .rev()
        .collect();
    with_obj_mut(backing, |o| {
        if let HeapObj::List(xs) = o {
            *xs = now;
        }
    });
    REVERSED_VIEWS.with(|t| t.borrow_mut().insert(*id, backing.clone()));
    track_view(view, backing);
    Some(out)
}

/// Run `write` — a mutating member on a `subList` view — and carry its
/// effect into the backing list: the view is first re-read from the backing
/// range, the write runs on the view, and the backing range is replaced by
/// what the view then holds. A read-only backing list refuses the write the
/// way its own class does. `None` for a value that is not a view.
fn sublist_write(
    vm: &mut VM,
    view: &Value,
    name: &str,
    args: &[Value],
    write: &mut dyn FnMut(&mut VM) -> Result<Value, String>,
) -> Option<Result<Value, String>> {
    if let Some(backing) = reversed_of(view) {
        return reversed_write(vm, view, &backing, name, write);
    }
    let (parent, from, to) = sublist_of(view)?;
    if !is_list_write(name) {
        return None;
    }
    let backing = list_snapshot(&parent).unwrap_or_default();
    let to = to.min(backing.len());
    let from = from.min(to);
    with_obj_mut(view, |o| {
        if let HeapObj::List(xs) = o {
            *xs = backing[from..to].to_vec();
        }
    });
    // An array behind the view (`asList`) is an `Arrays$ArrayList` at every
    // size: `set` goes through, a size change does not.
    let backing_kind = if array_items(&parent).is_some() {
        Some(RoList::Arrays)
    } else {
        ro_list(&parent)
    };
    if let Some(kind) = backing_kind {
        if let Some(e) = ro_list_fault_for(vm, kind, view, name, args) {
            return Some(Err(e.to_string()));
        }
    }
    set_sublist(view, None);
    let out = write(vm);
    let now = list_snapshot(view).unwrap_or_default();
    let len = now.len();
    splice_into(&parent, from, to, now);
    set_sublist(view, Some((parent, from, from + len)));
    Some(out)
}

/// Replace `backing[from..to]` by `items`. A backing list that is itself a
/// `subList` passes the change on to its own backing, so a write through a
/// view of a view reaches the list at the bottom.
fn splice_into(backing: &Value, from: usize, to: usize, items: Vec<Value>) {
    if let Some((outer, of, ot)) = sublist_of(backing) {
        let mut whole = list_snapshot(backing).unwrap_or_default();
        let to = to.min(whole.len());
        whole.splice(from.min(to)..to, items);
        let len = whole.len();
        with_obj_mut(backing, |o| {
            if let HeapObj::List(xs) = o {
                xs.clone_from(&whole);
            }
        });
        splice_into(&outer, of, ot, whole);
        set_sublist(backing, Some((outer, of, of + len)));
        return;
    }
    with_obj_mut(backing, |o| {
        if let HeapObj::List(xs) | HeapObj::Array { items: xs, .. } = o {
            xs.splice(from..to, items);
        }
    });
}

/// Record `list`'s implementation class. A no-op for a non-handle.
fn tag_list_impl(list: &Value, which: ListImpl) {
    if let Value::Obj(id) = list {
        LIST_IMPL.with(|t| t.borrow_mut().insert(*id, which));
    }
}

thread_local! {
    /// Handles that are a `Sequence` VIEW of the list they are carried as.
    ///
    /// `asSequence()` (and a `generateSequence` pipeline that materialized)
    /// keeps a `HeapObj::List` here, because kotlinrs evaluates a bounded
    /// sequence eagerly. That representation is not observable — but the
    /// DIAGNOSTICS are, and Kotlin declares its own `first`/`last`/`single`/
    /// `reduce`/`elementAt` on `Sequence` with their own wording:
    /// `listOf<Int>().asSequence().first()` says `Sequence is empty.` where the
    /// list says `List is empty.` (measured on kotlinc 2.4.10 / JDK 21.0.12).
    ///
    /// Deliberately NOT a [`ListImpl`] row. That table names which JVM `List`
    /// CLASS a handle is, and a `Sequence` is not a `List` of any class; adding
    /// a row there would make it answer a question it exists to answer
    /// precisely.
    static SEQ_VIEW: RefCell<std::collections::HashSet<u32>> =
        RefCell::new(std::collections::HashSet::new());
}

/// Mark `v` as a `Sequence` view — see [`SEQ_VIEW`] — and hand it back.
fn tag_sequence(v: Value) -> Value {
    if let Value::Obj(id) = v {
        SEQ_VIEW.with(|t| {
            t.borrow_mut().insert(id);
        });
    }
    v
}

/// Whether `kotlin.sequences` declares `name` to answer another `Sequence`.
///
/// The complement is what matters: `toList`/`toSet`/`toMutableList`/
/// `toTypedArray`/`asIterable`/`joinToString`/`groupBy`/`associate…` all answer
/// a COLLECTION, and an element accessor answers an element — none of those
/// carry the tag forward. Stated once here rather than at each derivation site,
/// which is what let the tag stop after one step.
fn sequence_preserving(name: &str) -> bool {
    matches!(
        name,
        "map"
            | "mapIndexed"
            | "mapIndexedNotNull"
            | "mapNotNull"
            | "filter"
            | "filterNot"
            | "filterNotNull"
            | "filterIndexed"
            | "take"
            | "takeWhile"
            | "drop"
            | "dropWhile"
            | "distinct"
            | "distinctBy"
            | "sorted"
            | "sortedBy"
            | "sortedDescending"
            | "sortedByDescending"
            | "sortedWith"
            | "flatMap"
            | "minus"
            | "plus"
            | "onEach"
            | "withIndex"
            | "asSequence"
            | "reversed"
            | "zip"
            | "zipWithNext"
    )
}

/// Whether `v` is a `Sequence` view.
fn is_sequence_view(v: &Value) -> bool {
    match v {
        Value::Obj(id) => SEQ_VIEW.with(|t| t.borrow().contains(id)),
        _ => false,
    }
}

/// Allocate a `List` that a read-only member produced, tagged so its
/// out-of-range diagnostic names the class Kotlin would have handed back.
/// Whether `v` is `kotlin.collections.ReversedListReadOnly` — the
/// `asReversed()` view of a list that is not a `MutableList`, which implements
/// the read-only `List` only.
fn is_ro_reversed(v: &Value) -> bool {
    let Value::Obj(id) = v else { return false };
    REVERSED_VIEWS.with(|t| t.borrow().contains_key(id))
        && LIST_IMPL.with(|t| t.borrow().get(id) == Some(&ListImpl::ReadOnly))
}

fn alloc_ro_list(items: Vec<Value>) -> Value {
    let v = alloc(HeapObj::List(items));
    tag_list_impl(&v, ListImpl::ReadOnly);
    v
}

/// Allocate the `List` a `sorted…` member produced. `collection` is whether the
/// receiver was one — see [`ListImpl::Sorted`] for why a range differs.
fn alloc_sorted_list(items: Vec<Value>, collection: bool) -> Value {
    let v = alloc(HeapObj::List(items));
    tag_list_impl(
        &v,
        if collection {
            ListImpl::Sorted
        } else {
            ListImpl::ReadOnly
        },
    );
    v
}

/// Pop `n` operands and hand them back in SOURCE order. The stack yields them
/// last-first, so a collection builder that skipped the reverse would store
/// `listOf(1, 2)` as `[2, 1]`.
fn pop_n(vm: &mut VM, n: u8) -> Vec<Value> {
    let n = n as usize;
    let mut vals = Vec::with_capacity(n);
    for _ in 0..n {
        vals.push(vm.pop());
    }
    vals.reverse();
    vals
}

/// Tag `v` when it IS a `List`, and leave every other kind alone — for the
/// members that answer their receiver's own kind rather than always a list.
fn tag_if_list(v: Value, which: ListImpl) -> Value {
    if with_obj(&v, |o| matches!(o, HeapObj::List(_))).unwrap_or(false) {
        tag_list_impl(&v, which);
    }
    v
}

/// How a `Map`/`Set` orders its own iteration.
///
/// Kotlin's `mapOf`/`setOf` build `LinkedHashMap`/`LinkedHashSet`, which iterate
/// in insertion order — that is the default, and it needs no entry here. The
/// other two JVM collections Kotlin exposes do not, and printing them in
/// insertion order is a silent wrong answer: `hashMapOf("banana" to 1, "apple"
/// to 2, "cherry" to 3, "zebra" to 4)` prints `{banana=1, zebra=4, apple=2,
/// cherry=3}` on the reference toolchain.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CollOrder {
    /// `java.util.HashMap`/`HashSet` — bucket-table order, from a table that
    /// started at the carried initial capacity. See [`hash_order`].
    Hash(usize),
    /// `java.util.TreeSet`/`TreeMap` — ascending natural order of the keys.
    Sorted,
}

/// Iteration order `1`: a `java.util.HashMap`/`HashSet` bucket table. One of the
/// codes the compiler packs into the trailing spec argument of `KT_SET_VM` /
/// `KT_MAP_VM`; `0` (the absent bit pattern) is the insertion-ordered default.
pub const COLL_HASH: u8 = 1;
/// Iteration order `2`: a `java.util.TreeSet`, ascending by natural order.
pub const COLL_SORTED: u8 = 2;
/// Spec flag: the `HashSet(other)` copy form rather than the vararg builder.
pub const COLL_COPY: u8 = 0x10;
/// Spec flag: the no-argument constructor, which starts from Java's default
/// 16-bucket table instead of one sized to the element count.
pub const COLL_DEFAULT_CAP: u8 = 0x20;
/// Spec flag: a READ-ONLY literal — `setOf`/`mapOf`/`emptySet`/`emptyMap`.
///
/// Kotlin collapses those at the two small sizes exactly as it collapses
/// `listOf`: `setOf()` is a `kotlin.collections.EmptySet`, `setOf(1)` a
/// `java.util.Collections$SingletonSet`, and only from two elements up is it
/// the `java.util.LinkedHashSet` the mutable builders always are. Nothing about
/// the built collection says which builder made it, so the call site does.
pub const COLL_LITERAL: u8 = 0x40;

/// The collection discipline a builder call asks for, as the compiler encodes it
/// in the trailing argument of `KT_SET_VM`/`KT_MAP_VM`.
///
/// The low nibble names the iteration order. Two flags above it separate the
/// three construction shapes, which a runtime look at the arguments cannot tell
/// apart: `hashSetOf(listOf(1))` builds a one-element set holding a list, where
/// `HashSet(listOf(1))` copies that list's elements, and the two differ again in
/// the table they start from — a no-arg `HashSet()` gets Java's default 16
/// buckets, while a sized builder pre-divides its element count by the load
/// factor and often starts SMALLER, which changes the mask and so the order.
#[derive(Clone, Copy)]
struct CollSpec {
    order: Option<CollOrder>,
    /// The `HashSet(other)` form: take the single argument's elements.
    copy: bool,
    /// The no-argument constructor: Java's default table, not a sized one.
    default_cap: bool,
    /// A read-only literal builder — see [`COLL_LITERAL`].
    literal: bool,
}

impl CollSpec {
    /// Take the trailing spec argument off the stack.
    fn pop(vm: &mut VM) -> CollSpec {
        let code = vm.pop().to_int() as u8;
        CollSpec {
            order: match code & 0x0f {
                COLL_HASH => Some(CollOrder::Hash(DEFAULT_CAPACITY)),
                COLL_SORTED => Some(CollOrder::Sorted),
                _ => None,
            },
            copy: code & COLL_COPY != 0,
            default_cap: code & COLL_DEFAULT_CAP != 0,
            literal: code & COLL_LITERAL != 0,
        }
    }

    /// Record the built collection's discipline and put it in that order.
    fn apply(self, vm: &mut VM, v: &Value, size: usize) {
        // Recorded before the order, which most builders do not have: the
        // read-only flag is what names the JVM class of an insertion-ordered
        // `Set`/`Map`, and those are exactly the ones with no `CollOrder`.
        if self.literal {
            if let Value::Obj(id) = v {
                COLL_LITERAL_TAG.with(|t| {
                    t.borrow_mut().insert(*id);
                });
            }
        }
        let ord = match self.order {
            Some(CollOrder::Hash(_)) if self.default_cap => CollOrder::Hash(DEFAULT_CAPACITY),
            Some(CollOrder::Hash(_)) => CollOrder::Hash(map_capacity(size)),
            Some(o) => o,
            None => return,
        };
        set_order(vm, v, ord);
    }
}

/// Record `v`'s iteration discipline, and put it in that order straight away.
fn set_order(vm: &mut VM, v: &Value, ord: CollOrder) {
    if let Value::Obj(id) = v {
        COLL_ORDER.with(|c| c.borrow_mut().insert(*id, ord));
    }
    let _ = vm;
    mark_unordered(v);
}

/// The discipline recorded for `v`, if it is not the insertion-ordered default.
fn order_of(v: &Value) -> Option<CollOrder> {
    match v {
        Value::Obj(id) => COLL_ORDER.with(|c| c.borrow().get(id).copied()),
        _ => None,
    }
}

/// The comparator a sorted collection was built with, if any — see [`COLL_CMP`].
fn comparator_of(v: &Value) -> Option<Value> {
    match v {
        Value::Obj(id) => COLL_CMP.with(|c| c.borrow().get(id).cloned()),
        _ => None,
    }
}

/// Whether `v` can be a sorted collection's comparator: a `compareBy` chain,
/// or a two-argument lambda (`Comparator { a, b -> … }`,
/// `String.CASE_INSENSITIVE_ORDER`), or an instance of a user class
/// implementing `Comparator`.
fn is_comparator(v: &Value) -> bool {
    comparator_keys(v).is_some()
        || user_compare_sub(v).is_some()
        || closure_meta(v).is_some_and(|(_, params, _)| params == 2)
}

/// Take the leading comparator off a SORTED builder's arguments —
/// `sortedSetOf(cmp, a, b)`, `TreeMap(cmp)` — and answer it.
fn take_comparator(spec: &CollSpec, args: &mut Vec<Value>) -> Option<Value> {
    if spec.order != Some(CollOrder::Sorted) || !args.first().is_some_and(is_comparator) {
        return None;
    }
    Some(args.remove(0))
}

/// Record the comparator a sorted builder took, when it took one.
fn record_comparator(v: &Value, cmp: Option<Value>) {
    if let (Value::Obj(id), Some(c)) = (v, cmp) {
        COLL_CMP.with(|t| t.borrow_mut().insert(*id, c));
    }
}

/// Whether `cmp` calls `probe` and `stored` the same element, asked the way
/// `java.util.TreeMap` asks: `compare(probe, stored) == 0`. A comparator that
/// throws faults the run and answers `false`.
fn cmp_same(vm: &mut VM, cmp: &Value, probe: &Value, stored: &Value) -> bool {
    match compare_with(vm, cmp, probe, stored) {
        Ok(r) => r == 0,
        Err(e) => {
            fault(vm, e);
            false
        }
    }
}

/// The positions of `keys` in ascending order under `cmp`, ties keeping their
/// arrival order. A binary insertion rather than `sort_by`, whose contract a
/// user comparator need not honour: an inconsistent one must give some order,
/// not a panic.
fn sort_by_comparator(vm: &mut VM, cmp: &Value, keys: &[Value]) -> Result<Vec<usize>, String> {
    let mut order: Vec<usize> = Vec::with_capacity(keys.len());
    for i in 0..keys.len() {
        let (mut lo, mut hi) = (0, order.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if compare_with(vm, cmp, &keys[i], &keys[order[mid]])? < 0 {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        order.insert(lo, i);
    }
    Ok(order)
}

/// Note that `v`'s stored sequence is no longer in its iteration order, so the
/// next reader that CARES restores it. O(1), and nothing at all for the
/// insertion-ordered collections, which have no [`COLL_ORDER`] entry.
///
/// This is where the bucket order stopped being maintained at every write. It
/// used to be: every mutation called [`reorder`], which re-ranks all `n` keys —
/// a `hashCode` per key, through the user-override check, then a stable sort,
/// then a rebuilt entry vector, then a discarded key index. Filling a
/// `hashMapOf` therefore cost O(n²) with a large constant (20 000 puts: 79 s,
/// against 0.5 s for the insertion-ordered `mutableMapOf`), and every one of
/// those re-ranks but the last was thrown away unread.
///
/// The order is a property of what a reader SEES, so it is now computed when
/// one looks — which is what `java.util.HashMap` does: a put drops the entry in
/// a bucket, and the table is walked when something iterates it.
fn mark_unordered(v: &Value) {
    if let Value::Obj(id) = v {
        // Only a collection that HAS a discipline can be out of it.
        if COLL_ORDER.with(|c| c.borrow().contains_key(id)) {
            COLL_UNORDERED.with(|d| {
                d.borrow_mut().insert(*id);
            });
        }
    }
}

/// Put `v` back in its iteration order if a mutation left it out of one.
///
/// Called by the readers that consume ORDER — display, `for`-in, the members
/// that answer a sequence — and by nothing else, so a put/get loop never pays
/// for it. Missing a call site costs a reader the bucket order, which the
/// frozen corpus catches; calling one that did not need it costs a sort.
fn ensure_ordered(vm: &mut VM, v: &Value) {
    let Value::Obj(id) = v else { return };
    // A map view reads its map's sequence (see [`view_at`]).
    if let Some((map, _)) = map_view_of(v) {
        ensure_ordered(vm, &map);
    }
    if !COLL_UNORDERED.with(|d| d.borrow_mut().remove(id)) {
        return;
    }
    reorder(vm, v);
}

/// The members that address a collection BY KEY or by count and never read its
/// sequence, so calling one on a `hashMapOf` need not put it in bucket order
/// first.
///
/// This is what keeps filling a `hashMapOf` linear through the method spelling
/// (`m.put(k, v)`) as well as through the operator one (`m[k] = v`): a put
/// neither reads the order nor has to restore it, and only the reader that
/// eventually looks pays for the sort.
fn order_agnostic_member(name: &str) -> bool {
    matches!(
        name,
        "put"
            | "putAll"
            | "putIfAbsent"
            | "get"
            | "getOrDefault"
            | "getOrPut"
            | "getValue"
            | "containsKey"
            | "containsValue"
            | "contains"
            | "containsAll"
            | "add"
            | "addAll"
            | "remove"
            | "removeAll"
            | "clear"
            | "size"
            | "isEmpty"
            | "isNotEmpty"
            | "hashCode"
            | "equals"
    )
}

/// How deep [`ensure_ordered_deep`] descends. A printed structure nests far
/// less than this; the bound is only so a cyclic one terminates.
const ORDER_DEPTH_LIMIT: usize = 64;

/// [`ensure_ordered`] for `v` and for every collection reachable from it.
///
/// The display path needs this and not the shallow form: rendering a `List` of
/// `HashMap`s reaches each inner map through [`display_obj`], which walks the
/// heap with no VM in hand and so cannot order anything itself. The walk here
/// happens where a VM IS in hand — the `KT_TO_STRING` coercion every printed
/// and interpolated value goes through — and costs a pass over a structure that
/// is about to be walked again anyway.
fn ensure_ordered_deep(vm: &mut VM, v: &Value) {
    fn walk(vm: &mut VM, v: &Value, depth: usize) {
        if depth > ORDER_DEPTH_LIMIT {
            return;
        }
        let Value::Obj(_) = v else { return };
        ensure_ordered(vm, v);
        // Cloned out from under the borrow: ordering a child takes the heap
        // mutably, and `hashCode` on a key can re-enter the VM.
        let children: Vec<Value> = with_obj(v, |o| match o {
            HeapObj::List(items) | HeapObj::Set(items) | HeapObj::Array { items, .. } => {
                items.clone()
            }
            HeapObj::Map(entries) => entries
                .iter()
                .flat_map(|(k, val)| [k.clone(), val.clone()])
                .collect(),
            HeapObj::Pair(a, b) | HeapObj::Entry(a, b) => vec![a.clone(), b.clone()],
            HeapObj::Triple(a, b, c) => vec![a.clone(), b.clone(), c.clone()],
            HeapObj::Instance { fields, .. } => fields.iter().map(|(_, x)| x.clone()).collect(),
            _ => Vec::new(),
        })
        .unwrap_or_default();
        for c in children {
            walk(vm, &c, depth + 1);
        }
    }
    walk(vm, v, 0);
}

/// Restore `v`'s iteration order.
///
/// The stored sequence IS the iteration sequence — every reader walks the
/// `Vec` — so this is what an out-of-order collection is put back into before a
/// reader that cares looks at it. Reached through [`ensure_ordered`], never
/// directly from a mutation.
fn reorder(vm: &mut VM, v: &Value) {
    let Some(ord) = order_of(v) else {
        return;
    };
    // Keys first, under a short borrow: ranking them runs `hashCode`/
    // `compareTo`, which can re-enter the VM and reallocate the heap.
    let keys: Vec<Value> = match with_obj(v, |o| match o {
        HeapObj::Map(entries) => Some(entries.iter().map(|(k, _)| k.clone()).collect()),
        HeapObj::Set(items) => Some(items.clone()),
        _ => None,
    })
    .flatten()
    {
        Some(k) => k,
        None => return,
    };
    let order = match ord {
        CollOrder::Hash(initial) => hash_order(vm, &keys, initial),
        CollOrder::Sorted => match comparator_of(v) {
            Some(cmp) => match sort_by_comparator(vm, &cmp, &keys) {
                Ok(idx) => idx,
                Err(e) => {
                    fault(vm, e);
                    return;
                }
            },
            None => {
                let mut idx: Vec<usize> = (0..keys.len()).collect();
                idx.sort_by(|&a, &b| value_cmp(&keys[a], &keys[b]));
                idx
            }
        },
    };
    with_obj_mut(v, |o| match o {
        HeapObj::Map(entries) => {
            *entries = order.iter().map(|&i| entries[i].clone()).collect();
        }
        HeapObj::Set(items) => {
            *items = order.iter().map(|&i| items[i].clone()).collect();
        }
        _ => {}
    });
    // A real permutation moves positions without changing the length, which is
    // the one mutation a `KeyIndex` cannot detect for itself. The identity
    // ordering — what an already-ordered collection produces, and what every
    // READ of a hashed one produces — moves nothing and is left alone, so a
    // lookup on a `hashMapOf` does not throw its index away.
    if order.iter().enumerate().any(|(i, &j)| i != j) {
        invalidate_key_index(v);
    }
}

/// The positions of `keys` in `java.util.HashMap` ITERATION order.
///
/// A `HashMap` iterates its bucket TABLE, not its insertion sequence. The table
/// holds `n` buckets for a power-of-two `n`; a key lands in bucket
/// `(n - 1) & (h ^ (h >>> 16))`, where the exclusive-or is Java's `HashMap.hash`
/// spread, mixing the high bits down so they survive the mask; and a bucket
/// keeps its own arrivals in the order they came.
///
/// Java grows the table by splitting each bucket's chain into a low and a high
/// half, and Java 8 onward preserves relative order within each half. That is
/// what makes a STABLE sort of the insertion sequence by final bucket index
/// reproduce the whole resize history without replaying it.
///
/// Known boundary, deliberately not modelled: a bucket that reaches eight
/// entries in a table of at least 64 becomes a red-black tree, and iterates in
/// the tree's order rather than its arrival order. It takes eight keys colliding
/// under the mask to reach, and the tree order needs `Comparable` tie-breaking
/// that has no meaning for every key type.
fn hash_order(vm: &mut VM, keys: &[Value], initial: usize) -> Vec<usize> {
    let n = table_size(keys.len(), initial);
    let mut idx: Vec<usize> = (0..keys.len()).collect();
    let buckets: Vec<u32> = keys.iter().map(|k| bucket_of(vm, k, n)).collect();
    idx.sort_by_key(|&i| buckets[i]); // stable: ties keep arrival order
    idx
}

/// `java.util.HashMap`'s default table size.
const DEFAULT_CAPACITY: usize = 16;

/// The bucket `key` occupies in a table of `n` buckets.
fn bucket_of(vm: &mut VM, key: &Value, n: usize) -> u32 {
    let h = hash_vm(vm, key, false) as u32;
    let spread = h ^ (h >> 16);
    spread & (n as u32 - 1)
}

/// The table size a `HashMap` holding `size` entries has reached, having started
/// at `initial` buckets.
///
/// The table doubles when a put takes the size past `0.75 * n`, so the final
/// size is the smallest power of two at or above `initial` that still leaves the
/// entries under that load factor.
fn table_size(size: usize, initial: usize) -> usize {
    let mut n = initial.max(1).next_power_of_two();
    while size * 4 > n * 3 {
        n *= 2;
    }
    n
}

/// Kotlin's `mapCapacity` — the initial capacity its `hashMapOf`/`hashSetOf`
/// request for a known element count. It is not the count: asking for `size`
/// buckets would resize immediately, so the builders pre-divide by the load
/// factor. The resulting table is often SMALLER than the default 16, which
/// changes the bucket mask and so the printed order.
fn map_capacity(expected: usize) -> usize {
    if expected < 3 {
        expected + 1
    } else {
        ((expected as f32 / 0.75f32) + 1.0f32) as usize
    }
}

/// The registered `Long`-field mask for a class tag (see [`LONG_FIELDS`]).
fn long_fields(class: String) -> Option<String> {
    LONG_FIELDS.with(|f| f.borrow().get(&class).cloned())
}

/// Record a class's `Long`-field mask. Registration rides on construction
/// rather than on class declaration because the mask travels in the same
/// metadata string the fields do; it is idempotent, so re-registering on every
/// `C(...)` costs one map write and keeps the emitter to a single token.
fn register_widths(class: &str, widths: &str) {
    if widths.is_empty() {
        return;
    }
    LONG_FIELDS.with(|f| f.borrow_mut().insert(class.to_string(), widths.to_string()));
}

/// Whether the declared type `class` is `ty` itself or lists it as a supertype.
fn type_is_a(class: &str, ty: &str) -> bool {
    class == ty
        || TYPES.with(|t| {
            t.borrow()
                .get(class)
                .is_some_and(|s| s.iter().any(|x| x == ty))
        })
}

/// Whether the declared type `class` reaches `java.lang.Throwable` — i.e. it was
/// declared as `class C(…) : Exception(…)` or below one.
fn type_is_throwable(class: &str) -> bool {
    type_is_a(class, "Throwable")
}

/// A heap-resident object: a class instance, a `List`, a `Map`, or a `Pair`.
/// Instances keep fields in declaration order (name-carrying) so a `data class`
/// can render `C(x=1, y=2)` and destructure via `componentN` faithfully.
#[derive(Clone)]
enum HeapObj {
    Instance {
        class: String,
        is_data: bool,
        fields: Vec<(String, Value)>,
        /// Index in `fields` at which this class's **own** (primary-constructor)
        /// properties begin — everything before it was inherited.
        ///
        /// Kotlin derives a `data class`'s `toString`/`equals`/`hashCode`/
        /// `componentN` from the primary constructor *alone*, so
        /// `data class Child(val name: String) : Base(7)` prints
        /// `Child(name=x)` and compares only `name`, while `child.id` still
        /// reads the inherited field. The record stays flat (property lookup
        /// wants every field); this marks where the derived members start.
        data_from: usize,
        /// How many fields from `data_from` the primary constructor supplied.
        /// The record continues past them with the class's BODY properties
        /// (`class C(val a: Int) { val b = 2 }`), which Kotlin's derived members
        /// deliberately do not see — `data class D(val a: Int) { val b = 2 }`
        /// prints `D(a=1)` and compares only `a`. So the derived members read
        /// `fields[data_from .. data_from + data_len]`, not the whole tail.
        data_len: usize,
    },
    List(Vec<Value>),
    /// A `Set`, kept as its insertion-ordered distinct elements. Kotlin's
    /// `setOf`/`mutableSetOf` build a `LinkedHashSet`, so iteration and display
    /// follow insertion order and are reproducible; equality, by contrast, is
    /// order-insensitive (`setOf(1, 2) == setOf(2, 1)`).
    Set(Vec<Value>),
    /// Insertion-ordered key/value pairs (Kotlin `mapOf` preserves order).
    Map(Vec<(Value, Value)>),
    Pair(Value, Value),
    /// A `Map.Entry`. Structurally a key/value couple like [`HeapObj::Pair`],
    /// but Kotlin keeps the two types apart and they OBSERVABLY differ: an entry
    /// renders as `k=v` where a pair renders as `(k, v)`, its `hashCode` is
    /// `key xor value` where a pair folds like the `data class` it is, and
    /// `mapOf(1 to "a").entries.first() == (1 to "a")` is `false`. Sharing one
    /// variant made all three wrong.
    Entry(Value, Value),
    /// A `Result`: the success value, or the throwable a `runCatching` block
    /// raised. Kotlin's `Result` is an inline class over exactly this union, and
    /// it renders as `Success(v)` / `Failure(<throwable>)`.
    Res {
        value: Value,
        err: Option<Value>,
    },
    /// A `by lazy` cell: the thunk that computes the value, and the value once
    /// it has been computed. The distinction from an eagerly-stored value is
    /// observable — the thunk runs at first READ, not at declaration — so the
    /// cell has to exist at runtime rather than being folded away.
    Lazy {
        thunk: Value,
        value: Option<Value>,
    },
    /// A `Triple`. Kotlin's `Pair`/`Triple` are ordinary `data class`es, but
    /// they render as `(a, b)` / `(a, b, c)` rather than `Name(x=…)`, so they
    /// get their own variants instead of riding on [`HeapObj::Instance`].
    Triple(Value, Value, Value),
    /// A first-class lambda: the body's chunk name-pool index (resolved to an
    /// entry via `Chunk::find_sub` at call time), its parameter count, and the
    /// values captured from the enclosing frame at creation (its upvalues, stored
    /// by value so a lambda outlives the frame it closed over).
    Closure {
        name_idx: u16,
        params: u8,
        captures: Vec<Value>,
    },
    /// The delegate `Delegates.observable`/`vetoable` answers: the value it
    /// holds, the handler to run on a write, and whether that handler's answer
    /// decides if the write happens. See [`KT_OBSERVE`].
    Observed {
        value: Value,
        on: Value,
        vetoable: bool,
    },
    /// A suspended `sequence { … }` block — see [`KT_YIELD`].
    ///
    /// While the block is parked, its frames and its slice of the operand stack
    /// live HERE and not on the VM, because the consumer goes on running on the
    /// same VM in between two pulls and would otherwise read the block's frame
    /// as its own. Each frame's `stack_base` is stored relative to the block's
    /// own base, so it can be put back at whatever depth the consumer happens to
    /// be at when it asks for the next element.
    Coro {
        /// The block itself, entered on the first pull.
        body: Value,
        /// Parked call frames, innermost last, with `stack_base` rebased to 0.
        frames: Vec<Frame>,
        /// The block's slice of the operand stack.
        stack: Vec<Value>,
        /// Where the block resumes — the op after the `KT_YIELD` that parked it.
        ip: usize,
        state: CoroState,
    },
    /// The `Iterator` an `iterator { … }` builder answers: a `sequence { … }`
    /// block driven one element at a time instead of by a pipeline. Unlike
    /// `sequence { … }` it is NOT re-iterable — Kotlin hands back the
    /// coroutine itself — so the [`HeapObj::Coro`] lives here for good.
    ///
    /// `hasNext` has to run the block up to its next `yield` to answer, and the
    /// element that run produced is held in `ahead` until `next` takes it, so
    /// the block runs once per element however often `hasNext` is asked.
    CoroIter {
        coro: Value,
        ahead: Option<Value>,
    },
    /// The `Iterator` of a lazy pipeline — `seq.iterator()`, and what a `for`
    /// loop over a [`HeapObj::Gen`] walks: one traversal, pulled an element at
    /// a time, with `ahead` parking what `hasNext` pulled exactly as
    /// [`HeapObj::CoroIter`] does.
    GenIter {
        cursor: Box<GenCursor>,
        ahead: Option<Value>,
    },
    /// A class object — `x::class` (a `kotlin.reflect.KClass`) or `x.javaClass`
    /// (a `java.lang.Class`). See [`KT_CLASS_REF`].
    Klass {
        /// `simpleName` — `Int`, `String`, `SingletonList`, `int`.
        simple: String,
        /// `qualifiedName` for a `KClass` (`kotlin.Int`), the binary `name` for
        /// a `java.lang.Class` (`java.lang.Integer`, `int`).
        qualified: String,
        /// A `java.lang.Class` rather than a `KClass`.
        java: bool,
        /// A PRIMITIVE java class, whose printed form is the bare name with no
        /// `class ` before it — `int`, not `class int`.
        primitive: bool,
        /// The type came from a `reified` binding rather than a written name.
        /// `Int::class.java` is `int`, but `T::class.java` with `T` reified to
        /// `Int` is `java.lang.Integer` — a reified type argument is the BOXED
        /// type at run time, there being nothing else for it to be.
        reified: bool,
    },
    /// A boxed `Float` — see [`KT_BOX_F32`]. Carries the `f32` itself, so the
    /// 32-bit width survives every position where the static type does not.
    F32(f32),
    /// A boxed `Long` — see [`KT_BOX_I64`]. The value is the same `i64` a bare
    /// `Value::Int` would hold; what the box carries is that it is a `Long`.
    I64(i64),
    /// A boxed `Byte` (`bits == 8`) or `Short` (`bits == 16`) — see
    /// [`KT_BOX_NARROW`]. The value is already inside the type's range.
    Narrow {
        bits: u8,
        v: i16,
    },
    /// An unsigned integer: `UByte`/`UShort`/`UInt`/`ULong` by `bits`, its
    /// value masked to that width. See [`KT_UNSIGNED`].
    Unsigned {
        bits: u8,
        v: u64,
    },
    /// A `java.math.BigInteger`. Its members and operators are in
    /// [`crate::bigint`]; see [`big_member`].
    Big(num_bigint::BigInt),
    /// The cursor `xs.iterator()` hands back: the collection it walks and how
    /// far along it is.
    ///
    /// It holds the SOURCE rather than a snapshot of the elements, so it reads
    /// through [`iter_len`]/[`iter_at`] — the same pair the `for (v in xs)`
    /// lowering walks with. That is what makes the two spellings agree about
    /// what a `Map` yields (a `Map.Entry` per step) and about a collection that
    /// changed underneath.
    Iter {
        src: Value,
        at: usize,
        /// The index `next`/`previous` last returned, which `remove` and `set`
        /// act on; `-1` when there is none (before the first step, or after a
        /// `remove`/`add`).
        last: i64,
    },
    /// An `IntRange` / `IntProgression`. See [`RangeObj`].
    Range(RangeObj),
    /// A `ClosedFloatingPointRange` — `1.0..3.0` (`ClosedDoubleRange`) or
    /// `1.0f..3.0f` (`ClosedFloatRange`). Kept apart from [`RangeObj`] because
    /// it is not a progression at all: no step, no elements, no iteration —
    /// `for (x in 1.0..3.0)` does not compile — only `start`, `endInclusive`,
    /// an IEEE `<=` membership test, and `isEmpty()` when `start > end`.
    ///
    /// The endpoints stay as the typed values they were built from (a
    /// `Value::Float` or a boxed `Float`), so `start` reads back at the width
    /// it was written and the class is told from the first endpoint.
    FloatRange {
        start: Value,
        end: Value,
    },
    /// A throwable: its fully-qualified JVM class name (`java.lang.RuntimeException`)
    /// and the constructor message (`None` for the no-arg form, whose `message`
    /// is Kotlin `null`). Kept apart from [`HeapObj::Instance`] because a
    /// throwable has no ordered field record and renders as `fqn` / `fqn: message`.
    Exc {
        class: String,
        msg: Option<String>,
    },
    /// A `Grouping` — the source elements and the key selector `groupingBy`
    /// was handed, held until a terminal operation asks for something.
    ///
    /// Kotlin's `Grouping` is an interface over exactly this pair, and it is
    /// deliberately lazy: `groupingBy { }.eachCount()` counts per key without
    /// ever building the per-key lists `groupBy` allocates.
    Grouping {
        items: Vec<Value>,
        key: Value,
    },
    /// A JVM array. `desc` is its JVM type descriptor (`"[I"`,
    /// `"[Ljava.lang.Integer;"`, …), which only exists to reproduce the
    /// `toString` form — arrays inherit `Object.toString`, so Kotlin prints them
    /// as `<descriptor>@<identity hash>`.
    Array {
        items: Vec<Value>,
        desc: String,
    },
    /// A `java.lang.StringBuilder`, as its content in UTF-16 code units plus the
    /// capacity of the array holding them.
    ///
    /// Code units rather than a Rust `String` because every index a builder
    /// takes is a JVM `char` offset, and the two disagree the moment a
    /// supplementary character appears: `StringBuilder("a😀b")` has `length` 4,
    /// `[1]` is the HIGH SURROGATE `\uD83D`, and `deleteCharAt(1)` leaves a
    /// three-unit sequence with half a pair in it — none of which a `String`
    /// can even represent, let alone index.
    ///
    /// `cap` is carried because `capacity()` is observable and its growth is
    /// specified: a builder starts at 16 (`StringBuilder()`), at
    /// `initial.length + 16` (`StringBuilder(text)`), or at the requested size,
    /// and an append that does not fit grows it to `max(2 * cap + 2, needed)`.
    Builder {
        units: Vec<u16>,
        cap: usize,
    },
    /// A LAZY sequence — `generateSequence(seed) { next }` plus the pipeline
    /// stages applied to it.
    ///
    /// Every other sequence here is a materialized `List`, which is right
    /// because every other one is finite. `generateSequence` is not: its step
    /// runs until it answers `null`, and `generateSequence(1) { it * 2 }` never
    /// does. So this one carries the recipe instead of the elements, and only a
    /// terminal operation pulls — which is what makes `.take(5).toList()` a
    /// five-element list rather than a hang.
    Gen {
        /// The `sequence { … }` BLOCK this pipeline pulls from, or `None` for
        /// the `generateSequence(seed) { … }` form below. The two are the same
        /// pipeline over two different SOURCES; everything downstream — `map`,
        /// `filter`, `take` — is written once against both.
        ///
        /// The block and not a live coroutine, because Kotlin's `sequence { … }`
        /// is RE-ITERABLE: its `iterator()` enters the block afresh every time,
        /// so `s.toList()` followed by `s.map { … }.toList()` reads it twice.
        /// A traversal instantiates its own coroutine from this, which is also
        /// what keeps two pipelines built from one sequence independent.
        block: Option<Value>,
        /// The LIST this pipeline pulls from, for `asSequence()` — the third
        /// source, and the only finite one. It is kept whole and re-read from
        /// the front on every traversal, exactly as `block` is re-entered,
        /// because a `Sequence` over a list is re-iterable.
        ///
        /// Materializing it instead was not a laziness OPTIMIZATION to skip:
        /// `listOf(1, 0).asSequence().map { 10 / it }.take(1).toList()` is
        /// `[10]` in Kotlin, because the second element is never mapped, and
        /// an eager pipeline divides by zero and reports a fault instead.
        items: Option<Vec<Value>>,
        /// The next element to yield, or `None` once the step answered `null`.
        seed: Option<Value>,
        /// `(T) -> T?` — the step. Answering Kotlin `null` ends the sequence.
        step: Value,
        stages: Vec<Stage>,
    },
    /// A `Comparator` built by `compareBy` and extended by `thenBy`: an ORDERED
    /// chain of `(selector closure, descending)` keys, compared left to right
    /// with the first non-equal key deciding.
    ///
    /// The chain is kept rather than folded into one closure because `thenBy`
    /// answers a NEW comparator over the same keys plus one — Kotlin's
    /// comparators are immutable — and because each key carries its own
    /// direction: `compareBy { a }.thenByDescending { b }` sorts ascending by
    /// `a` and descending by `b`, which a single sign cannot express.
    Comparator(Vec<(Value, bool)>),
    /// A `kotlin.random.Random` — the stdlib's `XorWowRandom`, whose six words
    /// of state (`x`, `y`, `z`, `w`, `v`, `addend`) are all a seeded generator
    /// is, so a program seeding it draws the reference's exact sequence.
    Random([i32; 6]),
    /// A `java.util.Random` — the JDK's 48-bit linear congruential generator,
    /// whose whole state is this (already scrambled) seed. See
    /// [`jrandom_method`].
    JRandom(i64),
    /// A `kotlin.text.Regex` — see [`crate::regex`].
    Regex(Rc<KRegex>),
    /// A `MatchResult`: the regex and input it came from (which `next()`
    /// resumes over) and the byte span of the match and of each group.
    RegexMatch {
        re: Rc<KRegex>,
        text: Rc<str>,
        groups: Vec<Option<(usize, usize)>>,
    },
    /// A `MatchGroup` — one captured group's text and its UTF-16 index range.
    MatchGroup {
        value: String,
        first: i64,
        last: i64,
    },
}

/// How far a `sequence { … }` block has got.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CoroState {
    /// Never entered; the next pull starts it.
    Fresh,
    /// Parked at a `yield`; the next pull puts its frames back.
    Suspended,
    /// Ran off the end of the block; every further pull answers nothing.
    Done,
}

/// One stage of a lazy [`HeapObj::Gen`] pipeline, in application order.
///
/// Only the stages that can be applied ONE ELEMENT AT A TIME are here. A stage
/// that has to see the whole sequence (`sorted`, `distinct`, `groupBy`) cannot
/// be lazy at all, so it materializes instead — and on an endless generator
/// that is a fault, not an answer, which is also what the reference toolchain
/// gives you (it hangs).
#[derive(Clone)]
enum Stage {
    Map(Value),
    /// `onEach` — runs the action on the element and passes it through.
    OnEach(Value),
    /// `filter` when `true`, `filterNot` when `false`.
    Filter(Value, bool),
    /// `takeWhile` — ends the sequence at the first element that fails.
    TakeWhile(Value),
    /// `dropWhile`, with the flag recording that it has already stopped
    /// dropping. It is per-PULL state, which is why a pipeline is cloned into
    /// each new `Gen` rather than shared.
    DropWhile(Value, bool),
    Take(i64),
    Drop(i64),
    /// `withIndex` — pairs each element with the count of elements that
    /// reached this stage before it, as an `IndexedValue`.
    WithIndex(i64),
}

/// Kotlin's `IndexedValue(index, value)` — a `data class`, so it displays,
/// compares and destructures as one.
fn indexed_value(index: i64, value: Value) -> Value {
    alloc(HeapObj::Instance {
        class: "IndexedValue".to_string(),
        is_data: true,
        fields: vec![
            ("index".to_string(), Value::Int(index)),
            ("value".to_string(), value),
        ],
        data_from: 0,
        data_len: 2,
    })
}

/// The most elements a terminal operation will pull from a generator before
/// giving up. A pipeline with no bound is an infinite loop — the reference
/// toolchain hangs on one — and a diagnosis beats a hang.
const GEN_PULL_CAP: usize = 1_000_000;

/// Which syntactic form produced a range. This is not cosmetic: `a..b` and
/// `a until b` build an `IntRange`, whose `toString` is `first..last`, while
/// `a downTo b` and any `step` build an `IntProgression`, whose `toString` is
/// `first..last step n` (or `first downTo last step n`). Reproducing Kotlin's
/// printed form therefore needs the distinction kept at runtime.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RangeForm {
    /// `a..b` — an `IntRange`.
    Inclusive = 0,
    /// `a until b` — an `IntRange` over `a..(b-1)`.
    Until = 1,
    /// `a downTo b` — an `IntProgression` with step `-1`.
    DownTo = 2,
}

/// A range value: `first`, the *raw* endpoint `end` the source named, and the
/// signed `step`. `progression` marks the `IntProgression` display form.
///
/// `end` is kept raw rather than normalized because the two Kotlin types differ
/// in what they print: an `IntRange` prints the endpoint it was built with,
/// while an `IntProgression` prints its last *reachable* element
/// (`1..10 step 2` prints `1..9 step 2`). [`RangeObj::last`] derives the latter.
#[derive(Clone, Copy)]
struct RangeObj {
    first: i64,
    end: i64,
    step: i64,
    progression: bool,
    /// `'a'..'z'` — a `CharRange`/`CharProgression`. The endpoints are kept as
    /// code units (so the arithmetic below is shared verbatim); this only
    /// decides that its elements and its printed form are characters.
    is_char: bool,
    /// `1u..3u` — a `UIntRange`/`ULongRange` of this width (0 for a signed
    /// one). A `UIntRange`'s endpoints ride as the values themselves; a
    /// `ULongRange`'s with the sign bit flipped, which maps unsigned order onto
    /// signed order so every comparison below holds (stepping is unchanged:
    /// the flip is an addition of 2^63). The elements are boxed back into the
    /// unsigned type.
    unsigned: u8,
    /// `1L..3L` — a `LongRange`/`LongProgression`. Its endpoints ride as the
    /// same `i64`s an `IntRange`'s do; this decides that its elements are boxed
    /// `Long`s (see [`KT_BOX_I64`]), that it answers its own class, `equals`
    /// and `hashCode`, and which erased values its `contains` lets in.
    long: bool,
}

impl RangeObj {
    fn new(first: i64, end: i64, form: RangeForm, is_char: bool) -> RangeObj {
        match form {
            RangeForm::Inclusive => RangeObj {
                first,
                end,
                step: 1,
                progression: false,
                is_char,
                unsigned: 0,
                long: false,
            },
            // `until` is exclusive: it builds the `IntRange` `first..(end-1)`.
            // Kotlin guards the underflow by yielding an empty range instead of
            // wrapping past `Int.MIN_VALUE`.
            RangeForm::Until => RangeObj {
                first,
                end: end.wrapping_sub(1),
                step: 1,
                progression: false,
                is_char,
                unsigned: 0,
                long: false,
            },
            RangeForm::DownTo => RangeObj {
                first,
                end,
                step: -1,
                progression: true,
                is_char,
                unsigned: 0,
                long: false,
            },
        }
    }

    /// The last element the progression actually reaches — Kotlin's
    /// `getProgressionLastElement`. An empty progression reports the raw
    /// endpoint (which is what Kotlin prints for, e.g., `1..0 step 2`).
    fn last(&self) -> i64 {
        if self.step > 0 {
            if self.first >= self.end {
                self.end
            } else {
                self.end - difference_modulo(self.end, self.first, self.step)
            }
        } else if self.first <= self.end {
            self.end
        } else {
            self.end + difference_modulo(self.first, self.end, -self.step)
        }
    }

    /// How many elements the range yields (0 when empty).
    fn count(&self) -> i64 {
        let last = self.last();
        if self.step > 0 {
            if self.first > last {
                0
            } else {
                (last - self.first) / self.step + 1
            }
        } else if self.first < last {
            0
        } else {
            (self.first - last) / -self.step + 1
        }
    }

    /// Element `i` (0-based), unchecked — callers bound `i` by [`RangeObj::count`].
    fn at(&self, i: i64) -> i64 {
        self.first + i * self.step
    }

    /// Element `i` as the Kotlin value it is — a `Char` for a `CharRange`.
    fn value_at(&self, i: i64) -> Value {
        self.wrap(self.at(i))
    }

    /// How an endpoint prints — a character, an unsigned number, or a number —
    /// without allocating, since a render walk holds the heap.
    fn elem_string(&self, n: i64) -> String {
        if self.is_char {
            char_string(n)
        } else if self.unsigned == 64 {
            ((n ^ i64::MIN) as u64).to_string()
        } else if self.unsigned > 0 {
            (n as u64).to_string()
        } else {
            n.to_string()
        }
    }

    /// The simple class name of a signed range — `IntRange`, `LongProgression`,
    /// `CharRange`, … (an unsigned one is named by its own arm).
    fn class_name(&self) -> &'static str {
        match (self.is_char, self.long, self.progression) {
            (true, _, true) => "CharProgression",
            (true, _, false) => "CharRange",
            (false, true, true) => "LongProgression",
            (false, true, false) => "LongRange",
            (false, false, true) => "IntProgression",
            (false, false, false) => "IntRange",
        }
    }

    /// Wrap a code point drawn from this range in its element type.
    fn wrap(&self, n: i64) -> Value {
        if self.is_char {
            char_of(n)
        } else if self.unsigned == 64 {
            make_unsigned(64, (n ^ i64::MIN) as u64)
        } else if self.unsigned > 0 {
            make_unsigned(self.unsigned, n as u64)
        } else if self.long {
            box_i64(n)
        } else {
            Value::Int(n)
        }
    }

    /// Membership: within the bounds AND on a step boundary. Kotlin's
    /// `IntRange.contains` is a plain bounds test, and an `IntProgression`'s is
    /// an iteration — both agree with this formulation.
    fn contains(&self, v: i64) -> bool {
        let last = self.last();
        let (lo, hi) = if self.step > 0 {
            (self.first, last)
        } else {
            (last, self.first)
        };
        v >= lo && v <= hi && (v - self.first) % self.step == 0
    }

    /// `value in self` — the element kind first, then [`RangeObj::contains`].
    ///
    /// `typed` says the value's STATIC type is `Int` or `Long`, which is where
    /// Kotlin resolves the numeric overloads: `IntRange.contains(Int)`,
    /// `LongRange.contains(Long)` and the `ClosedRange<Int>.contains(Long)` /
    /// `ClosedRange<Long>.contains(Int)` extensions, so either width is a
    /// member of either range. An ERASED value — `when (x: Any?) { in r -> }`
    /// — resolves to `Iterable<Any?>.contains` instead, i.e. `equals` against
    /// each element: a boxed `Long` equals no `IntRange` element and an `Int`
    /// no `LongRange` one, while a `Double`, a `String` or `null` equals
    /// neither.
    fn holds(&self, value: &Value, typed: bool) -> bool {
        let boxed_long = i64_box(value);
        let kind_fits = if self.is_char {
            is_char(value)
        } else if self.unsigned > 0 {
            unsigned_box(value).is_some()
        } else if typed {
            matches!(value, Value::Int(_)) || boxed_long.is_some()
        } else if self.long {
            boxed_long.is_some()
        } else {
            matches!(value, Value::Int(_))
        };
        let n = if self.unsigned == 64 {
            num_of(value) ^ i64::MIN
        } else {
            boxed_long.unwrap_or_else(|| num_of(value))
        };
        kind_fits && self.contains(n)
    }

    fn to_vec(self) -> Vec<Value> {
        (0..self.count()).map(|i| self.value_at(i)).collect()
    }
}

/// Kotlin's `differenceModulo(a, b, c)` — `(a mod c) - (b mod c)` reduced into
/// `[0, c)`. Used to snap a progression's endpoint onto a step boundary.
fn difference_modulo(a: i64, b: i64, c: i64) -> i64 {
    let m = a.rem_euclid(c) - b.rem_euclid(c);
    m.rem_euclid(c)
}

/// Clear the object heap. Called on every VM install so a fresh run starts with
/// no residual objects (handles are per-run identities).
fn reset_heap() {
    HEAP.with(|h| h.borrow_mut().clear());
    CAUSES.with(|c| c.borrow_mut().clear());
    COLL_ORDER.with(|c| c.borrow_mut().clear());
    COLL_CMP.with(|c| c.borrow_mut().clear());
    MATCH_GROUPS.with(|c| c.borrow_mut().clear());
    COLL_UNORDERED.with(|d| d.borrow_mut().clear());
    COLL_LITERAL_TAG.with(|t| t.borrow_mut().clear());
    MAP_INDEX.with(|t| t.borrow_mut().clear());
    LIST_IMPL.with(|t| t.borrow_mut().clear());
    SEQ_VIEW.with(|t| t.borrow_mut().clear());
    MAP_VIEWS.with(|t| t.borrow_mut().clear());
    SUBLISTS.with(|t| t.borrow_mut().clear());
    VIEWS_LIVE.with(|l| l.set(false));
    BACKING_WRITES.with(|t| t.borrow_mut().clear());
    VIEW_SEEN.with(|t| t.borrow_mut().clear());
    REVERSED_VIEWS.with(|t| t.borrow_mut().clear());
    SUB_MOD.with(|t| t.borrow_mut().clear());
    SORTED_VIEWS.with(|t| t.borrow_mut().clear());
    ONCE_TOKEN.with(|t| t.borrow_mut().clear());
    ONCE_CONSUMED.with(|t| t.borrow_mut().clear());
    ITER_END.with(|c| *c.borrow_mut() = None);
    UNIT.with(|u| *u.borrow_mut() = None);
    MOD_COUNTS.with(|t| t.borrow_mut().clear());
    CHAR_CATEGORY_VALUES.with(|t| t.borrow_mut().clear());
    FAILED_INIT.with(|f| f.borrow_mut().clear());
    SUPPRESSED.with(|s| s.borrow_mut().clear());
    STACK_TRACES.with(|t| t.borrow_mut().clear());
    LAMBDA_LINES.with(|t| t.borrow_mut().clear());
    LATEINIT_GETTERS.with(|t| t.borrow_mut().clear());
    GETTER_FRAME.with(|f| f.borrow_mut().take());
    STACK_PREFIX.with(|t| t.borrow_mut().clear());
    INIT_DEPTH.with(|d| d.set(0));
    TYPES.with(|t| t.borrow_mut().clear());
    TOSTRING_SUBS.with(|t| t.borrow_mut().clear());
    EQUALS_SUBS.with(|t| t.borrow_mut().clear());
    HASHCODE_SUBS.with(|t| t.borrow_mut().clear());
    COMPARE_SUBS.with(|t| t.borrow_mut().clear());
    OPER_SUBS.with(|t| t.borrow_mut().clear());
    REIFIED.with(|r| r.borrow_mut().clear());
    PENDING.with(|p| *p.borrow_mut() = None);
    NLR.with(|n| *n.borrow_mut() = None);
    STASH.with(|s| s.borrow_mut().clear());
}

// ── Exception unwinding ────────────────────────────────────────────────────
//
// fusevm has no unwind opcode and kotlinrs lowers `fun`s to fusevm's *native*
// `Op::Call` frames, so a thrown exception cannot longjmp out of a frame. `try`
// is therefore a cooperative two-part protocol, the same one the sibling
// frontends (javars, scalars) converged on:
//
//   * **Runtime half (here).** A raise parks the throwable in [`PENDING`]
//     instead of halting, provided the program contains a `try` at all
//     (`EXC_ENABLED`). Every builtin with an observable side effect (printing,
//     closure invocation) short-circuits while [`unwinding`] holds, so nothing
//     escapes between the raise and its handler.
//   * **Compile-time half (`crate::compiler`).** In a program that contains a
//     `try`, the compiler emits a [`KT_EXC_PENDING`] test after every statement;
//     the innermost enclosing construct decides where a `true` answer jumps —
//     out of a loop, out of a `fun` frame, into a `catch` dispatch, or into the
//     terminal abort at the end of `main`.
//
// Unwinding is therefore *statement-granular*: a raise mid-way through a
// statement finishes evaluating that statement's remaining operands (on garbage
// values, with side-effecting builtins suppressed) before control reaches the
// handler; the handler's [`KT_EXC_CUT`] then discards those stranded operands.
// A program with no `try` pays nothing — no check is emitted and a fault halts
// exactly as it did before.

/// One `StackTraceElement` as recorded: `(class, method, line)`.
type TraceFrame = (String, String, Option<u32>);

thread_local! {
    /// Throwable handle → the frames live when user code constructed it, as
    /// `(class, method, line)`, innermost first — what `stackTrace` reads. A
    /// throwable the runtime raised itself has none (see `stackTrace` below).
    static STACK_TRACES: RefCell<std::collections::HashMap<u32, Vec<TraceFrame>>> =
        RefCell::new(std::collections::HashMap::new());
    /// `"Class\0prop"` (or `"\0prop"` for a top-level property) → the getter
    /// frame a read of that non-`private` `lateinit` property runs through:
    /// `(declaring class, getter, declaration line)`, the class empty for the
    /// file facade. Registered before `main` (see `KT_LATEINIT` arg 4).
    static LATEINIT_GETTERS: RefCell<std::collections::HashMap<String, TraceFrame>> =
        RefCell::new(std::collections::HashMap::new());
    /// The getter frame of the `lateinit` read now faulting, which heads the
    /// trace [`record_runtime_trace`] records for it.
    static GETTER_FRAME: RefCell<Option<TraceFrame>> = const { RefCell::new(None) };
}

/// The source file name a `StackTraceElement` names, and the facade class
/// (`main.kt` → `MainKt`) its top-level functions belong to. Process-wide:
/// the program runs on an interpreter thread of its own.
static SOURCE_FILE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn source_file() -> String {
    SOURCE_FILE
        .get()
        .cloned()
        .unwrap_or_else(|| "main.kt".to_string())
}

/// Name the program's source file, for `StackTraceElement.fileName` and the
/// `…Kt` facade class of its top-level functions. Defaults to `main.kt`.
pub fn set_source_file(path: &str) {
    let name = std::path::Path::new(path)
        .file_name()
        .map_or("main.kt".to_string(), |n| n.to_string_lossy().into_owned());
    let _ = SOURCE_FILE.set(name);
}

/// The prefix of the chunk name the compiler adds for each `inline fun`'s
/// sub (`$inline$twice`): the JVM copies an inline function into its caller,
/// so its sub owns no stack-trace frame.
pub const INLINE_MARK: &str = "$inline$";

/// The facade class Kotlin compiles a file's top-level functions into:
/// `lv.kt` → `LvKt`, with each character no Java identifier takes as `_`.
fn facade_class() -> String {
    let file = source_file();
    let stem = file.strip_suffix(".kt").unwrap_or(&file);
    let mut out: String = stem
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if let Some(first) = out.get(0..1) {
        out.replace_range(0..1, &first.to_uppercase());
    }
    out + "Kt"
}

/// The JVM `(class, method)` a kotlinrs subroutine runs as, or `None` for one
/// that has no frame of its own there: a lambda (inlined into its caller by
/// `run`/`let`/…), or an internal entry.
/// For a constructor sub's member name, whether it is the allocating WRAPPER
/// (`$init`, `$ctorN`, `$init$superN`, which call the INTO form) or the
/// constructor proper (`$into`, `$ctorN$into`, `$into$superN`); `None` for
/// any other member. Both are the JVM's one `<init>` frame.
fn ctor_wrapper(member: &str) -> Option<bool> {
    if member == "$into" || member.starts_with("$into$super") {
        return Some(false);
    }
    if member == "$init" || member.starts_with("$init$super") {
        return Some(true);
    }
    let n = member.strip_prefix("$ctor")?;
    match n.split_once('$') {
        Some((d, "into")) if d.chars().all(|c| c.is_ascii_digit()) => Some(false),
        None if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => Some(true),
        _ => None,
    }
}

fn jvm_frame(sub: &str) -> Option<(String, String)> {
    // A lambda's sub name carries its JVM class and method (see the
    // compiler's `LambdaCtx`); one compiled outside any function has none.
    if sub.starts_with("$lambda$") {
        let mut parts = sub.split('\x1f').skip(1);
        let (class, method) = (parts.next()?, parts.next()?);
        let class = if class.is_empty() {
            facade_class()
        } else {
            class.to_string()
        };
        // A class-compiled lambda runs as `invoke` on the class whose name
        // suffix the method field carries (see the compiler's `LambdaFrame`).
        if lambda_mode(sub) == Some("cls") {
            return Some((class + method, "invoke".to_string()));
        }
        return Some((class, method.to_string()));
    }
    let base = sub.split_once("$ov").map_or(sub, |(b, _)| b);
    if let Some((class, member)) = base.split_once('#') {
        let class = class.replace('.', "$");
        return match member {
            m if ctor_wrapper(m).is_some() => Some((class, "<init>".to_string())),
            // An `object`'s lazy initializer is its class initializer.
            "$clinit" => Some((class, "<clinit>".to_string())),
            m if m.starts_with('$') => None,
            m => Some((class, m.to_string())),
        };
    }
    if let Some((_, name)) = base.split_once("$ext$") {
        return Some((facade_class(), name.to_string()));
    }
    Some((facade_class(), base.to_string()))
}

/// One JDK or Kotlin-stdlib frame a runtime-raised throwable's JVM trace
/// starts with: `(module, class, method, file, line)`, the module empty for
/// the stdlib. Measured on `kotlinc` 2.4.21 / JRE 21.0.12.1.
type JdkFrame = (&'static str, &'static str, &'static str, &'static str, u32);

/// `Objects.checkIndex`'s own frames, in front of every `ArrayList` index check.
const CHECK_INDEX: [JdkFrame; 4] = [
    (
        "java.base",
        "jdk.internal.util.Preconditions",
        "outOfBounds",
        "Preconditions.java",
        100,
    ),
    (
        "java.base",
        "jdk.internal.util.Preconditions",
        "outOfBoundsCheckIndex",
        "Preconditions.java",
        106,
    ),
    (
        "java.base",
        "jdk.internal.util.Preconditions",
        "checkIndex",
        "Preconditions.java",
        302,
    ),
    (
        "java.base",
        "java.util.Objects",
        "checkIndex",
        "Objects.java",
        385,
    ),
];

/// The `Preconditions` frames in front of a `String` bounds check.
const STRING_PRECONDITIONS: [JdkFrame; 5] = [
    (
        "java.base",
        "jdk.internal.util.Preconditions$1",
        "apply",
        "Preconditions.java",
        55,
    ),
    (
        "java.base",
        "jdk.internal.util.Preconditions$1",
        "apply",
        "Preconditions.java",
        52,
    ),
    (
        "java.base",
        "jdk.internal.util.Preconditions$4",
        "apply",
        "Preconditions.java",
        213,
    ),
    (
        "java.base",
        "jdk.internal.util.Preconditions$4",
        "apply",
        "Preconditions.java",
        210,
    ),
    (
        "java.base",
        "jdk.internal.util.Preconditions",
        "outOfBounds",
        "Preconditions.java",
        98,
    ),
];

thread_local! {
    /// The member or index operation the host ran last, and its receiver's
    /// kind — what [`jdk_prefix`] reads to name the JDK method a runtime fault
    /// came out of.
    static LAST_OP: RefCell<(String, ReceiverKind, usize)> =
        const { RefCell::new((String::new(), ReceiverKind::Other, 0)) };
    /// The read-only class behind [`LAST_OP`]'s receiver when it is a `List`
    /// (see [`ro_list`]); `None` for an `ArrayList`, and for any other kind.
    static LAST_RO: Cell<Option<RoList>> = const { Cell::new(None) };
    /// The JVM class of the `Set`/`Map` an iterator receiver of [`LAST_OP`]
    /// walks (see [`coll_jvm_class`]); empty for any other receiver.
    static LAST_ITER_SRC: RefCell<String> = const { RefCell::new(String::new()) };
    /// Runtime-raised throwable → the JDK/stdlib frames in front of its user
    /// frames.
    static STACK_PREFIX: RefCell<std::collections::HashMap<u32, Vec<JdkFrame>>> =
        RefCell::new(std::collections::HashMap::new());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiverKind {
    List,
    Str,
    Map,
    /// An iterator over an empty read-only list — Kotlin's `EmptyIterator`.
    EmptyIter,
    /// An iterator over a `MutableList` — `ArrayList$Itr`.
    ArrayListIter,
    /// `kotlin.collections.ArrayDeque`.
    Deque,
    /// A `Set` — every stdlib member on it is the `Iterable` overload.
    Set,
    /// A `Sequence`.
    Seq,
    Other,
}

/// Note `name` on `recv` with `arity` arguments as the operation running now —
/// see [`LAST_OP`].
fn note_op(name: &str, recv: &Value, arity: usize) {
    let iter_src = with_obj(recv, |o| match o {
        HeapObj::Iter { src, .. } => Some(src.clone()),
        _ => None,
    })
    .flatten();
    let kind = match (recv, iter_src) {
        (Value::Str(_), _) => ReceiverKind::Str,
        (_, Some(src)) if with_obj(&src, |o| matches!(o, HeapObj::List(_))).unwrap_or(false) => {
            match (ro_list(&src).is_some(), iter_len(&src)) {
                (true, Some(0)) => ReceiverKind::EmptyIter,
                (false, _) => ReceiverKind::ArrayListIter,
                _ => ReceiverKind::Other,
            }
        }
        _ if is_deque(Some(recv)) => ReceiverKind::Deque,
        _ if is_sequence_view(recv) => ReceiverKind::Seq,
        _ => with_obj(recv, |o| match o {
            HeapObj::List(_) => ReceiverKind::List,
            HeapObj::Map(_) => ReceiverKind::Map,
            HeapObj::Set(_) => ReceiverKind::Set,
            HeapObj::Gen { .. } | HeapObj::Coro { .. } => ReceiverKind::Seq,
            _ => ReceiverKind::Other,
        })
        .unwrap_or(ReceiverKind::Other),
    };
    LAST_OP.with(|o| {
        let mut o = o.borrow_mut();
        o.0.clear();
        o.0.push_str(name);
        o.1 = kind;
        o.2 = arity;
    });
    LAST_RO.with(|r| {
        r.set(if kind == ReceiverKind::List {
            ro_list(recv)
        } else {
            None
        })
    });
    let iter_coll = with_obj(recv, |o| match o {
        HeapObj::Iter { src, .. } => Some(src.clone()),
        _ => None,
    })
    .flatten()
    .and_then(|src| {
        // A map's `keys`/`values`/`entries` view iterates with the MAP's
        // own iterator class for that projection: `CLASS#view`.
        if let Some((map, view)) = map_view_of(&src) {
            let len = with_obj(&map, |o| match o {
                HeapObj::Map(entries) => Some(entries.len()),
                _ => None,
            })
            .flatten()?;
            let view = match view {
                MapView::Keys => "keys",
                MapView::Values => "values",
                MapView::Entries => "entries",
            };
            return Some(format!("{}#{view}", coll_jvm_class(&map, len, false).0));
        }
        let shape = with_obj(&src, |o| match o {
            HeapObj::Set(items) => Some((items.len(), true)),
            HeapObj::Map(entries) => Some((entries.len(), false)),
            _ => None,
        })
        .flatten()?;
        Some(coll_jvm_class(&src, shape.0, shape.1).0)
    });
    LAST_ITER_SRC.with(|c| {
        let mut c = c.borrow_mut();
        c.clear();
        if let Some(class) = iter_coll {
            c.push_str(&class);
        }
    });
}

/// The JDK/stdlib frames the JVM trace of the runtime-raised `class: msg`
/// starts with, when the operation that raised it ([`LAST_OP`]) is one of the
/// measured ones; empty otherwise, which is also the exact answer for the
/// faults the JVM raises in the user's own frame (`/ by zero`, `!!`, `as`,
/// `require`/`check`/`error`, an array index).
fn jdk_prefix(class: &str, msg: &str) -> Vec<JdkFrame> {
    let (op, kind, arity) = LAST_OP.with(|o| o.borrow().clone());
    let with = |head: &[JdkFrame], tail: &[JdkFrame]| [head, tail].concat();
    let list = kind == ReceiverKind::List;
    let oob = msg.contains(" out of bounds for length ");
    match (class, op.as_str()) {
        ("java.lang.IndexOutOfBoundsException", "get") if list && oob => with(
            &CHECK_INDEX,
            &[(
                "java.base",
                "java.util.ArrayList",
                "get",
                "ArrayList.java",
                427,
            )],
        ),
        ("java.lang.IndexOutOfBoundsException", "removeAt") if list && oob => with(
            &CHECK_INDEX,
            &[(
                "java.base",
                "java.util.ArrayList",
                "remove",
                "ArrayList.java",
                551,
            )],
        ),
        ("java.lang.IndexOutOfBoundsException", "set") if list && oob => with(
            &CHECK_INDEX,
            &[(
                "java.base",
                "java.util.ArrayList",
                "set",
                "ArrayList.java",
                470,
            )],
        ),
        ("java.lang.IndexOutOfBoundsException", "get" | "elementAt")
            if list && msg.starts_with("Index: ") =>
        {
            vec![(
                "java.base",
                "java.util.Collections$SingletonList",
                "get",
                "Collections.java",
                5180,
            )]
        }
        ("java.lang.IndexOutOfBoundsException", "get")
            if list && msg.starts_with("Empty list doesn't contain") =>
        {
            vec![
                (
                    "",
                    "kotlin.collections.EmptyList",
                    "get",
                    "Collections.kt",
                    37,
                ),
                (
                    "",
                    "kotlin.collections.EmptyList",
                    "get",
                    "Collections.kt",
                    25,
                ),
            ]
        }
        ("java.lang.ArrayIndexOutOfBoundsException", "get") if list => {
            vec![(
                "java.base",
                "java.util.Arrays$ArrayList",
                "get",
                "Arrays.java",
                4266,
            )]
        }
        ("java.lang.StringIndexOutOfBoundsException", "get") if kind == ReceiverKind::Str => with(
            &STRING_PRECONDITIONS,
            &[
                (
                    "java.base",
                    "jdk.internal.util.Preconditions",
                    "outOfBoundsCheckIndex",
                    "Preconditions.java",
                    106,
                ),
                (
                    "java.base",
                    "jdk.internal.util.Preconditions",
                    "checkIndex",
                    "Preconditions.java",
                    302,
                ),
                (
                    "java.base",
                    "java.lang.String",
                    "checkIndex",
                    "String.java",
                    4822,
                ),
                (
                    "java.base",
                    "java.lang.StringLatin1",
                    "charAt",
                    "StringLatin1.java",
                    46,
                ),
                (
                    "java.base",
                    "java.lang.String",
                    "charAt",
                    "String.java",
                    1544,
                ),
            ],
        ),
        ("java.lang.NumberFormatException", "toInt") if msg.starts_with("For input string") => {
            let mut v = vec![
                (
                    "java.base",
                    "java.lang.NumberFormatException",
                    "forInputString",
                    "NumberFormatException.java",
                    67,
                ),
                (
                    "java.base",
                    "java.lang.Integer",
                    "parseInt",
                    "Integer.java",
                    662,
                ),
            ];
            // `toInt()` reaches `parseInt(s, 10)` through `parseInt(s)`.
            if arity == 0 {
                v.push((
                    "java.base",
                    "java.lang.Integer",
                    "parseInt",
                    "Integer.java",
                    778,
                ));
            }
            v
        }
        ("java.lang.StringIndexOutOfBoundsException", "substring")
            if kind == ReceiverKind::Str && msg.starts_with("Range [") =>
        {
            let mut v = with(
                &STRING_PRECONDITIONS,
                &[
                    (
                        "java.base",
                        "jdk.internal.util.Preconditions",
                        "outOfBoundsCheckFromToIndex",
                        "Preconditions.java",
                        112,
                    ),
                    (
                        "java.base",
                        "jdk.internal.util.Preconditions",
                        "checkFromToIndex",
                        "Preconditions.java",
                        349,
                    ),
                    (
                        "java.base",
                        "java.lang.String",
                        "checkBoundsBeginEnd",
                        "String.java",
                        4855,
                    ),
                    (
                        "java.base",
                        "java.lang.String",
                        "substring",
                        "String.java",
                        2823,
                    ),
                ],
            );
            // `substring(begin)` is `substring(begin, length())`.
            if arity == 1 {
                v.push((
                    "java.base",
                    "java.lang.String",
                    "substring",
                    "String.java",
                    2796,
                ));
            }
            v
        }
        ("java.util.NoSuchElementException", "max") if list && msg.is_empty() => {
            vec![(
                "",
                "kotlin.collections.CollectionsKt___CollectionsKt",
                "maxOrThrow",
                "_Collections.kt",
                2272,
            )]
        }
        ("java.util.NoSuchElementException", "min") if list && msg.is_empty() => {
            vec![(
                "",
                "kotlin.collections.CollectionsKt___CollectionsKt",
                "minOrThrow",
                "_Collections.kt",
                2696,
            )]
        }
        ("java.util.NoSuchElementException", "removeFirst") if list && msg.is_empty() => {
            vec![(
                "java.base",
                "java.util.ArrayList",
                "removeFirst",
                "ArrayList.java",
                568,
            )]
        }
        ("java.util.NoSuchElementException", "removeLast") if list && msg.is_empty() => {
            vec![(
                "java.base",
                "java.util.ArrayList",
                "removeLast",
                "ArrayList.java",
                586,
            )]
        }
        ("java.util.NoSuchElementException", "first")
            if kind == ReceiverKind::Str && msg == "Char sequence is empty." =>
        {
            vec![(
                "",
                "kotlin.text.StringsKt___StringsKt",
                "first",
                "_Strings.kt",
                77,
            )]
        }
        ("java.util.NoSuchElementException", "next")
            if kind == ReceiverKind::EmptyIter && msg.is_empty() =>
        {
            vec![
                (
                    "",
                    "kotlin.collections.EmptyIterator",
                    "next",
                    "Collections.kt",
                    21,
                ),
                (
                    "",
                    "kotlin.collections.EmptyIterator",
                    "next",
                    "Collections.kt",
                    16,
                ),
            ]
        }
        ("java.util.NoSuchElementException", "next")
            if kind == ReceiverKind::ArrayListIter
                && msg.is_empty()
                && !LAST_ITER_SRC.with(|c| c.borrow().contains('#')) =>
        {
            vec![(
                "java.base",
                "java.util.ArrayList$Itr",
                "next",
                "ArrayList.java",
                1052,
            )]
        }
        ("java.lang.UnsupportedOperationException", "add") if list && msg.is_empty() => vec![
            (
                "java.base",
                "java.util.AbstractList",
                "add",
                "AbstractList.java",
                155,
            ),
            (
                "java.base",
                "java.util.AbstractList",
                "add",
                "AbstractList.java",
                113,
            ),
        ],
        ("java.lang.NumberFormatException", "toLong") if msg.starts_with("For input string") => {
            vec![
                (
                    "java.base",
                    "java.lang.NumberFormatException",
                    "forInputString",
                    "NumberFormatException.java",
                    67,
                ),
                ("java.base", "java.lang.Long", "parseLong", "Long.java", 709),
                ("java.base", "java.lang.Long", "parseLong", "Long.java", 832),
            ]
        }
        ("java.lang.NumberFormatException", "toDouble") if msg.starts_with("For input string") => {
            vec![
                (
                    "java.base",
                    "jdk.internal.math.FloatingDecimal",
                    "readJavaFormatString",
                    "FloatingDecimal.java",
                    2054,
                ),
                (
                    "java.base",
                    "jdk.internal.math.FloatingDecimal",
                    "parseDouble",
                    "FloatingDecimal.java",
                    110,
                ),
                (
                    "java.base",
                    "java.lang.Double",
                    "parseDouble",
                    "Double.java",
                    792,
                ),
            ]
        }
        ("java.util.NoSuchElementException", "first") if list && msg == "List is empty." => {
            vec![(
                "",
                "kotlin.collections.CollectionsKt___CollectionsKt",
                "first",
                "_Collections.kt",
                222,
            )]
        }
        ("java.util.NoSuchElementException", "last") if list && msg == "List is empty." => {
            vec![(
                "",
                "kotlin.collections.CollectionsKt___CollectionsKt",
                "last",
                "_Collections.kt",
                431,
            )]
        }
        ("java.lang.IllegalArgumentException", "single")
            if msg == "List has more than one element." =>
        {
            vec![(
                "",
                "kotlin.collections.CollectionsKt___CollectionsKt",
                "single",
                "_Collections.kt",
                621,
            )]
        }
        ("java.util.NoSuchElementException", "getValue")
            if kind == ReceiverKind::Map && msg.ends_with("is missing in the map.") =>
        {
            vec![
                (
                    "",
                    "kotlin.collections.MapsKt__MapWithDefaultKt",
                    "getOrImplicitDefaultNullable",
                    "MapWithDefault.kt",
                    25,
                ),
                (
                    "",
                    "kotlin.collections.MapsKt__MapsKt",
                    "getValue",
                    "Maps.kt",
                    437,
                ),
            ]
        }
        _ => stdlib_prefix(class, msg, &op, kind, arity),
    }
}

/// A `kotlin` stdlib frame — `(class, method, file, line)` with no module.
const fn kt(class: &'static str, method: &'static str, file: &'static str, line: u32) -> JdkFrame {
    ("", class, method, file, line)
}

/// A `java.base` frame — `(class, method, file, line)`.
const fn jb(class: &'static str, method: &'static str, file: &'static str, line: u32) -> JdkFrame {
    ("java.base", class, method, file, line)
}

const COLLECTIONS: &str = "kotlin.collections.CollectionsKt___CollectionsKt";
const COLLECTIONS_FILE: &str = "_Collections.kt";
const STRINGS: &str = "kotlin.text.StringsKt___StringsKt";
const STRINGS_FILE: &str = "_Strings.kt";
const CHECK_WINDOW: JdkFrame = kt(
    "kotlin.collections.SlidingWindowKt",
    "checkWindowSizeStep",
    "SlidingWindow.kt",
    9,
);
const CHECK_RADIX: JdkFrame = kt(
    "kotlin.text.CharsKt__CharJVMKt",
    "checkRadix",
    "CharJVM.kt",
    312,
);

/// [`jdk_prefix`] for the stdlib members whose argument checks and empty
/// receivers fault inside `kotlin-stdlib` (or the `java.util` class behind a
/// list). Measured on `kotlinc` 2.4.21 / JRE 21.0.13.
fn stdlib_prefix(
    class: &str,
    msg: &str,
    op: &str,
    kind: ReceiverKind,
    arity: usize,
) -> Vec<JdkFrame> {
    use ReceiverKind as K;
    let neg_count = msg.ends_with(" is less than zero.");
    let empty = msg.ends_with(" is empty.");
    let one = |f: JdkFrame| vec![f];
    match (class, op, kind) {
        ("java.util.NoSuchElementException", "removeFirst", K::Deque) if empty => one(kt(
            "kotlin.collections.ArrayDeque",
            "removeFirst",
            "ArrayDeque.kt",
            147,
        )),
        ("java.util.NoSuchElementException", "removeLast", K::Deque) if empty => one(kt(
            "kotlin.collections.ArrayDeque",
            "removeLast",
            "ArrayDeque.kt",
            168,
        )),
        ("java.util.NoSuchElementException", "first", K::Deque) if empty => one(kt(
            "kotlin.collections.ArrayDeque",
            "first",
            "ArrayDeque.kt",
            102,
        )),
        ("java.util.NoSuchElementException", "last", K::Deque) if empty => one(kt(
            "kotlin.collections.ArrayDeque",
            "last",
            "ArrayDeque.kt",
            112,
        )),
        // `Iterable<T>` (not `List<T>`) overloads, for a `Set` receiver.
        ("java.util.NoSuchElementException", "first", K::Set) if empty => {
            one(kt(COLLECTIONS, "first", COLLECTIONS_FILE, 209))
        }
        ("java.util.NoSuchElementException", "last", K::Set) if empty => {
            one(kt(COLLECTIONS, "last", COLLECTIONS_FILE, 413))
        }
        ("java.util.NoSuchElementException", "single", K::Set) if empty => {
            one(kt(COLLECTIONS, "single", COLLECTIONS_FILE, 605))
        }
        ("java.lang.IllegalArgumentException", "single", K::Set)
            if msg == "Collection has more than one element." =>
        {
            one(kt(COLLECTIONS, "single", COLLECTIONS_FILE, 608))
        }
        ("java.util.NoSuchElementException", "single", K::List) if msg == "List is empty." => {
            one(kt(COLLECTIONS, "single", COLLECTIONS_FILE, 619))
        }
        ("java.util.NoSuchElementException", "random", K::List | K::Set) if empty => {
            one(kt(COLLECTIONS, "random", COLLECTIONS_FILE, 573))
        }
        ("java.util.NoSuchElementException", "first", K::Seq) if empty => one(kt(
            "kotlin.sequences.SequencesKt___SequencesKt",
            "first",
            "_Sequences.kt",
            117,
        )),
        ("java.util.NoSuchElementException", "last", K::Seq) if empty => one(kt(
            "kotlin.sequences.SequencesKt___SequencesKt",
            "last",
            "_Sequences.kt",
            249,
        )),
        ("java.util.NoSuchElementException", "last", K::Str) if empty => {
            one(kt(STRINGS, "last", STRINGS_FILE, 194))
        }
        // A negative count, checked by the member itself.
        ("java.lang.IllegalArgumentException", "take", K::Str) if neg_count => {
            one(kt(STRINGS, "take", STRINGS_FILE, 581))
        }
        ("java.lang.IllegalArgumentException", "takeLast", K::Str) if neg_count => {
            one(kt(STRINGS, "takeLast", STRINGS_FILE, 606))
        }
        ("java.lang.IllegalArgumentException", "drop", K::Str) if neg_count => {
            one(kt(STRINGS, "drop", STRINGS_FILE, 350))
        }
        ("java.lang.IllegalArgumentException", "take", K::List) if neg_count => {
            one(kt(COLLECTIONS, "take", COLLECTIONS_FILE, 906))
        }
        ("java.lang.IllegalArgumentException", "takeLast", K::List) if neg_count => {
            one(kt(COLLECTIONS, "takeLast", COLLECTIONS_FILE, 930))
        }
        ("java.lang.IllegalArgumentException", "drop", K::List) if neg_count => {
            one(kt(COLLECTIONS, "drop", COLLECTIONS_FILE, 693))
        }
        ("java.lang.IllegalArgumentException", "dropLast", K::List) if neg_count => {
            one(kt(COLLECTIONS, "dropLast", COLLECTIONS_FILE, 732))
        }
        // `padStart(n)` reaches the checking overload through its `$default`
        // bridge and the `String` overload; `padStart(n, c)` skips the bridge.
        ("java.lang.IllegalArgumentException", "padStart" | "padEnd", K::Str) if neg_count => {
            let (name, bridge, check, wrap) = if op == "padStart" {
                ("padStart", "padStart$default", 217, 238)
            } else {
                ("padEnd", "padEnd$default", 252, 273)
            };
            let p = "kotlin.text.StringsKt__StringsKt";
            let mut v = vec![
                kt(p, name, "Strings.kt", check),
                kt(p, name, "Strings.kt", wrap),
            ];
            if arity == 1 {
                v.push(kt(p, bridge, "Strings.kt", wrap - 1));
            }
            v
        }
        ("java.lang.IllegalArgumentException", "chunked", K::List)
            if msg.ends_with("must be greater than zero.") =>
        {
            vec![
                CHECK_WINDOW,
                kt(COLLECTIONS, "windowed", COLLECTIONS_FILE, 3765),
                kt(COLLECTIONS, "chunked", COLLECTIONS_FILE, 3556),
            ]
        }
        ("java.lang.IllegalArgumentException", "windowed", K::List)
            if arity == 1 && msg.ends_with("must be greater than zero.") =>
        {
            vec![
                CHECK_WINDOW,
                kt(COLLECTIONS, "windowed", COLLECTIONS_FILE, 3765),
                kt(COLLECTIONS, "windowed$default", COLLECTIONS_FILE, 3764),
            ]
        }
        ("java.lang.IllegalArgumentException", "chunked", K::Str)
            if msg.ends_with("must be greater than zero.") =>
        {
            vec![
                CHECK_WINDOW,
                kt(STRINGS, "windowed", STRINGS_FILE, 2453),
                kt(STRINGS, "windowed", STRINGS_FILE, 2431),
                kt(STRINGS, "chunked", STRINGS_FILE, 2319),
            ]
        }
        ("java.lang.IllegalArgumentException", "digitToInt", _)
            if arity == 0 && msg.ends_with("is not a decimal digit") =>
        {
            one(kt(
                "kotlin.text.CharsKt__CharKt",
                "digitToInt",
                "Char.kt",
                23,
            ))
        }
        ("java.lang.IllegalArgumentException", "digitToInt", _)
            if arity == 1 && msg.contains("was not in valid range") =>
        {
            vec![
                CHECK_RADIX,
                kt(
                    "kotlin.text.CharsKt__CharKt",
                    "digitToIntOrNull",
                    "Char.kt",
                    74,
                ),
                kt("kotlin.text.CharsKt__CharKt", "digitToInt", "Char.kt", 42),
            ]
        }
        ("java.lang.IllegalArgumentException", "toInt" | "toLong", K::Str)
            if arity == 1 && msg.contains("was not in valid range") =>
        {
            one(CHECK_RADIX)
        }
        // `subList`/`listIterator` range checks: `AbstractList`'s for the
        // read-only `Arrays$ArrayList`/`SingletonList`, `ArrayList`'s own
        // `subList`/`listIterator` around them for a mutable list.
        ("java.lang.IndexOutOfBoundsException", "subList", K::List)
            if msg.starts_with("toIndex = ") || msg.starts_with("fromIndex = ") =>
        {
            let ro = LAST_RO.with(Cell::get);
            let check = jb(
                "java.util.AbstractList",
                "subListRangeCheck",
                "AbstractList.java",
                509,
            );
            match ro {
                Some(RoList::Arrays | RoList::Singleton) => {
                    vec![
                        check,
                        jb(
                            "java.util.AbstractList",
                            "subList",
                            "AbstractList.java",
                            499,
                        ),
                    ]
                }
                None => vec![
                    check,
                    jb("java.util.ArrayList", "subList", "ArrayList.java", 1190),
                ],
                _ => Vec::new(),
            }
        }
        ("java.lang.IndexOutOfBoundsException", "listIterator", K::List)
            if msg.contains(", Size: ") =>
        {
            match LAST_RO.with(Cell::get) {
                Some(RoList::Arrays | RoList::Singleton) => vec![
                    jb(
                        "java.util.AbstractList",
                        "rangeCheckForAdd",
                        "AbstractList.java",
                        634,
                    ),
                    jb(
                        "java.util.AbstractList",
                        "listIterator",
                        "AbstractList.java",
                        340,
                    ),
                ],
                None => vec![
                    jb(
                        "java.util.ArrayList",
                        "rangeCheckForAdd",
                        "ArrayList.java",
                        838,
                    ),
                    jb(
                        "java.util.ArrayList",
                        "listIterator",
                        "ArrayList.java",
                        1005,
                    ),
                ],
                _ => Vec::new(),
            }
        }
        // `next()` past the end of a `Set`'s or `Map`'s iterator: the JDK
        // iterator class of the collection behind it.
        ("java.util.NoSuchElementException", "next", _) if msg.is_empty() => {
            let class = LAST_ITER_SRC.with(|c| c.borrow().clone());
            let (class, view) = match class.split_once('#') {
                Some((c, v)) => (c.to_string(), v.to_string()),
                None => (class, String::new()),
            };
            let class = match (class.as_str(), view.as_str()) {
                ("java.util.LinkedHashMap", "keys") => "java.util.LinkedHashSet".to_string(),
                ("java.util.HashMap", "keys") => "java.util.HashSet".to_string(),
                ("java.util.LinkedHashMap" | "java.util.HashMap", "values") => {
                    format!("{class}#values")
                }
                ("java.util.TreeMap", "keys" | "values") => format!("{class}#{view}"),
                _ => class,
            };
            let linked = jb(
                "java.util.LinkedHashMap$LinkedHashIterator",
                "nextNode",
                "LinkedHashMap.java",
                1025,
            );
            let hashed = jb(
                "java.util.HashMap$HashIterator",
                "nextNode",
                "HashMap.java",
                1607,
            );
            let empty = [
                kt(
                    "kotlin.collections.EmptyIterator",
                    "next",
                    "Collections.kt",
                    21,
                ),
                kt(
                    "kotlin.collections.EmptyIterator",
                    "next",
                    "Collections.kt",
                    16,
                ),
            ];
            match class.as_str() {
                "java.util.LinkedHashMap" => vec![
                    linked,
                    jb(
                        "java.util.LinkedHashMap$LinkedEntryIterator",
                        "next",
                        "LinkedHashMap.java",
                        1058,
                    ),
                    jb(
                        "java.util.LinkedHashMap$LinkedEntryIterator",
                        "next",
                        "LinkedHashMap.java",
                        1055,
                    ),
                ],
                "java.util.LinkedHashSet" => vec![
                    linked,
                    jb(
                        "java.util.LinkedHashMap$LinkedKeyIterator",
                        "next",
                        "LinkedHashMap.java",
                        1046,
                    ),
                ],
                "java.util.HashMap" => vec![
                    hashed,
                    jb(
                        "java.util.HashMap$EntryIterator",
                        "next",
                        "HashMap.java",
                        1638,
                    ),
                    jb(
                        "java.util.HashMap$EntryIterator",
                        "next",
                        "HashMap.java",
                        1636,
                    ),
                ],
                "java.util.LinkedHashMap#values" => vec![
                    linked,
                    jb(
                        "java.util.LinkedHashMap$LinkedValueIterator",
                        "next",
                        "LinkedHashMap.java",
                        1052,
                    ),
                ],
                "java.util.TreeMap#keys" | "java.util.TreeMap#values" => vec![
                    jb(
                        "java.util.TreeMap$PrivateEntryIterator",
                        "nextEntry",
                        "TreeMap.java",
                        1519,
                    ),
                    if view == "keys" {
                        jb(
                            "java.util.TreeMap$KeyIterator",
                            "next",
                            "TreeMap.java",
                            1575,
                        )
                    } else {
                        jb(
                            "java.util.TreeMap$ValueIterator",
                            "next",
                            "TreeMap.java",
                            1566,
                        )
                    },
                ],
                "java.util.HashMap#values" => vec![
                    hashed,
                    jb(
                        "java.util.HashMap$ValueIterator",
                        "next",
                        "HashMap.java",
                        1633,
                    ),
                ],
                "java.util.HashSet" => {
                    vec![
                        hashed,
                        jb(
                            "java.util.HashMap$KeyIterator",
                            "next",
                            "HashMap.java",
                            1628,
                        ),
                    ]
                }
                "kotlin.collections.EmptySet" | "kotlin.collections.EmptyMap" => empty.to_vec(),
                "java.util.Collections$SingletonSet" | "java.util.Collections$SingletonMap" => {
                    vec![jb(
                        "java.util.Collections$1",
                        "next",
                        "Collections.java",
                        5038,
                    )]
                }
                _ => Vec::new(),
            }
        }
        // `ArrayList`'s own range checks, on a list every write works on.
        ("java.lang.IndexOutOfBoundsException", "add", K::List)
            if arity == 2 && msg.starts_with("Index: ") =>
        {
            vec![
                jb(
                    "java.util.ArrayList",
                    "rangeCheckForAdd",
                    "ArrayList.java",
                    838,
                ),
                jb("java.util.ArrayList", "add", "ArrayList.java", 510),
            ]
        }
        _ => Vec::new(),
    }
}

/// The body token a sub name stands for — `lam:<id>` for a lambda,
/// `fn:<sub>` for a function — as a lambda's sub name records its parent.
fn frame_token(sub: &str) -> String {
    match sub.strip_prefix("$lambda$") {
        Some(rest) => format!("lam:{}", rest.split('\x1f').next().unwrap_or("")),
        None => format!("fn:{sub}"),
    }
}

/// The body a lambda's literal was written in, as a [`frame_token`].
fn lambda_parent(sub: &str) -> Option<&str> {
    sub.strip_prefix("$lambda$")?.split('\x1f').nth(3)
}

/// How the compiler said a lambda is compiled on the JVM: `own` (a value,
/// always its own frame), `inl` (inlined by a user `inline fun`), `cls` (a
/// class lambda, two frames) or empty for the default rule.
fn lambda_mode(sub: &str) -> Option<&str> {
    sub.strip_prefix("$lambda$")?.split('\x1f').nth(4)
}

/// Record the frames live now as `exc`'s stack trace. The throwable's own
/// constructor frames are left out, as `Throwable.fillInStackTrace` leaves
/// them out, and a parameterless `main` ends with the bridge the compiler
/// generates for it, which has no line.
fn capture_stack_trace(vm: &VM, exc: &Value) {
    let Value::Obj(id) = exc else { return };
    let entries: std::collections::HashMap<usize, &str> = vm
        .chunk
        .sub_entries
        .iter()
        .filter_map(|(n, ip)| Some((*ip, vm.chunk.names.get(*n as usize)?.as_str())))
        .collect();
    let mut frames = Vec::new();
    let mut at = vm.ip.saturating_sub(1);
    // A lambda's frame is inlined into its caller's on the JVM, so its line
    // is the caller's line there.
    let mut inlined_line = None;
    // The class whose `$into` frame was pushed last (see the wrapper rule).
    let mut into_class: Option<String> = None;
    let sub_of = |k: usize| {
        vm.frames
            .get(k)
            .and_then(|f| f.entry_ip)
            .and_then(|e| entries.get(&e).copied())
    };
    // An op lowered with no line of its own (line 0) belongs to the nearest
    // one before it, in the same body, that has one.
    let line_at = |at: usize, entry: usize| {
        let end = at.min(vm.chunk.lines.len().saturating_sub(1));
        vm.chunk.lines[entry.min(end)..=end]
            .iter()
            .rev()
            .copied()
            .find(|l| *l != 0)
    };
    let name_idx: std::collections::HashMap<usize, u16> = vm
        .chunk
        .sub_entries
        .iter()
        .map(|(n, ip)| (*ip, *n))
        .collect();
    let inline_subs: std::collections::HashSet<&str> = vm
        .chunk
        .names
        .iter()
        .filter_map(|n| n.strip_prefix(INLINE_MARK))
        .collect();
    for (k, frame) in vm.frames.iter().enumerate().rev() {
        // The JVM records at most `MaxJavaStackTraceDepth` (1024) frames.
        if frames.len() >= 1024 {
            break;
        }
        let line = line_at(at, frame.entry_ip.unwrap_or(0)).or_else(|| {
            let n = frame.entry_ip.and_then(|e| name_idx.get(&e))?;
            LAMBDA_LINES.with(|t| t.borrow().get(n).copied())
        });
        if let Some(name) = sub_of(k) {
            // A lambda run by the body it was written in was run by an
            // inlined stdlib call there (`map`, `run`, `forEach`), so the JVM
            // has no frame for it.
            let inlined = match lambda_mode(name) {
                Some("inl") => true,
                Some("own" | "cls") => false,
                _ => {
                    inline_subs.contains(name)
                        || lambda_parent(name).is_some_and(|parent| {
                            k.checked_sub(1)
                                .and_then(sub_of)
                                .is_some_and(|outer| frame_token(outer) == parent)
                        })
                }
            };
            match jvm_frame(name).filter(|_| !inlined) {
                Some((class, method)) => {
                    let line = inlined_line.take().or(line);
                    // A construction is two subs — `C#$init` allocates and calls
                    // `C#$into`, which runs the initializers — and one JVM
                    // `<init>` frame, whose line is the inner one's.
                    let base = name.split_once("$ov").map_or(name, |(b, _)| b);
                    let kind = base.split_once('#').and_then(|(_, m)| ctor_wrapper(m));
                    let wrapper =
                        kind == Some(true) && into_class.as_deref() == Some(class.as_str());
                    into_class = (kind == Some(false)).then(|| class.clone());
                    if !wrapper {
                        // A class lambda's bridge `invoke` calls the typed one,
                        // both on the literal's line.
                        if lambda_mode(name) == Some("cls") {
                            frames.push((class.clone(), method.clone(), line));
                        }
                        frames.push((class, method, line));
                    }
                }
                None => {
                    inlined_line = inlined_line.or(line);
                }
            }
        }
        let ret = if frame.return_ip >= vm.chunk.ops.len() {
            RUN_SUB_IPS
                .with(|s| {
                    s.borrow()
                        .iter()
                        .rev()
                        .find(|(f, _)| *f == k)
                        .map(|(_, ip)| *ip)
                })
                .unwrap_or(frame.return_ip)
        } else {
            frame.return_ip
        };
        at = ret.saturating_sub(1);
    }
    // Only the THROWABLE's own constructors (a user throwable class and its
    // supertypes): any other `<init>` at the head is the class whose
    // initializer raised or constructed it, and the JVM keeps that frame.
    let own = instance_tag(exc);
    while frames.len() > 1
        && frames[0].1 == "<init>"
        && own.as_deref().is_some_and(|c| type_is_a(c, &frames[0].0))
    {
        frames.remove(0);
    }
    if frames
        .last()
        .is_some_and(|f| f.1 == "main" && f.0 == facade_class())
    {
        frames.push((facade_class(), "main".to_string(), None));
    }
    STACK_TRACES.with(|t| t.borrow_mut().insert(*id, frames));
}

/// `Throwable.stackTrace` — an `Array<StackTraceElement>`. `None` for a
/// throwable the runtime raised: its JVM trace starts inside the JDK or the
/// Kotlin stdlib, which this frontend has no frames for.
fn stack_trace_array(exc: &Value) -> Option<Value> {
    let Value::Obj(id) = exc else { return None };
    let frames = STACK_TRACES.with(|t| t.borrow().get(id).cloned())?;
    let head = STACK_PREFIX
        .with(|t| t.borrow().get(id).cloned())
        .unwrap_or_default();
    let file = source_file();
    let element = |module: &str, class: String, method: String, file: String, line: i64| {
        alloc(HeapObj::Instance {
            class: "java.lang.StackTraceElement".to_string(),
            is_data: false,
            fields: vec![
                ("className".to_string(), Value::str(class)),
                ("methodName".to_string(), Value::str(method)),
                ("fileName".to_string(), Value::str(file)),
                ("lineNumber".to_string(), Value::Int(line)),
                (
                    "moduleName".to_string(),
                    if module.is_empty() {
                        Value::Undef
                    } else {
                        Value::str(module.to_string())
                    },
                ),
            ],
            data_from: 0,
            data_len: 0,
        })
    };
    let items = head
        .into_iter()
        .map(|(module, class, method, f, line)| {
            element(
                module,
                class.to_string(),
                method.to_string(),
                f.to_string(),
                i64::from(line),
            )
        })
        .chain(frames.into_iter().map(|(class, method, line)| {
            element("", class, method, file.clone(), line.map_or(-1, i64::from))
        }))
        .collect();
    Some(alloc_array(HeapObj::Array {
        items,
        desc: "[Ljava.lang.StackTraceElement;".to_string(),
    }))
}

/// The `StackTraceElement` strings of `exc`'s trace, JDK frames first.
fn trace_strings(exc: &Value) -> Vec<String> {
    let Value::Obj(id) = exc else {
        return Vec::new();
    };
    let head = STACK_PREFIX
        .with(|t| t.borrow().get(id).cloned())
        .unwrap_or_default();
    let frames = STACK_TRACES
        .with(|t| t.borrow().get(id).cloned())
        .unwrap_or_default();
    let file = source_file();
    head.iter()
        .map(|(module, class, method, f, line)| {
            let module = if module.is_empty() {
                String::new()
            } else {
                format!("{module}/")
            };
            format!("{module}{class}.{method}({f}:{line})")
        })
        .chain(frames.iter().map(|(class, method, line)| match line {
            Some(l) => format!("{class}.{method}({file}:{l})"),
            None => format!("{class}.{method}({file})"),
        }))
        .collect()
}

/// `Throwable.printStackTrace()`'s text, as `java.lang.Throwable` writes it:
/// the throwable, its frames, each suppressed exception and the cause chain,
/// an enclosed trace eliding the frames it shares with its encloser as
/// `... n more`, and a cycle cut as `[CIRCULAR REFERENCE: …]`.
fn stack_trace_text(exc: &Value) -> String {
    let trace = trace_strings(exc);
    let mut out = format!("{}\n", throwable_str(exc));
    for f in &trace {
        out.push_str(&format!("\tat {f}\n"));
    }
    let mut seen = vec![exc.clone()];
    enclosed_parts(&mut out, exc, &trace, "", &mut seen);
    out
}

/// The suppressed exceptions and the cause of `exc`, each as an enclosed trace.
fn enclosed_parts(
    out: &mut String,
    exc: &Value,
    trace: &[String],
    prefix: &str,
    seen: &mut Vec<Value>,
) {
    let suppressed = match exc {
        Value::Obj(id) => SUPPRESSED
            .with(|s| s.borrow().get(id).cloned())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    for s in &suppressed {
        enclosed_trace(out, s, trace, "Suppressed: ", &format!("{prefix}\t"), seen);
    }
    let cause = match exc {
        Value::Obj(id) => CAUSES.with(|c| c.borrow().get(id).cloned()),
        _ => None,
    };
    if let Some(c) = cause {
        enclosed_trace(out, &c, trace, "Caused by: ", prefix, seen);
    }
}

fn enclosed_trace(
    out: &mut String,
    exc: &Value,
    enclosing: &[String],
    caption: &str,
    prefix: &str,
    seen: &mut Vec<Value>,
) {
    if seen.iter().any(|s| identical(s, exc)) {
        out.push_str(&format!(
            "{prefix}{caption}[CIRCULAR REFERENCE: {}]\n",
            throwable_str(exc)
        ));
        return;
    }
    seen.push(exc.clone());
    let trace = trace_strings(exc);
    let shared = trace
        .iter()
        .rev()
        .zip(enclosing.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    out.push_str(&format!("{prefix}{caption}{}\n", throwable_str(exc)));
    for f in &trace[..trace.len() - shared] {
        out.push_str(&format!("{prefix}\tat {f}\n"));
    }
    if shared != 0 {
        out.push_str(&format!("{prefix}\t... {shared} more\n"));
    }
    enclosed_parts(out, exc, &trace, prefix, seen);
}

/// `StackTraceElement.toString()`: `Cls.m(file.kt:12)`, or `Cls.m(file.kt)`
/// for a frame with no line.
fn stack_element_string(fields: &[(String, Value)]) -> String {
    let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let s = |k: &str| get(k).map(|v| v.to_str()).unwrap_or_default();
    let line = get("lineNumber").map_or(-1, |v| v.to_int());
    let at = if line >= 0 {
        format!("{}:{line}", s("fileName"))
    } else {
        s("fileName")
    };
    let module = match get("moduleName") {
        Some(Value::Str(m)) => format!("{m}/"),
        _ => String::new(),
    };
    format!("{module}{}.{}({at})", s("className"), s("methodName"))
}

thread_local! {
    /// Throwable handle → the exceptions `addSuppressed` attached to it.
    static SUPPRESSED: RefCell<std::collections::HashMap<u32, Vec<Value>>> =
        RefCell::new(std::collections::HashMap::new());
}

thread_local! {
    /// The `object`s whose initializer threw, with what it threw — see
    /// [`KT_OBJ_INIT_ENTER`].
    static FAILED_INIT: RefCell<std::collections::HashMap<String, Value>> =
        RefCell::new(std::collections::HashMap::new());
    /// How many `object` initializers are running, so an UNCATCHABLE fault
    /// inside one is reported as the `ExceptionInInitializerError` the JVM
    /// raises for it.
    static INIT_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The JVM class a failed initializer names: an object's own binary name, and
/// for a companion its OWNER, whose static initializer runs the companion's.
fn init_class_name(obj: &str) -> &str {
    obj.strip_suffix("$Companion").unwrap_or(obj)
}

/// The report line of an uncatchable fault: an `Exception` raised inside an
/// `object` initializer surfaces as `ExceptionInInitializerError`.
fn uncaught_line(line: String, is_error: bool) -> String {
    if INIT_DEPTH.with(|d| d.get()) > 0 && !is_error {
        "java.lang.ExceptionInInitializerError".to_string()
    } else {
        line
    }
}

thread_local! {
    /// The exception currently unwinding, if any.
    static PENDING: RefCell<Option<Value>> = const { RefCell::new(None) };
    /// Exceptions parked across `finally` bodies (one entry per nested `finally`
    /// currently running).
    static STASH: RefCell<Vec<Option<Value>>> = const { RefCell::new(Vec::new()) };
    /// True when the running program contains a `try`, so a runtime fault that
    /// names a JVM throwable is catchable rather than immediately fatal. Set by
    /// [`set_catchable`] before the run.
    static EXC_ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// An embedded run's stdout buffer (see [`crate::embed`]). `None` — the CLI
    /// case — writes to the process stdout.
    static STDOUT_CAPTURE: RefCell<Option<String>> = const { RefCell::new(None) };
    /// An embedded run's stdin: the whole text and the read offset. `None`
    /// reads the process stdin.
    static STDIN_TEXT: RefCell<Option<(String, usize)>> = const { RefCell::new(None) };
    /// The status `exitProcess(n)` / `System.exit(n)` stopped the run with.
    static EXIT_CODE: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

/// Route this thread's program stdout into a buffer and serve `input` as its
/// stdin, until [`end_embedded_io`].
pub fn begin_embedded_io(input: &str) {
    STDOUT_CAPTURE.with(|c| *c.borrow_mut() = Some(String::new()));
    STDIN_TEXT.with(|s| *s.borrow_mut() = Some((input.to_string(), 0)));
}

/// Restore process stdin/stdout for this thread and return what the program
/// printed since [`begin_embedded_io`].
pub fn end_embedded_io() -> String {
    STDIN_TEXT.with(|s| s.borrow_mut().take());
    STDOUT_CAPTURE
        .with(|c| c.borrow_mut().take())
        .unwrap_or_default()
}

/// The one stdout path for program output: the print builtins and the VM's
/// output sink (native `Op::Print`/`Op::PrintLn`) both land here.
pub fn write_stdout(s: &str) {
    let captured = STDOUT_CAPTURE.with(|c| match c.borrow_mut().as_mut() {
        Some(buf) => {
            buf.push_str(s);
            true
        }
        None => false,
    });
    if !captured {
        print!("{s}");
    }
}

/// One line of program stdin with its `\n` / `\r\n` terminator removed, or
/// `None` at end of input — what Kotlin's `readLine()` returns.
fn read_stdin_line() -> Option<String> {
    let embedded = STDIN_TEXT.with(|s| {
        s.borrow_mut().as_mut().map(|(text, pos)| {
            if *pos >= text.len() {
                return None;
            }
            let end = text[*pos..].find('\n').map_or(text.len(), |i| *pos + i);
            let line = text[*pos..end].trim_end_matches('\r').to_string();
            *pos = (end + 1).min(text.len());
            Some(line)
        })
    });
    if let Some(line) = embedded {
        return line;
    }
    use std::io::{BufRead, Write};
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => {
            let trimmed = line.trim_end_matches('\n').trim_end_matches('\r');
            Some(trimmed.to_string())
        }
    }
}

/// Take the status a `System.exit` / `exitProcess` call stopped the run with.
pub fn take_exit_code() -> Option<i32> {
    EXIT_CODE.with(|c| c.take())
}

/// Declare whether the program about to run contains a `try` (see
/// `EXC_ENABLED`). Called by the runner after compiling and before `VM::run`.
pub fn set_catchable(on: bool) {
    EXC_ENABLED.with(|e| e.set(on));
}

/// True while an exception is in flight and has not yet reached its handler.
/// Side-effecting builtins test this and become no-ops, so no output is produced
/// (and nothing further faults) during the walk out to the `catch`.
fn unwinding() -> bool {
    PENDING.with(|p| p.borrow().is_some())
}

/// Make `exc` the in-flight exception. In a program with a `try` this parks it
/// for the compiler-emitted unwind checks; without one it is uncatchable and
/// halts the run with the JVM's `Exception in thread "main" …` text.
///
/// A raise *while already unwinding* is dropped: the first exception wins, which
/// is also the JVM's rule (a second throw cannot occur there, since the
/// suppressed builtins never run).
fn raise(vm: &mut VM, exc: Value) {
    if unwinding() {
        return;
    }
    // A throwable the runtime raised has no trace yet: the frames live here are
    // the user half of its JVM trace (one a JDK or stdlib method throws also
    // has that method's frames in front, which this frontend does not have).
    record_runtime_trace(vm, &exc);
    if EXC_ENABLED.with(|e| e.get()) {
        PENDING.with(|p| *p.borrow_mut() = Some(exc));
        return;
    }
    KT_ERROR.with(|e| *e.borrow_mut() = Some(uncaught_report(&exc)));
    vm.request_halt();
}

/// Give `exc` the trace of the frames live now, when it has none yet — a
/// throwable the runtime raised — with the JDK/stdlib frames its JVM trace
/// starts with, where the raising operation is a measured one (see
/// [`jdk_prefix`]).
fn record_runtime_trace(vm: &VM, exc: &Value) {
    let Value::Obj(id) = exc else { return };
    if STACK_TRACES.with(|t| t.borrow().contains_key(id)) {
        return;
    }
    capture_stack_trace(vm, exc);
    if let Some((class, method, line)) = GETTER_FRAME.with(|f| f.borrow_mut().take()) {
        let class = if class.is_empty() {
            facade_class()
        } else {
            class
        };
        STACK_TRACES.with(|t| {
            if let Some(frames) = t.borrow_mut().get_mut(id) {
                frames.insert(0, (class, method, line));
            }
        });
    }
    let head = with_obj(exc, |o| match o {
        HeapObj::Exc { class, msg } => Some(jdk_prefix(class, msg.as_deref().unwrap_or(""))),
        _ => None,
    })
    .flatten()
    .unwrap_or_default();
    if !head.is_empty() {
        STACK_PREFIX.with(|t| t.borrow_mut().insert(*id, head));
    }
}

/// What the JVM prints for `exc` reaching the top of `main`: the
/// `Exception in thread "main"` line, then its trace as `printStackTrace`
/// writes it.
fn uncaught_report(exc: &Value) -> String {
    let is_error = throwable_matches(exc, "Error");
    let line = uncaught_line(throwable_str(exc), is_error);
    let in_init = INIT_DEPTH.with(|d| d.get()) > 0 && !is_error;
    let text = stack_trace_text(exc);
    let rest = text
        .split_once('\n')
        .map_or("", |(_, r)| r)
        .trim_end_matches('\n');
    if in_init || rest.is_empty() {
        format!("Exception in thread \"main\" {line}")
    } else {
        format!("Exception in thread \"main\" {line}\n{rest}")
    }
}

/// Parse a `java.lang.Xxx: message` fault string into a throwable, or `None`
/// when the message is a frontend-internal error rather than a Kotlin exception.
///
/// The recognizer is deliberately narrow — a fully-qualified `java.`/`kotlin.`
/// name whose last segment ends in `Exception` or `Error` — so a kotlinrs bug
/// ("unresolved reference: …") can never be silently swallowed by a user's
/// `catch`.
fn throwable_from_message(s: &str) -> Option<Value> {
    let (fqn, msg) = match s.split_once(": ") {
        Some((f, m)) => (f, Some(m)),
        None => (s, None),
    };
    let last = fqn.rsplit('.').next()?;
    let qualified = fqn.starts_with("java.") || fqn.starts_with("kotlin.");
    if !qualified || !(last.ends_with("Exception") || last.ends_with("Error")) {
        return None;
    }
    Some(new_throwable(fqn, msg))
}

/// Allocate a throwable with the fully-qualified class name `fqn`.
fn new_throwable(fqn: &str, msg: Option<&str>) -> Value {
    alloc(HeapObj::Exc {
        class: fqn.to_string(),
        msg: msg.map(|m| m.to_string()),
    })
}

/// The throwables kotlinrs can construct or raise, each mapped to its
/// fully-qualified JVM name. A table rather than a `java.lang.` prefix rule
/// because the package differs per class (`java.util.NoSuchElementException`)
/// and the package is observable through `toString`.
pub const BUILTIN_THROWABLES: &[(&str, &str)] = &[
    ("Throwable", "java.lang.Throwable"),
    ("Exception", "java.lang.Exception"),
    ("Error", "java.lang.Error"),
    ("RuntimeException", "java.lang.RuntimeException"),
    ("ArithmeticException", "java.lang.ArithmeticException"),
    (
        "IllegalArgumentException",
        "java.lang.IllegalArgumentException",
    ),
    ("IllegalStateException", "java.lang.IllegalStateException"),
    (
        "UninitializedPropertyAccessException",
        "kotlin.UninitializedPropertyAccessException",
    ),
    ("NumberFormatException", "java.lang.NumberFormatException"),
    (
        "IndexOutOfBoundsException",
        "java.lang.IndexOutOfBoundsException",
    ),
    (
        "StringIndexOutOfBoundsException",
        "java.lang.StringIndexOutOfBoundsException",
    ),
    (
        "ArrayIndexOutOfBoundsException",
        "java.lang.ArrayIndexOutOfBoundsException",
    ),
    ("NullPointerException", "java.lang.NullPointerException"),
    ("ClassCastException", "java.lang.ClassCastException"),
    (
        "UnsupportedOperationException",
        "java.lang.UnsupportedOperationException",
    ),
    (
        "NegativeArraySizeException",
        "java.lang.NegativeArraySizeException",
    ),
    ("NoSuchElementException", "java.util.NoSuchElementException"),
    // `TODO()`'s throwable. It is Kotlin's own, not the JVM's, so it keeps the
    // `kotlin.` package its `toString` prints.
    ("NotImplementedError", "kotlin.NotImplementedError"),
    // `java.util.Formatter`'s faults. Their MESSAGES were already produced
    // before these rows existed, which is precisely the defect: a fault raised
    // under a class the hierarchy has never heard of falls straight through to
    // `Throwable`, so `catch (e: IllegalArgumentException)` — which the JVM
    // answers YES to for every one of them — saw nothing. Measured on JDK
    // 21.0.12: `try { "%q".format(1) } catch (e: IllegalArgumentException)`
    // catches.
    ("IllegalFormatException", "java.util.IllegalFormatException"),
    (
        "UnknownFormatConversionException",
        "java.util.UnknownFormatConversionException",
    ),
    (
        "IllegalFormatConversionException",
        "java.util.IllegalFormatConversionException",
    ),
    (
        "MissingFormatArgumentException",
        "java.util.MissingFormatArgumentException",
    ),
    (
        "IllegalFormatWidthException",
        "java.util.IllegalFormatWidthException",
    ),
    (
        "IllegalFormatPrecisionException",
        "java.util.IllegalFormatPrecisionException",
    ),
    (
        "FormatFlagsConversionMismatchException",
        "java.util.FormatFlagsConversionMismatchException",
    ),
    // The two faults an argument index raises: `%0$s` and an index past
    // `Int.MAX_VALUE` are `IllegalFormatArgumentIndexException` (package-private
    // in `java.util`, so a program reaches it through `IllegalFormatException`),
    // and `<` on `%n`/`%%` is `IllegalFormatFlagsException`.
    (
        "IllegalFormatArgumentIndexException",
        "java.util.IllegalFormatArgumentIndexException",
    ),
    (
        "IllegalFormatFlagsException",
        "java.util.IllegalFormatFlagsException",
    ),
    // Runaway recursion. An `Error` under `VirtualMachineError`, so
    // `catch (e: Exception)` does NOT claim it and `catch (e: Throwable)` does
    // — see [`NESTED_RUN_LIMIT`].
    ("VirtualMachineError", "java.lang.VirtualMachineError"),
    ("StackOverflowError", "java.lang.StackOverflowError"),
    ("LinkageError", "java.lang.LinkageError"),
    ("AssertionError", "java.lang.AssertionError"),
    ("OutOfMemoryError", "java.lang.OutOfMemoryError"),
    (
        "ConcurrentModificationException",
        "java.util.ConcurrentModificationException",
    ),
    ("InterruptedException", "java.lang.InterruptedException"),
    ("ArrayStoreException", "java.lang.ArrayStoreException"),
    (
        "ExceptionInInitializerError",
        "java.lang.ExceptionInInitializerError",
    ),
    ("NoClassDefFoundError", "java.lang.NoClassDefFoundError"),
    (
        "PatternSyntaxException",
        "java.util.regex.PatternSyntaxException",
    ),
];

/// The JVM throwable hierarchy kotlinrs models, as `(class, superclass)` simple
/// names. `catch (e: T)` matches when the thrown class is `T` or reaches `T` by
/// walking this chain — that is what makes `catch (e: Exception)` catch an
/// `IllegalArgumentException`.
const THROWABLE_PARENTS: &[(&str, &str)] = &[
    ("Error", "Throwable"),
    ("Exception", "Throwable"),
    ("RuntimeException", "Exception"),
    ("ArithmeticException", "RuntimeException"),
    ("IllegalArgumentException", "RuntimeException"),
    ("IllegalStateException", "RuntimeException"),
    ("UninitializedPropertyAccessException", "RuntimeException"),
    ("NumberFormatException", "IllegalArgumentException"),
    ("IndexOutOfBoundsException", "RuntimeException"),
    (
        "StringIndexOutOfBoundsException",
        "IndexOutOfBoundsException",
    ),
    (
        "ArrayIndexOutOfBoundsException",
        "IndexOutOfBoundsException",
    ),
    ("NullPointerException", "RuntimeException"),
    ("ClassCastException", "RuntimeException"),
    ("UnsupportedOperationException", "RuntimeException"),
    ("NegativeArraySizeException", "RuntimeException"),
    ("NoSuchElementException", "RuntimeException"),
    // An `Error`, NOT an `Exception` — which is why `catch (e: Exception)` does
    // not catch what `TODO()` throws and `catch (e: Throwable)` does.
    ("NotImplementedError", "Error"),
    // `java.util.IllegalFormatException` extends `IllegalArgumentException`,
    // and every Formatter fault extends it. That one row is what makes a
    // format fault catchable at the three levels the JVM catches it at
    // (`IllegalArgumentException`, `RuntimeException`, `Exception`).
    ("IllegalFormatException", "IllegalArgumentException"),
    ("UnknownFormatConversionException", "IllegalFormatException"),
    ("IllegalFormatConversionException", "IllegalFormatException"),
    ("MissingFormatArgumentException", "IllegalFormatException"),
    ("IllegalFormatWidthException", "IllegalFormatException"),
    ("IllegalFormatPrecisionException", "IllegalFormatException"),
    (
        "FormatFlagsConversionMismatchException",
        "IllegalFormatException",
    ),
    // Superclasses read off `getSuperclass()` on JDK 25.
    (
        "IllegalFormatArgumentIndexException",
        "IllegalFormatException",
    ),
    ("IllegalFormatFlagsException", "IllegalFormatException"),
    ("VirtualMachineError", "Error"),
    ("StackOverflowError", "VirtualMachineError"),
    ("LinkageError", "Error"),
    ("AssertionError", "Error"),
    ("OutOfMemoryError", "VirtualMachineError"),
    ("ConcurrentModificationException", "RuntimeException"),
    ("InterruptedException", "Exception"),
    ("ArrayStoreException", "RuntimeException"),
    ("ExceptionInInitializerError", "LinkageError"),
    ("NoClassDefFoundError", "LinkageError"),
    ("PatternSyntaxException", "IllegalArgumentException"),
];

/// The fully-qualified name of a throwable's simple name, or `None` when the
/// name is not one kotlinrs models.
pub fn throwable_fqn(simple: &str) -> Option<&'static str> {
    BUILTIN_THROWABLES
        .iter()
        .find(|(s, _)| *s == simple)
        .map(|(_, f)| *f)
}

/// Whether a thrown class (simple name) is an instance of the caught type
/// `want`, by walking [`THROWABLE_PARENTS`]. The chain is short and fixed, so a
/// linear walk beats any index.
fn throwable_is_a(thrown: &str, want: &str) -> bool {
    let mut cur = thrown;
    loop {
        if cur == want {
            return true;
        }
        match THROWABLE_PARENTS.iter().find(|(c, _)| *c == cur) {
            Some((_, parent)) => cur = parent,
            None => return false,
        }
    }
}

/// The built-in throwable ancestry of `simple`, nearest first and including
/// `simple` itself (`"IllegalStateException"` → `["IllegalStateException",
/// "RuntimeException", "Exception", "Throwable"]`). The compiler publishes it
/// with a user class's own supertypes so `catch (e: Exception)` claims a user
/// class declared `: IllegalStateException(…)`.
pub fn throwable_ancestry(simple: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut cur = simple;
    while let Some((s, _)) = BUILTIN_THROWABLES.iter().find(|(s, _)| *s == cur) {
        out.push(*s);
        match THROWABLE_PARENTS.iter().find(|(c, _)| *c == cur) {
            Some((_, parent)) => cur = parent,
            None => break,
        }
    }
    out
}

/// The simple class name used for `catch` matching: a built-in throwable's last
/// path segment, or a user class's declared name when its ancestry reaches
/// `Throwable`.
fn thrown_class(v: &Value) -> Option<String> {
    with_obj(v, |o| match o {
        HeapObj::Exc { class, .. } => Some(
            class
                .rsplit('.')
                .next()
                .unwrap_or(class.as_str())
                .to_string(),
        ),
        HeapObj::Instance { class, .. } if type_is_throwable(class) => Some(class.clone()),
        _ => None,
    })
    .flatten()
}

/// Whether `class` is an `enum` constant's (see [`KT_ENUM_REG`]).
fn is_enum_class(class: &str) -> bool {
    ENUM_CLASSES.with(|s| s.borrow().contains(class))
}

/// The `ordinal` an enum constant carries, or `None` for anything else. Backs
/// the `Comparable` ordering every enum has.
fn enum_ordinal(v: &Value) -> Option<i64> {
    with_obj(v, |o| match o {
        HeapObj::Instance { class, fields, .. } if is_enum_class(class) => fields
            .iter()
            .find(|(n, _)| n == "ordinal")
            .map(|(_, v)| num_of(v)),
        _ => None,
    })
    .flatten()
}

/// `String.toInt`/`toLong` and their `…OrNull` forms, honouring the optional
/// radix argument. `None` is the parse failure the two pairs report differently.
fn parse_radix(s: &str, args: &[Value], bits: u32) -> Result<Value, ParseFail> {
    let radix = match args.first() {
        Some(v) => num_of(v),
        None => 10,
    };
    // The radix is checked BEFORE the string, and the fault is not a
    // `NumberFormatException` at all — which is why the `…OrNull` forms raise
    // it instead of answering null.
    if !(2..=36).contains(&radix) {
        return Err(ParseFail::Radix(format!(
            "java.lang.IllegalArgumentException: radix {radix} was not in valid range 2..36"
        )));
    }
    // No trimming: `Integer.parseInt` rejects surrounding whitespace, unlike
    // `Double.parseDouble`, so `" 5".toInt()` throws where `" 5.0".toDouble()`
    // is `5.0`.
    let malformed = || {
        ParseFail::Number(format!(
            "java.lang.NumberFormatException: For input string: \"{s}\"{}",
            if radix == 10 {
                String::new()
            } else {
                format!(" under radix {radix}")
            }
        ))
    };
    // `Byte`/`Short` parse through `Integer.parseInt` and range-check after, so
    // a value past `Int` reports the MALFORMED message and only one inside it
    // reports the out-of-range one.
    let wide = i64::from_str_radix(s, radix as u32).map_err(|_| malformed())?;
    let fits = |b: u32| b >= 64 || (wide >= -(1i64 << (b - 1)) && wide < (1i64 << (b - 1)));
    if fits(bits) {
        return Ok(Value::Int(wide));
    }
    if !fits(32) {
        return Err(malformed());
    }
    Err(ParseFail::Number(format!(
        "java.lang.NumberFormatException: Value out of range. Value:\"{s}\" Radix:{radix}"
    )))
}

/// The bit width the `String.toXxx` member named `name` parses into.
fn int_width_of(name: &str) -> u32 {
    match name {
        "toByte" => 8,
        "toShort" => 16,
        "toLong" => 64,
        _ => 32,
    }
}

/// Why an integer parse failed, which decides whether an `…OrNull` form
/// swallows it.
enum ParseFail {
    /// The radix was outside `2..36`. Kotlin's `checkRadix` runs before the
    /// string is looked at, so even `toIntOrNull` raises this one.
    Radix(String),
    /// The string is not a number of the requested width. The `…OrNull` forms
    /// answer null here.
    Number(String),
}

/// An integer in `radix`, with the sign written out in front — the form
/// `Int.toString(radix)` produces, where `(-255).toString(16)` is `-ff`.
fn to_radix(n: i64, radix: u32) -> String {
    if n == 0 {
        return "0".to_string();
    }
    // Accumulated over the ABSOLUTE value as `i128`, so `Long.MIN_VALUE` (whose
    // magnitude has no `i64`) is not a special case.
    let neg = n < 0;
    let mut m = (n as i128).abs();
    let mut out = Vec::new();
    while m > 0 {
        out.push(std::char::from_digit((m % radix as i128) as u32, radix).unwrap_or('0'));
        m /= radix as i128;
    }
    if neg {
        out.push('-');
    }
    out.iter().rev().collect()
}

/// Whether the in-flight throwable `v` is an instance of the caught type `want`.
/// A built-in walks the fixed [`THROWABLE_PARENTS`] chain; a user class walks the
/// supertypes it registered at startup, which already end in that chain.
fn throwable_matches(v: &Value, want: &str) -> bool {
    with_obj(v, |o| match o {
        HeapObj::Instance { class, .. } if type_is_throwable(class) => type_is_a(class, want),
        _ => false,
    })
    .unwrap_or(false)
        || thrown_class(v).is_some_and(|c| throwable_is_a(&c, want))
}

/// A throwable's `toString()`: `fqn` alone when the message is null, else
/// `fqn: message` (`java.lang.Throwable.toString`). A user class extending one
/// renders under its own (unqualified — kotlinrs compiles a single default-package
/// file) name and its stored `message`. A non-throwable value falls back to its
/// ordinary Kotlin display form.
fn throwable_str(v: &Value) -> String {
    with_obj(v, |o| match o {
        HeapObj::Exc { class, msg } => Some(match msg {
            Some(m) => format!("{class}: {m}"),
            None => class.clone(),
        }),
        HeapObj::Instance { class, fields, .. } if type_is_throwable(class) => {
            Some(match fields.iter().find(|(n, _)| n == "message") {
                Some((_, Value::Undef)) | None => class.clone(),
                Some((_, m)) => format!("{class}: {}", kotlin_string(m)),
            })
        }
        _ => None,
    })
    .flatten()
    .unwrap_or_else(|| kotlin_string(v))
}

/// `KT_EXC_NEW` — see [`KT_EXC_NEW`].
fn b_exc_new(vm: &mut VM, argc: u8) -> Value {
    let cause = if argc == 1 { vm.pop() } else { Value::Undef };
    let msg = vm.pop();
    let class = vm.pop().to_str();
    // The untyped one-argument form: a throwable is the `(cause)` constructor.
    let (msg, cause) = if argc == 2 && is_throwable(&msg) {
        (Value::str(kotlin_string(&msg)), msg)
    } else {
        (msg, cause)
    };
    let msg = match msg {
        Value::Undef => None,
        other => Some(kotlin_string(&other)),
    };
    let exc = new_throwable(&class, msg.as_deref());
    set_cause(&exc, cause);
    capture_stack_trace(vm, &exc);
    exc
}

/// `KT_EXC_CAUSE_SET` — see [`KT_EXC_CAUSE_SET`].
fn b_exc_cause_set(vm: &mut VM, _argc: u8) -> Value {
    let cause = vm.pop();
    let exc = vm.pop();
    if is_throwable(&cause) {
        set_cause(&exc, cause);
    }
    exc
}

/// Whether `v` is a throwable: a built-in one, or an instance of a class
/// extending one (which carries the synthetic `message` field).
fn is_throwable(v: &Value) -> bool {
    with_obj(v, |o| match o {
        HeapObj::Exc { .. } => true,
        HeapObj::Instance { fields, .. } => fields.iter().any(|(n, _)| n == "message"),
        _ => false,
    })
    .unwrap_or(false)
}

/// Record `cause` as `exc`'s cause; a null cause is no cause.
fn set_cause(exc: &Value, cause: Value) {
    if let (Value::Obj(id), false) = (exc, matches!(cause, Value::Undef)) {
        CAUSES.with(|c| c.borrow_mut().insert(*id, cause));
    }
}

/// `KT_EXC_THROW` — see [`KT_EXC_THROW`].
fn b_exc_throw(vm: &mut VM, _argc: u8) -> Value {
    let v = vm.pop();
    raise(vm, v);
    Value::Undef
}

/// The class of the marker a non-local `return` raises. `$` cannot appear in
/// a Kotlin name, so no `catch` clause can spell it.
const NLR_MARKER: &str = "$return";

thread_local! {
    /// The non-local return in flight: the target function's sub name and the
    /// value it returns.
    static NLR: RefCell<Option<(String, Value)>> = const { RefCell::new(None) };
}

/// Whether `v` is the marker of a non-local return rather than a throwable.
fn is_nlr_marker(v: &Value) -> bool {
    with_obj(
        v,
        |o| matches!(o, HeapObj::Exc { class, .. } if class == NLR_MARKER),
    )
    .unwrap_or(false)
}

/// Whether the in-flight unwind is a non-local return, which no `catch` and
/// no `runCatching` may intercept.
fn nlr_pending() -> bool {
    PENDING.with(|p| p.borrow().as_ref().is_some_and(is_nlr_marker))
}

/// `KT_NLR_RAISE` — see [`KT_NLR_RAISE`].
fn b_nlr_raise(vm: &mut VM, _argc: u8) -> Value {
    let target = vm.pop().to_str();
    let value = vm.pop();
    if unwinding() {
        return Value::Undef;
    }
    NLR.with(|n| *n.borrow_mut() = Some((target, value)));
    raise(vm, new_throwable(NLR_MARKER, None));
    Value::Undef
}

/// `KT_NLR_MATCH` — see [`KT_NLR_MATCH`].
fn b_nlr_match(vm: &mut VM, _argc: u8) -> Value {
    let target = vm.pop().to_str();
    Value::Bool(
        nlr_pending() && NLR.with(|n| n.borrow().as_ref().is_some_and(|(t, _)| *t == target)),
    )
}

/// `KT_NLR_TAKE` — see [`KT_NLR_TAKE`].
fn b_nlr_take(_vm: &mut VM, _argc: u8) -> Value {
    PENDING.with(|p| p.borrow_mut().take());
    NLR.with(|n| n.borrow_mut().take())
        .map_or(Value::Undef, |(_, v)| v)
}

/// `KT_EXC_PENDING` — see [`KT_EXC_PENDING`].
fn b_exc_pending(_vm: &mut VM, _argc: u8) -> Value {
    Value::Bool(unwinding())
}

/// `KT_EXC_MATCH` — see [`KT_EXC_MATCH`].
fn b_exc_match(vm: &mut VM, _argc: u8) -> Value {
    let want = vm.pop().to_str();
    let thrown = PENDING.with(|p| p.borrow().clone());
    Value::Bool(match thrown {
        // A non-local `return` is a jump, not a throwable: nothing catches it.
        Some(v) if is_nlr_marker(&v) => false,
        // `catch (e: Throwable)` catches everything, including a value outside
        // the modeled hierarchy.
        Some(_) if want == "Throwable" => true,
        Some(v) => throwable_matches(&v, &want),
        None => false,
    })
}

/// `KT_EXC_TAKE` — see [`KT_EXC_TAKE`].
fn b_exc_take(_vm: &mut VM, _argc: u8) -> Value {
    PENDING
        .with(|p| p.borrow_mut().take())
        .unwrap_or(Value::Undef)
}

/// `KT_EXC_DEPTH` — see [`KT_EXC_DEPTH`].
fn b_exc_depth(vm: &mut VM, _argc: u8) -> Value {
    Value::Int(vm.stack.len() as i64)
}

/// `KT_EXC_CUT` — see [`KT_EXC_CUT`].
fn b_exc_cut(vm: &mut VM, _argc: u8) -> Value {
    let depth = vm.pop().to_int().max(0) as usize;
    if depth <= vm.stack.len() {
        vm.stack.truncate(depth);
    }
    Value::Undef
}

/// `KT_EXC_STASH` — see [`KT_EXC_STASH`].
fn b_exc_stash(_vm: &mut VM, _argc: u8) -> Value {
    let held = PENDING.with(|p| p.borrow_mut().take());
    STASH.with(|s| s.borrow_mut().push(held));
    Value::Undef
}

/// `KT_EXC_UNSTASH` — see [`KT_EXC_UNSTASH`].
fn b_exc_unstash(_vm: &mut VM, _argc: u8) -> Value {
    let parked = STASH.with(|s| s.borrow_mut().pop()).flatten();
    // An exception raised by the finalizer itself replaces the parked one.
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        if p.is_none() {
            *p = parked;
        }
    });
    Value::Undef
}

/// `KT_EXC_ABORT` — see [`KT_EXC_ABORT`].
fn b_exc_abort(vm: &mut VM, _argc: u8) -> Value {
    let exc = PENDING
        .with(|p| p.borrow_mut().take())
        .unwrap_or(Value::Undef);
    // The same report an uncatchable raise prints: the line, then the trace.
    KT_ERROR.with(|e| *e.borrow_mut() = Some(uncaught_report(&exc)));
    vm.request_halt();
    Value::Undef
}

/// `KT_PRINTLN` / `KT_PRINT` — the suppressible print builtins (see
/// [`KT_PRINTLN`]). The compiler has already coerced the argument to its Kotlin
/// display form, so the value is printed verbatim.
fn b_println(vm: &mut VM, argc: u8) -> Value {
    let arg = if argc > 0 { Some(vm.pop()) } else { None };
    if !unwinding() {
        match arg {
            Some(v) => write_stdout(&format!("{}\n", v.to_str())),
            None => write_stdout("\n"),
        }
    }
    Value::Undef
}

fn b_print(vm: &mut VM, argc: u8) -> Value {
    let arg = if argc > 0 { Some(vm.pop()) } else { None };
    if !unwinding() {
        if let Some(v) = arg {
            write_stdout(&v.to_str());
        }
    }
    Value::Undef
}

/// `java.lang.Math.round(double)` — a port of the JDK's algorithm, not a
/// rewrite of its documentation.
///
/// The one-line spelling `floor(x + 0.5)` is the doc's *description* and it is
/// not what the JDK computes; the difference is observable. `0.5` added to
/// `0.49999999999999994` — the double just below one half — rounds UP to
/// exactly `1.0` in the addition itself, so the floor answers 1 where the JVM
/// answers 0. JDK 8's `Math.round` had that very bug (JDK-8010430); the fix
/// replaced the addition with the bit manipulation ported here, so no JVM in
/// this frontend's supported range computes the floor form.
///
/// The JDK body, transcribed: read the biased exponent, work out how far the
/// significand must shift to leave the value with one fractional bit, restore
/// the implicit leading bit, apply the sign, then add one and shift that bit
/// away — an exact half-up rounding with no rounding error of its own. A shift
/// outside `0..64` means the value is already integral (or too large to be
/// anything else), which the plain cast handles, and that same branch is what
/// makes NaN answer 0 and the infinities saturate.
fn java_math_round(a: f64) -> i64 {
    const SIGNIFICAND_WIDTH: i64 = 53;
    const EXP_BIAS: i64 = 1023;
    const EXP_BIT_MASK: u64 = 0x7FF0_0000_0000_0000;
    const SIGNIF_BIT_MASK: u64 = 0x000F_FFFF_FFFF_FFFF;

    let bits = a.to_bits();
    let biased_exp = ((bits & EXP_BIT_MASK) >> (SIGNIFICAND_WIDTH - 1)) as i64;
    let shift = (SIGNIFICAND_WIDTH - 2 + EXP_BIAS) - biased_exp;
    if (shift & -64) == 0 {
        let mut r = ((bits & SIGNIF_BIT_MASK) | (SIGNIF_BIT_MASK + 1)) as i64;
        if (bits as i64) < 0 {
            r = -r;
        }
        ((r >> shift) + 1) >> 1
    } else {
        // `as i64` in Rust saturates and maps NaN to 0, which is exactly what
        // the JVM's `d2l` does.
        a as i64
    }
}

/// `java.lang.Double.parseDouble`, which is NOT Rust's `f64::from_str`.
///
/// The two grammars differ in both directions, and every difference below was
/// measured on kotlinc 2.4.10 / JDK 21.0.12:
///
///   * **Java accepts a type suffix.** `"1.5d"`, `"1.5D"`, `"1.5f"` and
///     `"1.5F"` all parse to `1.5`; Rust rejects every one of them. Exactly one
///     suffix character is allowed, so `"1.5dd"` still fails.
///   * **Java accepts hexadecimal floating point.** `"0x1p3"` is 8.0 and
///     `"0X1.8p1"` is 3.0 — the `p` exponent is a power of TWO and is
///     mandatory. Rust has no such literal.
///   * **Rust accepts short infinity spellings.** `"inf"` and `"infinity"`
///     parse in Rust; Java's grammar admits only the exact word `Infinity`
///     (with an optional sign), so `"inf".toDouble()` must fault.
///   * **The whitespace they strip differs.** Java trims characters `<= ' '`,
///     which is ASCII only; Rust's `str::trim` strips Unicode whitespace and
///     would have accepted a no-break space around the number.
fn java_parse_double(s: &str) -> Option<f64> {
    let t = s.trim_matches(|c: char| c <= ' ');
    // At most one `d`/`D`/`f`/`F` suffix, and never on its own.
    let core = match t.chars().last() {
        Some('d' | 'D' | 'f' | 'F') if t.len() > 1 => &t[..t.len() - 1],
        _ => t,
    };
    let (sign, body) = match core.strip_prefix('-') {
        Some(b) => (-1.0, b),
        None => (1.0, core.strip_prefix('+').unwrap_or(core)),
    };
    if body == "Infinity" {
        return Some(sign * f64::INFINITY);
    }
    if body == "NaN" {
        return Some(f64::NAN);
    }
    if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        return java_parse_hex_double(hex).map(|v| sign * v);
    }
    // The decimal grammar, which Rust's parser is a superset of: reject the
    // spellings Rust adds (`inf`, `infinity`, `nan` in any case) by requiring a
    // digit, and let `from_str` do the rounding.
    if !body.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    if body
        .bytes()
        .any(|b| !matches!(b, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'))
    {
        return None;
    }
    body.parse::<f64>().ok().map(|v| sign * v)
}

/// The body of a Java hex-float literal, after `0x`/`0X` and the sign.
/// `hexDigits[.hexDigits]` then a MANDATORY binary exponent `p[+-]digits`.
fn java_parse_hex_double(hex: &str) -> Option<f64> {
    let (mantissa, exp) = hex.split_once(['p', 'P'])?;
    let exp: i32 = exp.parse().ok()?;
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    let mut value = 0.0f64;
    for c in int_part.chars() {
        value = value * 16.0 + f64::from(c.to_digit(16)?);
    }
    let mut scale = 1.0f64 / 16.0;
    for c in frac_part.chars() {
        value += f64::from(c.to_digit(16)?) * scale;
        scale /= 16.0;
    }
    Some(value * 2f64.powi(exp))
}

/// UTF-16 code units back to text, substituting an UNPAIRED SURROGATE the way
/// the JVM's UTF-8 encoder does.
///
/// A `String` member that cuts between the halves of a surrogate pair leaves
/// one behind — `"\u{1f600}b".drop(1)` is `[DC00, 0062]` — and Kotlin's
/// `String` holds it, because a JVM string is a code-unit sequence and not a
/// scalar sequence. Rust's `String` cannot, so the unit has to become
/// something on the way in. `from_utf16_lossy` picks `U+FFFD`, which prints as
/// three bytes the JVM never writes; the JVM's own encoder picks `?`, so that
/// is what this picks.
///
/// This is the ENCODER's substitution, not surrogate support: `[DC00]` still
/// loses its identity here, and `.code` on it answers `0x3F` where the JVM
/// answers `0xDC00`. Holding the unit would take a UTF-16 string
/// representation throughout.
fn utf16_to_string(units: &[u16]) -> String {
    char::decode_utf16(units.iter().copied())
        .map(|r| r.unwrap_or('?'))
        .collect()
}

/// `java.lang.Math.max(double, double)`, which is NOT `f64::max`.
///
/// Rust's `max` IGNORES a NaN operand and answers the other one; Java's
/// propagates it. They also disagree on the signed zeros, where Java is
/// explicit that `max(-0.0, 0.0)` is `+0.0` and Rust's is unspecified. Both
/// clauses are transcribed from the JDK body.
fn java_fmax(a: f64, b: f64) -> f64 {
    if a.is_nan() {
        return a;
    }
    if a == 0.0 && b == 0.0 && a.is_sign_negative() {
        return b;
    }
    if a >= b {
        a
    } else {
        b
    }
}

/// `java.lang.Math.min(double, double)` — see [`java_fmax`].
fn java_fmin(a: f64, b: f64) -> f64 {
    if a.is_nan() {
        return a;
    }
    if a == 0.0 && b == 0.0 && b.is_sign_negative() {
        return b;
    }
    if a <= b {
        a
    } else {
        b
    }
}

/// Kotlin's `Char.isWhitespace()`, which is NOT Rust's `char::is_whitespace`.
///
/// Kotlin defines it as `Character.isWhitespace(c) || Character.isSpaceChar(c)`
/// — the union of Java's two predicates — and that set differs from Unicode's
/// `White_Space` property, which is what Rust implements, at both ends:
///
///   * `U+001C`–`U+001F` (FS, GS, RS, US) are whitespace to Java and to nobody
///     else. Rust answers false.
///   * `U+0085` (NEL) has `White_Space=Yes`, so Rust answers true. Java's
///     `isWhitespace` excludes it and `isSpaceChar` does not cover it, so
///     Kotlin answers false.
///
/// Both were measured on kotlinc 2.4.10 / JDK 21.0.12. The rest is the three
/// separator categories (`Zs`/`Zl`/`Zp`, including the no-break spaces that
/// `isWhitespace` alone would drop) plus the C0 run `U+0009`–`U+000D`. The
/// separators are enumerated rather than derived because Rust's standard
/// library exposes no general-category query.
fn kotlin_is_whitespace(c: char) -> bool {
    matches!(c,
        '\u{9}'..='\u{d}'          // TAB, LF, VT, FF, CR
        | '\u{1c}'..='\u{1f}'      // FS, GS, RS, US
        | '\u{20}'                 // SPACE                     Zs
        | '\u{a0}'                 // NO-BREAK SPACE            Zs
        | '\u{1680}'               // OGHAM SPACE MARK          Zs
        | '\u{2000}'..='\u{200a}'  // EN QUAD … HAIR SPACE      Zs
        | '\u{2028}'               // LINE SEPARATOR            Zl
        | '\u{2029}'               // PARAGRAPH SEPARATOR       Zp
        | '\u{202f}'               // NARROW NO-BREAK SPACE     Zs
        | '\u{205f}'               // MEDIUM MATHEMATICAL SPACE Zs
        | '\u{3000}'               // IDEOGRAPHIC SPACE         Zs
    )
}

/// `String.trim()` / `trimStart()` / `trimEnd()` / `isBlank()` all key on
/// [`kotlin_is_whitespace`], so none of them may use Rust's `str::trim`.
fn kotlin_trim(s: &str, start: bool, end: bool) -> &str {
    let mut out = s;
    if start {
        out = out.trim_start_matches(kotlin_is_whitespace);
    }
    if end {
        out = out.trim_end_matches(kotlin_is_whitespace);
    }
    out
}

/// `CharSequence.lines()` — split at every `\r\n`, `\n` and lone `\r`, the
/// three terminators `lineSequence()` recognises. A trailing terminator leaves
/// a trailing empty line, as Kotlin's does.
fn kotlin_lines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let (mut start, mut i) = (0, 0);
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            b'\r' => {
                out.push(&s[start..i]);
                if bytes.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&s[start..]);
    out
}

/// Port of `kotlin.text.reindent` (Indent.kt): drop a blank FIRST or LAST
/// line, run every other line through `cut` (a `None` keeps the line as it
/// was), prefix what survives with `indent`, and join on `\n`.
fn kotlin_reindent(lines: &[&str], indent: &str, cut: impl Fn(&str) -> Option<String>) -> String {
    let last = lines.len().saturating_sub(1);
    lines
        .iter()
        .enumerate()
        .filter(|&(i, l)| !((i == 0 || i == last) && kotlin_trim(l, true, true).is_empty()))
        .map(|(_, l)| match cut(l) {
            Some(c) => format!("{indent}{c}"),
            None => l.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `String.replaceIndent(newIndent)` — `trimIndent()` is this with `""`. The
/// common indent is the least leading-whitespace width over the non-blank
/// lines, counted in `Char`s, and every line loses that many.
fn kotlin_replace_indent(s: &str, indent: &str) -> String {
    let lines = kotlin_lines(s);
    let width = |l: &str| {
        l.chars()
            .position(|c| !kotlin_is_whitespace(c))
            .unwrap_or_else(|| l.chars().count())
    };
    let common = lines
        .iter()
        .filter(|l| !kotlin_trim(l, true, true).is_empty())
        .map(|l| width(l))
        .min()
        .unwrap_or(0);
    kotlin_reindent(&lines, indent, |l| Some(l.chars().skip(common).collect()))
}

/// `String.replaceIndentByMargin(newIndent, marginPrefix)` — `trimMargin()` is
/// this with `""`. A line whose first non-whitespace text is the margin prefix
/// keeps what follows it; any other line is kept whole.
fn kotlin_replace_indent_by_margin(s: &str, indent: &str, margin: &str) -> Result<String, String> {
    if kotlin_trim(margin, true, true).is_empty() {
        return Err(
            "java.lang.IllegalArgumentException: marginPrefix must be non-blank string.".into(),
        );
    }
    let lines = kotlin_lines(s);
    Ok(kotlin_reindent(&lines, indent, |l| {
        let at = l.find(|c: char| !kotlin_is_whitespace(c))?;
        l[at..].strip_prefix(margin).map(str::to_string)
    }))
}

/// `String.trim(vararg chars: Char)` and its one-sided pair.
///
/// The vararg overload trims a CHARACTER SET rather than whitespace, so it
/// shares nothing with [`kotlin_trim`] but its shape: `"xxhixx".trimStart('x')`
/// is `hixx`, where the no-argument member leaves the receiver untouched. Each
/// argument is one `Char` — Kotlin has no string-set overload — and the set is
/// matched by whole `char`, which is what makes a supplementary character
/// trimmable at all.
fn kotlin_trim_chars(s: &str, set: &[char], start: bool, end: bool) -> String {
    let mut out = s;
    if start {
        out = out.trim_start_matches(|c| set.contains(&c));
    }
    if end {
        out = out.trim_end_matches(|c| set.contains(&c));
    }
    out.to_string()
}

/// The `Char`s a `trim`-family vararg call names, in argument order.
///
/// A `Char` rides as an integer code unit, so an argument is read back through
/// [`kotlin_string`] and its single character taken; anything that renders to
/// more than one character cannot have been a `Char` and is skipped rather than
/// silently matching a prefix.
fn trim_char_set(args: &[Value]) -> Vec<char> {
    args.iter()
        .filter_map(|v| {
            let s = kotlin_string(v);
            let mut it = s.chars();
            match (it.next(), it.next()) {
                (Some(c), None) => Some(c),
                _ => None,
            }
        })
        .collect()
}

/// `substringBefore`/`substringAfter` and their `…Last` pair.
///
/// All four take `(delimiter, missingDelimiterValue = this)` — the second
/// argument is what comes back when the delimiter is ABSENT, and defaulting it
/// to the receiver is the only reason the one-argument form answers the whole
/// string. `…Last` differs only in which occurrence it splits on.
fn substring_around(s: &str, delim: &str, after: bool, last: bool, missing: &str) -> String {
    let found = if last {
        // The `…Last` pair searches with `lastIndexOf`, whose default
        // `startIndex` is Kotlin's `lastIndex` and NOT the receiver's length —
        // the same divergence from `java.lang.String` the `lastIndexOf` member
        // carries. It shows only for an EMPTY delimiter, which Kotlin therefore
        // finds at the start of the LAST character: `"abc".substringAfterLast("")`
        // is `c`, where a length-based search would answer the empty string.
        if delim.is_empty() {
            s.char_indices().next_back().map(|(i, _)| i)
        } else {
            s.rfind(delim)
        }
    } else {
        s.find(delim)
    };
    match found {
        Some(at) => {
            if after {
                s[at + delim.len()..].to_string()
            } else {
                s[..at].to_string()
            }
        }
        None => missing.to_string(),
    }
}

/// `Char.titlecaseChar()` — `Character.toTitleCase`, which is the single-`Char`
/// uppercase mapping EXCEPT where Unicode gives a character a titlecase form of
/// its own.
///
/// The exceptions were MEASURED rather than recalled: a reference program
/// compared `titlecaseChar()` against `uppercaseChar()` over all 65 536 `Char`s
/// on the oracle toolchain and printed the pairs that differ. There are exactly
/// two families.
///
///   * The four Latin digraphs, whose three case forms (`Ǆ`/`ǅ`/`ǆ`) all
///     titlecase to the MIDDLE one.
///   * Georgian Mkhedruli, which has no titlecase mapping at all — it answers
///     the character unchanged, where `uppercaseChar` answers Mtavruli.
///
/// Nothing else differs; the Greek iota-subscript letters agree because their
/// single-`Char` uppercase already IS the titlecase form (the full uppercase
/// mapping expands past one `Char`, so `Character.toUpperCase(char)` gives the
/// titlecase one).
fn titlecase_char(c: char) -> char {
    match c as u32 {
        0x01C4..=0x01C6 => '\u{01C5}',
        0x01C7..=0x01C9 => '\u{01C8}',
        0x01CA..=0x01CC => '\u{01CB}',
        0x01F1..=0x01F3 => '\u{01F2}',
        0x10D0..=0x10FA | 0x10FD..=0x10FF => c,
        _ => single_uppercase(c),
    }
}

/// The one character `it` yields, or `None` when it yields any other number.
fn only(mut it: impl Iterator<Item = char>) -> Option<char> {
    match (it.next(), it.next()) {
        (Some(m), None) => Some(m),
        _ => None,
    }
}

/// `Character.toUpperCase(char)`: the SIMPLE uppercase mapping — one character
/// in, one character out.
///
/// Rust exposes the FULL mapping (`char::to_uppercase`), which is the same
/// mapping for all but two families:
///
///   * Characters with no single-character uppercase at all (`'ß'` expands to
///     `"SS"`). Those answer THEMSELVES on the JVM, which is what falling
///     through to `c` gives.
///   * The Greek letters with a subscript iota, whose full uppercase expands
///     (`'ᾀ'` is `"ἈΙ"`) while Unicode still gives them a one-character simple
///     uppercase — their TITLECASE form. `char::to_titlecase` would supply it,
///     but it is unstable, so the 27 characters are listed.
///
/// MEASURED, not recalled: a reference program printed `uppercaseChar().code`
/// for all 65 536 `Char`s on the oracle. With the list below this agrees on
/// every one of the 63 488 non-surrogate characters; without it, exactly those
/// 27 disagree.
fn single_uppercase(c: char) -> char {
    if let Some(m) = only(c.to_uppercase()) {
        return m;
    }
    match c as u32 {
        // Each of the three runs titlecases eight characters up by 8.
        u @ (0x1F80..=0x1F87 | 0x1F90..=0x1F97 | 0x1FA0..=0x1FA7) => {
            char::from_u32(u + 8).unwrap_or(c)
        }
        0x1FB3 => '\u{1FBC}',
        0x1FC3 => '\u{1FCC}',
        0x1FF3 => '\u{1FFC}',
        _ => c,
    }
}

/// `Character.toLowerCase(char)`: the SIMPLE lowercase mapping.
///
/// `U+0130` (`'İ'`) is the only character in the whole `Char` range whose FULL
/// lowercase expands (`"i̇"` — an `i` and a combining dot) while Unicode gives
/// it a one-character simple lowercase. Measured the same way as
/// [`single_uppercase`]: it is the sole disagreement over all 63 488
/// non-surrogate characters.
fn single_lowercase(c: char) -> char {
    if c == '\u{0130}' {
        return 'i';
    }
    only(c.to_lowercase()).unwrap_or(c)
}

/// The key two characters share exactly when an `ignoreCase` comparison calls
/// them equal — `Character.toLowerCase(Character.toUpperCase(c))`.
///
/// The JVM's rule is written as three tests (identical, equal uppercase, equal
/// lowercase-of-uppercase), but the first two imply the third, so one key
/// decides all three. Which rule it is was MEASURED rather than recalled:
/// folding through the uppercase and folding the character directly disagree on
/// exactly two `Char` pairs — `U+03D1`/`U+03F4` and `U+0130`/`U+0131` — and the
/// oracle answers `true` for both, under `Char.equals`, `String.equals`,
/// `indexOf`, `contains`, `replace`, `split`, `startsWith`, `endsWith`,
/// `compareTo` and `regionMatches` alike.
fn case_fold(c: char) -> char {
    single_lowercase(single_uppercase(c))
}

/// The code point at UTF-16 offset `k`, with the number of units it occupies.
///
/// A surrogate pair is only read as one when BOTH halves are below `lim`; a
/// pair straddling the bound reads as the lone high surrogate it starts with,
/// which is the JVM's `Character.codePointAt(seq, index, limit)` contract.
fn code_point_at(units: &[u16], k: usize, lim: usize) -> (u32, usize) {
    let hi = units[k] as u32;
    if (0xD800..0xDC00).contains(&hi) && k + 1 < lim {
        let lo = units[k + 1] as u32;
        if (0xDC00..0xE000).contains(&lo) {
            return (0x1_0000 + ((hi - 0xD800) << 10) + (lo - 0xDC00), 2);
        }
    }
    (hi, 1)
}

/// `String.compareTo(other, ignoreCase = true)` — the JVM's
/// `CASE_INSENSITIVE_ORDER`.
///
/// It walks CODE POINTS rather than `Char`s, but only as far as the shorter
/// receiver's UTF-16 length, so a surrogate pair straddling that bound reads as
/// a lone surrogate: `"𐐨".compareTo("a", true)` is 55200 (`0xD801 - 'a'`) and
/// not the difference of the two code points. The answer is the difference of
/// the first pair of code points whose folding keys differ, or the difference
/// of the two UTF-16 LENGTHS when no pair does.
///
/// MEASURED against the oracle over pairs chosen to separate this from the
/// three implementations it is easy to mistake it for: a per-`Char` walk
/// (`"𐐨a"` vs `"𐐀b"` is -1, not 40), a comparison of two lowercased strings
/// (`"İ"` vs `"i"` is 0, which their full lowercase mappings are not) and a
/// per-code-point walk without the length bound (`"𐐨"` vs `"a"` is 55200, not
/// 66503).
fn compare_ignore_case(a: &str, b: &str) -> i64 {
    let (au, bu): (Vec<u16>, Vec<u16>) = (a.encode_utf16().collect(), b.encode_utf16().collect());
    let fold_cp = |cp: u32| char::from_u32(cp).map_or(cp, |c| case_fold(c) as u32);
    let lim = au.len().min(bu.len());
    let mut k = 0;
    while k < lim {
        let (cp1, width) = code_point_at(&au, k, lim);
        let (cp2, _) = code_point_at(&bu, k, lim);
        if cp1 != cp2 {
            let (f1, f2) = (fold_cp(cp1), fold_cp(cp2));
            if f1 != f2 {
                return f1 as i64 - f2 as i64;
            }
        }
        k += width;
    }
    au.len() as i64 - bu.len() as i64
}

/// A receiver prepared for a case-insensitive scan: the case-folding key of
/// every character, and the UTF-16 offset each character starts at.
///
/// The offsets are what let a match report the index Kotlin specifies — every
/// `String` position in this file is a UTF-16 offset — even though folding is
/// per CHARACTER and a folded character need not encode to the same width as
/// the one it came from (`'İ'` folds to `'i'`).
struct Folded {
    keys: Vec<char>,
    /// `at[i]` is character `i`'s UTF-16 offset; `at[keys.len()]` is the
    /// receiver's whole UTF-16 length, so a match at the end still has one.
    at: Vec<usize>,
}

impl Folded {
    /// `s` folded for comparison; `ignore` false leaves every character as it
    /// is, so one scan serves both overloads.
    fn of(s: &str, ignore: bool) -> Folded {
        let mut keys = Vec::new();
        let mut at = Vec::new();
        let mut off = 0usize;
        for c in s.chars() {
            at.push(off);
            keys.push(if ignore { case_fold(c) } else { c });
            off += c.len_utf16();
        }
        at.push(off);
        Folded { keys, at }
    }

    fn len(&self) -> usize {
        self.keys.len()
    }

    fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The UTF-16 offset character `i` starts at.
    fn offset(&self, i: usize) -> usize {
        self.at[i]
    }

    /// The character index a UTF-16 offset falls on, clamped into range. An
    /// offset landing INSIDE a surrogate pair rounds down to the character that
    /// pair belongs to.
    fn index_at(&self, u16_off: usize) -> usize {
        match self.at.binary_search(&u16_off) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        }
    }

    /// The first character index at or after `from` where `needle` matches.
    fn find(&self, needle: &Folded, from: usize) -> Option<usize> {
        (from..=self.len().checked_sub(needle.len())?)
            .find(|&i| self.keys[i..i + needle.len()] == needle.keys[..])
    }

    /// The last character index at or before `from` where `needle` matches.
    fn rfind(&self, needle: &Folded, from: usize) -> Option<usize> {
        let last = self.len().checked_sub(needle.len())?;
        (0..=from.min(last))
            .rev()
            .find(|&i| self.keys[i..i + needle.len()] == needle.keys[..])
    }
}

/// `String.capitalize()` / `decapitalize()`.
///
/// Both are deprecated in Kotlin and both still compile and run, so parity owes
/// them their behaviour. `capitalize` prefers the TITLECASE form when the
/// character has one distinct from its uppercase (`"ǳx"` capitalizes to `"ǲx"`,
/// not `"Ǳx"`), and falls back to the full uppercase mapping — which may expand
/// past one character — otherwise. Neither touches a receiver whose first
/// character is already in the target case.
fn kotlin_capitalize(s: &str, up: bool) -> String {
    let Some(first) = s.chars().next() else {
        return s.to_string();
    };
    let rest = &s[first.len_utf8()..];
    if up {
        if !first.is_lowercase() {
            return s.to_string();
        }
        let title = titlecase_char(first);
        if title != single_uppercase(first) {
            format!("{title}{rest}")
        } else {
            format!("{}{rest}", first.to_uppercase())
        }
    } else {
        if first.is_lowercase() {
            return s.to_string();
        }
        format!("{}{rest}", first.to_lowercase())
    }
}

/// The `NegativeArraySizeException` a negative array length raises.
///
/// The JVM puts the REQUESTED LENGTH in the detail message — `anewarray`'s
/// throw has carried it since well before this frontend's floor, and JDK 17,
/// 21 and 26 were each measured answering `java.lang.NegativeArraySizeException:
/// -5` for `IntArray(-5)`. The bare form this used to raise is not an older
/// dialect that a version gate could have caught; NO JVM produces it.
fn negative_array_size(n: i64) -> String {
    format!("java.lang.NegativeArraySizeException: {n}")
}

/// The descriptor of the array `recv`, or one inferred from `items` when the
/// receiver is not an array object.
fn own_array_desc(recv: Option<&Value>, items: &[Value]) -> String {
    recv.and_then(|r| {
        with_obj(r, |o| match o {
            HeapObj::Array { desc, .. } => Some(desc.clone()),
            _ => None,
        })
        .flatten()
    })
    .unwrap_or_else(|| array_desc(items))
}

/// The JVM's default element for an array of descriptor `desc`: `0`, `0.0`,
/// `false` or the NUL `Char` for a primitive array, `null` for an object one.
fn array_zero(desc: &str) -> Value {
    match desc {
        "[D" | "[F" => Value::Float(0.0),
        "[Z" => Value::Bool(false),
        "[C" => char_of(0),
        "[I" | "[J" => Value::Int(0),
        "[S" | "[B" => narrow_elem(desc, Value::Int(0)),
        _ => Value::Undef,
    }
}

/// `v` as an element of an array with descriptor `desc`: a `ByteArray` or
/// `ShortArray` holds its elements BOXED (see [`KT_BOX_NARROW`]), so an
/// element that leaves the array — `toList()`, `first()`, a `for` — is still
/// a `Byte`/`Short`. Every other array holds `v` as it is.
fn narrow_elem(desc: &str, v: Value) -> Value {
    match (desc, &v) {
        ("[B", Value::Int(n)) => box_narrow(8, *n),
        ("[S", Value::Int(n)) => box_narrow(16, *n),
        // An unsigned literal stored into an unsigned array takes the
        // array's element type, as `it[1] = 200u` does on a `UByteArray`.
        (d, Value::Obj(_)) if unsigned_array_storage(d).is_some() => match unsigned_box(&v) {
            Some((bits, u)) => {
                let want = unsigned_bits(d.trim_start_matches("kotlin.").trim_end_matches("Array"))
                    .unwrap_or(bits);
                if want == bits {
                    v
                } else {
                    make_unsigned(want, u)
                }
            }
            None => v,
        },
        _ => v,
    }
}

/// Allocate `o`, boxing a `ByteArray`'s or `ShortArray`'s elements (see
/// [`narrow_elem`]).
fn alloc_array(o: HeapObj) -> Value {
    alloc(match o {
        HeapObj::Array { items, desc } if desc == "[B" || desc == "[S" => HeapObj::Array {
            items: items.into_iter().map(|v| narrow_elem(&desc, v)).collect(),
            desc,
        },
        other => other,
    })
}

/// The element-type word `System.arraycopy` names an array by in its faults:
/// `int`, `double`, … for a primitive array, `object array` otherwise.
fn arraycopy_kind(desc: &str) -> &'static str {
    match desc {
        "[I" => "int",
        "[J" => "long",
        "[D" => "double",
        "[F" => "float",
        "[Z" => "boolean",
        "[C" => "char",
        "[S" => "short",
        "[B" => "byte",
        _ => "object array",
    }
}

/// The fault `Array.copyOfRange(from, to)` raises over an array of `len`
/// elements, or `None` when the span is in bounds: the stdlib's own `toIndex`
/// check, then `Arrays.copyOfRange`'s crossed-bounds check, then
/// `System.arraycopy`'s on the source index — in that order.
fn copy_range_fault(desc: &str, from: i64, to: i64, len: usize) -> Option<String> {
    let len = len as i64;
    if to > len {
        return Some(format!(
            "java.lang.IndexOutOfBoundsException: toIndex ({to}) is greater than size ({len})."
        ));
    }
    if from > to {
        return Some(format!("java.lang.IllegalArgumentException: {from} > {to}"));
    }
    if from < 0 {
        return Some(format!(
            "java.lang.ArrayIndexOutOfBoundsException: arraycopy: source index {from} \
             out of bounds for {}[{len}]",
            arraycopy_kind(desc)
        ));
    }
    None
}

/// The fault `List.subList(from, to)` raises over a list of `len` elements, or
/// `None` when the span is in bounds. `AbstractList.subListRangeCheck` reports
/// ONE bound per fault, in this order, and a crossed pair is not out of bounds
/// at all — it is an `IllegalArgumentException` naming both.
fn sublist_fault(from: i64, to: i64, len: usize) -> Option<String> {
    if from < 0 {
        return Some(format!(
            "java.lang.IndexOutOfBoundsException: fromIndex = {from}"
        ));
    }
    if to > len as i64 {
        return Some(format!(
            "java.lang.IndexOutOfBoundsException: toIndex = {to}"
        ));
    }
    if from > to {
        return Some(format!(
            "java.lang.IllegalArgumentException: fromIndex({from}) > toIndex({to})"
        ));
    }
    None
}

/// `(first, last)` when `v` is an `IntRange` — not a stepped or reversed
/// progression, which the members that take one read as a plain
/// `Iterable<Int>`.
fn int_range_span(v: &Value) -> Option<(i64, i64)> {
    with_obj(v, |o| match o {
        HeapObj::Range(r) if !r.progression && !r.is_char => Some((r.first, r.end)),
        _ => None,
    })
    .flatten()
}

/// `KT_ARRAY_INIT` — see [`KT_ARRAY_INIT`]. An empty `desc` means the generic
/// `Array(n) { … }`, whose descriptor comes from the produced elements.
fn b_array_init(vm: &mut VM, _argc: u8) -> Value {
    let clo = vm.pop();
    let desc = vm.pop().to_str();
    let n = vm.pop().to_int();
    // `List(n) { … }` rides the same loop (see the compiler's `List` arm); its
    // negative size is `ArrayList`'s capacity fault, not an array's.
    let is_list = desc == "List";
    if n < 0 && is_list {
        fault(
            vm,
            format!("java.lang.IllegalArgumentException: Illegal Capacity: {n}"),
        );
        return Value::Undef;
    }
    if n < 0 {
        fault(vm, negative_array_size(n));
        return Value::Undef;
    }
    let mut items = Vec::with_capacity(n as usize);
    for i in 0..n {
        match invoke_closure(vm, &clo, &[Value::Int(i)]) {
            Ok(v) => items.push(v),
            Err(e) => {
                fault(vm, e);
                return Value::Undef;
            }
        }
    }
    if is_list {
        return alloc(HeapObj::List(items));
    }
    let desc = if desc.is_empty() {
        array_desc(&items)
    } else {
        desc
    };
    alloc_array(HeapObj::Array { items, desc })
}

/// A copy of `v`'s range, when it is one — read out so its elements can be
/// built (an unsigned range's are heap boxes) outside the heap borrow.
fn range_obj(v: &Value) -> Option<RangeObj> {
    with_obj(v, |o| match o {
        HeapObj::Range(r) => Some(*r),
        _ => None,
    })
    .flatten()
}

/// Allocate `obj` on the heap and return its handle.
///
/// Handles are dealt out from `0` upward and the top 64 K of the space is
/// reserved for [`CHAR_TAG`], so the allocator stops before it would mint a
/// handle that reads back as a `Char`.
fn alloc(obj: HeapObj) -> Value {
    HEAP.with(|h| {
        let mut h = h.borrow_mut();
        let id = h.len() as u32;
        if id >= CHAR_TAG {
            return Value::Undef;
        }
        h.push(obj);
        Value::Obj(id)
    })
}

/// Run `f` with a shared borrow of heap object `id` (if the handle is live).
/// A `Char` handle is never live — it points into the reserved [`CHAR_TAG`]
/// region above the heap's length — so char-carrying values fall through to
/// each caller's non-object branch unless that caller handles them first.
fn with_obj<T>(v: &Value, f: impl FnOnce(&HeapObj) -> T) -> Option<T> {
    let Value::Obj(id) = v else { return None };
    refresh_view(*id);
    HEAP.with(|h| h.borrow().get(*id as usize).map(f))
}

/// Run `f` with a mutable borrow of heap object `id` (if the handle is live).
fn with_obj_mut<T>(v: &Value, f: impl FnOnce(&mut HeapObj) -> T) -> Option<T> {
    let Value::Obj(id) = v else { return None };
    note_backing_write(*id);
    HEAP.with(|h| h.borrow_mut().get_mut(*id as usize).map(f))
}

// ── kotlin.Char ─────────────────────────────────────────────────────────────
//
// A Kotlin `Char` is a UTF-16 code unit — exactly 65 536 values — and it is a
// type of its own: `'a'` is not `97`, `'a' + 1` is `'b'` (not `98`), and
// `println(listOf('a'))` prints `[a]`. `fusevm::Value` has no `Char` variant, so
// the representation has to come out of a variant that already exists without
// colliding with the values Kotlin puts there.
//
// It is the top 64 K of the `Value::Obj` handle space: `Value::Obj(CHAR_TAG |
// code)`. Three properties fall out of that choice, and together they are what
// make a real `Char` affordable:
//
// - **No allocation and no interning.** The handle *is* the character, so
//   `'a'` built in two places is the same handle — `Op::NumEq` on two chars is
//   still a native integer compare, and a char works as a `Map`/`Set` key
//   through the existing handle-identity path.
// - **Disjoint from `Int`.** A `Char` is not a `Value::Int`, so no integer
//   value can be mistaken for one; `is Char` and `is Int` answer differently,
//   and a `Long` holding 97 never prints as `a`.
// - **Rejected, not coerced, by native arithmetic.** `Op::Add`/`Op::NumLt` on a
//   non-numeric operand delegate to the VM's [`fusevm::NumericHook`] (see
//   [`num_hook`]) instead of silently coercing it, which is what lets `it + 1`
//   inside a lambda — a statically untyped position, lowered to a *native* op —
//   do `Char` arithmetic. The same gate stops the JIT from compiling a block
//   whose slots hold a char, so a char never reaches native code as a 0.

/// The base of the reserved `Value::Obj` handle range that carries a `Char`.
pub const CHAR_TAG: u32 = 0xFFFF_0000;

/// The `Value` for code unit `code` (truncated to 16 bits, as the JVM does).
pub fn char_of(code: i64) -> Value {
    Value::Obj(CHAR_TAG | (code as u32 & 0xFFFF))
}

/// `Some(code unit)` when `v` is a `Char`.
pub fn char_code(v: &Value) -> Option<i64> {
    match v {
        Value::Obj(id) if *id >= CHAR_TAG => Some((*id & 0xFFFF) as i64),
        _ => None,
    }
}

/// Box `f` (already at 32-bit precision) so its width survives an erased
/// position. See [`KT_BOX_F32`].
fn box_f32(f: f64) -> Value {
    alloc(HeapObj::F32(f as f32))
}

/// `a / b` at 32-bit width when either operand is a boxed `Float`, else `None`.
/// `_long` is unused; the shape mirrors [`float32_mod`].
fn float32_div(a: &Value, b: &Value, _long: bool) -> Option<Value> {
    if f32_box(a).is_none() && f32_box(b).is_none() {
        return None;
    }
    Some(box_f32((num_f64(a) as f32 / num_f64(b) as f32) as f64))
}

/// `a % b` at 32-bit width when either operand is a boxed `Float`, else `None`.
fn float32_mod(a: &Value, b: &Value) -> Option<Value> {
    if f32_box(a).is_none() && f32_box(b).is_none() {
        return None;
    }
    Some(box_f32((num_f64(a) as f32 % num_f64(b) as f32) as f64))
}

/// The value of a `java.math.BigInteger` box.
fn big_box(v: &Value) -> Option<num_bigint::BigInt> {
    if !matches!(v, Value::Obj(_)) {
        return None;
    }
    with_obj(v, |o| match o {
        HeapObj::Big(b) => Some(b.clone()),
        _ => None,
    })
    .flatten()
}

/// An integral receiver or argument of any width: an `Int`/`Long` value or a
/// boxed `Long`/`Byte`/`Short`.
fn integral(v: &Value) -> Option<i64> {
    match v {
        Value::Int(n) => Some(*n),
        _ => i64_box(v).or_else(|| narrow_box(v).map(|(_, n)| n)),
    }
}

/// The `BigInteger` surface: the constructors the frontend lowers onto a
/// receiver (`#bigParse` on the text, `#bigOf` on the `Long`), Kotlin's
/// `toBigInteger`/`toBigIntegerOrNull` extensions, and every member and
/// operator of a `BigInteger` receiver (see [`crate::bigint::method`]).
fn big_member(recv: &Value, name: &str, args: &[Value]) -> Option<Result<Value, String>> {
    use crate::bigint::{self, Arg, Out};
    let radix = |i: usize| args.get(i).and_then(integral).unwrap_or(10);
    match (recv, name) {
        (Value::Str(s), "#bigParse") if args.len() <= 1 => {
            return Some(bigint::parse(s, radix(0)).map(|b| alloc(HeapObj::Big(b))));
        }
        // Kotlin's extension checks the radix itself (`checkRadix`) before the
        // constructor would.
        (Value::Str(s), "toBigInteger") if args.len() <= 1 => {
            let r = radix(0);
            if !(2..=36).contains(&r) {
                return Some(Err(format!(
                    "java.lang.IllegalArgumentException: radix {r} was not in valid range 2..36"
                )));
            }
            return Some(bigint::parse(s, r).map(|b| alloc(HeapObj::Big(b))));
        }
        (Value::Str(s), "toBigIntegerOrNull") if args.len() <= 1 => {
            return Some(
                bigint::parse_or_null(s, radix(0))
                    .map(|b| b.map_or(Value::Undef, |b| alloc(HeapObj::Big(b)))),
            );
        }
        (_, "#bigOf" | "toBigInteger") if args.is_empty() => {
            let n = integral(recv)?;
            return Some(Ok(alloc(HeapObj::Big(n.into()))));
        }
        _ => {}
    }
    let b = big_box(recv)?;
    if name == "equals" && args.len() == 1 {
        return Some(Ok(Value::Bool(big_box(&args[0]).as_ref() == Some(&b))));
    }
    let args: Vec<Arg> = args
        .iter()
        .map(|a| big_box(a).map(Arg::Big).or_else(|| integral(a).map(Arg::Int)))
        .collect::<Option<_>>()?;
    let out = bigint::method(&b, name, &args)?;
    Some(out.map(|o| match o {
        Out::Big(b) => alloc(HeapObj::Big(b)),
        Out::Int(n) => Value::Int(n),
        Out::Long(n) => Value::Int(n),
        Out::Double(f) => Value::Float(f),
        Out::Bool(v) => Value::Bool(v),
        Out::Str(s) => Value::str(s),
        Out::Pair(q, r) => alloc_array(HeapObj::Array {
            items: vec![alloc(HeapObj::Big(q)), alloc(HeapObj::Big(r))],
            desc: "[Ljava.math.BigInteger;".to_string(),
        }),
    }))
}

/// `Some(i64)` when `v` is a boxed `Long`.
fn i64_box(v: &Value) -> Option<i64> {
    with_obj(v, |o| match o {
        HeapObj::I64(n) => Some(*n),
        _ => None,
    })
    .flatten()
}

/// `Some((bits, value))` when `v` is a boxed `Byte` (8) or `Short` (16).
fn narrow_box(v: &Value) -> Option<(u8, i64)> {
    with_obj(v, |o| match o {
        HeapObj::Narrow { bits, v } => Some((*bits, i64::from(*v))),
        _ => None,
    })
    .flatten()
}

/// `v` with a boxed `Byte`/`Short` replaced by the bare `Int` it promotes to —
/// what every operator sees, since Kotlin promotes both before operating.
fn unbox_narrow(v: &Value) -> Value {
    narrow_box(v).map_or_else(|| v.clone(), |(_, n)| Value::Int(n))
}

/// [`unbox_narrow`] taking the value, with no lookup for a non-heap one —
/// the shape the arithmetic ops pop their operands in.
fn unbox_narrow_obj(v: Value) -> Value {
    match v {
        Value::Obj(_) => unbox_narrow(&v),
        other => other,
    }
}

/// Box `n` as a `Byte` (`bits == 8`) or `Short` (`bits == 16`), truncating it
/// to that width first. See [`KT_BOX_NARROW`].
fn box_narrow(bits: u8, n: i64) -> Value {
    let v = if bits == 8 { n as i8 as i16 } else { n as i16 };
    alloc(HeapObj::Narrow { bits, v })
}

/// Box `n` so its `Long` width survives an erased position. See [`KT_BOX_I64`].
fn box_i64(n: i64) -> Value {
    alloc(HeapObj::I64(n))
}

// ── Unsigned integers ───────────────────────────────────────────────────────
//
// `UByte`/`UShort`/`UInt`/`ULong` are Kotlin value classes over the signed
// types. Here each is a heap box (`HeapObj::Unsigned`) holding its bits masked
// to the type's width, so it keeps its class through every position and every
// operator on one reaches these functions rather than a native signed op.

/// The signed array an unsigned array class (`kotlin.UIntArray`) stores its
/// elements in, by JVM descriptor; `None` for any other array descriptor.
fn unsigned_array_storage(desc: &str) -> Option<&'static str> {
    match desc {
        "kotlin.UByteArray" => Some("[B"),
        "kotlin.UShortArray" => Some("[S"),
        "kotlin.UIntArray" => Some("[I"),
        "kotlin.ULongArray" => Some("[J"),
        _ => None,
    }
}

/// The signed value an unsigned box is stored as on the JVM — its bits read
/// as two's complement at its own width (`200u` as a `UByte` is `-56`). Any
/// other value is itself.
fn unsigned_storage_value(v: &Value) -> Value {
    match unsigned_box(v) {
        Some((bits, u)) if bits < 64 => {
            let shift = 64 - u32::from(bits);
            Value::Int(((u << shift) as i64) >> shift)
        }
        Some((_, u)) => Value::Int(u as i64),
        None => v.clone(),
    }
}

/// The width of an unsigned type name, in bits.
fn unsigned_bits(name: &str) -> Option<u8> {
    match name {
        "UByte" => Some(8),
        "UShort" => Some(16),
        "UInt" => Some(32),
        "ULong" => Some(64),
        _ => None,
    }
}

fn unsigned_name(bits: u8) -> &'static str {
    match bits {
        8 => "UByte",
        16 => "UShort",
        32 => "UInt",
        _ => "ULong",
    }
}

fn unsigned_mask(bits: u8, v: u64) -> u64 {
    if bits >= 64 {
        v
    } else {
        v & ((1u64 << bits) - 1)
    }
}

/// A boxed unsigned value of `bits` width.
fn make_unsigned(bits: u8, v: u64) -> Value {
    alloc(HeapObj::Unsigned {
        bits,
        v: unsigned_mask(bits, v),
    })
}

/// `(bits, value)` when `v` is an unsigned box.
fn unsigned_box(v: &Value) -> Option<(u8, u64)> {
    if !matches!(v, Value::Obj(_)) {
        return None;
    }
    with_obj(v, |o| match o {
        HeapObj::Unsigned { bits, v } => Some((*bits, *v)),
        _ => None,
    })
    .flatten()
}

/// `n.toUInt()` and its siblings on a signed or unsigned integer: the low
/// `bits` of its two's-complement form. A floating-point value saturates into
/// the type's range (NaN is 0), as `Double.toUInt()` does.
fn to_unsigned(bits: u8, v: &Value) -> Option<Value> {
    if let Some((_, u)) = unsigned_box(v) {
        return Some(make_unsigned(bits, u));
    }
    if let Some(n) = i64_box(v) {
        return Some(make_unsigned(bits, n as u64));
    }
    match v {
        Value::Int(n) => Some(make_unsigned(bits, *n as u64)),
        Value::Float(f) => {
            let max = unsigned_mask(bits, u64::MAX);
            let u = if f.is_nan() || *f <= 0.0 {
                0
            } else if *f >= max as f64 {
                max
            } else {
                *f as u64
            };
            Some(make_unsigned(bits, u))
        }
        _ => None,
    }
}

/// `UInt.hashCode()` and its siblings: the hash of the signed value with the
/// same bits — `UByte` hashes as its `Byte`, `ULong` folds like a `Long`.
fn unsigned_hash(bits: u8, v: u64) -> i32 {
    match bits {
        8 => i32::from(v as u8 as i8),
        16 => i32::from(v as u16 as i16),
        32 => v as u32 as i32,
        _ => (v ^ (v >> 32)) as i32,
    }
}

/// A binary operator or infix member between two unsigned values. `UByte`
/// and `UShort` arithmetic answers a `UInt`, and a `UInt` against a `ULong`
/// answers a `ULong`; the bitwise members keep the operands' own width.
fn unsigned_binary(name: &str, a: (u8, u64), b: (u8, u64)) -> Option<Result<Value, String>> {
    let wide = a.0.max(b.0).max(32);
    let (x, y) = (a.1, b.1);
    let div_zero = || Err("java.lang.ArithmeticException: / by zero".to_string());
    Some(Ok(match name {
        "plus" => make_unsigned(wide, x.wrapping_add(y)),
        "minus" => make_unsigned(wide, x.wrapping_sub(y)),
        "times" => make_unsigned(wide, x.wrapping_mul(y)),
        "div" | "floorDiv" => match y {
            0 => return Some(div_zero()),
            _ => make_unsigned(wide, x / y),
        },
        "rem" | "mod" => match y {
            0 => return Some(div_zero()),
            _ => make_unsigned(wide, x % y),
        },
        "and" => make_unsigned(a.0, x & y),
        "or" => make_unsigned(a.0, x | y),
        "xor" => make_unsigned(a.0, x ^ y),
        "compareTo" => Value::Int(x.cmp(&y) as i64),
        "coerceAtLeast" => make_unsigned(a.0, x.max(y)),
        "coerceAtMost" => make_unsigned(a.0, x.min(y)),
        _ => return None,
    }))
}

/// A member of an unsigned value. `None` for a name it does not declare, which
/// the caller reports as unresolved.
fn unsigned_method(bits: u8, v: u64, name: &str, args: &[Value]) -> Option<Result<Value, String>> {
    let shift = |a: &Value| (a.to_int() as u32) & (u32::from(bits) - 1);
    Some(Ok(match (name, args) {
        ("toInt", []) => Value::Int(i64::from(v as u32 as i32)),
        ("toLong", []) => Value::Int(v as i64),
        ("toShort", []) => Value::Int(i64::from(v as u16 as i16)),
        ("toByte", []) => Value::Int(i64::from(v as u8 as i8)),
        ("toDouble", []) => Value::Float(v as f64),
        ("toFloat", []) => Value::Float(f64::from(v as f32)),
        ("toString", []) => Value::str(v.to_string()),
        ("toString", [radix]) => Value::str(unsigned_radix(v, radix.to_int())),
        ("hashCode", []) => Value::Int(i64::from(unsigned_hash(bits, v))),
        ("inc", []) => make_unsigned(bits, v.wrapping_add(1)),
        ("dec", []) => make_unsigned(bits, v.wrapping_sub(1)),
        ("inv", []) => make_unsigned(bits, !v),
        ("shl", [n]) if bits >= 32 => make_unsigned(bits, v << shift(n)),
        ("shr", [n]) if bits >= 32 => make_unsigned(bits, v >> shift(n)),
        ("countOneBits", []) => Value::Int(i64::from(v.count_ones())),
        ("countLeadingZeroBits", []) => {
            Value::Int(i64::from(v.leading_zeros()) - (64 - i64::from(bits)))
        }
        ("countTrailingZeroBits", []) => {
            Value::Int(i64::from(v.trailing_zeros().min(u32::from(bits))))
        }
        (conv, []) if conv.strip_prefix("to").and_then(unsigned_bits).is_some() => {
            let to = conv
                .strip_prefix("to")
                .and_then(unsigned_bits)
                .unwrap_or(64);
            make_unsigned(to, v)
        }
        ("coerceIn", [lo, hi]) => {
            let (lo, hi) = (unsigned_box(lo)?.1, unsigned_box(hi)?.1);
            if lo > hi {
                return Some(Err(format!(
                    "java.lang.IllegalArgumentException: Cannot coerce value to an empty range: maximum {hi} is less than minimum {lo}."
                )));
            }
            make_unsigned(bits, v.clamp(lo, hi))
        }
        (_, [other]) => {
            let b = unsigned_box(other)?;
            return unsigned_binary(name, (bits, v), b);
        }
        _ => return None,
    }))
}

/// `"42".toUInt()` and its siblings: the string read as an unsigned number of
/// the named width (an optional radix as the argument). The `…OrNull` forms
/// answer null where the plain ones raise `NumberFormatException`.
fn parse_unsigned(s: &str, name: &str, args: &[Value]) -> Option<Result<Value, String>> {
    let (ty, or_null) = match name.strip_suffix("OrNull") {
        Some(base) => (base.strip_prefix("to")?, true),
        None => (name.strip_prefix("to")?, false),
    };
    let bits = unsigned_bits(ty)?;
    let radix = args.first().map_or(10, |r| r.to_int()) as u32;
    let parsed = (!s.starts_with('+') || s.len() > 1)
        .then(|| u64::from_str_radix(s.strip_prefix('+').unwrap_or(s), radix).ok())
        .flatten()
        .filter(|u| unsigned_mask(bits, *u) == *u);
    Some(match (parsed, or_null) {
        (Some(u), _) => Ok(make_unsigned(bits, u)),
        (None, true) => Ok(Value::Undef),
        (None, false) => Err(format!(
            "java.lang.NumberFormatException: Invalid number format: '{s}'"
        )),
    })
}

/// The unsigned members [`kt_method`] answers first: every member of an
/// unsigned value, the `toUInt()` family on a signed number, and the
/// `toUInt()` family on a `String`.
fn unsigned_member(recv: &Value, name: &str, args: &[Value]) -> Option<Result<Value, String>> {
    if let Some((bits, v)) = unsigned_box(recv) {
        return unsigned_method(bits, v, name, args);
    }
    if let Value::Str(s) = recv {
        return parse_unsigned(s, name, args);
    }
    let bits = name.strip_prefix("to").and_then(unsigned_bits)?;
    if !args.is_empty() || char_code(recv).is_some() {
        return None;
    }
    to_unsigned(bits, recv).map(Ok)
}

/// `Some(f32)` when `v` is a boxed `Float`.
fn f32_box(v: &Value) -> Option<f32> {
    with_obj(v, |o| match o {
        HeapObj::F32(f) => Some(*f),
        _ => None,
    })
    .flatten()
}

/// `v` as an `f64`, unboxing a boxed `Float` on the way. Every numeric reader
/// goes through this rather than `Value::to_float`, which would read a box's
/// HANDLE as a number.
fn num_f64(v: &Value) -> f64 {
    match (f32_box(v), i64_box(v)) {
        (Some(f), _) => f as f64,
        (_, Some(n)) => n as f64,
        _ if narrow_box(v).is_some() => unbox_narrow(v).to_float(),
        _ => v.to_float(),
    }
}

/// `v` as an `i64`, unboxing a boxed `Long` on the way. The integral
/// counterpart of [`num_f64`], for the readers that want the exact 64-bit value
/// rather than one that has been through an `f64`.
fn num_i64(v: &Value) -> i64 {
    match i64_box(v) {
        Some(n) => n,
        None => unbox_narrow(v).to_int(),
    }
}

/// Whether `v` is a `Char`.
fn is_char(v: &Value) -> bool {
    char_code(v).is_some()
}

/// The integral value of a number-like operand: a `Char`'s code unit, or the
/// value's own integer form.
fn num_of(v: &Value) -> i64 {
    char_code(v)
        .or_else(|| unsigned_box(v).map(|u| u.1 as i64))
        .or_else(|| i64_box(v))
        .unwrap_or_else(|| v.to_int())
}

/// The one-character string a `Char` displays as. An unpaired surrogate has no
/// `char` of its own; the JVM prints it as a lone code unit, which no Rust
/// `String` can hold, so it renders as the replacement character.
fn char_string(code: i64) -> String {
    char::from_u32(code as u32)
        .unwrap_or(char::REPLACEMENT_CHARACTER)
        .to_string()
}

/// The Kotlin result of a native arithmetic or comparison op fusevm refused to
/// compute itself. Installed by [`install_numeric`] on a program that can build
/// a `Char`; see the module note above for why that is the seam.
///
/// Two cases reach here:
///
/// - a `Char` operand, which fusevm cannot add or order — the Kotlin rules are
///   `Char + Int`/`Char - Int` → `Char` (truncated to 16 bits, as `(char)` does
///   on the JVM), `Char - Char` → `Int`, and comparison by code unit;
/// - anything else fusevm's *strict* policy hands over — an `i64` overflow, or
///   a non-numeric operand. Both reproduce the non-strict result exactly
///   (wrapping arithmetic, `to_float` coercion), so installing the hook changes
///   nothing but `Char`.
fn num_hook(op: NumOp, a: &Value, b: &Value) -> Result<Value, String> {
    use NumOp::*;
    // A boxed `Byte`/`Short` takes part as the `Int` it promotes to.
    if narrow_box(a).is_some() || narrow_box(b).is_some() {
        let (a, b) = (unbox_narrow(a), unbox_narrow(b));
        if let (Value::Int(x), Value::Int(y)) = (&a, &b) {
            let (x, y) = (*x, *y);
            return Ok(match op {
                Add => Value::Int(x.wrapping_add(y)),
                Sub => Value::Int(x.wrapping_sub(y)),
                Mul => Value::Int(x.wrapping_mul(y)),
                Neg => Value::Int(x.wrapping_neg()),
                Div | Mod if y == 0 => {
                    return Err("java.lang.ArithmeticException: / by zero".to_string())
                }
                Div => Value::Int(x.wrapping_div(y)),
                Mod => Value::Int(x.wrapping_rem(y)),
                Pow => Value::Float((x as f64).powf(y as f64)),
                Lt => Value::Bool(x < y),
                Gt => Value::Bool(x > y),
                Le => Value::Bool(x <= y),
                Ge => Value::Bool(x >= y),
                Eq => Value::Bool(x == y),
                Ne => Value::Bool(x != y),
            });
        }
        return num_hook(op, &a, &b);
    }
    // Kotlin's `String.plus(Any?)`: `+` with a String operand concatenates, in
    // every position. The compiler emits `Op::Concat` where it can see a String
    // statically; this is the case where it cannot — `xs.fold("") { acc, c ->
    // acc + c }`, whose operands are both untyped.
    if op == Add && (matches!(a, Value::Str(_)) || matches!(b, Value::Str(_))) {
        return Ok(Value::str(format!(
            "{}{}",
            kotlin_string(a),
            kotlin_string(b)
        )));
    }
    // A boxed `Float` operand keeps the operation at 32-bit width and re-boxes,
    // exactly as the statically-`Float` path does — this is what makes
    // `xs.map { it * 2 }` over a `List<Float>` answer in single precision, where
    // `it` carries no static type at all. The comparisons answer a `Bool` and so
    // leave the box behind.
    if f32_box(a).is_some() || f32_box(b).is_some() {
        let (x, y) = (num_f64(a) as f32, num_f64(b) as f32);
        return Ok(match op {
            Add => box_f32((x + y) as f64),
            Sub => box_f32((x - y) as f64),
            Mul => box_f32((x * y) as f64),
            Div => box_f32((x / y) as f64),
            Mod => box_f32((x % y) as f64),
            Neg => box_f32(-x as f64),
            Pow => box_f32(x.powf(y) as f64),
            Lt => Value::Bool(x < y),
            Gt => Value::Bool(x > y),
            Le => Value::Bool(x <= y),
            Ge => Value::Bool(x >= y),
            Eq => Value::Bool(x == y),
            Ne => Value::Bool(x != y),
        });
    }
    // A boxed `Long` operand keeps the operation integral and re-boxes, the way
    // the `Float` arm above keeps its width. Without it `listOf<Any>(1L)[0] + 1`
    // would read the box's HANDLE as a number.
    if i64_box(a).is_some() || i64_box(b).is_some() {
        let (x, y) = (num_i64(a), num_i64(b));
        // A floating operand widens the whole operation, as `Long + Double`
        // does; the box is only about the INTEGRAL side.
        if matches!(a, Value::Float(_))
            || matches!(b, Value::Float(_))
            || f32_box(a).is_some()
            || f32_box(b).is_some()
        {
            let (fa, fb) = (num_f64(a), num_f64(b));
            return Ok(match op {
                Add => Value::Float(fa + fb),
                Sub => Value::Float(fa - fb),
                Mul => Value::Float(fa * fb),
                Div => Value::Float(fa / fb),
                Mod => Value::Float(fa % fb),
                Neg => Value::Float(-fa),
                Pow => Value::Float(fa.powf(fb)),
                Lt => Value::Bool(fa < fb),
                Gt => Value::Bool(fa > fb),
                Le => Value::Bool(fa <= fb),
                Ge => Value::Bool(fa >= fb),
                Eq => Value::Bool(fa == fb),
                Ne => Value::Bool(fa != fb),
            });
        }
        return Ok(match op {
            Add => box_i64(x.wrapping_add(y)),
            Sub => box_i64(x.wrapping_sub(y)),
            Mul => box_i64(x.wrapping_mul(y)),
            Neg => box_i64(x.wrapping_neg()),
            Div if y == 0 => return Err("java.lang.ArithmeticException: / by zero".to_string()),
            Div => box_i64(x.wrapping_div(y)),
            Mod if y == 0 => return Err("java.lang.ArithmeticException: / by zero".to_string()),
            Mod => box_i64(x.wrapping_rem(y)),
            Pow => Value::Float((x as f64).powf(y as f64)),
            Lt => Value::Bool(x < y),
            Gt => Value::Bool(x > y),
            Le => Value::Bool(x <= y),
            Ge => Value::Bool(x >= y),
            Eq => Value::Bool(x == y),
            Ne => Value::Bool(x != y),
        });
    }
    if is_char(a) || is_char(b) {
        let (x, y) = (num_of(a), num_of(b));
        return Ok(match op {
            // `Char - Char` is the distance between two characters; every other
            // additive form keeps the Char side's type.
            Sub if is_char(a) && is_char(b) => Value::Int(x - y),
            Add | Sub => {
                let n = if op == Add { x + y } else { x - y };
                char_of(n)
            }
            Lt => Value::Bool(x < y),
            Gt => Value::Bool(x > y),
            Le => Value::Bool(x <= y),
            Ge => Value::Bool(x >= y),
            Eq => Value::Bool(x == y),
            Ne => Value::Bool(x != y),
            // Kotlin defines no `*`, `/`, `%`, `pow`, or unary `-` on `Char`, so
            // these are unreachable from a program `kotlinc` accepts; operating
            // on the code unit keeps them total rather than faulting.
            Mul => Value::Int(x * y),
            Div if y == 0 => return Err("java.lang.ArithmeticException: / by zero".to_string()),
            Div => Value::Int(x / y),
            Mod if y == 0 => return Err("java.lang.ArithmeticException: / by zero".to_string()),
            Mod => Value::Int(x % y),
            Pow => Value::Float((x as f64).powf(y as f64)),
            Neg => Value::Int(-x),
        });
    }
    // No Char in sight: reproduce fusevm's own non-strict result, so a program
    // that merely *could* build a char is not otherwise perturbed by the hook.
    let (fa, fb) = (a.to_float(), b.to_float());
    let ints = match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some((*x, *y)),
        _ => None,
    };
    Ok(match op {
        Add => match ints {
            Some((x, y)) => Value::Int(x.wrapping_add(y)),
            None => Value::Float(fa + fb),
        },
        Sub => match ints {
            Some((x, y)) => Value::Int(x.wrapping_sub(y)),
            None => Value::Float(fa - fb),
        },
        Mul => match ints {
            Some((x, y)) => Value::Int(x.wrapping_mul(y)),
            None => Value::Float(fa * fb),
        },
        Div => Value::Float(fa / fb),
        Mod => Value::Float(fa % fb),
        Pow => Value::Float(fa.powf(fb)),
        Neg => match a {
            Value::Int(x) => Value::Int(x.wrapping_neg()),
            _ => Value::Float(-fa),
        },
        Lt => Value::Bool(fa < fb),
        Gt => Value::Bool(fa > fb),
        Le => Value::Bool(fa <= fb),
        Ge => Value::Bool(fa >= fb),
        Eq => Value::Bool(fa == fb),
        Ne => Value::Bool(fa != fb),
    })
}

/// Take and clear any pending runtime-fault message.
pub fn take_error() -> Option<String> {
    KT_ERROR.with(|e| e.borrow_mut().take())
}

thread_local! {
    /// The handle of the marker every unset `lateinit` property holds,
    /// allocated on first use. Its identity is the whole of its meaning.
    static LATEINIT_UNSET: std::cell::Cell<Option<Value>> = const { std::cell::Cell::new(None) };
}

/// The unset-`lateinit` marker: one heap handle no program value can equal.
fn lateinit_unset() -> Value {
    LATEINIT_UNSET.with(|c| {
        let cur = c.take();
        let v = cur.unwrap_or_else(|| alloc(HeapObj::List(Vec::new())));
        c.set(Some(v.clone()));
        v
    })
}

/// Whether `v` is the unset-`lateinit` marker.
fn is_lateinit_unset(v: &Value) -> bool {
    matches!(v, Value::Obj(_))
        && LATEINIT_UNSET.with(|c| {
            let cur = c.take();
            let hit = matches!((cur.as_ref(), v), (Some(Value::Obj(a)), Value::Obj(b)) if a == b);
            c.set(cur);
            hit
        })
}

/// The fault a read of an unset `lateinit` property raises — Kotlin's
/// `throwUninitializedPropertyAccessException` wording.
fn lateinit_fault(name: &str) -> String {
    format!(
        "kotlin.UninitializedPropertyAccessException: lateinit property {name} has not been initialized"
    )
}

/// Raise [`lateinit_fault`] for the read of `name` keyed `key` in
/// [`LATEINIT_GETTERS`], with its getter's frame at the head of the trace when
/// the read goes through one.
fn lateinit_read_fault(vm: &mut VM, key: &str, name: &str) {
    let frame = LATEINIT_GETTERS.with(|t| t.borrow().get(key).cloned());
    GETTER_FRAME.with(|f| *f.borrow_mut() = frame);
    fault(vm, lateinit_fault(name));
    GETTER_FRAME.with(|f| f.borrow_mut().take());
}

/// Stop the run with `msg` — or, when the message names a JVM throwable and the
/// program contains a `try`, raise it as a catchable exception instead.
///
/// Every runtime error the host can report flows through here, so routing the
/// throwable ones into [`raise`] is what makes `1 / 0`, `!!` on null, and an
/// out-of-range index catchable without touching each call site. A
/// *frontend-internal* fault (one whose message is not a `java.…`/`kotlin.…`
/// throwable) always halts: it is a kotlinrs gap, not a Kotlin exception, and
/// swallowing it in a `catch` would hide it. A fault raised while an exception
/// is already unwinding is dropped — it is computed on garbage operands the
/// abandoned statement left behind.
fn fault(vm: &mut VM, msg: impl Into<String>) {
    if unwinding() {
        return;
    }
    let msg = msg.into();
    let throwable = throwable_from_message(&msg).is_some();
    if throwable && EXC_ENABLED.with(|e| e.get()) {
        if let Some(exc) = throwable_from_message(&msg) {
            raise(vm, exc);
            return;
        }
    }
    // Uncatchable here (no `try` in the program, or a frontend-internal fault):
    // stop the run. A JVM throwable gets the report line `java` prints for one
    // that reached the top of `main`; a kotlinrs-internal message stays bare.
    let msg = match throwable_from_message(&msg) {
        Some(exc) => {
            record_runtime_trace(vm, &exc);
            uncaught_report(&exc)
        }
        None => msg,
    };
    KT_ERROR.with(|e| *e.borrow_mut() = Some(msg));
    vm.request_halt();
}

/// `KT_DEPTH_GUARD` — see the constant.
fn depth_guard(vm: &mut VM) {
    if vm.frames.len() > MAX_CALL_DEPTH {
        if unwinding() {
            // `ip` is already past this op: back over it to the stub.
            vm.ip -= 3;
        } else {
            fault(vm, "java.lang.StackOverflowError");
        }
    }
}

/// The Kotlin value coercions (`KT_TO_STRING`/`KT_IDIV`/`KT_IMOD`) that the
/// language-agnostic ops can't express. Shared by the normal and debug handlers.
/// `KT_DBG_LINE` is stack-neutral and handled by the caller (a no-op for normal
/// runs, the DAP hook under `--dap`).
fn handle_coercion(vm: &mut VM, id: u16, arg: u8) {
    match id {
        KT_FFI_COMPILE => {
            let body = vm.pop();
            let b64 = body.to_str();
            if let Err(e) = fusevm::ffi::compile_and_register(&b64) {
                fault(vm, format!("rust {{}} block: {e}"));
            }
        }
        KT_FFI_CALL => {
            // Stack: [arg0 .. arg{n-1}, name]; name on top.
            let name = vm.pop().to_str();
            let n = arg as usize;
            let mut args = Vec::with_capacity(n);
            for _ in 0..n {
                args.push(vm.pop());
            }
            args.reverse();
            match fusevm::ffi::try_call(&name, &args) {
                Some(Ok(v)) => vm.push(v),
                Some(Err(e)) => {
                    fault(vm, format!("rust FFI call {name}: {e}"));
                    vm.push(Value::Undef);
                }
                None => {
                    fault(vm, format!("unresolved reference: {name}"));
                    vm.push(Value::Undef);
                }
            }
        }
        KT_METHOD => {
            // Stack: [recv, arg0 .. arg{n-1}, name]; name on top.
            let name = vm.pop().to_str();
            let n = arg as usize;
            let mut args = Vec::with_capacity(n);
            for _ in 0..n {
                args.push(vm.pop());
            }
            args.reverse();
            let recv = vm.pop();
            match kt_method(vm, &recv, &name, &args) {
                Ok(v) => vm.push(v),
                Err(e) => {
                    fault(vm, e);
                    vm.push(Value::Undef);
                }
            }
        }
        KT_NEW => {
            // Stack: [metaStr, v0 .. v{n-1}]; n = arg.
            let n = arg as usize;
            let mut vals = Vec::with_capacity(n);
            for _ in 0..n {
                vals.push(vm.pop());
            }
            vals.reverse();
            let meta = vm.pop().to_str();
            let mut it = meta.split('\u{1f}');
            let class = it.next().unwrap_or("").to_string();
            let is_data = it.next() == Some("d");
            let data_len = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            register_widths(&class, it.next().unwrap_or(""));
            let fields: Vec<(String, Value)> = it.map(|s| s.to_string()).zip(vals).collect();
            let throwable = type_is_throwable(&class);
            let obj = alloc(HeapObj::Instance {
                class,
                is_data,
                fields,
                // No superclass, so every field is this class's own.
                data_from: 0,
                data_len,
            });
            if throwable {
                capture_stack_trace(vm, &obj);
            }
            vm.push(obj);
        }
        KT_TYPE_REG => {
            // Stack: [nameStr, supersCsvStr].
            let supers_csv = vm.pop().to_str();
            let name = vm.pop().to_str();
            let supers: Vec<String> = if supers_csv.is_empty() {
                Vec::new()
            } else {
                supers_csv.split(',').map(|s| s.to_string()).collect()
            };
            TYPES.with(|t| t.borrow_mut().insert(name, supers));
        }
        KT_EXTEND => {
            // Stack: [baseObj, metaStr, v0 .. v{n-1}]; n = arg (own fields).
            let n = arg as usize;
            let mut vals = Vec::with_capacity(n);
            for _ in 0..n {
                vals.push(vm.pop());
            }
            vals.reverse();
            let meta = vm.pop().to_str();
            let base = vm.pop();
            let mut it = meta.split('\u{1f}');
            let class = it.next().unwrap_or("").to_string();
            let is_data = it.next() == Some("d");
            let data_len = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            register_widths(&class, it.next().unwrap_or(""));
            // The base's fields come first, so a subclass's record reads
            // base-most first — the order the compiler's flattened property
            // table assumes.
            let mut fields = with_obj(&base, |o| match o {
                HeapObj::Instance { fields, .. } => fields.clone(),
                _ => Vec::new(),
            })
            .unwrap_or_default();
            let data_from = fields.len();
            fields.extend(it.map(|s| s.to_string()).zip(vals));
            vm.push(alloc(HeapObj::Instance {
                class,
                is_data,
                fields,
                data_from,
                data_len,
            }));
        }
        KT_CLASSOF => {
            let v = vm.pop();
            vm.push(Value::str(instance_tag(&v).unwrap_or_default()));
        }
        KT_TOSTRING_REG => {
            // Stack: [tagStr, subNameIdx].
            let idx = vm.pop().to_int() as u16;
            let tag = vm.pop().to_str();
            TOSTRING_SUBS.with(|t| t.borrow_mut().insert(tag, idx));
        }
        KT_ENUM_REG => {
            let tag = vm.pop().to_str();
            ENUM_CLASSES.with(|s| s.borrow_mut().insert(tag));
        }
        KT_EQUALS_REG => {
            // Stack: [tagStr, subNameIdx].
            let idx = vm.pop().to_int() as u16;
            let tag = vm.pop().to_str();
            EQUALS_SUBS.with(|t| t.borrow_mut().insert(tag, idx));
        }
        KT_HASH_REG => {
            // Stack: [tagStr, subNameIdx].
            let idx = vm.pop().to_int() as u16;
            let tag = vm.pop().to_str();
            HASHCODE_SUBS.with(|t| t.borrow_mut().insert(tag, idx));
        }
        KT_COMPARE_REG => {
            // Stack: [tagStr, subNameIdx].
            let idx = vm.pop().to_int() as u16;
            let tag = vm.pop().to_str();
            COMPARE_SUBS.with(|t| t.borrow_mut().insert(tag, idx));
        }
        KT_OPER_REG => {
            // Stack: [tagStr, nameStr, subNameIdx].
            let idx = vm.pop().to_int() as u16;
            let name = vm.pop().to_str();
            let tag = vm.pop().to_str();
            OPER_SUBS.with(|t| t.borrow_mut().insert((tag, name), idx));
        }
        KT_BUILDER => {
            // Stack: [] or [arg]; `arg` is the argument count.
            let init = (arg == 1).then(|| vm.pop());
            let b = new_builder(init);
            vm.push(b);
        }
        KT_GETFIELD => {
            // Stack: [obj, nameStr].
            let name = vm.pop().to_str();
            let obj = vm.pop();
            // The LAST field of the name: a subclass's `override val` is
            // appended after the base's field of the same name (the record is
            // base-most first), and the override is what every read means —
            // through the base's own methods too.
            let got = with_obj(&obj, |o| match o {
                HeapObj::Instance { fields, .. } => fields
                    .iter()
                    .rev()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| v.clone()),
                _ => None,
            })
            .flatten();
            match got {
                Some(v) if is_lateinit_unset(&v) => {
                    let key = format!("{}\0{name}", instance_tag(&obj).unwrap_or_default());
                    lateinit_read_fault(vm, &key, &name);
                    vm.push(Value::Undef);
                }
                Some(v) => vm.push(v),
                None => {
                    fault(vm, format!("unresolved reference: {name}"));
                    vm.push(Value::Undef);
                }
            }
        }
        KT_SETFIELD => {
            // `arg == 1`: the third operand is the field's POSITION in the
            // instance, not its name. A constructor writes the field of ITS OWN
            // class, and a subclass that redeclares a property (`override val`)
            // holds a second field of the same name that a lookup by name would
            // reach instead.
            if arg == 1 {
                let at = vm.pop().to_int() as usize;
                let value = vm.pop();
                let obj = vm.pop();
                let ok = with_obj_mut(&obj, |o| match o {
                    HeapObj::Instance { fields, .. } => match fields.get_mut(at) {
                        Some(slot) => {
                            slot.1 = value;
                            true
                        }
                        None => false,
                    },
                    _ => false,
                })
                .unwrap_or(false);
                if !ok {
                    fault(vm, format!("unresolved field slot {at}"));
                }
                return;
            }
            // Stack: [obj, value, nameStr].
            let name = vm.pop().to_str();
            let value = vm.pop();
            let obj = vm.pop();
            let ok = with_obj_mut(&obj, |o| match o {
                HeapObj::Instance { fields, .. } => {
                    // The most-derived field of the name, as the read above.
                    if let Some(slot) = fields.iter_mut().rev().find(|(n, _)| *n == name) {
                        slot.1 = value;
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            })
            .unwrap_or(false);
            if !ok {
                fault(vm, format!("unresolved reference: {name}"));
            }
        }
        KT_LIST => {
            let list = alloc(HeapObj::List(pop_n(vm, arg)));
            vm.push(list);
        }
        KT_LIST_RO => {
            let list = alloc(HeapObj::List(pop_n(vm, arg)));
            tag_list_impl(&list, ListImpl::Literal);
            vm.push(list);
        }
        KT_LIST_TAG => {
            let tag = vm.pop().to_str();
            let list = vm.pop();
            let which = match tag.as_str() {
                "builder" => ListImpl::Builder,
                "deque" => ListImpl::Deque,
                "linked" => ListImpl::Linked,
                "pq" => ListImpl::PriorityQueue,
                _ => ListImpl::Literal,
            };
            vm.push(tag_if_list(list, which));
        }
        KT_SET => {
            let n = arg as usize;
            let mut vals = Vec::with_capacity(n);
            for _ in 0..n {
                vals.push(vm.pop());
            }
            vals.reverse();
            let items = distinct(vm, &vals);
            vm.push(alloc(HeapObj::Set(items)));
        }
        KT_MAP => {
            // Stack: [pair0 .. pair{n-1}]; each a Pair handle.
            let n = arg as usize;
            let mut pairs = Vec::with_capacity(n);
            for _ in 0..n {
                pairs.push(vm.pop());
            }
            pairs.reverse();
            let mut entries: Vec<(Value, Value)> = Vec::with_capacity(n);
            for p in pairs {
                let kv = with_obj(&p, |o| match o {
                    HeapObj::Pair(a, b) => Some((a.clone(), b.clone())),
                    _ => None,
                })
                .flatten();
                if let Some((k, v)) = kv {
                    // Later duplicate keys overwrite (Kotlin `mapOf` semantics).
                    if let Some(slot) = entries.iter_mut().find(|(ek, _)| ek == &k) {
                        slot.1 = v;
                    } else {
                        entries.push((k, v));
                    }
                }
            }
            vm.push(alloc(HeapObj::Map(entries)));
        }
        // `a to b` / `Pair(a, b)` with `arg == 0`; `Triple(a, b, c)` with
        // `arg == 1`. One op because the two differ only in arity.
        KT_PAIR if arg == 1 => {
            let c = vm.pop();
            let b = vm.pop();
            let a = vm.pop();
            vm.push(alloc(HeapObj::Triple(a, b, c)));
        }
        KT_PAIR => {
            let b = vm.pop();
            let a = vm.pop();
            vm.push(alloc(HeapObj::Pair(a, b)));
        }
        KT_NEWLIST => {
            vm.push(alloc(HeapObj::List(Vec::new())));
        }
        KT_LISTPUSH => {
            let value = vm.pop();
            let list = vm.pop();
            with_obj_mut(&list, |o| {
                if let HeapObj::List(items) = o {
                    items.push(value);
                }
            });
        }
        KT_INDEX_GET => {
            let index = vm.pop();
            let recv = vm.pop();
            match index_get(vm, &recv, &index) {
                Ok(v) => vm.push(v),
                Err(e) => {
                    fault(vm, e);
                    vm.push(Value::Undef);
                }
            }
        }
        KT_INDEX_SET => {
            let value = vm.pop();
            let index = vm.pop();
            let recv = vm.pop();
            if let Err(e) = index_set(vm, &recv, &index, value) {
                fault(vm, e);
            }
        }
        KT_OBJEQ => {
            let b = vm.pop();
            let a = vm.pop();
            vm.push(Value::Bool(value_eq(&a, &b)));
        }
        KT_TO_STRING => {
            let v = vm.pop();
            // Deep, because the render walk below has no VM in hand: a
            // `HashMap` nested inside what is being printed can only be put in
            // bucket order from here.
            ensure_ordered_deep(vm, &v);
            // Checked, not bare: this is the coercion string interpolation and
            // `+` go through, so a cyclic structure reaches the render walk
            // here as readily as through `println`.
            if let Err(e) = comod_check_deep(&v, 0) {
                fault(vm, e);
            }
            refresh_sorted_view(vm, &v);
            RENDER_OVERFLOW.with(|f| f.set(false));
            let s = kotlin_string(&v);
            if RENDER_OVERFLOW.with(|f| f.replace(false)) {
                fault(vm, "java.lang.StackOverflowError");
            }
            vm.push(Value::str(s));
        }
        KT_IS => {
            // Stack: [value, typeName]; typeName on top. `arg == 1` when the
            // tested type was written `T?`.
            let ty = vm.pop().to_str();
            let v = vm.pop();
            // Null matches a nullable type and nothing else: `null is String?`
            // is true, `null is String` is false. `value_is_type` answers about
            // the class alone and cannot make that distinction.
            if matches!(v, Value::Undef) {
                vm.push(Value::Bool(arg == 1));
                return;
            }
            vm.push(Value::Bool(value_is_type(&v, &ty)));
        }
        KT_RANDOM => b_random(vm, arg),
        KT_LATEINIT if arg == 0 => vm.push(lateinit_unset()),
        // Register a `lateinit` getter frame: [key, class, method, line].
        // The first registration of a key wins, which is the most derived
        // declaration when the compiler emits them in resolution order.
        KT_LATEINIT if arg == 4 => {
            let line = vm.pop().to_int() as u32;
            let method = vm.pop().to_str();
            let class = vm.pop().to_str();
            let key = vm.pop().to_str();
            LATEINIT_GETTERS.with(|t| {
                t.borrow_mut()
                    .entry(key)
                    .or_insert((class, method, Some(line)));
            });
        }
        KT_LATEINIT if arg == 3 => {
            let v = vm.pop();
            vm.push(Value::Bool(!is_lateinit_unset(&v)));
        }
        KT_LATEINIT if arg == 2 => {
            let name = vm.pop().to_str();
            let v = vm.pop();
            if is_lateinit_unset(&v) {
                // A top-level property's name arrives `\0`-prefixed: its read
                // goes through the facade's getter. A local's has none.
                match name.strip_prefix('\0') {
                    Some(plain) => lateinit_read_fault(vm, &name, plain),
                    None => fault(vm, lateinit_fault(&name)),
                }
                vm.push(Value::Undef);
            } else {
                vm.push(v);
            }
        }
        KT_STR_ORDER => {
            let b = vm.pop().to_str();
            let a = vm.pop().to_str();
            let ord = utf16_cmp(&a, &b);
            vm.push(Value::Bool(match arg {
                0 => ord.is_lt(),
                1 => ord.is_gt(),
                2 => ord.is_le(),
                _ => ord.is_ge(),
            }));
        }
        KT_LATEINIT => {
            let name = vm.pop().to_str();
            let obj = vm.pop();
            let set = with_obj(&obj, |o| match o {
                HeapObj::Instance { fields, .. } => fields
                    .iter()
                    .rev()
                    .find(|(n, _)| *n == name)
                    .is_some_and(|(_, v)| !is_lateinit_unset(v)),
                _ => false,
            })
            .unwrap_or(false);
            vm.push(Value::Bool(set));
        }
        KT_LAZY_NEW => {
            let thunk = vm.pop();
            vm.push(alloc(HeapObj::Lazy { thunk, value: None }));
        }
        KT_AS => {
            let ty = vm.pop().to_str();
            let v = vm.pop();
            // Null is decided by the target's NULLABILITY, not by its class:
            // `null as T?` is null, `null as? T` is null, and `null as T`
            // throws — and it throws a NullPointerException, not the
            // ClassCastException a wrong class gets.
            if matches!(v, Value::Undef) {
                let safe = arg & 1 == 1;
                let nullable = arg & 2 == 2;
                if safe || nullable {
                    vm.push(Value::Undef);
                } else {
                    fault(vm, format!("java.lang.NullPointerException: null cannot be cast to non-null type {ty}"));
                    vm.push(Value::Undef);
                }
                return;
            }
            let matched = value_is_type(&v, &ty);
            if matched {
                vm.push(v);
            } else if arg & 1 == 1 {
                vm.push(Value::Undef);
            } else {
                // Kotlin's own `TypeIntrinsics` check, spelled its own way.
                let msg = if ty == "MutableList" && is_ro_reversed(&v) {
                    "java.lang.ClassCastException: kotlin.collections.ReversedListReadOnly cannot be cast to kotlin.collections.MutableList".to_string()
                } else if ty == "MutableList" && ro_list(&v) == Some(RoList::Empty) {
                    "java.lang.ClassCastException: kotlin.collections.EmptyList cannot be cast to kotlin.collections.MutableList".to_string()
                } else if matches!(ty.as_str(), "MutableSet" | "MutableMap") && is_empty_literal(&v)
                {
                    let (from, to) = if ty == "MutableSet" {
                        ("EmptySet", "MutableSet")
                    } else {
                        ("EmptyMap", "MutableMap")
                    };
                    format!("java.lang.ClassCastException: kotlin.collections.{from} cannot be cast to kotlin.collections.{to}")
                } else {
                    cast_failure(&v, &ty)
                };
                fault(vm, msg);
                vm.push(Value::Undef);
            }
        }
        KT_CHR_STRING => {
            let v = vm.pop();
            // A `Char?` holding null renders as `null`, not as code point 0.
            if matches!(v, Value::Undef) {
                vm.push(Value::str("null"));
                return;
            }
            vm.push(Value::str(char_string(num_of(&v))));
        }
        KT_ISNULL => {
            let v = vm.pop();
            vm.push(Value::Bool(matches!(v, Value::Undef)));
        }
        KT_IDENTITY => {
            let b = vm.pop();
            let a = vm.pop();
            vm.push(Value::Bool(match (&a, &b) {
                // Boxed floating values (see the compiler's `===` lowering):
                // one box holds one bit pattern, so `0.0` and `-0.0` are two
                // objects, and a `NaN` can be the same object as itself.
                (Value::Float(x), Value::Float(y)) if arg == 1 => x.to_bits() == y.to_bits(),
                _ => identical(&a, &b),
            }));
        }
        KT_NOTNULL => {
            let v = vm.pop();
            if matches!(v, Value::Undef) {
                fault(vm, "java.lang.NullPointerException");
                vm.push(Value::Undef);
            } else {
                vm.push(v);
            }
        }
        KT_RANGE => {
            let end = vm.pop();
            let start = vm.pop();
            let form = match arg {
                1 => RangeForm::Until,
                2 => RangeForm::DownTo,
                _ => RangeForm::Inclusive,
            };
            // `1.0..3.0` is a `ClosedFloatingPointRange`, not a progression:
            // the endpoints are kept whole rather than truncated into an
            // `IntRange` (which made `3.5 in 1.0..3.0` true). `until` and
            // `downTo` have no floating-point overload, so those are refused
            // the way `kotlinc` refuses them.
            if is_float(&start) || is_float(&end) {
                if form != RangeForm::Inclusive {
                    let op = if form == RangeForm::Until {
                        "until"
                    } else {
                        "downTo"
                    };
                    fault(vm, format!("unresolved reference: {op} on Double"));
                    vm.push(Value::Undef);
                    return;
                }
                vm.push(alloc(HeapObj::FloatRange { start, end }));
                return;
            }
            // `'a'..'z'` is a `CharRange`, whose elements and printed form are
            // characters; the endpoints ride as code units either way.
            let is_char = is_char(&start) || is_char(&end);
            // A `UByte`/`UShort` range is a `UIntRange`, as their `rangeTo` answers.
            let unsigned = unsigned_box(&start)
                .or(unsigned_box(&end))
                .map_or(0, |u| u.0.max(32));
            // A `Long` endpoint makes a `LongRange`: `Int.rangeTo(Long)` and
            // `Long.rangeTo(Int)` both answer one.
            let long = i64_box(&start).is_some() || i64_box(&end).is_some();
            let (first, end) = (num_of(&start), num_of(&end));
            let mut range = if unsigned > 0 && form == RangeForm::Until && end == 0 {
                // `x until 0u` is the type's `EMPTY`, which is `MAX..0`.
                match unsigned {
                    64 => RangeObj::new(i64::MAX, i64::MIN, RangeForm::Inclusive, false),
                    _ => RangeObj::new(i64::from(u32::MAX), 0, RangeForm::Inclusive, false),
                }
            } else if unsigned == 64 {
                // A `ULongRange` keeps its endpoints sign-flipped (see
                // `RangeObj::unsigned`), so signed order is unsigned order.
                RangeObj::new(first ^ i64::MIN, end ^ i64::MIN, form, false)
            } else {
                RangeObj::new(first, end, form, is_char)
            };
            range.unsigned = unsigned;
            range.long = long;
            vm.push(alloc(HeapObj::Range(range)));
        }
        KT_RANGE_STEP => {
            let n = vm.pop();
            let n = num_of(&n);
            let recv = vm.pop();
            let base = with_obj(&recv, |o| match o {
                HeapObj::Range(r) => Some(*r),
                _ => None,
            })
            .flatten();
            match base {
                // Kotlin rejects a non-positive step at runtime; the sign of the
                // progression comes from the receiver, not from the argument.
                _ if n <= 0 => {
                    fault(
                        vm,
                        format!(
                            "java.lang.IllegalArgumentException: Step must be positive, was: {n}."
                        ),
                    );
                    vm.push(Value::Undef);
                }
                Some(r) => vm.push(alloc(HeapObj::Range(RangeObj {
                    step: if r.step < 0 { -n } else { n },
                    progression: true,
                    ..r
                }))),
                None => {
                    fault(
                        vm,
                        format!("unresolved reference: step on {}", obj_label(&recv)),
                    );
                    vm.push(Value::Undef);
                }
            }
        }
        KT_IN => {
            let container = vm.pop();
            let value = vm.pop();
            let has = contains_value(vm, &container, &value, false);
            vm.push(Value::Bool(has));
        }
        KT_ITER_SIZE => {
            let recv = vm.pop();
            // A lazy loop source has no length: the loop runs until
            // `KT_ITER_PULL` answers the end marker.
            if is_lazy_iter(&recv) {
                vm.push(Value::Int(i64::MAX));
                return;
            }
            // `for (k in aHashMap)` walks the stored sequence, so it is the
            // bucket order it has to walk. Taken once at the loop's head.
            ensure_ordered(vm, &recv);
            match iter_len(&recv) {
                Some(n) => vm.push(Value::Int(n)),
                None => {
                    fault(
                        vm,
                        format!("for-in over a non-iterable value ({})", obj_label(&recv)),
                    );
                    vm.push(Value::Int(0));
                }
            }
        }
        KT_OBJ_INIT_ENTER => {
            let name = vm.pop().to_str();
            let failed = FAILED_INIT.with(|f| f.borrow().get(&name).cloned());
            match failed {
                Some(cause) => {
                    let eiie = new_throwable(
                        "java.lang.ExceptionInInitializerError",
                        Some(&format!(
                            "Exception {} [in thread \"main\"]",
                            throwable_str(&cause)
                        )),
                    );
                    let ncdfe = new_throwable(
                        "java.lang.NoClassDefFoundError",
                        Some(&format!(
                            "Could not initialize class {}",
                            init_class_name(&name)
                        )),
                    );
                    set_cause(&ncdfe, eiie);
                    raise(vm, ncdfe);
                    vm.push(Value::Bool(false));
                }
                None => {
                    INIT_DEPTH.with(|d| d.set(d.get() + 1));
                    vm.push(Value::Bool(true));
                }
            }
        }
        KT_OBJ_INIT_EXIT => {
            let name = vm.pop().to_str();
            INIT_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
            let pending = PENDING.with(|p| p.borrow().clone());
            if let Some(exc) =
                pending.filter(|e| !is_nlr_marker(e) && !throwable_matches(e, "Error"))
            {
                let eiie = new_throwable("java.lang.ExceptionInInitializerError", None);
                set_cause(&eiie, exc.clone());
                PENDING.with(|p| *p.borrow_mut() = Some(eiie));
                FAILED_INIT.with(|f| f.borrow_mut().insert(name, exc));
                vm.push(Value::Bool(true));
                return;
            }
            vm.push(Value::Bool(false));
        }
        KT_UNIT => vm.push(unit_value()),
        KT_UNSIGNED => {
            let ty = vm.pop().to_str();
            let v = vm.pop();
            let bits = unsigned_bits(&ty).unwrap_or(32);
            vm.push(to_unsigned(bits, &v).unwrap_or(Value::Undef));
        }
        KT_DEPTH_GUARD => depth_guard(vm),
        KT_MODCOUNT => {
            let v = vm.pop();
            vm.push(Value::Int(mod_count(&v) as i64));
        }
        KT_ITER_MORE => {
            let m0 = vm.pop().to_int() as u64;
            let n0 = vm.pop().to_int();
            let i = vm.pop().to_int();
            let recv = vm.pop();
            // A view is a resizable collection, answered without reading it.
            let resizable = view_len(&recv).is_some()
                || with_obj(&recv, |o| {
                    matches!(o, HeapObj::List(_) | HeapObj::Set(_) | HeapObj::Map(_))
                })
                .unwrap_or(false);
            let cur = if resizable {
                iter_len(&recv).unwrap_or(n0)
            } else {
                n0
            };
            let changed = cur != n0 || (resizable && mod_count(&recv) != m0);
            if !changed {
                vm.push(Value::Bool(i < n0));
            } else if i == cur {
                vm.push(Value::Bool(false));
            } else {
                fault(vm, "java.util.ConcurrentModificationException");
                vm.push(Value::Bool(false));
            }
        }
        KT_ITER_END => {
            let v = vm.pop();
            vm.push(Value::Bool(is_iter_end(&v)));
        }
        KT_ITER_GET => {
            let i = vm.pop().to_int();
            let recv = vm.pop();
            // A body that mutates the collection it is walking puts it out of
            // order again, so the check is per step and not only at the head.
            // It is a set lookup when nothing changed.
            ensure_ordered(vm, &recv);
            vm.push(iter_at(&recv, i));
        }
        KT_ARRAY => {
            // The builder's own descriptor sits above the elements; an empty
            // one means `arrayOf`, which has no primitive type to name.
            let desc = vm.pop().to_str();
            let n = arg as usize;
            let mut items = Vec::with_capacity(n);
            for _ in 0..n {
                items.push(vm.pop());
            }
            items.reverse();
            let desc = if desc.is_empty() {
                array_desc(&items)
            } else {
                desc
            };
            vm.push(alloc_array(HeapObj::Array { items, desc }));
        }
        KT_ARRAY_NEW => {
            let desc = vm.pop().to_str();
            let n = vm.pop().to_int();
            if n < 0 {
                fault(vm, negative_array_size(n));
                vm.push(Value::Undef);
            } else {
                // A primitive array is zero-filled: `0` for `[I`, `0.0` for `[D`,
                // `false` for `[Z`, `' '` for `[C` — matching JVM default
                // initialization. `[C`'s slot is a CHAR, not the integer 0, so
                // `CharArray(2)[0].code` resolves.
                let zero = array_zero(&desc);
                vm.push(alloc_array(HeapObj::Array {
                    items: vec![zero; n as usize],
                    desc,
                }));
            }
        }
        KT_MATH => {
            let name = vm.pop().to_str();
            let n = arg as usize;
            let mut args = Vec::with_capacity(n);
            for _ in 0..n {
                args.push(vm.pop());
            }
            args.reverse();
            match math_call(&name, &args) {
                Ok(v) => vm.push(v),
                Err(e) => {
                    fault(vm, e);
                    vm.push(Value::Undef);
                }
            }
        }
        KT_DDIV => {
            let b = vm.pop();
            let a = vm.pop();
            vm.push(match float32_div(&a, &b, false) {
                Some(v) => v,
                None => Value::Float(num_f64(&a) / num_f64(&b)),
            });
        }
        // Both operands narrowed BEFORE the operation and the result taken
        // straight out of the `f32` — see [`KT_F32_ARITH`] on why the
        // narrow-after form is a different answer. Division by zero needs no
        // special case: IEEE `f32` division yields the signed infinity and the
        // NaN Kotlin's `Float` division does, unlike the integral `/`.
        KT_F32_ARITH => {
            // `num_f64`, not `to_float`: an operand read out of a `FloatArray`
            // or a `List<Float>` is a BOXED float, whose handle is not a number.
            let b = num_f64(&vm.pop()) as f32;
            let a = num_f64(&vm.pop()) as f32;
            let r = match arg {
                f32_op::SUB => a - b,
                f32_op::MUL => a * b,
                f32_op::DIV => a / b,
                f32_op::REM => a % b,
                _ => a + b,
            };
            vm.push(Value::Float(r as f64));
        }
        KT_YIELD => {
            let v = vm.pop();
            YIELDED.with(|y| *y.borrow_mut() = Some(v));
            // The `Unit` the call evaluates to, which the statement's own `Pop`
            // takes when the block RESUMES.
            vm.push(Value::Undef);
            // And a sentinel above it, because `VM::run` pops one value on its
            // way out of the dispatch loop. Without it that pop would take the
            // `Unit` — and on the next park, whatever the block had underneath.
            vm.push(Value::Undef);
            vm.request_halt();
        }
        KT_SEQ_NEW => {
            let body = vm.pop();
            // `arg == 1` is `iterator { … }`: the same block, entered once and
            // driven by `hasNext`/`next` rather than by a pipeline.
            if arg == 1 {
                let coro = alloc(HeapObj::Coro {
                    body,
                    frames: Vec::new(),
                    stack: Vec::new(),
                    ip: 0,
                    state: CoroState::Fresh,
                });
                vm.push(alloc(HeapObj::CoroIter { coro, ahead: None }));
            } else {
                vm.push(alloc(HeapObj::Gen {
                    block: Some(body),
                    items: None,
                    seed: None,
                    step: Value::Undef,
                    stages: Vec::new(),
                }));
            }
        }
        KT_CLASS_REF => {
            let hint = vm.pop().to_str();
            let v = vm.pop();
            vm.push(class_ref(&v, &hint, arg & 1 == 1, arg & 2 == 2));
        }
        KT_OBSERVE => {
            let on = vm.pop();
            let value = vm.pop();
            vm.push(alloc(HeapObj::Observed {
                // `arg == 2` is `Delegates.notNull()`: no value until the first write.
                value: if arg == 2 { lateinit_unset() } else { value },
                on,
                vetoable: arg == 1,
            }));
        }
        KT_REIFY if arg == 1 => {
            REIFIED.with(|r| {
                r.borrow_mut().pop();
            });
        }
        KT_REIFY => {
            let ty = vm.pop().to_str();
            REIFIED.with(|r| r.borrow_mut().push(ty));
        }
        KT_REIFIED => {
            // The empty string when nothing is bound, which is what every
            // consumer already reads as "no static type was supplied" — a
            // `reified` body is only reachable through a call that binds one,
            // so this is a floor and not a case a program produces.
            let ty = REIFIED.with(|r| r.borrow().last().cloned().unwrap_or_default());
            vm.push(Value::str(ty));
        }
        KT_BOX_NARROW => {
            let v = vm.pop();
            vm.push(match v {
                Value::Int(n) => box_narrow(arg, n),
                other => other,
            });
        }
        KT_BOX_I64 => {
            let v = vm.pop();
            vm.push(match v {
                Value::Int(n) => box_i64(n),
                other => other,
            });
        }
        KT_BOX_F32 => {
            let v = vm.pop();
            vm.push(match v {
                Value::Float(f) => box_f32(f),
                // An `Int` reaching a `Float` position is one Kotlin widened;
                // anything else is not a float at all and passes through.
                Value::Int(n) => box_f32(n as f64),
                other => other,
            });
        }
        KT_F32 => {
            let v = vm.pop();
            vm.push(Value::Float(num_f64(&v) as f32 as f64));
        }
        KT_F32_STR => {
            let v = vm.pop();
            vm.push(Value::str(format_float(num_f64(&v) as f32)));
        }
        KT_IDIV => {
            // A boxed `Byte`/`Short` operand divides as the `Int` it promotes to.
            let b = unbox_narrow_obj(vm.pop());
            let a = unbox_narrow_obj(vm.pop());
            // A boxed `Float` operand resolves before the integral test: it is
            // not an `Int`, and dividing it through `to_float` would read its
            // HANDLE. This is the `xs.map { it / 3.0f }` shape, where `it`
            // carries no static type and only the value knows it is 32-bit.
            if let Some(v) = float32_div(&a, &b, false) {
                vm.push(v);
            } else if i64_box(&a).is_some() || i64_box(&b).is_some() {
                // A boxed `Long` — a parameter, a field, a collection element —
                // divides as the native ops treat it (see [`num_hook`]); read
                // through `to_float` its HANDLE answered `0.0`.
                match num_hook(NumOp::Div, &a, &b) {
                    Ok(v) => vm.push(v),
                    Err(e) => {
                        fault(vm, &e);
                        vm.push(Value::Undef);
                    }
                }
            } else if is_int(&a) && is_int(&b) {
                let d = b.to_int();
                if d == 0 {
                    fault(vm, "java.lang.ArithmeticException: / by zero");
                    vm.push(Value::Undef);
                } else {
                    vm.push(Value::Int(a.to_int().wrapping_div(d)));
                }
            } else {
                vm.push(Value::Float(a.to_float() / b.to_float()));
            }
        }
        KT_IMOD => {
            // A boxed `Byte`/`Short` operand divides as the `Int` it promotes to.
            let b = unbox_narrow_obj(vm.pop());
            let a = unbox_narrow_obj(vm.pop());
            if let Some(v) = float32_mod(&a, &b) {
                vm.push(v);
            } else if i64_box(&a).is_some() || i64_box(&b).is_some() {
                match num_hook(NumOp::Mod, &a, &b) {
                    Ok(v) => vm.push(v),
                    Err(e) => {
                        fault(vm, &e);
                        vm.push(Value::Undef);
                    }
                }
            } else if is_int(&a) && is_int(&b) {
                let d = b.to_int();
                if d == 0 {
                    fault(vm, "java.lang.ArithmeticException: / by zero");
                    vm.push(Value::Undef);
                } else {
                    vm.push(Value::Int(a.to_int().wrapping_rem(d)));
                }
            } else {
                vm.push(Value::Float(a.to_float() % b.to_float()));
            }
        }
        KT_DBG_LINE => { /* marker: no-op on a normal run */ }
        _ => vm.push(Value::Undef),
    }
}

/// Register the Kotlin extension handler on a fresh VM (normal run). A
/// `KT_DBG_LINE` marker — present only in a `--dap` chunk — is a no-op here.
pub fn install(vm: &mut VM) {
    reset_heap();
    register_builtins(vm);
    vm.set_extension_handler(Box::new(handle_coercion));
}

/// Switch `vm` to fusevm's *strict* numeric policy, routing every arithmetic or
/// comparison op it cannot compute natively through `num_hook`.
///
/// This is what makes a real `Char` possible. A char is a `Value::Obj`, so
/// `'a' + 1` and `c < 'z'` — which lower to *native* `Op::Add`/`Op::NumLt` even
/// where the compiler cannot see a type, as with a lambda's `it` — would
/// otherwise be coerced to a number by fusevm's default awk-flavoured policy.
/// Under the strict policy they are handed back to Kotlin instead. The same
/// switch stops the JIT from compiling a block whose slots hold a non-number,
/// which is what keeps a char from reaching native code as a `0`.
///
/// It is installed unconditionally rather than only on a program that mentions a
/// char: a char can arrive from indexing or iterating *any* value that turns out
/// to be a `String`, so a syntactic test would have to be so broad it would
/// cover nearly every program anyway — and being wrong about it would be silent.
/// Int/Int arithmetic stays on fusevm's native fast path either way; only an
/// operand fusevm cannot compute on at all reaches `num_hook`.
pub fn install_numeric(vm: &mut VM) {
    vm.set_numeric_hook(std::sync::Arc::new(num_hook));
}

/// Register the lambda builtins (`Op::CallBuiltin` dispatch). Shared by the
/// normal and debug installs. These live in the VM's `builtin_table`, which
/// survives the re-entrant `vm.run()` a lambda invocation drives — see the
/// builtin-id doc comments above.
fn register_builtins(vm: &mut VM) {
    vm.register_builtin(KT_MAKE_CLOSURE, b_make_closure);
    vm.register_builtin(KT_CLOSURE_CALL, b_closure_call);
    vm.register_builtin(KT_COLL_HOF, b_coll_hof);
    vm.register_builtin(KT_SCOPE_FN, b_scope_fn);
    vm.register_builtin(KT_LAZY_GET, b_lazy_get);
    vm.register_builtin(KT_RUN_CATCHING, b_run_catching);
    vm.register_builtin(KT_RESULT_HOF, b_result_hof);
    vm.register_builtin(KT_ARRAY_INIT, b_array_init);
    vm.register_builtin(KT_PRINTLN, b_println);
    vm.register_builtin(KT_PRINT, b_print);
    vm.register_builtin(KT_SYSTEM, b_system);
    vm.register_builtin(KT_DISPLAY, b_display);
    vm.register_builtin(KT_JOIN, b_join);
    vm.register_builtin(KT_OBJEQ_VM, b_objeq);
    vm.register_builtin(KT_COMPARE_VM, b_compare);
    vm.register_builtin(KT_EXTREMUM_VM, b_extremum);
    vm.register_builtin(KT_METHOD_VM, b_method);
    vm.register_builtin(KT_SET_VM, b_set_new);
    vm.register_builtin(KT_IN_VM, b_in);
    vm.register_builtin(KT_INDEX_GET_VM, b_index_get);
    vm.register_builtin(KT_INDEX_SET_VM, b_index_set);
    vm.register_builtin(KT_MAP_VM, b_map_new);
    vm.register_builtin(KT_OPER_VM, b_operator);
    vm.register_builtin(KT_PRECOND, b_precond);
    vm.register_builtin(KT_COMPARATOR, b_comparator);
    vm.register_builtin(KT_GENSEQ, b_genseq);
    vm.register_builtin(KT_ITER_SRC, b_iter_src);
    vm.register_builtin(KT_ITER_SRC_LAZY, b_iter_src_lazy);
    vm.register_builtin(KT_ITER_PULL, b_iter_pull);
    vm.register_builtin(KT_DELEG_GET, b_deleg_get);
    vm.register_builtin(KT_DELEG_SET, b_deleg_set);
    vm.register_builtin(KT_EXC_NEW, b_exc_new);
    vm.register_builtin(KT_EXC_CAUSE_SET, b_exc_cause_set);
    vm.register_builtin(KT_EXC_THROW, b_exc_throw);
    vm.register_builtin(KT_EXC_PENDING, b_exc_pending);
    vm.register_builtin(KT_EXC_MATCH, b_exc_match);
    vm.register_builtin(KT_EXC_TAKE, b_exc_take);
    vm.register_builtin(KT_EXC_DEPTH, b_exc_depth);
    vm.register_builtin(KT_EXC_CUT, b_exc_cut);
    vm.register_builtin(KT_EXC_STASH, b_exc_stash);
    vm.register_builtin(KT_EXC_UNSTASH, b_exc_unstash);
    vm.register_builtin(KT_EXC_ABORT, b_exc_abort);
    vm.register_builtin(KT_NLR_RAISE, b_nlr_raise);
    vm.register_builtin(KT_NLR_MATCH, b_nlr_match);
    vm.register_builtin(KT_NLR_TAKE, b_nlr_take);
}

/// Register the debug extension handler on a fresh VM (`kotlin --dap`). Identical
/// to [`install`] for the value coercions, but a `KT_DBG_LINE` marker fires the
/// DAP line hook (breakpoint / step check) instead of being ignored.
pub fn install_debug(vm: &mut VM) {
    reset_heap();
    register_builtins(vm);
    install_numeric(vm);
    vm.set_extension_handler(Box::new(|vm, id, arg| {
        if id == KT_DBG_LINE {
            crate::dap::on_debug_line(vm);
        } else {
            handle_coercion(vm, id, arg);
        }
    }));
}

fn is_int(v: &Value) -> bool {
    matches!(v, Value::Int(_))
}

/// Whether a `maxOf`/`minOf` argument selects the numeric overloads: a number,
/// or the box a `Float`/`Long` travels in through an erased position.
fn is_numeric_arg(v: &Value) -> bool {
    matches!(v, Value::Int(_) | Value::Float(_))
        || f32_box(v).is_some()
        || i64_box(v).is_some()
        || narrow_box(v).is_some()
}

// ── Ranges, arrays, iteration, and kotlin.math ──────────────────────────────

/// `value in container` for every container kind `in` accepts: numeric
/// membership in a range, element membership in a `List` or array, key
/// membership in a `Map`, and substring containment in a `String`.
fn contains_value(vm: &mut VM, container: &Value, value: &Value, typed: bool) -> bool {
    if let Value::Str(s) = container {
        return s.contains(&kotlin_string(value));
    }
    if comparator_of(container).is_some() {
        return key_position(vm, container, value).is_some();
    }
    // A range answers without any element comparison. Everything else hands back
    // its elements so the search runs OUTSIDE the heap borrow: an `equals`
    // override allocates, and comparing under `with_obj`'s shared borrow would
    // panic the moment it did.
    enum Search {
        Range(bool),
        /// Elements, and whether membership is hash-gated (a `Set`/`Map` key).
        Elems(Vec<Value>, bool),
        No,
    }
    let search = with_obj(container, |o| match o {
        // `'x' in 'a'..'z'` compares code units, like every other range test.
        // Coercing an erased value to a number made `2.0` and `"2"` members of
        // `1..3`; see [`RangeObj::holds`] for which values each range lets in.
        HeapObj::Range(r) => Search::Range(r.holds(value, typed)),
        HeapObj::FloatRange { start, end } => {
            Search::Range(float_range_contains(num_f64(start), num_f64(end), value))
        }
        HeapObj::List(items) | HeapObj::Array { items, .. } => Search::Elems(items.clone(), false),
        HeapObj::Set(items) => Search::Elems(items.clone(), true),
        HeapObj::Map(entries) => {
            Search::Elems(entries.iter().map(|(k, _)| k.clone()).collect(), true)
        }
        _ => Search::No,
    })
    .unwrap_or(Search::No);
    match search {
        Search::Range(hit) => hit,
        Search::Elems(items, hashed) => items.iter().any(|v| member_eq(vm, v, value, hashed)),
        Search::No => false,
    }
}

/// One element comparison for a container search.
///
/// `hashed` picks the container's rule, which Kotlin does NOT share between the
/// two families: a `List` compares with `equals` alone, while a `Set` or a `Map`
/// key reaches `equals` only once the hash buckets agree. The difference is
/// observable exactly when a class overrides one of the pair without the other —
/// `listOf(e).contains(e2)` is `true` while `setOf(e, e2).size` is `2` for a
/// class that defines `equals` but leaves `hashCode` identity.
fn member_eq(vm: &mut VM, a: &Value, b: &Value, hashed: bool) -> bool {
    if hashed {
        hash_eq_vm(vm, a, b)
    } else {
        equal_vm(vm, a, b)
    }
}

/// Element count of an iterable, or `None` when the value cannot be iterated —
/// which the general `for (v in …)` lowering reports as a fault rather than
/// silently looping zero times.
fn iter_len(recv: &Value) -> Option<i64> {
    if let Some(n) = view_len(recv) {
        return Some(n);
    }
    // `for (c in "abc")` walks a String's UTF-16 code units — the same basis
    // `String.length` and `indexOf` use.
    if let Value::Str(s) = recv {
        return Some(s.encode_utf16().count() as i64);
    }
    with_obj(recv, |o| match o {
        HeapObj::List(items) | HeapObj::Set(items) | HeapObj::Array { items, .. } => {
            Some(items.len() as i64)
        }
        HeapObj::Range(r) => Some(r.count()),
        // `for (e in map)` walks the entries.
        HeapObj::Map(entries) => Some(entries.len() as i64),
        HeapObj::Builder { units, .. } => Some(units.len() as i64),
        _ => None,
    })
    .flatten()
}

/// The length of a view, read off its backing object rather than the view's
/// copy — so a loop over a view does not re-copy it at every step while the
/// backing is written (see [`refresh_view`]). `None` for a value that is not a
/// view.
fn view_len(v: &Value) -> Option<i64> {
    let Value::Obj(id) = v else { return None };
    if !VIEWS_LIVE.with(|l| l.get()) {
        return None;
    }
    if let Some((backing, from, to)) = sublist_of(v) {
        let n = iter_len(&backing)? as usize;
        return Some((to.min(n) - from.min(to.min(n))) as i64);
    }
    if let Some((map, _)) = map_view_of(v) {
        return iter_len(&map);
    }
    let backing = REVERSED_VIEWS.with(|t| t.borrow().get(id).cloned())?;
    iter_len(&backing)
}

/// Element `i` of a view, read off its backing object — see [`view_len`].
fn view_at(v: &Value, i: i64) -> Option<Value> {
    let n = view_len(v)?;
    if !(0..n).contains(&i) {
        return Some(Value::Undef);
    }
    if let Some((backing, from, _)) = sublist_of(v) {
        return Some(iter_at(&backing, from as i64 + i));
    }
    if let Some((map, kind)) = map_view_of(v) {
        let entry = with_obj(&map, |o| match o {
            HeapObj::Map(entries) => entries.get(i as usize).cloned(),
            _ => None,
        })
        .flatten()?;
        return Some(match kind {
            MapView::Keys => entry.0,
            MapView::Values => entry.1,
            MapView::Entries => alloc(HeapObj::Entry(entry.0, entry.1)),
        });
    }
    let Value::Obj(id) = v else { return None };
    let backing = REVERSED_VIEWS.with(|t| t.borrow().get(id).cloned())?;
    Some(iter_at(&backing, n - 1 - i))
}

/// Element `i` of an iterable. Only called with an `i` the loop already bounded
/// by [`iter_len`], so an out-of-range index can only mean the collection was
/// mutated mid-loop; that yields `null` rather than faulting.
fn iter_at(recv: &Value, i: i64) -> Value {
    if let Some(v) = view_at(recv, i) {
        return v;
    }
    // A String yields `Char`s.
    if let Value::Str(s) = recv {
        return usize::try_from(i)
            .ok()
            .and_then(|i| s.encode_utf16().nth(i))
            .map(|u| char_of(u as i64))
            .unwrap_or(Value::Undef);
    }
    // A `Map` yields one `Map.Entry` per step, carried as a `Pair`. The entry is
    // cloned out from under the shared borrow first: `alloc` takes the heap
    // mutably, so building the pair inside `with_obj` would re-borrow it.
    let entry = with_obj(recv, |o| match o {
        HeapObj::Map(entries) => usize::try_from(i)
            .ok()
            .and_then(|i| entries.get(i).cloned()),
        _ => None,
    })
    .flatten();
    if let Some((k, v)) = entry {
        return alloc(HeapObj::Entry(k, v));
    }
    if let Some(r) = range_obj(recv) {
        return r.value_at(i);
    }
    with_obj(recv, |o| match o {
        HeapObj::List(items) | HeapObj::Set(items) | HeapObj::Array { items, .. } => {
            usize::try_from(i).ok().and_then(|i| items.get(i).cloned())
        }
        HeapObj::Builder { units, .. } => usize::try_from(i)
            .ok()
            .and_then(|i| units.get(i))
            .map(|u| char_of(*u as i64)),
        _ => None,
    })
    .flatten()
    .unwrap_or(Value::Undef)
}

/// The JVM type descriptor an `arrayOf(...)` call would produce, inferred from
/// the elements. `arrayOf` builds a boxed `Array<T>`, so the descriptor names
/// the boxed class; a mixed or empty literal widens to `Object`. This exists
/// only to reproduce the printed form (`[Ljava.lang.Integer;@1b6d3586`).
fn array_desc(items: &[Value]) -> String {
    let elem = match items.first() {
        Some(v) if is_char(v) => "java.lang.Character",
        Some(Value::Int(_)) => "java.lang.Integer",
        Some(Value::Float(_)) => "java.lang.Double",
        Some(Value::Str(_)) => "java.lang.String",
        Some(Value::Bool(_)) => "java.lang.Boolean",
        _ => "java.lang.Object",
    };
    let uniform = items.iter().all(|v| {
        elem == "java.lang.Character" && is_char(v)
            || matches!(
                (v, elem),
                (Value::Int(_), "java.lang.Integer")
                    | (Value::Float(_), "java.lang.Double")
                    | (Value::Str(_), "java.lang.String")
                    | (Value::Bool(_), "java.lang.Boolean")
            )
    });
    if uniform {
        format!("[L{elem};")
    } else {
        "[Ljava.lang.Object;".to_string()
    }
}

/// The IEEE neighbour operations behind `nextUp`/`nextDown`/`nextTowards`/`ulp`,
/// ported from `java.lang.Math` at both widths. They step the bit pattern
/// directly: adjacent finite values of one sign have adjacent patterns, and
/// both zeros step to the smallest subnormal. (`f64::next_up` would do, but it
/// is newer than this crate's `rust-version`.)
macro_rules! ieee_neighbours {
    ($t:ty, $next_up:ident, $next_after:ident, $ulp:ident) => {
        /// `Math.nextUp`: NaN and `+∞` are their own successors.
        fn $next_up(x: $t) -> $t {
            if x.is_nan() || x == <$t>::INFINITY {
                x
            } else if x == 0.0 {
                <$t>::from_bits(1)
            } else if x > 0.0 {
                <$t>::from_bits(x.to_bits() + 1)
            } else {
                <$t>::from_bits(x.to_bits() - 1)
            }
        }

        /// `Math.nextAfter(start, direction)`: NaN if either is, and the
        /// DIRECTION when the two compare equal — so `0.0` towards `-0.0` is
        /// `-0.0`.
        fn $next_after(start: $t, direction: $t) -> $t {
            if start.is_nan() || direction.is_nan() {
                <$t>::NAN
            } else if start == direction {
                direction
            } else if direction > start {
                $next_up(start)
            } else {
                -$next_up(-start)
            }
        }

        /// `Math.ulp`: the gap from `|x|` to the next value up, with `MAX_VALUE`
        /// measured downwards since the gap above it is infinite.
        fn $ulp(x: $t) -> $t {
            let a = x.abs();
            if a.is_nan() || a.is_infinite() {
                a
            } else if a == <$t>::MAX {
                a - (-$next_up(-a))
            } else {
                $next_up(a) - a
            }
        }
    };
}
ieee_neighbours!(f64, next_up_f64, next_after_f64, ulp_f64);
ieee_neighbours!(f32, next_up_f32, next_after_f32, ulp_f32);

/// The `kotlin.math` / `java.lang.Math` functions the compiler routes here.
///
/// Overload selection is by runtime value kind, mirroring Kotlin's static
/// overload set: `abs`/`max`/`min` keep an `Int` result when every operand is
/// integral and widen to `Double` otherwise, while `sqrt`/`floor`/`ceil`/`round`
/// are `Double`-only.
///
/// `round` and `Math.round` deliberately differ, because they do in Kotlin:
/// `kotlin.math.round` is IEEE round-half-to-even and returns a `Double`
/// (`round(2.5) == 2.0`), whereas `java.lang.Math.round` is round-half-up and
/// returns a `Long` (`Math.round(2.5) == 3`).
fn math_call(name: &str, args: &[Value]) -> Result<Value, String> {
    // A `Long` read out of a collection is boxed; the math below reads plain numbers.
    let unboxed: Vec<Value> = args
        .iter()
        .map(|v| i64_box(v).map_or_else(|| unbox_narrow(v), Value::Int))
        .collect();
    let args = unboxed.as_slice();
    let a = args.first().cloned().unwrap_or(Value::Int(0));
    match name {
        "abs" if is_int(&a) => Ok(Value::Int(a.to_int().wrapping_abs())),
        "abs" => Ok(Value::Float(a.to_float().abs())),
        // `kotlin.math.min`/`max` take two, but `minOf`/`maxOf` also have a
        // three-argument overload and a vararg one, so every argument counts —
        // `maxOf(1, 2, 3)` is 3, not the two-argument answer 2.
        "max" | "min" => {
            let want_max = name == "max";
            if args.iter().all(is_int) {
                let seed = a.to_int();
                Ok(Value::Int(args.iter().map(|v| v.to_int()).fold(
                    seed,
                    |acc, x| if (x > acc) == want_max { x } else { acc },
                )))
            } else {
                let seed = a.to_float();
                Ok(Value::Float(args.iter().map(|v| v.to_float()).fold(
                    seed,
                    |acc, x| {
                        if want_max {
                            java_fmax(acc, x)
                        } else {
                            java_fmin(acc, x)
                        }
                    },
                )))
            }
        }
        // `Math.floorDiv`/`Math.floorMod` and Kotlin's `Int.mod` — division that
        // rounds toward NEGATIVE INFINITY, unlike `/` and `%`, which truncate
        // toward zero. `-7 / 2` is -3 and `-7 % 2` is -1, where `floorDiv(-7, 2)`
        // is -4 and `floorMod(-7, 2)` is 1. The remainder's SIGN is the visible
        // difference: `%` follows the dividend, `mod`/`floorMod` the divisor.
        "floorDiv" | "floorMod" => {
            let b = args.get(1).cloned().unwrap_or(Value::Int(0));
            let (x, y) = (a.to_int(), b.to_int());
            if y == 0 {
                return Err("java.lang.ArithmeticException: / by zero".to_string());
            }
            // Wrapping, as the JVM's `long` division is: `Long.MIN_VALUE`
            // floor-divided by -1 is itself, not an overflow.
            let q = x.wrapping_div_euclid(y) - i64::from(x.wrapping_rem_euclid(y) != 0 && y < 0);
            Ok(Value::Int(if name == "floorDiv" {
                q
            } else {
                x.wrapping_sub(y.wrapping_mul(q))
            }))
        }
        // `kotlin.math.sign` — the SIGN as a `Double`, which keeps the sign of a
        // zero (`sign(-0.0)` is `-0.0`) and answers NaN for NaN. Rust's
        // `f64::signum` answers ±1.0 for ±0.0 and 1.0 for NaN, so it is not this.
        "sign" if !is_int(&a) => {
            let x = a.to_float();
            Ok(Value::Float(if x.is_nan() || x == 0.0 {
                x
            } else {
                x.signum()
            }))
        }
        // `Int.sign` / `Long.sign` — the same idea as an `Int`.
        "sign" => Ok(Value::Int(a.to_int().signum())),
        "sqrt" => Ok(Value::Float(a.to_float().sqrt())),
        // The logarithms and `exp` answer what `java.lang.Math` does on the
        // reference JVM, which is fdlibm's `StrictMath` bit for bit — Rust's
        // `f64::ln` differs in the last place on about one input in a hundred.
        // `log2` and `log(x, base)` are Kotlin's own quotients of two `ln`s.
        "ln" => Ok(Value::Float(crate::fdlibm::log(a.to_float()))),
        "log10" => Ok(Value::Float(crate::fdlibm::log10(a.to_float()))),
        "ln1p" => Ok(Value::Float(crate::fdlibm::log1p(a.to_float()))),
        "exp" => Ok(Value::Float(crate::fdlibm::exp(a.to_float()))),
        // The trigonometric, hyperbolic and power routines are fdlibm's too,
        // for the same reason — measured equal to the reference JVM's `Math`
        // on every sampled input. (`sin`/`cos` are not: see BUGS.md.)
        "expm1" => Ok(Value::Float(crate::fdlibm::expm1(a.to_float()))),
        "tan" => Ok(Value::Float(crate::fdlibm::tan(a.to_float()))),
        "asin" => Ok(Value::Float(crate::fdlibm::asin(a.to_float()))),
        "acos" => Ok(Value::Float(crate::fdlibm::acos(a.to_float()))),
        "atan" => Ok(Value::Float(crate::fdlibm::atan(a.to_float()))),
        "sinh" => Ok(Value::Float(crate::fdlibm::sinh(a.to_float()))),
        "cosh" => Ok(Value::Float(crate::fdlibm::cosh(a.to_float()))),
        "tanh" => Ok(Value::Float(crate::fdlibm::tanh(a.to_float()))),
        "cbrt" => Ok(Value::Float(crate::fdlibm::cbrt(a.to_float()))),
        "atan2" | "hypot" | "pow" => {
            let (x, y) = (a.to_float(), args.get(1).map_or(0.0, Value::to_float));
            Ok(Value::Float(match name {
                "atan2" => crate::fdlibm::atan2(x, y),
                "hypot" => crate::fdlibm::hypot(x, y),
                _ => crate::fdlibm::pow(x, y),
            }))
        }
        "log2" => Ok(Value::Float(
            crate::fdlibm::log(a.to_float()) / crate::fdlibm::log(2.0),
        )),
        // `kotlin.math.log(x, base)`; the one-argument form is `Math.log`.
        "log" => Ok(Value::Float(match args.get(1).map(Value::to_float) {
            Some(base) if base <= 0.0 || base == 1.0 => f64::NAN,
            Some(base) => crate::fdlibm::log(a.to_float()) / crate::fdlibm::log(base),
            None => crate::fdlibm::log(a.to_float()),
        })),
        "floor" => Ok(Value::Float(a.to_float().floor())),
        "ceil" => Ok(Value::Float(a.to_float().ceil())),
        "truncate" => Ok(Value::Float(a.to_float().trunc())),
        "round" => Ok(Value::Float(a.to_float().round_ties_even())),
        "jround" => Ok(Value::Int(java_math_round(a.to_float()))),
        _ => Err(format!("unresolved reference: {name}")),
    }
}

// ── First-class lambdas ─────────────────────────────────────────────────────

/// `KT_MAKE_CLOSURE`: pop the capture count, parameter count, and body name
/// index, then the captured upvalue values (deepest-first), and register the
/// closure. Returns its `Value::Obj` handle.
fn b_make_closure(vm: &mut VM, _argc: u8) -> Value {
    let ncap = vm.pop().to_int() as usize;
    let params = vm.pop().to_int() as u8;
    let name_idx = vm.pop().to_int() as u16;
    // The line a stack trace names for a frame of the body whose ops carry
    // none: the body's first line, which the compiler puts on the name
    // operand four ops back; failing that, the first line after the literal.
    let own = vm
        .ip
        .checked_sub(4)
        .and_then(|i| vm.chunk.lines.get(i).copied())
        .filter(|l| *l != 0);
    if let Some(line) = own.or_else(|| {
        vm.chunk
            .lines
            .iter()
            .skip(vm.ip)
            .take(64)
            .copied()
            .find(|l| *l != 0)
    }) {
        LAMBDA_LINES.with(|t| t.borrow_mut().insert(name_idx, line));
    }
    let mut captures = Vec::with_capacity(ncap);
    for _ in 0..ncap {
        captures.push(vm.pop());
    }
    captures.reverse();
    alloc(HeapObj::Closure {
        name_idx,
        params,
        captures,
    })
}

/// Read a copy of a closure handle's metadata, if `v` is a closure.
fn closure_meta(v: &Value) -> Option<(u16, u8, Vec<Value>)> {
    with_obj(v, |o| match o {
        HeapObj::Closure {
            name_idx,
            params,
            captures,
        } => Some((*name_idx, *params, captures.clone())),
        _ => None,
    })
    .flatten()
}

/// Invoke closure `clo` with `args`, running its body through the fusevm frame
/// ABI via a nested `vm.run()`. The body's prologue expects exactly the declared
/// parameter count followed by the captures, so missing args are padded with
/// `null` and extras dropped. See [`run_sub`] for the frame mechanics.
fn invoke_closure(vm: &mut VM, clo: &Value, args: &[Value]) -> Result<Value, String> {
    // Suppressed while unwinding: the lambda body's own unwind check already
    // returned out of it once, and a higher-order call site would otherwise keep
    // invoking it (with side effects) for every remaining element.
    if unwinding() {
        return Ok(Value::Undef);
    }
    let (name_idx, params, captures) =
        closure_meta(clo).ok_or_else(|| "kotlin: value is not a function".to_string())?;
    let entry = vm
        .chunk
        .find_sub(name_idx)
        .ok_or_else(|| "kotlin: lambda body not found".to_string())?;
    let want = params as usize;
    let stack_base = vm.stack.len();
    for i in 0..want {
        vm.stack.push(args.get(i).cloned().unwrap_or(Value::Undef));
    }
    for cap in &captures {
        vm.stack.push(cap.clone());
    }
    run_sub(vm, entry, stack_base)
}

/// Run a subroutine body already positioned on the value stack (its prologue
/// values pushed above `stack_base`) via a nested `vm.run()`. A call frame whose
/// `return_ip` is past the chunk end is pushed so the nested run halts exactly
/// when the body's `ReturnValue` pops that frame; the interpreter IP is saved and
/// restored so the paused enclosing dispatch loop resumes cleanly. This is the
/// re-entrant pattern the mature fusevm frontends (groovyrs/scalars) use to give
/// closures their own frame without any VM change.
fn run_sub(vm: &mut VM, entry: usize, stack_base: usize) -> Result<Value, String> {
    // GUARD FIRST, before the frame is pushed. Every re-entrant `vm.run()` in
    // this file funnels through here, so this one check covers recursion
    // through a lambda, through a `toString`/`equals`/`hashCode` override, and
    // through a property delegate alike.
    let depth = NESTED_DEPTH.with(|d| d.get());
    if depth >= NESTED_RUN_LIMIT {
        // Kotlin's answer, and a catchable one. Reaching the Rust stack's own
        // end instead is `SIGABRT` — `fatal runtime error: stack overflow` —
        // which unwinds nothing and which no `catch` can ever see.
        fault(vm, "java.lang.StackOverflowError");
        return Ok(Value::Undef);
    }
    NESTED_DEPTH.with(|d| d.set(depth + 1));
    let out = run_sub_inner(vm, entry, stack_base);
    NESTED_DEPTH.with(|d| d.set(depth));
    out
}

/// How deep the re-entrant `vm.run()` nesting may go before
/// `java.lang.StackOverflowError` is raised.
///
/// This is a stack budget, not a taste. One level costs one Rust frame of the
/// whole interpreter dispatch loop, measured at roughly 100 KB in a `cargo
/// build` (dev, unoptimized) binary. Against
/// `runtime::INTERPRETER_STACK`'s 512 MiB that leaves room for some
/// thousands of levels; 2000 keeps a wide margin for the deepest frame the
/// dispatch loop can take and for anything the host itself recurses through
/// below this point (nested container rendering, `value_eq`).
///
/// Kotlin's own limit is a JVM stack, not a count, so no fixed number here can
/// match it exactly — a program that recurses 1900 deep succeeds on both, and
/// one that recurses forever raises `StackOverflowError` on both. What must NOT
/// differ is the KIND of failure, and before this guard existed it did.
pub const NESTED_RUN_LIMIT: usize = 2000;

thread_local! {
    /// A lambda's sub name index → the line its literal was evaluated on.
    static LAMBDA_LINES: RefCell<std::collections::HashMap<u16, u32>> =
        RefCell::new(std::collections::HashMap::new());
    /// `(frame index, caller ip)` for each frame [`run_sub`] pushed: that
    /// frame's `return_ip` is past the chunk, so where its caller stands —
    /// the line of the call a stack trace names — is only here.
    static RUN_SUB_IPS: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };
    /// Current re-entrant `vm.run()` nesting depth — see [`NESTED_RUN_LIMIT`].
    static NESTED_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`run_sub`] without the depth accounting.
fn run_sub_inner(vm: &mut VM, entry: usize, stack_base: usize) -> Result<Value, String> {
    let return_ip = vm.chunk.ops.len();
    vm.frames.push(Frame {
        return_ip,
        stack_base,
        slots: Vec::new(),
        // Same identity `Op::Call` records: this frame enters the subroutine
        // at `entry`, so `Chunk::sub_slot_names` is reachable from it.
        entry_ip: Some(entry),
    });
    let saved_ip = vm.ip;
    let frame = vm.frames.len() - 1;
    RUN_SUB_IPS.with(|s| s.borrow_mut().push((frame, saved_ip)));
    vm.ip = entry;
    let result = vm.run();
    RUN_SUB_IPS.with(|s| s.borrow_mut().pop());
    vm.ip = saved_ip;
    match result {
        VMResult::Ok(v) => Ok(v),
        // A `request_halt` from a fault inside the body (e.g. `/ by zero`) ends
        // the nested run as `Halted`; the parked `KT_ERROR` propagates via the
        // still-set halt flag, which stops the enclosing run too.
        VMResult::Halted => Ok(vm.stack.pop().unwrap_or(Value::Undef)),
        VMResult::Error(e) => Err(e),
    }
}

/// The distinct elements of `vals`, keeping the first occurrence of a repeat —
/// the element order a Kotlin `LinkedHashSet` iterates in. Membership uses
/// [`value_eq`] (structural), so two equal `data class` instances collapse.
fn distinct(vm: &mut VM, vals: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(vals.len());
    for v in vals {
        // Hash-gated: `distinct()` and `setOf` both build a `LinkedHashSet`, so
        // a class that overrides `equals` without `hashCode` keeps its
        // duplicates here exactly as it does on the JVM.
        if !out.iter().any(|x| hash_eq_vm(vm, x, v)) {
            out.push(v.clone());
        }
    }
    out
}

/// Run a registered no-argument-or-one-argument override body for `recv`.
///
/// `extra` is the `other` an `equals` takes; `None` is the `hashCode` shape.
/// The heap is never borrowed across the call — the body can allocate — and a
/// fault inside it surfaces as `None` so the caller can fall back rather than
/// answer from a half-run frame.
fn run_override(
    vm: &mut VM,
    subs: SubRegistry,
    recv: &Value,
    extra: Option<&Value>,
) -> Option<Value> {
    let tag = instance_tag(recv)?;
    let idx = subs.lookup(&tag)?;
    let entry = vm.chunk.find_sub(idx)?;
    let base = vm.stack.len();
    vm.stack.push(recv.clone());
    if let Some(other) = extra {
        vm.stack.push(other.clone());
    }
    run_sub(vm, entry, base).ok()
}

/// Call the zero-argument method `name` a user class registered for the
/// iterator protocol (see the compiler's member registry). `None` when the
/// value's class did not.
fn run_user_method(vm: &mut VM, recv: &Value, name: &str) -> Option<Result<Value, String>> {
    let tag = instance_tag(recv)?;
    let idx = OPER_SUBS.with(|t| t.borrow().get(&(tag, name.to_string())).copied())?;
    let entry = vm.chunk.find_sub(idx)?;
    let base = vm.stack.len();
    vm.stack.push(recv.clone());
    Some(run_sub(vm, entry, base))
}

/// The elements of a user object whose class implements `Iterable`, drained
/// through its own `iterator()` — and that iterator's `hasNext`/`next`, user
/// or built-in — for a collection member that reached it with no static type.
/// `None` for anything else.
fn drain_user_iterable(vm: &mut VM, recv: &Value) -> Option<Result<Vec<Value>, String>> {
    let tag = instance_tag(recv)?;
    if !type_is_a(&tag, "Iterable") && !type_is_a(&tag, "MutableIterable") {
        return None;
    }
    let it = match run_user_method(vm, recv, "iterator")? {
        Ok(it) => it,
        Err(e) => return Some(Err(e)),
    };
    let mut out = Vec::new();
    loop {
        let more = match run_user_method(vm, &it, "hasNext") {
            Some(r) => r,
            None => kt_method(vm, &it, "hasNext", &[]),
        };
        match more {
            Ok(v) if truthy(&v) => {}
            Ok(_) => return Some(Ok(out)),
            Err(e) => return Some(Err(e)),
        }
        if unwinding() {
            return Some(Ok(out));
        }
        let next = match run_user_method(vm, &it, "next") {
            Some(r) => r,
            None => kt_method(vm, &it, "next", &[]),
        };
        match next {
            Ok(v) => out.push(v),
            Err(e) => return Some(Err(e)),
        }
    }
}

/// Run the arithmetic operator `name` a user class declared, when `lhs` is an
/// instance of one (see [`KT_OPER_REG`]). `None` when it is not.
fn run_operator(vm: &mut VM, name: &str, lhs: &Value, rhs: &Value) -> Option<Value> {
    let tag = instance_tag(lhs)?;
    let idx = OPER_SUBS.with(|t| t.borrow().get(&(tag, name.to_string())).copied())?;
    let entry = vm.chunk.find_sub(idx)?;
    let base = vm.stack.len();
    vm.stack.push(lhs.clone());
    vm.stack.push(rhs.clone());
    run_sub(vm, entry, base).ok()
}

/// `a op b` for two non-heap values that reached the operator untyped: the
/// integral ops truncate and fault on zero as [`KT_IDIV`]/[`KT_IMOD`] do, a
/// floating side widens, and boxes, `Char`s and `String`s take the native
/// operators' own rules ([`num_hook`]). `None` for a heap receiver.
fn untyped_arith(name: &str, a: &Value, b: &Value) -> Option<Result<Value, String>> {
    let op = match name {
        "plus" => NumOp::Add,
        "minus" => NumOp::Sub,
        "times" => NumOp::Mul,
        "div" => NumOp::Div,
        "rem" => NumOp::Mod,
        _ => return None,
    };
    let scalar = |v: &Value| {
        matches!(v, Value::Int(_) | Value::Float(_) | Value::Str(_))
            || is_char(v)
            || f32_box(v).is_some()
            || narrow_box(v).is_some()
            || i64_box(v).is_some()
    };
    if !scalar(a) || !scalar(b) {
        return None;
    }
    Some(match (a, b) {
        (Value::Int(x), Value::Int(y)) => match op {
            NumOp::Add => Ok(Value::Int(x.wrapping_add(*y))),
            NumOp::Sub => Ok(Value::Int(x.wrapping_sub(*y))),
            NumOp::Mul => Ok(Value::Int(x.wrapping_mul(*y))),
            _ if *y == 0 => Err("java.lang.ArithmeticException: / by zero".to_string()),
            NumOp::Div => Ok(Value::Int(x.wrapping_div(*y))),
            _ => Ok(Value::Int(x.wrapping_rem(*y))),
        },
        (Value::Int(_) | Value::Float(_), Value::Int(_) | Value::Float(_)) => {
            let (x, y) = (a.to_float(), b.to_float());
            Ok(Value::Float(match op {
                NumOp::Add => x + y,
                NumOp::Sub => x - y,
                NumOp::Mul => x * y,
                NumOp::Div => x / y,
                _ => x % y,
            }))
        }
        _ => num_hook(op, a, b),
    })
}

/// Which registry [`run_override`] should consult.
#[derive(Clone, Copy)]
enum SubRegistry {
    Equals,
    HashCode,
    Compare,
}

impl SubRegistry {
    fn lookup(self, tag: &str) -> Option<u16> {
        match self {
            SubRegistry::Equals => EQUALS_SUBS.with(|t| t.borrow().get(tag).copied()),
            SubRegistry::HashCode => HASHCODE_SUBS.with(|t| t.borrow().get(tag).copied()),
            SubRegistry::Compare => COMPARE_SUBS.with(|t| t.borrow().get(tag).copied()),
        }
    }
}

/// Kotlin `==`, with a user `equals` in play.
///
/// `a == b` compiles to `a?.equals(b) ?: (b === null)` on the JVM, so dispatch
/// is on the LEFT operand's class. When that class declared an `equals`, its
/// body runs through a nested `vm.run()` — the same re-entrant pattern
/// `display_vm` uses for `toString` — and its answer is final. Otherwise the
/// structural walk recurses with `equal_vm` again, so an override still applies
/// to a list element, a `Pair` half or a `Map` value, and anything with no
/// overriding instance inside falls through to the VM-less [`value_eq`].
pub fn equal_vm(vm: &mut VM, a: &Value, b: &Value) -> bool {
    // A declared `equals` runs even when both sides are the SAME object.
    //
    // Kotlin's `==` lowers to `Intrinsics.areEqual(a, b)`, which is
    // `a == null ? b == null : a.equals(b)` — there is no `a === b` short-circuit
    // at the call site, and `java.util.ArrayList.indexOf` likewise calls
    // `equals` per element without one. Skipping the body for a self-comparison
    // is observable the moment `equals` has an effect: a counting `equals`
    // reports 1 call after `x == x` on the reference toolchain, and reported 0
    // here until this short-circuit was removed.
    if let Some(r) = run_override(vm, SubRegistry::Equals, a, Some(b)) {
        return truthy(&r);
    }
    // With no override the answer cannot depend on how many times it is asked,
    // so the identity of two equal handles settles it without a walk.
    if let (Value::Obj(ia), Value::Obj(ib)) = (a, b) {
        if ia == ib {
            return true;
        }
    }
    // No override on the left: recurse structurally, but only for the shapes
    // that can HOLD an instance. Clone the children out first — the nested run
    // an override needs will mutate the heap.
    enum Shape {
        Seq(Vec<Value>, bool),
        Map(Vec<(Value, Value)>),
        Couple(Value, Value),
        Triple(Value, Value, Value),
        Data(String, Vec<Value>),
        Plain,
    }
    fn shape_of(v: &Value) -> Shape {
        with_obj(v, |o| match o {
            HeapObj::List(items) => Shape::Seq(items.clone(), false),
            HeapObj::Set(items) => Shape::Seq(items.clone(), true),
            HeapObj::Map(entries) => Shape::Map(entries.clone()),
            HeapObj::Pair(x, y) | HeapObj::Entry(x, y) => Shape::Couple(x.clone(), y.clone()),
            HeapObj::Triple(x, y, z) => Shape::Triple(x.clone(), y.clone(), z.clone()),
            HeapObj::Instance {
                class,
                is_data: true,
                fields,
                data_from,
                data_len,
            } => Shape::Data(
                class.clone(),
                data_slice(fields, *data_from, *data_len)
                    .iter()
                    .map(|(_, v)| v.clone())
                    .collect(),
            ),
            _ => Shape::Plain,
        })
        .unwrap_or(Shape::Plain)
    }
    // A kind only ever equals its own kind, and `value_eq` already refuses every
    // cross-kind pairing; matching both sides keeps that true here.
    match (shape_of(a), shape_of(b)) {
        (Shape::Seq(xa, sa), Shape::Seq(xb, sb)) if sa == sb => {
            if xa.len() != xb.len() {
                return false;
            }
            if sa {
                // A `Set` compares order-insensitively — `AbstractSet.equals`
                // is `size` plus `containsAll`, so each probe goes through the
                // HASH-gated `contains`, not a bare `equals`. Two sets of a
                // class that declares `equals` without `hashCode` are therefore
                // NOT equal, even element for element.
                xa.iter().all(|x| xb.iter().any(|y| hash_eq_vm(vm, x, y)))
            } else {
                xa.iter().zip(&xb).all(|(x, y)| equal_vm(vm, x, y))
            }
        }
        (Shape::Map(ea), Shape::Map(eb)) => {
            // `AbstractMap.equals` looks each key up with `get` — hash-gated —
            // and compares the VALUE it finds with `equals`.
            ea.len() == eb.len()
                && ea.iter().all(|(k, v)| {
                    eb.iter()
                        .any(|(k2, v2)| hash_eq_vm(vm, k, k2) && equal_vm(vm, v, v2))
                })
        }
        (Shape::Couple(a1, a2), Shape::Couple(b1, b2)) => {
            // A `Pair` never equals an `Entry`, though both are a key/value
            // couple here, so the kinds are checked before the halves.
            kind_tag(a) == kind_tag(b) && equal_vm(vm, &a1, &b1) && equal_vm(vm, &a2, &b2)
        }
        (Shape::Triple(a1, a2, a3), Shape::Triple(b1, b2, b3)) => {
            equal_vm(vm, &a1, &b1) && equal_vm(vm, &a2, &b2) && equal_vm(vm, &a3, &b3)
        }
        (Shape::Data(ca, fa), Shape::Data(cb, fb)) => {
            ca == cb && fa.len() == fb.len() && fa.iter().zip(&fb).all(|(x, y)| equal_vm(vm, x, y))
        }
        _ => value_eq(a, b),
    }
}

/// A one-word discriminator for the heap kinds `equal_vm` folds together, so
/// two shapes that share a `Shape` arm but not a Kotlin type stay unequal.
fn kind_tag(v: &Value) -> &'static str {
    with_obj(v, |o| match o {
        HeapObj::Pair(..) => "Pair",
        HeapObj::Entry(..) => "Entry",
        _ => "",
    })
    .unwrap_or("")
}

/// Kotlin `hashCode()`, with a user `hashCode` in play — the [`value_hash`]
/// walk, re-entrant so an override answers for the instance itself AND for one
/// nested in a `List`/`Set`/`Map`/`Pair` whose fold reads its elements.
fn hash_vm(vm: &mut VM, v: &Value, long: bool) -> i32 {
    if let Some(r) = run_override(vm, SubRegistry::HashCode, v, None) {
        return r.to_int() as i32;
    }
    enum Shape {
        List(Vec<Value>),
        Set(Vec<Value>),
        Map(Vec<(Value, Value)>),
        Pair(Value, Value),
        Entry(Value, Value),
        Plain,
    }
    let shape = with_obj(v, |o| match o {
        HeapObj::List(items) => Shape::List(items.clone()),
        HeapObj::Set(items) => Shape::Set(items.clone()),
        HeapObj::Map(entries) => Shape::Map(entries.clone()),
        HeapObj::Pair(a, b) => Shape::Pair(a.clone(), b.clone()),
        HeapObj::Entry(k, val) => Shape::Entry(k.clone(), val.clone()),
        _ => Shape::Plain,
    })
    .unwrap_or(Shape::Plain);
    match shape {
        Shape::List(items) => items.iter().fold(1i32, |h, x| {
            h.wrapping_mul(31).wrapping_add(hash_vm(vm, x, false))
        }),
        Shape::Set(items) => items
            .iter()
            .fold(0i32, |h, x| h.wrapping_add(hash_vm(vm, x, false))),
        Shape::Map(entries) => entries.iter().fold(0i32, |h, (k, val)| {
            h.wrapping_add(hash_vm(vm, k, false) ^ hash_vm(vm, val, false))
        }),
        Shape::Pair(a, b) => hash_vm(vm, &a, false)
            .wrapping_mul(31)
            .wrapping_add(hash_vm(vm, &b, false)),
        Shape::Entry(k, val) => hash_vm(vm, &k, false) ^ hash_vm(vm, &val, false),
        Shape::Plain => value_hash(v, long),
    }
}

/// Membership for the HASH-based containers — `Set`, `Map` keys, `distinct`.
///
/// The JVM reaches `equals` only after the hash buckets agree, so a class that
/// overrides `equals` WITHOUT `hashCode` keeps its duplicates in a `HashSet`
/// even though the two compare equal. Modelling the gate rather than calling
/// `equals` directly is what reproduces that: an unoverridden `hashCode` on a
/// plain class is its identity, so two distinct instances never meet.
/// Unlike `==`, a hash container DOES short-circuit on identity:
/// `HashMap.getNode` tests `(k = e.key) == key || key.equals(k)`, so a lookup by
/// the very object already stored never runs the body.
fn hash_eq_vm(vm: &mut VM, a: &Value, b: &Value) -> bool {
    if let (Value::Obj(ia), Value::Obj(ib)) = (a, b) {
        if ia == ib {
            return true;
        }
    }
    hash_vm(vm, a, false) == hash_vm(vm, b, false) && equal_vm(vm, a, b)
}

/// The declared class tag of a value, when it is a class instance or an `object`
/// singleton; `None` for every other value kind.
fn instance_tag(v: &Value) -> Option<String> {
    with_obj(v, |o| match o {
        HeapObj::Instance { class, .. } => Some(class.clone()),
        _ => None,
    })
    .flatten()
}

/// How deep a display walk may nest before `java.lang.StackOverflowError`.
///
/// Rendering a container recurses in Rust, once per level, in BOTH the
/// VM-aware [`display_vm`] and the VM-less [`display_obj`]. A cyclic structure
/// the direct-self check below does not cover — `a` holds `b` and `b` holds `a`
/// — recurses forever, and hitting the Rust stack's end is `SIGABRT`, which no
/// `catch` can see. The JVM raises `StackOverflowError` there (measured on JDK
/// 21.0.12), and so does this.
///
/// Far below [`NESTED_RUN_LIMIT`] because a render frame is small and a
/// legitimately 512-deep printed structure does not occur.
const RENDER_DEPTH_LIMIT: usize = 512;

thread_local! {
    /// The heap ids of the containers currently being rendered, outermost
    /// first. The last entry is the IMMEDIATE parent, which is the only one
    /// `AbstractCollection.toString` compares against — see
    /// [`self_reference`].
    static RENDERING: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    /// Set when a display walk hit [`RENDER_DEPTH_LIMIT`]. Read and cleared by
    /// [`display_checked`], which is where a `vm` is in hand to raise with.
    static RENDER_OVERFLOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `AbstractCollection`/`AbstractMap`'s self-reference placeholder for `v` when
/// it is the container currently being rendered, else `None`.
///
/// The JVM's check is `if (e == this)` — reference identity against the
/// IMMEDIATE receiver, one level, no cycle detection of any kind. So
/// `xs.add(xs)` renders `[(this Collection)]` while `a.add(b); b.add(a)` still
/// overflows the stack. Both were measured on JDK 21.0.12; reproducing only the
/// first half is what makes the two cases differ here the way they differ
/// there. A `Map` words it `(this Map)`.
fn self_reference(v: &Value, in_map: bool) -> Option<&'static str> {
    let Value::Obj(id) = v else { return None };
    let parent = RENDERING.with(|r| r.borrow().last().copied());
    (parent == Some(*id)).then_some(if in_map {
        "(this Map)"
    } else {
        "(this Collection)"
    })
}

/// Run `body` with `v`'s heap id pushed as the container being rendered.
/// Answers `None` when [`RENDER_DEPTH_LIMIT`] is already reached, having
/// recorded the overflow for [`display_checked`].
fn rendering<T>(v: &Value, body: impl FnOnce() -> T) -> Option<T> {
    let Value::Obj(id) = v else {
        return Some(body());
    };
    let too_deep = RENDERING.with(|r| {
        let mut r = r.borrow_mut();
        if r.len() >= RENDER_DEPTH_LIMIT {
            return true;
        }
        r.push(*id);
        false
    });
    if too_deep {
        RENDER_OVERFLOW.with(|f| f.set(true));
        return None;
    }
    let out = body();
    RENDERING.with(|r| {
        r.borrow_mut().pop();
    });
    Some(out)
}

/// [`display_vm`], then raise `StackOverflowError` if the walk ran away.
///
/// The render functions answer a `String` and have nowhere to put a throwable,
/// so they park the fact in `RENDER_OVERFLOW` and this — the one render entry
/// point holding a `vm` — turns it into the exception.
fn display_checked(vm: &mut VM, v: &Value) -> String {
    refresh_sorted_view(vm, v);
    if let Err(e) = comod_check_deep(v, 0) {
        fault(vm, e);
        return String::new();
    }
    RENDER_OVERFLOW.with(|f| f.set(false));
    let s = display_vm(vm, v);
    if RENDER_OVERFLOW.with(|f| f.replace(false)) {
        fault(vm, "java.lang.StackOverflowError");
    }
    s
}

/// The Kotlin display form of `v`, honouring a user `toString()` override.
///
/// An instance whose class registered an override runs that body through a
/// nested `vm.run()`; a `List`/`Map`/`Pair` recurses so an override applies to
/// its elements too. Everything else falls back to the VM-less
/// [`kotlin_string`]. The heap borrow is always released before re-entering the
/// VM, because the override body can allocate.
fn display_vm(vm: &mut VM, v: &Value) -> String {
    if let Some(tag) = instance_tag(v) {
        let sub = TOSTRING_SUBS.with(|t| t.borrow().get(&tag).copied());
        if let Some(idx) = sub {
            if let Some(entry) = vm.chunk.find_sub(idx) {
                let base = vm.stack.len();
                vm.stack.push(v.clone());
                return match run_sub(vm, entry, base) {
                    Ok(r) => kotlin_string(&r),
                    Err(_) => kotlin_string(v),
                };
            }
        }
        return kotlin_string(v);
    }
    // Clone the children out before recursing: the nested run mutates the heap.
    enum Shape {
        List(Vec<Value>),
        Map(Vec<(Value, Value)>),
        Pair(Value, Value),
        Entry(Value, Value),
        Plain,
    }
    let shape = with_obj(v, |o| match o {
        HeapObj::List(items) | HeapObj::Set(items) => Shape::List(items.clone()),
        HeapObj::Map(entries) => Shape::Map(entries.clone()),
        HeapObj::Pair(a, b) => Shape::Pair(a.clone(), b.clone()),
        HeapObj::Entry(k, v) => Shape::Entry(k.clone(), v.clone()),
        _ => Shape::Plain,
    })
    .unwrap_or(Shape::Plain);
    if matches!(shape, Shape::Plain) {
        return kotlin_string(v);
    }
    // Every recursive arm runs inside `rendering`, so the element walk can see
    // its own container (the `(this Collection)` check) and so a runaway cycle
    // stops at `RENDER_DEPTH_LIMIT` instead of at the Rust stack's end.
    rendering(v, || match shape {
        Shape::List(items) => {
            let body: Vec<String> = items
                .iter()
                .map(|x| match self_reference(x, false) {
                    Some(s) => s.to_string(),
                    None => display_vm(vm, x),
                })
                .collect();
            format!("[{}]", body.join(", "))
        }
        Shape::Map(entries) => {
            let body: Vec<String> = entries
                .iter()
                .map(|(k, val)| {
                    let ks = match self_reference(k, true) {
                        Some(s) => s.to_string(),
                        None => display_vm(vm, k),
                    };
                    let vs = match self_reference(val, true) {
                        Some(s) => s.to_string(),
                        None => display_vm(vm, val),
                    };
                    format!("{ks}={vs}")
                })
                .collect();
            format!("{{{}}}", body.join(", "))
        }
        Shape::Pair(a, b) => format!("({}, {})", display_vm(vm, &a), display_vm(vm, &b)),
        Shape::Entry(k, val) => format!("{}={}", display_vm(vm, &k), display_vm(vm, &val)),
        Shape::Plain => kotlin_string(v),
    })
    .unwrap_or_default()
}

/// `KT_DISPLAY` — see [`KT_DISPLAY`].
fn b_display(vm: &mut VM, _argc: u8) -> Value {
    let v = vm.pop();
    ensure_ordered_deep(vm, &v);
    Value::str(display_checked(vm, &v))
}

/// `KT_MAP_VM` — see [`KT_MAP_VM`]. Stack: `[pair0 .. pairN]`, each a `Pair`.
///
/// `mapOf` fills a `LinkedHashMap` by `put`, so a repeated key keeps its first
/// POSITION and takes the last VALUE. Which keys count as repeated is the
/// hash-gated container equality — not the raw handle comparison this used,
/// which collapsed only keys that were literally the same object and so left
/// `mapOf(D(1) to 1, D(1) to 2)` with two entries for every structural key
/// (a `data class`, a `List`, or a class with a declared `equals`).
fn b_map_new(vm: &mut VM, argc: u8) -> Value {
    let spec = CollSpec::pop(vm);
    let mut pairs = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        pairs.push(vm.pop());
    }
    pairs.reverse();
    let cmp = take_comparator(&spec, &mut pairs);
    // The copy form `HashMap(other)` takes ONE map and re-buckets its entries;
    // the builder form takes `k to v` pairs.
    let sources: Vec<(Value, Value)> = if spec.copy {
        pairs.first().and_then(as_couples).unwrap_or_default()
    } else {
        pairs
            .iter()
            .filter_map(|p| {
                with_obj(p, |o| match o {
                    HeapObj::Pair(a, b) => Some((a.clone(), b.clone())),
                    _ => None,
                })
                .flatten()
            })
            .collect()
    };
    let mut entries: Vec<(Value, Value)> = Vec::with_capacity(sources.len());
    for (k, v) in sources {
        match &cmp {
            // `TreeMap.put` under a comparator: an existing key the comparator
            // calls equal keeps its place and its own spelling, and takes the
            // new value.
            Some(c) => match entries.iter().position(|(e, _)| cmp_same(vm, c, &k, e)) {
                Some(i) => entries[i].1 = v,
                None => entries.push((k, v)),
            },
            None => map_upsert(vm, &mut entries, k, v),
        }
    }
    let n = entries.len();
    let m = alloc(HeapObj::Map(entries));
    record_comparator(&m, cmp);
    spec.apply(vm, &m, n);
    m
}

/// `KT_METHOD_VM` — see [`KT_METHOD_VM`]. Stack: `[recv, arg0 .. argN, name]`.
fn b_method(vm: &mut VM, argc: u8) -> Value {
    let name = vm.pop().to_str();
    let mut args = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        args.push(vm.pop());
    }
    args.reverse();
    let recv = vm.pop();
    match kt_method(vm, &recv, &name, &args) {
        Ok(v) => v,
        Err(e) => {
            fault(vm, e);
            Value::Undef
        }
    }
}

/// `KT_SET_VM` — see [`KT_SET_VM`]. Stack: `[v0 .. vN]`.
fn b_set_new(vm: &mut VM, argc: u8) -> Value {
    let spec = CollSpec::pop(vm);
    let mut vals = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        vals.push(vm.pop());
    }
    vals.reverse();
    let cmp = take_comparator(&spec, &mut vals);
    // `HashSet(other)` copies the argument's elements; `hashSetOf(a, b)` takes
    // the arguments themselves.
    if spec.copy {
        vals = vals.first().and_then(as_iterable).unwrap_or_default();
    }
    let items = match &cmp {
        // `TreeSet.add` under a comparator: the first of the elements it calls
        // equal stays, and the rest are not added.
        Some(c) => {
            let mut out: Vec<Value> = Vec::with_capacity(vals.len());
            for v in vals {
                if !out.iter().any(|e| cmp_same(vm, c, &v, e)) {
                    out.push(v);
                }
            }
            out
        }
        None => distinct(vm, &vals),
    };
    let n = items.len();
    let s = alloc(HeapObj::Set(items));
    record_comparator(&s, cmp);
    spec.apply(vm, &s, n);
    s
}

/// `KT_IN_VM` — see [`KT_IN_VM`]. Stack: `[value, container]`, or `[value,
/// container, typed]` with three arguments: `typed` is a `Bool` saying the
/// value's static type is `Int` or `Long`, which selects a range's numeric
/// `contains` overloads (see [`RangeObj::holds`]).
fn b_in(vm: &mut VM, argc: u8) -> Value {
    let typed = argc == 3 && truthy(&vm.pop());
    let container = vm.pop();
    let value = vm.pop();
    refresh_sorted_view(vm, &container);
    Value::Bool(contains_value(vm, &container, &value, typed))
}

/// `KT_INDEX_GET_VM` — see [`KT_INDEX_GET_VM`]. Stack: `[recv, index]`.
fn b_index_get(vm: &mut VM, _argc: u8) -> Value {
    let index = vm.pop();
    let recv = vm.pop();
    match index_get(vm, &recv, &index) {
        Ok(v) => v,
        Err(e) => {
            fault(vm, e);
            Value::Undef
        }
    }
}

/// `KT_INDEX_SET_VM` — see [`KT_INDEX_SET_VM`]. Stack: `[recv, index, value]`.
fn b_index_set(vm: &mut VM, _argc: u8) -> Value {
    let value = vm.pop();
    let index = vm.pop();
    let recv = vm.pop();
    if let Err(e) = index_set(vm, &recv, &index, value) {
        fault(vm, e);
    }
    Value::Undef
}

/// `KT_OPER_VM` — see [`KT_OPER_VM`]. Stack: `[lhs, rhs, nameStr]`.
fn b_operator(vm: &mut VM, _argc: u8) -> Value {
    let name = vm.pop().to_str();
    let rhs = vm.pop();
    let lhs = vm.pop();
    // `map + pair` / `set - x` copy the operands' SEQUENCES into the result, so
    // the result's iteration order is the operands'. Both are put in theirs
    // first; without it a `hashMapOf` left out of order by a put would hand its
    // insertion sequence to the new map.
    ensure_ordered(vm, &lhs);
    ensure_ordered(vm, &rhs);
    // A user class's own operator, reached with no static type on the left.
    if let Some(r) = run_operator(vm, &name, &lhs, &rhs) {
        return r;
    }
    // `String.plus(Any?)` concatenates the right operand's `toString()`,
    // whatever it is — `id("s") + listOf(2)` is `s[2]`.
    if let (Value::Str(s), "plus") = (&lhs, name.as_str()) {
        if !matches!(rhs, Value::Int(_) | Value::Float(_) | Value::Str(_)) {
            let shown = display_vm(vm, &rhs);
            return Value::str(format!("{s}{shown}"));
        }
    }
    // Numbers, `Char`s and `String`s reach here from the same untyped site
    // (`a + b` in a lambda over values of no tracked type); they keep the
    // arithmetic the native operators and `KT_IDIV`/`KT_IMOD` give them.
    if let Some(r) = untyped_arith(&name, &lhs, &rhs) {
        return match r {
            Ok(v) => v,
            Err(e) => {
                fault(vm, e);
                Value::Undef
            }
        };
    }
    match operator_apply(vm, &lhs, &name, &rhs) {
        Ok(v) => v,
        Err(e) => {
            fault(vm, e);
            Value::Undef
        }
    }
}

/// The source elements and key selector of a `Grouping` receiver.
fn grouping_parts(v: &Value) -> Option<(Vec<Value>, Value)> {
    with_obj(v, |o| match o {
        HeapObj::Grouping { items, key } => Some((items.clone(), key.clone())),
        _ => None,
    })
    .flatten()
}

/// The elements of `v` when it is a Kotlin `Iterable` — a `List`, a `Set`, a
/// range or an array; `None` for anything else.
///
/// A `String` is deliberately not one, unlike in [`sequence_items`]. Kotlin's
/// `CharSequence` does not implement `Iterable`, so `listOf("x") + "y"` picks
/// the `plus(element)` overload and appends the string whole — `[x, y]`, where
/// treating it as a sequence would have appended its characters.
fn as_iterable(v: &Value) -> Option<Vec<Value>> {
    if let Some(r) = range_obj(v) {
        return Some(r.to_vec());
    }
    with_obj(v, |o| match o {
        HeapObj::List(items) | HeapObj::Set(items) => Some(items.clone()),
        HeapObj::Array { items, .. } => Some(items.clone()),
        HeapObj::Range(r) => Some(r.to_vec()),
        _ => None,
    })
    .flatten()
}

/// The key/value couples of `v` when it is a `Map`, a `Pair` or a `Map.Entry` —
/// the operand shapes `Map.plus` accepts.
fn as_couples(v: &Value) -> Option<Vec<(Value, Value)>> {
    if let Some(entries) = with_obj(v, |o| match o {
        HeapObj::Map(entries) => Some(entries.clone()),
        HeapObj::Pair(k, val) | HeapObj::Entry(k, val) => Some(vec![(k.clone(), val.clone())]),
        _ => None,
    })
    .flatten()
    {
        return Some(entries);
    }
    // `map + listOf("a" to 1, "b" to 2)` — an iterable OF pairs.
    let items = as_iterable(v)?;
    let mut out = Vec::with_capacity(items.len());
    for it in &items {
        let couple = with_obj(it, |o| match o {
            HeapObj::Pair(k, val) | HeapObj::Entry(k, val) => Some((k.clone(), val.clone())),
            _ => None,
        })
        .flatten()?;
        out.push(couple);
    }
    Some(out)
}

/// Insert or overwrite `k` in `entries`, keeping a pre-existing key in place.
///
/// Kotlin's `Map.plus` is `LinkedHashMap(this).apply { putAll(other) }`, and
/// `put` on an existing key replaces the VALUE without moving the entry, so
/// `mapOf("a" to 1, "b" to 2) + ("a" to 9)` is `{a=9, b=2}` — not `{b=2, a=9}`.
fn map_upsert(vm: &mut VM, entries: &mut Vec<(Value, Value)>, k: Value, v: Value) {
    for slot in entries.iter_mut() {
        if hash_eq_vm(vm, &slot.0, &k) {
            slot.1 = v;
            return;
        }
    }
    entries.push((k, v));
}

/// Apply a Kotlin operator convention to a heap receiver — see [`KT_OPER_VM`].
///
/// `plus`/`minus` answer a NEW collection of the receiver's kind;
/// `plusAssign`/`minusAssign` mutate the receiver in place and answer `Undef`.
/// That split is Kotlin's, and it is observable through an alias: `var l =
/// listOf(1, 2); l += 3` rebinds `l` to a fresh list and leaves an alias at
/// `[1, 2]`, while `val m = mutableListOf(1, 2); m += 3` mutates the one object
/// an alias also sees.
///
/// Element removal follows the reference collections exactly: `minus(element)`
/// drops only the FIRST match (`listOf(1, 2, 2, 3) - 2` is `[1, 2, 3]`), while
/// `minus(elements)` drops every occurrence of every listed element.
fn operator_apply(vm: &mut VM, lhs: &Value, name: &str, rhs: &Value) -> Result<Value, String> {
    comod_check(lhs)?;
    let before = mod_len(lhs);
    let out = operator_apply_inner(vm, lhs, name, rhs);
    note_mod(lhs, name, before);
    out
}

fn operator_apply_inner(
    vm: &mut VM,
    lhs: &Value,
    name: &str,
    rhs: &Value,
) -> Result<Value, String> {
    // `BigInteger`'s operators are Kotlin extensions naming its members.
    // `i++`/`i--` on a `BigInteger` `var` arrive as `plus`/`minus` of `1`.
    if big_box(lhs).is_some() {
        let rhs = match rhs {
            Value::Int(n) if matches!(name, "plus" | "minus") => {
                alloc(HeapObj::Big((*n).into()))
            }
            other => other.clone(),
        };
        if let Some(r) = big_member(lhs, name, std::slice::from_ref(&rhs)) {
            return r;
        }
    }
    if let Some(a) = unsigned_box(lhs) {
        // `i++` / `i--` on an unsigned `var` arrive as `plus`/`minus` of the
        // `Int` 1 — the only `Int` operand an unsigned operator can be given,
        // since Kotlin rejects mixing them in source.
        let b = match rhs {
            Value::Int(n) if matches!(name, "plus" | "minus") => Some((a.0, *n as u64)),
            _ => unsigned_box(rhs),
        };
        if let Some(r) = b.and_then(|b| unsigned_binary(name, a, b)) {
            return r;
        }
    }
    // A lazy `Sequence`'s `plus`/`minus` are its members, which the method
    // spelling already reaches.
    if matches!(name, "plus" | "minus")
        && with_obj(lhs, |o| matches!(o, HeapObj::Gen { .. })).unwrap_or(false)
    {
        return kt_method(vm, lhs, name, std::slice::from_ref(rhs));
    }
    // Only `plus`/`minus` are conventions the built-in collections define.
    // `times`/`div`/`rem` are NOT, so `listOf(1) * 2` has to fail the way the
    // reference compiler fails it — matching a prefix instead would have made
    // every unlisted operator behave as `minus`, trading one silent wrong
    // answer for another.
    let (adding, assign) = match name {
        "plus" => (true, false),
        "minus" => (false, false),
        "plusAssign" => (true, true),
        "minusAssign" => (false, true),
        _ => {
            return Err(format!(
                "unresolved reference: {name} on {}",
                obj_label(lhs)
            ))
        }
    };
    // `xs += x` on a `MutableList` is `add`/`addAll`, `-=` is
    // `remove`/`removeAll`, so a read-only list behind it faults as those do.
    if assign {
        let many = as_iterable(rhs).is_some();
        let member = match (adding, many) {
            (true, false) => "add",
            (true, true) => "addAll",
            (false, false) => "remove",
            (false, true) => "removeAll",
        };
        if let Some(e) = ro_list_fault(vm, lhs, member, std::slice::from_ref(rhs)) {
            return Err(e.to_string());
        }
        let is_map = with_obj(lhs, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false);
        let coll_member = match (is_map, adding) {
            (true, true) => "putAll",
            (true, false) => "remove",
            (false, _) => member,
        };
        if let Some(e) = ro_coll_fault(vm, lhs, coll_member, std::slice::from_ref(rhs)) {
            return Err(e.to_string());
        }
    }

    // A `Map` receiver keys on entries rather than elements, so it resolves
    // first: `map + pair` upserts, `map - key` removes.
    if let Some(mut entries) = with_obj(lhs, |o| match o {
        HeapObj::Map(entries) => Some(entries.clone()),
        _ => None,
    })
    .flatten()
    {
        if adding {
            let add = as_couples(rhs).ok_or_else(|| {
                format!(
                    "unresolved reference: {name} on Map with {}",
                    obj_label(rhs)
                )
            })?;
            for (k, v) in add {
                map_upsert(vm, &mut entries, k, v);
            }
        } else {
            // `map - keys` takes a key or an iterable OF keys — never a map.
            let drop = as_iterable(rhs).unwrap_or_else(|| vec![rhs.clone()]);
            let mut kept: Vec<(Value, Value)> = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                let mut hit = false;
                for d in &drop {
                    if hash_eq_vm(vm, &k, d) {
                        hit = true;
                        break;
                    }
                }
                if !hit {
                    kept.push((k, v));
                }
            }
            entries = kept;
        }
        if assign {
            with_obj_mut(lhs, |o| {
                if let HeapObj::Map(slot) = o {
                    *slot = entries;
                }
            });
            // The whole entry vector was replaced, which can leave the length
            // unchanged while every position means something else.
            invalidate_key_index(lhs);
            mark_unordered(lhs);
            return Ok(Value::Undef);
        }
        return Ok(alloc(HeapObj::Map(entries)));
    }

    // A `List`/`Set`/range/array receiver. A range answers a `List`, which is
    // what `(1..3) + 4` evaluates to on the reference toolchain.
    let is_set = with_obj(lhs, |o| matches!(o, HeapObj::Set(_))).unwrap_or(false);
    let Some(items) = as_iterable(lhs) else {
        return Err(format!(
            "unresolved reference: {name} on {}",
            obj_label(lhs)
        ));
    };

    let mut out: Vec<Value> = Vec::with_capacity(items.len() + 1);
    match (adding, as_iterable(rhs)) {
        (true, Some(more)) => {
            out.extend(items);
            out.extend(more);
        }
        (true, None) => {
            out.extend(items);
            out.push(rhs.clone());
        }
        // `minus(elements)` — drop every occurrence of every listed element.
        (false, Some(drop)) => {
            for it in items {
                let mut hit = false;
                for d in &drop {
                    if elem_eq(vm, is_set, &it, d) {
                        hit = true;
                        break;
                    }
                }
                if !hit {
                    out.push(it);
                }
            }
        }
        // `minus(element)` — drop the first match only.
        (false, None) => {
            let mut dropped = false;
            for it in items {
                if !dropped && elem_eq(vm, is_set, &it, rhs) {
                    dropped = true;
                    continue;
                }
                out.push(it);
            }
        }
    }

    let result = if is_set {
        HeapObj::Set(distinct(vm, &out))
    } else {
        HeapObj::List(out)
    };
    if assign {
        with_obj_mut(lhs, |o| match (o, result) {
            (HeapObj::Set(slot), HeapObj::Set(v)) => *slot = v,
            (HeapObj::List(slot), HeapObj::List(v)) => *slot = v,
            (HeapObj::Array { items: slot, .. }, HeapObj::List(v)) => *slot = v,
            _ => {}
        });
        mark_unordered(lhs);
        return Ok(Value::Undef);
    }
    Ok(alloc(result))
}

/// The index of the first element of `items` equal to `want`, by `equals` —
/// `ArrayList.indexOf`, which is what `minusElement` removes at.
fn position_eq(vm: &mut VM, items: &[Value], want: &Value) -> Option<usize> {
    (0..items.len()).find(|&i| equal_vm(vm, &items[i], want))
}

/// Element equality for collection `minus`.
///
/// A `Set` is a `LinkedHashSet`, whose lookup is hash-gated — a class that
/// overrides `equals` without `hashCode` keeps its "duplicates" there. A `List`
/// is an `ArrayList`, whose `remove(Object)`/`indexOf` walk calls `equals`
/// directly with no hash gate, so the same class DOES match there. The two
/// disagree, so they cannot share one predicate.
fn elem_eq(vm: &mut VM, is_set: bool, a: &Value, b: &Value) -> bool {
    if is_set {
        hash_eq_vm(vm, a, b)
    } else {
        equal_vm(vm, a, b)
    }
}

/// `KT_OBJEQ_VM` — see [`KT_OBJEQ_VM`].
fn b_objeq(vm: &mut VM, _argc: u8) -> Value {
    let b = vm.pop();
    let a = vm.pop();
    Value::Bool(equal_vm(vm, &a, &b))
}

/// `KT_COMPARE_VM` — see [`KT_COMPARE_VM`].
fn b_compare(vm: &mut VM, _argc: u8) -> Value {
    let b = vm.pop();
    let a = vm.pop();
    Value::Int(compare_vm(vm, &a, &b) as i64)
}

/// `KT_EXTREMUM_VM` — see [`KT_EXTREMUM_VM`].
fn b_extremum(vm: &mut VM, argc: u8) -> Value {
    let want_max = vm.pop().to_int() != 0;
    let n = usize::from(argc).saturating_sub(1);
    let mut args: Vec<Value> = (0..n).map(|_| vm.pop()).collect();
    args.reverse();
    if args.iter().all(is_numeric_arg) {
        // Read through the boxes an erased `Float`/`Long` travels in, which
        // the numeric overloads would otherwise take for their handles.
        let plain: Vec<Value> = args
            .iter()
            .map(|v| match (i64_box(v), f32_box(v)) {
                (Some(i), _) => Value::Int(i),
                (_, Some(f)) => Value::Float(f64::from(f)),
                _ => unbox_narrow(v),
            })
            .collect();
        return math_call(if want_max { "max" } else { "min" }, &plain).unwrap_or(Value::Undef);
    }
    let wanted = if want_max {
        std::cmp::Ordering::Greater
    } else {
        std::cmp::Ordering::Less
    };
    let mut best = args.first().cloned().unwrap_or(Value::Undef);
    for v in args.iter().skip(1) {
        if compare_vm(vm, v, &best) == wanted {
            best = v.clone();
        }
    }
    best
}

/// `KT_JOIN` — see [`KT_JOIN`]. `argc` is 1 when a separator was supplied.
fn b_join(vm: &mut VM, argc: u8) -> Value {
    let sep = if argc >= 1 {
        kotlin_string(&vm.pop())
    } else {
        ", ".to_string()
    };
    let recv = vm.pop();
    ensure_ordered_deep(vm, &recv);
    // A LAZY sequence holds a pipeline rather than elements, so it has to be
    // PULLED here. [`sequence_items`] answers the empty vector for one, and
    // this op is reached instead of the ordinary member dispatch only in a
    // program that overrides `toString()` — so `asSequence().joinToString(…)`
    // answered the empty string in exactly those programs and the right one
    // everywhere else, which is why it took a whole-program fuzz probe to see.
    let items = if gen_parts(&recv).is_some() {
        match gen_pull(vm, &recv, None) {
            Ok(items) => items,
            Err(e) => {
                fault(vm, e);
                return Value::Undef;
            }
        }
    } else {
        sequence_items(&recv)
    };
    let body: Vec<String> = items.iter().map(|x| display_vm(vm, x)).collect();
    Value::str(body.join(&sep))
}

/// The elements of any iterable receiver — a `List`, an array, or a range.
/// The `windowed`/`chunked` walk: groups of `size`, advancing by `step`.
///
/// With `partial` set, a trailing group shorter than `size` is still emitted and
/// the walk runs until the start index passes the end — which is what makes
/// `chunked` (`step = size`, `partial = true`) and `windowed(size, step, true)`
/// one function. Without it, only full-length groups appear.
fn windows_of(items: &[Value], size: usize, step: usize, partial: bool) -> Vec<Value> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < items.len() {
        let end = (at + size).min(items.len());
        if end - at < size && !partial {
            break;
        }
        out.push(alloc(HeapObj::List(items[at..end].to_vec())));
        at += step;
    }
    out
}

/// The per-element renderer `joinToString(…) { … }` supplies. It can fail,
/// because the lambda it wraps runs Kotlin code that may raise.
type JoinTransform<'a> = dyn FnMut(&Value) -> Result<String, String> + 'a;

/// `joinToString(separator, prefix, postfix, limit, truncated)` over `items`,
/// reading the arguments from `args` starting at `at`.
///
/// A non-negative `limit` caps how many elements are rendered and appends
/// `truncated` (default `"..."`) in place of the rest. `transform` renders one
/// element when supplied; otherwise an element goes through the Kotlin
/// stringifier.
fn join_to_string(
    items: &[Value],
    args: &[Value],
    at: usize,
    mut transform: Option<&mut JoinTransform<'_>>,
) -> String {
    let text = |i: usize, dflt: &str| -> String {
        args.get(at + i)
            .filter(|v| !matches!(v, Value::Undef))
            .map(kotlin_string)
            .unwrap_or_else(|| dflt.to_string())
    };
    let sep = text(0, ", ");
    let prefix = text(1, "");
    let postfix = text(2, "");
    let limit = args.get(at + 3).map(|v| v.to_int()).unwrap_or(-1);
    let truncated = text(4, "...");

    let mut body: Vec<String> = Vec::new();
    for (i, v) in items.iter().enumerate() {
        if limit >= 0 && i as i64 >= limit {
            body.push(truncated);
            break;
        }
        body.push(match transform.as_mut() {
            Some(f) => match f(v) {
                Ok(s) => s,
                // A raise inside the transform is reported by the invoking
                // builtin; rendering stops with what it produced.
                Err(_) => break,
            },
            None => kotlin_string(v),
        });
    }
    format!("{prefix}{}{postfix}", body.join(&sep))
}

/// As [`sequence_items`], but a LAZY sequence is pulled rather than read as
/// empty.
///
/// [`sequence_items`] reads a materialized container, and a `Sequence` holds a
/// pipeline instead of elements, so it answers the empty vector for one. That
/// is silently wrong wherever the value came from user code rather than from a
/// literal — `listOf(1, 2).asSequence().flatMap { listOf(it).asSequence() }`
/// spliced nothing — and it only became reachable when `asSequence` started
/// answering a real lazy pipeline instead of a tagged copy of the list.
///
/// A pull can raise (a stage's lambda runs Kotlin code), which is why this
/// needs the VM and a `Result` where [`sequence_items`] needs neither. Callers
/// that hold a VM should prefer this one; the plain form remains correct for a
/// value that cannot be a sequence.
fn iterable_items(vm: &mut VM, v: &Value) -> Result<Vec<Value>, String> {
    if gen_parts(v).is_some() {
        return gen_pull(vm, v, None);
    }
    Ok(sequence_items(v))
}

fn sequence_items(v: &Value) -> Vec<Value> {
    // A `String` is a `CharSequence`, so it is a valid other-operand for the
    // members that take one (`"abc".zip("xy")`, `list.zip("xy")`).
    if let Value::Str(s) = v {
        return chars_of(s);
    }
    if let Some(r) = range_obj(v) {
        return r.to_vec();
    }
    with_obj(v, |o| match o {
        HeapObj::List(items) | HeapObj::Set(items) => items.clone(),
        HeapObj::Array { items, .. } => items.clone(),
        HeapObj::Range(r) => r.to_vec(),
        _ => Vec::new(),
    })
    .unwrap_or_default()
}

/// `KT_CLOSURE_CALL`: invoke a closure directly, `f(args)`. Stack (top-down):
/// `arg{n-1} .. arg0, closure`, with `argc` = `n`.
fn b_closure_call(vm: &mut VM, argc: u8) -> Value {
    let n = argc as usize;
    let mut args = Vec::with_capacity(n);
    for _ in 0..n {
        args.push(vm.pop());
    }
    args.reverse();
    let clo = vm.pop();
    match invoke_closure(vm, &clo, &args) {
        Ok(v) => v,
        Err(e) => {
            fault(vm, e);
            Value::Undef
        }
    }
}

/// `KT_COLL_HOF`: a higher-order collection method taking a lambda. Stack
/// (top-down): `nameStr, closure, extra{m-1} .. extra0, recv`, with `argc` = `m`
/// (the leading non-closure args, e.g. `fold`'s initial). Iterates `recv`,
/// invoking `closure` per element, and returns the method's result.
fn b_coll_hof(vm: &mut VM, argc: u8) -> Value {
    let name = vm.pop().to_str();
    let clo = vm.pop();
    let m = argc as usize;
    let mut extras = Vec::with_capacity(m);
    for _ in 0..m {
        extras.push(vm.pop());
    }
    extras.reverse();
    let recv = vm.pop();
    if let Err(e) = comod_check(&recv) {
        fault(vm, e);
        return Value::Undef;
    }
    refresh_sorted_view(vm, &recv);
    let before = mod_len(&recv);
    let out = b_coll_hof_inner(vm, &name, clo, extras, &recv);
    note_mod(&recv, &name, before);
    out
}

fn b_coll_hof_inner(
    vm: &mut VM,
    name: &str,
    clo: Value,
    mut extras: Vec<Value>,
    recv: &Value,
) -> Value {
    let name = name.to_string();
    let recv = recv.clone();
    // An `Iterable` user object with no static type: over its elements.
    let recv = match drain_user_iterable(vm, &recv) {
        Some(Ok(items)) => alloc(HeapObj::List(items)),
        Some(Err(e)) => {
            fault(vm, e);
            return Value::Undef;
        }
        None => recv,
    };
    // `Regex.find(input)` shares its name with the collection predicate, so a
    // call on a `Regex` (or a `String` member taking one) arrives here with its
    // last argument in the lambda's place. Put it back and dispatch as a member.
    if regex_of(&recv).is_some() || extras.first().and_then(regex_of).is_some() {
        extras.push(clo);
        return match regex_method(vm, &recv, &name, &extras) {
            Some(Ok(v)) => v,
            Some(Err(e)) => {
                fault(vm, e);
                Value::Undef
            }
            None => {
                fault(
                    vm,
                    format!("unresolved reference: {name} on {}", obj_label(&recv)),
                );
                Value::Undef
            }
        };
    }
    // `map`/`filter`/`forEach`/`fold` over a `HashSet` visit its elements in
    // ITS order, and the answer of a `fold` or a `joinToString` depends on it.
    ensure_ordered(vm, &recv);
    let from_sequence = is_sequence_view(&recv);
    match coll_hof(vm, &name, &recv, &extras, &clo, seq_kind_of(&recv)) {
        Ok(v) => {
            // The lambda-taking members dispatch here rather than through
            // `kt_method`, so the sequence tag has to be carried forward on
            // this path too — otherwise
            // `xs.asSequence().map { }.filter { }.first()` falls back to the
            // `List` wording after the first stage. Same rule, stated by the
            // same predicate.
            if from_sequence && sequence_preserving(&name) {
                tag_sequence(v.clone());
            }
            v
        }
        Err(e) => {
            fault(vm, e);
            Value::Undef
        }
    }
}

/// `KT_RUN_CATCHING` — see [`KT_RUN_CATCHING`].
fn b_run_catching(vm: &mut VM, _argc: u8) -> Value {
    let clo = vm.pop();
    // Already unwinding: `runCatching` is not reached at all in Kotlin either,
    // because the enclosing statement never runs.
    if unwinding() {
        return Value::Undef;
    }
    let out = invoke_closure(vm, &clo, &[]);
    // A non-local `return` out of the block leaves the enclosing function
    // past `runCatching`, which is inline in Kotlin and catches no jump.
    if nlr_pending() {
        return Value::Undef;
    }
    // A raise inside the block parked itself in the pending slot; taking it is
    // what makes `runCatching` a catch.
    if let Some(err) = PENDING.with(|p| p.borrow_mut().take()) {
        return alloc(HeapObj::Res {
            value: Value::Undef,
            err: Some(err),
        });
    }
    match out {
        Ok(v) => alloc(HeapObj::Res {
            value: v,
            err: None,
        }),
        Err(e) => {
            fault(vm, e);
            Value::Undef
        }
    }
}

/// The `(value, error)` of a `Result` receiver.
fn result_parts(v: &Value) -> Option<(Value, Option<Value>)> {
    with_obj(v, |o| match o {
        HeapObj::Res { value, err } => Some((value.clone(), err.clone())),
        _ => None,
    })
    .flatten()
}

/// The `(seed, step, stages)` of a lazy sequence, or `None` for anything else.
fn gen_parts(v: &Value) -> Option<GenParts> {
    with_obj(v, |o| match o {
        HeapObj::Gen {
            block,
            items,
            seed,
            step,
            stages,
        } => Some((
            block.clone(),
            items.clone(),
            seed.clone(),
            step.clone(),
            stages.clone(),
        )),
        _ => None,
    })
    .flatten()
}

/// What a lazy sequence is made of: its SOURCE — a `sequence { … }` block, a
/// list, or the seed/step pair, exactly one of which is present — and its
/// pipeline.
type GenParts = (
    Option<Value>,
    Option<Vec<Value>>,
    Option<Value>,
    Value,
    Vec<Stage>,
);

/// A new lazy sequence: `gen` with `stage` appended.
///
/// The stages are COPIED rather than shared, which matters because `DropWhile`
/// carries per-pull state — two pipelines built from one base must not see each
/// other's progress.
fn gen_with(vm: &mut VM, gen: &Value, stage: Stage) -> Result<Value, String> {
    let (block, items, seed, step, mut stages) =
        gen_parts(gen).ok_or_else(|| format!("unresolved reference on {}", obj_label(gen)))?;
    let _ = vm;
    stages.push(stage);
    let derived = alloc(HeapObj::Gen {
        block,
        items,
        seed,
        step,
        stages,
    });
    // A pipeline over a once-only source shares its token: traversing it
    // traverses the source.
    if let Some(token) = once_token(gen) {
        set_once_token(&derived, token);
    }
    Ok(derived)
}

/// Pull from a lazy sequence until `want` elements have come out, the generator
/// ends, a stage stops it, or [`GEN_PULL_CAP`] is reached.
///
/// `want == None` means "everything", which only terminates because the step
/// eventually answers `null` or a `take`/`takeWhile` stage is in the pipeline.
/// That is exactly the contract Kotlin gives: an unbounded pipeline with a
/// non-short-circuiting terminal does not finish.
fn gen_pull(vm: &mut VM, gen: &Value, want: Option<usize>) -> Result<Vec<Value>, String> {
    gen_drive(vm, gen, want, &mut |_, _| Ok(true))
}

/// A `…To(destination)` higher-order member: the base member's result (the
/// name without `To`), added to the destination element by element — or put
/// entry by entry for the map-building ones, and for `groupByTo` appended to
/// whatever list the destination already holds for the key, as Kotlin's
/// `getOrPut(key) { ArrayList() }.add(e)` does. Answers the destination.
fn hof_into(
    vm: &mut VM,
    name: &str,
    recv: &Value,
    extras: &[Value],
    clo: &Value,
    kind: SeqKind,
) -> Result<Value, String> {
    let base = name.strip_suffix("To").unwrap_or(name);
    let Some((dest, rest)) = extras.split_first() else {
        return Err(format!("{name}: a destination is required"));
    };
    let made = coll_hof(vm, base, recv, rest, clo, kind)?;
    let entries = with_obj(&made, |o| match o {
        HeapObj::Map(entries) => Some(entries.clone()),
        _ => None,
    })
    .flatten();
    match entries {
        Some(entries) if base == "groupBy" => {
            for (k, group) in entries {
                let held = kt_method(vm, dest, "get", std::slice::from_ref(&k))?;
                if matches!(held, Value::Undef) {
                    let fresh = alloc(HeapObj::List(list_snapshot(&group).unwrap_or_default()));
                    kt_method(vm, dest, "put", &[k, fresh])?;
                } else {
                    kt_method(vm, &held, "addAll", &[group])?;
                }
            }
        }
        Some(entries) => {
            for (k, v) in entries {
                kt_method(vm, dest, "put", &[k, v])?;
            }
        }
        None => {
            // A `CharSequence`'s `filterTo` takes an `Appendable` — a
            // `StringBuilder` — and appends.
            let add = if builder_len(dest).is_some() {
                "append"
            } else {
                "add"
            };
            let made = match &made {
                Value::Str(s) => s.encode_utf16().map(|u| char_of(u as i64)).collect(),
                _ => list_snapshot(&made).unwrap_or_default(),
            };
            for it in made {
                kt_method(vm, dest, add, &[it])?;
            }
        }
    }
    Ok(dest.clone())
}

/// Pull a lazy pipeline, handing every element that survives the stages to
/// `on` — which answers `false` to stop the traversal there. [`gen_pull`] is
/// this with a count budget and no early stop.
///
/// The point of the callback is that a SEARCH (`first { … }`, `any { … }`) has
/// to decide element by element without knowing the index in advance. Asking
/// for one more element each round instead restarts the pipeline from its seed
/// every time, so the step ran a quadratic number of times: `first { it > 3 }`
/// over `generateSequence(1) { it + 1 }` called the step ten times where the
/// reference toolchain calls it three.
fn gen_drive(
    vm: &mut VM,
    gen: &Value,
    want: Option<usize>,
    on: &mut dyn FnMut(&mut VM, &Value) -> Result<bool, String>,
) -> Result<Vec<Value>, String> {
    let mut cursor = GenCursor::open(gen, true)?;
    let mut out: Vec<Value> = Vec::new();
    while !want.is_some_and(|n| out.len() >= n) {
        let Some(v) = cursor.next(vm)? else { break };
        let more = on(vm, &v)?;
        out.push(v);
        if !more {
            break;
        }
    }
    Ok(out)
}

/// One traversal of a lazy pipeline ([`HeapObj::Gen`]), pulled one element at
/// a time: what [`gen_drive`] loops over, and what a `for` loop or a
/// hand-driven `iterator()` holds between pulls ([`HeapObj::GenIter`]), so a
/// `sequence { … }` block's side effects interleave with the consumer's.
///
/// The source is asked for an element only when the consumer wants one —
/// Kotlin's `generateSequence(1) { … }.take(1)` never runs the step, because
/// the seed alone satisfies the `take` and a spent `take` ends the traversal
/// without another pull.
#[derive(Clone)]
struct GenCursor {
    /// THIS traversal's coroutine, entered from the block afresh — see the
    /// `block` field on [`HeapObj::Gen`] for why it is not shared.
    coro: Option<Value>,
    items: Option<Vec<Value>>,
    seed: Option<Value>,
    step: Value,
    /// The stages, cloned per traversal: `take`/`drop` budgets and the
    /// `dropWhile` flag are per-pull state.
    stages: Vec<Stage>,
    /// Where a LIST source has got to.
    at: usize,
    /// Whether the source has produced its first element yet.
    started: bool,
    /// The element the source yielded last — the step's argument.
    prev: Option<Value>,
    /// Set once the source or a stage has ended the traversal.
    finished: bool,
    pulled: usize,
    /// Whether [`GEN_PULL_CAP`] applies. A terminal operation with no bound is
    /// an infinite loop and gets the diagnostic; a `for` loop or an iterator
    /// decides for itself when to stop, as on the JVM.
    capped: bool,
}

impl GenCursor {
    fn open(gen: &Value, capped: bool) -> Result<GenCursor, String> {
        // A `constrainOnce()` source — and the seedless `generateSequence`,
        // which is one — refuses a second traversal, through any pipeline
        // built on it.
        if let Some(token) = once_token(gen) {
            if !ONCE_CONSUMED.with(|c| c.borrow_mut().insert(token)) {
                return Err(
                    "java.lang.IllegalStateException: This sequence can be consumed only once."
                        .to_string(),
                );
            }
        }
        let (block, items, seed, step, stages) =
            gen_parts(gen).ok_or_else(|| format!("unresolved reference on {}", obj_label(gen)))?;
        let coro = block.map(|body| {
            alloc(HeapObj::Coro {
                body,
                frames: Vec::new(),
                stack: Vec::new(),
                ip: 0,
                state: CoroState::Fresh,
            })
        });
        Ok(GenCursor {
            coro,
            items,
            seed,
            step,
            stages,
            at: 0,
            started: false,
            prev: None,
            finished: false,
            pulled: 0,
            capped,
        })
    }

    /// The source's next element, before any stage: the seed (or the block's
    /// first yield, or the seedless function's first answer) first, then one
    /// step on from the previous element each time.
    fn pull_source(&mut self, vm: &mut VM) -> Result<Option<Value>, String> {
        if let Some(c) = &self.coro {
            return coro_next(vm, c);
        }
        if let Some(list) = &self.items {
            let v = list.get(self.at).cloned();
            self.at += 1;
            return Ok(v);
        }
        if !self.started {
            self.started = true;
            // The seedless `generateSequence { … }`: its first element is the
            // function's first answer, asked for here, lazily, like every later
            // one.
            if self.seed.as_ref().is_some_and(is_lateinit_unset) {
                return Ok(match invoke_closure(vm, &self.step, &[])? {
                    Value::Undef => None,
                    v => Some(v),
                });
            }
            return Ok(self.seed.clone());
        }
        let Some(p) = self.prev.clone() else {
            return Ok(None);
        };
        // A range's `asSequence()` keeps the RANGE as its step: the next
        // element is one step on, up to the range's last.
        let range = with_obj(&self.step, |o| match o {
            HeapObj::Range(r) => Some(*r),
            _ => None,
        })
        .flatten();
        let next = match range {
            Some(r) => {
                let cur = char_code(&p)
                    .or_else(|| i64_box(&p))
                    .unwrap_or_else(|| p.to_int());
                if cur == r.last() {
                    return Ok(None);
                }
                if r.is_char {
                    char_of(cur + r.step)
                } else if r.long {
                    box_i64(cur + r.step)
                } else {
                    Value::Int(cur + r.step)
                }
            }
            None => invoke_closure(vm, &self.step, std::slice::from_ref(&p))?,
        };
        Ok((!matches!(next, Value::Undef)).then_some(next))
    }

    /// The next element that survives every stage, or `None` once the
    /// traversal has ended.
    fn next(&mut self, vm: &mut VM) -> Result<Option<Value>, String> {
        'source: loop {
            if self.finished {
                return Ok(None);
            }
            let Some(cur) = self.pull_source(vm)? else {
                self.finished = true;
                return Ok(None);
            };
            self.prev = Some(cur.clone());
            self.pulled += 1;
            if self.capped && self.pulled > GEN_PULL_CAP {
                return Err(format!(
                    "java.lang.IllegalStateException: sequence produced more than {GEN_PULL_CAP} \
                     elements without a `take`, `takeWhile` or a step returning null"
                ));
            }
            // Whether a `take` budget ran out on THIS element. Nothing further
            // can pass that stage, so the traversal ends without asking the
            // source for another — the second half of why `take(1)` runs no
            // step.
            let mut spent = false;
            let mut v = cur;
            for i in 0..self.stages.len() {
                match self.stages[i].clone() {
                    Stage::Map(f) => v = invoke_closure(vm, &f, std::slice::from_ref(&v))?,
                    Stage::OnEach(f) => {
                        invoke_closure(vm, &f, std::slice::from_ref(&v))?;
                    }
                    Stage::Filter(f, keep) => {
                        if truthy(&invoke_closure(vm, &f, std::slice::from_ref(&v))?) != keep {
                            continue 'source;
                        }
                    }
                    Stage::TakeWhile(f) => {
                        if !truthy(&invoke_closure(vm, &f, std::slice::from_ref(&v))?) {
                            self.finished = true;
                            return Ok(None);
                        }
                    }
                    Stage::DropWhile(f, done) => {
                        if !done {
                            if truthy(&invoke_closure(vm, &f, std::slice::from_ref(&v))?) {
                                continue 'source;
                            }
                            self.stages[i] = Stage::DropWhile(f, true);
                        }
                    }
                    Stage::Take(n) => {
                        if n <= 0 {
                            self.finished = true;
                            return Ok(None);
                        }
                        self.stages[i] = Stage::Take(n - 1);
                        spent = spent || n == 1;
                    }
                    Stage::Drop(n) => {
                        if n > 0 {
                            self.stages[i] = Stage::Drop(n - 1);
                            continue 'source;
                        }
                    }
                    Stage::WithIndex(k) => {
                        v = indexed_value(k, v);
                        self.stages[i] = Stage::WithIndex(k + 1);
                    }
                }
            }
            if spent {
                self.finished = true;
            }
            return Ok(Some(v));
        }
    }
}

thread_local! {
    /// The `reified` type arguments of the calls currently on the stack,
    /// innermost last. See [`KT_REIFY`].
    static REIFIED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

thread_local! {
    /// The value the innermost `KT_YIELD` handed over, read by [`coro_next`]
    /// immediately after the `vm.run()` it parked. `None` means the block
    /// stopped for some other reason — it ran off its end, or it faulted.
    static YIELDED: RefCell<Option<Value>> = const { RefCell::new(None) };
}

/// Pull the next element out of a `sequence { … }` block, running it until its
/// next `yield` and then parking it again. `None` once the block has ended.
///
/// The context switch is the whole of it. On the way IN the block's parked
/// frames and operand-stack slice are appended to the VM's own, with every
/// frame's `stack_base` rebased onto wherever the consumer's stack happens to
/// end; on the way OUT they are split back off and rebased to zero. Both halves
/// are needed because the consumer keeps running on the same VM between two
/// pulls: leaving the block's frame on the VM would make the consumer's next
/// `GetSlot` read the block's locals.
fn coro_next(vm: &mut VM, handle: &Value) -> Result<Option<Value>, String> {
    let Some((body, frames, stack, ip, state)) = with_obj(handle, |o| match o {
        HeapObj::Coro {
            body,
            frames,
            stack,
            ip,
            state,
        } => Some((body.clone(), frames.clone(), stack.clone(), *ip, *state)),
        _ => None,
    })
    .flatten() else {
        return Ok(None);
    };
    if state == CoroState::Done {
        return Ok(None);
    }
    // The same budget every other re-entrant run is held to; a `sequence` block
    // that pulls from itself recurses exactly as a lambda that calls itself.
    let depth = NESTED_DEPTH.with(|d| d.get());
    if depth >= NESTED_RUN_LIMIT {
        fault(vm, "java.lang.StackOverflowError");
        return Ok(None);
    }

    let stack_base = vm.stack.len();
    let frame_base = vm.frames.len();
    let saved_ip = vm.ip;
    match state {
        CoroState::Fresh => {
            // Enter the block for the first time, with the closure prologue the
            // ordinary lambda call uses: its parameters, then the captures.
            // Every parameter is pushed even though nothing in the body reads
            // one: the prologue pops exactly the declared count, so a short
            // push takes the consumer's operand below for it.
            let Some((name_idx, params, captures)) = closure_meta(&body) else {
                return Err("kotlin: sequence block is not a function".to_string());
            };
            let Some(entry) = vm.chunk.find_sub(name_idx) else {
                return Err("kotlin: sequence block body not found".to_string());
            };
            for _ in 0..params {
                vm.stack.push(Value::Undef);
            }
            for cap in &captures {
                vm.stack.push(cap.clone());
            }
            vm.frames.push(Frame {
                return_ip: vm.chunk.ops.len(),
                stack_base,
                slots: Vec::new(),
                entry_ip: Some(entry),
            });
            vm.ip = entry;
        }
        _ => {
            vm.stack.extend(stack);
            for mut f in frames {
                f.stack_base += stack_base;
                vm.frames.push(f);
            }
            vm.ip = ip;
            // The park was a halt, and a halted VM runs no ops until it is
            // cleared — this is the resume half of the same protocol fusevm's
            // own scheduler uses for a goroutine.
            vm.clear_halt();
        }
    }

    YIELDED.with(|y| *y.borrow_mut() = None);
    NESTED_DEPTH.with(|d| d.set(depth + 1));
    let result = vm.run();
    NESTED_DEPTH.with(|d| d.set(depth));
    vm.ip = match YIELDED.with(|y| y.borrow().is_some()) {
        // Parked at a `yield`: lift the block's frames and stack off the VM,
        // rebase them to their own zero, and remember where to resume.
        true => {
            let resume_ip = vm.ip;
            let parked_frames: Vec<Frame> = vm
                .frames
                .split_off(frame_base)
                .into_iter()
                .map(|mut f| {
                    f.stack_base -= stack_base;
                    f
                })
                .collect();
            let parked_stack = vm.stack.split_off(stack_base);
            with_obj_mut(handle, |o| {
                if let HeapObj::Coro {
                    frames,
                    stack,
                    ip,
                    state,
                    ..
                } = o
                {
                    *frames = parked_frames;
                    *stack = parked_stack;
                    *ip = resume_ip;
                    *state = CoroState::Suspended;
                }
            });
            vm.clear_halt();
            saved_ip
        }
        // Ran off the end (or faulted): nothing to park, and nothing further to
        // answer. The frames the body left behind are dropped rather than
        // trusted, so a fault mid-block cannot leave one on the consumer's VM.
        false => {
            vm.frames.truncate(frame_base);
            vm.stack.truncate(stack_base);
            with_obj_mut(handle, |o| {
                if let HeapObj::Coro { state, .. } = o {
                    *state = CoroState::Done;
                }
            });
            saved_ip
        }
    };
    if let VMResult::Error(e) = result {
        return Err(e);
    }
    Ok(YIELDED.with(|y| y.borrow_mut().take()))
}

/// `KT_DELEG_GET` — see [`KT_DELEG_GET`].
fn b_deleg_get(vm: &mut VM, _argc: u8) -> Value {
    let property = vm.pop();
    let _this_ref = vm.pop();
    let d = vm.pop();
    let name = property_name(&property);
    let found = with_obj(&d, |o| match o {
        HeapObj::Observed { value, .. } => Some(Ok(value.clone())),
        // `Map.getValue(thisRef, property)`: the entry under the property's name.
        HeapObj::Map(entries) => Some(
            entries
                .iter()
                .find(|(k, _)| matches!(k, Value::Str(s) if **s == name))
                .map(|(_, v)| v.clone())
                .ok_or_else(|| {
                    format!("java.util.NoSuchElementException: Key {name} is missing in the map.")
                }),
        ),
        _ => None,
    })
    .flatten();
    match found {
        Some(Ok(v)) if is_lateinit_unset(&v) => {
            fault(
                vm,
                format!(
                    "java.lang.IllegalStateException: Property {name} should be initialized before get."
                ),
            );
            Value::Undef
        }
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            fault(vm, e);
            Value::Undef
        }
        None => Value::Undef,
    }
}

/// The name a `KProperty` instance carries.
fn property_name(property: &Value) -> String {
    with_obj(property, |o| match o {
        HeapObj::Instance { fields, .. } => fields
            .iter()
            .find(|(n, _)| n == "name")
            .map(|(_, v)| v.to_str()),
        _ => None,
    })
    .flatten()
    .unwrap_or_default()
}

/// `KT_DELEG_SET` — see [`KT_DELEG_GET`].
///
/// The handler takes `(property, old, new)`, and it runs BEFORE the store for
/// the vetoable form and after it for the observable one — which is what
/// Kotlin's own `ObservableProperty.beforeChange`/`afterChange` split is. The
/// property argument is the access's `KProperty`, as `ObservableProperty`
/// passes its own.
fn b_deleg_set(vm: &mut VM, _argc: u8) -> Value {
    let new = vm.pop();
    let property = vm.pop();
    let _this_ref = vm.pop();
    let d = vm.pop();
    // A `MutableMap` delegate stores under the property's name.
    let is_map = with_obj(&d, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false);
    if is_map {
        let key = Value::str(property_name(&property));
        with_obj_mut(&d, |o| {
            if let HeapObj::Map(entries) = o {
                match entries.iter_mut().find(|(k, _)| value_eq(k, &key)) {
                    Some(slot) => slot.1 = new,
                    None => entries.push((key, new)),
                }
            }
        });
        return Value::Undef;
    }
    let Some((old, on, vetoable)) = with_obj(&d, |o| match o {
        HeapObj::Observed {
            value,
            on,
            vetoable,
        } => Some((value.clone(), on.clone(), *vetoable)),
        _ => None,
    })
    .flatten() else {
        return Value::Undef;
    };
    let store = |vm: &mut VM, v: Value| {
        let _ = vm;
        with_obj_mut(&d, |o| {
            if let HeapObj::Observed { value, .. } = o {
                *value = v;
            }
        });
    };
    if vetoable {
        // The handler decides, and the store only happens if it agrees.
        let verdict = invoke_closure(vm, &on, &[property.clone(), old, new.clone()]);
        match verdict {
            Ok(v) if truthy(&v) => store(vm, new),
            Ok(_) => {}
            Err(e) => {
                fault(vm, e);
            }
        }
        return Value::Undef;
    }
    store(vm, new.clone());
    // `Delegates.notNull()` has no handler.
    if matches!(on, Value::Undef) {
        return Value::Undef;
    }
    if let Err(e) = invoke_closure(vm, &on, &[property, old, new]) {
        fault(vm, e);
    }
    Value::Undef
}

/// Advance an `iterator { … }` cursor ([`HeapObj::CoroIter`]): the element it
/// is on, or `None` once the block has run off its end. `take` consumes the
/// element (`next`); without it the element is parked in `ahead` (`hasNext`),
/// so asking twice runs the block once. `None` for a value that is not one.
fn coro_iter_step(vm: &mut VM, it: &Value, take: bool) -> Option<Result<Option<Value>, String>> {
    if let Some(step) = gen_iter_step(vm, it, take) {
        return Some(step);
    }
    let (coro, ahead) = with_obj(it, |o| match o {
        HeapObj::CoroIter { coro, ahead } => Some((coro.clone(), ahead.clone())),
        _ => None,
    })
    .flatten()?;
    let cur = match ahead {
        Some(v) => Some(v),
        None => match coro_next(vm, &coro) {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        },
    };
    let park = if take { None } else { cur.clone() };
    with_obj_mut(it, |o| {
        if let HeapObj::CoroIter { ahead, .. } = o {
            *ahead = park;
        }
    });
    Some(Ok(cur))
}

/// [`coro_iter_step`] for a [`HeapObj::GenIter`]: the cursor is lifted out of
/// the heap for the pull, because the pull runs the pipeline's lambdas.
fn gen_iter_step(vm: &mut VM, it: &Value, take: bool) -> Option<Result<Option<Value>, String>> {
    let (mut cursor, ahead) = with_obj_mut(it, |o| match o {
        HeapObj::GenIter { cursor, ahead } => Some((cursor.clone(), ahead.take())),
        _ => None,
    })
    .flatten()?;
    let cur = match ahead {
        Some(v) => Ok(Some(v)),
        None => cursor.next(vm),
    };
    let park = match (&cur, take) {
        (Ok(Some(v)), false) => Some(v.clone()),
        _ => None,
    };
    with_obj_mut(it, |o| {
        if let HeapObj::GenIter { cursor: c, ahead } = o {
            *c = cursor;
            *ahead = park;
        }
    });
    Some(cur)
}

/// A `for` loop's iterator over `v` when it is a lazy source: an `iterator {
/// … }` cursor as itself, a pipeline as a fresh [`HeapObj::GenIter`] over it.
/// `None` for every other value.
fn lazy_loop_iter(v: &Value) -> Option<Result<Value, String>> {
    if with_obj(v, |o| {
        matches!(o, HeapObj::CoroIter { .. } | HeapObj::GenIter { .. })
    })
    .unwrap_or(false)
    {
        return Some(Ok(v.clone()));
    }
    gen_parts(v)?;
    Some(GenCursor::open(v, false).map(|c| {
        alloc(HeapObj::GenIter {
            cursor: Box::new(c),
            ahead: None,
        })
    }))
}

fn is_lazy_iter(v: &Value) -> bool {
    // Answered without reading a view, which would re-copy it.
    if view_len(v).is_some() {
        return false;
    }
    with_obj(v, |o| {
        matches!(o, HeapObj::CoroIter { .. } | HeapObj::GenIter { .. })
    })
    .unwrap_or(false)
}

thread_local! {
    /// The value [`KT_ITER_PULL`] answers once a lazy loop source has run dry
    /// — see [`iter_end`].
    static ITER_END: RefCell<Option<Value>> = const { RefCell::new(None) };
}

/// The end-of-source marker a lazy `for` loop tests with [`KT_ITER_END`]: a
/// heap object of its own, so no element a program can produce is it.
fn iter_end() -> Value {
    ITER_END.with(|c| {
        let mut c = c.borrow_mut();
        let alive = c.as_ref().is_some_and(|v| with_obj(v, |_| ()).is_some());
        if !alive {
            *c = Some(alloc(HeapObj::List(Vec::new())));
        }
        c.clone().unwrap_or(Value::Undef)
    })
}

fn is_iter_end(v: &Value) -> bool {
    matches!(v, Value::Obj(_))
        && ITER_END.with(
            |c| matches!((c.borrow().as_ref(), v), (Some(Value::Obj(a)), Value::Obj(b)) if a == b),
        )
}

/// `KT_ITER_SRC_LAZY` — see [`KT_ITER_SRC_LAZY`].
fn b_iter_src_lazy(vm: &mut VM, argc: u8) -> Value {
    let v = vm.pop();
    match lazy_loop_iter(&v) {
        Some(Ok(it)) => it,
        Some(Err(e)) => {
            fault(vm, e);
            alloc_ro_list(Vec::new())
        }
        None => {
            vm.push(v);
            b_iter_src(vm, argc)
        }
    }
}

/// `KT_ITER_PULL` — see [`KT_ITER_PULL`].
fn b_iter_pull(vm: &mut VM, _argc: u8) -> Value {
    let i = vm.pop().to_int();
    let recv = vm.pop();
    if is_lazy_iter(&recv) {
        return match coro_iter_step(vm, &recv, true) {
            Some(Ok(Some(v))) => v,
            Some(Ok(None)) | None => iter_end(),
            Some(Err(e)) => {
                fault(vm, e);
                iter_end()
            }
        };
    }
    ensure_ordered(vm, &recv);
    iter_at(&recv, i)
}

/// `KT_ITER_SRC` — see [`KT_ITER_SRC`].
fn b_iter_src(vm: &mut VM, _argc: u8) -> Value {
    let v = vm.pop();
    refresh_sorted_view(vm, &v);
    // `for (x in it)` over an ITERATOR (Kotlin's `Iterator<T>.iterator()` is
    // the iterator itself) walks what is left of it and leaves it exhausted —
    // pulled here at the head, as a `Sequence` is below.
    if let Some((src, at)) = with_obj(&v, |o| match o {
        HeapObj::Iter { src, at, .. } => Some((src.clone(), *at)),
        _ => None,
    })
    .flatten()
    {
        let len = iter_len(&src).unwrap_or(0);
        let rest: Vec<Value> = (at as i64..len).map(|i| iter_at(&src, i)).collect();
        with_obj_mut(&v, |o| {
            if let HeapObj::Iter { at, last, .. } = o {
                *at = len.max(0) as usize;
                *last = len - 1;
            }
        });
        return alloc_ro_list(rest);
    }
    let mut rest = Vec::new();
    loop {
        match coro_iter_step(vm, &v, true) {
            None => break,
            Some(Ok(Some(x))) => rest.push(x),
            Some(Ok(None)) => return alloc_ro_list(rest),
            Some(Err(e)) => {
                fault(vm, e);
                return alloc_ro_list(Vec::new());
            }
        }
    }
    if gen_parts(&v).is_none() {
        return v;
    }
    match gen_pull(vm, &v, None) {
        Ok(items) => alloc_ro_list(items),
        Err(e) => {
            fault(vm, e);
            alloc_ro_list(Vec::new())
        }
    }
}

/// `KT_GENSEQ` — see [`KT_GENSEQ`].
fn b_genseq(vm: &mut VM, _argc: u8) -> Value {
    let step = vm.pop();
    let seed = vm.pop();
    // A `null` seed is an empty sequence, exactly as it ends one.
    let seed = (!matches!(seed, Value::Undef)).then_some(seed);
    // The lateinit marker as the seed is the seedless form, whose elements
    // all come from the function — see [`gen_drive`]. Kotlin returns it
    // `constrainOnce()`d.
    let seedless = seed.as_ref().is_some_and(is_lateinit_unset);
    let gen = alloc(HeapObj::Gen {
        block: None,
        items: None,
        seed,
        step,
        stages: Vec::new(),
    });
    if seedless {
        constrain_once(&gen);
    }
    gen
}

thread_local! {
    /// Sequence handle → its once-only token (see [`constrain_once`]). A side
    /// table for the reason [`LIST_IMPL`] is one: the token is a property of
    /// the handle's identity, read only where a traversal starts.
    static ONCE_TOKEN: RefCell<std::collections::HashMap<u32, u32>> =
        RefCell::new(std::collections::HashMap::new());
    /// The tokens a traversal has already spent.
    static ONCE_CONSUMED: RefCell<std::collections::HashSet<u32>> =
        RefCell::new(std::collections::HashSet::new());
}

fn once_token(v: &Value) -> Option<u32> {
    let Value::Obj(id) = v else { return None };
    ONCE_TOKEN.with(|t| t.borrow().get(id).copied())
}

fn set_once_token(v: &Value, token: u32) {
    if let Value::Obj(id) = v {
        ONCE_TOKEN.with(|t| t.borrow_mut().insert(*id, token));
    }
}

/// Make `gen` a once-only sequence with a fresh token — its own handle's id,
/// which no other sequence carries as a token.
fn constrain_once(gen: &Value) {
    if let Value::Obj(id) = gen {
        set_once_token(gen, *id);
    }
}

/// `KT_COMPARATOR` — see [`KT_COMPARATOR`].
fn b_comparator(vm: &mut VM, argc: u8) -> Value {
    let name = vm.pop().to_str();
    let mut keys = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        keys.push(vm.pop());
    }
    keys.reverse();
    let descending = name.ends_with("Descending");
    let mut chain = if name.starts_with("then") {
        // `thenBy` answers a NEW comparator: the base's keys are copied, not
        // extended in place, so `val byA = compareBy { … }` keeps its own order
        // after `byA.thenBy { … }` is built from it. A base that is a whole
        // comparator rather than a chain (`Comparator { a, b -> … }`, a user
        // `Comparator`) becomes the chain's first step.
        let base = vm.pop();
        comparator_keys(&base).unwrap_or_else(|| vec![(base, false)])
    } else {
        Vec::new()
    };
    chain.extend(keys.into_iter().map(|k| (k, descending)));
    alloc(HeapObj::Comparator(chain))
}

/// The `compare` subroutine of a user class implementing `Comparator`, when
/// `v` is an instance of one (published through [`KT_OPER_REG`]).
fn user_compare_sub(v: &Value) -> Option<u16> {
    let tag = instance_tag(v)?;
    OPER_SUBS.with(|t| t.borrow().get(&(tag, "compare".to_string())).copied())
}

/// The `(selector, descending)` chain of a comparator value, or `None` when `v`
/// is something else — a plain two-argument lambda, most often.
fn comparator_keys(v: &Value) -> Option<Vec<(Value, bool)>> {
    with_obj(v, |o| match o {
        HeapObj::Comparator(keys) => Some(keys.clone()),
        _ => None,
    })
    .flatten()
}

/// Whether a comparator STEP compares two elements itself rather than
/// extracting a key from one: a `compareBy` chain, a user `Comparator`, or a
/// two-parameter lambda.
fn is_whole_comparator(v: &Value) -> bool {
    comparator_keys(v).is_some()
        || user_compare_sub(v).is_some()
        || closure_meta(v).is_some_and(|(_, params, _)| params == 2)
}

/// Order two elements by `cmp`, which is either a `Comparator` built by
/// `compareBy` or a plain `(a, b) -> Int` lambda. Answers the sign convention
/// `Comparator.compare` uses: negative when `a` sorts first.
///
/// A comparator's keys are compared left to right and the FIRST non-equal key
/// decides, so a later key is consulted only on a tie — which is what makes
/// `compareBy { it.a }.thenBy { it.b }` a tiebreak rather than a second sort.
fn compare_with(vm: &mut VM, cmp: &Value, a: &Value, b: &Value) -> Result<i64, String> {
    if let Some(sub) = user_compare_sub(cmp) {
        let entry = vm
            .chunk
            .find_sub(sub)
            .ok_or_else(|| "kotlin: compare body not found".to_string())?;
        let base = vm.stack.len();
        vm.stack.extend([cmp.clone(), a.clone(), b.clone()]);
        return Ok(run_sub(vm, entry, base)?.to_int());
    }
    let Some(keys) = comparator_keys(cmp) else {
        return Ok(invoke_closure(vm, cmp, &[a.clone(), b.clone()])?.to_int());
    };
    for (sel, descending) in keys {
        // A step that is itself a comparator (`then`, `reversed`, a lambda or
        // user `Comparator` base) compares the pair whole; descending swaps
        // the operands, as the JDK's `reverseOrder(cmp)` does.
        if is_whole_comparator(&sel) {
            let (x, y) = if descending { (b, a) } else { (a, b) };
            let ord = compare_with(vm, &sel, x, y)?;
            if ord != 0 {
                return Ok(ord);
            }
            continue;
        }
        let ka = invoke_closure(vm, &sel, std::slice::from_ref(a))?;
        let kb = invoke_closure(vm, &sel, std::slice::from_ref(b))?;
        let ord = match value_cmp(&ka, &kb) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        };
        if ord != 0 {
            return Ok(if descending { -ord } else { ord });
        }
    }
    Ok(0)
}

/// `KT_PRECOND` — see [`KT_PRECOND`]. Stack: `[subject?, message?, nameStr]`.
fn b_precond(vm: &mut VM, argc: u8) -> Value {
    let name = vm.pop().to_str();
    let mut vals = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        vals.push(vm.pop());
    }
    vals.reverse();
    // `error(msg)` / `TODO(reason)` have no condition to test — their single
    // argument is the message. Everything else reads `(subject, message?)`.
    let unconditional = matches!(name.as_str(), "error" | "TODO");
    let mut vals = vals.into_iter();
    let subject = if unconditional {
        Value::Undef
    } else {
        vals.next().unwrap_or(Value::Undef)
    };
    let message = vals.next();
    // `require`/`check` fail on a false condition and otherwise answer `Unit`
    // — the object itself, so `check(ok) == Unit` holds; the `…NotNull` pair
    // fails on Kotlin `null` and otherwise ANSWERS the value, which is what
    // lets `val x = checkNotNull(maybe)` stand in for the value. `error`/`TODO`
    // always fail.
    let (ok, value) = match name.as_str() {
        "require" | "check" => (truthy(&subject), unit_value()),
        "requireNotNull" | "checkNotNull" => (!matches!(subject, Value::Undef), subject.clone()),
        _ => (false, Value::Undef),
    };
    if ok {
        return value;
    }
    // The lazy message is a lambda so it only runs on the failing path —
    // `require(ok) { expensive() }` must not call `expensive` when `ok` holds.
    let msg = match &message {
        Some(m) if closure_meta(m).is_some() => match invoke_closure(vm, m, &[]) {
            Ok(v) => Some(kotlin_string(&v)),
            Err(e) => {
                fault(vm, e);
                return Value::Undef;
            }
        },
        Some(m) => Some(kotlin_string(m)),
        None => None,
    };
    let (class, default) = match name.as_str() {
        "require" => ("IllegalArgumentException", "Failed requirement."),
        "requireNotNull" => ("IllegalArgumentException", "Required value was null."),
        "check" => ("IllegalStateException", "Check failed."),
        "checkNotNull" => ("IllegalStateException", "Required value was null."),
        "error" => ("IllegalStateException", ""),
        _ => ("NotImplementedError", ""),
    };
    // `TODO(reason)` APPENDS the reason to the fixed sentence rather than
    // replacing it: `An operation is not implemented: reason`.
    let text = match (name.as_str(), &msg) {
        ("TODO", Some(m)) => format!("An operation is not implemented: {m}"),
        ("TODO", None) => "An operation is not implemented.".to_string(),
        (_, Some(m)) => m.clone(),
        (_, None) => default.to_string(),
    };
    let fqn = throwable_fqn(class).unwrap_or(class);
    raise(vm, new_throwable(fqn, Some(&text)));
    Value::Undef
}

/// `KT_RESULT_HOF` — see [`KT_RESULT_HOF`].
fn b_result_hof(vm: &mut VM, _argc: u8) -> Value {
    let name = vm.pop().to_str();
    let clo = vm.pop();
    let recv = vm.pop();
    match result_hof(vm, &recv, &name, &clo) {
        Ok(v) => v,
        Err(e) => {
            fault(vm, e);
            Value::Undef
        }
    }
}

/// The lambda-taking `Result` members, shared by [`KT_RESULT_HOF`] (a
/// receiver statically known to be a `Result`) and the member dispatch (one
/// that is not: `results.forEach { r -> r.onSuccess { … } }`).
fn result_hof(vm: &mut VM, recv: &Value, name: &str, clo: &Value) -> Result<Value, String> {
    let recv = recv.clone();
    let clo = clo.clone();
    let Some((value, err)) = result_parts(&recv) else {
        return Err(format!("unresolved reference: {name}"));
    };
    match (name, &err) {
        // `getOrElse` hands the FAILURE to the block; a success skips it.
        ("getOrElse", Some(e)) => invoke_closure(vm, &clo, std::slice::from_ref(e)),
        ("getOrElse", None) => Ok(value),
        // `onSuccess`/`onFailure` run for their effect and yield the receiver.
        ("onSuccess", None) => invoke_closure(vm, &clo, &[value]).map(|_| recv),
        ("onFailure", Some(e)) => invoke_closure(vm, &clo, std::slice::from_ref(e)).map(|_| recv),
        ("onSuccess", Some(_)) | ("onFailure", None) => Ok(recv),
        // `map` transforms a success and passes a failure through unchanged.
        ("map", None) => invoke_closure(vm, &clo, &[value]).map(|v| {
            alloc(HeapObj::Res {
                value: v,
                err: None,
            })
        }),
        ("map", Some(_)) => Ok(recv),
        // `recover` maps a failure to a success and passes a success through.
        ("recover", Some(e)) => invoke_closure(vm, &clo, std::slice::from_ref(e)).map(|v| {
            alloc(HeapObj::Res {
                value: v,
                err: None,
            })
        }),
        ("recover", None) => Ok(recv),
        _ => Err(format!("unresolved reference: {name}")),
    }
}

/// `KT_LAZY_GET`: the value of a `by lazy` cell, computing and caching it on the
/// first read. Stack: `cell`.
fn b_lazy_get(vm: &mut VM, _argc: u8) -> Value {
    let cell = vm.pop();
    let state = with_obj(&cell, |o| match o {
        HeapObj::Lazy { thunk, value } => Some((thunk.clone(), value.clone())),
        _ => None,
    })
    .flatten();
    // Not a cell: the read was of an ordinary value, so hand it back untouched.
    let Some((thunk, cached)) = state else {
        return cell;
    };
    if let Some(v) = cached {
        return v;
    }
    // The thunk runs with the heap borrow released — it is user code and may
    // allocate, or read this very cell.
    match invoke_closure(vm, &thunk, &[]) {
        // An initializer that threw leaves the cell uninitialized: the next
        // read runs it again, as `SynchronizedLazyImpl` does.
        Ok(v) if unwinding() => v,
        Ok(v) => {
            with_obj_mut(&cell, |o| {
                if let HeapObj::Lazy { value, .. } = o {
                    *value = Some(v.clone());
                }
            });
            v
        }
        Err(e) => {
            fault(vm, e);
            Value::Undef
        }
    }
}

/// `KT_SCOPE_FN`: an `it`-form scope function on any receiver. Stack (top-down):
/// `nameStr, closure, recv`.
fn b_scope_fn(vm: &mut VM, _argc: u8) -> Value {
    let name = vm.pop().to_str();
    let clo = vm.pop();
    let recv = vm.pop();
    let res = match name.as_str() {
        // `let` — run the block with `it` = receiver, yield the block's result.
        // `run` is the same call with the receiver bound as the block's `this`;
        // the compiler decided which by naming the block's parameter, so the two
        // are one arm here.
        "let" | "run" => invoke_closure(vm, &clo, std::slice::from_ref(&recv)),
        // `also` — run the block for its side effect, yield the receiver.
        // `apply` is the `this`-form of the same.
        "also" | "apply" => invoke_closure(vm, &clo, std::slice::from_ref(&recv)).map(|_| recv),
        // `takeIf`/`takeUnless` — yield the receiver when the predicate holds
        // (or fails to), else null.
        "takeIf" | "takeUnless" => {
            let want = name == "takeIf";
            invoke_closure(vm, &clo, std::slice::from_ref(&recv)).map(|p| {
                if truthy(&p) == want {
                    recv
                } else {
                    Value::Undef
                }
            })
        }
        _ => Err(format!("unresolved reference: {name}")),
    };
    match res {
        Ok(v) => v,
        Err(e) => {
            fault(vm, e);
            Value::Undef
        }
    }
}

/// Snapshot an iterable receiver's elements (a clone taken under a shared borrow,
/// so the borrow is released before any closure runs — a closure body may
/// re-enter the heap). Ranges materialize here, which is what makes
/// `(1..3).map { … }` work. `Map`/`Pair` receivers aren't iterable by these
/// methods here.
fn list_snapshot(recv: &Value) -> Option<Vec<Value>> {
    // A `Map` iterates as its entries, so `m.map { it.key }` and `m.any { … }`
    // see one `Map.Entry` per element — carried here as a `Pair`, whose
    // `key`/`value` members are the entry's accessors. The pairs are allocated
    // AFTER the borrow is released: `alloc` takes the heap mutably.
    let entries = with_obj(recv, |o| match o {
        HeapObj::Map(entries) => Some(entries.clone()),
        _ => None,
    })
    .flatten();
    if let Some(entries) = entries {
        return Some(
            entries
                .into_iter()
                .map(|(k, v)| alloc(HeapObj::Entry(k, v)))
                .collect(),
        );
    }
    if let Some(r) = range_obj(recv) {
        return Some(r.to_vec());
    }
    with_obj(recv, |o| match o {
        HeapObj::List(items) | HeapObj::Set(items) | HeapObj::Array { items, .. } => {
            Some(items.clone())
        }
        _ => None,
    })
    .flatten()
}

/// Kotlin predicate truthiness: predicates return `Boolean`, so only `true`
/// counts (a `null`/non-Bool result is treated as `false`).
fn truthy(v: &Value) -> bool {
    matches!(v, Value::Bool(true))
}

/// Total order over the comparable values a selector yields: strings compare
/// lexicographically, everything else numerically. Used by `sortedBy` /
/// `maxByOrNull` selector results.
/// [`value_cmp`], with a user `compareTo` in play.
///
/// `Comparable` is what every ordering member is declared over, and a class that
/// implements it is ordered by the body it wrote — through a nested `vm.run()`,
/// the same re-entrant pattern `equals` and `toString` use. Dispatch is on the
/// LEFT operand's class, as `a.compareTo(b)` is.
fn compare_vm(vm: &mut VM, a: &Value, b: &Value) -> std::cmp::Ordering {
    if let Some(r) = run_override(vm, SubRegistry::Compare, a, Some(b)) {
        return r.to_int().cmp(&0);
    }
    value_cmp(a, b)
}

/// Sort `items` by [`compare_vm`], so a user `compareTo` decides the order.
///
/// `sort_by` cannot take the VM (its comparator is `Fn`, and running a body
/// needs `&mut VM`), so the comparisons happen first: an insertion sort over
/// the indices, which is what keeps every `compareTo` call outside the sort's
/// own borrow. A user-`Comparable` list is short in practice; a list of
/// anything else never reaches here, because the registry is empty for it.
///
/// `descending` sorts in DESCENDING order — `sortWith(reverseOrder())`,
/// which is how the stdlib spells `sortedDescending`/`sortDescending` over a
/// `Comparable`. It is a stable sort by the reversed comparator, not a sort
/// followed by `reverse()`: elements that compare equal keep their original
/// relative order either way.
fn sort_vm(vm: &mut VM, items: &mut [Value], descending: bool) {
    let before = if descending {
        std::cmp::Ordering::Greater
    } else {
        std::cmp::Ordering::Less
    };
    let ordered = COMPARE_SUBS.with(|t| !t.borrow().is_empty());
    if !ordered {
        items.sort_by(|a, b| {
            let o = value_cmp(a, b);
            if descending {
                o.reverse()
            } else {
                o
            }
        });
        return;
    }
    for i in 1..items.len() {
        let mut j = i;
        while j > 0 {
            let (a, b) = (items[j].clone(), items[j - 1].clone());
            if compare_vm(vm, &a, &b) != before {
                break;
            }
            items.swap(j, j - 1);
            j -= 1;
        }
    }
}

/// `String.compareTo`'s order: lexicographic over UTF-16 code units. Rust's
/// `str` order is over UTF-8 bytes, which is the same order except where a
/// character in `U+E000..=U+FFFF` meets a supplementary one — see
/// [`KT_STR_ORDER`].
pub fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn value_cmp(a: &Value, b: &Value) -> std::cmp::Ordering {
    if let (Some(x), Some(y)) = (unsigned_box(a), unsigned_box(b)) {
        return x.1.cmp(&y.1);
    }
    if let (Some(x), Some(y)) = (big_box(a), big_box(b)) {
        return x.cmp(&y);
    }
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => utf16_cmp(x, y),
        // Every enum is `Comparable` by DECLARATION order, which is exactly what
        // `ordinal` records — so `sorted()` on a `List<E>` restores the order the
        // constants were written in, whatever their names sort like.
        _ => match (enum_ordinal(a), enum_ordinal(b)) {
            (Some(x), Some(y)) => x.cmp(&y),
            _ => value_cmp_scalar(a, b),
        },
    }
}

/// `java.lang.Double.compare` — a TOTAL order, which IEEE comparison is not.
///
/// `partial_cmp` answers `None` for a NaN operand, and the `unwrap_or(Equal)`
/// that used to follow it turned every NaN comparison into a tie: `NaN
/// .compareTo(1.0)` answered 0 where the JVM answers 1, `sorted()` left NaN
/// wherever it happened to sit, and `max()` over a list containing one answered
/// the largest non-NaN instead of NaN. It also made `0.0` and `-0.0`
/// interchangeable, where `Double.compare` separates them.
///
/// `Double.compare` falls back to the raw bits, so all NaNs (canonicalised by
/// `doubleToLongBits`) sort ABOVE every number and `-0.0` sorts BELOW `0.0`.
/// Rust's `total_cmp` is that same bit order, once NaN is canonicalised — it
/// otherwise puts a sign-bit-set NaN below everything, which the JVM's
/// canonicalisation rules out.
fn double_compare(x: f64, y: f64) -> std::cmp::Ordering {
    let canon = |v: f64| if v.is_nan() { f64::NAN } else { v };
    canon(x).total_cmp(&canon(y))
}

/// [`value_cmp`] for everything that is not an enum constant.
fn value_cmp_scalar(a: &Value, b: &Value) -> std::cmp::Ordering {
    // A boxed `Byte`/`Short` orders by its value.
    if narrow_box(a).is_some() || narrow_box(b).is_some() {
        return value_cmp_scalar(&unbox_narrow(a), &unbox_narrow(b));
    }
    match (a, b) {
        // `Char` is `Comparable<Char>` by code unit, so a `List<Char>` sorts and
        // reduces (`max`/`min`) like any other comparable element.
        _ if is_char(a) || is_char(b) => num_of(a).cmp(&num_of(b)),
        // Integral operands compare as integers. Routing them through `f64`
        // would collapse two `Long`s that differ past the 53-bit mantissa.
        // A boxed `Long` orders by its VALUE and not by its handle, and against
        // another integral operand it orders at 64-bit width rather than through
        // an `f64` that would collapse two values past the 53-bit mantissa.
        _ if i64_box(a).is_some() || i64_box(b).is_some() => {
            match (
                is_int(a) || i64_box(a).is_some(),
                is_int(b) || i64_box(b).is_some(),
            ) {
                (true, true) => num_i64(a).cmp(&num_i64(b)),
                _ => double_compare(num_f64(a), num_f64(b)),
            }
        }
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        // `num_f64`, not `to_float`: a boxed `Float` is a `Value::Obj`, whose
        // `to_float` would read the HANDLE as a number and sort by allocation
        // order.
        _ => double_compare(num_f64(a), num_f64(b)),
    }
}

/// The higher-order collection methods, over a snapshot of `recv`'s elements,
/// invoking `clo` per element. Mirrors the Kotlin stdlib signatures faithfully.
/// Re-wrap the surviving elements of a `filter`-family call in the receiver's
/// own container kind. Kotlin's `filter` is declared per receiver type — a
/// `Map` filters to a `Map` (`{b=2}`) and a `Set` to a `Set`, where a `List`
/// filters to a `List`. The elements of a filtered `Map` are the `Pair`s
/// [`list_snapshot`] produced, so they fold straight back into entries.
fn same_kind_as(recv: &Value, out: Vec<Value>) -> Value {
    let kind = with_obj(recv, |o| match o {
        HeapObj::Map(_) => 2u8,
        HeapObj::Set(_) => 1,
        _ => 0,
    })
    .unwrap_or(0);
    match kind {
        2 => {
            let entries = out
                .iter()
                .filter_map(|p| {
                    with_obj(p, |o| match o {
                        HeapObj::Pair(k, v) | HeapObj::Entry(k, v) => Some((k.clone(), v.clone())),
                        _ => None,
                    })
                    .flatten()
                })
                .collect();
            alloc(HeapObj::Map(entries))
        }
        1 => alloc(HeapObj::Set(out)),
        _ => alloc(HeapObj::List(out)),
    }
}

/// The `chunked`/`windowed` groups of a `CharSequence` receiver, each rebuilt
/// as a `String` — which is what the `kotlin.text` overload hands its lambda
/// and what its no-lambda form returns (`"abc".chunked(2)` is `[ab, c]`).
/// Kotlin's `checkWindowSizeStep` — the ONE bounds check behind every
/// `chunked`/`windowed` overload, on either a collection or a `CharSequence`.
///
/// It has TWO messages, not one: `chunked(size)` is `windowed(size, size)`, and
/// where size and step agree naming both would say the same number twice, so
/// the stdlib drops the step from the text. Three call sites here each spelled
/// their own single message, which was the `Both …` case's wording without the
/// `Both` and the `size … must be` case's numbers duplicated — wrong for both.
fn check_window_size_step(size: i64, step: i64) -> Result<(), String> {
    if size > 0 && step > 0 {
        return Ok(());
    }
    Err(format!(
        "java.lang.IllegalArgumentException: {}",
        if size == step {
            format!("size {size} must be greater than zero.")
        } else {
            format!("Both size {size} and step {step} must be greater than zero.")
        }
    ))
}

fn coll_hof_str_groups(name: &str, chars: &Value, extras: &[Value]) -> Result<Vec<Value>, String> {
    let items = list_snapshot(chars).unwrap_or_default();
    let size = extras.first().map(|v| v.to_int()).unwrap_or(0);
    let chunking = name == "chunked";
    let step = if chunking {
        size
    } else {
        extras.get(1).map(|v| v.to_int()).unwrap_or(1)
    };
    check_window_size_step(size, step)?;
    let partial = chunking || extras.get(2).is_some_and(truthy);
    Ok(windows_of(&items, size as usize, step as usize, partial)
        .iter()
        .map(chars_to_string)
        .collect())
}

/// A string's characters as `Char` values, indexed by UTF-16 code unit — the
/// same basis `String.length` and `s[i]` use.
pub fn chars_of(s: &str) -> Vec<Value> {
    s.encode_utf16().map(|u| char_of(u as i64)).collect()
}

/// Concatenate a sequence of `Char`s back into a `String`. The inverse of
/// [`chars_of`], used to give a `CharSequence` receiver the `String` result its
/// `kotlin.text` overload has where the `Iterable` one would give a `List`.
fn chars_to_string(v: &Value) -> Value {
    let items = list_snapshot(v).unwrap_or_default();
    Value::str(items.iter().map(kotlin_string).collect::<String>())
}

/// Whether the `kotlin.text` overload of `name` — the one with a `CharSequence`
/// receiver — answers a `String` where the `Iterable` overload answers a
/// `List`. `map`/`flatMap`/`groupBy` are deliberately absent: those keep their
/// `List`/`Map` result on a `String` receiver too (`"abc".map { it }` is
/// `[a, b, c]`, not `abc`).
fn charseq_returns_string(name: &str) -> bool {
    matches!(
        name,
        "filter"
            | "filterNot"
            | "filterIndexed"
            | "takeWhile"
            | "dropWhile"
            | "takeLastWhile"
            | "dropLastWhile"
            | "trim"
            | "trimStart"
            | "trimEnd"
            | "onEach"
    )
}

fn coll_hof(
    vm: &mut VM,
    name: &str,
    recv: &Value,
    extras: &[Value],
    clo: &Value,
    // The receiver kind the CALL was written against, carried through the two
    // recursions below because both change the representation: a `String`
    // re-enters as its `Char`s and a lazy pipeline as the list it pulled, and
    // neither is the type whose diagnostics Kotlin spells.
    kind: SeqKind,
) -> Result<Value, String> {
    // A `withDefault` view delegates every member to the map it wraps.
    if let Some((map, _)) = default_map_of(recv) {
        return coll_hof(vm, name, &map, extras, clo, kind);
    }
    // An in-place higher-order write through a `subList` view reaches the
    // backing list.
    if let Some(r) = sublist_write(vm, recv, name, extras, &mut |vm| {
        coll_hof(vm, name, recv, extras, clo, kind)
    }) {
        return r;
    }
    // A `Result` whose static type was lost — `runCatching { … }.map { … }
    // .getOrElse { … }` — reaches here because `map`/`getOrElse` are also
    // collection members; its own lambda members answer.
    if extras.is_empty()
        && matches!(
            name,
            "onSuccess" | "onFailure" | "getOrElse" | "map" | "recover"
        )
        && result_parts(recv).is_some()
    {
        return result_hof(vm, recv, name, clo);
    }
    // The `Grouping` terminals that carry a lambda. Each walks the elements once,
    // keeping one accumulator per key, and answers a `Map` whose keys are in
    // first-encounter order.
    if let Some((items, key)) = grouping_parts(recv) {
        let shape = match (name, extras.len()) {
            ("fold", 1) | ("reduce", 0) | ("aggregate", 0) => Some(name),
            _ => None,
        };
        if let Some(shape) = shape {
            let mut acc: Vec<(Value, Value)> = Vec::new();
            for it in items {
                let k = invoke_closure(vm, &key, std::slice::from_ref(&it))?;
                let at = acc.iter().position(|(ek, _)| value_eq(ek, &k));
                let next = match (shape, at) {
                    ("fold", Some(i)) => invoke_closure(vm, clo, &[acc[i].1.clone(), it.clone()])?,
                    ("fold", None) => invoke_closure(vm, clo, &[extras[0].clone(), it.clone()])?,
                    ("reduce", Some(i)) => {
                        invoke_closure(vm, clo, &[k.clone(), acc[i].1.clone(), it.clone()])?
                    }
                    ("reduce", None) => it.clone(),
                    (_, Some(i)) => invoke_closure(
                        vm,
                        clo,
                        &[k.clone(), acc[i].1.clone(), it.clone(), Value::Bool(false)],
                    )?,
                    (_, None) => invoke_closure(
                        vm,
                        clo,
                        &[k.clone(), Value::Undef, it.clone(), Value::Bool(true)],
                    )?,
                };
                match at {
                    Some(i) => acc[i].1 = next,
                    None => acc.push((k, next)),
                }
            }
            return Ok(alloc(HeapObj::Map(acc)));
        }
    }
    // `Result.fold(onSuccess, onFailure)`: the first lambda arrives as the
    // extra argument, the second as the closure.
    if name == "fold" && extras.len() == 1 {
        if let Some((value, err)) = result_parts(recv) {
            return match err {
                None => invoke_closure(vm, &extras[0], &[value]),
                Some(e) => invoke_closure(vm, clo, &[e]),
            };
        }
    }
    // A lazy sequence receiver. The four stages that can be applied one element
    // at a time stay lazy — that is what keeps `generateSequence(1) { it * 2 }
    // .map { … }.take(5)` finite. The short-circuiting searches pull only as far
    // as they must, and every other member materializes first, which on an
    // unbounded pipeline is a fault (see [`GEN_PULL_CAP`]) rather than a hang.
    if gen_parts(recv).is_some() {
        match name {
            "map" => return gen_with(vm, recv, Stage::Map(clo.clone())),
            "filter" => return gen_with(vm, recv, Stage::Filter(clo.clone(), true)),
            "filterNot" => return gen_with(vm, recv, Stage::Filter(clo.clone(), false)),
            "takeWhile" => return gen_with(vm, recv, Stage::TakeWhile(clo.clone())),
            "dropWhile" => return gen_with(vm, recv, Stage::DropWhile(clo.clone(), false)),
            "onEach" => return gen_with(vm, recv, Stage::OnEach(clo.clone())),
            // The element-wise terminals consume each element as it leaves
            // the pipeline, so their lambda's side effects interleave with the
            // stages' exactly as Kotlin's do: `map { print(1) }.forEach {
            // print(2) }` prints `1212`, not `1122`. `all`/`none` stop at the
            // first element that decides them.
            "forEach" | "forEachIndexed" | "all" | "none" | "count" => {
                let mut at = 0i64;
                let mut decided = false;
                gen_drive(vm, recv, None, &mut |vm, v| {
                    let r = if name == "forEachIndexed" {
                        invoke_closure(vm, clo, &[Value::Int(at), v.clone()])?
                    } else {
                        invoke_closure(vm, clo, std::slice::from_ref(v))?
                    };
                    match name {
                        "all" if !truthy(&r) => decided = true,
                        "none" if truthy(&r) => decided = true,
                        "count" if truthy(&r) => at += 1,
                        "count" => {}
                        _ => at += 1,
                    }
                    Ok(!decided)
                })?;
                return Ok(match name {
                    "all" | "none" => Value::Bool(!decided),
                    "count" => Value::Int(at),
                    _ => Value::Undef,
                });
            }
            // `first { }` / `find { }` / `any { }` stop at the first match, so
            // they are pulled one element at a time and terminate on an endless
            // sequence — as they do on Kotlin's.
            "first" | "firstOrNull" | "find" | "any" | "indexOfFirst" => {
                let mut at = 0i64;
                let mut hit: Option<(i64, Value)> = None;
                gen_drive(vm, recv, None, &mut |vm, v| {
                    if truthy(&invoke_closure(vm, clo, std::slice::from_ref(v))?) {
                        hit = Some((at, v.clone()));
                        return Ok(false);
                    }
                    at += 1;
                    Ok(true)
                })?;
                return Ok(match (name, hit) {
                    ("any", h) => Value::Bool(h.is_some()),
                    ("indexOfFirst", Some((i, _))) => Value::Int(i),
                    ("indexOfFirst", None) => Value::Int(-1),
                    ("first", None) => return Err(kind.no_match(name)),
                    (_, Some((_, v))) => v,
                    (_, None) => Value::Undef,
                });
            }
            _ => {
                // Tagged: materializing a lazy sequence must not switch its diagnostics
                // onto the `List` wording — see [`SEQ_VIEW`].
                let items = tag_sequence(alloc(HeapObj::List(gen_pull(vm, recv, None)?)));
                return coll_hof(vm, name, &items, extras, clo, kind);
            }
        }
    }
    // A `String` receiver: `kotlin.text` mirrors most of the collection API on
    // `CharSequence`, iterating the characters. The shared implementation below
    // works on the materialized `Char`s; only the RESULT type differs, and
    // only for the members whose text overload rebuilds a string.
    if let Value::Str(s) = recv {
        // Three `kotlin.text` members take a lambda but are NOT element-wise, so
        // they must answer before the receiver is spread into its characters.
        // `ifEmpty`/`ifBlank` call the lambda AT MOST ONCE and with no argument;
        // `replaceFirstChar` calls it on the first character alone and leaves the
        // rest of the string as it was.
        match name {
            "ifEmpty" | "ifBlank" => {
                let empty = if name == "ifEmpty" {
                    s.is_empty()
                } else {
                    kotlin_trim(s, true, true).is_empty()
                };
                return if empty {
                    invoke_closure(vm, clo, &[])
                } else {
                    Ok(recv.clone())
                };
            }
            // The lambda answers a `CharSequence`, not a `Char` —
            // `it.uppercase()` is a `String` — so its result is rendered and
            // spliced in whole rather than assumed to be one character wide.
            // The receiver is split on the UTF-16 boundary `Char` is defined on,
            // not on the `char` one: the first `Char` of a supplementary
            // character is its HIGH SURROGATE, and splitting by Rust `char` would
            // hand the lambda a whole code point Kotlin never passes.
            "replaceFirstChar" => {
                let units: Vec<u16> = s.encode_utf16().collect();
                let Some(&first) = units.first() else {
                    return Ok(recv.clone());
                };
                let head = invoke_closure(vm, clo, &[char_of(first as i64)])?;
                return Ok(Value::str(format!(
                    "{}{}",
                    kotlin_string(&head),
                    utf16_to_string(&units[1..])
                )));
            }
            _ => {}
        }
        let chars = alloc(HeapObj::List(chars_of(s)));
        // `chunked`/`windowed` hand each group to the lambda as a `String`, not
        // as a `List<Char>`, so the groups are rebuilt before the callback.
        if matches!(name, "chunked" | "windowed") {
            let groups = coll_hof_str_groups(name, &chars, extras)?;
            let mut out = Vec::with_capacity(groups.len());
            for g in groups {
                out.push(invoke_closure(vm, clo, &[g])?);
            }
            return Ok(alloc(HeapObj::List(out)));
        }
        let out = coll_hof(vm, name, &chars, extras, clo, kind)?;
        if charseq_returns_string(name) {
            return Ok(chars_to_string(&out));
        }
        // `partition` yields a `Pair<String, String>` on a `CharSequence`.
        if name == "partition" {
            if let Some((a, b)) = with_obj(&out, |o| match o {
                HeapObj::Pair(a, b) => Some((a.clone(), b.clone())),
                _ => None,
            })
            .flatten()
            {
                return Ok(alloc(HeapObj::Pair(
                    chars_to_string(&a),
                    chars_to_string(&b),
                )));
            }
        }
        return Ok(out);
    }
    // `Map.forEach { k, v -> … }` — a lambda of TWO parameters — is
    // `java.util.Map.forEach(BiConsumer)`, which hands the key and the value
    // separately. Kotlin's own `forEach` takes ONE parameter, the entry
    // (destructured or not), and that is the shared walk below.
    if name == "forEach" && closure_meta(clo).is_some_and(|(_, params, _)| params == 2) {
        let entries = with_obj(recv, |o| match o {
            HeapObj::Map(entries) => Some(entries.clone()),
            _ => None,
        })
        .flatten();
        if let Some(entries) = entries {
            for (k, v) in entries {
                invoke_closure(vm, clo, &[k, v])?;
            }
            return Ok(Value::Undef);
        }
    }
    let items = list_snapshot(recv)
        .ok_or_else(|| format!("unresolved reference: {name} on {}", obj_label(recv)))?;
    match name {
        // The `…To(destination)` forms — see [`hof_into`].
        "filterTo" | "filterNotTo" => hof_into(vm, name, recv, extras, clo, kind),
        "filterIndexedTo" | "flatMapTo" => hof_into(vm, name, recv, extras, clo, kind),
        "mapTo" | "mapIndexedTo" => hof_into(vm, name, recv, extras, clo, kind),
        "mapNotNullTo" | "mapIndexedNotNullTo" => hof_into(vm, name, recv, extras, clo, kind),
        "associateTo" | "associateByTo" => hof_into(vm, name, recv, extras, clo, kind),
        "associateWithTo" | "groupByTo" => hof_into(vm, name, recv, extras, clo, kind),
        "mapKeysTo" | "mapValuesTo" => hof_into(vm, name, recv, extras, clo, kind),
        "map" => {
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                out.push(invoke_closure(vm, clo, &[it])?);
            }
            Ok(alloc(HeapObj::List(out)))
        }
        "filter" => {
            let mut out = Vec::new();
            for it in items {
                if truthy(&invoke_closure(vm, clo, std::slice::from_ref(&it))?) {
                    out.push(it);
                }
            }
            Ok(same_kind_as(recv, out))
        }
        "forEach" => {
            for it in items {
                invoke_closure(vm, clo, &[it])?;
            }
            Ok(Value::Undef)
        }
        // `onEach` is `forEach` that answers the RECEIVER, so it chains
        // (`list.onEach { … }.size`). That return value is the whole
        // difference between the two.
        "onEach" => {
            for it in &items {
                invoke_closure(vm, clo, std::slice::from_ref(it))?;
            }
            Ok(alloc(HeapObj::List(items)))
        }
        "fold" => {
            let mut acc = extras.first().cloned().unwrap_or(Value::Undef);
            for it in items {
                acc = invoke_closure(vm, clo, &[acc, it])?;
            }
            Ok(acc)
        }
        // `foldRight` walks from the END, and its lambda takes the arguments the
        // other way round — `(element, acc)`, not `(acc, element)`. Both halves
        // are observable at once: `listOf(1, 2, 3).foldRight("") { a, b ->
        // "$a$b" }` is `123`, where `fold` on the same lambda gives `321`.
        "foldRight" => {
            let mut acc = extras.first().cloned().unwrap_or(Value::Undef);
            for it in items.into_iter().rev() {
                acc = invoke_closure(vm, clo, &[it, acc])?;
            }
            Ok(acc)
        }
        // `runningFold` (and its alias `scan`) is `fold` that keeps every
        // intermediate accumulator, INCLUDING the initial one — so the result
        // is one longer than the input.
        "runningFold" | "scan" => {
            let mut acc = extras.first().cloned().unwrap_or(Value::Undef);
            let mut out = vec![acc.clone()];
            for it in items {
                acc = invoke_closure(vm, clo, &[acc, it])?;
                out.push(acc.clone());
            }
            Ok(alloc(HeapObj::List(out)))
        }
        // The same for `reduce`: the first element seeds the accumulator, so an
        // empty input gives an empty result rather than an error.
        "runningReduce" | "scanReduce" => {
            let mut iter = items.into_iter();
            let Some(mut acc) = iter.next() else {
                return Ok(alloc(HeapObj::List(Vec::new())));
            };
            let mut out = vec![acc.clone()];
            for it in iter {
                acc = invoke_closure(vm, clo, &[acc, it])?;
                out.push(acc.clone());
            }
            Ok(alloc(HeapObj::List(out)))
        }
        // The indexed folds. Each is its plain twin with the element's POSITION
        // passed first; the accumulator keeps the place it has in the plain form
        // — second for the left folds (`index, acc, element`), last for the
        // right ones (`index, element, acc`). In a reduction the first element
        // seeds the accumulator, so the first index the lambda sees is 1 (and
        // `size - 2` walking from the right).
        "foldIndexed" | "runningFoldIndexed" | "scanIndexed" => {
            let mut acc = extras.first().cloned().unwrap_or(Value::Undef);
            let running = name != "foldIndexed";
            let mut out = vec![acc.clone()];
            for (i, it) in items.into_iter().enumerate() {
                acc = invoke_closure(vm, clo, &[Value::Int(i as i64), acc, it])?;
                if running {
                    out.push(acc.clone());
                }
            }
            Ok(if running {
                alloc(HeapObj::List(out))
            } else {
                acc
            })
        }
        "foldRightIndexed" => {
            let mut acc = extras.first().cloned().unwrap_or(Value::Undef);
            for (i, it) in items.into_iter().enumerate().rev() {
                acc = invoke_closure(vm, clo, &[Value::Int(i as i64), it, acc])?;
            }
            Ok(acc)
        }
        "reduceIndexed" | "reduceIndexedOrNull" | "runningReduceIndexed" => {
            let running = name == "runningReduceIndexed";
            let mut iter = items.into_iter().enumerate();
            let Some((_, mut acc)) = iter.next() else {
                return match name {
                    "reduceIndexed" => Err(format!(
                        "java.lang.UnsupportedOperationException: Empty {} can't be reduced.",
                        kind.reduce_noun(name)
                    )),
                    "runningReduceIndexed" => Ok(alloc(HeapObj::List(Vec::new()))),
                    _ => Ok(Value::Undef),
                };
            };
            let mut out = vec![acc.clone()];
            for (i, it) in iter {
                acc = invoke_closure(vm, clo, &[Value::Int(i as i64), acc, it])?;
                if running {
                    out.push(acc.clone());
                }
            }
            Ok(if running {
                alloc(HeapObj::List(out))
            } else {
                acc
            })
        }
        "reduceRightIndexed" | "reduceRightIndexedOrNull" => {
            let mut iter = items.into_iter().enumerate().rev();
            let Some((_, mut acc)) = iter.next() else {
                if name == "reduceRightIndexedOrNull" {
                    return Ok(Value::Undef);
                }
                return Err(format!(
                    "java.lang.UnsupportedOperationException: Empty {} can't be reduced.",
                    kind.reduce_noun(name)
                ));
            };
            for (i, it) in iter {
                acc = invoke_closure(vm, clo, &[Value::Int(i as i64), it, acc])?;
            }
            Ok(acc)
        }
        // `distinctBy` keeps the FIRST element for each distinct key, so what is
        // compared is the selector's answer and what is kept is the element. The
        // key comparison is hash-gated exactly as `distinct`'s is — both build a
        // `LinkedHashSet` of keys on the JVM.
        "distinctBy" => {
            let mut keys: Vec<Value> = Vec::new();
            let mut out = Vec::new();
            for it in items {
                let k = invoke_closure(vm, clo, std::slice::from_ref(&it))?;
                if !keys.iter().any(|x| hash_eq_vm(vm, x, &k)) {
                    keys.push(k);
                    out.push(it);
                }
            }
            Ok(alloc_ro_list(out))
        }
        // `firstNotNullOfOrNull` answers the first non-null RESULT, not the
        // first element that produced one, and stops as soon as it has it.
        // `firstNotNullOf` is the same walk with a fault at the end.
        "firstNotNullOf" | "firstNotNullOfOrNull" => {
            for it in items {
                let v = invoke_closure(vm, clo, &[it])?;
                if !matches!(v, Value::Undef) {
                    return Ok(v);
                }
            }
            if name == "firstNotNullOf" {
                Err("java.util.NoSuchElementException: No element of the collection was transformed to a non-null value.".to_string())
            } else {
                Ok(Value::Undef)
            }
        }
        // `ifEmpty` calls its lambda with NO argument and only when the receiver
        // has no elements; otherwise the receiver comes back unchanged.
        "ifEmpty" => {
            if items.is_empty() {
                invoke_closure(vm, clo, &[])
            } else {
                Ok(recv.clone())
            }
        }
        // `ifBlank` and `replaceFirstChar` are `CharSequence` members and are
        // answered for a `String` receiver above, before it is spread into its
        // characters. Reaching here means the receiver was a COLLECTION, which
        // Kotlin declares neither member on — so the arm exists to say so, and
        // the routing table stays complete.
        "ifBlank" | "replaceFirstChar" => Err(format!(
            "unresolved reference: {name} on {}",
            obj_label(recv)
        )),
        // `mapNotNull` drops the results that came back null.
        "mapNotNull" => {
            let mut out = Vec::new();
            for it in items {
                let v = invoke_closure(vm, clo, &[it])?;
                if !matches!(v, Value::Undef) {
                    out.push(v);
                }
            }
            Ok(alloc(HeapObj::List(out)))
        }
        // `mapIndexedNotNull` is `mapIndexed` that drops the null results.
        "mapIndexedNotNull" => {
            let mut out = Vec::new();
            for (i, it) in items.into_iter().enumerate() {
                let v = invoke_closure(vm, clo, &[Value::Int(i as i64), it])?;
                if !matches!(v, Value::Undef) {
                    out.push(v);
                }
            }
            Ok(alloc(HeapObj::List(out)))
        }
        "flatMapIndexed" => {
            let mut out = Vec::new();
            for (i, it) in items.into_iter().enumerate() {
                let sub = invoke_closure(vm, clo, &[Value::Int(i as i64), it])?;
                out.extend(iterable_items(vm, &sub)?);
            }
            Ok(alloc(HeapObj::List(out)))
        }
        // The predicate forms of `trim`/`trimStart`/`trimEnd`, which only a
        // `CharSequence` receiver has: drop elements from the requested end(s)
        // for as long as the predicate holds.
        "trim" | "trimStart" | "trimEnd" => {
            let mut lo = 0usize;
            let mut hi = items.len();
            if name != "trimEnd" {
                while lo < hi && truthy(&invoke_closure(vm, clo, &[items[lo].clone()])?) {
                    lo += 1;
                }
            }
            if name != "trimStart" {
                while hi > lo && truthy(&invoke_closure(vm, clo, &[items[hi - 1].clone()])?) {
                    hi -= 1;
                }
            }
            Ok(alloc(HeapObj::List(items[lo..hi].to_vec())))
        }
        // `aggregate` is a `Grouping` terminal, answered above; any other receiver
        // has no such member.
        "aggregate" => Err(format!(
            "unresolved reference: aggregate on {}",
            obj_label(recv)
        )),
        "reduce" | "reduceOrNull" => {
            let mut iter = items.into_iter();
            let Some(first) = iter.next() else {
                if name == "reduceOrNull" {
                    return Ok(Value::Undef);
                }
                return Err(format!(
                    "java.lang.UnsupportedOperationException: Empty {} can't be reduced.",
                    kind.reduce_noun(name)
                ));
            };
            let mut acc = Some(first).ok_or_else(|| {
                format!(
                    "java.lang.UnsupportedOperationException: Empty {} can't be reduced.",
                    kind.reduce_noun(name)
                )
            })?;
            for it in iter {
                acc = invoke_closure(vm, clo, &[acc, it])?;
            }
            Ok(acc)
        }
        // `reduceRight` is to `reduce` what `foldRight` is to `fold`: the seed
        // is the LAST element, the walk runs backwards, and the lambda's
        // arguments are `(element, acc)`.
        "reduceRight" | "reduceRightOrNull" => {
            let mut iter = items.into_iter().rev();
            let Some(first) = iter.next() else {
                if name == "reduceRightOrNull" {
                    return Ok(Value::Undef);
                }
                return Err(format!(
                    "java.lang.UnsupportedOperationException: Empty {} can't be reduced.",
                    kind.reduce_noun(name)
                ));
            };
            let mut acc = Some(first).ok_or_else(|| {
                format!(
                    "java.lang.UnsupportedOperationException: Empty {} can't be reduced.",
                    kind.reduce_noun(name)
                )
            })?;
            for it in iter {
                acc = invoke_closure(vm, clo, &[it, acc])?;
            }
            Ok(acc)
        }
        "any" => {
            for it in items {
                if truthy(&invoke_closure(vm, clo, &[it])?) {
                    return Ok(Value::Bool(true));
                }
            }
            Ok(Value::Bool(false))
        }
        "all" => {
            for it in items {
                if !truthy(&invoke_closure(vm, clo, &[it])?) {
                    return Ok(Value::Bool(false));
                }
            }
            Ok(Value::Bool(true))
        }
        "count" => {
            let mut n = 0i64;
            for it in items {
                if truthy(&invoke_closure(vm, clo, &[it])?) {
                    n += 1;
                }
            }
            Ok(Value::Int(n))
        }
        "sumOf" => {
            let mut mapped = Vec::with_capacity(items.len());
            for it in items {
                mapped.push(invoke_closure(vm, clo, &[it])?);
            }
            // The `BigInteger` overload, chosen by a selector answering one.
            if mapped.first().is_some_and(|v| big_box(v).is_some()) {
                let mut total = num_bigint::BigInt::from(0);
                for v in &mapped {
                    total += big_box(v).ok_or_else(|| {
                        format!(
                            "java.lang.ClassCastException: class {} cannot be cast to class \
                             java.math.BigInteger",
                            runtime_jvm_class(v).map_or_else(|| "?".to_string(), |c| c.0)
                        )
                    })?;
                }
                return Ok(alloc(HeapObj::Big(total)));
            }
            Ok(sum_values(&mapped, false))
        }
        // `maxBy`/`minBy` and their `…OrNull` twins differ only on an EMPTY
        // receiver, where the plain pair throws — bare, with no detail, the way
        // `max`/`min` do. Kotlin deprecated the throwing spelling in 1.4 and
        // brought it back in 1.7 with these semantics, so a frontend that has
        // only the `…OrNull` form answers `unresolved reference` for code the
        // current compiler accepts.
        "maxByOrNull" | "maxBy" => {
            let mut best: Option<(Value, Value)> = None; // (element, selector)
            for it in items {
                let sel = invoke_closure(vm, clo, std::slice::from_ref(&it))?;
                let take = match &best {
                    Some((_, bsel)) => value_cmp(&sel, bsel) == std::cmp::Ordering::Greater,
                    None => true,
                };
                if take {
                    best = Some((it, sel));
                }
            }
            extremum_or(best.map(|(el, _)| el), name)
        }
        "sortedBy" => {
            // Decorate with the selector, stable-sort, undecorate (schwartzian) —
            // keeps the closure evaluated once per element and preserves the
            // input order among equal keys (Kotlin `sortedBy` is stable).
            let mut keyed: Vec<(Value, Value)> = Vec::with_capacity(items.len());
            for it in items {
                let key = invoke_closure(vm, clo, std::slice::from_ref(&it))?;
                keyed.push((key, it));
            }
            keyed.sort_by(|a, b| value_cmp(&a.0, &b.0));
            Ok(alloc_sorted_list(
                keyed.into_iter().map(|(_, it)| it).collect(),
                kind.is_collection(),
            ))
        }
        // `sortBy`/`sortByDescending` are `sortedBy`'s IN-PLACE twins: they
        // reorder the receiver and answer `Unit`. Same schwartzian decoration
        // and the same stability, written back through the handle instead of
        // into a fresh list.
        "sortBy" | "sortByDescending" => {
            if items.len() > 1 && ro_list_write(recv) == Some(RoList::Builder) {
                return Err(UOE.to_string());
            }
            let mut keyed: Vec<(Value, Value)> = Vec::with_capacity(items.len());
            for it in items {
                let key = invoke_closure(vm, clo, std::slice::from_ref(&it))?;
                keyed.push((key, it));
            }
            // `sortByDescending` is `sortWith(compareByDescending(selector))` —
            // the COMPARISON is inverted, not the result. Reversing a stable
            // ascending sort would reverse the ties along with it, which is a
            // different order.
            if name == "sortBy" {
                keyed.sort_by(|a, b| value_cmp(&a.0, &b.0));
            } else {
                keyed.sort_by(|a, b| value_cmp(&b.0, &a.0));
            }
            let out: Vec<Value> = keyed.into_iter().map(|(_, it)| it).collect();
            with_obj_mut(recv, |o| {
                if let HeapObj::List(items) | HeapObj::Array { items, .. } = o {
                    *items = out;
                }
            });
            Ok(Value::Undef)
        }
        "minByOrNull" | "minBy" => {
            let mut best: Option<(Value, Value)> = None;
            for it in items {
                let sel = invoke_closure(vm, clo, std::slice::from_ref(&it))?;
                let take = match &best {
                    Some((_, bsel)) => value_cmp(&sel, bsel) == std::cmp::Ordering::Less,
                    None => true,
                };
                if take {
                    best = Some((it, sel));
                }
            }
            extremum_or(best.map(|(el, _)| el), name)
        }
        "none" => {
            for it in items {
                if truthy(&invoke_closure(vm, clo, &[it])?) {
                    return Ok(Value::Bool(false));
                }
            }
            Ok(Value::Bool(true))
        }
        "filterNot" => {
            let mut out = Vec::new();
            for it in items {
                if !truthy(&invoke_closure(vm, clo, std::slice::from_ref(&it))?) {
                    out.push(it);
                }
            }
            Ok(same_kind_as(recv, out))
        }
        // `partition` returns a `Pair(matching, rest)` — one pass, predicate
        // applied to every element exactly once.
        "partition" => {
            let (mut yes, mut no) = (Vec::new(), Vec::new());
            for it in items {
                if truthy(&invoke_closure(vm, clo, std::slice::from_ref(&it))?) {
                    yes.push(it);
                } else {
                    no.push(it);
                }
            }
            Ok(alloc(HeapObj::Pair(
                alloc(HeapObj::List(yes)),
                alloc(HeapObj::List(no)),
            )))
        }
        // `takeWhile`/`dropWhile` cut at the FIRST element failing the
        // predicate — later matches do not rejoin, unlike `filter`.
        "takeWhile" | "dropWhile" => {
            let mut cut = items.len();
            for (i, it) in items.iter().enumerate() {
                if !truthy(&invoke_closure(vm, clo, std::slice::from_ref(it))?) {
                    cut = i;
                    break;
                }
            }
            let out = if name == "takeWhile" {
                items[..cut].to_vec()
            } else {
                items[cut..].to_vec()
            };
            Ok(alloc(HeapObj::List(out)))
        }
        // The from-the-end pair. They cut at the LAST element failing the
        // predicate, so the cut is one PAST it — `listOf(1, 2, 3)
        // .dropLastWhile { it > 1 }` keeps `[1]`, not `[1, 2]`.
        "takeLastWhile" | "dropLastWhile" => {
            let mut cut = 0usize;
            for (i, it) in items.iter().enumerate().rev() {
                if !truthy(&invoke_closure(vm, clo, std::slice::from_ref(it))?) {
                    cut = i + 1;
                    break;
                }
            }
            let out = if name == "takeLastWhile" {
                items[cut..].to_vec()
            } else {
                items[..cut].to_vec()
            };
            Ok(alloc(HeapObj::List(out)))
        }
        // `firstOrNull`/`lastOrNull` with a predicate: the matching element, or
        // null when none matches.
        "flatMap" => {
            // Each result is itself iterable; its elements are spliced in.
            let mut out = Vec::new();
            for it in items {
                let sub = invoke_closure(vm, clo, &[it])?;
                out.extend(iterable_items(vm, &sub)?);
            }
            Ok(alloc(HeapObj::List(out)))
        }
        "mapIndexed" => {
            let mut out = Vec::with_capacity(items.len());
            for (i, it) in items.into_iter().enumerate() {
                out.push(invoke_closure(vm, clo, &[Value::Int(i as i64), it])?);
            }
            Ok(alloc(HeapObj::List(out)))
        }
        "sortedByDescending" => {
            let mut keyed: Vec<(Value, Value)> = Vec::with_capacity(items.len());
            for it in items {
                let key = invoke_closure(vm, clo, std::slice::from_ref(&it))?;
                keyed.push((key, it));
            }
            // Reversing a stable ascending sort would also reverse the ties;
            // Kotlin keeps them in input order, so the comparison is flipped
            // instead.
            keyed.sort_by(|a, b| value_cmp(&b.0, &a.0));
            Ok(alloc_sorted_list(
                keyed.into_iter().map(|(_, it)| it).collect(),
                kind.is_collection(),
            ))
        }
        // `associate` takes the lambda's `Pair` result as the entry; `associateBy`
        // takes its result as the KEY and the element as the value — the mirror
        // image of `associateWith`.
        "associate" | "associateBy" => {
            let mut entries: Vec<(Value, Value)> = Vec::with_capacity(items.len());
            for it in items {
                let out = invoke_closure(vm, clo, std::slice::from_ref(&it))?;
                let (k, v) = if name == "associateBy" {
                    // `associateBy(keySelector, valueTransform)`: the leading
                    // argument is the key selector and the trailing lambda the
                    // value.
                    match extras.first() {
                        Some(key_sel) => {
                            (invoke_closure(vm, key_sel, std::slice::from_ref(&it))?, out)
                        }
                        None => (out, it),
                    }
                } else {
                    match with_obj(&out, |o| match o {
                        HeapObj::Pair(a, b) => Some((a.clone(), b.clone())),
                        _ => None,
                    })
                    .flatten()
                    {
                        Some(kv) => kv,
                        None => return Err("kotlin: associate expects a Pair".to_string()),
                    }
                };
                if let Some(slot) = entries.iter_mut().find(|(ek, _)| value_eq(ek, &k)) {
                    slot.1 = v;
                } else {
                    entries.push((k, v));
                }
            }
            Ok(alloc(HeapObj::Map(entries)))
        }
        "associateWith" => {
            let mut entries: Vec<(Value, Value)> = Vec::with_capacity(items.len());
            for it in items {
                let v = invoke_closure(vm, clo, std::slice::from_ref(&it))?;
                // Later duplicate keys overwrite (Kotlin `associateWith`).
                if let Some(slot) = entries.iter_mut().find(|(k, _)| value_eq(k, &it)) {
                    slot.1 = v;
                } else {
                    entries.push((it, v));
                }
            }
            Ok(alloc(HeapObj::Map(entries)))
        }
        // `groupingBy` does no work: it pairs the source with the key selector
        // and defers everything to a terminal operation. That laziness is the
        // whole point of `Grouping` over `groupBy` — `eachCount` never builds
        // the per-key LISTS that `groupBy` materializes.
        "groupingBy" => Ok(alloc(HeapObj::Grouping {
            items: items.to_vec(),
            key: clo.clone(),
        })),
        "groupBy" => {
            // key → list of elements, keys in first-appearance order. The
            // two-lambda form `groupBy(keySelector, valueTransform)` arrives
            // with the key selector as the leading argument and stores each
            // element's TRANSFORM rather than the element.
            let mut entries: Vec<(Value, Vec<Value>)> = Vec::new();
            for it in items {
                let (key, val) = match extras.first() {
                    Some(key_sel) => (
                        invoke_closure(vm, key_sel, std::slice::from_ref(&it))?,
                        invoke_closure(vm, clo, std::slice::from_ref(&it))?,
                    ),
                    None => (invoke_closure(vm, clo, std::slice::from_ref(&it))?, it),
                };
                match entries.iter_mut().find(|(k, _)| value_eq(k, &key)) {
                    Some(slot) => slot.1.push(val),
                    None => entries.push((key, vec![val])),
                }
            }
            let entries = entries
                .into_iter()
                .map(|(k, v)| (k, alloc(HeapObj::List(v))))
                .collect();
            Ok(alloc(HeapObj::Map(entries)))
        }
        // The searching predicates. `first`/`last`/`single` FAULT when nothing
        // matches, where `find`/`findLast`/`singleOrNull` answer null — that is
        // the only difference between the two families. Each used to reach the
        // no-argument member instead, so the predicate was evaluated never and
        // `listOf(1, 2, 3).first { it > 1 }` answered 1.
        "first" | "last" | "find" | "findLast" | "firstOrNull" | "lastOrNull" => {
            let back = matches!(name, "last" | "findLast" | "lastOrNull");
            let mut hit = None;
            for it in items {
                if truthy(&invoke_closure(vm, clo, std::slice::from_ref(&it))?) {
                    hit = Some(it);
                    if !back {
                        break;
                    }
                }
            }
            match (hit, name) {
                (Some(v), _) => Ok(v),
                (None, "first" | "last") => Err(kind.no_match(name)),
                (None, _) => Ok(Value::Undef),
            }
        }
        "single" | "singleOrNull" => {
            let mut hits = Vec::new();
            for it in items {
                if truthy(&invoke_closure(vm, clo, std::slice::from_ref(&it))?) {
                    hits.push(it);
                }
            }
            match (hits.len(), name) {
                (1, _) => Ok(hits.remove(0)),
                (_, "singleOrNull") => Ok(Value::Undef),
                (0, _) => Err(kind.no_match(name)),
                _ => Err(kind.many_match(name)),
            }
        }
        "indexOfFirst" | "indexOfLast" => {
            let mut hit = -1i64;
            for (i, it) in items.into_iter().enumerate() {
                if truthy(&invoke_closure(vm, clo, std::slice::from_ref(&it))?) {
                    hit = i as i64;
                    if name == "indexOfFirst" {
                        break;
                    }
                }
            }
            Ok(Value::Int(hit))
        }
        // The indexed pair of `filter`/`forEach`: the lambda takes the position
        // first, then the element.
        "filterIndexed" | "forEachIndexed" => {
            let filtering = name == "filterIndexed";
            let mut out = Vec::new();
            for (i, it) in items.into_iter().enumerate() {
                let r = invoke_closure(vm, clo, &[Value::Int(i as i64), it.clone()])?;
                if filtering && truthy(&r) {
                    out.push(it);
                }
            }
            if filtering {
                Ok(alloc(HeapObj::List(out)))
            } else {
                Ok(Value::Undef)
            }
        }
        // `maxOf`/`minOf` take a SELECTOR and answer the extreme selected value
        // (not the element); they fault on an empty receiver where the
        // `…OrNull` forms answer null.
        "maxOf" | "minOf" | "maxOfOrNull" | "minOfOrNull" => {
            let want_max = name.starts_with("maxOf");
            let mut best: Option<Value> = None;
            // The `Double`/`Float` selector overloads fold with `minOf(a, b)`,
            // which is `Math.min` and PROPAGATES NaN; the total order below puts
            // NaN on top, which `maxOf` agrees with and `minOf` does not.
            let mut nan = false;
            for it in items {
                let sel = invoke_closure(vm, clo, &[it])?;
                nan |= matches!(sel, Value::Float(x) if x.is_nan())
                    || f32_box(&sel).is_some_and(|x| x.is_nan());
                let take = match &best {
                    None => true,
                    Some(b) => (value_cmp(&sel, b) == std::cmp::Ordering::Greater) == want_max,
                };
                if take {
                    best = Some(sel);
                }
            }
            if nan && !want_max {
                best = Some(Value::Float(f64::NAN));
            }
            extremum_or(best, name)
        }
        // `java.util.Map`'s remapping defaults, which Kotlin reaches on every
        // `MutableMap`. Each reads the current value, asks the function, and
        // writes, removes, or leaves the entry by whether the answer is null.
        "merge" | "compute" | "computeIfAbsent" | "computeIfPresent" => {
            map_remap(vm, name, recv, extras, clo)
        }
        // `MutableMap.getOrPut(key) { … }` keys on a NULL VALUE, not on an absent
        // key — that is what the stdlib body tests — so a key present with a null
        // value recomputes and overwrites. The lambda takes no argument and runs
        // only when it has to.
        "getOrPut" => {
            let k = extras.first().cloned().unwrap_or(Value::Undef);
            let at = key_position(vm, recv, &k);
            let existing = at
                .and_then(|i| {
                    with_obj(recv, |o| match o {
                        HeapObj::Map(entries) => entries.get(i).map(|(_, v)| v.clone()),
                        _ => None,
                    })
                    .flatten()
                })
                .unwrap_or(Value::Undef);
            if !matches!(existing, Value::Undef) {
                return Ok(existing);
            }
            let fresh = invoke_closure(vm, clo, &[])?;
            if let Some(e) = ro_coll_fault(vm, recv, "put", &[k.clone(), fresh.clone()]) {
                return Err(e.to_string());
            }
            with_obj_mut(recv, |o| {
                if let HeapObj::Map(entries) = o {
                    match at.and_then(|i| entries.get_mut(i)) {
                        Some(slot) => slot.1 = fresh.clone(),
                        None => entries.push((k.clone(), fresh.clone())),
                    }
                }
            });
            Ok(fresh)
        }
        // The in-place predicate filters of `MutableCollection` —
        // `removeIf`/`removeAll { }` drop what the predicate accepts,
        // `retainAll { }` keeps it — answering whether anything was removed.
        // The predicate runs over a snapshot, outside the heap borrow, because
        // it re-enters the VM.
        "removeIf" | "removeAll" | "retainAll" => {
            let want = name == "retainAll";
            let mut keep = Vec::with_capacity(items.len());
            for it in &items {
                keep.push(truthy(&invoke_closure(vm, clo, std::slice::from_ref(it))?) == want);
            }
            if let Some(r) = map_view_filter(vm, recv, &keep) {
                return r;
            }
            if let Some(kind) = ro_list_write(recv) {
                let removes = keep.iter().any(|k| !k);
                match (kind, name) {
                    // `Collections$SingletonList.removeIf` refuses outright.
                    (RoList::Singleton | RoList::Empty, "removeIf") => return Err(UOE.to_string()),
                    // `Collection.removeIf` walks an iterator whose `remove`
                    // refuses at the first match.
                    (RoList::Arrays, "removeIf") if removes => return Err(UOE_REMOVE.to_string()),
                    // Kotlin's `filterInPlace` over a random-access list
                    // compacts the kept elements forward with `set`, which an
                    // `Arrays$ArrayList` allows, and faults at the first
                    // `removeAt` of the tail — leaving the compacted prefix
                    // over the untouched rest.
                    (RoList::Arrays, _) if removes => {
                        let kept: Vec<Value> = items
                            .iter()
                            .zip(&keep)
                            .filter(|(_, k)| **k)
                            .map(|(it, _)| it.clone())
                            .collect();
                        with_obj_mut(recv, |o| {
                            if let HeapObj::List(xs) = o {
                                for (slot, v) in xs.iter_mut().zip(kept) {
                                    *slot = v;
                                }
                            }
                        });
                        return Err(UOE.to_string());
                    }
                    _ if removes => return Err(UOE.to_string()),
                    _ => {}
                }
            }
            let changed = with_obj_mut(recv, |o| match o {
                HeapObj::List(xs) | HeapObj::Set(xs) => {
                    let before = xs.len();
                    let mut k = keep.iter();
                    xs.retain(|_| *k.next().unwrap_or(&true));
                    Some(xs.len() != before)
                }
                _ => None,
            })
            .flatten();
            invalidate_key_index(recv);
            match changed {
                Some(b) => Ok(Value::Bool(b)),
                None => Err(format!(
                    "unresolved reference: {name} on {}",
                    obj_label(recv)
                )),
            }
        }
        // `MutableList.replaceAll { }` rewrites every element in place;
        // `MutableMap.replaceAll { k, v -> }` rewrites every VALUE.
        "replaceAll" => {
            let is_map = with_obj(recv, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false);
            // `SingletonList.replaceAll` refuses; a built list refuses any
            // write; an `Arrays$ArrayList` writes through `set`.
            match ro_list_write(recv) {
                Some(RoList::Singleton | RoList::Empty) => return Err(UOE.to_string()),
                Some(RoList::Builder) if !items.is_empty() => return Err(UOE.to_string()),
                _ => {}
            }
            let mut fresh = Vec::with_capacity(items.len());
            for it in &items {
                let args = if is_map {
                    with_obj(it, |o| match o {
                        HeapObj::Entry(k, v) | HeapObj::Pair(k, v) => vec![k.clone(), v.clone()],
                        _ => vec![it.clone()],
                    })
                    .unwrap_or_default()
                } else {
                    vec![it.clone()]
                };
                fresh.push(invoke_closure(vm, clo, &args)?);
            }
            let done = with_obj_mut(recv, |o| match o {
                HeapObj::List(xs) => {
                    for (x, f) in xs.iter_mut().zip(fresh) {
                        *x = f;
                    }
                    true
                }
                HeapObj::Map(entries) => {
                    for (e, f) in entries.iter_mut().zip(fresh) {
                        e.1 = f;
                    }
                    true
                }
                _ => false,
            })
            .unwrap_or(false);
            if done {
                Ok(Value::Undef)
            } else {
                Err(format!(
                    "unresolved reference: {name} on {}",
                    obj_label(recv)
                ))
            }
        }
        // `Map.filterKeys { }` / `filterValues { }` keep the entries whose KEY
        // (or VALUE) satisfies the predicate. Unlike `mapKeys`/`mapValues`
        // below, the lambda sees that half alone, not the whole entry — which
        // is why `filterKeys { it > 1 }` compares an `Int` key and not an
        // `Entry`.
        "filterKeys" | "filterValues" => {
            let on_keys = name == "filterKeys";
            let mut entries: Vec<(Value, Value)> = Vec::new();
            for it in items {
                let Some((k, v)) = with_obj(&it, |o| match o {
                    HeapObj::Entry(k, v) | HeapObj::Pair(k, v) => Some((k.clone(), v.clone())),
                    _ => None,
                })
                .flatten() else {
                    return Err(format!(
                        "unresolved reference: {name} on {}",
                        obj_label(recv)
                    ));
                };
                let probe = if on_keys { &k } else { &v };
                if truthy(&invoke_closure(vm, clo, std::slice::from_ref(probe))?) {
                    entries.push((k, v));
                }
            }
            Ok(alloc(HeapObj::Map(entries)))
        }
        // `zipWithNext { a, b -> … }` transforms each element/successor pair.
        // The no-lambda spelling answers the pairs themselves and resolves in
        // `sequence_member`, which is why the name is an OPTIONAL higher-order
        // function rather than a plain one.
        "zipWithNext" => {
            let mut out = Vec::with_capacity(items.len().saturating_sub(1));
            for w in items.windows(2) {
                out.push(invoke_closure(vm, clo, &[w[0].clone(), w[1].clone()])?);
            }
            Ok(alloc(HeapObj::List(out)))
        }
        // `Map.mapValues { }` — the lambda sees each ENTRY and its result
        // replaces that entry's value; the keys and their order are kept.
        "mapValues" | "mapKeys" => {
            let keys = name == "mapKeys";
            let mut entries: Vec<(Value, Value)> = Vec::new();
            for it in items {
                let (k, v) = match with_obj(&it, |o| match o {
                    HeapObj::Entry(k, v) | HeapObj::Pair(k, v) => Some((k.clone(), v.clone())),
                    _ => None,
                })
                .flatten()
                {
                    Some(kv) => kv,
                    None => {
                        return Err(format!(
                            "unresolved reference: {name} on {}",
                            obj_label(recv)
                        ))
                    }
                };
                let r = invoke_closure(vm, clo, std::slice::from_ref(&it))?;
                let (k, v) = if keys { (r, v) } else { (k, r) };
                if let Some(slot) = entries.iter_mut().find(|(ek, _)| value_eq(ek, &k)) {
                    slot.1 = v;
                } else {
                    entries.push((k, v));
                }
            }
            Ok(alloc(HeapObj::Map(entries)))
        }
        // `getOrElse(index) { default }` — the lambda supplies the fallback and
        // receives the out-of-range index.
        // `getOrElse` is two different members sharing a name. On a `Map` the
        // first argument is a KEY and the fallback lambda takes it; on a
        // sequence it is an INDEX. Routing a map receiver through the index form
        // read `items` as the entry list, so `mapOf("a" to 1).getOrElse("z") {
        // 9 }` answered the entry at index 0 — `a=1` — instead of `9`.
        // `elementAtOrElse` is the `Iterable` spelling of the index form.
        "getOrElse" | "elementAtOrElse" => {
            let key = extras.first().cloned().unwrap_or(Value::Undef);
            if matches!(with_obj(recv, |o| matches!(o, HeapObj::Map(_))), Some(true)) {
                let found = items.iter().find_map(|it| {
                    with_obj(it, |o| match o {
                        HeapObj::Entry(k, v) | HeapObj::Pair(k, v) if value_eq(k, &key) => {
                            Some(v.clone())
                        }
                        _ => None,
                    })
                    .flatten()
                });
                return match found {
                    Some(v) => Ok(v),
                    None => invoke_closure(vm, clo, std::slice::from_ref(&key)),
                };
            }
            let i = key.to_int();
            match usize::try_from(i).ok().and_then(|i| items.get(i)) {
                Some(v) => Ok(v.clone()),
                None => invoke_closure(vm, clo, &[Value::Int(i)]),
            }
        }
        // `maxWithOrNull`/`minWithOrNull` are the COMPARATOR twins of
        // `maxByOrNull`/`minByOrNull`: they take a two-element comparison rather
        // than a per-element selector, so they reach `compare_with` (which
        // understands both a two-argument lambda and a `compareBy` chain) where
        // the `By` pair reaches `value_cmp` on a selector's result.
        //
        // WHICH extremum, when several compare equal, is observable. Kotlin
        // replaces the incumbent only on a STRICT improvement — `if
        // (comparator.compare(max, e) < 0) max = e` — so the FIRST of a tied run
        // wins on both sides. Replacing on `<=` would answer the last, which is
        // a different element whenever the comparator is coarser than equality
        // (`compareBy { it % 3 }` over `[10, 10, 3]`, say).
        "maxWith" | "minWith" | "maxWithOrNull" | "minWithOrNull" => {
            let want_greater = name.starts_with("max");
            let mut best: Option<Value> = None;
            for it in items {
                match &best {
                    None => best = Some(it),
                    Some(cur) => {
                        let c = compare_with(vm, clo, &cur.clone(), &it)?;
                        if (want_greater && c < 0) || (!want_greater && c > 0) {
                            best = Some(it);
                        }
                    }
                }
            }
            extremum_or(best, name)
        }
        // `sortedWith(comparator)` / `sortedBy`-with-a-comparator: the closure
        // answers a negative/zero/positive `Int` for a pair of elements.
        // `sortWith` is the IN-PLACE twin: the same stable order, written back
        // through the handle, answering `Unit`.
        "sortedWith" | "sortWith" => {
            if name == "sortWith" && items.len() > 1 && ro_list_write(recv) == Some(RoList::Builder)
            {
                return Err(UOE.to_string());
            }
            // A comparison that raises must not be swallowed by `sort_by`, so
            // the ordering is computed up front over an index permutation.
            let mut order: Vec<usize> = (0..items.len()).collect();
            let mut err = None;
            // Insertion sort keeps the comparison count small and the sort
            // stable, which Kotlin's `sortedWith` guarantees.
            for i in 1..order.len() {
                let mut j = i;
                while j > 0 {
                    // Either a two-argument lambda or a `compareBy` comparator;
                    // `compare_with` knows both.
                    let r = compare_with(
                        vm,
                        clo,
                        &items[order[j - 1]].clone(),
                        &items[order[j]].clone(),
                    );
                    match r {
                        Ok(v) if v > 0 => order.swap(j - 1, j),
                        Ok(_) => break,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                    j -= 1;
                }
                if err.is_some() {
                    break;
                }
            }
            match err {
                Some(e) => Err(e),
                None if name == "sortWith" => {
                    let out: Vec<Value> = order.into_iter().map(|i| items[i].clone()).collect();
                    with_obj_mut(recv, |o| {
                        if let HeapObj::List(dst) | HeapObj::Array { items: dst, .. } = o {
                            *dst = out;
                        }
                    });
                    Ok(Value::Undef)
                }
                None => Ok(tag_if_list(
                    same_kind_as(recv, order.into_iter().map(|i| items[i].clone()).collect()),
                    if kind.is_collection() {
                        ListImpl::Sorted
                    } else {
                        ListImpl::ReadOnly
                    },
                )),
            }
        }
        // The transform-taking forms of the grouping/rendering members. Each has
        // a no-lambda spelling that already worked; the lambda was dropped, so
        // `chunked(2) { it.sum() }` answered the raw groups.
        "chunked" | "windowed" => {
            let size = extras.first().map(|v| v.to_int()).unwrap_or(0);
            let chunking = name == "chunked";
            let step = if chunking {
                size
            } else {
                extras.get(1).map(|v| v.to_int()).unwrap_or(1)
            };
            check_window_size_step(size, step)?;
            let partial = chunking || extras.get(2).is_some_and(truthy);
            let groups = windows_of(&items, size as usize, step as usize, partial);
            let mut out = Vec::with_capacity(groups.len());
            for g in groups {
                out.push(invoke_closure(vm, clo, &[g])?);
            }
            Ok(alloc(HeapObj::List(out)))
        }
        "zip" => {
            let other = extras.first().map(sequence_items).unwrap_or_default();
            let mut out = Vec::new();
            for (a, b) in items.iter().zip(other) {
                out.push(invoke_closure(vm, clo, &[a.clone(), b])?);
            }
            Ok(alloc(HeapObj::List(out)))
        }
        "joinToString" => {
            let mut raised = None;
            let mut render = |v: &Value| match invoke_closure(vm, clo, std::slice::from_ref(v)) {
                Ok(r) => Ok(kotlin_string(&r)),
                Err(e) => {
                    raised = Some(e.clone());
                    Err(e)
                }
            };
            let s = join_to_string(&items, extras, 0, Some(&mut render));
            match raised {
                Some(e) => Err(e),
                None => Ok(Value::str(s)),
            }
        }
        _ => Err(format!(
            "unresolved reference: {name} on {}",
            obj_label(recv)
        )),
    }
}

/// Dispatch a Kotlin stdlib member/method on `recv`. `Ok(value)` on success;
/// `Err(message)` for an unresolved member (surfaced as an uncaught exception,
/// matching Kotlin's compile-time `unresolved reference`).
///
/// Only the members faithfully backed here are handled — extend this table as
/// stdlib coverage grows. `String.length` counts UTF-16 code units, matching
/// the JVM `kotlin.String.length` contract (not Unicode scalar count).
/// Render argument `i` as Kotlin would display it, for the arg-taking `String`
/// members. Missing arguments read as the empty string rather than faulting;
/// arity is a compile-time concern, not this table.
fn arg_str(args: &[Value], i: usize) -> String {
    args.get(i).map(kotlin_string).unwrap_or_default()
}

/// The shortest round-tripping decimal digits of `|x|` and its decimal
/// exponent, read so that `|x| = 0.d₁d₂… × 10^exp` — the pair `FloatingDecimal`
/// hands `java.util.Formatter`'s `FormattedFloatingDecimal`. Zero is `([0], 1)`.
fn shortest_digits(x: f64) -> (Vec<u8>, i32) {
    let s = format!("{:e}", x.abs());
    let (m, e) = s.split_once('e').expect("`{:e}` always writes an exponent");
    let digits = m.bytes().filter(|b| *b != b'.').collect();
    (digits, e.parse::<i32>().expect("decimal exponent") + 1)
}

/// `FormattedFloatingDecimal.applyPrecision`: round `digits` to `prec`
/// significant digits HALF_UP, answering the exponent — one higher when the
/// rounding carries out of the leading digit (`9.99` to two digits is `10`).
fn apply_precision(digits: &mut Vec<u8>, exp: i32, prec: usize) -> i32 {
    if prec >= digits.len() {
        return exp;
    }
    if prec == 0 {
        let up = digits[0] >= b'5';
        *digits = vec![if up { b'1' } else { b'0' }];
        return exp + i32::from(up);
    }
    let up = digits[prec] >= b'5';
    digits.truncate(prec);
    if up {
        for i in (0..prec).rev() {
            if digits[i] == b'9' {
                digits[i] = b'0';
            } else {
                digits[i] += 1;
                return exp;
            }
        }
        *digits = vec![b'1'];
        return exp + 1;
    }
    exp
}

/// `digits × 10^(exp - len)` written positionally with exactly `frac`
/// fraction digits — `FormattedFloatingDecimal.fillDecimal` followed by the
/// zero padding `Formatter.addZeros` applies.
fn fill_decimal(digits: &[u8], exp: i32, frac: usize) -> String {
    let d = |i: i32| -> char {
        usize::try_from(i)
            .ok()
            .and_then(|i| digits.get(i))
            .map_or('0', |b| *b as char)
    };
    let mut s: String = if exp <= 0 {
        "0".to_string()
    } else {
        (0..exp).map(d).collect()
    };
    if frac > 0 {
        s.push('.');
        s.extend((0..frac as i32).map(|k| d(exp + k)));
    }
    s
}

/// `x` the way `%e` writes it: `prec` fraction digits of a one-digit mantissa,
/// HALF_UP on the shortest decimal form (as [`format_fixed`] rounds), and an
/// exponent of at least two digits — `1.234568e+04`.
fn format_scientific(x: f64, prec: usize) -> String {
    if !x.is_finite() {
        return format_double(x);
    }
    let (mut digits, exp) = shortest_digits(x);
    let exp = apply_precision(&mut digits, exp, prec + 1);
    let mut s = fill_decimal(&digits, 1, prec);
    let e = if digits == *b"0" { 0 } else { exp - 1 };
    s.push_str(&format!("e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs()));
    if x.is_sign_negative() {
        s.insert(0, '-');
    }
    s
}

/// `x` the way `%g` writes it: `prec` SIGNIFICANT digits (6 when absent, 1
/// for 0), positional when the rounded value's exponent lies in
/// `-4 ..< prec` and scientific otherwise. Unlike C's `%g`, trailing zeros
/// are kept: `"%g".format(0.0001234)` is `0.000123400`.
fn format_general(x: f64, prec: Option<usize>) -> String {
    if !x.is_finite() {
        return format_double(x);
    }
    let p = match prec {
        None => 6,
        Some(0) => 1,
        Some(p) => p,
    };
    if x == 0.0 {
        let s = fill_decimal(b"0", 1, p - 1);
        return if x.is_sign_negative() {
            format!("-{s}")
        } else {
            s
        };
    }
    let (mut digits, exp) = shortest_digits(x);
    let exp = apply_precision(&mut digits, exp, p);
    if exp - 1 < -4 || exp > p as i32 {
        return format_scientific(x, p - 1);
    }
    let s = fill_decimal(&digits, exp, (p as i32 - exp) as usize);
    if x.is_sign_negative() {
        format!("-{s}")
    } else {
        s
    }
}

/// `Double.toHexString` — `%a` with no precision: `0x1.0p0`, `-0x1.8p1`,
/// `0x0.0000000000001p-1022` for the smallest subnormal, and the mantissa's
/// trailing zero nibbles dropped down to one digit.
fn java_hex_double(x: f64) -> String {
    if !x.is_finite() {
        return format_double(x);
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x == 0.0 {
        return format!("{sign}0x0.0p0");
    }
    let bits = x.to_bits();
    let frac = bits & ((1u64 << 52) - 1);
    let biased = ((bits >> 52) & 0x7ff) as i64;
    let mut hex = format!("{frac:013x}");
    while hex.len() > 1 && hex.ends_with('0') {
        hex.pop();
    }
    if biased == 0 {
        format!("{sign}0x0.{hex}p-1022")
    } else {
        format!("{sign}0x1.{hex}p{}", biased - 1023)
    }
}

/// `x` with exactly `prec` fraction digits, rounded the way
/// `java.util.Formatter`'s `%f` rounds: HALF_UP applied to the value's SHORTEST
/// round-tripping decimal form, not to the exact binary value.
///
/// The distinction is visible at every tie. The `double` nearest 2.5 is exactly
/// 2.5, and Java's `%.0f` gives `3` where Rust's `{:.0}` gives `2` (it rounds
/// half-to-even). The `double` nearest 0.15 is slightly BELOW 0.15, so rounding
/// the exact value gives `0.1` while Java — rounding the shortest form `0.15` —
/// gives `0.2`. Rust's `{}` yields that same shortest form, always positional
/// and never in exponent notation, so the digits can be rounded as a string.
fn format_fixed(x: f64, prec: usize) -> String {
    if !x.is_finite() {
        return format_double(x);
    }
    let neg = x.is_sign_negative();
    let shortest = format!("{}", x.abs());
    let (int_part, frac_part) = match shortest.split_once('.') {
        Some((i, f)) => (i.to_string(), f.to_string()),
        None => (shortest, String::new()),
    };
    let mut digits: Vec<u8> = int_part.bytes().chain(frac_part.bytes()).collect();
    let mut int_len = int_part.len();
    if frac_part.len() > prec {
        // Drop the excess, then carry when the first dropped digit is >= 5.
        let round_up = frac_part.as_bytes()[prec] >= b'5';
        digits.truncate(int_len + prec);
        if round_up {
            let mut i = digits.len();
            loop {
                if i == 0 {
                    digits.insert(0, b'1');
                    int_len += 1;
                    break;
                }
                i -= 1;
                if digits[i] == b'9' {
                    digits[i] = b'0';
                } else {
                    digits[i] += 1;
                    break;
                }
            }
        }
    } else {
        digits.resize(int_len + prec, b'0');
    }
    let text = String::from_utf8(digits).expect("ASCII digits");
    let (i, f) = text.split_at(int_len);
    let body = if prec == 0 {
        i.to_string()
    } else {
        format!("{i}.{f}")
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

/// Insert `en_US` thousands separators into the INTEGER part of an already
/// rendered number, leaving a leading sign and any fraction alone.
///
/// The grouping is fixed at three digits with a `,` because this runtime has no
/// locale: `String.format`'s separator and group size come from
/// `Locale.getDefault()` on the JVM, and `scripts/capture-parity.sh` pins the
/// oracle to `en_US` for exactly that reason.
fn group_thousands(body: &str) -> String {
    let (sign, rest) = match body.strip_prefix('-') {
        Some(r) => ("-", r),
        None => ("", body),
    };
    let (int, frac) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    let digits: Vec<char> = int.chars().collect();
    let mut grouped = String::with_capacity(int.len() + int.len() / 3);
    for (n, c) in digits.iter().enumerate() {
        // A separator precedes every digit whose distance from the end is a
        // positive multiple of three, which is what leaves `123` untouched.
        if n > 0 && (digits.len() - n) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(*c);
    }
    match frac {
        Some(f) => format!("{sign}{grouped}.{f}"),
        None => format!("{sign}{grouped}"),
    }
}

/// `String.format(args…)` / `java.util.Formatter`, over the conversions a
/// Kotlin program actually reaches for: `%d %s %f %e %x %X %o %c %b %%`, each
/// accepting the `-` (left-justify), `0` (zero-pad), `+` and space flags, a
/// width, and a precision. `%f` defaults to 6 fraction digits, as the JVM does.
///
/// An unknown conversion is an error rather than a silent pass-through, so a
/// format this does not model surfaces instead of quietly diverging.
/// `java.util.Formatter`'s fault for a conversion it does not know.
///
/// The character named is the one the JVM's format-specifier regex stopped on,
/// and BOTH ways of reaching this fault name a character — there is no bare
/// form. Measured on JDK 21.0.12: `%q` and `%5q` both answer `Conversion =
/// 'q'`; a spec that runs off the end answers with the character right after
/// the `%` (`%5` → `'5'`, `%-` → `'-'`, `%.2` → `'.'`) and with `%` itself
/// when the string ends there (`"%"` and `"abc%"` → `'%'`).
fn unknown_conversion(c: char) -> String {
    format!("java.util.UnknownFormatConversionException: Conversion = '{c}'")
}

/// The `Formatter` fault for a width or precision that does not fit an `int`.
///
/// Java parses both into an `int` and then rejects a negative one, so EVERY
/// overflowing spelling lands on the same number: measured on JDK 21.0.12,
/// `%2147483648d`, `%10000000000d`, `%4294967296d` and
/// `%99999999999999999999d` all answer `IllegalFormatWidthException:
/// -2147483648`, and `%.2147483648f` answers `IllegalFormatPrecisionException:
/// -2147483648`. kotlinrs parsed the digits into a `usize` and fell back to
/// `unwrap_or(0)`, so an overflowing width was silently *no* width — and the
/// widths that DO fit a `usize` but not an `int` (`%4294967296d`) tried to pad
/// to four billion characters and hung.
fn illegal_span(kind: &str) -> String {
    format!("java.util.IllegalFormat{kind}Exception: {}", i32::MIN)
}

/// The JVM binary name of the class `v` would be BOXED to, for
/// `IllegalFormatConversionException`.
///
/// `Long`/`Int` and `Float`/`Double` each share one runtime representation
/// here, so a `5L` rejected by `%f` is named `java.lang.Integer` where the JVM
/// names `java.lang.Long`. The CLASS of the throwable, its place in the
/// hierarchy and the conversion character are all exact; only that one operand
/// name is approximate, and only for the two widths kotlinrs does not carry at
/// run time.
fn format_arg_class(v: &Value) -> String {
    if char_code(v).is_some() {
        return "java.lang.Character".to_string();
    }
    match v {
        Value::Int(_) => "java.lang.Integer".to_string(),
        Value::Float(_) => "java.lang.Double".to_string(),
        Value::Bool(_) => "java.lang.Boolean".to_string(),
        Value::Str(_) => "java.lang.String".to_string(),
        _ => runtime_jvm_class(v)
            .map(|(n, _)| n)
            .or_else(|| jvm_class(&obj_label(v)).map(|(n, _)| n.to_string()))
            .unwrap_or_else(|| obj_label(v)),
    }
}

/// Whether `conv` accepts `arg`, per `java.util.Formatter`'s conversion
/// categories. Measured on JDK 21.0.12: `%f` REJECTS an `Int`
/// (`f != java.lang.Integer`), `%d` rejects a `Double`, `%c` takes a `Char` or
/// an `Int` but not a `String`, and `%s`/`%b` take anything. A null argument is
/// accepted everywhere — the JVM prints `null` rather than faulting.
fn conversion_accepts(conv: char, arg: &Value) -> bool {
    if matches!(arg, Value::Undef) {
        return true;
    }
    let is_char = char_code(arg).is_some();
    match conv {
        // Integral only. A `Char` is a `Character`, not an integral box.
        'd' | 'x' | 'X' | 'o' => {
            (matches!(arg, Value::Int(_)) && !is_char)
                || i64_box(arg).is_some()
                || narrow_box(arg).is_some()
        }
        // A boxed `Float` is a `java.lang.Float`, which the floating
        // conversions take exactly as they take a `Double`.
        'f' | 'e' | 'E' | 'g' | 'G' | 'a' | 'A' => {
            matches!(arg, Value::Float(_)) || f32_box(arg).is_some()
        }
        'c' => is_char || matches!(arg, Value::Int(_)),
        _ => true,
    }
}

/// `hash` answers `hashCode()` for `%h`, which can re-enter the VM for a user
/// override.
fn format_string(
    fmt: &str,
    args: &[Value],
    hash: &mut dyn FnMut(&Value) -> i32,
) -> Result<String, String> {
    let mut out = String::new();
    let mut argi = 0usize;
    // The argument the previous specifier consumed, which `%<s` reuses.
    let mut last: Option<Value> = None;
    let mut it = fmt.chars().peekable();
    while let Some(c) = it.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        // The whole specifier as WRITTEN, accumulated as it is consumed:
        // `MissingFormatArgumentException` quotes it in full, flags, width and
        // precision included (`'%-5.2f'`, `'%,d'` — measured on JDK 21.0.12),
        // so the text has to be kept rather than reconstructed from the parsed
        // pieces.
        let mut spec = String::from("%");
        // The character right after the `%`, kept for the truncated-spec fault
        // below — see [`unknown_conversion`].
        let after = it.peek().copied();
        // An explicit argument index, `%2$s`: digits followed by `$`. Digits
        // NOT followed by `$` are flags and a width (`%05d`), so the scan runs
        // on a copy and is committed only when the `$` is there — the order
        // `java.util.Formatter`'s specifier grammar reads them in.
        let mut index: Option<usize> = None;
        {
            let mut probe = it.clone();
            let mut digits = String::new();
            while probe.peek().is_some_and(|d| d.is_ascii_digit()) {
                digits.push(probe.next().expect("peeked"));
            }
            if !digits.is_empty() && probe.peek() == Some(&'$') {
                probe.next();
                it = probe;
                spec.push_str(&digits);
                spec.push('$');
                index = Some(match digits.parse::<i32>() {
                    Ok(0) => {
                        return Err("java.util.IllegalFormatArgumentIndexException: \
                                    Illegal format argument index = 0"
                            .to_string())
                    }
                    Ok(n) => n as usize,
                    Err(_) => {
                        return Err("java.util.IllegalFormatArgumentIndexException: \
                                    Format argument index: (not representable as int)"
                            .to_string())
                    }
                });
            }
        }
        let (mut left, mut zero, mut plus, mut space) = (false, false, false, false);
        let mut relative = false;
        let mut group = false;
        let (mut paren, mut alt) = (false, false);
        while let Some(f) = it.peek() {
            match f {
                '(' => paren = true,
                '#' => alt = true,
                '<' => relative = true,
                '-' => left = true,
                '0' => zero = true,
                '+' => plus = true,
                ' ' => space = true,
                ',' => group = true,
                _ => break,
            }
            spec.push(*f);
            it.next();
        }
        let mut width_txt = String::new();
        while it.peek().is_some_and(|d| d.is_ascii_digit()) {
            let d = it.next().expect("peeked");
            spec.push(d);
            width_txt.push(d);
        }
        // Parsed as the `i32` Java parses it as, so a spelling that overflows
        // faults instead of silently becoming no width at all.
        let width: usize = match width_txt.parse::<i32>() {
            Ok(w) => w as usize,
            Err(_) if width_txt.is_empty() => 0,
            Err(_) => return Err(illegal_span("Width")),
        };
        let mut prec: Option<usize> = None;
        if it.peek() == Some(&'.') {
            it.next();
            spec.push('.');
            let mut p = String::new();
            while it.peek().is_some_and(|d| d.is_ascii_digit()) {
                let d = it.next().expect("peeked");
                spec.push(d);
                p.push(d);
            }
            prec = Some(match p.parse::<i32>() {
                Ok(v) => v as usize,
                Err(_) if p.is_empty() => 0,
                Err(_) => return Err(illegal_span("Precision")),
            });
        }
        // A spec that runs off the end of the format string. The JVM names the
        // character right after the `%` — not the last one it read — and names
        // `%` itself when nothing follows at all.
        let conv = it
            .next()
            .ok_or_else(|| unknown_conversion(after.unwrap_or('%')))?;
        spec.push(conv);
        // `%%` and `%n` take no argument, but they DO take the width and the
        // `-` flag: `%5%` is four spaces then `%`. Falling through to the
        // padding below is what applies them.
        let missing = |spec: &str| {
            format!("java.util.MissingFormatArgumentException: Format specifier '{spec}'")
        };
        let arg = if matches!(conv, '%' | 'n') {
            // Neither takes an argument, so neither can reuse one.
            if relative {
                return Err("java.util.IllegalFormatFlagsException: Flags = '<'".to_string());
            }
            Value::Undef
        } else if relative {
            // `%<s` — the argument the previous specifier used, which
            // does not move the ordinary index.
            last.clone().ok_or_else(|| missing(&spec))?
        } else if let Some(i) = index {
            // An explicit index does not move the ordinary index either:
            // `"%2$s %s"` is the second argument, then the first.
            args.get(i - 1).cloned().ok_or_else(|| missing(&spec))?
        } else {
            // AN EXHAUSTED ARGUMENT LIST IS A FAULT, not a hole. It used to
            // become `Undef`, which `to_int()` reads as `0`, so
            // `"%d %d".format(1)` answered `1 0` — a wrong answer with no
            // diagnostic anywhere. The JVM raises here.
            let a = args.get(argi).cloned().ok_or_else(|| missing(&spec))?;
            argi += 1;
            a
        };
        if !matches!(conv, '%' | 'n') {
            last = Some(arg.clone());
        }
        // A CONVERSION IS TYPED. `%d` with a `String` used to coerce through
        // `to_int()` and answer `0`; the JVM refuses the pair outright.
        if !conversion_accepts(conv, &arg) {
            return Err(format!(
                "java.util.IllegalFormatConversionException: {conv} != {}",
                format_arg_class(&arg)
            ));
        }
        // A null argument renders as the four characters `null` under every
        // conversion but `%b`, which answers `false` for it. The width and the
        // `-` flag still apply, so `%5d` of a null is ` null`.
        if matches!(arg, Value::Undef) && !matches!(conv, '%' | 'n' | 'b') {
            out.push_str(&pad("null".to_string(), width, left, false, conv));
            continue;
        }
        let mut body = match conv {
            '%' => "%".to_string(),
            // `%n` is the platform line separator, which is `\n` everywhere
            // kotlinrs builds.
            'n' => "\n".to_string(),
            'd' => format!("{}", num_i64(&arg)),
            // `%x`/`%o` print a NEGATIVE value as its two's-complement bit
            // pattern at the argument's own width. A `Long` reaches a vararg
            // boxed, so an unboxed integer is an `Int`: `"%x".format(-1)` is
            // `ffffffff`, `"%x".format(-1L)` sixteen `f`s.
            'x' | 'X' | 'o' => {
                let n = num_i64(&arg);
                let bits = if i64_box(&arg).is_some() {
                    n as u64
                } else if let Some((w, _)) = narrow_box(&arg) {
                    (n as u64) & ((1u64 << w) - 1)
                } else {
                    u64::from(n as i32 as u32)
                };
                match conv {
                    'x' => format!("{bits:x}"),
                    'X' => format!("{bits:X}"),
                    _ => format!("{bits:o}"),
                }
            }
            // `num_f64` throughout: a boxed `Float` argument is a `Value::Obj`,
            // and `to_float` would format its handle.
            'f' => format_fixed(num_f64(&arg), prec.unwrap_or(6)),
            'e' | 'E' => {
                let s = format_scientific(num_f64(&arg), prec.unwrap_or(6));
                if conv == 'E' {
                    s.to_uppercase()
                } else {
                    s
                }
            }
            'g' | 'G' => {
                let s = format_general(num_f64(&arg), prec);
                if conv == 'G' {
                    s.to_uppercase()
                } else {
                    s
                }
            }
            // `%a` is `Double.toHexString`. A precision rounds the hex
            // mantissa, which is not modelled, so it fails loudly.
            'a' | 'A' if prec.is_none() => {
                let s = java_hex_double(num_f64(&arg));
                if conv == 'A' {
                    s.to_uppercase()
                } else {
                    s
                }
            }
            'c' => char_string(num_of(&arg)),
            // `%b` is a NULL TEST, not a truth test: `false` for null and for a
            // `Boolean false`, `true` for every other value including `0`, `""`
            // and an empty list. `truthy` answered Kotlin's notion of truth
            // instead, so `"%b".format("x")` and `"%b".format(1)` both read
            // `false` where the JVM reads `true` (measured on JDK 21.0.12).
            'b' => match &arg {
                Value::Undef => "false".to_string(),
                Value::Bool(b) => b.to_string(),
                _ => "true".to_string(),
            },
            's' | 'S' => {
                let s = kotlin_string(&arg);
                let s = match prec {
                    Some(p) => s.chars().take(p).collect(),
                    None => s,
                };
                if conv == 'S' {
                    s.to_uppercase()
                } else {
                    s
                }
            }
            // `%h` is `Integer.toHexString(arg.hashCode())`; a null argument
            // already printed `null` above.
            'h' | 'H' => {
                let s = format!("{:x}", hash(&arg) as u32);
                // A precision caps the length, as for every general conversion.
                let s: String = match prec {
                    Some(p) => s.chars().take(p).collect(),
                    None => s,
                };
                if conv == 'H' {
                    s.to_uppercase()
                } else {
                    s
                }
            }
            other => return Err(unknown_conversion(other)),
        };
        // `,` groups the INTEGER part in threes, and the JVM accepts it on the
        // two decimal conversions only: `%,e`, `%,x`, `%,o`, `%,s` and `%,b`
        // are each a `FormatFlagsConversionMismatchException` rather than a
        // silently-ignored flag. Grouping runs before the sign and the width,
        // so `%,+d` reads `+1,234,567` and `%,015d` pads with UNGROUPED zeros
        // out to the full width.
        if group {
            match conv {
                'd' | 'f' => body = group_thousands(&body),
                // `%g` groups only in its positional form.
                'g' | 'G' if !body.contains(['e', 'E']) => body = group_thousands(&body),
                'g' | 'G' => {}
                other => {
                    return Err(format!(
                        "java.util.FormatFlagsConversionMismatchException: \
                         Conversion = {other}, Flags = ,"
                    ))
                }
            }
        }
        // The sign flags apply to the numeric conversions only, and `+` wins
        // over ` ` when both are given (as in the JVM).
        if matches!(conv, 'd' | 'f' | 'e' | 'E' | 'g' | 'G' | 'a' | 'A') && !body.starts_with('-') {
            if plus {
                body.insert(0, '+');
            } else if space {
                body.insert(0, ' ');
            }
        }
        // `(` encloses a NEGATIVE number in parentheses in place of its `-`.
        // `java.util.Formatter` takes it on the decimal conversions only; an
        // `Int`/`Long` under `%x`/`%o` is a mismatch (it is `BigInteger`'s).
        if paren {
            if !matches!(conv, 'd' | 'f' | 'e' | 'E' | 'g' | 'G') {
                return Err(format!(
                    "java.util.FormatFlagsConversionMismatchException: \
                     Conversion = {conv}, Flags = ("
                ));
            }
            if let Some(mag) = body.strip_prefix('-') {
                body = format!("({mag})");
            }
        }
        // `#` is the ALTERNATE form: a `0x`/`0X` radix prefix for `%x`/`%X`, a
        // leading `0` for `%o`, and a decimal point `%f`/`%e` keep even at
        // precision 0 (`3.`, `3.e+00`). The other conversions refuse it.
        if alt {
            match conv {
                'x' => body.insert_str(0, "0x"),
                'X' => body.insert_str(0, "0X"),
                'o' => body.insert(0, '0'),
                'f' | 'e' | 'E'
                    if !body.contains('.') && body.ends_with(|c: char| c.is_ascii_digit()) =>
                {
                    let at = body.find(['e', 'E']).unwrap_or(body.len());
                    body.insert(at, '.');
                }
                'f' | 'e' | 'E' => {}
                _ => {
                    return Err(format!(
                        "java.util.FormatFlagsConversionMismatchException: \
                         Conversion = {conv}, Flags = #"
                    ))
                }
            }
        }
        out.push_str(&pad(body, width, left, zero, conv));
    }
    Ok(out)
}

/// Widen `body` to `width`, the way `java.util.Formatter` does: spaces on the
/// right under `-`, zeros after any sign under `0` on the numeric conversions,
/// spaces on the left otherwise. Shared with the null-argument path, which pads
/// its literal `null` by the same rules.
fn pad(mut body: String, width: usize, left: bool, zero: bool, conv: char) -> String {
    let n = width.saturating_sub(body.chars().count());
    if n > 0 {
        if left {
            body.push_str(&" ".repeat(n));
        } else if zero && matches!(conv, 'd' | 'f' | 'e' | 'E' | 'g' | 'G' | 'x' | 'X' | 'o') {
            // Zero padding goes after any sign, `(` or `0x` prefix, not before
            // it: `%(06d` of -7 is `(0007)`, `%#06x` of 255 is `0x00ff`.
            let at = if body.starts_with("0x") || body.starts_with("0X") {
                2
            } else {
                usize::from(body.starts_with(['-', '+', ' ', '(']))
            };
            body.insert_str(at, &"0".repeat(n));
        } else {
            body.insert_str(0, &" ".repeat(n));
        }
    }
    body
}

/// Whether the optional flag argument at `i` was supplied and true — the
/// `ignoreCase` parameter the `String` comparisons take.
fn truthy_arg(args: &[Value], i: usize) -> bool {
    args.get(i).is_some_and(truthy)
}

/// Whether an `ignoreCase` flag was supplied at or after `from` and is true.
///
/// The flag is found by TYPE rather than by position, because the members that
/// take it also take an optional `startIndex` in the same slots — `startsWith`
/// has both a `(prefix, ignoreCase)` and a `(prefix, startIndex, ignoreCase)`
/// overload — and a `Boolean` is never one of those. The compiler fills a
/// skipped `startIndex` with a literal `null` rather than a number, so nothing
/// but a real argument reaches these scans.
fn ignore_case(args: &[Value], from: usize) -> bool {
    args[from.min(args.len())..]
        .iter()
        .any(|v| matches!(v, Value::Bool(true)))
}

/// The `startIndex` supplied at or after `from` — the first `Int` there. A
/// `Char` is a `Value::Obj`, so a `Char` delimiter can never be read as one.
fn index_arg(args: &[Value], from: usize) -> Option<i64> {
    args[from.min(args.len())..].iter().find_map(|v| match v {
        Value::Int(n) => Some(*n),
        _ => None,
    })
}

/// The receiver width (32 or 64) the compiler appended at index `at` to a
/// width-sensitive bitwise member. An absent or unexpected value falls back to
/// 32 — Kotlin's `Int`, the width every such call had before the argument
/// existed.
fn trailing_width(args: &[Value], at: usize) -> i64 {
    match args.get(at).map(|v| v.to_int()) {
        Some(64) => 64,
        _ => 32,
    }
}

// ── java.lang.StringBuilder ─────────────────────────────────────────────────

/// The spare room every `StringBuilder` constructor leaves: `StringBuilder()`
/// starts at 16 and `StringBuilder(text)` at `text.length + 16`.
const BUILDER_SLACK: usize = 16;

/// The capacity that holds `needed` units, grown from `cap` the way
/// `AbstractStringBuilder` grows it — double it plus two, or jump straight to
/// what is needed when even that is too small.
fn builder_cap(cap: usize, needed: usize) -> usize {
    if needed <= cap {
        cap
    } else {
        (cap * 2 + 2).max(needed)
    }
}

/// Build the `Op::Extended(KT_BUILDER, argc)` result: `StringBuilder()`,
/// `StringBuilder(text)`, or `StringBuilder(capacity)`.
fn new_builder(arg: Option<Value>) -> Value {
    let (units, cap) = match arg {
        // The `(int)` overload: an EMPTY builder that has merely preallocated.
        Some(Value::Int(n)) => (Vec::new(), n.max(0) as usize),
        Some(v) => {
            let units: Vec<u16> = kotlin_string(&v).encode_utf16().collect();
            let cap = units.len() + BUILDER_SLACK;
            (units, cap)
        }
        None => (Vec::new(), BUILDER_SLACK),
    };
    alloc(HeapObj::Builder { units, cap })
}

/// A builder's content, or `None` for any other receiver.
fn builder_units(v: &Value) -> Option<Vec<u16>> {
    with_obj(v, |o| match o {
        HeapObj::Builder { units, .. } => Some(units.clone()),
        _ => None,
    })
    .flatten()
}

/// A builder's length in code units, WITHOUT copying its content.
///
/// [`builder_units`] clones the whole buffer, and every `StringBuilder` member
/// used to go through it — including `append`, which then copied the entire
/// string it was appending to, once per call. That made building a string one
/// piece at a time quadratic: 25k / 50k / 100k / 200k appends of ten characters
/// took 0.18 s / 0.56 s / 2.08 s / 8.37 s, four times the work for twice the
/// input, where the JVM's `AbstractStringBuilder` is amortized constant.
/// Dispatch reads the length first and materializes a snapshot only in the two
/// arms that actually need the content.
fn builder_len(v: &Value) -> Option<usize> {
    with_obj(v, |o| match o {
        HeapObj::Builder { units, .. } => Some(units.len()),
        _ => None,
    })
    .flatten()
}

/// Rewrite a builder's content in place, growing its capacity to fit the
/// result. Answers `f`'s value, or `None` when `v` is not a builder.
fn edit_builder<T>(v: &Value, f: impl FnOnce(&mut Vec<u16>) -> T) -> Option<T> {
    with_obj_mut(v, |o| match o {
        HeapObj::Builder { units, cap } => {
            let out = f(units);
            *cap = builder_cap(*cap, units.len());
            Some(out)
        }
        _ => None,
    })
    .flatten()
}

/// `StringBuilder` members.
///
/// The mutating ones are here because they have no `String` counterpart, and
/// every one of them answers the RECEIVER so `sb.append(a).append(b)` keeps
/// building the same object. Everything else is inherited from `CharSequence`
/// and behaves identically on a `String`, so it delegates rather than being
/// written twice — `length`, `indexOf`, `substring`, `startsWith`, `first`,
/// `toList`, `count`, and the rest all resolve through [`kt_method`] on a
/// snapshot of the content.
/// `StringIndexOutOfBoundsException` for a SINGLE index — `s[i]`, `s.get(i)`,
/// `sb.deleteCharAt(i)`, `sb.setCharAt(i, c)`.
///
/// The wording is a property of the JDK the program runs on, not of Kotlin:
/// `String` and `AbstractStringBuilder` route their bounds checks through
/// `Preconditions.outOfBounds` from JDK 21 on, and printed a per-call-site
/// message before that. JDK 17 answers `index 9, length 3` here where JDK 21
/// and JDK 26 both answer `Index 9 out of bounds for length 3`, verified on
/// this machine's Corretto 17.0.4.1, Homebrew 21.0.12 and Homebrew 26.0.2.
///
/// kotlinrs targets the CURRENT wording, which is also the only choice that is
/// self-consistent: `Double.toString` here is the shortest-representation
/// algorithm JDK 19 introduced, so a kotlinrs that also spoke JDK 17's index
/// messages would be imitating a JVM that never existed.
fn sioobe_index(i: i64, len: usize) -> String {
    format!("java.lang.StringIndexOutOfBoundsException: Index {i} out of bounds for length {len}")
}

/// `StringIndexOutOfBoundsException` for a half-open RANGE — `substring`,
/// `subSequence`, `sb.insert`, `sb.delete`, `sb.replace`. See [`sioobe_index`]
/// for which JDK's wording this is and why.
fn sioobe_range(from: i64, to: i64, len: usize) -> String {
    format!(
        "java.lang.StringIndexOutOfBoundsException: \
         Range [{from}, {to}) out of bounds for length {len}"
    )
}

fn builder_method(
    vm: &mut VM,
    recv: &Value,
    len: usize,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    /// The receiver's content, copied.
    ///
    /// Only the two arms below need it — `toString`, and the delegation of
    /// every inherited `CharSequence` member to [`kt_method`] on a snapshot.
    /// Every mutating member reaches the buffer through `edit_builder`, which
    /// borrows it, and reads nothing from here but `len`. Taking the copy per
    /// arm rather than per call is what makes `append` amortized constant; see
    /// [`builder_len`].
    fn content(recv: &Value) -> Vec<u16> {
        builder_units(recv).unwrap_or_default()
    }
    /// The JVM's SINGLE-INDEX diagnostic — `charAt`, `deleteCharAt`,
    /// `setCharAt`. See [`sioobe_index`] for why the wording is the one it is.
    fn oob(i: i64, len: usize) -> String {
        sioobe_index(i, len)
    }
    /// The JVM's RANGE diagnostic — `insert`, `delete`, `replace`, `substring`.
    /// The two forms are separate messages, not one message with a different
    /// noun: a range names both bounds, a single index names one.
    fn oob_range(from: i64, to: i64, len: usize) -> String {
        sioobe_range(from, to, len)
    }
    /// A member argument as the code units `String.valueOf` would append.
    ///
    /// Rendered up front, NOT inside the mutation closure below: an argument
    /// that is itself a heap object (`sb.append(listOf(1, 2))`) reads the heap
    /// to stringify, and the mutation already holds it borrowed.
    fn arg_units(args: &[Value], i: usize) -> Vec<u16> {
        args.get(i)
            .map(kotlin_string)
            .unwrap_or_default()
            .encode_utf16()
            .collect()
    }
    let int_arg = |i: usize| args.get(i).map(|v| v.to_int()).unwrap_or(0);
    // A member that mutates answers the receiver, so its arm only has to say
    // what changed.
    let chained = |f: &mut dyn FnMut(&mut Vec<u16>)| {
        edit_builder(recv, |u| f(u));
        Ok(recv.clone())
    };
    match name {
        "toString" => Ok(Value::str(utf16_to_string(&content(recv)))),
        // `StringBuilder` does not override `equals`/`hashCode`, so both are
        // `Object`'s — identity, NOT the content two equal-looking builders
        // share. Delegating them to the `String` snapshot would quietly make
        // `StringBuilder("ab") == StringBuilder("ab")` true.
        "equals" => Ok(Value::Bool(args.first().is_some_and(|o| value_eq(recv, o)))),
        "hashCode" => Ok(Value::Int(hash_vm(vm, recv, false) as i64)),
        "append" | "appendLine" => {
            let mut add = arg_units(args, 0);
            if name == "appendLine" {
                add.push(b'\n' as u16);
            }
            chained(&mut |u| u.extend_from_slice(&add))
        }
        "insert" => {
            let at = int_arg(0);
            if at < 0 || at as usize > len {
                return Err(oob_range(at, len as i64, len));
            }
            let ins = arg_units(args, 1);
            chained(&mut |u| {
                u.splice(at as usize..at as usize, ins.clone());
            })
        }
        // `appendRange(csq, start, end)` / `insertRange(index, csq, start, end)`
        // take a HALF-OPEN slice of the argument rather than all of it. The
        // bounds are the argument's, not the receiver's, so they are checked
        // against its length — a distinction the shared `oob` above cannot make
        // for us.
        "appendRange" | "insertRange" => {
            let inserting = name == "insertRange";
            let at = if inserting { int_arg(0) } else { len as i64 };
            if at < 0 || at as usize > len {
                return Err(oob_range(at, len as i64, len));
            }
            let src = arg_units(args, usize::from(inserting));
            let (from, to) = (
                int_arg(1 + usize::from(inserting)),
                int_arg(2 + usize::from(inserting)),
            );
            // The ARGUMENT's bounds fault as a plain `IndexOutOfBoundsException`
            // — `Preconditions.checkFromToIndex` on the source `CharSequence`,
            // not the `StringIndex…` subclass the receiver's own bounds raise.
            if from < 0 || to > src.len() as i64 || from > to {
                return Err(format!(
                    "java.lang.IndexOutOfBoundsException: \
                     Range [{from}, {to}) out of bounds for length {}",
                    src.len()
                ));
            }
            let slice = src[from as usize..to as usize].to_vec();
            chained(&mut |u| {
                u.splice(at as usize..at as usize, slice.clone());
            })
        }
        // `deleteAt` is `kotlin.text`'s spelling of `deleteCharAt`, and
        // `deleteRange` of `delete` — both are `StringBuilder` extensions that
        // forward to the JVM member, so they fault identically.
        "deleteCharAt" | "deleteAt" => {
            let at = int_arg(0);
            if at < 0 || at as usize >= len {
                return Err(oob(at, len));
            }
            chained(&mut |u| {
                u.remove(at as usize);
            })
        }
        // `delete`/`replace` CLAMP their end to the length rather than
        // throwing — `StringBuilder("abc").delete(1, 99)` is `a` — but still
        // reject a start outside the sequence. Only the THREE-argument
        // `replace(start, end, str)` is the builder's own; `replace(old, new)`
        // and `replace(regex, …)` are `CharSequence` extensions answering a
        // new `String`, and fall through to the delegation below.
        "delete" | "deleteRange" | "replace" if name != "replace" || args.len() == 3 => {
            // The JVM clamps `end` to the length BEFORE checking, so the bound
            // the diagnostic reports is the clamped one: `delete(9, 10)` on a
            // 5-unit builder says `Range [9, 5)`, not `Range [9, 10)`.
            let (start, end) = (int_arg(0), int_arg(1).min(len as i64));
            if start < 0 || start > end {
                return Err(oob_range(start, end, len));
            }
            let (start, end) = (start as usize, end as usize);
            let with = if name == "replace" {
                arg_units(args, 2)
            } else {
                Vec::new()
            };
            chained(&mut |u| {
                u.splice(start..end, with.clone());
            })
        }
        // The JVM reverses code units but keeps each surrogate PAIR facing
        // forward, so `"a😀b"` reverses to `"b😀a"` and not to two broken
        // halves. Reversing twice and swapping the halves back is exactly what
        // `AbstractStringBuilder.reverse` does.
        "reverse" => chained(&mut |u| {
            u.reverse();
            let mut i = 0;
            while i + 1 < u.len() {
                // Reversing put each pair back to front, as `[low, high]`.
                if (0xDC00..0xE000).contains(&u[i]) && (0xD800..0xDC00).contains(&u[i + 1]) {
                    u.swap(i, i + 1);
                    i += 2;
                } else {
                    i += 1;
                }
            }
        }),
        // `clear()` is `kotlin.text`'s builder-returning spelling of
        // `setLength(0)`; `setLength` itself answers `Unit` and PADS with NUL
        // when it grows.
        "clear" => chained(&mut |u| u.clear()),
        "setLength" => {
            let n = int_arg(0);
            // The one bounds check `AbstractStringBuilder` did NOT move onto
            // `Preconditions` in JDK 21: `setLength` still raises its own
            // hand-written message, identical on JDK 17 and JDK 26.
            if n < 0 {
                return Err(format!(
                    "java.lang.StringIndexOutOfBoundsException: String index out of range: {n}"
                ));
            }
            edit_builder(recv, |u| u.resize(n as usize, 0));
            Ok(Value::Undef)
        }
        "setCharAt" => {
            let at = int_arg(0);
            if at < 0 || at as usize >= len {
                return Err(oob(at, len));
            }
            let c = args
                .get(1)
                .and_then(char_code)
                .unwrap_or_else(|| int_arg(1)) as u16;
            edit_builder(recv, |u| u[at as usize] = c);
            Ok(Value::Undef)
        }
        "capacity" => Ok(Value::Int(
            with_obj(recv, |o| match o {
                HeapObj::Builder { cap, .. } => *cap as i64,
                _ => 0,
            })
            .unwrap_or(0),
        )),
        "ensureCapacity" | "trimToSize" => {
            let want = if name == "trimToSize" {
                len
            } else {
                int_arg(0).max(0) as usize
            };
            with_obj_mut(recv, |o| {
                if let HeapObj::Builder { cap, .. } = o {
                    *cap = if name == "trimToSize" {
                        len
                    } else {
                        builder_cap(*cap, want)
                    };
                }
            });
            Ok(Value::Undef)
        }
        _ => kt_method(vm, &Value::str(utf16_to_string(&content(recv))), name, args)
            .map_err(|e| e.replace("on String", "on StringBuilder")),
    }
}

/// `DoubleStream.sum()`, ported from JDK 21's `DoublePipeline.sum`: Kahan
/// summation through `Collectors.sumWithCompensation`, a simple sum alongside,
/// and `Collectors.computeFinalSum`, which prefers the simple sum only when
/// the compensated one went NaN from infinities of one sign.
fn double_stream_sum(items: &[Value]) -> f64 {
    let (mut sum, mut neg_low, mut simple) = (0.0f64, 0.0f64, 0.0f64);
    for v in items {
        let d = v.to_float();
        let tmp = d - neg_low;
        let velvel = sum + tmp;
        neg_low = (velvel - sum) - tmp;
        sum = velvel;
        simple += d;
    }
    let tmp = sum - neg_low;
    if tmp.is_nan() && simple.is_infinite() {
        simple
    } else {
        tmp
    }
}

/// The `java.util.NavigableMap`/`NavigableSet` members of a SORTED map or set
/// (`sortedMapOf`, `TreeMap`, `sortedSetOf`, `TreeSet`), or `None` for any
/// other receiver or name.
///
/// Ported from `java.util.TreeMap`/`TreeSet`. The range members (`headMap`,
/// `tailSet`, `descendingMap`, …) answer VIEWS: each keeps the source's
/// comparator (a descending one iterates in reverse) and is recomputed from
/// the source by [`refresh_sorted_view`] when the source has been written
/// since, at the next use that can run a comparator.
fn sorted_nav_method(
    vm: &mut VM,
    recv: &Value,
    name: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    if order_of(recv) != Some(CollOrder::Sorted) {
        return None;
    }
    let is_map = with_obj(recv, |o| matches!(o, HeapObj::Map(_)))?;
    let known = if is_map {
        matches!(
            (name, args.len()),
            ("firstKey" | "lastKey" | "firstEntry" | "lastEntry", 0)
                | ("pollFirstEntry" | "pollLastEntry" | "descendingMap", 0)
                | ("navigableKeySet" | "descendingKeySet", 0)
                | ("floorKey" | "ceilingKey" | "higherKey" | "lowerKey", 1)
                | (
                    "floorEntry" | "ceilingEntry" | "higherEntry" | "lowerEntry",
                    1
                )
                | ("headMap" | "tailMap", 1 | 2)
                | ("subMap", 2 | 4)
        )
    } else {
        matches!(
            (name, args.len()),
            ("pollFirst" | "pollLast" | "descendingSet", 0)
                | ("floor" | "ceiling" | "higher" | "lower", 1)
                | ("headSet" | "tailSet", 1 | 2)
                | ("subSet", 2 | 4)
        )
    };
    if !known {
        return None;
    }
    ensure_ordered(vm, recv);
    let out = sorted_nav(vm, recv, is_map, name, args);
    if let Ok(view @ Value::Obj(id)) = &out {
        if sorted_range_member(name) {
            track_view(view, recv);
            SORTED_VIEWS.with(|t| {
                t.borrow_mut()
                    .insert(*id, (recv.clone(), name.to_string(), args.to_vec()))
            });
        }
    }
    Some(out)
}

/// The navigable members that answer a VIEW of their receiver.
fn sorted_range_member(name: &str) -> bool {
    matches!(
        name,
        "headMap"
            | "tailMap"
            | "subMap"
            | "headSet"
            | "tailSet"
            | "subSet"
            | "descendingMap"
            | "descendingSet"
            | "navigableKeySet"
            | "descendingKeySet"
    )
}

/// A range view's recipe: `(source, member, arguments)`.
type SortedRange = (Value, String, Vec<Value>);

thread_local! {
    /// A sorted-collection range view → `(source, member, arguments)`: what
    /// [`refresh_sorted_view`] recomputes it from.
    static SORTED_VIEWS: RefCell<std::collections::HashMap<u32, SortedRange>> =
        RefCell::new(std::collections::HashMap::new());
}

/// A write through a sorted range view (`headSet`, `subMap`, `descendingSet`,
/// …), applied to its source as the JDK's views apply it: `add`/`put` of a key
/// outside the range is refused with `IllegalArgumentException: key out of
/// range` and leaves the source as it was, `remove` of one outside it is a
/// no-op, and `clear` removes the range. `None` for anything else.
fn sorted_view_write(
    vm: &mut VM,
    view: &Value,
    name: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    let Value::Obj(id) = view else { return None };
    let (source, member, _) = SORTED_VIEWS.with(|t| t.borrow().get(id).cloned())?;
    if matches!(member.as_str(), "navigableKeySet" | "descendingKeySet") {
        return None;
    }
    let out = match (name, args) {
        ("add" | "put", [key, ..]) => {
            let had = contains_value(vm, &source, key, false);
            let r = match kt_method(vm, &source, name, args) {
                Ok(r) => r,
                Err(e) => return Some(Err(e)),
            };
            refresh_sorted_view(vm, view);
            if !contains_value(vm, view, key, false) {
                if !had {
                    let _ = kt_method(vm, &source, "remove", std::slice::from_ref(key));
                    refresh_sorted_view(vm, view);
                }
                return Some(Err(
                    "java.lang.IllegalArgumentException: key out of range".to_string()
                ));
            }
            Ok(r)
        }
        ("remove", [key]) => {
            if contains_value(vm, view, key, false) {
                kt_method(vm, &source, "remove", args)
            } else if with_obj(view, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false) {
                Ok(Value::Undef)
            } else {
                Ok(Value::Bool(false))
            }
        }
        ("clear", []) => {
            for key in list_snapshot(view).unwrap_or_default() {
                let key = match with_obj(&key, |o| match o {
                    HeapObj::Entry(k, _) => Some(k.clone()),
                    _ => None,
                })
                .flatten()
                {
                    Some(k) => k,
                    None => key,
                };
                if let Err(e) = kt_method(vm, &source, "remove", std::slice::from_ref(&key)) {
                    return Some(Err(e));
                }
            }
            Ok(unit_value())
        }
        _ => return None,
    };
    refresh_sorted_view(vm, view);
    Some(out)
}

/// Recompute `v`, when it is a sorted-collection range view whose source was
/// written since it was last computed. It needs the VM because a comparator
/// can be user code, so it runs at the uses that hold one — a member call,
/// rendering, `in`, a `for` — rather than in [`refresh_view`].
fn refresh_sorted_view(vm: &mut VM, v: &Value) {
    let Value::Obj(id) = v else { return };
    let Some((source, name, args)) = SORTED_VIEWS.with(|t| t.borrow().get(id).cloned()) else {
        return;
    };
    let Value::Obj(src) = source else { return };
    refresh_sorted_view(vm, &source);
    let now = backing_writes(src);
    if VIEW_SEEN.with(|t| t.borrow().get(id).copied()) == Some(now) {
        return;
    }
    ensure_ordered(vm, &source);
    let is_map = with_obj(&source, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false);
    if let Ok(fresh) = sorted_nav(vm, &source, is_map, &name, &args) {
        let content = with_obj(&fresh, |o| match o {
            HeapObj::Map(e) => Some(HeapObj::Map(e.clone())),
            HeapObj::Set(items) => Some(HeapObj::Set(items.clone())),
            _ => None,
        })
        .flatten();
        if let Some(content) = content {
            with_obj_mut(v, |o| *o = content);
            invalidate_key_index(v);
        }
    }
    VIEW_SEEN.with(|t| t.borrow_mut().insert(*id, now));
}

/// [`sorted_nav_method`] once the receiver is known to answer `name`.
fn sorted_nav(
    vm: &mut VM,
    recv: &Value,
    is_map: bool,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    let entries: Vec<(Value, Value)> = with_obj(recv, |o| match o {
        HeapObj::Map(e) => e.clone(),
        HeapObj::Set(items) => items.iter().map(|k| (k.clone(), Value::Undef)).collect(),
        _ => Vec::new(),
    })
    .unwrap_or_default();
    let cmp = comparator_of(recv);
    let order = |vm: &mut VM, a: &Value, b: &Value| -> Result<i64, String> {
        match &cmp {
            Some(c) => compare_with(vm, c, a, b),
            None => Ok(value_cmp(a, b) as i64),
        }
    };
    // What one position answers: the key, the entry, or the set element.
    let answer = |i: Option<usize>, entry: bool| match i {
        None => Value::Undef,
        Some(i) if entry => alloc(HeapObj::Entry(entries[i].0.clone(), entries[i].1.clone())),
        Some(i) => entries[i].0.clone(),
    };
    // A fresh sorted collection over `picked`, keeping the source's
    // comparator; or, `descending`, an insertion-ordered one in reverse.
    let rebuild = |vm: &mut VM, picked: Vec<(Value, Value)>, set: bool, descending: bool| {
        let v = if set {
            alloc(HeapObj::Set(picked.into_iter().map(|(k, _)| k).collect()))
        } else {
            alloc(HeapObj::Map(picked))
        };
        if descending {
            with_obj_mut(&v, |o| match o {
                HeapObj::Map(e) => e.reverse(),
                HeapObj::Set(items) => items.reverse(),
                _ => {}
            });
        } else {
            set_order(vm, &v, CollOrder::Sorted);
            record_comparator(&v, comparator_of(recv));
        }
        v
    };
    let entry_form = name.ends_with("Entry");
    match name {
        "firstKey" | "lastKey" if entries.is_empty() => {
            Err("java.util.NoSuchElementException".to_string())
        }
        "firstKey" | "firstEntry" => Ok(answer((!entries.is_empty()).then_some(0), entry_form)),
        "lastKey" | "lastEntry" => Ok(answer(entries.len().checked_sub(1), entry_form)),
        "pollFirstEntry" | "pollLastEntry" | "pollFirst" | "pollLast" => {
            let i = if name.contains("First") {
                (!entries.is_empty()).then_some(0)
            } else {
                entries.len().checked_sub(1)
            };
            let out = answer(i, is_map);
            if let Some(i) = i {
                with_obj_mut(recv, |o| match o {
                    HeapObj::Map(e) => {
                        e.remove(i);
                    }
                    HeapObj::Set(items) => {
                        items.remove(i);
                    }
                    _ => {}
                });
                invalidate_key_index(recv);
            }
            Ok(out)
        }
        "floorKey" | "floorEntry" | "floor" | "lowerKey" | "lowerEntry" | "lower" => {
            // The LAST position at or below (strictly below, for `lower`).
            let strict = name.starts_with("lower");
            let mut hit = None;
            for (i, (k, _)) in entries.iter().enumerate() {
                let c = order(vm, k, &args[0])?;
                if c < 0 || (c == 0 && !strict) {
                    hit = Some(i);
                } else {
                    break;
                }
            }
            Ok(answer(hit, entry_form))
        }
        "ceilingKey" | "ceilingEntry" | "ceiling" | "higherKey" | "higherEntry" | "higher" => {
            // The FIRST position at or above (strictly above, for `higher`).
            let strict = name.starts_with("higher");
            let mut hit = None;
            for (i, (k, _)) in entries.iter().enumerate() {
                let c = order(vm, k, &args[0])?;
                if c > 0 || (c == 0 && !strict) {
                    hit = Some(i);
                    break;
                }
            }
            Ok(answer(hit, entry_form))
        }
        "headMap" | "headSet" | "tailMap" | "tailSet" | "subMap" | "subSet" => {
            // `(bound, inclusive)` at each end; `head` defaults to exclusive,
            // `tail` and a `sub` start to inclusive, a `sub` end to exclusive.
            let flag = |v: &Value| matches!(v, Value::Bool(true));
            let (lo, hi) = match (name, args) {
                ("headMap" | "headSet", [to]) => (None, Some((to, false))),
                ("headMap" | "headSet", [to, inc]) => (None, Some((to, flag(inc)))),
                ("tailMap" | "tailSet", [from]) => (Some((from, true)), None),
                ("tailMap" | "tailSet", [from, inc]) => (Some((from, flag(inc))), None),
                (_, [from, to]) => (Some((from, true)), Some((to, false))),
                (_, [from, fi, to, ti]) => (Some((from, flag(fi))), Some((to, flag(ti)))),
                _ => (None, None),
            };
            if let (Some((from, _)), Some((to, _))) = (lo, hi) {
                if order(vm, from, to)? > 0 {
                    return Err("java.lang.IllegalArgumentException: fromKey > toKey".to_string());
                }
            }
            let mut picked = Vec::new();
            for (k, v) in &entries {
                let above = match lo {
                    Some((from, inc)) => {
                        let c = order(vm, k, from)?;
                        c > 0 || (c == 0 && inc)
                    }
                    None => true,
                };
                let below = match hi {
                    Some((to, inc)) => {
                        let c = order(vm, k, to)?;
                        c < 0 || (c == 0 && inc)
                    }
                    None => true,
                };
                if above && below {
                    picked.push((k.clone(), v.clone()));
                }
            }
            Ok(rebuild(vm, picked, !is_map, false))
        }
        "descendingMap" => Ok(rebuild(vm, entries, false, true)),
        "descendingSet" | "descendingKeySet" => Ok(rebuild(vm, entries, true, true)),
        "navigableKeySet" => Ok(rebuild(vm, entries, true, false)),
        _ => Err(format!("unresolved reference: {name}")),
    }
}

/// `v` in `radix` as the JDK's unsigned `toUnsignedString(v, radix)` writes
/// it: lowercase digits, and a radix outside `2..=36` read as 10.
fn unsigned_radix(mut v: u64, radix: i64) -> String {
    let radix = if (2..=36).contains(&radix) {
        radix as u64
    } else {
        10
    };
    let mut digits = Vec::new();
    loop {
        digits.push(std::char::from_digit((v % radix) as u32, radix as u32).unwrap_or('0'));
        v /= radix;
        if v == 0 {
            break;
        }
    }
    digits.iter().rev().collect()
}

/// The `java.lang.Integer` / `java.lang.Long` statics that have no Kotlin
/// member to be rewritten onto, as `#int…` / `#long…` members on the first
/// argument (see the compiler's qualified-call lowering). Each reads the
/// receiver at the class's own width — 32 or 64 bits — and the unsigned
/// family reinterprets that pattern, as the JDK does.
fn jdk_integral_static(recv: &Value, name: &str, args: &[Value]) -> Option<Result<Value, String>> {
    // The IEEE bit views. `toBits` canonicalizes NaN (`doubleToLongBits`),
    // `toRawBits` keeps the payload; a `Float` reads its 32-bit pattern.
    match name {
        "#doubletoBits" | "#doubletoRawBits" => {
            let x = recv.to_float();
            let bits = if name == "#doubletoBits" && x.is_nan() {
                0x7ff8_0000_0000_0000
            } else {
                x.to_bits()
            };
            return Some(Ok(Value::Int(bits as i64)));
        }
        "#floattoBits" | "#floattoRawBits" => {
            let x = f32_box(recv).unwrap_or_else(|| recv.to_float() as f32);
            let bits = if name == "#floattoBits" && x.is_nan() {
                0x7fc0_0000
            } else {
                x.to_bits()
            };
            return Some(Ok(Value::Int(bits as i32 as i64)));
        }
        "#doublefromBits" => return Some(Ok(Value::Float(f64::from_bits(num_i64(recv) as u64)))),
        "#floatfromBits" => {
            let x = f32::from_bits(num_i64(recv) as i32 as u32);
            return Some(Ok(Value::Float(f64::from(x))));
        }
        _ => {}
    }
    let (op, wide) = match (name.strip_prefix("#int"), name.strip_prefix("#long")) {
        (Some(op), _) => (op, false),
        (_, Some(op)) => (op, true),
        _ => return None,
    };
    if !matches!(
        op,
        "reverse"
            | "reverseBytes"
            | "signum"
            | "toUnsignedString"
            | "toUnsignedLong"
            | "divideUnsigned"
            | "remainderUnsigned"
            | "compareUnsigned"
            | "hashCode"
    ) {
        return None;
    }
    let n = num_i64(recv);
    // The operand as the class's unsigned pattern, widened to 64 bits.
    let unsigned = |v: i64| {
        if wide {
            v as u64
        } else {
            v as i32 as u32 as u64
        }
    };
    let arg = |i: usize| args.get(i).map(num_i64);
    let int = |v: i64| Value::Int(if wide { v } else { v as i32 as i64 });
    Some(Ok(match op {
        "reverse" if wide => Value::Int(n.reverse_bits()),
        "reverse" => Value::Int((n as i32).reverse_bits() as i64),
        "reverseBytes" if wide => Value::Int(n.swap_bytes()),
        "reverseBytes" => Value::Int((n as i32).swap_bytes() as i64),
        "signum" => Value::Int(n.signum()),
        "toUnsignedString" => Value::str(unsigned_radix(unsigned(n), arg(0).unwrap_or(10))),
        "toUnsignedLong" if !wide => Value::Int(unsigned(n) as i64),
        "divideUnsigned" | "remainderUnsigned" => {
            let d = arg(0).map(unsigned)?;
            if d == 0 {
                return Some(Err("java.lang.ArithmeticException: / by zero".to_string()));
            }
            let q = if op == "divideUnsigned" {
                unsigned(n) / d
            } else {
                unsigned(n) % d
            };
            int(q as i64)
        }
        "compareUnsigned" => {
            let other = arg(0).map(unsigned)?;
            Value::Int(match unsigned(n).cmp(&other) {
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            })
        }
        "hashCode" if wide => Value::Int(((n ^ ((n as u64) >> 32) as i64) as i32) as i64),
        "hashCode" => Value::Int(n as i32 as i64),
        _ => return None,
    }))
}

/// A member call. The collection members declared to answer `Unit` — whose
/// host bodies answer the absent value — answer `kotlin.Unit` itself, so
/// `println(xs.clear())` prints it as the JVM does.
fn kt_method(vm: &mut VM, recv: &Value, name: &str, args: &[Value]) -> Result<Value, String> {
    if let Some((map, default)) = default_map_of(recv) {
        return match (name, args) {
            ("getValue", [k]) => match key_position(vm, &map, k) {
                Some(_) => kt_method(vm, &map, "get", args),
                None => invoke_closure(vm, &default, args),
            },
            ("withDefault", [d]) => Ok(with_default(&map, d)),
            _ => kt_method(vm, &map, name, args),
        };
    }
    if name == "withDefault"
        && args.len() == 1
        && with_obj(recv, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false)
    {
        return Ok(with_default(recv, &args[0]));
    }
    let unit = matches!(
        (name, args.len()),
        (
            "clear" | "sort" | "sortDescending" | "reverse" | "shuffle" | "putAll",
            _
        ) | ("fill", _)
            | ("add", 2)
    );
    comod_check(recv)?;
    refresh_sorted_view(vm, recv);
    if let Some(r) = sorted_view_write(vm, recv, name, args) {
        return r;
    }
    let before = mod_len(recv);
    let out = kt_method_inner(vm, recv, name, args);
    note_mod(recv, name, before);
    match out {
        Ok(Value::Undef) if unit => Ok(unit_value()),
        other => other,
    }
}

fn kt_method_inner(vm: &mut VM, recv: &Value, name: &str, args: &[Value]) -> Result<Value, String> {
    note_op(name, recv, args.len());
    if let Some(r) = unsigned_member(recv, name, args) {
        return r;
    }
    if let Some(r) = big_member(recv, name, args) {
        return r;
    }
    // An `Iterable` user object with no static type: the member runs over the
    // elements its iterator yields, unless the class declares the member.
    if !matches!(
        name,
        "iterator" | "hasNext" | "next" | "toString" | "equals" | "hashCode"
    ) {
        let declared = instance_tag(recv)
            .is_some_and(|t| OPER_SUBS.with(|s| s.borrow().contains_key(&(t, name.to_string()))));
        if !declared {
            if let Some(items) = drain_user_iterable(vm, recv) {
                let list = alloc(HeapObj::List(items?));
                return kt_method(vm, &list, name, args);
            }
        }
    }
    if let Some(r) = jdk_integral_static(recv, name, args) {
        return r;
    }
    // `ArrayList(initialCapacity)`, the capacity being the receiver.
    if name == "#arrayListCapacity" {
        let cap = num_i64(recv);
        if cap < 0 {
            return Err(format!(
                "java.lang.IllegalArgumentException: Illegal Capacity: {cap}"
            ));
        }
        return Ok(alloc(HeapObj::List(Vec::new())));
    }
    // `CharCategory.NAME`, the qualifier dropped by the compiler and the
    // constant's name the receiver.
    // `UIntArray(n)` built by `Array(n) { 0u }`: retagged as the unsigned
    // array class the call named.
    if name == "#unsignedArray" {
        let class = args.first().map(|a| a.to_str()).unwrap_or_default();
        with_obj_mut(recv, |o| {
            if let HeapObj::Array { desc, .. } = o {
                *desc = class;
            }
        });
        return Ok(recv.clone());
    }
    if name == "#charCategory" {
        let want = recv.to_str();
        return match CHAR_CATEGORIES
            .iter()
            .position(|(n, _, _)| *n == want.as_str())
        {
            Some(i) => Ok(char_category(i)),
            None => Err(format!("unresolved reference: CharCategory.{want}")),
        };
    }
    // The `content…` members are declared on the NULLABLE array receiver:
    // `null.contentHashCode()` is `0`, its `toString` forms are `null`.
    if matches!(recv, Value::Undef) && args.is_empty() {
        match name {
            "contentHashCode" | "contentDeepHashCode" => return Ok(Value::Int(0)),
            "contentToString" | "contentDeepToString" => return Ok(Value::str("null")),
            _ => {}
        }
    }
    // `contentDeepHashCode()` is `java.util.Arrays.deepHashCode`: a nested
    // array folds by ITS content, recursively, where `contentHashCode` takes
    // the nested array's identity hash.
    if name == "contentDeepHashCode" && args.is_empty() && array_items(recv).is_some() {
        fn deep(v: &Value) -> i32 {
            match array_items(v) {
                Some((desc, items)) if desc.starts_with("[L") || desc.is_empty() => items
                    .iter()
                    .fold(1i32, |h, x| h.wrapping_mul(31).wrapping_add(deep_elem(x))),
                Some((desc, items)) => array_content_hash(&desc, &items),
                None => value_hash(v, false),
            }
        }
        fn deep_elem(x: &Value) -> i32 {
            if array_items(x).is_some() {
                deep(x)
            } else {
                value_hash(x, false)
            }
        }
        return Ok(Value::Int(deep(recv) as i64));
    }
    // `seq.constrainOnce()` — a NEW sequence over the same source that allows
    // one traversal; the receiver itself stays re-iterable.
    if name == "constrainOnce" && args.is_empty() {
        let fresh = match gen_parts(recv) {
            Some((block, items, seed, step, stages)) => Some(HeapObj::Gen {
                block,
                items,
                seed,
                step,
                stages,
            }),
            None if is_sequence_view(recv) => list_snapshot(recv).map(|items| HeapObj::Gen {
                block: None,
                items: Some(items),
                seed: None,
                step: Value::Undef,
                stages: Vec::new(),
            }),
            None => None,
        };
        if let Some(obj) = fresh {
            let gen = alloc(obj);
            constrain_once(&gen);
            return Ok(gen);
        }
    }
    if let Some(r) = random_method(recv, name, args) {
        return r;
    }
    if let Some(r) = jrandom_method(recv, name, args) {
        return r;
    }
    // `java.util.Random(seed)`, the seed being the receiver; `null` for the
    // unseeded constructor, which the JDK seeds from the clock.
    if name == "#jrandomNew" {
        let seed = match recv {
            Value::Undef => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as i64),
            v => num_i64(v),
        };
        return Ok(jrandom_new(seed));
    }
    if let Some(r) = regex_method(vm, recv, name, args) {
        return r;
    }
    if name == "get" && args.len() == 1 {
        if let Some(r) = named_group(recv, &args[0]) {
            return r;
        }
    }
    // `Comparator.compare(a, b)` on a comparator value — one `compareBy` built,
    // or a two-argument lambda standing in for one (`String.CASE_INSENSITIVE_ORDER`,
    // `Comparator { a, b -> … }`).
    if name == "compare"
        && args.len() == 2
        && (comparator_keys(recv).is_some() || closure_meta(recv).is_some())
    {
        return Ok(Value::Int(compare_with(vm, recv, &args[0], &args[1])?));
    }
    if let Some(r) = sorted_nav_method(vm, recv, name, args) {
        return r;
    }
    // `DoubleStream.sum()` over the lowered pipeline (see the compiler's
    // `lower_java_streams`).
    if name == "#doubleStreamSum" && args.is_empty() {
        let items = match gen_parts(recv) {
            Some(_) => gen_pull(vm, recv, None)?,
            None => as_iterable(recv).unwrap_or_default(),
        };
        return Ok(Value::Float(double_stream_sum(&items)));
    }
    // `Comparator`'s composition members, answering a NEW comparator whose
    // steps run in order until one is non-zero: `reversed()` (the JDK's
    // `Collections.reverseOrder(cmp)`, which swaps the operands),
    // `then`/`thenComparing(cmp)` and `thenDescending(cmp)` (a tiebreak by a
    // whole comparator, the latter reversed). `thenComparing` with a
    // one-argument key extractor is a key step, decided per step at compare
    // time.
    if is_comparator(recv) {
        let step = match (name, args) {
            ("reversed", []) => Some((recv.clone(), true)),
            ("then" | "thenComparing", [c]) => Some((c.clone(), false)),
            ("thenDescending", [c]) => Some((c.clone(), true)),
            _ => None,
        };
        if let Some(step) = step {
            let mut chain = if name == "reversed" {
                Vec::new()
            } else {
                comparator_keys(recv).unwrap_or_else(|| vec![(recv.clone(), false)])
            };
            chain.push(step);
            return Ok(alloc(HeapObj::Comparator(chain)));
        }
    }
    // The two nullable-receiver extensions whose answer is a function of the
    // VALUE, so they resolve ahead of every kind-specific table: a `null`
    // receiver is `true` for both, and a present one asks its own emptiness.
    // `orEmpty`, the third of the family, is NOT here — its answer for a `null`
    // receiver depends on the receiver's declared type (`""` for a `String?`,
    // `[]` for a `List?`), which the value cannot supply, so the compiler
    // lowers it instead.
    if args.is_empty() && matches!(name, "isNullOrEmpty" | "isNullOrBlank") {
        if matches!(recv, Value::Undef) {
            return Ok(Value::Bool(true));
        }
        if let Value::Str(s) = recv {
            return Ok(Value::Bool(if name == "isNullOrBlank" {
                s.chars().all(|c| c.is_whitespace())
            } else {
                s.is_empty()
            }));
        }
        // `isNullOrEmpty` is also declared over collections; `isNullOrBlank` is
        // `CharSequence`-only, so a collection receiver falls through to the
        // ordinary unresolved-reference diagnostic.
        if name == "isNullOrEmpty" {
            if let Some(n) = iter_len(recv) {
                return Ok(Value::Bool(n == 0));
            }
        }
    }
    // `String?.toBoolean()` is `parseBoolean`: true only for `true` in any
    // case, and a `null` receiver is `false`.
    if name == "toBoolean" && args.is_empty() {
        match recv {
            Value::Undef => return Ok(Value::Bool(false)),
            Value::Str(s) => return Ok(Value::Bool(s.eq_ignore_ascii_case("true"))),
            _ => {}
        }
    }
    if let (Value::Str(s), true) = (recv, args.is_empty()) {
        match name {
            "toBooleanStrict" => {
                return match s.as_str() {
                    "true" => Ok(Value::Bool(true)),
                    "false" => Ok(Value::Bool(false)),
                    _ => Err(format!(
                        "java.lang.IllegalArgumentException: The string doesn't represent a boolean value: {s}"
                    )),
                };
            }
            "toBooleanStrictOrNull" => {
                return Ok(match s.as_str() {
                    "true" => Value::Bool(true),
                    "false" => Value::Bool(false),
                    _ => Value::Undef,
                });
            }
            _ => {}
        }
    }
    // `contentEquals` is declared on the nullable `CharSequence?` and array
    // receivers alike: a `null` receiver equals only a `null` argument.
    if name == "contentEquals" && matches!(recv, Value::Undef) && !args.is_empty() {
        return Ok(Value::Bool(matches!(args[0], Value::Undef)));
    }
    // A boxed `Float` is a heap object, but its MEMBERS are a `Float`'s and not
    // a container's, so it unboxes here and takes the primitive path below.
    // `toString` is the exception: the whole point of the box is that this
    // receiver renders through `Float.toString`.
    // A boxed `Long`'s members are a `Long`'s, so it unboxes and takes the
    // primitive path. `hashCode` is the exception: `java.lang.Long.hashCode`
    // folds the two halves, which the `Int` arm below would not do at 64-bit
    // width. The compiler already appends the width for a statically-`Long`
    // receiver; this is the case where only the value knows.
    // A boxed `Byte`/`Short`'s members are its own: the conversion to its own
    // width keeps the box, `equals` compares boxes, and every other member is
    // the promoted `Int`'s.
    if let Some((bits, n)) = narrow_box(recv) {
        if name == "equals" && args.len() == 1 {
            return Ok(Value::Bool(value_eq(recv, &args[0])));
        }
        if args.is_empty() && name == if bits == 8 { "toByte" } else { "toShort" } {
            return Ok(recv.clone());
        }
        return kt_method(vm, &Value::Int(n), name, args);
    }
    if let Some(n) = i64_box(recv) {
        if name == "hashCode" && args.is_empty() {
            return Ok(Value::Int(int_hash(n, true) as i64));
        }
        if name == "equals" && args.len() == 1 {
            return Ok(Value::Bool(value_eq(recv, &args[0])));
        }
        if name == "toLong" && args.is_empty() {
            return Ok(recv.clone());
        }
        let unboxed = Value::Int(n);
        return kt_method(vm, &unboxed, name, args);
    }
    if let Some(f) = f32_box(recv) {
        if name == "toString" && args.is_empty() {
            return Ok(Value::str(format_float(f)));
        }
        if name == "toFloat" && args.is_empty() {
            return Ok(recv.clone());
        }
        // `java.lang.Float.hashCode` is `floatToIntBits`, which is not the
        // `Double` fold of the same magnitude: `1.0f` is `1065353216` where
        // `1.0` is `1072693248`.
        if name == "hashCode" && args.is_empty() {
            return Ok(Value::Int(f.to_bits() as i32 as i64));
        }
        if name == "equals" && args.len() == 1 {
            return Ok(Value::Bool(value_eq(recv, &args[0])));
        }
        let unboxed = Value::Float(f as f64);
        return kt_method(vm, &unboxed, name, args);
    }
    // A `Char` shares the `Value::Obj` variant with the heap but is not a heap
    // object, so its members resolve first.
    if let Some(code) = char_code(recv) {
        return char_method(code, name, args);
    }
    // Heap objects (List/Map/Pair/data-class members) dispatch through the heap.
    if let Value::Obj(_) = recv {
        // Most members read the collection AS A SEQUENCE — `keys`, `entries`,
        // `first`, `toList`, `toString`, `componentN`, every `…OrNull` — so a
        // `HashMap` left out of bucket order by a put is put back before the
        // dispatch. The exceptions are named rather than the rule, and the
        // asymmetry is deliberate: a name wrongly listed as order-agnostic
        // would answer in the wrong order, while one wrongly left off the list
        // only pays for a sort it did not need.
        if !order_agnostic_member(name) {
            ensure_ordered(vm, recv);
        }
        let from_sequence = is_sequence_view(recv);
        let size_before = mod_len(recv);
        let out = obj_method(vm, recv, name, args);
        // A DERIVED sequence is still a sequence. `Sequence.map`/`filter`/
        // `take`/`drop`/… are declared to answer a `Sequence`, so
        // `xs.asSequence().drop(1).first()` must still say `Sequence is empty.`
        // A materialized one is carried as a `List`, and without this the tag
        // stopped at the first derivation. The members that answer a
        // COLLECTION instead (`toList`, `toSet`, `toMutableList`, …) are
        // exactly the ones named here, so the rule is stated once.
        if from_sequence && sequence_preserving(name) {
            if let Ok(v) = &out {
                tag_sequence(v.clone());
            }
        }
        // A mutating member (`add`, `put`, `remove`, …) may have appended to a
        // collection that does not iterate in insertion order. Noting it here
        // rather than at each mutation keeps the ~10 mutating members from
        // having to remember to, and it is one set insert; the order itself is
        // restored by whichever reader next needs it. Only a change of size
        // can have moved anything: a `put` over an existing key does not.
        if size_before.is_none() || mod_len(recv) != size_before {
            mark_unordered(recv);
        }
        return out;
    }
    match (recv, name) {
        // ── kotlin.String ──
        (Value::Str(s), "length") => Ok(Value::Int(s.encode_utf16().count() as i64)),
        // `String.codePointCount(beginIndex, endIndex)` — the JDK member, over
        // UTF-16 indices: a surrogate PAIR inside the window counts once, a
        // lone surrogate (or a pair cut by the window) counts per unit. The
        // bounds check is `Preconditions.checkFromToIndex`, whose fault is a
        // plain `IndexOutOfBoundsException`, not the `String…` one.
        (Value::Str(s), "codePointCount") if args.len() == 2 => {
            let units: Vec<u16> = s.encode_utf16().collect();
            let (from, to) = (args[0].to_int(), args[1].to_int());
            let window = match (usize::try_from(from), usize::try_from(to)) {
                (Ok(b), Ok(e)) if b <= e && e <= units.len() => &units[b..e],
                _ => {
                    return Err(format!(
                        "java.lang.IndexOutOfBoundsException: \
                         Range [{from}, {to}) out of bounds for length {}",
                        units.len()
                    ))
                }
            };
            Ok(Value::Int(
                char::decode_utf16(window.iter().copied()).count() as i64,
            ))
        }
        (Value::Str(s), "uppercase" | "toUpperCase") => Ok(Value::str(s.to_uppercase())),
        (Value::Str(s), "lowercase" | "toLowerCase") => Ok(Value::str(s.to_lowercase())),
        // `trim()` is whitespace; `trim(vararg chars: Char)` is a character set.
        // Which one a call means is decided by whether it passed any argument —
        // the two overloads share a name and nothing else.
        (Value::Str(s), "trim") if args.is_empty() => {
            Ok(Value::str(kotlin_trim(s, true, true).to_string()))
        }
        (Value::Str(s), "trim") => Ok(Value::str(kotlin_trim_chars(
            s,
            &trim_char_set(args),
            true,
            true,
        ))),
        (Value::Str(s), "isEmpty") => Ok(Value::Bool(s.is_empty())),
        (Value::Str(s), "isNotEmpty") => Ok(Value::Bool(!s.is_empty())),
        (Value::Str(s), "isBlank") => Ok(Value::Bool(kotlin_trim(s, true, true).is_empty())),
        (Value::Str(s), "isNotBlank") => Ok(Value::Bool(!kotlin_trim(s, true, true).is_empty())),

        // Arg-taking `String` members. The argument is rendered through
        // `kotlin_string` so a `Char` (carried as an integer code unit) or a
        // number reads the way Kotlin would print it.
        // Every member from here to `lastIndexOf` has an `ignoreCase` overload.
        // The flag is not a comparison of two lowercased STRINGS: it folds each
        // CHARACTER to the key [`case_fold`] describes, which is why `"İ"` and
        // `"i"` match (their full lowercase mappings do not) — see [`Folded`].
        (Value::Str(s), "contains") => Ok(Value::Bool({
            let ignore = ignore_case(args, 1);
            Folded::of(s, ignore)
                .find(&Folded::of(&arg_str(args, 0), ignore), 0)
                .is_some()
        })),
        // `startsWith(prefix, startIndex)` tests at an OFFSET, not from 0 —
        // `"abc".startsWith("b", 1)` is true. `endsWith` has no such overload.
        //
        // An offset outside `0..=length - prefix.length` is FALSE, not clamped:
        // `java.lang.String.startsWith` (the exact-case arm) opens with
        // `if (toffset < 0 || toffset > length() - prefix.length()) return false`
        // and `regionMatchesImpl` (the `ignoreCase` arm) tests the same bound.
        // Measured on kotlinc 2.x: `"".startsWith("", 1)` is false while
        // `"".startsWith("", 0)` is true, and `"abc".startsWith("a", -1)` is
        // false with and without `ignoreCase`.
        (Value::Str(s), "startsWith") => {
            let ignore = ignore_case(args, 1);
            let hay = Folded::of(s, ignore);
            let pre = Folded::of(&arg_str(args, 0), ignore);
            let start = index_arg(args, 1).unwrap_or(0);
            let last = hay.len().checked_sub(pre.len());
            let within = start >= 0 && last.is_some_and(|last| start as usize <= last);
            if !within {
                return Ok(Value::Bool(false));
            }
            let at = hay.index_at(start as usize);
            Ok(Value::Bool(hay.find(&pre, at) == Some(at)))
        }
        (Value::Str(s), "endsWith") => {
            let ignore = ignore_case(args, 1);
            let hay = Folded::of(s, ignore);
            let suf = Folded::of(&arg_str(args, 0), ignore);
            let start = hay.len().checked_sub(suf.len());
            Ok(Value::Bool(
                start.is_some_and(|at| hay.find(&suf, at) == Some(at)),
            ))
        }
        (Value::Str(s), "plus") => Ok(Value::str(format!("{s}{}", arg_str(args, 0)))),
        // `replace`/`replaceFirst` splice from the ORIGINAL receiver at the
        // positions the folded scan found, so an `ignoreCase` replacement keeps
        // every character it did not match exactly as it was.
        (Value::Str(s), "replace" | "replaceFirst") => {
            let ignore = ignore_case(args, 2);
            let (old, new) = (arg_str(args, 0), arg_str(args, 1));
            let hay = Folded::of(s, ignore);
            let needle = Folded::of(&old, ignore);
            let src: Vec<char> = s.chars().collect();
            let mut out = String::new();
            let mut at = 0usize;
            while let Some(hit) = hay.find(&needle, at) {
                out.extend(&src[at..hit]);
                out.push_str(&new);
                // An empty needle matches at every position without consuming
                // one, so the scan must still advance a character or it would
                // splice forever.
                at = hit + needle.len().max(1);
                if needle.is_empty() && hit < src.len() {
                    out.push(src[hit]);
                }
                if name == "replaceFirst" {
                    break;
                }
            }
            out.extend(src.get(at.min(src.len())..).into_iter().flatten());
            Ok(Value::str(out))
        }
        (Value::Str(s), "repeat") => {
            let n = args.first().map(|v| v.to_int()).unwrap_or(0);
            if n < 0 {
                Err(format!(
                    "java.lang.IllegalArgumentException: Count 'n' must be non-negative, but was {n}."
                ))
            } else {
                Ok(Value::str(s.repeat(n as usize)))
            }
        }
        // Index and slice positions are UTF-16 offsets, matching `length` above.
        // `indexOf(needle, startIndex)` searches FROM an offset and still
        // answers an absolute index, so a match before `startIndex` is not a
        // match at all. `startIndex` is CLAMPED to `0..length` rather than
        // rejected, which is observable for an empty needle:
        // `"abc".indexOf("", 9)` is 3, not -1.
        (Value::Str(s), "indexOf") => {
            let ignore = ignore_case(args, 1);
            let len = s.encode_utf16().count() as i64;
            let at = index_arg(args, 1).unwrap_or(0).clamp(0, len);
            let hay = Folded::of(s, ignore);
            let from = hay.index_at(at as usize);
            Ok(Value::Int(
                match hay.find(&Folded::of(&arg_str(args, 0), ignore), from) {
                    Some(i) => hay.offset(i) as i64,
                    None => -1,
                },
            ))
        }
        // `replaceRange(start, end, replacement)` / `removeRange(start, end)`,
        // and the `IntRange` spellings, whose end is inclusive. The faults are
        // the stdlib's own sequence of steps: the order check, then (for
        // `removeRange`) a `StringBuilder` sized `length - (end - start)`, then
        // the two `appendRange` copies, each bounds-checked by the JDK.
        (Value::Str(s), "replaceRange" | "removeRange") => {
            let units: Vec<u16> = s.encode_utf16().collect();
            let len = units.len() as i64;
            let range = args.first().and_then(|v| {
                with_obj(v, |o| match o {
                    HeapObj::Range(r) => Some((r.first, r.end.wrapping_add(1))),
                    _ => None,
                })
                .flatten()
            });
            let (start, end, rest) = match range {
                Some((a, b)) => (a, b, &args[1..]),
                None => (
                    args.first().map_or(0, Value::to_int),
                    args.get(1).map_or(0, Value::to_int),
                    args.get(2..).unwrap_or(&[]),
                ),
            };
            if end < start {
                return Err(format!(
                    "java.lang.IndexOutOfBoundsException: End index ({end}) is less than start index ({start})."
                ));
            }
            let removing = name == "removeRange";
            if removing && end == start {
                return Ok(Value::str(s.to_string()));
            }
            let capacity = len - (end - start);
            if removing && capacity < 0 {
                return Err(format!("java.lang.NegativeArraySizeException: {capacity}"));
            }
            let copy = |from: i64, to: i64| -> Result<String, String> {
                if from < 0 || from > to || to > len {
                    return Err(format!(
                        "java.lang.IndexOutOfBoundsException: Range [{from}, {to}) out of bounds for length {len}"
                    ));
                }
                Ok(utf16_to_string(&units[from as usize..to as usize]))
            };
            let mut out = copy(0, start)?;
            if !removing {
                out.push_str(&arg_str(rest, 0));
            }
            out.push_str(&copy(end, len)?);
            Ok(Value::str(out))
        }
        // `subSequence` is the `CharSequence` spelling of the two-argument
        // `substring`. It is typed `CharSequence` rather than `String`, but the
        // JVM answers a `String` for both receivers kotlinrs has.
        (Value::Str(s), "substring" | "subSequence") => {
            let units: Vec<u16> = s.encode_utf16().collect();
            // `substring(range)` is `subSequence(range.start,
            // range.endInclusive + 1)`.
            let range = args.first().and_then(|v| {
                with_obj(v, |o| match o {
                    HeapObj::Range(r) => Some((r.first, r.end.wrapping_add(1))),
                    _ => None,
                })
                .flatten()
            });
            let (start, end) = match range {
                Some(bounds) => bounds,
                None => (
                    args.first().map(|v| v.to_int()).unwrap_or(0),
                    args.get(1)
                        .map(|v| v.to_int())
                        .unwrap_or(units.len() as i64),
                ),
            };
            if start < 0 || end > units.len() as i64 || start > end {
                Err(sioobe_range(start, end, units.len()))
            } else {
                Ok(Value::str(utf16_to_string(
                    &units[start as usize..end as usize],
                )))
            }
        }
        // `lastIndexOf(needle, startIndex)` answers the LAST position at which
        // the needle STARTS at or before `startIndex` — the match itself may run
        // past it. Kotlin's default `startIndex` is `lastIndex`, NOT the Java
        // `String.lastIndexOf`'s `length`, which is observable only for an empty
        // needle: `"abc".lastIndexOf("")` is 2 on Kotlin and 3 on Java.
        (Value::Str(s), "lastIndexOf") => {
            let ignore = ignore_case(args, 1);
            let hay = Folded::of(s, ignore);
            let needle = Folded::of(&arg_str(args, 0), ignore);
            let units = s.encode_utf16().count() as i64;
            let start = index_arg(args, 1).unwrap_or(units - 1);
            if start < 0 {
                return Ok(Value::Int(-1));
            }
            let from = hay.index_at((start as usize).min(hay.len()));
            Ok(Value::Int(match hay.rfind(&needle, from) {
                Some(i) => hay.offset(i) as i64,
                None => -1,
            }))
        }
        (Value::Str(s), "capitalize") => Ok(Value::str(kotlin_capitalize(s, true))),
        (Value::Str(s), "decapitalize") => Ok(Value::str(kotlin_capitalize(s, false))),
        (Value::Str(s), "trimStart") if args.is_empty() => {
            Ok(Value::str(kotlin_trim(s, true, false).to_string()))
        }
        (Value::Str(s), "trimEnd") if args.is_empty() => {
            Ok(Value::str(kotlin_trim(s, false, true).to_string()))
        }
        (Value::Str(s), "trimStart") => Ok(Value::str(kotlin_trim_chars(
            s,
            &trim_char_set(args),
            true,
            false,
        ))),
        (Value::Str(s), "trimEnd") => Ok(Value::str(kotlin_trim_chars(
            s,
            &trim_char_set(args),
            false,
            true,
        ))),
        (Value::Str(s), "removePrefix") => {
            let p = arg_str(args, 0);
            Ok(Value::str(s.strip_prefix(&p).unwrap_or(s).to_string()))
        }
        (Value::Str(s), "removeSuffix") => {
            let p = arg_str(args, 0);
            Ok(Value::str(s.strip_suffix(&p).unwrap_or(s).to_string()))
        }
        // `removeSurrounding(delimiter)` is the one-argument spelling of
        // `removeSurrounding(prefix, suffix)` with the same string for both.
        // Both ends must match AND the receiver must be long enough to hold
        // them separately, so `"x".removeSurrounding("x")` keeps its `"x"`
        // rather than stripping the one character twice.
        (Value::Str(s), "removeSurrounding") => {
            let prefix = arg_str(args, 0);
            let suffix = args.get(1).map(kotlin_string).unwrap_or(prefix.clone());
            let (pn, sn) = (prefix.chars().count(), suffix.chars().count());
            let chars: Vec<char> = s.chars().collect();
            Ok(Value::str(
                if chars.len() >= pn + sn && s.starts_with(&prefix) && s.ends_with(&suffix) {
                    chars[pn..chars.len() - sn].iter().collect()
                } else {
                    s.to_string()
                },
            ))
        }
        // `regionMatches(thisOffset, other, otherOffset, length, ignoreCase)`.
        // Every bound is checked before any character is: a region running past
        // either receiver answers false rather than faulting.
        (Value::Str(s), "regionMatches") => {
            let ignore = ignore_case(args, 4);
            let this_off = args.first().map(|v| v.to_int()).unwrap_or(0);
            let other = arg_str(args, 1);
            let other_off = args.get(2).map(|v| v.to_int()).unwrap_or(0);
            let len = args.get(3).map(|v| v.to_int()).unwrap_or(0);
            let (a, b) = (Folded::of(s, ignore), Folded::of(&other, ignore));
            // The three positions are UTF-16 offsets, so the bounds are checked
            // in units and only then turned into the character range the folded
            // keys are indexed by.
            let (au, bu) = (a.offset(a.len()) as i64, b.offset(b.len()) as i64);
            let region =
                |f: &Folded, off: i64| f.index_at(off as usize)..f.index_at((off + len) as usize);
            Ok(Value::Bool(
                this_off >= 0
                    && other_off >= 0
                    && len >= 0
                    && this_off + len <= au
                    && other_off + len <= bu
                    && a.keys[region(&a, this_off)] == b.keys[region(&b, other_off)],
            ))
        }
        // The longest shared prefix/suffix, taken from THIS receiver — so an
        // `ignoreCase` match answers the receiver's own casing.
        (Value::Str(s), "commonPrefixWith" | "commonSuffixWith") => {
            let ignore = ignore_case(args, 1);
            let other = arg_str(args, 0);
            let (a, b) = (Folded::of(s, ignore), Folded::of(&other, ignore));
            let n = a.len().min(b.len());
            let chars: Vec<char> = s.chars().collect();
            let shared = if name == "commonPrefixWith" {
                (0..n).take_while(|&i| a.keys[i] == b.keys[i]).count()
            } else {
                (0..n)
                    .take_while(|&i| a.keys[a.len() - 1 - i] == b.keys[b.len() - 1 - i])
                    .count()
            };
            Ok(Value::str(if name == "commonPrefixWith" {
                chars[..shared].iter().collect::<String>()
            } else {
                chars[chars.len() - shared..].iter().collect::<String>()
            }))
        }
        // `indexOfAny`/`findAnyOf` and their `…Last` pair scan POSITIONS from
        // one end and, at each, take the FIRST needle in the collection's own
        // order — so two needles matching at the same place are decided by the
        // argument, not by their lengths.
        (Value::Str(s), "indexOfAny" | "lastIndexOfAny" | "findAnyOf" | "findLastAnyOf") => {
            let last = name == "lastIndexOfAny" || name == "findLastAnyOf";
            let ignore = ignore_case(args, 1);
            let hay = Folded::of(s, ignore);
            let needles: Vec<(Value, Folded)> = args
                .first()
                .map(sequence_items)
                .unwrap_or_default()
                .into_iter()
                .map(|v| {
                    let text = kotlin_string(&v);
                    (v, Folded::of(&text, ignore))
                })
                .collect();
            // The scan walks UTF-16 OFFSETS, which is what `startIndex` and the
            // answer are both in — not characters. The two part company inside
            // a surrogate pair, where an EMPTY needle still matches (Kotlin
            // compares code units there) while no other needle can, since no
            // `String` here holds a lone surrogate to match against.
            //
            // Searching backwards starts at the LAST unit rather than past the
            // end, so an empty needle answers `lastIndex` and not `length`.
            let units = hay.offset(hay.len());
            let start = index_arg(args, 1).unwrap_or(if last { units as i64 - 1 } else { 0 });
            let positions: Vec<usize> = if last {
                match start.min(units as i64 - 1) {
                    top if top < 0 => Vec::new(),
                    top => (0..=top as usize).rev().collect(),
                }
            } else {
                match start.max(0) {
                    from if from > units as i64 => Vec::new(),
                    from => (from as usize..=units).collect(),
                }
            };
            let hit = positions.into_iter().find_map(|off| {
                let at = hay.index_at(off);
                needles
                    .iter()
                    .find(|(_, n)| {
                        n.is_empty() || (hay.offset(at) == off && hay.find(n, at) == Some(at))
                    })
                    .map(|(v, _)| (off, v.clone()))
            });
            Ok(match (hit, name.starts_with("find")) {
                (Some((off, _)), false) => Value::Int(off as i64),
                (Some((off, v)), true) => alloc(HeapObj::Pair(Value::Int(off as i64), v)),
                (None, false) => Value::Int(-1),
                (None, true) => Value::Undef,
            })
        }
        // `String` is `Comparable`, so it has the clamping members every other
        // `Comparable` has; they order by the same `compareTo` as `<`.
        (Value::Str(s), "coerceAtLeast" | "coerceAtMost") => {
            let other = arg_str(args, 0);
            // UTF-16 order, not Rust's UTF-8 byte order: the two disagree above
            // `U+E000`, where a supplementary character sorts BELOW a private-use
            // one on the JVM and above it in UTF-8.
            let (a, b): (Vec<u16>, Vec<u16>) =
                (s.encode_utf16().collect(), other.encode_utf16().collect());
            Ok(Value::str(if (name == "coerceAtLeast") == (a < b) {
                other
            } else {
                s.to_string()
            }))
        }
        // `substringBefore`/`substringAfter` and their `…Last` pair. The absent
        // delimiter answers `missingDelimiterValue`, which DEFAULTS to the whole
        // receiver — so a call that passes the second argument answers that
        // instead, and the one-argument form is the default showing through.
        (
            Value::Str(s),
            "substringBefore" | "substringAfter" | "substringBeforeLast" | "substringAfterLast",
        ) => {
            let missing = match args.get(1) {
                Some(v) => kotlin_string(v),
                None => s.to_string(),
            };
            Ok(Value::str(substring_around(
                s,
                &arg_str(args, 0),
                name.starts_with("substringAfter"),
                name.ends_with("Last"),
                &missing,
            )))
        }
        // `replaceAfter`/`replaceBefore` and their `…Last` pair: the part after
        // (before) the first (last) delimiter replaced, the delimiter kept; an
        // absent delimiter answers `missingDelimiterValue`, the receiver by
        // default.
        (
            Value::Str(s),
            "replaceAfter" | "replaceBefore" | "replaceAfterLast" | "replaceBeforeLast",
        ) if (2..=3).contains(&args.len()) => {
            let delim = arg_str(args, 0);
            let rep = kotlin_string(&args[1]);
            let at = if name.ends_with("Last") {
                s.rfind(delim.as_str())
            } else {
                s.find(delim.as_str())
            };
            Ok(Value::str(match at {
                None => args.get(2).map_or_else(|| s.to_string(), kotlin_string),
                Some(i) if name.starts_with("replaceAfter") => {
                    format!("{}{rep}", &s[..i + delim.len()])
                }
                Some(i) => format!("{rep}{}", &s[i..]),
            }))
        }
        // `String.reversed()` reverses whole characters, not code units — the
        // JVM's `StringBuilder.reverse` keeps surrogate pairs intact.
        (Value::Str(s), "reversed") => Ok(Value::str(s.chars().rev().collect::<String>())),
        // `split(vararg delimiters)` on literal delimiters (no regex overload
        // here). An empty delimiter splits between every character AND at both
        // ends, which is what both Kotlin and Rust's `str::split("")` produce.
        // With several delimiters, the earliest match in the string wins at
        // each position — Kotlin scans left to right, not delimiter by
        // delimiter, so `"a1b2c".split("1", "2")` is `[a, b, c]`.
        // `splitToSequence` is `split` returning a lazy `Sequence` rather than
        // a `List`. The result is FINITE either way — the receiver bounds it —
        // so it materializes like every other finite sequence here; only
        // `generateSequence` needs the lazy representation.
        //
        // `limit` caps the number of parts, the last one keeping the whole
        // remainder. It can only be passed by NAME (the delimiters are a
        // vararg), and it is told apart from a delimiter by TYPE: a delimiter is
        // a `String` or a `Char`, never an `Int`, so no marker argument is
        // needed. Zero means no limit; a negative one is rejected the way
        // Kotlin's `require` rejects it.
        (Value::Str(s), "split" | "splitToSequence") => {
            let limit = args
                .iter()
                .find_map(|v| match v {
                    Value::Int(n) => Some(*n),
                    _ => None,
                })
                .unwrap_or(0);
            if limit < 0 {
                return Err(format!(
                    "java.lang.IllegalArgumentException: Limit must be non-negative, but was {limit}"
                ));
            }
            // `ignoreCase` is told apart the same way, by TYPE — a `Boolean` is
            // never a delimiter either. The scan runs over CHARACTERS rather
            // than bytes so that folding, which can change a character's
            // encoded width, cannot move a cut.
            let ignore = ignore_case(args, 0);
            let hay = Folded::of(s, ignore);
            let src: Vec<char> = s.chars().collect();
            let delims: Vec<Folded> = args
                .iter()
                .filter(|v| !matches!(v, Value::Int(_) | Value::Bool(_)))
                .map(|v| Folded::of(&kotlin_string(v), ignore))
                .collect();
            // ONE scan for every arity, so the limit does not need a second
            // implementation per branch. `start` is where the current part
            // began and `search` is where the next delimiter may match — they
            // differ only after an EMPTY delimiter, which matches at `search`
            // itself and must then advance one CHARACTER, or the scan would
            // match the same position forever.
            let mut parts: Vec<Value> = Vec::new();
            let (mut start, mut search) = (0usize, 0usize);
            let cut = |from: usize, to: usize| -> Value {
                Value::str(
                    src[from.min(src.len())..to.min(src.len())]
                        .iter()
                        .collect::<String>(),
                )
            };
            while limit == 0 || parts.len() + 1 < limit as usize {
                let hit = delims
                    .iter()
                    .filter_map(|d| {
                        if d.is_empty() {
                            (search <= hay.len()).then_some((search, 0usize))
                        } else {
                            hay.find(d, search).map(|at| (at, d.len()))
                        }
                    })
                    // The earliest match wins, and at one position the delimiter listed
                    // FIRST does (`findAnyOf` tries them in argument order), which is
                    // not the shortest or longest.
                    .min_by_key(|(at, _)| *at);
                let Some((at, len)) = hit else { break };
                parts.push(cut(start, at));
                start = at + len;
                // Past the last character, one step beyond the receiver ends
                // the scan on the next round.
                search = if len == 0 { at + 1 } else { start };
            }
            parts.push(cut(start, src.len()));
            Ok(alloc(HeapObj::List(parts)))
        }
        (Value::Str(s), "lines") => Ok(alloc(HeapObj::List(
            kotlin_lines(s)
                .into_iter()
                .map(|l| Value::str(l.to_string()))
                .collect(),
        ))),
        (Value::Str(s), "trimIndent") => Ok(Value::str(kotlin_replace_indent(s, ""))),
        (Value::Str(s), "replaceIndent") => {
            let indent = args.first().map(|_| arg_str(args, 0)).unwrap_or_default();
            Ok(Value::str(kotlin_replace_indent(s, &indent)))
        }
        (Value::Str(s), "trimMargin") => {
            let margin = args
                .first()
                .map(|_| arg_str(args, 0))
                .unwrap_or_else(|| "|".into());
            kotlin_replace_indent_by_margin(s, "", &margin).map(Value::str)
        }
        // Indent.kt's `prependIndent`: a non-blank line gains `indent`; a blank
        // one becomes `indent` when it is SHORTER (in UTF-16 units) and is kept
        // as it was otherwise.
        (Value::Str(s), "prependIndent") if args.len() <= 1 => {
            let indent = args.first().map(|_| arg_str(args, 0));
            let indent = indent.as_deref().unwrap_or("    ");
            let blank = |l: &str| kotlin_trim(l, true, true).is_empty();
            let units = |l: &str| l.encode_utf16().count();
            let out: Vec<String> = kotlin_lines(s)
                .into_iter()
                .map(|line| {
                    if !blank(line) {
                        format!("{indent}{line}")
                    } else if units(line) < units(indent) {
                        indent.to_string()
                    } else {
                        line.to_string()
                    }
                })
                .collect();
            Ok(Value::str(out.join("\n")))
        }
        (Value::Str(s), "replaceIndentByMargin") => {
            let indent = args.first().map(|_| arg_str(args, 0)).unwrap_or_default();
            let margin = args
                .get(1)
                .map(|_| arg_str(args, 1))
                .unwrap_or_else(|| "|".into());
            kotlin_replace_indent_by_margin(s, &indent, &margin).map(Value::str)
        }
        // `String.toByteArray()` / `encodeToByteArray()` — the UTF-8 encoding,
        // each byte a signed `Byte`.
        (Value::Str(s), "toByteArray" | "encodeToByteArray") if args.is_empty() => {
            let items = s.bytes().map(|b| Value::Int(b as i8 as i64)).collect();
            Ok(alloc_array(HeapObj::Array {
                items,
                desc: "[B".to_string(),
            }))
        }
        // `toCharArray(startIndex, endIndex)` — the UTF-16 units of that range,
        // bounds-checked as `AbstractList.checkBoundsIndexes` checks them.
        (Value::Str(s), "toCharArray") => {
            let units: Vec<u16> = s.encode_utf16().collect();
            let n = units.len() as i64;
            let bound = |i: usize, dflt: i64| match args.get(i) {
                None | Some(Value::Undef) => dflt,
                Some(v) => v.to_int(),
            };
            let (from, to) = (bound(0, 0), bound(1, n));
            if from < 0 || to > n {
                return Err(format!(
                    "java.lang.IndexOutOfBoundsException: startIndex: {from}, endIndex: {to}, size: {n}"
                ));
            }
            if from > to {
                return Err(format!(
                    "java.lang.IllegalArgumentException: startIndex: {from} > endIndex: {to}"
                ));
            }
            let items: Vec<Value> = units[from as usize..to as usize]
                .iter()
                .map(|u| char_of(*u as i64))
                .collect();
            Ok(alloc_array(HeapObj::Array {
                items,
                desc: "[C".to_string(),
            }))
        }
        // `first()`/`last()` are `Char`; both throw on an empty receiver.
        (Value::Str(s), "first" | "last") => {
            let units: Vec<u16> = s.encode_utf16().collect();
            let pick = if name == "first" {
                units.first()
            } else {
                units.last()
            };
            match pick {
                Some(u) => Ok(char_of(*u as i64)),
                None => {
                    Err("java.util.NoSuchElementException: Char sequence is empty.".to_string())
                }
            }
        }
        (Value::Str(s), "get") => {
            let units: Vec<u16> = s.encode_utf16().collect();
            let i = args.first().map(|v| v.to_int()).unwrap_or(0);
            match usize::try_from(i).ok().and_then(|i| units.get(i)) {
                Some(u) => Ok(char_of(*u as i64)),
                None => Err(sioobe_index(i, units.len())),
            }
        }
        // `take`/`drop` clamp an oversized count and fault on a negative one,
        // matching the `List` overloads.
        (Value::Str(s), "take" | "drop") => {
            let units: Vec<u16> = s.encode_utf16().collect();
            let n = args.first().map(|v| v.to_int()).unwrap_or(0);
            if n < 0 {
                return Err(format!(
                    "java.lang.IllegalArgumentException: Requested character count {n} is less than zero."
                ));
            }
            let n = (n as usize).min(units.len());
            let cut = if name == "take" {
                &units[..n]
            } else {
                &units[n..]
            };
            Ok(Value::str(utf16_to_string(cut)))
        }
        // The `kotlin.text` from-the-end pair. It answers a `String`, not the
        // `List<Char>` the shared sequence path would build, so it resolves here
        // rather than through the character snapshot.
        (Value::Str(s), "takeLast" | "dropLast") => {
            let units: Vec<u16> = s.encode_utf16().collect();
            let n = args.first().map(|v| v.to_int()).unwrap_or(0);
            if n < 0 {
                return Err(format!(
                    "java.lang.IllegalArgumentException: Requested character count {n} is less than zero."
                ));
            }
            let at = units.len() - (n as usize).min(units.len());
            let cut = if name == "takeLast" {
                &units[at..]
            } else {
                &units[..at]
            };
            Ok(Value::str(utf16_to_string(cut)))
        }
        // `padStart`/`padEnd` pad to a UTF-16 length with a `Char` (default
        // space); a receiver already that long is returned unchanged.
        (Value::Str(s), "padStart" | "padEnd") => {
            let want = args.first().map(|v| v.to_int()).unwrap_or(0);
            if want < 0 {
                return Err(format!(
                    "java.lang.IllegalArgumentException: Desired length {want} is less than zero."
                ));
            }
            let have = s.encode_utf16().count() as i64;
            let fill = match args.get(1).and_then(char_code) {
                Some(c) => char::from_u32(c as u32).unwrap_or(' '),
                None => ' ',
            };
            let pad = fill.to_string().repeat((want - have).max(0) as usize);
            Ok(Value::str(if name == "padStart" {
                format!("{pad}{s}")
            } else {
                format!("{s}{pad}")
            }))
        }
        // `String.compareTo` is the JVM's: the code-unit difference at the
        // first mismatch, else the length difference — NOT clamped to -1/0/1.
        // `equals(other, ignoreCase)` is the only `String` `equals` that is not
        // plain structural equality, so it needs its own arm ahead of the
        // universal one.
        (Value::Str(s), "equals") => {
            let other = arg_str(args, 0);
            Ok(Value::Bool(if truthy_arg(args, 1) {
                Folded::of(s, true).keys == Folded::of(&other, true).keys
            } else {
                args.first().is_some_and(|o| value_eq(recv, o))
            }))
        }
        // `CharSequence.contentEquals(other[, ignoreCase])` — the CHARACTERS of
        // a `String` or a `StringBuilder`, compared without regard to which
        // of the two either one is. A null `other` is unequal.
        (Value::Str(s), "contentEquals") if !args.is_empty() => {
            let other = match &args[0] {
                Value::Str(o) => Some(o.to_string()),
                v => builder_units(v).map(|u| utf16_to_string(&u)),
            };
            Ok(Value::Bool(other.is_some_and(|o| {
                if truthy_arg(args, 1) {
                    Folded::of(s, true).keys == Folded::of(&o, true).keys
                } else {
                    **s == *o
                }
            })))
        }
        // `compareTo(other, ignoreCase = true)` is the JVM's
        // `CASE_INSENSITIVE_ORDER`, which is not the plain comparison of two
        // lowercased strings — see [`compare_ignore_case`].
        (Value::Str(s), "compareTo") if truthy_arg(args, 1) => {
            Ok(Value::Int(compare_ignore_case(s, &arg_str(args, 0))))
        }
        (Value::Str(s), "compareTo") => {
            let other = arg_str(args, 0);
            let s = &s.to_string();
            let (a, b): (Vec<u16>, Vec<u16>) =
                (s.encode_utf16().collect(), other.encode_utf16().collect());
            let d = a
                .iter()
                .zip(b.iter())
                .find(|(x, y)| x != y)
                .map(|(x, y)| *x as i64 - *y as i64)
                .unwrap_or(a.len() as i64 - b.len() as i64);
            Ok(Value::Int(d))
        }
        // `String.format(args…)` — the receiver is the format string.
        (Value::Str(s), "format") => {
            format_string(s, args, &mut |v| hash_vm(vm, v, false)).map(Value::str)
        }
        // `fmt.format(*args)` — the compiler packs a spread argument list into one
        // array (see `spread_concat`) and names the member `format*`, whose
        // single argument is that array's elements.
        (Value::Str(s), "format*") => {
            let items = args.first().map(sequence_items).unwrap_or_default();
            format_string(s, &items, &mut |v| hash_vm(vm, v, false)).map(Value::str)
        }
        // Numeric parses. The `…OrNull` forms answer null where the plain ones
        // throw, which is the only difference between the pairs.
        // Both take an optional RADIX (`"ff".toInt(16)`). Dropping it would not
        // fail loudly — it would answer the base-10 reading, or throw on a
        // string that is perfectly valid in the base that was asked for.
        // The destination WIDTH is part of the parse, not a cast after it:
        // `"300".toByte()` is a fault, not `44`. Each width also reports its
        // own diagnostic — see [`parse_radix`].
        (Value::Str(s), "toInt" | "toLong" | "toByte" | "toShort") => {
            parse_radix(s, args, int_width_of(name)).map_err(|e| match e {
                ParseFail::Radix(m) | ParseFail::Number(m) => m,
            })
        }
        (Value::Str(s), "toIntOrNull" | "toLongOrNull" | "toByteOrNull" | "toShortOrNull") => {
            match parse_radix(s, args, int_width_of(name.trim_end_matches("OrNull"))) {
                Ok(v) => Ok(v),
                Err(ParseFail::Number(_)) => Ok(Value::Undef),
                Err(ParseFail::Radix(m)) => Err(m),
            }
        }
        // `FloatingDecimal.readJavaFormatString` trims first and reports a
        // nothing-left input with its OWN message, not the `For input string`
        // one every other numeric parse uses. `Integer.parseInt` does not do
        // this: `"".toInt()` still says `For input string: ""`.
        (Value::Str(s), "toDouble" | "toFloat") => {
            // `toFloat` parses at 32-bit width, so `"0.1".toFloat()` holds the
            // `f32` nearest 0.1 rather than the `f64` one — the same value the
            // literal `0.1f` carries, and the reason the two compare equal.
            let narrow = name == "toFloat";
            java_parse_double(s)
                .map(|d| Value::Float(if narrow { d as f32 as f64 } else { d }))
                .ok_or_else(|| {
                    if s.trim_matches(|c: char| c <= ' ').is_empty() {
                        "java.lang.NumberFormatException: empty String".to_string()
                    } else {
                        format!("java.lang.NumberFormatException: For input string: \"{s}\"")
                    }
                })
        }
        (Value::Str(s), "toDoubleOrNull" | "toFloatOrNull") => Ok(java_parse_double(s)
            .map(Value::Float)
            .unwrap_or(Value::Undef)),

        // `Int.toChar()` → the `Char` for the low 16 bits of the receiver.
        (Value::Int(n), "toChar") => Ok(char_of(*n)),
        // `Char(code)`: the constructor checks the range `toChar` truncates.
        (Value::Int(n), "#charOfCode") => {
            if (0..=0xFFFF).contains(n) {
                Ok(char_of(*n))
            } else {
                Err(format!(
                    "java.lang.IllegalArgumentException: Invalid Char code: {n}"
                ))
            }
        }
        // The bitwise member functions, which the parser reaches through their
        // infix spelling (`a and b`, `x shl 4`). `and`/`or`/`xor` cannot widen a
        // value, so they operate on the `i64` directly.
        (Value::Int(a), "and") => Ok(Value::Int(
            a & args.first().map(|v| v.to_int()).unwrap_or(0),
        )),
        (Value::Int(a), "or") => Ok(Value::Int(
            a | args.first().map(|v| v.to_int()).unwrap_or(0),
        )),
        (Value::Int(a), "xor") => Ok(Value::Int(
            a ^ args.first().map(|v| v.to_int()).unwrap_or(0),
        )),
        // `inv` and the shifts DO depend on the receiver's width, which every
        // integer being one `i64` hides at runtime — so the compiler pushes it
        // as the last argument (32 for an `Int` receiver, 64 for a `Long`).
        // Kotlin masks the shift count at `width - 1` and truncates the result
        // to `width`: `1 shl 32` is 1, `1L shl 32` is 4294967296.
        (Value::Int(a), "inv") => Ok(Value::Int(if trailing_width(args, 0) == 64 {
            !*a
        } else {
            !(*a as i32) as i64
        })),
        (Value::Int(a), "shl" | "shr" | "ushr") => {
            let width = trailing_width(args, 1);
            let count = args.first().map(|v| v.to_int()).unwrap_or(0);
            let bits = (count & (width - 1)) as u32;
            Ok(Value::Int(if width == 64 {
                match name {
                    "shl" => a.wrapping_shl(bits),
                    "shr" => a.wrapping_shr(bits),
                    _ => (*a as u64).wrapping_shr(bits) as i64,
                }
            } else {
                let a = *a as i32;
                match name {
                    "shl" => a.wrapping_shl(bits) as i64,
                    "shr" => a.wrapping_shr(bits) as i64,
                    _ => ((a as u32).wrapping_shr(bits)) as i32 as i64,
                }
            }))
        }
        // The bit-counting and rotating members, at the receiver's width (the
        // trailing argument, as for the shifts above).
        (
            Value::Int(a),
            "countOneBits"
            | "countLeadingZeroBits"
            | "countTrailingZeroBits"
            | "takeHighestOneBit"
            | "takeLowestOneBit"
            | "rotateLeft"
            | "rotateRight",
        ) => {
            let rotates = matches!(name, "rotateLeft" | "rotateRight");
            let width = trailing_width(args, usize::from(rotates));
            let by = args.first().map(|v| v.to_int()).unwrap_or(0);
            Ok(Value::Int(if width == 64 {
                match name {
                    "countOneBits" => i64::from(a.count_ones()),
                    "countLeadingZeroBits" => i64::from(a.leading_zeros()),
                    "countTrailingZeroBits" => i64::from(a.trailing_zeros()),
                    "takeHighestOneBit" => match a.leading_zeros() {
                        64 => 0,
                        lz => (1u64 << (63 - lz)) as i64,
                    },
                    "takeLowestOneBit" => a & a.wrapping_neg(),
                    "rotateLeft" => a.rotate_left((by & 63) as u32),
                    _ => a.rotate_right((by & 63) as u32),
                }
            } else {
                let a = *a as i32;
                i64::from(match name {
                    "countOneBits" => a.count_ones() as i32,
                    "countLeadingZeroBits" => a.leading_zeros() as i32,
                    "countTrailingZeroBits" => a.trailing_zeros() as i32,
                    "takeHighestOneBit" => match a.leading_zeros() {
                        32 => 0,
                        lz => (1u32 << (31 - lz)) as i32,
                    },
                    "takeLowestOneBit" => a & a.wrapping_neg(),
                    "rotateLeft" => a.rotate_left((by & 31) as u32),
                    _ => a.rotate_right((by & 31) as u32),
                })
            }))
        }
        // `x.coerceIn(range)` over a range VALUE: its two ends.
        (Value::Int(_), "coerceIn") if args.len() == 1 && range_ends(&args[0]).is_some() => {
            let (lo, hi) = range_ends(&args[0]).expect("checked above");
            kt_method(vm, recv, "coerceIn", &[Value::Int(lo), Value::Int(hi)])
        }
        // `coerceIn`/`coerceAtLeast`/`coerceAtMost` clamp to a bound. The result
        // stays integral only when receiver and bounds all are.
        (Value::Int(_) | Value::Float(_), "coerceIn" | "coerceAtLeast" | "coerceAtMost") => {
            let ints = is_int(recv) && args.iter().all(is_int);
            let lo = match name {
                "coerceAtMost" => None,
                _ => args.first(),
            };
            let hi = match name {
                "coerceIn" => args.get(1),
                "coerceAtMost" => args.first(),
                _ => None,
            };
            // A crossed pair is REFUSED, not silently reordered. `f64::max`
            // followed by `f64::min` clamped `5.coerceIn(3, 1)` to 1 instead.
            if let (Some(lo), Some(hi)) = (lo, hi) {
                let empty = if ints {
                    lo.to_int() > hi.to_int()
                } else {
                    lo.to_float() > hi.to_float()
                };
                if empty {
                    return Err(format!(
                        "java.lang.IllegalArgumentException: Cannot coerce value to an \
                         empty range: maximum {} is less than minimum {}.",
                        kotlin_string(hi),
                        kotlin_string(lo)
                    ));
                }
            }
            if ints {
                let mut v = recv.to_int();
                if let Some(lo) = lo {
                    v = v.max(lo.to_int());
                }
                if let Some(hi) = hi {
                    v = v.min(hi.to_int());
                }
                Ok(Value::Int(v))
            } else {
                // Kotlin clamps with `<` and `>`, and returns the RECEIVER when
                // neither fires. That is not `f64::max`/`min`: those ignore a
                // NaN receiver and answer a bound, where Kotlin's comparisons
                // are both false for NaN and hand the NaN straight back. The
                // same shape keeps `-0.0` out of `coerceIn(0.0, 1.0)`'s clamp,
                // since `-0.0 < 0.0` is false.
                let v = recv.to_float();
                if let Some(lo) = lo {
                    if v < lo.to_float() {
                        return Ok(Value::Float(lo.to_float()));
                    }
                }
                if let Some(hi) = hi {
                    if v > hi.to_float() {
                        return Ok(Value::Float(hi.to_float()));
                    }
                }
                Ok(Value::Float(v))
            }
        }
        // `kotlin.math` members in their receiver spelling: `2.0.pow(3.0)`,
        // `(-1.5).absoluteValue`, `2.6.roundToInt()`.
        (Value::Int(_) | Value::Float(_), "pow") => Ok(Value::Float(crate::fdlibm::pow(
            recv.to_float(),
            args.first().map(|v| v.to_float()).unwrap_or(0.0),
        ))),
        // `Int.sign` / `Double.sign` — the `kotlin.math` property spelling of
        // the same function; see [`math_call`] for why neither is `f64::signum`.
        (Value::Int(_) | Value::Float(_), "sign") => math_call("sign", std::slice::from_ref(recv)),
        // `Int.mod(Int)` — the FLOOR remainder, whose sign follows the DIVISOR.
        // `(-7).mod(2)` is 1 where `-7 % 2` is -1.
        (Value::Int(_), "mod") => math_call(
            "floorMod",
            &[recv.clone(), args.first().cloned().unwrap_or(Value::Int(0))],
        ),
        // `Double.mod(Double)` — Kotlin's `val r = this % other; if (r != 0.0 &&
        // r.sign != other.sign) r + other else r`, so the result takes the
        // DIVISOR's sign: `(-5.0).mod(3.0)` is 1.0 where `-5.0 % 3.0` is -2.0.
        (Value::Float(x), "mod") => {
            let other = args.first().map(num_f64).unwrap_or(f64::NAN);
            let r = x % other;
            let sign = |v: f64| {
                if v == 0.0 || v.is_nan() {
                    v
                } else {
                    v.signum()
                }
            };
            Ok(Value::Float(if r != 0.0 && sign(r) != sign(other) {
                r + other
            } else {
                r
            }))
        }
        // `Int.floorDiv(Int)` — the quotient rounded toward NEGATIVE infinity,
        // `mod`'s partner: `(-7).floorDiv(2)` is -4 where `-7 / 2` is -3.
        (Value::Int(_), "floorDiv") => math_call(
            "floorDiv",
            &[recv.clone(), args.first().cloned().unwrap_or(Value::Int(0))],
        ),
        (Value::Int(_) | Value::Float(_), "absoluteValue") => {
            if is_int(recv) {
                Ok(Value::Int(recv.to_int().wrapping_abs()))
            } else {
                Ok(Value::Float(recv.to_float().abs()))
            }
        }
        // `Integer.toBinaryString`/`toHexString`/`toOctalString`, reached as
        // members of their argument (see the compiler's rewrite). All three read
        // the value as an UNSIGNED 32-bit pattern — that is the whole difference
        // from `toString(radix)`, and it is only visible for a negative one:
        // `Integer.toHexString(-1)` is `ffffffff`.
        (Value::Int(n), "toBinaryString" | "toHexString" | "toOctalString") => {
            let bits = *n as i32 as u32;
            Ok(Value::str(match name {
                "toBinaryString" => format!("{bits:b}"),
                "toHexString" => format!("{bits:x}"),
                _ => format!("{bits:o}"),
            }))
        }
        // `Regex.escape` is `Pattern.quote`: `\Q…\E`, with a literal `\E` inside the
        // text closed, escaped and reopened.
        (Value::Str(s), "#regexescape") => Ok(Value::str(format!(
            "\\Q{}\\E",
            s.replace("\\E", "\\E\\\\E\\Q")
        ))),
        (Value::Str(s), "#regexescapeReplacement") => {
            Ok(Value::str(s.replace('\\', "\\\\").replace('$', "\\$")))
        }
        (Value::Int(n), "#longtoBinaryString" | "#longtoHexString" | "#longtoOctalString") => {
            let bits = *n as u64;
            Ok(Value::str(match name {
                "#longtoBinaryString" => format!("{bits:b}"),
                "#longtoHexString" => format!("{bits:x}"),
                _ => format!("{bits:o}"),
            }))
        }
        // The three IEEE classifiers. They are `Double`/`Float` members only —
        // an integer has no `isNaN` on Kotlin — and `isFinite` is neither of the
        // other two rather than a range test, so it is the one that stays right
        // for a subnormal.
        (Value::Float(x), "isNaN") => Ok(Value::Bool(x.is_nan())),
        (Value::Float(x), "isInfinite") => Ok(Value::Bool(x.is_infinite())),
        (Value::Float(x), "isFinite") => Ok(Value::Bool(x.is_finite())),
        // The `kotlin.math` IEEE neighbours on a `Double`: `withSign` is
        // `Math.copySign` (an `Int` sign is widened first), `nextUp`/`nextDown`
        // are the `Math` methods of those names, `nextTowards` is
        // `Math.nextAfter` and `ulp` is `Math.ulp`. The `#f32` spellings are the
        // `Float` overloads, which step through the 32-bit lattice — the
        // compiler selects them from the receiver's static type, since a bare
        // `Value::Float` does not say which width it holds.
        (Value::Float(x), "withSign") => {
            let sign = args.first().map_or(1.0, Value::to_float);
            Ok(Value::Float(x.copysign(sign)))
        }
        (Value::Float(x), "nextUp") => Ok(Value::Float(next_up_f64(*x))),
        (Value::Float(x), "nextDown") => Ok(Value::Float(-next_up_f64(-x))),
        (Value::Float(x), "nextTowards") => {
            let to = args.first().map_or(f64::NAN, Value::to_float);
            Ok(Value::Float(next_after_f64(*x, to)))
        }
        (Value::Float(x), "ulp") => Ok(Value::Float(ulp_f64(*x))),
        (Value::Float(x), "#f32withSign") => {
            let sign = args.first().map_or(1.0, Value::to_float) as f32;
            Ok(Value::Float((*x as f32).copysign(sign) as f64))
        }
        (Value::Float(x), "#f32nextUp") => Ok(Value::Float(next_up_f32(*x as f32) as f64)),
        (Value::Float(x), "#f32nextDown") => Ok(Value::Float(-next_up_f32(-x as f32) as f64)),
        (Value::Float(x), "#f32nextTowards") => {
            let to = args.first().map_or(f64::NAN, Value::to_float) as f32;
            Ok(Value::Float(next_after_f32(*x as f32, to) as f64))
        }
        (Value::Float(x), "#f32ulp") => Ok(Value::Float(ulp_f32(*x as f32) as f64)),
        // `roundToInt`/`roundToLong` are `Math.round` (see [`java_math_round`])
        // behind two guards the JVM method does not have. `Math.round(NaN)` is
        // 0; Kotlin REFUSES it instead, and `roundToInt` additionally clamps to
        // the `Int` range rather than letting the `Long` result wrap.
        (Value::Int(_) | Value::Float(_), "roundToInt" | "roundToLong") => {
            let x = recv.to_float();
            if x.is_nan() {
                return Err(
                    "java.lang.IllegalArgumentException: Cannot round NaN value.".to_string(),
                );
            }
            if name == "roundToInt" {
                if x > i32::MAX as f64 {
                    return Ok(Value::Int(i32::MAX as i64));
                }
                if x < i32::MIN as f64 {
                    return Ok(Value::Int(i32::MIN as i64));
                }
            }
            Ok(Value::Int(java_math_round(x)))
        }

        // The unary operator conventions in their method spelling, reached here
        // through an unbound reference (`map(Int::inc)`) or an untyped
        // receiver; a statically-typed receiver lowers to the operator itself.
        (Value::Int(n), "inc") => Ok(Value::Int(n.wrapping_add(1))),
        (Value::Int(n), "dec") => Ok(Value::Int(n.wrapping_sub(1))),
        (Value::Int(n), "unaryMinus") => Ok(Value::Int(n.wrapping_neg())),
        (Value::Float(x), "inc") => Ok(Value::Float(x + 1.0)),
        (Value::Float(x), "dec") => Ok(Value::Float(x - 1.0)),
        (Value::Float(x), "unaryMinus") => Ok(Value::Float(-x)),
        (Value::Int(_) | Value::Float(_), "unaryPlus") => Ok(recv.clone()),
        (Value::Bool(b), "not") => Ok(Value::Bool(!b)),

        // ── the arithmetic operators in their method spelling ──
        // `a.plus(b)` is what `a + b` compiles to on the JVM, and the method
        // form is how the operators are reached through a safe call
        // (`count?.plus(1)`). Integer `div`/`rem` truncate and take the
        // dividend's sign, exactly as the operator forms do.
        (Value::Int(_) | Value::Float(_), "plus" | "minus" | "times" | "div" | "rem") => {
            let b = args.first().cloned().unwrap_or(Value::Int(0));
            let int_op = matches!(recv, Value::Int(_)) && matches!(b, Value::Int(_));
            if int_op {
                let (x, y) = (recv.to_int(), b.to_int());
                match name {
                    "plus" => Ok(Value::Int(x.wrapping_add(y))),
                    "minus" => Ok(Value::Int(x.wrapping_sub(y))),
                    "times" => Ok(Value::Int(x.wrapping_mul(y))),
                    _ if y == 0 => Err("java.lang.ArithmeticException: / by zero".to_string()),
                    "div" => Ok(Value::Int(x.wrapping_div(y))),
                    _ => Ok(Value::Int(x.wrapping_rem(y))),
                }
            } else {
                let (x, y) = (recv.to_float(), b.to_float());
                Ok(Value::Float(match name {
                    "plus" => x + y,
                    "minus" => x - y,
                    "times" => x * y,
                    "div" => x / y,
                    _ => x % y,
                }))
            }
        }
        (Value::Int(n), "toDouble") => Ok(Value::Float(*n as f64)),
        (Value::Int(n), "toFloat") => Ok(Value::Float(*n as f32 as f64)),
        // Integer-to-integer conversions TRUNCATE to the target width (they are
        // the JVM's `i2b`/`i2s`/`l2i`), so `2147483648L.toInt()` is
        // `-2147483648` and `200.toByte()` is `-56`. `toLong` is the identity:
        // every integer already runs as an `i64`.
        (Value::Int(n), "toInt") => Ok(Value::Int(*n as i32 as i64)),
        (Value::Int(n), "toShort") => Ok(Value::Int(*n as i16 as i64)),
        (Value::Int(n), "toByte") => Ok(Value::Int(*n as i8 as i64)),
        (Value::Int(n), "toLong") => Ok(Value::Int(*n)),
        (Value::Float(f), "toDouble") => Ok(Value::Float(*f)),
        // The narrowing conversion, and the one place a `Double` becomes a
        // `Float`: `(1.0 / 3.0).toFloat()` is `0.33333334`, not the `f64`
        // quotient's digits.
        (Value::Float(f), "toFloat") => Ok(Value::Float(*f as f32 as f64)),
        // A floating-to-integer conversion SATURATES at the target width and
        // maps NaN to zero — Rust's `as` cast has exactly those semantics.
        (Value::Float(f), "toInt") => Ok(Value::Int(*f as i32 as i64)),
        (Value::Float(f), "toShort") => Ok(Value::Int(*f as i32 as i16 as i64)),
        (Value::Float(f), "toByte") => Ok(Value::Int(*f as i32 as i8 as i64)),
        (Value::Float(f), "toLong") => Ok(Value::Int(*f as i64)),

        // `Int`/`Long`.toString(radix)` renders in the given base, sign first
        // (`(-255).toString(16)` is `-ff`, not the two's-complement form).
        (Value::Int(n), "toString") if !args.is_empty() => {
            let radix = num_of(&args[0]) as u32;
            if !(2..=36).contains(&radix) {
                return Err(format!(
                    "java.lang.IllegalArgumentException: radix {radix} was not in valid range 2..36"
                ));
            }
            Ok(Value::str(to_radix(*n, radix)))
        }
        // ── kotlin.Any — defined on every type ──
        (_, "toString") => Ok(Value::str(kotlin_string(recv))),
        // `hashCode()` needs the receiver's WIDTH, because `Int` and `Long` fold
        // differently and share one runtime representation. The compiler
        // appends 32/64 the way it does for the shifts; see [`int_hash`].
        (_, "hashCode") => Ok(Value::Int(
            hash_vm(vm, recv, trailing_width(args, 0) == 64) as i64
        )),
        (_, "equals") => Ok(Value::Bool(args.first().is_some_and(|o| value_eq(recv, o)))),
        // `compareTo` on the primitives answers the sign, unlike `String`'s
        // (handled above), which answers the code-unit difference.
        // `Int.digitToChar(radix = 10)` — the inverse of `Char.digitToInt`: a
        // digit in `0 until radix` as `0`..`9` then `A`..`Z`. The radix is
        // checked first, as the stdlib's `checkRadix` runs first.
        (Value::Int(n), "digitToChar") => {
            let n = *n;
            let radix = args.first().map(Value::to_int);
            if let Some(r) = radix.filter(|r| !(2..=36).contains(r)) {
                return Err(format!(
                    "java.lang.IllegalArgumentException: Invalid radix: {r}. Valid radix values are in range 2..36"
                ));
            }
            let r = radix.unwrap_or(10);
            if n < 0 || n >= r {
                return Err(match radix {
                    None => format!("java.lang.IllegalArgumentException: Int {n} is not a decimal digit"),
                    Some(_) => format!(
                        "java.lang.IllegalArgumentException: Digit {n} does not represent a valid digit in radix {r}"
                    ),
                });
            }
            Ok(char_of(if n < 10 { 48 + n } else { 55 + n }))
        }
        (Value::Int(_) | Value::Float(_) | Value::Bool(_), "compareTo") => {
            let other = args.first().cloned().unwrap_or(Value::Int(0));
            Ok(Value::Int(match value_cmp(recv, &other) {
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }))
        }

        // `"abc".iterator()` — a `CharSequence` cursor, the same object a
        // collection's is. It is here rather than with the other `CharSequence`
        // members because it holds the receiver, and `charseq_member` is handed
        // the `&str` alone.
        (Value::Str(_), "iterator") if args.is_empty() => Ok(alloc(HeapObj::Iter {
            src: recv.clone(),
            at: 0,
            last: -1,
        })),
        // `String.slice` answers a `String`, where the `CharSequence` members
        // below would answer a `List<Char>`. An `IntRange` is `substring` (with
        // its fault); any other index sequence — a `downTo`, a stepped
        // progression, a list — picks code units one at a time.
        (Value::Str(_), "slice") if args.len() == 1 => {
            let range = with_obj(&args[0], |o| match o {
                HeapObj::Range(r) if !r.progression => Some((r.first, r.end)),
                _ => None,
            })
            .flatten();
            match range {
                Some((first, end)) if first > end => Ok(Value::str("")),
                Some((first, end)) => kt_method(
                    vm,
                    recv,
                    "substring",
                    &[Value::Int(first), Value::Int(end.wrapping_add(1))],
                ),
                None => {
                    let mut out = String::new();
                    for i in sequence_items(&args[0]) {
                        out.push_str(&kotlin_string(&kt_method(vm, recv, "get", &[i])?));
                    }
                    Ok(Value::str(out))
                }
            }
        }
        // A `String` member the text-specific arms above did not claim:
        // `kotlin.text` also mirrors the LAMBDA-FREE collection members on
        // `CharSequence`, over the characters. Reached last so a member that
        // exists on both — `take`, `first`, `indexOf`, `reversed` — keeps the
        // `String` behaviour, which differs (`"abc".take(2)` is `ab`, not
        // `[a, b]`).
        (Value::Str(s), _) => charseq_member(vm, s, name, args)
            .unwrap_or_else(|| Err(format!("unresolved reference: {name} on String"))),

        _ => Err(format!(
            "unresolved reference: {name} on {}",
            type_label(recv)
        )),
    }
}

/// The lambda-free collection members of a `CharSequence` receiver, over the
/// string's characters. `None` when the name is not one of them.
fn charseq_member(
    vm: &mut VM,
    s: &str,
    name: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    let chars = chars_of(s);
    // `chunked`/`windowed` answer a `List<String>` here, where the `Iterable`
    // overload answers a `List<List<T>>`.
    if matches!(name, "chunked" | "windowed") {
        let list = alloc(HeapObj::List(chars));
        return Some(coll_hof_str_groups(name, &list, args).map(|g| alloc(HeapObj::List(g))));
    }
    sequence_member(vm, &chars, None, SeqKind::CharSeq, None, name, args)
}

/// The `kotlin.Char` members, on the code unit `code`.
///
/// The classification predicates delegate to Rust's Unicode tables, which agree
/// with the JVM's `Character` over ASCII; a supplementary-plane character has no
/// single `Char` on either platform, so the surrogate halves classify as neither
/// letter nor digit in both.
/// Kotlin's `CharCategory`, in declaration order: `(name, Character.getType
/// code, two-letter code)`. The ordinal is the position here — `getType` has
/// no category 17, so the two numberings part after `FORMAT`.
const CHAR_CATEGORIES: &[(&str, u8, &str)] = &[
    ("UNASSIGNED", 0, "Cn"),
    ("UPPERCASE_LETTER", 1, "Lu"),
    ("LOWERCASE_LETTER", 2, "Ll"),
    ("TITLECASE_LETTER", 3, "Lt"),
    ("MODIFIER_LETTER", 4, "Lm"),
    ("OTHER_LETTER", 5, "Lo"),
    ("NON_SPACING_MARK", 6, "Mn"),
    ("ENCLOSING_MARK", 7, "Me"),
    ("COMBINING_SPACING_MARK", 8, "Mc"),
    ("DECIMAL_DIGIT_NUMBER", 9, "Nd"),
    ("LETTER_NUMBER", 10, "Nl"),
    ("OTHER_NUMBER", 11, "No"),
    ("SPACE_SEPARATOR", 12, "Zs"),
    ("LINE_SEPARATOR", 13, "Zl"),
    ("PARAGRAPH_SEPARATOR", 14, "Zp"),
    ("CONTROL", 15, "Cc"),
    ("FORMAT", 16, "Cf"),
    ("PRIVATE_USE", 18, "Co"),
    ("SURROGATE", 19, "Cs"),
    ("DASH_PUNCTUATION", 20, "Pd"),
    ("START_PUNCTUATION", 21, "Ps"),
    ("END_PUNCTUATION", 22, "Pe"),
    ("CONNECTOR_PUNCTUATION", 23, "Pc"),
    ("OTHER_PUNCTUATION", 24, "Po"),
    ("MATH_SYMBOL", 25, "Sm"),
    ("CURRENCY_SYMBOL", 26, "Sc"),
    ("MODIFIER_SYMBOL", 27, "Sk"),
    ("OTHER_SYMBOL", 28, "So"),
    ("INITIAL_QUOTE_PUNCTUATION", 29, "Pi"),
    ("FINAL_QUOTE_PUNCTUATION", 30, "Pf"),
];

thread_local! {
    /// The `CharCategory` constants, built once each so `==` between two
    /// readings of one category is the identity an enum constant has.
    static CHAR_CATEGORY_VALUES: RefCell<Vec<Option<Value>>> = const { RefCell::new(Vec::new()) };
}

/// The `CharCategory` constant at `ordinal` — an enum-class instance carrying
/// `name`, `ordinal`, `value` and `code`, displayed by name and ordered by
/// ordinal as every enum constant is.
fn char_category(ordinal: usize) -> Value {
    if let Some(v) = CHAR_CATEGORY_VALUES.with(|t| t.borrow().get(ordinal).cloned().flatten()) {
        return v;
    }
    let (name, value, code) = CHAR_CATEGORIES[ordinal];
    ENUM_CLASSES.with(|s| {
        s.borrow_mut().insert("CharCategory".to_string());
    });
    let v = alloc(HeapObj::Instance {
        class: "CharCategory".to_string(),
        is_data: false,
        fields: vec![
            ("name".to_string(), Value::str(name)),
            ("ordinal".to_string(), Value::Int(ordinal as i64)),
            ("value".to_string(), Value::Int(i64::from(value))),
            ("code".to_string(), Value::str(code)),
        ],
        data_from: 0,
        data_len: 0,
    });
    CHAR_CATEGORY_VALUES.with(|t| {
        let mut t = t.borrow_mut();
        if t.len() <= ordinal {
            t.resize(ordinal + 1, None);
        }
        t[ordinal] = Some(v.clone());
    });
    v
}

/// The `CharCategory` of a UTF-16 unit, from the JDK's `getType` data.
fn char_category_of(unit: i64) -> Value {
    let ty = unicode_jdk::category(unit as u16);
    let ordinal = CHAR_CATEGORIES
        .iter()
        .position(|(_, v, _)| *v == ty)
        .unwrap_or(0);
    char_category(ordinal)
}

fn char_method(code: i64, name: &str, args: &[Value]) -> Result<Value, String> {
    let c = char::from_u32(code as u32).unwrap_or(char::REPLACEMENT_CHARACTER);
    let other = || args.first().map(num_of).unwrap_or(0);
    // A SURROGATE HALF is not a character, so `char::from_u32` has nothing to
    // give and the fallback above is not a stand-in the case members may use:
    // every one of the 2 048 of them maps to ITSELF on the JVM, where folding
    // onto the replacement character answered `U+FFFD` from
    // `uppercaseChar`/`lowercaseChar`/`titlecaseChar` and their `String`
    // spellings alike. Measured over the whole `Char` range against the oracle.
    let surrogate = char::from_u32(code as u32).is_none();
    Ok(match name {
        "code" => Value::Int(code),
        "category" => char_category_of(code),
        "toString" => Value::str(char_string(code)),
        "hashCode" => Value::Int(code),
        // `equals(other, ignoreCase)` folds both characters to the key they
        // share exactly when the JVM calls them equal — see [`case_fold`].
        "equals" if truthy_arg(args, 1) => Value::Bool(
            match (char::from_u32(code as u32), char::from_u32(other() as u32)) {
                (Some(a), Some(b)) => case_fold(a) == case_fold(b),
                _ => code == other(),
            },
        ),
        "equals" => Value::Bool(args.first().is_some_and(|o| value_eq(&char_of(code), o))),
        "compareTo" => Value::Int((code - other()).signum()),
        "inc" => char_of(code + 1),
        "dec" => char_of(code - 1),
        "plus" => char_of(code + other()),
        "minus" if args.first().is_some_and(is_char) => Value::Int(code - other()),
        "minus" => char_of(code - other()),
        // The JDK's own character data, not Rust's (see [`crate::unicode_jdk`]).
        "isDigit" => Value::Bool(unicode_jdk::contains(unicode_jdk::DIGIT, c)),
        "isLetter" => Value::Bool(unicode_jdk::contains(unicode_jdk::LETTER, c)),
        "isLetterOrDigit" => Value::Bool(
            unicode_jdk::contains(unicode_jdk::LETTER, c)
                || unicode_jdk::contains(unicode_jdk::DIGIT, c),
        ),
        "isWhitespace" => Value::Bool(kotlin_is_whitespace(c)),
        // `java.lang.Character.isWhitespace`: Kotlin's member less the three
        // non-breaking spaces, which the JDK method excludes and Kotlin's
        // `isSpaceChar` term puts back.
        "#javaIsWhitespace" => {
            Value::Bool(kotlin_is_whitespace(c) && !matches!(c, '\u{a0}' | '\u{2007}' | '\u{202f}'))
        }
        "isUpperCase" => Value::Bool(unicode_jdk::contains(unicode_jdk::UPPER, c)),
        "isLowerCase" => Value::Bool(unicode_jdk::contains(unicode_jdk::LOWER, c)),
        "uppercaseChar" | "lowercaseChar" | "titlecaseChar" if surrogate => char_of(code),
        "uppercase" | "lowercase" | "titlecase" if surrogate => Value::str(char_string(code)),
        "uppercaseChar" => char_of(single_uppercase(c) as i64),
        "lowercaseChar" => char_of(single_lowercase(c) as i64),
        // `titlecaseChar` agrees with `uppercaseChar` except where Unicode gives
        // the character a titlecase form of its own — see [`titlecase_char`],
        // whose exception list was measured against the oracle.
        "titlecaseChar" => char_of(titlecase_char(c) as i64),
        // `titlecase()` is the `String` mapping, so it can answer more than one
        // character where `titlecaseChar` cannot. When the FULL uppercase
        // expands, the result is that uppercase with everything after its first
        // character lowercased again — `'ᾀ'` titlecases to `"Ἀι"`, not to the
        // `"ἈΙ"` its uppercase is. `U+0149` is the one character that keeps its
        // whole uppercase. MEASURED: this rule reproduces `titlecase()` on all
        // 63 488 non-surrogate `Char`s, where taking the full uppercase
        // unchanged missed 77 of them.
        "titlecase" => {
            let up = c.to_uppercase().to_string();
            Value::str(match up.char_indices().nth(1) {
                None => titlecase_char(c).to_string(),
                Some(_) if c == '\u{0149}' => up,
                Some((rest, _)) => format!("{}{}", &up[..rest], up[rest..].to_lowercase()),
            })
        }
        "uppercase" => Value::str(c.to_uppercase().to_string()),
        "lowercase" => Value::str(c.to_lowercase().to_string()),
        // `Char.digitToInt(radix = 10)`. The radix is checked first, as the
        // stdlib's `checkRadix` runs first; the two faults word the same
        // failure differently depending on whether a radix was written.
        // `Char` is `Comparable`, so it clamps like the numbers do; the bounds
        // are `Char`s (or one `CharRange`).
        "coerceIn" | "coerceAtLeast" | "coerceAtMost" => {
            let (lo, hi) = match (name, args) {
                ("coerceIn", [r]) => range_ends(r).ok_or("coerceIn: expected a range")?,
                ("coerceIn", [a, b]) => (num_of(a), num_of(b)),
                ("coerceAtLeast", [a]) => (num_of(a), i64::MAX),
                (_, [b]) => (i64::MIN, num_of(b)),
                _ => return Err(format!("unresolved reference: {name} on Char")),
            };
            if lo > hi {
                return Err(format!(
                    "java.lang.IllegalArgumentException: Cannot coerce value to an empty \
                     range: maximum {} is less than minimum {}.",
                    char_string(hi),
                    char_string(lo)
                ));
            }
            char_of(code.clamp(lo, hi))
        }
        // `Character.getNumericValue`: the digit value in radix 36, `-1` when the
        // character has none.
        "#getNumericValue" => Value::Int(i64::from(unicode_jdk::numeric_value(c))),
        "digitToInt" | "digitToIntOrNull" => {
            let radix = args.first().map(Value::to_int);
            if let Some(r) = radix.filter(|r| !(2..=36).contains(r)) {
                return Err(format!(
                    "java.lang.IllegalArgumentException: radix {r} was not in valid range 2..36"
                ));
            }
            let r = radix.unwrap_or(10) as u32;
            match unicode_jdk::digit(c, r) {
                Some(d) => Value::Int(d as i64),
                None if name == "digitToIntOrNull" => Value::Undef,
                None if radix.is_none() => {
                    return Err(format!(
                        "java.lang.IllegalArgumentException: Char {c} is not a decimal digit"
                    ))
                }
                None => {
                    return Err(format!(
                        "java.lang.IllegalArgumentException: Char {c} is not a digit in the given radix={r}"
                    ))
                }
            }
        }
        _ => return Err(format!("unresolved reference: {name} on Char")),
    })
}

/// Dispatch a member/method on a heap object (`List`/`Map`/`Pair`, or a `data`
/// class's synthesized members). User-defined class methods never reach here —
/// the compiler lowers those to direct `Op::Call`s on method subs.
fn obj_method(vm: &mut VM, recv: &Value, name: &str, args: &[Value]) -> Result<Value, String> {
    if is_pq(recv) {
        if let Some(r) = pq_member(vm, recv, name, args) {
            return r;
        }
    }
    // A class object. Its members are reflection's, not a container's.
    if let Some((simple, qualified, java, reified)) = with_obj(recv, |o| match o {
        HeapObj::Klass {
            simple,
            qualified,
            java,
            reified,
            ..
        } => Some((simple.clone(), qualified.clone(), *java, *reified)),
        _ => None,
    })
    .flatten()
    {
        return match name {
            "simpleName" => Ok(Value::str(simple)),
            // `qualifiedName` is a `KClass` member and `name` a `Class` one;
            // both answer the same string on the object that declares them.
            "qualifiedName" | "name" => Ok(Value::str(qualified)),
            // `KClass.java` is the `java.lang.Class` for the same class, which
            // for a Kotlin primitive is the PRIMITIVE one — `Int::class.java`
            // is `int`.
            "java" if !java => {
                // A `reified` type argument is the boxed class, so the
                // primitive spelling is skipped for one.
                let prim = if reified {
                    None
                } else {
                    java_primitive(&simple)
                };
                let binary = prim
                    .map(|p| p.to_string())
                    .or_else(|| jvm_class(&simple).map(|(n, _)| n.to_string()))
                    .unwrap_or_else(|| qualified.clone());
                Ok(alloc(HeapObj::Klass {
                    simple: simple_of(&binary),
                    qualified: binary,
                    java: true,
                    primitive: prim.is_some(),
                    reified: false,
                }))
            }
            "toString" => Ok(Value::str(kotlin_string(recv))),
            _ => Err(format!(
                "unresolved reference: {name} on {}",
                if java { "Class" } else { "KClass" }
            )),
        };
    }
    // An `iterator { … }` cursor. `next` past the end is the no-argument
    // `NoSuchElementException`, as `SequenceBuilderIterator` raises it.
    if matches!(name, "hasNext" | "next") && args.is_empty() {
        if let Some(step) = coro_iter_step(vm, recv, name == "next") {
            return match (name, step?) {
                ("hasNext", cur) => Ok(Value::Bool(cur.is_some())),
                (_, Some(v)) => Ok(v),
                (_, None) => Err("java.util.NoSuchElementException".to_string()),
            };
        }
    }
    // The iterator cursor. It resolves first because `next` and `hasNext` are
    // its own and nothing else here declares them.
    if let Some((src, at, last)) = with_obj(recv, |o| match o {
        HeapObj::Iter { src, at, last } => Some((src.clone(), *at, *last)),
        _ => None,
    })
    .flatten()
    {
        let len = iter_len(&src).unwrap_or(0);
        let step = |to: usize, last: i64| {
            with_obj_mut(recv, |o| {
                if let HeapObj::Iter { at, last: l, .. } = o {
                    *at = to;
                    *l = last;
                }
            });
        };
        return match name {
            "hasNext" => Ok(Value::Bool((at as i64) < len)),
            "hasPrevious" => Ok(Value::Bool(at > 0)),
            "nextIndex" => Ok(Value::Int(at as i64)),
            "previousIndex" => Ok(Value::Int(at as i64 - 1)),
            "next" => {
                if (at as i64) >= len {
                    // `ArrayList$Itr.next` raises the no-argument constructor,
                    // whose `message` is Kotlin `null` — it says nothing about
                    // the index, unlike every bounds check.
                    return Err("java.util.NoSuchElementException".to_string());
                }
                let v = iter_at(&src, at as i64);
                step(at + 1, at as i64);
                Ok(v)
            }
            "previous" => {
                if at == 0 {
                    return Err("java.util.NoSuchElementException".to_string());
                }
                let v = iter_at(&src, at as i64 - 1);
                step(at - 1, at as i64 - 1);
                Ok(v)
            }
            // `remove`, `set` and `add` act on the cursor's source, at the index
            // the last step returned (`remove`, `set`) or the cursor itself (`add`).
            "remove" | "set" if last < 0 => Err("java.lang.IllegalStateException".to_string()),
            "remove" => {
                let is_set = with_obj(&src, |o| matches!(o, HeapObj::Set(_))).unwrap_or(false);
                // `Arrays$ArrayList`'s own iterator inherits `Iterator.remove`,
                // which refuses with a message of its own.
                if ro_list(&src) == Some(RoList::Arrays) {
                    return Err(UOE_REMOVE.to_string());
                }
                if is_set {
                    let v = iter_at(&src, last);
                    kt_method(vm, &src, "remove", &[v])?;
                } else {
                    kt_method(vm, &src, "removeAt", &[Value::Int(last)])?;
                }
                let back = if (last as usize) < at { at - 1 } else { at };
                step(back, -1);
                Ok(Value::Undef)
            }
            "set" => {
                let v = args.first().cloned().unwrap_or(Value::Undef);
                kt_method(vm, &src, "set", &[Value::Int(last), v])?;
                Ok(Value::Undef)
            }
            "add" => {
                let v = args.first().cloned().unwrap_or(Value::Undef);
                kt_method(vm, &src, "add", &[Value::Int(at as i64), v])?;
                step(at + 1, -1);
                Ok(Value::Undef)
            }
            _ => Err(format!("unresolved reference: {name} on Iterator")),
        };
    }
    // `xs.listIterator(index)` — the same cursor, positioned. The index is
    // checked against the size, both bounds inclusive.
    if name == "listIterator" && args.len() <= 1 {
        if let Some(len) = iter_len(recv) {
            let at = args.first().map_or(0, Value::to_int);
            if at < 0 || at > len {
                return Err(format!(
                    "java.lang.IndexOutOfBoundsException: Index: {at}, Size: {len}"
                ));
            }
            return Ok(alloc(HeapObj::Iter {
                src: recv.clone(),
                at: at as usize,
                last: -1,
            }));
        }
    }
    // `seq.iterator()` over a lazy pipeline pulls one element per `next`, so
    // the source's side effects interleave with the caller's.
    if name == "iterator" && args.is_empty() && gen_parts(recv).is_some() {
        return Ok(alloc(HeapObj::GenIter {
            cursor: Box::new(GenCursor::open(recv, false)?),
            ahead: None,
        }));
    }
    // `xs.iterator()` — the cursor over any iterable, including the `String`
    // and `Map` forms, which is why the argument is the RECEIVER and not a
    // materialized element list.
    if name == "iterator" && args.is_empty() && iter_len(recv).is_some() {
        return Ok(alloc(HeapObj::Iter {
            src: recv.clone(),
            at: 0,
            last: -1,
        }));
    }
    // A `ClosedFloatingPointRange` is not a collection either: it has the four
    // members below and nothing of `Iterable`'s.
    if let Some((start, end)) = float_range_of(recv) {
        // The `Any` members, which the range class overrides structurally.
        match (name, args) {
            // `hashCode()` arrives with the receiver's static width appended.
            ("hashCode", _) => return Ok(Value::Int(value_hash(recv, false) as i64)),
            ("toString", []) => return Ok(Value::str(kotlin_string(recv))),
            ("equals", [other]) => return Ok(Value::Bool(value_eq(recv, other))),
            _ => {}
        }
        return float_range_method(&start, &end, name, args)
            .ok_or_else(|| format!("unresolved reference: {name} on {}", obj_label(recv)));
    }
    // A `StringBuilder` resolves first and entirely on its own: it is a
    // `CharSequence`, not a collection, so none of the collection members below
    // apply to it, and the ones whose NAMES collide (`clear`, `remove`, `set`)
    // mean something different or nothing at all.
    if let Some(len) = builder_len(recv) {
        return builder_method(vm, recv, len, name, args);
    }
    // A lazy sequence. `take`/`drop` stay lazy — `take` is the ONLY thing that
    // bounds an endless generator, so materializing it first would defeat the
    // whole point — and everything else pulls the pipeline into a `List` and
    // then resolves against that.
    if gen_parts(recv).is_some() {
        match name {
            "take" | "drop" => {
                let n = args.first().map(|v| v.to_int()).unwrap_or(0);
                if n < 0 {
                    return Err(format!(
                        "java.lang.IllegalArgumentException: Requested element count {n} is less than zero."
                    ));
                }
                let stage = if name == "take" {
                    Stage::Take(n)
                } else {
                    Stage::Drop(n)
                };
                return gen_with(vm, recv, stage);
            }
            // `asSequence` on a sequence is the identity.
            "asSequence" => return Ok(recv.clone()),
            // `withIndex()` is lazy too: an `IndexedValue` per element as it
            // passes, numbered by the stage itself.
            "withIndex" if args.is_empty() => return gen_with(vm, recv, Stage::WithIndex(0)),
            // The no-lambda prefix reads. Each needs a BOUNDED prefix, so each
            // asks for exactly that many elements rather than materializing the
            // pipeline — which on an endless one is the difference between an
            // answer and the pull-cap fault, and on a finite one between
            // `[10]` and a division by zero.
            "first" | "firstOrNull" | "elementAt" | "elementAtOrNull" | "getOrNull"
                if !name.starts_with("first") || args.is_empty() =>
            {
                let at = if name.starts_with("first") {
                    0
                } else {
                    args.first().map(|v| v.to_int()).unwrap_or(0)
                };
                if at < 0 {
                    let items = tag_sequence(alloc(HeapObj::List(Vec::new())));
                    return obj_method(vm, &items, name, args);
                }
                let prefix = gen_pull(vm, recv, Some(at as usize + 1))?;
                let items = tag_sequence(alloc(HeapObj::List(prefix)));
                return obj_method(vm, &items, name, args);
            }
            _ => {
                // Tagged: materializing a lazy sequence must not switch its diagnostics
                // onto the `List` wording — see [`SEQ_VIEW`].
                let items = tag_sequence(alloc(HeapObj::List(gen_pull(vm, recv, None)?)));
                return obj_method(vm, &items, name, args);
            }
        }
    }
    // `componentN` (destructuring) is uniform across the ordered kinds.
    if let Some(idx) = name
        .strip_prefix("component")
        .and_then(|d| d.parse::<usize>().ok())
    {
        return component(recv, idx);
    }
    // `Throwable.cause` — the throwable it was constructed with, or Kotlin
    // `null`.
    if name == "cause" && args.is_empty() && is_throwable(recv) {
        if let Value::Obj(id) = recv {
            return Ok(CAUSES
                .with(|c| c.borrow().get(id).cloned())
                .unwrap_or(Value::Undef));
        }
    }
    // `Throwable.addSuppressed(e)` / `.suppressed` (an array) /
    // `.suppressedExceptions` (a list), in the order added.
    if is_throwable(recv) {
        if let Value::Obj(id) = recv {
            match (name, args) {
                ("addSuppressed", [other]) => {
                    if matches!(other, Value::Undef) {
                        return Err(
                            "java.lang.NullPointerException: Cannot suppress a null exception."
                                .to_string(),
                        );
                    }
                    // Kotlin's `addSuppressed` is the stdlib extension, which skips
                    // a self-suppression the JDK member would refuse.
                    if identical(recv, other) {
                        return Ok(unit_value());
                    }
                    SUPPRESSED.with(|s| s.borrow_mut().entry(*id).or_default().push(other.clone()));
                    return Ok(unit_value());
                }
                ("printStackTrace", []) => {
                    eprint!("{}", stack_trace_text(recv));
                    return Ok(unit_value());
                }
                ("stackTraceToString", []) => return Ok(Value::str(stack_trace_text(recv))),
                ("stackTrace" | "getStackTrace", []) => {
                    return stack_trace_array(recv).ok_or_else(|| {
                        format!(
                            "unresolved reference: stackTrace of a {} the runtime raised",
                            obj_label(recv)
                        )
                    });
                }
                ("suppressed" | "getSuppressed" | "suppressedExceptions", []) => {
                    let items =
                        SUPPRESSED.with(|s| s.borrow().get(id).cloned().unwrap_or_default());
                    return Ok(if name == "suppressedExceptions" {
                        alloc(HeapObj::List(items))
                    } else {
                        alloc_array(HeapObj::Array {
                            items,
                            desc: "[Ljava.lang.Throwable;".to_string(),
                        })
                    });
                }
                _ => {}
            }
        }
    }
    // `Throwable.message` — the constructor message, or Kotlin `null`.
    if name == "message" || name == "localizedMessage" {
        if let Some(m) = with_obj(recv, |o| match o {
            HeapObj::Exc { msg, .. } => Some(match msg {
                Some(m) => Value::str(m.clone()),
                None => Value::Undef,
            }),
            _ => None,
        })
        .flatten()
        {
            return Ok(m);
        }
    }
    match name {
        "toString" => return Ok(Value::str(kotlin_string(recv))),
        "hashCode" => return Ok(Value::Int(hash_vm(vm, recv, false) as i64)),
        "equals" => return Ok(Value::Bool(args.first().is_some_and(|o| value_eq(recv, o)))),
        // The operator conventions are ordinary members too, so `a.plus(b)` and
        // `a + b` are the same call and must answer the same thing. The
        // `…Element` forms pin the `plus(element)` overload for a collection
        // argument that would otherwise pick `plus(elements)`.
        "plus" | "minus" | "plusAssign" | "minusAssign" => {
            let rhs = args.first().cloned().unwrap_or(Value::Undef);
            return operator_apply(vm, recv, name, &rhs);
        }
        // The `Grouping` terminal operations. `eachCount` is the one that takes
        // no lambda, so it resolves here; `fold`/`reduce`/`aggregate` carry one
        // and arrive through the higher-order path instead.
        "eachCount" | "eachCountTo" => {
            if let Some((items, key)) = grouping_parts(recv) {
                let mut entries: Vec<(Value, Value)> = Vec::new();
                for it in items {
                    let k = invoke_closure(vm, &key, std::slice::from_ref(&it))?;
                    // Keys come out in FIRST-ENCOUNTER order: `eachCount` fills
                    // a `LinkedHashMap`.
                    match entries.iter_mut().find(|(ek, _)| value_eq(ek, &k)) {
                        Some(slot) => slot.1 = Value::Int(slot.1.to_int() + 1),
                        None => entries.push((k, Value::Int(1))),
                    }
                }
                // `eachCountTo(destination)` writes into the map it was GIVEN
                // and answers that same map — the caller's handle is the result,
                // so a fresh allocation here would leave the destination empty
                // while still printing the right counts. It also ACCUMULATES:
                // an existing count for a key is added to, not replaced.
                if name == "eachCountTo" {
                    if let Some(dest) = args.first() {
                        for (k, n) in entries {
                            let at = key_position(vm, dest, &k);
                            with_obj_mut(dest, |o| {
                                if let HeapObj::Map(d) = o {
                                    match at.and_then(|i| d.get_mut(i)) {
                                        Some(slot) => {
                                            slot.1 = Value::Int(slot.1.to_int() + n.to_int())
                                        }
                                        None => d.push((k.clone(), n.clone())),
                                    }
                                }
                            });
                        }
                        return Ok(dest.clone());
                    }
                }
                return Ok(alloc(HeapObj::Map(entries)));
            }
        }
        "plusElement" | "minusElement" => {
            let rhs = args.first().cloned().unwrap_or(Value::Undef);
            let items = as_iterable(recv)
                .ok_or_else(|| format!("unresolved reference: {name} on {}", obj_label(recv)))?;
            let mut out = items;
            if name == "plusElement" {
                out.push(rhs);
            } else if let Some(i) = position_eq(vm, &out, &rhs) {
                out.remove(i);
            }
            return Ok(alloc(HeapObj::List(out)));
        }
        _ => {}
    }

    // A write through a `subList` view reaches the backing list.
    if let Some(r) = sublist_write(vm, recv, name, args, &mut |vm| {
        obj_method(vm, recv, name, args)
    }) {
        return r;
    }
    // A read-only list reached through a `MutableList` cast faults the way
    // the JVM class behind it does.
    if let Some(e) = ro_list_fault(vm, recv, name, args) {
        return Err(e.to_string());
    }
    if let Some(e) = ro_coll_fault(vm, recv, name, args) {
        return Err(e.to_string());
    }
    // A write through a map's `keys`/`values`/`entries` view reaches the map.
    if let Some(r) = map_view_write(vm, recv, name, args) {
        return r;
    }
    // Mutating list operations need a mutable borrow.
    match name {
        // `MutableList.add` always appends and answers `true`; `MutableSet.add`
        // answers whether the element was NEW, which is Kotlin's contract and
        // the reason the two share one arm but not one result.
        // `add(index, element)` is a SEPARATE overload that inserts and answers
        // `Unit`, not the appending one. Reading only the first argument ran the
        // append and pushed the INDEX as the element, which is silent: it
        // answers a longer list either way and only the contents disagree.
        // A `MutableSet` has no positional overload, so this arm is list-only.
        "add" if args.len() == 2 => {
            let at = args[0].to_int();
            let v = args[1].clone();
            let out = with_obj_mut(recv, |o| match o {
                HeapObj::List(items) => Some(
                    match usize::try_from(at).ok().filter(|i| *i <= items.len()) {
                        Some(i) => {
                            items.insert(i, v);
                            Ok(())
                        }
                        // `ArrayList.rangeCheckForAdd` has its OWN message —
                        // `Index: 9, Size: 3`, not the `Index 9 out of bounds
                        // for length 3` every other position check uses.
                        None => Err(format!(
                            "java.lang.IndexOutOfBoundsException: Index: {at}, Size: {}",
                            items.len()
                        )),
                    },
                ),
                _ => None,
            })
            .flatten();
            return match out {
                Some(r) => r.map(|()| Value::Undef),
                None => Err(format!("unresolved reference: add on {}", obj_label(recv))),
            };
        }
        "add" => {
            let v = args.first().cloned().unwrap_or(Value::Undef);
            // Only a `Set` needs to know whether the element is already there —
            // it decides both the answer and whether the collection changes at
            // all. A `List` always appends and always answers `true`.
            //
            // The probe is a full scan that re-enters the VM for a user
            // `equals`, so running it unconditionally made BUILDING a list
            // quadratic while its result was discarded: 20k / 40k / 80k
            // `xs.add(i)` calls took 15 s / 59 s / 234 s — four times the work
            // for twice the input — where `items.push` below is amortized
            // constant.
            let is_set = with_obj(recv, |o| matches!(o, HeapObj::Set(_))).unwrap_or(false);
            let seen = is_set && key_position(vm, recv, &v).is_some();
            let added = with_obj_mut(recv, |o| match o {
                HeapObj::List(items) => {
                    items.push(v);
                    Some(true)
                }
                HeapObj::Set(items) => {
                    if seen {
                        Some(false)
                    } else {
                        items.push(v);
                        Some(true)
                    }
                }
                _ => None,
            })
            .flatten();
            return match added {
                Some(b) => Ok(Value::Bool(b)),
                None => Err(format!("unresolved reference: add on {}", obj_label(recv))),
            };
        }
        // The bulk mutators. All three answer whether the receiver CHANGED,
        // which is why each one compares before and after rather than reporting
        // the argument's size: `addAll(emptyList())` is `false`, and so is
        // `removeAll` of elements that were never there.
        //
        // Membership runs through `key_position` — outside the heap borrow —
        // because a user `equals`/`hashCode` re-enters the VM.
        // `addAll(index, elements)` INSERTS at the index, as `add(index, e)`
        // does, with `ArrayList.rangeCheckForAdd`'s message; reading only the
        // first argument appended the INDEX's collection — nothing — instead.
        "addAll"
            if args.len() == 2
                && with_obj(recv, |o| matches!(o, HeapObj::List(_))).unwrap_or(false) =>
        {
            let at = args[0].to_int();
            let other = sequence_items(&args[1]);
            let out = with_obj_mut(recv, |o| match o {
                HeapObj::List(items) => {
                    match usize::try_from(at).ok().filter(|i| *i <= items.len()) {
                        Some(i) => {
                            let added = !other.is_empty();
                            items.splice(i..i, other);
                            Ok(Value::Bool(added))
                        }
                        None => Err(format!(
                            "java.lang.IndexOutOfBoundsException: Index: {at}, Size: {}",
                            items.len()
                        )),
                    }
                }
                _ => Ok(Value::Bool(false)),
            });
            return out.unwrap_or(Ok(Value::Bool(false)));
        }
        "addAll" | "removeAll" | "retainAll" => {
            let other = args.first().map(sequence_items).unwrap_or_default();
            let keep: Vec<bool> = if name == "addAll" {
                Vec::new()
            } else {
                // `retainAll` keeps what the argument holds; `removeAll` drops it.
                let want = name == "retainAll";
                let items = as_iterable(recv).unwrap_or_default();
                items
                    .iter()
                    .map(|v| other.iter().any(|o| value_eq(v, o)) == want)
                    .collect()
            };
            // A `Set` ignores an element it already holds, so `addAll` has to
            // ask per element rather than extending blindly.
            let fresh: Vec<Value> = if name == "addAll" {
                let mut seen: Vec<Value> = Vec::new();
                other
                    .iter()
                    .filter(|v| {
                        let dup = key_position(vm, recv, v).is_some()
                            || seen.iter().any(|s| value_eq(s, v));
                        seen.push((*v).clone());
                        !dup
                    })
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            let changed = with_obj_mut(recv, |o| {
                // Only a `Set` de-duplicates; a `MutableList` appends every
                // element it is given, repeats included.
                let is_set = matches!(o, HeapObj::Set(_));
                let items = match o {
                    HeapObj::List(items) | HeapObj::Set(items) => items,
                    _ => return None,
                };
                let before = items.len();
                if name == "addAll" {
                    items.extend(if is_set { fresh } else { other });
                } else {
                    let mut keep = keep.into_iter();
                    items.retain(|_| keep.next().unwrap_or(true));
                }
                Some(items.len() != before)
            })
            .flatten();
            return match changed {
                Some(b) => Ok(Value::Bool(b)),
                None => Err(format!(
                    "unresolved reference: {name} on {}",
                    obj_label(recv)
                )),
            };
        }
        // The IN-PLACE reorderings. Each is the mutating twin of a `sorted…`/
        // `reversed()` member that copies, and the difference is the whole
        // point: `l.sortDescending()` answers `Unit` and leaves `l` reordered,
        // where `l.sortedDescending()` answers a new list and leaves `l` alone.
        // They are declared on `MutableList` and on the primitive arrays.
        //
        // The elements are copied out and sorted OUTSIDE the heap borrow: a
        // user `compareTo` re-enters the VM, and comparing inside
        // `with_obj_mut` borrowed the heap twice and panicked.
        // `shuffle(random)` on a `MutableList` or an array, in place; the
        // unseeded form draws from `Random.Default`.
        "shuffle" if args.len() <= 1 => {
            let rng = args.first().cloned().unwrap_or_else(random_default);
            let taken = with_obj(recv, |o| match o {
                HeapObj::List(items) | HeapObj::Array { items, .. } => Some(items.clone()),
                _ => None,
            })
            .flatten();
            if let Some(mut items) = taken {
                shuffle_with(&mut items, &rng)?;
                with_obj_mut(recv, |o| {
                    if let HeapObj::List(dst) | HeapObj::Array { items: dst, .. } = o {
                        *dst = items;
                    }
                });
                return Ok(Value::Undef);
            }
        }
        "sort" | "sortDescending" | "reverse" => {
            let taken = with_obj(recv, |o| match o {
                HeapObj::List(items) | HeapObj::Array { items, .. } => Some(items.clone()),
                _ => None,
            })
            .flatten();
            if let Some(mut items) = taken {
                // An ARRAY's `sort(fromIndex, toIndex)` / `sortDescending(…)` /
                // `reverse(…)` act on that range only. The sorts are
                // `java.util.Arrays.sort`, checked as it checks; `reverse` is
                // Kotlin's own, checked by `AbstractList.checkRangeIndexes`.
                let is_array =
                    with_obj(recv, |o| matches!(o, HeapObj::Array { .. })).unwrap_or(false);
                let len = items.len() as i64;
                let (from, to) = match (args.first(), args.get(1)) {
                    (Some(a), b) if is_array => (a.to_int(), b.map_or(len, |b| b.to_int())),
                    _ => (0, len),
                };
                let bad = if name == "reverse" {
                    if from < 0 || to > len {
                        Some(format!(
                            "java.lang.IndexOutOfBoundsException: fromIndex: {from}, toIndex: {to}, size: {len}"
                        ))
                    } else if from > to {
                        Some(format!(
                            "java.lang.IllegalArgumentException: fromIndex: {from} > toIndex: {to}"
                        ))
                    } else {
                        None
                    }
                } else if from > to {
                    Some(format!(
                        "java.lang.IllegalArgumentException: fromIndex({from}) > toIndex({to})"
                    ))
                } else if from < 0 || to > len {
                    let at = if from < 0 { from } else { to };
                    Some(format!(
                        "java.lang.ArrayIndexOutOfBoundsException: Array index out of range: {at}"
                    ))
                } else {
                    None
                };
                if let Some(e) = bad {
                    return Err(e);
                }
                let range = &mut items[from as usize..to as usize];
                match name {
                    "reverse" => range.reverse(),
                    _ => sort_vm(vm, range, name == "sortDescending"),
                }
                with_obj_mut(recv, |o| {
                    if let HeapObj::List(dst) | HeapObj::Array { items: dst, .. } = o {
                        *dst = items;
                    }
                });
                return Ok(Value::Undef);
            }
        }
        // A `LinkedList`'s argumentless `remove()` is its `removeFirst()`.
        "remove" if args.is_empty() && is_linked(recv) => {
            return obj_method(vm, recv, "removeFirst", args);
        }
        // `remove(element)` on a mutable list or set — `removeAt(index)` is the
        // by-position form and stays separate.
        "remove" => {
            let v = args.first().cloned().unwrap_or(Value::Undef);
            let at = key_position(vm, recv, &v);
            // A MAP and a COLLECTION answer differently, and the difference is
            // not cosmetic: `MutableMap.remove(key)` is declared `V?` and
            // answers the PREVIOUS VALUE (null when the key was absent), where
            // `MutableCollection.remove(element)` is declared `Boolean`. The
            // two-argument `remove(key, value)` is the conditional form and is
            // `Boolean` on a map too — it removes only when the mapping is the
            // one named, so a key held under a different value survives.
            let is_map = with_obj(recv, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false);
            if is_map && args.len() < 2 {
                let prev = with_obj_mut(recv, |o| match o {
                    HeapObj::Map(entries) => at.map(|i| entries.remove(i).1),
                    _ => None,
                })
                .flatten();
                return Ok(prev.unwrap_or(Value::Undef));
            }
            let matched = at.filter(|i| {
                args.len() < 2
                    || with_obj(recv, |o| match o {
                        HeapObj::Map(entries) => {
                            entries.get(*i).is_some_and(|(_, v)| value_eq(v, &args[1]))
                        }
                        _ => true,
                    })
                    .unwrap_or(true)
            });
            let removed = with_obj_mut(recv, |o| match o {
                HeapObj::List(items) | HeapObj::Set(items) => Some(match matched {
                    Some(i) => {
                        items.remove(i);
                        true
                    }
                    None => false,
                }),
                HeapObj::Map(entries) => Some(match matched {
                    Some(i) => {
                        entries.remove(i);
                        true
                    }
                    None => false,
                }),
                _ => None,
            })
            .flatten();
            return match removed {
                Some(b) => Ok(Value::Bool(b)),
                None => Err(format!(
                    "unresolved reference: remove on {}",
                    obj_label(recv)
                )),
            };
        }
        "removeAt" => {
            let i = args.first().map(|v| v.to_int()).unwrap_or(0);
            let len = with_obj(recv, |o| match o {
                HeapObj::List(items) => Some(items.len()),
                _ => None,
            })
            .flatten();
            let out = with_obj_mut(recv, |o| match o {
                HeapObj::List(items) if i >= 0 && (i as usize) < items.len() => {
                    Some(items.remove(i as usize))
                }
                _ => None,
            })
            .flatten();
            return out.ok_or_else(|| match len {
                Some(n) => format!(
                    "java.lang.IndexOutOfBoundsException: Index {i} out of bounds for length {n}"
                ),
                None => format!("unresolved reference: removeAt on {}", obj_label(recv)),
            });
        }
        // `ByteArray.decodeToString()`, and `String(bytes)` — the JVM constructor,
        // decoding with the default charset, UTF-8 everywhere kotlinrs runs. A
        // `String(chars)` reaches here too (`#stringOf` is the frontend's
        // lowering of the one-argument `String(…)`) and is `concatToString`.
        "decodeToString" | "#stringOf" if args.is_empty() => {
            let bytes = with_obj(recv, |o| match o {
                HeapObj::Array { items, desc } if desc == "[B" => {
                    Some(items.iter().map(|b| num_i64(b) as u8).collect::<Vec<u8>>())
                }
                _ => None,
            })
            .flatten();
            return match bytes {
                Some(b) => Ok(Value::str(String::from_utf8_lossy(&b).into_owned())),
                None if name == "#stringOf" => obj_method(vm, recv, "concatToString", &[]),
                None => Err(format!(
                    "unresolved reference: decodeToString on {}",
                    obj_label(recv)
                )),
            };
        }
        // `CharArray.concatToString()` — and `String(chars)`, which lowers to
        // it. The array holds UTF-16 code units, so a surrogate pair split
        // across two elements rejoins into one character.
        "concatToString" if args.is_empty() => {
            let units = with_obj(recv, |o| match o {
                HeapObj::Array { items, desc } if desc == "[C" => Some(
                    items
                        .iter()
                        .filter_map(char_code)
                        .map(|c| c as u16)
                        .collect::<Vec<u16>>(),
                ),
                _ => None,
            })
            .flatten();
            return match units {
                Some(u) => Ok(Value::str(utf16_to_string(&u))),
                None => Err(format!(
                    "unresolved reference: concatToString on {}",
                    obj_label(recv)
                )),
            };
        }
        // `MutableList.set(index, element)` / `Array.set` — the member `l[i] = v`
        // lowers past; spelled out it ANSWERS the element it replaced.
        "set"
            if args.len() == 2
                && !with_obj(recv, |o| matches!(o, HeapObj::Map(_))).unwrap_or(true) =>
        {
            let i = args[0].to_int();
            let v = args[1].clone();
            let out = with_obj_mut(recv, |o| match o {
                HeapObj::List(items) | HeapObj::Array { items, .. } => {
                    Some(match usize::try_from(i).ok().filter(|&k| k < items.len()) {
                        Some(k) => Ok(std::mem::replace(&mut items[k], v)),
                        None => Err(items.len()),
                    })
                }
                _ => None,
            })
            .flatten();
            return match out {
                Some(Ok(prev)) => Ok(prev),
                Some(Err(len)) => Err(index_fault(seq_kind_of(recv), Some(recv), i, len)),
                None => Err(format!("unresolved reference: set on {}", obj_label(recv))),
            };
        }
        // `Array.fill(element, fromIndex = 0, toIndex = size)` — `Arrays.fill`,
        // whose `rangeCheck` words the faults — and `MutableList.fill(value)`.
        // `src.copyInto(destination, destinationOffset, startIndex, endIndex)`
        // is `System.arraycopy`, with HotSpot's own fault wording, and answers
        // the destination. Overlapping ranges copy as if through a buffer.
        "copyInto"
            if (1..=4).contains(&args.len())
                && with_obj(recv, |o| matches!(o, HeapObj::Array { .. })).unwrap_or(false) =>
        {
            let arr = |v: &Value| {
                with_obj(v, |o| match o {
                    HeapObj::Array { items, desc } => Some((items.clone(), desc.clone())),
                    _ => None,
                })
                .flatten()
            };
            let (Some((src, sdesc)), Some((dst, ddesc))) = (arr(recv), arr(&args[0])) else {
                return Err(format!(
                    "unresolved reference: copyInto on {} with {}",
                    obj_label(recv),
                    obj_label(&args[0])
                ));
            };
            let at = |i: usize, dflt: i64| match args.get(i) {
                None | Some(Value::Undef) => dflt,
                Some(v) => v.to_int(),
            };
            let (n, dn) = (src.len() as i64, dst.len() as i64);
            let (off, start, end) = (at(1, 0), at(2, 0), at(3, n));
            let len = end - start;
            let elem = |desc: &str| match desc {
                "[I" => "int",
                "[J" => "long",
                "[D" => "double",
                "[F" => "float",
                "[Z" => "boolean",
                "[C" => "char",
                "[S" => "short",
                "[B" => "byte",
                _ => "object array",
            };
            let (st, dt) = (elem(&sdesc), elem(&ddesc));
            let aioobe = "java.lang.ArrayIndexOutOfBoundsException: arraycopy:";
            if len < 0 {
                return Err(format!("{aioobe} length {len} is negative"));
            }
            if start < 0 {
                return Err(format!(
                    "{aioobe} source index {start} out of bounds for {st}[{n}]"
                ));
            }
            if off < 0 {
                return Err(format!(
                    "{aioobe} destination index {off} out of bounds for {dt}[{dn}]"
                ));
            }
            if start + len > n {
                return Err(format!(
                    "{aioobe} last source index {} out of bounds for {st}[{n}]",
                    start + len
                ));
            }
            if off + len > dn {
                return Err(format!(
                    "{aioobe} last destination index {} out of bounds for {dt}[{dn}]",
                    off + len
                ));
            }
            let chunk: Vec<Value> = src[start as usize..end as usize].to_vec();
            with_obj_mut(&args[0], |o| {
                if let HeapObj::Array { items, .. } = o {
                    for (k, v) in chunk.into_iter().enumerate() {
                        items[off as usize + k] = v;
                    }
                }
            });
            return Ok(args[0].clone());
        }
        "fill" if (1..=3).contains(&args.len()) => {
            let desc = with_obj(recv, |o| match o {
                HeapObj::Array { desc, .. } => Some(desc.clone()),
                _ => None,
            })
            .flatten();
            let v = match desc {
                Some(d) => narrow_elem(&d, args[0].clone()),
                None => args[0].clone(),
            };
            let from = args.get(1).map(Value::to_int);
            let to = args.get(2).map(Value::to_int);
            let out = with_obj_mut(recv, |o| match o {
                HeapObj::List(items) | HeapObj::Array { items, .. } => {
                    let (f, t) = (from.unwrap_or(0), to.unwrap_or(items.len() as i64));
                    if f > t {
                        return Some(Err(format!(
                            "java.lang.IllegalArgumentException: fromIndex({f}) > toIndex({t})"
                        )));
                    }
                    if f < 0 || t > items.len() as i64 {
                        let bad = if f < 0 { f } else { t };
                        return Some(Err(format!(
                            "java.lang.ArrayIndexOutOfBoundsException: Array index out of range: {bad}"
                        )));
                    }
                    for x in &mut items[f as usize..t as usize] {
                        *x = v.clone();
                    }
                    Some(Ok(Value::Undef))
                }
                _ => None,
            })
            .flatten();
            return out.unwrap_or_else(|| {
                Err(format!("unresolved reference: fill on {}", obj_label(recv)))
            });
        }
        // `addFirst(e)` / `addLast(e)` — `ArrayDeque`'s own members, and on JDK 21
        // every `MutableList`'s through `SequencedCollection`.
        "addFirst" | "addLast" if args.len() == 1 => {
            let v = args[0].clone();
            let front = name == "addFirst";
            let done = with_obj_mut(recv, |o| match o {
                HeapObj::List(items) => {
                    if front {
                        items.insert(0, v);
                    } else {
                        items.push(v);
                    }
                    true
                }
                _ => false,
            })
            .unwrap_or(false);
            return if done {
                Ok(Value::Undef)
            } else {
                Err(format!(
                    "unresolved reference: {name} on {}",
                    obj_label(recv)
                ))
            };
        }
        // `MutableList.removeFirst()`/`removeLast()` and their `OrNull` pair.
        // On JDK 21 the throwing spelling resolves to `java.util.List`'s own
        // member (SequencedCollection), not Kotlin's extension, so an empty
        // list faults with a MESSAGELESS `NoSuchElementException` rather than
        // the extension's `List is empty.` — measured on kotlinc 2.4.10 / JRE
        // 21. An `ArrayDeque` declares its own pair, worded `ArrayDeque is empty.`
        // The `OrNull` spelling answers null instead.
        "removeFirst" | "removeLast" | "removeFirstOrNull" | "removeLastOrNull"
            if args.is_empty() =>
        {
            let front = name.starts_with("removeFirst");
            let out = with_obj_mut(recv, |o| match o {
                HeapObj::List(items) => Some(if items.is_empty() {
                    None
                } else if front {
                    Some(items.remove(0))
                } else {
                    items.pop()
                }),
                _ => None,
            })
            .flatten();
            return match out {
                Some(Some(v)) => Ok(v),
                Some(None) if name.ends_with("OrNull") => Ok(Value::Undef),
                Some(None) if is_deque(Some(recv)) => {
                    Err("java.util.NoSuchElementException: ArrayDeque is empty.".into())
                }
                Some(None) => Err("java.util.NoSuchElementException".into()),
                None => Err(format!(
                    "unresolved reference: {name} on {}",
                    obj_label(recv)
                )),
            };
        }
        // `java.util.ArrayDeque`'s `Deque` members, which a program reaches
        // under `import java.util.ArrayDeque`, and `java.util.LinkedList`'s.
        // The throwing forms fault with the JDK's MESSAGELESS
        // `NoSuchElementException`, not Kotlin's wording.
        "offer" | "offerLast" | "offerFirst" | "push" | "poll" | "pollFirst" | "pollLast"
        | "pop" | "peek" | "peekFirst" | "peekLast" | "element" | "getFirst" | "getLast"
            if (is_deque(Some(recv)) || is_linked(recv))
                && args.len() == usize::from(name.starts_with("offer") || name == "push") =>
        {
            let v = args.first().cloned();
            let front = matches!(
                name,
                "offerFirst"
                    | "push"
                    | "poll"
                    | "pollFirst"
                    | "pop"
                    | "peek"
                    | "peekFirst"
                    | "element"
                    | "getFirst"
            );
            let take = matches!(name, "poll" | "pollFirst" | "pollLast" | "pop");
            let out = with_obj_mut(recv, |o| match o {
                HeapObj::List(items) => Some(match v {
                    Some(v) => {
                        if front {
                            items.insert(0, v);
                        } else {
                            items.push(v);
                        }
                        None
                    }
                    None if items.is_empty() => None,
                    None if take && front => Some(items.remove(0)),
                    None if take => items.pop(),
                    None if front => items.first().cloned(),
                    None => items.last().cloned(),
                }),
                _ => None,
            })
            .flatten()
            .flatten();
            return match (out, name) {
                (Some(v), _) => Ok(v),
                (None, "offer" | "offerLast" | "offerFirst") => Ok(Value::Bool(true)),
                (None, "push") => Ok(Value::Undef),
                (None, "pop" | "element" | "getFirst" | "getLast") if deque_len(recv) == 0 => {
                    Err("java.util.NoSuchElementException".into())
                }
                (None, _) => Ok(Value::Undef),
            };
        }
        // `entries` is the `Map.Entry` SET — a `Set`, not a list, which is what
        // makes `entries.hashCode()` the sum of the entry hashes rather than a
        // 31-fold and `keys == setOf(…)` order-insensitive. Each entry is a
        // [`HeapObj::Entry`], the same representation `for (e in map)` and
        // `map.map { … }` iterate.
        "entries" => {
            let out = with_obj(recv, |o| match o {
                HeapObj::Map(entries) => Some(entries.clone()),
                _ => None,
            })
            .flatten();
            return match out {
                Some(entries) => {
                    let view = alloc(HeapObj::Set(
                        entries
                            .into_iter()
                            .map(|(k, v)| alloc(HeapObj::Entry(k, v)))
                            .collect(),
                    ));
                    register_map_view(&view, recv, MapView::Entries);
                    Ok(view)
                }
                None => Err(format!(
                    "unresolved reference: entries on {}",
                    obj_label(recv)
                )),
            };
        }
        // `Map.toMap()` / `Map.toMutableMap()` — a COPY of the receiver in its
        // own iteration order, which is what makes `m.toMutableMap()` the
        // idiomatic way to get a writable map without disturbing `m`. Both were
        // `unresolved reference` here; the `Iterable<Pair>.toMap()` below is a
        // different receiver and does not reach a map.
        // `toMap(destination)` — for a `Map` and an `Iterable<Pair>` alike — is
        // `destination.apply { putAll(this) }`, so the destination's own class
        // (a `HashMap`'s order, a `TreeMap`'s sorting) decides the result.
        "toMap"
            if args.len() == 1
                && with_obj(&args[0], |o| matches!(o, HeapObj::Map(_))).unwrap_or(false) =>
        {
            kt_method(vm, &args[0], "putAll", std::slice::from_ref(recv))?;
            return Ok(args[0].clone());
        }
        "toMap" | "toMutableMap" if args.is_empty() => {
            if let Some(entries) = with_obj(recv, |o| match o {
                HeapObj::Map(entries) => Some(entries.clone()),
                _ => None,
            })
            .flatten()
            {
                // `Map.toMap()` collapses as `mapOf` does — an `EmptyMap` or a
                // `SingletonMap` below two entries — where `toMutableMap()`
                // is always a `LinkedHashMap`.
                let small = entries.len() <= 1;
                let copy = alloc(HeapObj::Map(entries));
                if name == "toMap" && small {
                    tag_literal(&copy);
                }
                return Ok(copy);
            }
        }
        "keys" | "values" => {
            // Snapshot the entries under a shared borrow, then allocate the
            // result list separately (allocating inside `with_obj` would re-borrow
            // the heap).
            // `keys` is a `Set`; `values` is a plain `Collection`, whose
            // `equals`/`hashCode` the JVM leaves as identity (and whose answer
            // even varies with the map implementation `mapOf` picked), so only
            // the key side gets set semantics here.
            let want_keys = name == "keys";
            let out = with_obj(recv, |o| match o {
                HeapObj::Map(entries) => Some(
                    entries
                        .iter()
                        .map(|(k, v)| if want_keys { k.clone() } else { v.clone() })
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .flatten();
            return match out {
                Some(items) => {
                    let (view, kind) = if want_keys {
                        (alloc(HeapObj::Set(items)), MapView::Keys)
                    } else {
                        (alloc(HeapObj::List(items)), MapView::Values)
                    };
                    register_map_view(&view, recv, kind);
                    Ok(view)
                }
                None => Err(format!(
                    "unresolved reference: {name} on {}",
                    obj_label(recv)
                )),
            };
        }
        // `Map.toList()` flattens to a `List<Pair<K, V>>` in iteration order —
        // the map's own order, so a `LinkedHashMap` keeps insertion order and a
        // `HashMap` keeps its bucket order. The generic sequence `toList` below
        // cannot serve this: it would hand back the `Entry` objects, which print
        // `1=a` where a `Pair` prints `(1, a)`.
        "toList" => {
            if let Some(entries) = with_obj(recv, |o| match o {
                HeapObj::Map(entries) => Some(entries.clone()),
                _ => None,
            })
            .flatten()
            {
                let out = entries
                    .into_iter()
                    .map(|(k, v)| alloc(HeapObj::Pair(k, v)))
                    .collect();
                return Ok(alloc(HeapObj::List(out)));
            }
        }
        // `toSortedMap()` is a `java.util.TreeMap`: the entries re-ordered by
        // NATURAL key order, which is what makes it observably different from
        // the receiver even though the entries are the same.
        "toSortedMap" => {
            if let Some(entries) = with_obj(recv, |o| match o {
                HeapObj::Map(entries) => Some(entries.clone()),
                _ => None,
            })
            .flatten()
            {
                let sorted = alloc(HeapObj::Map(entries));
                // `toSortedMap(comparator)` orders by the comparator instead.
                record_comparator(&sorted, args.first().filter(|c| is_comparator(c)).cloned());
                // Recording the discipline rather than sorting once: a `TreeMap`
                // stays in key order across later `put`s, which is exactly what
                // [`reorder`] maintains for the other sorted collections.
                set_order(vm, &sorted, CollOrder::Sorted);
                return Ok(sorted);
            }
        }
        // `MutableMap.putAll(from)` — every entry of `from` written in ITS
        // iteration order, a present key updated in place. Kotlin declares it
        // over a `Map` and over an `Iterable<Pair>`, and both spellings reach
        // here as the same entry sequence.
        "putAll" => {
            let from = args.first().cloned().unwrap_or(Value::Undef);
            let pairs: Vec<(Value, Value)> = match with_obj(&from, |o| match o {
                HeapObj::Map(entries) => Some(entries.clone()),
                _ => None,
            })
            .flatten()
            {
                Some(entries) => entries,
                None => as_iterable(&from)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|it| {
                        with_obj(it, |o| match o {
                            HeapObj::Pair(k, v) | HeapObj::Entry(k, v) => {
                                Some((k.clone(), v.clone()))
                            }
                            _ => None,
                        })
                        .flatten()
                    })
                    .collect(),
            };
            for (k, v) in pairs {
                // Located before the write, like every other map mutation here:
                // a user `equals` re-enters the VM, which cannot happen under
                // the mutable heap borrow.
                let at = key_position(vm, recv, &k);
                with_obj_mut(recv, |o| {
                    if let HeapObj::Map(entries) = o {
                        match at.and_then(|i| entries.get_mut(i)) {
                            Some(slot) => slot.1 = v,
                            None => entries.push((k, v)),
                        }
                    }
                });
            }
            return Ok(Value::Undef);
        }
        // `MutableMap.clear()` — and the index with it, since every position it
        // records is gone.
        "clear" if with_obj(recv, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false) => {
            with_obj_mut(recv, |o| {
                if let HeapObj::Map(entries) = o {
                    entries.clear();
                }
            });
            invalidate_key_index(recv);
            return Ok(Value::Undef);
        }
        // `MutableCollection.clear()` on a list or a set.
        "clear"
            if args.is_empty()
                && with_obj(recv, |o| matches!(o, HeapObj::List(_) | HeapObj::Set(_)))
                    .unwrap_or(false) =>
        {
            with_obj_mut(recv, |o| {
                if let HeapObj::List(items) | HeapObj::Set(items) = o {
                    items.clear();
                }
            });
            invalidate_key_index(recv);
            return Ok(Value::Undef);
        }
        // `put(k, v)` replaces unconditionally; `putIfAbsent(k, v)` writes only
        // when the key is absent. Both answer the PREVIOUS value or null, so
        // `putIfAbsent` returning non-null is exactly "the write did not
        // happen" — which is what distinguishes it from `getOrPut`, whose
        // answer is the value that ends up stored either way.
        "put" | "putIfAbsent" => {
            let k = args.first().cloned().unwrap_or(Value::Undef);
            let v = args.get(1).cloned().unwrap_or(Value::Undef);
            let at = key_position(vm, recv, &k);
            if name == "putIfAbsent" {
                if let Some(i) = at {
                    let prev = with_obj(recv, |o| match o {
                        HeapObj::Map(entries) => entries.get(i).map(|(_, v)| v.clone()),
                        _ => None,
                    })
                    .flatten();
                    if let Some(prev) = prev {
                        // A key mapped to NULL counts as absent, which is what
                        // `Map.putIfAbsent` is specified to do.
                        if !matches!(prev, Value::Undef) {
                            return Ok(prev);
                        }
                    }
                }
            }
            let prev = with_obj_mut(recv, |o| match o {
                HeapObj::Map(entries) => match at.and_then(|i| entries.get_mut(i)) {
                    Some(slot) => Some(std::mem::replace(&mut slot.1, v)),
                    None => {
                        entries.push((k, v));
                        None
                    }
                },
                _ => None,
            })
            .flatten();
            return Ok(prev.unwrap_or(Value::Undef));
        }
        // `getOrDefault(key, defaultValue)` answers the default for an ABSENT
        // key only — a key mapped to null answers that null, which is why the
        // test is the key's position and not the value that came back.
        //
        // The receiver must be checked: this match runs for every heap kind, and
        // `Result` declares a `getOrDefault` of its own that means something
        // else. Without the guard a `Result` reached the map body, found no key,
        // and answered the map form's SECOND argument — which a `Result` call
        // never passes, so every `runCatching { … }.getOrDefault(x)` was null.
        "getOrDefault" if with_obj(recv, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false) => {
            let k = args.first().cloned().unwrap_or(Value::Undef);
            return Ok(match key_position(vm, recv, &k) {
                Some(i) => with_obj(recv, |o| match o {
                    HeapObj::Map(entries) => entries.get(i).map(|(_, v)| v.clone()),
                    _ => None,
                })
                .flatten()
                .unwrap_or(Value::Undef),
                None => args.get(1).cloned().unwrap_or(Value::Undef),
            });
        }
        _ => {}
    }

    // Members shared by every ordered sequence — `List`, arrays, and ranges.
    // Handled once here, on a snapshot taken before any allocation, so the three
    // kinds can't drift apart member by member. A range is flagged because its
    // `first`/`last` are *properties* of the progression (defined even when it is
    // empty), where a list's are element accessors.
    //
    // WHICH kind comes from [`seq_kind_of`], not from a second match written
    // out here. This site used to answer the question itself, and the two
    // answers had already drifted: a materialized `Sequence` is a
    // `HeapObj::List`, so the local match called it a `List` and
    // `listOf<Int>().asSequence().first()` said `List is empty.` where Kotlin
    // says `Sequence is empty.` The `with_obj` below decides only WHETHER the
    // receiver is an ordered sequence at all.
    let ordered = with_obj(recv, |o| {
        matches!(
            o,
            HeapObj::List(_) | HeapObj::Set(_) | HeapObj::Array { .. } | HeapObj::Range(_)
        )
    })
    .unwrap_or(false);
    if ordered {
        let kind = seq_kind_of(recv);
        let range = with_obj(recv, |o| match o {
            HeapObj::Range(r) => Some(*r),
            _ => None,
        })
        .flatten();
        // `step` is a PROPERTY of a progression — `(1..10).step` is 1 and
        // `(1..10 step 3).step` is 3 — and it is the one range member the
        // element snapshot cannot answer, since the elements no longer say how
        // far apart they were. A DOWNWARD progression reports a NEGATIVE step:
        // `10 downTo 1` is `IntProgression.fromClosedRange(10, 1, -1)`, and the
        // sign is how the progression knows its direction.
        if name == "step" {
            if let Some(r) = range {
                return Ok(if r.long {
                    box_i64(r.step)
                } else {
                    Value::Int(r.step)
                });
            }
        }
        // `ClosedRange.start`/`endInclusive` — a range's `first` and `last`,
        // at its element type.
        if matches!(name, "start" | "endInclusive") && args.is_empty() {
            if let Some(r) = range {
                let n = if name == "start" { r.first } else { r.last() };
                return Ok(r.wrap(n));
            }
        }
        // `r.contains(x)` is the range's own bounds test, which takes either
        // integral width (see [`RangeObj::holds`]) and needs no elements —
        // the snapshot below would build every one of them first.
        if name == "contains" && args.len() == 1 {
            if let Some(r) = range {
                return Ok(Value::Bool(r.holds(&args[0], true)));
            }
        }
        // `(1..Int.MAX_VALUE).asSequence()` — a lazy pipeline whose SOURCE is
        // the range itself, stepped on demand. Snapshotting the elements first
        // would build two billion of them before the first `take` could stop it.
        if name == "asSequence" && args.is_empty() {
            if let Some(r) = range {
                return Ok(alloc(HeapObj::Gen {
                    block: None,
                    items: None,
                    seed: (r.count() > 0).then(|| r.value_at(0)),
                    step: recv.clone(),
                    stages: Vec::new(),
                }));
            }
        }
        let items = list_snapshot(recv).unwrap_or_default();
        if let Some(v) = sequence_member(
            vm,
            &items,
            Some(recv),
            kind,
            range.map(|r| (r.wrap(r.first), r.wrap(r.last()))),
            name,
            args,
        ) {
            return v;
        }
    }

    // The `kotlin.collections` extensions declared on `Map` itself that walk
    // its ENTRIES the way the `Iterable` ones walk elements: `count()` is
    // `size`, `asSequence()`/`asIterable()` view `entries`, and the bare
    // `any()`/`none()` test emptiness.
    if args.is_empty()
        && matches!(name, "count" | "asSequence" | "asIterable" | "any" | "none")
        && with_obj(recv, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false)
    {
        let entries = list_snapshot(recv).unwrap_or_default();
        if let Some(v) = sequence_member(
            vm,
            &entries,
            Some(recv),
            seq_kind_of(recv),
            None,
            name,
            args,
        ) {
            return v;
        }
    }

    // `Map` key lookup runs BEFORE the read-only block: locating a key uses the
    // hash-gated container equality, which re-enters the VM for a user
    // `equals`/`hashCode` and so cannot run under the heap borrow that block
    // holds.
    let is_map = with_obj(recv, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false);
    // `containsValue` scans the VALUES, so it is not a key lookup at all — but
    // it shares this block because comparing values uses the same container
    // equality, which may re-enter the VM for a user `equals`.
    if is_map && name == "containsValue" {
        let want = args.first().cloned().unwrap_or(Value::Undef);
        let values = with_obj(recv, |o| match o {
            HeapObj::Map(entries) => Some(entries.iter().map(|(_, v)| v.clone()).collect()),
            _ => None,
        })
        .flatten()
        .unwrap_or_else(Vec::new);
        return Ok(Value::Bool(values.iter().any(|v| value_eq(v, &want))));
    }
    // `getValue(key)` is the THROWING read: where `get` answers null for an
    // absent key, this raises, and the message names the key. A key mapped to
    // null is present, so the test is the key's position rather than the value
    // that came back — the same distinction `getOrDefault` makes.
    if is_map && name == "getValue" {
        let k = args.first().cloned().unwrap_or(Value::Undef);
        return match key_position(vm, recv, &k) {
            Some(i) => Ok(with_obj(recv, |o| match o {
                HeapObj::Map(entries) => entries.get(i).map(|(_, v)| v.clone()),
                _ => None,
            })
            .flatten()
            .unwrap_or(Value::Undef)),
            None => Err(format!(
                "java.util.NoSuchElementException: Key {} is missing in the map.",
                kotlin_string(&k)
            )),
        };
    }
    if is_map && matches!(name, "containsKey" | "get") {
        let k = args.first().cloned().unwrap_or(Value::Undef);
        let at = key_position(vm, recv, &k);
        return Ok(match name {
            "containsKey" => Value::Bool(at.is_some()),
            _ => at
                .and_then(|i| {
                    with_obj(recv, |o| match o {
                        HeapObj::Map(entries) => entries.get(i).map(|(_, v)| v.clone()),
                        _ => None,
                    })
                    .flatten()
                })
                .unwrap_or(Value::Undef),
        });
    }

    // `Result.getOrThrow()` RE-RAISES the parked failure, which the read-only
    // block below cannot do — it answers a value and has no way to start an
    // unwind. `getOrDefault` sits here with it because the two are one pair:
    // both read a success and differ only in what a failure gives back.
    if matches!(name, "getOrThrow" | "getOrDefault") {
        if let Some((value, err)) = result_parts(recv) {
            return Ok(match (name, err) {
                ("getOrThrow", Some(e)) => {
                    raise(vm, e);
                    Value::Undef
                }
                ("getOrDefault", Some(_)) => args.first().cloned().unwrap_or(Value::Undef),
                _ => value,
            });
        }
    }

    // A `Lazy` cell read through its OWN members rather than through a `by lazy`
    // binding (which the compiler forces at each read instead). `value` forces
    // and caches; `isInitialized()` reports whether that has happened, so it
    // must not force — asking the question would otherwise answer it.
    if matches!(name, "value" | "isInitialized") {
        let state = with_obj(recv, |o| match o {
            HeapObj::Lazy { thunk, value } => Some((thunk.clone(), value.clone())),
            _ => None,
        })
        .flatten();
        if let Some((thunk, cached)) = state {
            if name == "isInitialized" {
                return Ok(Value::Bool(cached.is_some()));
            }
            if let Some(v) = cached {
                return Ok(v);
            }
            // The thunk is user code and may allocate, so it runs with no heap
            // borrow held — the snapshot above is what releases it.
            let v = invoke_closure(vm, &thunk, &[])?;
            if unwinding() {
                return Ok(v);
            }
            with_obj_mut(recv, |o| {
                if let HeapObj::Lazy { value, .. } = o {
                    *value = Some(v.clone());
                }
            });
            return Ok(v);
        }
    }

    // `pair.copy(…)` / `triple.copy(…)` through a receiver the compiler could
    // not type (`xs.map { it.copy(second = 0) }`): the components, then a bit
    // mask of the ones the call wrote. An unwritten one keeps the receiver's.
    if name == "#tupleCopy" && args.len() == 4 {
        let mask = args[3].to_int();
        let pick = |i: usize, old: &Value| {
            if mask & (1 << i) != 0 {
                args[i].clone()
            } else {
                old.clone()
            }
        };
        let built = with_obj(recv, |o| match o {
            HeapObj::Pair(a, b) if mask & 4 == 0 => Some(HeapObj::Pair(pick(0, a), pick(1, b))),
            HeapObj::Triple(a, b, c) => Some(HeapObj::Triple(pick(0, a), pick(1, b), pick(2, c))),
            _ => None,
        })
        .flatten();
        return match built {
            Some(o) => Ok(alloc(o)),
            None => Err(format!("unresolved reference: copy on {}", obj_label(recv))),
        };
    }

    // A `Result`'s lambda-taking members, reached through a receiver the
    // compiler could not type.
    if matches!(
        name,
        "onSuccess" | "onFailure" | "getOrElse" | "map" | "recover"
    ) && args.len() == 1
        && result_parts(recv).is_some()
    {
        return result_hof(vm, recv, name, &args[0]);
    }

    // `Pair.toList()` / `Triple.toList()` — the tuple's components in order,
    // and the only way either becomes a collection. It sits OUTSIDE the
    // read-only block below because it ALLOCATES, and that block runs under a
    // shared heap borrow the allocator would have to take mutably.
    if name == "toList" {
        let parts = with_obj(recv, |o| match o {
            HeapObj::Pair(a, b) => Some(vec![a.clone(), b.clone()]),
            HeapObj::Triple(a, b, c) => Some(vec![a.clone(), b.clone(), c.clone()]),
            _ => None,
        })
        .flatten();
        if let Some(parts) = parts {
            return Ok(alloc_ro_list(parts));
        }
    }
    // `Map.Entry.toPair()` — the one conversion from an entry to a `Pair`,
    // which then prints `(k, v)` rather than `k=v`.
    if name == "toPair" && args.is_empty() {
        let kv = with_obj(recv, |o| match o {
            HeapObj::Entry(k, v) => Some((k.clone(), v.clone())),
            _ => None,
        })
        .flatten();
        if let Some((k, v)) = kv {
            return Ok(alloc(HeapObj::Pair(k, v)));
        }
    }

    // Read-only members.
    let res = with_obj(recv, |o| match (o, name) {
        // ── Map ──
        (HeapObj::Map(entries), "size") => Some(Value::Int(entries.len() as i64)),
        (HeapObj::Map(entries), "isEmpty") => Some(Value::Bool(entries.is_empty())),
        (HeapObj::Map(entries), "isNotEmpty") => Some(Value::Bool(!entries.is_empty())),
        // ── Pair ──
        // `key`/`value` alias `first`/`second`: iterating a `Map` yields
        // `Map.Entry`, which is carried as a `Pair` here, and an entry is read
        // through `it.key`/`it.value`.
        (HeapObj::Pair(a, _), "first" | "key") => Some(a.clone()),
        (HeapObj::Pair(_, b), "second" | "value") => Some(b.clone()),
        // ── Result ──
        (HeapObj::Res { err, .. }, "isSuccess") => Some(Value::Bool(err.is_none())),
        (HeapObj::Res { err, .. }, "isFailure") => Some(Value::Bool(err.is_some())),
        // `getOrNull()` is null on failure; `exceptionOrNull()` is null on
        // success. Both are the total readers of the union.
        (HeapObj::Res { value, err }, "getOrNull") => Some(match err {
            Some(_) => Value::Undef,
            None => value.clone(),
        }),
        (HeapObj::Res { err, .. }, "exceptionOrNull") => Some(err.clone().unwrap_or(Value::Undef)),
        // ── Triple ──
        (HeapObj::Triple(a, _, _), "first") => Some(a.clone()),
        (HeapObj::Triple(_, b, _), "second") => Some(b.clone()),
        (HeapObj::Triple(_, _, c), "third") => Some(c.clone()),
        // A `Map.Entry` has `key`/`value` and — unlike a `Pair` — no
        // `first`/`second`.
        (HeapObj::Entry(k, _), "key") => Some(k.clone()),
        (HeapObj::Entry(_, v), "value") => Some(v.clone()),
        // Every enum constant is `Comparable<E>` by `ordinal`. The member lives
        // here rather than being lowered like the other enum members, because a
        // compiler-generated body would have to exist per enum; the ordering is
        // the same for all of them. The JVM answers the ordinal DIFFERENCE, not
        // its sign — `Dir.NORTH.compareTo(Dir.WEST)` is `-3`.
        (HeapObj::Instance { class, fields, .. }, "compareTo") if is_enum_class(class) => {
            let mine = fields
                .iter()
                .find(|(n, _)| n == "ordinal")
                .map(|(_, v)| num_of(v));
            match (mine, args.first().and_then(enum_ordinal)) {
                (Some(x), Some(y)) => Some(Value::Int(x - y)),
                _ => None,
            }
        }
        // ── Instance property read (dynamic fallback when the compiler couldn't
        // statically resolve the receiver's class, e.g. `list[i].field`) ──
        (HeapObj::Instance { fields, .. }, _) => fields
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone()),
        _ => None,
    });
    match res.flatten() {
        Some(v) if is_lateinit_unset(&v) => Err(lateinit_fault(name)),
        Some(v) => Ok(v),
        None => Err(format!(
            "unresolved reference: {name} on {}",
            obj_label(recv)
        )),
    }
}

/// `Map.merge`/`compute`/`computeIfAbsent`/`computeIfPresent`, as the JDK's
/// `Map` defaults specify them:
///
/// * `merge(k, v, f)` — `v` must not be null; the new value is `v` for an absent
///   (or null-valued) key and `f(old, v)` otherwise.
/// * `compute(k, f)` — `f(k, old)`, `old` null when absent.
/// * `computeIfAbsent(k, f)` — `f(k)` only when the value is absent or null; the
///   present value is answered untouched.
/// * `computeIfPresent(k, f)` — `f(k, old)` only when a non-null value is there.
///
/// In every one a null result REMOVES the entry (and writes nothing), and the
/// answer is the new value — or null when nothing was stored.
fn map_remap(
    vm: &mut VM,
    name: &str,
    recv: &Value,
    extras: &[Value],
    clo: &Value,
) -> Result<Value, String> {
    let key = extras.first().cloned().unwrap_or(Value::Undef);
    let at = key_position(vm, recv, &key);
    let old = at
        .and_then(|i| {
            with_obj(recv, |o| match o {
                HeapObj::Map(entries) => entries.get(i).map(|(_, v)| v.clone()),
                _ => None,
            })
            .flatten()
        })
        .unwrap_or(Value::Undef);
    let absent = matches!(old, Value::Undef);
    let new = match name {
        "merge" => {
            let v = extras.get(1).cloned().unwrap_or(Value::Undef);
            if matches!(v, Value::Undef) {
                return Err("java.lang.NullPointerException".to_string());
            }
            if absent {
                v
            } else {
                invoke_closure(vm, clo, &[old, v])?
            }
        }
        "compute" => invoke_closure(vm, clo, &[key.clone(), old])?,
        "computeIfAbsent" if absent => invoke_closure(vm, clo, std::slice::from_ref(&key))?,
        "computeIfAbsent" => return Ok(old),
        _ if absent => return Ok(Value::Undef),
        _ => invoke_closure(vm, clo, &[key.clone(), old])?,
    };
    // The function may have written the map itself, so the key is looked up
    // again rather than trusted at its old position.
    let at = key_position(vm, recv, &key);
    let removing = matches!(new, Value::Undef);
    with_obj_mut(recv, |o| {
        if let HeapObj::Map(entries) = o {
            match (at, removing) {
                (Some(i), true) => {
                    entries.remove(i);
                }
                (Some(i), false) => entries[i].1 = new.clone(),
                (None, false) => entries.push((key.clone(), new.clone())),
                (None, true) => {}
            }
        }
    });
    if removing && at.is_some() {
        invalidate_key_index(recv);
    }
    Ok(new)
}

/// Which kind of receiver a shared sequence member was reached through.
///
/// The members themselves are kind-agnostic — that is the point of sharing one
/// implementation — but their DIAGNOSTICS are not: Kotlin's stdlib declares
/// `first`/`single` separately for `List`, `Array`, `Iterable` and
/// `CharSequence`, and each spells its own empty-receiver message. Passing only
/// a `hashed` flag (all a `Set`'s equality needed) left every kind answering
/// the `List` wording, so `arrayOf<Int>().first()` said `List is empty.`
#[derive(Clone, Copy, PartialEq, Eq)]
enum SeqKind {
    List,
    Array,
    /// An `IntRange`/`IntProgression`. Its shared members reach it as a plain
    /// `Iterable`, which is the `Collection` wording.
    Range,
    Set,
    /// A `String`/`StringBuilder` read as its characters.
    CharSeq,
    /// A lazy `Sequence`. Only a `generateSequence` pipeline is one here —
    /// `asSequence()` materializes into a `List`, and its diagnostics follow
    /// that representation rather than the type the source wrote.
    Seq,
}

impl SeqKind {
    /// Whether membership is hash-gated (a `Set`) rather than sequential; see
    /// [`member_eq`].
    fn hashed(self) -> bool {
        self == SeqKind::Set
    }

    /// Whether the receiver is a `java.util.Collection`, which decides which
    /// branch of `Iterable.sorted` runs — see [`ListImpl::Sorted`]. A range and
    /// a lazy sequence are `Iterable` only.
    fn is_collection(self) -> bool {
        matches!(
            self,
            SeqKind::List | SeqKind::Set | SeqKind::Array | SeqKind::CharSeq
        )
    }

    /// The `NoSuchElementException` detail for an empty receiver.
    fn empty(self) -> &'static str {
        match self {
            SeqKind::List => "List is empty.",
            SeqKind::Array => "Array is empty.",
            SeqKind::Set | SeqKind::Range => "Collection is empty.",
            SeqKind::CharSeq => "Char sequence is empty.",
            SeqKind::Seq => "Sequence is empty.",
        }
    }

    /// The `IllegalArgumentException` subject `single()` raises for a receiver
    /// with more than one element.
    fn more_than_one(self) -> &'static str {
        match self {
            SeqKind::List => "List",
            SeqKind::Array => "Array",
            SeqKind::Set | SeqKind::Range => "Collection",
            SeqKind::CharSeq => "Char sequence",
            SeqKind::Seq => "Sequence",
        }
    }

    /// The subject of a PREDICATE member's diagnostics, which is the receiver
    /// type the stdlib declared that member on — not always this receiver's own
    /// type. `first`/`single`/`find` are declared on `Iterable`, so a list
    /// receiver is a "Collection" to them; `last` needs to walk backwards and
    /// is declared on `List`, so the same receiver names itself there.
    fn predicate_subject(self, name: &str) -> &'static str {
        match self {
            SeqKind::List if name.starts_with("last") => "List",
            SeqKind::List | SeqKind::Set | SeqKind::Range => "Collection",
            _ => self.more_than_one(),
        }
    }

    /// `NoSuchElementException` for a predicate nothing matched. A
    /// `CharSequence` searches for a CHARACTER, so the noun changes with the
    /// subject.
    fn no_match(self, name: &str) -> String {
        format!(
            "java.util.NoSuchElementException: {} contains no {} matching the predicate.",
            self.predicate_subject(name),
            if self == SeqKind::CharSeq {
                "character"
            } else {
                "element"
            }
        )
    }

    /// `IllegalArgumentException` for a `single { … }` more than one element
    /// matched. Unlike [`SeqKind::no_match`] the noun here is always "element",
    /// even for a `CharSequence`.
    fn many_match(self, name: &str) -> String {
        format!(
            "java.lang.IllegalArgumentException: {} contains more than one matching element.",
            self.predicate_subject(name)
        )
    }

    /// The noun in `Empty X can't be reduced.` `reduceRight` walks backwards,
    /// which only an indexed receiver can do, so it is declared on `List` where
    /// `reduce` is declared on `Iterable` — and each names its own declaration.
    fn reduce_noun(self, name: &str) -> &'static str {
        match self {
            SeqKind::Array => "array",
            SeqKind::CharSeq => "char sequence",
            SeqKind::Seq => "sequence",
            SeqKind::List if name.starts_with("reduceRight") => "list",
            _ => "collection",
        }
    }
}

/// The result of a selector-driven extremum — `maxBy`/`minBy`/`maxOf`/`minOf`
/// and their `…OrNull` twins.
///
/// An empty receiver is null for the `…OrNull` spelling and a `NoSuchElement`
/// for the plain one. The exception is raised BARE: the whole extremum family
/// spells `throw NoSuchElementException()` with no argument, unlike
/// `first`/`last`/`single`, which name the receiver kind.
fn extremum_or(best: Option<Value>, name: &str) -> Result<Value, String> {
    match (best, name.ends_with("OrNull")) {
        (Some(v), _) => Ok(v),
        (None, true) => Ok(Value::Undef),
        (None, false) => Err("java.util.NoSuchElementException".to_string()),
    }
}

/// Which [`SeqKind`] a receiver presents to the shared higher-order members.
fn seq_kind_of(v: &Value) -> SeqKind {
    if matches!(v, Value::Str(_)) {
        return SeqKind::CharSeq;
    }
    // A materialized `Sequence` is carried as a `List` and would otherwise
    // answer the `List` wording — see [`SEQ_VIEW`].
    if is_sequence_view(v) {
        return SeqKind::Seq;
    }
    with_obj(v, |o| match o {
        HeapObj::Set(_) => SeqKind::Set,
        HeapObj::Map(_) => SeqKind::Set,
        HeapObj::Array { .. } => SeqKind::Array,
        HeapObj::Range(_) => SeqKind::Range,
        HeapObj::Gen { .. } => SeqKind::Seq,
        HeapObj::Builder { .. } => SeqKind::CharSeq,
        _ => SeqKind::List,
    })
    .unwrap_or(SeqKind::List)
}

/// The `NoSuchElementException` detail for an empty receiver: the kind's
/// own wording, or `ArrayDeque`'s, whose members declare their own.
fn empty_detail(kind: SeqKind, recv: Option<&Value>) -> &'static str {
    if is_deque(recv) {
        "ArrayDeque is empty."
    } else {
        kind.empty()
    }
}

/// The out-of-range diagnostic for `get`/`elementAt` on a `kind` receiver.
///
/// Four different exceptions, because four different stdlib declarations answer
/// the call. An ARRAY's `get` is the JVM's `aaload`, so it raises
/// `ArrayIndexOutOfBoundsException`. A `Set` or a progression has no positional
/// access at all: `Iterable.elementAt` walks and reports having run out. A
/// `CharSequence` raises the `String` subclass. And a `List` raises whichever
/// its IMPLEMENTATION does — see [`ListImpl`] for the table, which `recv`
/// carries the provenance for.
///
/// `recv` is `None` for the `String`-as-characters caller, which has no handle
/// and needs none.
fn index_fault(kind: SeqKind, recv: Option<&Value>, i: i64, len: usize) -> String {
    let plain =
        format!("java.lang.IndexOutOfBoundsException: Index {i} out of bounds for length {len}");
    match kind {
        SeqKind::Array => format!(
            "java.lang.ArrayIndexOutOfBoundsException: Index {i} out of bounds for length {len}"
        ),
        SeqKind::List => {
            let which = recv.and_then(|v| match v {
                Value::Obj(id) => LIST_IMPL.with(|t| t.borrow().get(id).copied()),
                _ => None,
            });
            // `array.asList()` wraps the array itself at every size.
            let over_array = recv
                .and_then(sublist_of)
                .is_some_and(|(p, _, _)| array_items(&p).is_some());
            if over_array {
                return format!(
                    "java.lang.ArrayIndexOutOfBoundsException: Index {i} out of bounds for length {len}"
                );
            }
            match (which, len) {
                // The builder collapses at NO size and words the fault its own
                // way, so it is decided before the two small-size rows.
                (Some(ListImpl::Builder | ListImpl::Deque), _) => {
                    format!("java.lang.IndexOutOfBoundsException: index: {i}, size: {len}")
                }
                // `LinkedList.checkElementIndex` at every size.
                (Some(ListImpl::Linked), _) => {
                    format!("java.lang.IndexOutOfBoundsException: Index: {i}, Size: {len}")
                }
                // `optimizeReadOnlyList` collapses BOTH read-only kinds at the
                // two small sizes, so the constructor stops mattering there.
                (Some(_), 0) => format!(
                    "java.lang.IndexOutOfBoundsException: \
                     Empty list doesn't contain element at index {i}."
                ),
                (Some(_), 1) => {
                    format!("java.lang.IndexOutOfBoundsException: Index: {i}, Size: 1")
                }
                // A literal of two or more is array-backed, and so is the
                // result of a `sorted…` over a collection — both wrap a bare
                // array, and both raise the ARRAY subclass.
                (Some(ListImpl::Literal | ListImpl::Sorted), _) => format!(
                    "java.lang.ArrayIndexOutOfBoundsException: \
                     Index {i} out of bounds for length {len}"
                ),
                _ => plain,
            }
        }
        // `Iterable.elementAt` and `Sequence.elementAt` are two declarations
        // with two messages — `Collection doesn't contain…` and `Sequence
        // doesn't contain…`. Measured on kotlinc 2.4.10 / JDK 21.0.12.
        SeqKind::Set | SeqKind::Range => format!(
            "java.lang.IndexOutOfBoundsException: Collection doesn't contain element at index {i}."
        ),
        SeqKind::Seq => format!(
            "java.lang.IndexOutOfBoundsException: Sequence doesn't contain element at index {i}."
        ),
        SeqKind::CharSeq => sioobe_index(i, len),
    }
}

/// The read-only members every ordered sequence shares — `List`, arrays, and
/// ranges. `range` carries `(first, last)` when the receiver is a range, whose
/// `first`/`last` are progression *properties* (defined even for an empty range)
/// rather than element accessors.
///
/// Returns `None` when `name` is not a sequence member at all, so the caller can
/// keep looking (a `Map`/`Pair`/instance member, or the unresolved-reference
/// diagnostic).
fn sequence_member(
    vm: &mut VM,
    items: &[Value],
    // The receiver handle, for the diagnostics that name its implementation
    // class. `None` from the `String`-as-characters caller, which has none.
    recv: Option<&Value>,
    kind: SeqKind,
    range: Option<(Value, Value)>,
    name: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    let hashed = kind.hashed();
    // Kotlin throws on `first()`/`last()`/`single()` over an empty sequence
    // rather than returning null, and the message NAMES the receiver kind.
    let need = |v: Option<Value>| -> Result<Value, String> {
        v.ok_or_else(|| {
            format!(
                "java.util.NoSuchElementException: {}",
                empty_detail(kind, recv)
            )
        })
    };
    let v = match name {
        "size" | "count" => Value::Int(items.len() as i64),
        // `indices` is `0..size - 1` on a `Collection`, an array and a
        // `CharSequence`, and `lastIndex` is `size - 1` on a `List`, an array and
        // a `CharSequence` — so -1 and the empty `0..-1` for an empty receiver.
        // A range and a lazy sequence are `Iterable`s and have neither.
        "indices" if args.is_empty() && !matches!(kind, SeqKind::Range | SeqKind::Seq) => {
            alloc(HeapObj::Range(RangeObj::new(
                0,
                items.len() as i64 - 1,
                RangeForm::Inclusive,
                false,
            )))
        }
        "lastIndex"
            if args.is_empty()
                && matches!(kind, SeqKind::List | SeqKind::Array | SeqKind::CharSeq) =>
        {
            Value::Int(items.len() as i64 - 1)
        }
        "isEmpty" => Value::Bool(items.is_empty()),
        "isNotEmpty" => Value::Bool(!items.is_empty()),
        // The no-predicate `any()`/`none()`: whether there is an element at
        // all (`Iterable.any()` is `iterator().hasNext()`).
        "any" if args.is_empty() => Value::Bool(!items.is_empty()),
        "none" if args.is_empty() => Value::Bool(items.is_empty()),
        "first" => match range {
            Some((first, _)) => first,
            None => return Some(need(items.first().cloned())),
        },
        "last" => match range {
            Some((_, last)) => last,
            None => return Some(need(items.last().cloned())),
        },
        // `get`/`elementAt` throw out of range; `getOrNull`/`elementAtOrNull`
        // answer null there. `first`/`last` above draw the same distinction
        // against their `…OrNull` forms.
        // Kotlin's `elementAt` on a `List` or an array IS `get`, so it faults
        // the way an INDEX does — naming the index and the length. Only the
        // kinds with no positional access fall back to the `Iterable` walk,
        // which reports having run out rather than a bound.
        //
        // Answering `List is empty.` here named neither the index nor the real
        // length, and said "empty" about a receiver that was not.
        "get" | "elementAt" => {
            let i = args.first().map(|v| v.to_int()).unwrap_or(0);
            return Some(
                match usize::try_from(i).ok().and_then(|i| items.get(i).cloned()) {
                    Some(v) => Ok(v),
                    None => Err(index_fault(kind, recv, i, items.len())),
                },
            );
        }
        "getOrNull" | "elementAtOrNull" => {
            let i = args.first().map(|v| v.to_int()).unwrap_or(0);
            usize::try_from(i)
                .ok()
                .and_then(|i| items.get(i).cloned())
                .unwrap_or(Value::Undef)
        }
        "firstOrNull" => items.first().cloned().unwrap_or(Value::Undef),
        "lastOrNull" => items.last().cloned().unwrap_or(Value::Undef),
        // `subList(from, to)` is the half-open slice, and unlike `take`/`drop`
        // it does NOT clamp — an out-of-range bound throws.
        // `slice(indices)` takes ONE argument — a range or any index sequence —
        // and picks those positions, where `subList(from, to)` takes two bounds.
        // Sharing an arm read the range as `from` and dropped the upper bound,
        // so `slice(0..1)` answered the whole receiver.
        //
        // The stdlib writes the `IntRange` overload as ONE span copy —
        // `subList(start, endInclusive + 1)` on a `List`, `copyOfRange` on an
        // array — so a bad range raises that call's fault, naming the span's
        // END. Every other index collection is one `get` per index and faults
        // as that read does.
        "slice" if args.len() == 1 => {
            if let Some((first, last)) = int_range_span(&args[0]) {
                if first > last {
                    return Some(Ok(alloc_ro_list(Vec::new())));
                }
                let to = last.wrapping_add(1);
                let fault = if kind == SeqKind::Array {
                    copy_range_fault(&own_array_desc(recv, items), first, to, items.len())
                } else {
                    sublist_fault(first, to, items.len())
                };
                if let Some(e) = fault {
                    return Some(Err(e));
                }
                return Some(Ok(alloc_ro_list(
                    items[first as usize..to as usize].to_vec(),
                )));
            }
            let idx = sequence_items(&args[0]);
            let mut out = Vec::with_capacity(idx.len());
            for i in idx {
                let i = i.to_int();
                match usize::try_from(i).ok().and_then(|i| items.get(i)) {
                    Some(v) => out.push(v.clone()),
                    None => return Some(Err(index_fault(kind, recv, i, items.len()))),
                }
            }
            return Some(Ok(alloc_ro_list(out)));
        }
        // `sliceArray` — `slice`'s array-valued twin: an `IntRange` is
        // `copyOfRange(start, endInclusive + 1)` (an empty range copies
        // nothing), any other index collection one array read per index.
        "sliceArray" if kind == SeqKind::Array && args.len() == 1 => {
            let desc = own_array_desc(recv, items);
            let out = match int_range_span(&args[0]) {
                Some((first, last)) if first > last => Vec::new(),
                Some((first, last)) => {
                    let to = last.wrapping_add(1);
                    if let Some(e) = copy_range_fault(&desc, first, to, items.len()) {
                        return Some(Err(e));
                    }
                    items[first as usize..to as usize].to_vec()
                }
                None => {
                    let mut out = Vec::new();
                    for i in sequence_items(&args[0]) {
                        let i = i.to_int();
                        match usize::try_from(i).ok().and_then(|i| items.get(i)) {
                            Some(v) => out.push(v.clone()),
                            None => return Some(Err(index_fault(kind, recv, i, items.len()))),
                        }
                    }
                    out
                }
            };
            return Some(Ok(alloc_array(HeapObj::Array { items: out, desc })));
        }
        "subList" => {
            let from = args.first().map(|v| v.to_int()).unwrap_or(0);
            let to = args
                .get(1)
                .map(|v| v.to_int())
                .unwrap_or(items.len() as i64);
            if let Some(e) = sublist_fault(from, to, items.len()) {
                return Some(Err(e));
            }
            let view = alloc(HeapObj::List(items[from as usize..to as usize].to_vec()));
            if let Some(parent) =
                recv.filter(|r| with_obj(r, |o| matches!(o, HeapObj::List(_))).unwrap_or(false))
            {
                set_sublist(&view, Some((parent.clone(), from as usize, to as usize)));
            }
            return Some(Ok(view));
        }
        // A sorted set built with a comparator finds its elements by that
        // comparator, not by `equals` — see [`COLL_CMP`].
        "contains" | "containsAll" if recv.and_then(comparator_of).is_some() => {
            let recv = recv.expect("guarded above");
            let wanted = match name {
                "contains" => args.first().cloned().into_iter().collect(),
                _ => args.first().map(sequence_items).unwrap_or_default(),
            };
            Value::Bool(wanted.iter().all(|w| key_position(vm, recv, w).is_some()))
        }
        "contains" => {
            let needle = args.first().cloned();
            Value::Bool(needle.is_some_and(|a| items.iter().any(|v| member_eq(vm, v, &a, hashed))))
        }
        // `Collection.containsAll` — every element of the argument present, by
        // the receiver's own equality rule. Vacuously true for an empty
        // argument, as on the JVM.
        "containsAll" => {
            let wanted = args.first().map(sequence_items).unwrap_or_default();
            Value::Bool(
                wanted
                    .iter()
                    .all(|w| items.iter().any(|v| member_eq(vm, v, w, hashed))),
            )
        }
        "indexOf" => {
            let needle = args.first().cloned();
            Value::Int(
                needle
                    .and_then(|a| items.iter().position(|v| member_eq(vm, v, &a, hashed)))
                    .map(|p| p as i64)
                    .unwrap_or(-1),
            )
        }
        "lastIndexOf" if args.len() == 1 => Value::Int(
            items
                .iter()
                .rposition(|v| member_eq(vm, v, &args[0], hashed))
                .map_or(-1, |p| p as i64),
        ),
        // `binarySearch(element)` over a list the caller has already sorted.
        //
        // THE MISS ANSWER IS NOT -1. Kotlin (and `java.util.Collections`) answer
        // `-(insertionPoint) - 1`, so a miss is always negative AND says where
        // the element would go — `listOf(1, 3).binarySearch(2)` is `-2`, not
        // `-1`. Returning `-1` for every miss would agree with the oracle only
        // when the insertion point happens to be 0.
        //
        // Which index a DUPLICATE run answers is unspecified in the contract and
        // is whatever the halving lands on, so this runs the same halving rather
        // than scanning: a linear search would answer the first of a tied run,
        // which is a different index the oracle does not produce.
        //
        // An unsorted receiver is undefined behaviour on both sides — the
        // stdlib does not check either — so no error is raised for one.
        "binarySearch" => {
            let Some(needle) = args.first().cloned() else {
                return Some(Err("binarySearch: an element is required".to_string()));
            };
            // `binarySearch(element, fromIndex, toIndex)` searches that range,
            // checked first — with the `List` wording of Kotlin's own
            // `rangeCheck`, or `java.util.Arrays`'s for an array.
            let int_arg = |i: usize| match args.get(i) {
                Some(Value::Int(n)) => Some(*n),
                _ => None,
            };
            let len = items.len() as i64;
            let (from, to) = (int_arg(1).unwrap_or(0), int_arg(2).unwrap_or(len));
            let fault = if kind == SeqKind::Array {
                if from > to {
                    Some(format!(
                        "java.lang.IllegalArgumentException: fromIndex({from}) > toIndex({to})"
                    ))
                } else if from < 0 || to > len {
                    let bad = if from < 0 { from } else { to };
                    Some(format!(
                        "java.lang.ArrayIndexOutOfBoundsException: Array index out of range: {bad}"
                    ))
                } else {
                    None
                }
            } else if from > to {
                Some(format!(
                    "java.lang.IllegalArgumentException: fromIndex ({from}) is greater than toIndex ({to})."
                ))
            } else if from < 0 {
                Some(format!(
                    "java.lang.IndexOutOfBoundsException: fromIndex ({from}) is less than zero."
                ))
            } else if to > len {
                Some(format!(
                    "java.lang.IndexOutOfBoundsException: toIndex ({to}) is greater than size ({len})."
                ))
            } else {
                None
            };
            if let Some(e) = fault {
                return Some(Err(e));
            }
            let mut lo: i64 = from;
            let mut hi: i64 = to - 1;
            let mut found: Option<i64> = None;
            while lo <= hi {
                let mid = (lo + hi) / 2;
                let c = value_cmp(&items[mid as usize], &needle);
                match c {
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid - 1,
                    std::cmp::Ordering::Equal => {
                        found = Some(mid);
                        break;
                    }
                }
            }
            Value::Int(found.unwrap_or(-(lo + 1)))
        }
        "sum" => sum_values(items, recv.is_some_and(is_int_array)),
        // An empty average is NaN in Kotlin, not an error.
        // `average()` answers a `Double` for every element type, so the boxed
        // elements widen here rather than accumulating at 32 bits.
        "average" => Value::Float(items.iter().map(num_f64).sum::<f64>() / items.len() as f64),
        // `max`/`min` throw on an empty sequence; the `…OrNull` pair answers
        // null instead. That is the only difference between them.
        //
        // Their `NoSuchElementException` carries NO message, unlike
        // `first`/`last`/`single`: the stdlib raises it bare
        // (`throw NoSuchElementException()`), so a `need`-shaped message here
        // would print a detail the JVM never does.
        "max" | "min" | "maxOrNull" | "minOrNull" => {
            let want_max = name.starts_with("max");
            let best = items.iter().cloned().reduce(|a, b| {
                // A floating-point receiver takes the `Math.min`/`Math.max`
                // overload, which PROPAGATES NaN rather than ordering it. The
                // comparator route agrees for `max` — the total order already
                // puts NaN on top — but disagrees for `min`, which would answer
                // the smallest number and leave the NaN behind.
                if matches!((&a, &b), (Value::Float(_), _) | (_, Value::Float(_)))
                    && (a.to_float().is_nan() || b.to_float().is_nan())
                {
                    return Value::Float(f64::NAN);
                }
                let take_b = (compare_vm(vm, &b, &a) == std::cmp::Ordering::Greater) == want_max;
                if take_b {
                    b
                } else {
                    a
                }
            });
            if name.ends_with("OrNull") {
                return Some(Ok(best.unwrap_or(Value::Undef)));
            }
            return Some(best.ok_or_else(|| "java.util.NoSuchElementException".to_string()));
        }
        // `flatten()` concatenates one nesting level; a non-iterable element has
        // no `Iterable` receiver in Kotlin, so it cannot occur here.
        "flatten" => {
            let mut out = Vec::new();
            for it in items {
                match iterable_items(vm, it) {
                    Ok(sub) => out.extend(sub),
                    Err(e) => return Some(Err(e)),
                }
            }
            return Some(Ok(alloc(HeapObj::List(out))));
        }
        // `zip(other)` pairs element-wise and stops at the shorter sequence.
        "zip" => {
            let other = match args.first().map(|a| iterable_items(vm, a)) {
                Some(Ok(items)) => items,
                Some(Err(e)) => return Some(Err(e)),
                None => Vec::new(),
            };
            let out: Vec<Value> = items
                .iter()
                .zip(other)
                .map(|(a, b)| alloc(HeapObj::Pair(a.clone(), b)))
                .collect();
            return Some(Ok(alloc(HeapObj::List(out))));
        }
        // `chunked(n)` splits into consecutive groups, the last one possibly
        // short; `windowed(n)` slides by one and — with the default
        // `partialWindows = false` — emits only full-length windows.
        // `chunked(size)` is `windowed(size, step = size, partialWindows = true)`
        // — Kotlin defines it that way, and sharing the walk here is what keeps
        // the two consistent once `step`/`partialWindows` are honoured. Dropping
        // them silently re-ran the defaults: `windowed(2, 2)` slid by one.
        "chunked" | "windowed" => {
            let n = args.first().map(|v| v.to_int()).unwrap_or(0);
            let chunking = name == "chunked";
            let step = if chunking {
                n
            } else {
                args.get(1).map(|v| v.to_int()).unwrap_or(1)
            };
            if let Err(e) = check_window_size_step(n, step) {
                return Some(Err(e));
            }
            let partial = chunking || args.get(2).is_some_and(truthy);
            return Some(Ok(alloc(HeapObj::List(windows_of(
                items,
                n as usize,
                step as usize,
                partial,
            )))));
        }
        // `toList` re-optimizes and its four neighbours do not: Kotlin's
        // `toList` ends in `optimizeReadOnlyList`, so a one-element receiver
        // comes back a `SingletonList`, while `toMutableList` is an `ArrayList`
        // by definition and the `as…` views wrap the receiver. Same elements,
        // different class, and the difference shows in an out-of-range message.
        "toList" => return Some(Ok(alloc_ro_list(items.to_vec()))),
        // `ByteArray.toUByteArray()` and its siblings: the same bits, read as
        // the unsigned type of the signed array's width.
        "toUByteArray" | "toUShortArray" | "toUIntArray" | "toULongArray" if args.is_empty() => {
            let (bits, from) = match name {
                "toUByteArray" => (8, "[B"),
                "toUShortArray" => (16, "[S"),
                "toUIntArray" => (32, "[I"),
                _ => (64, "[J"),
            };
            if recv.and_then(array_items).map(|(d, _)| d).as_deref() != Some(from) {
                return None;
            }
            return Some(Ok(alloc_array(HeapObj::Array {
                items: items
                    .iter()
                    .map(|v| make_unsigned(bits, num_i64(v) as u64))
                    .collect(),
                desc: format!("kotlin.{}", &name[2..]),
            })));
        }
        // `toIntArray()` and the other primitive-array conversions: the same
        // elements in an array of that descriptor.
        "toIntArray" | "toLongArray" | "toDoubleArray" | "toFloatArray" | "toBooleanArray"
        | "toCharArray" | "toShortArray" | "toByteArray"
            if args.is_empty() && kind != SeqKind::CharSeq =>
        {
            let desc = match name {
                "toIntArray" => "[I",
                "toLongArray" => "[J",
                "toDoubleArray" => "[D",
                "toFloatArray" => "[F",
                "toBooleanArray" => "[Z",
                "toCharArray" => "[C",
                "toShortArray" => "[S",
                _ => "[B",
            };
            // An unsigned array's elements convert to their signed storage
            // (`ubyteArrayOf(255u).toByteArray()` is `[-1]`).
            return Some(Ok(alloc_array(HeapObj::Array {
                items: items.iter().map(unsigned_storage_value).collect(),
                desc: desc.to_string(),
            })));
        }
        // `toTypedArray` answers a reference ARRAY (`Array<T>`), not a list: it
        // is `is Array<*>`, prints as `[L…;@hash` and has no `List` members.
        "toTypedArray" if args.is_empty() => {
            return Some(Ok(alloc_array(HeapObj::Array {
                items: items.to_vec(),
                desc: array_desc(items),
            })))
        }
        // `array.asList()` is `java.util.Arrays$ArrayList` over the ARRAY: a
        // write through it reaches the array, and a size change is refused —
        // the `subList` view machinery with the array as the backing store.
        "asList" if recv.is_some_and(|r| array_items(r).is_some()) => {
            let view = alloc(HeapObj::List(items.to_vec()));
            set_sublist(
                &view,
                Some((recv.cloned().unwrap_or(Value::Undef), 0, items.len())),
            );
            return Some(Ok(view));
        }
        "toMutableList" | "asList" | "asIterable" => {
            return Some(Ok(alloc(HeapObj::List(items.to_vec()))))
        }
        // A LAZY pipeline over the elements, not a tagged copy of them: the
        // laziness is observable, and not only as how often a lambda runs.
        // `listOf(1, 0).asSequence().map { 10 / it }.take(1).toList()` is
        // `[10]` in Kotlin — the second element is never mapped — where an
        // eager `map` divides by zero and reports a fault instead.
        "asSequence" => {
            return Some(Ok(alloc(HeapObj::Gen {
                block: None,
                items: Some(items.to_vec()),
                seed: None,
                step: Value::Undef,
                stages: Vec::new(),
            })))
        }
        // `withIndex()` pairs each element with its position. Kotlin's element
        // type is the data class `IndexedValue`, whose `index`/`value` are read
        // as ordinary properties and which prints as
        // `IndexedValue(index=0, value=a)` — so it is built as a data instance
        // rather than as a `Pair`, which would print `(0, a)`.
        "withIndex" => {
            let out = items
                .iter()
                .enumerate()
                .map(|(i, v)| indexed_value(i as i64, v.clone()))
                .collect();
            return Some(Ok(alloc(HeapObj::List(out))));
        }
        // `single()` — the element of a one-element sequence, and an error for
        // any other length. The predicate form is a higher-order member and
        // lives in `coll_hof`.
        "single" | "singleOrNull" if args.is_empty() => {
            return Some(match (items.len(), name) {
                (1, _) => Ok(items[0].clone()),
                (_, "singleOrNull") => Ok(Value::Undef),
                (0, _) => Err(format!(
                    "java.util.NoSuchElementException: {}",
                    empty_detail(kind, recv)
                )),
                _ => Err(format!(
                    "java.lang.IllegalArgumentException: {} has more than one element.",
                    kind.more_than_one()
                )),
            })
        }
        // `Iterable<Pair<K, V>>.toMap()` — the no-selector sibling of
        // `associate`, so it shares that member's duplicate-key rule: a later
        // pair overwrites an earlier one with an equal key, and the map keeps
        // FIRST-insertion order (`listOf(1 to 2, 1 to 3).toMap()` is `{1=3}`).
        //
        // A `Pair` and ONLY a `Pair`. `toMap` has no `Map.Entry` overload —
        // `m.entries.filter { … }.toMap()` is `none of the following candidates
        // is applicable` under kotlinc — and no `toMutableMap` sibling on an
        // `Iterable` either; that one is `Map.toMutableMap()`, which is a
        // different receiver and resolves elsewhere. Both were measured before
        // being excluded.
        "toMap" if args.is_empty() => {
            let mut entries: Vec<(Value, Value)> = Vec::with_capacity(items.len());
            for it in items {
                let Some((k, v)) = with_obj(it, |o| match o {
                    HeapObj::Pair(a, b) => Some((a.clone(), b.clone())),
                    _ => None,
                })
                .flatten() else {
                    return Some(Err(format!(
                        "unresolved reference: toMap on {}",
                        recv.map(obj_label)
                            .unwrap_or_else(|| kind.empty().to_string())
                    )));
                };
                match entries.iter_mut().find(|(ek, _)| value_eq(ek, &k)) {
                    Some(slot) => slot.1 = v,
                    None => entries.push((k, v)),
                }
            }
            // `toMap()` over pairs collapses as `mapOf` does — decided by the
            // RECEIVER's size, so two pairs with one key are a `LinkedHashMap`.
            let map = alloc(HeapObj::Map(entries));
            if items.len() <= 1 {
                tag_literal(&map);
            }
            return Some(Ok(map));
        }
        // `toSet` yields a `Set`; `distinct` yields a `List` with the same
        // elements — the pair Kotlin draws the distinction between. `toSet`
        // collapses as `setOf` does (`EmptySet`, `SingletonSet`), by the
        // RECEIVER's element count — `listOf(1, 1).toSet()` is a
        // `LinkedHashSet` of one; `toMutableSet` is always a `LinkedHashSet`.
        "toSet" => {
            let set = alloc(HeapObj::Set(distinct(vm, items)));
            if items.len() <= 1 {
                tag_literal(&set);
            }
            return Some(Ok(set));
        }
        "toMutableSet" => return Some(Ok(alloc(HeapObj::Set(distinct(vm, items))))),
        // `toCollection(destination)` adds each element to the destination —
        // whose own kind decides what a repeat or the order does — and answers
        // it.
        "toCollection" if args.len() == 1 => {
            for it in items {
                if let Err(e) = kt_method(vm, &args[0], "add", std::slice::from_ref(it)) {
                    return Some(Err(e));
                }
            }
            return Some(Ok(args[0].clone()));
        }
        // `toHashSet` is a `java.util.HashSet`, iterating in bucket order from
        // the capacity the stdlib asks for: `mapCapacity(size)` for a
        // collection or an array, `mapCapacity(12)` for any other `Iterable`
        // (a range), `mapCapacity(min(length, 128))` for a `CharSequence`, and
        // the no-argument default for a `Sequence`.
        "toHashSet" => {
            let cap = match kind {
                SeqKind::Seq => DEFAULT_CAPACITY,
                SeqKind::Range => map_capacity(12),
                SeqKind::CharSeq => map_capacity(items.len().min(128)),
                _ => map_capacity(items.len()),
            };
            let s = alloc(HeapObj::Set(distinct(vm, items)));
            set_order(vm, &s, CollOrder::Hash(cap));
            return Some(Ok(s));
        }
        "distinct" => return Some(Ok(alloc_ro_list(distinct(vm, items)))),
        // `filterNotNull` drops Kotlin `null` (carried as `Undef`) and always
        // answers a `List`, whichever kind the receiver was — it is the
        // type-narrowing member, not a `filter` overload.
        "filterNotNull" => {
            return Some(Ok(alloc(HeapObj::List(
                items
                    .iter()
                    .filter(|v| !matches!(v, Value::Undef))
                    .cloned()
                    .collect(),
            ))))
        }
        // `filterIsInstance<T>()` — the compiler passes `T`'s name (see the
        // reification arm in `compile_call`), and each element is tested as
        // `is T` tests it. `null` is an instance of nothing.
        "filterIsInstance" if args.len() == 1 => {
            let ty = args[0].to_str();
            return Some(Ok(alloc(HeapObj::List(
                items
                    .iter()
                    .filter(|v| !matches!(v, Value::Undef) && value_is_type(v, &ty))
                    .cloned()
                    .collect(),
            ))));
        }
        // The set operators are defined on any `Iterable` and all return a
        // `Set`, whichever kind the receiver was.
        "union" | "intersect" | "subtract" => {
            let other = args.first().map(sequence_items).unwrap_or_default();
            let out: Vec<Value> = match name {
                "union" => distinct(vm, &[items.to_vec(), other].concat()),
                "intersect" => distinct(vm, items)
                    .into_iter()
                    .filter(|x| other.iter().any(|y| value_eq(x, y)))
                    .collect(),
                _ => distinct(vm, items)
                    .into_iter()
                    .filter(|x| !other.iter().any(|y| value_eq(x, y)))
                    .collect(),
            };
            return Some(Ok(alloc(HeapObj::Set(out))));
        }
        // `shuffled(random)` — a shuffled COPY, declared on `Iterable`, so an
        // array (which has only the in-place `shuffle`) does not answer it.
        "shuffled" if args.len() <= 1 && !matches!(kind, SeqKind::Array | SeqKind::CharSeq) => {
            let rng = args.first().cloned().unwrap_or_else(random_default);
            // `Sequence.shuffled` is NOT the `Iterable` walk: it draws
            // `j = nextInt(buffer.size)` over a shrinking buffer, takes the
            // LAST element off, puts it at `j` and yields what was there —
            // a different permutation for the same seed.
            if kind == SeqKind::Seq {
                let mut buffer = items.to_vec();
                let mut out = Vec::with_capacity(buffer.len());
                while let Some(last) = buffer.pop() {
                    let j = match random_index(&rng, buffer.len() + 1) {
                        Ok(j) => j,
                        Err(e) => return Some(Err(e)),
                    };
                    out.push(if j < buffer.len() {
                        std::mem::replace(&mut buffer[j], last)
                    } else {
                        last
                    });
                }
                return Some(Ok(tag_sequence(alloc(HeapObj::List(out)))));
            }
            let mut out = items.to_vec();
            if let Err(e) = shuffle_with(&mut out, &rng) {
                return Some(Err(e));
            }
            return Some(Ok(alloc(HeapObj::List(out))));
        }
        // `random(random)`/`randomOrNull(random)` — one element at a drawn
        // index. An empty receiver is a `NoSuchElementException` whose message
        // names the receiver kind, or null for the `…OrNull` form.
        "random" | "randomOrNull" if args.len() <= 1 && kind != SeqKind::Seq => {
            if items.is_empty() {
                if name == "randomOrNull" {
                    return Some(Ok(Value::Undef));
                }
                let msg = match (kind, &range) {
                    (SeqKind::Range, Some((a, b))) => format!(
                        "Cannot get random in empty range: {}..{}",
                        kotlin_string(a),
                        kotlin_string(b)
                    ),
                    (SeqKind::Array, _) => "Array is empty.".to_string(),
                    (SeqKind::CharSeq, _) => "Char sequence is empty.".to_string(),
                    _ => "Collection is empty.".to_string(),
                };
                return Some(Err(format!("java.util.NoSuchElementException: {msg}")));
            }
            let rng = args.first().cloned().unwrap_or_else(random_default);
            return Some(random_index(&rng, items.len()).map(|i| items[i].clone()));
        }
        // `sortedArray()`/`sortedArrayDescending()`/`reversedArray()` answer an
        // ARRAY of the receiver's own kind, where `sorted()`/`reversed()`
        // answer a `List`. An empty receiver comes back as itself, as the
        // stdlib's `if (isEmpty()) return this` has it.
        "sortedArray" | "sortedArrayDescending" | "reversedArray"
            if kind == SeqKind::Array && args.is_empty() =>
        {
            if items.is_empty() {
                return recv.cloned().map(Ok);
            }
            let mut out = items.to_vec();
            if name == "reversedArray" {
                out.reverse();
            } else {
                sort_vm(vm, &mut out, name == "sortedArrayDescending");
            }
            let desc = own_array_desc(recv, &out);
            return Some(Ok(alloc_array(HeapObj::Array { items: out, desc })));
        }
        // `copyOf()` / `copyOf(newSize)` / `copyOfRange(from, to)` — a fresh
        // array of the receiver's own kind. `copyOf(n)` truncates or pads with
        // the kind's default (`null` for an object array, so `Array<T?>`), and
        // the faults are the stdlib's range check followed by
        // `Arrays.copyOfRange`'s and `System.arraycopy`'s, in that order.
        "copyOf" if kind == SeqKind::Array && args.len() <= 1 => {
            let desc = own_array_desc(recv, items);
            let n = args.first().map_or(items.len() as i64, Value::to_int);
            if n < 0 {
                return Some(Err(negative_array_size(n)));
            }
            let mut out: Vec<Value> = items.iter().take(n as usize).cloned().collect();
            out.resize(n as usize, array_zero(&desc));
            return Some(Ok(alloc_array(HeapObj::Array { items: out, desc })));
        }
        "copyOfRange" if kind == SeqKind::Array && args.len() == 2 => {
            let desc = own_array_desc(recv, items);
            let (from, to) = (args[0].to_int(), args[1].to_int());
            if let Some(e) = copy_range_fault(&desc, from, to, items.len()) {
                return Some(Err(e));
            }
            let out = items[from as usize..to as usize].to_vec();
            return Some(Ok(alloc_array(HeapObj::Array { items: out, desc })));
        }
        "sorted" | "sortedDescending" => {
            let mut out = items.to_vec();
            // `sort_vm`, not `sort_by(value_cmp)`: `sorted()` is declared over
            // `Comparable`, and a class that implements it is ordered by the
            // body it wrote. Without this a `List<Op>` sorted by heap slot.
            sort_vm(vm, &mut out, name == "sortedDescending");
            return Some(Ok(alloc_sorted_list(out, kind.is_collection())));
        }
        // `take`/`drop` clamp rather than fault: Kotlin returns the whole
        // sequence for an oversized `take` and an empty one for an oversized
        // `drop`. A negative count is an IllegalArgumentException there.
        "take" | "drop" => {
            let n = args.first().map(|v| v.to_int()).unwrap_or(0);
            if n < 0 {
                return Some(Err(format!(
                    "java.lang.IllegalArgumentException: Requested element count {n} is less than zero."
                )));
            }
            let n = (n as usize).min(items.len());
            let out = if name == "take" {
                items[..n].to_vec()
            } else {
                items[n..].to_vec()
            };
            return Some(Ok(alloc_ro_list(out)));
        }
        // The from-the-end pair. Same clamping and the same message on a
        // negative count as `take`/`drop`, counted from the other end: for a
        // count of `n`, `takeLast` keeps the tail and `dropLast` keeps
        // everything before it, so the two partition the receiver.
        "takeLast" | "dropLast" => {
            let n = args.first().map(|v| v.to_int()).unwrap_or(0);
            if n < 0 {
                return Some(Err(format!(
                    "java.lang.IllegalArgumentException: Requested element count {n} is less than zero."
                )));
            }
            let cut = items.len() - (n as usize).min(items.len());
            let out = if name == "takeLast" {
                items[cut..].to_vec()
            } else {
                items[..cut].to_vec()
            };
            return Some(Ok(alloc_ro_list(out)));
        }
        // `unzip` is `zip` run backwards: a list of pairs becomes a PAIR of
        // lists, `[(1, a), (2, b)]` → `([1, 2], [a, b])`.
        "unzip" => {
            let (mut lhs, mut rhs) = (Vec::with_capacity(items.len()), Vec::new());
            for it in items {
                match with_obj(it, |o| match o {
                    HeapObj::Pair(a, b) | HeapObj::Entry(a, b) => Some((a.clone(), b.clone())),
                    _ => None,
                })
                .flatten()
                {
                    Some((a, b)) => {
                        lhs.push(a);
                        rhs.push(b);
                    }
                    None => return Some(Err(format!("unresolved reference: {name} on List"))),
                }
            }
            return Some(Ok(alloc(HeapObj::Pair(
                alloc(HeapObj::List(lhs)),
                alloc(HeapObj::List(rhs)),
            ))));
        }
        // `zipWithNext()` pairs each element with its SUCCESSOR, so the result
        // is one shorter than the receiver and empty for a receiver of one. The
        // lambda overload transforms each pair instead and lives in `coll_hof`.
        "zipWithNext" => {
            let out: Vec<Value> = items
                .windows(2)
                .map(|w| alloc(HeapObj::Pair(w[0].clone(), w[1].clone())))
                .collect();
            return Some(Ok(alloc(HeapObj::List(out))));
        }
        // `joinToString(separator, prefix, postfix, limit, truncated)`. Only
        // the separator used to be read, so every affix was silently dropped
        // and `joinToString("-", "<", ">")` printed `1-2-3`.
        "joinToString" => Value::str(join_to_string(items, args, 0, None)),
        // An `Array`'s own `toString` is its identity hash, so `contentToString`
        // is the member that renders the ELEMENTS — and it is spelled the same
        // way a `List`'s `toString` is.
        "contentToString" => {
            return Some(Ok(Value::str(format!(
                "[{}]",
                items
                    .iter()
                    .map(kotlin_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))))
        }
        // `contentDeepToString` is `java.util.Arrays.deepToString`: an element
        // that is itself an array renders through the same walk, and one that
        // is an array already being rendered prints `[...]`.
        "contentDeepToString" if recv.is_some() => {
            let mut out = String::new();
            deep_to_string(recv.unwrap(), &mut Vec::new(), &mut out);
            return Some(Ok(Value::str(out)));
        }
        // `contentHashCode()` is `java.util.Arrays.hashCode`: seed 1, folded
        // `31 * h + element` at the array's element width.
        "contentHashCode" if args.is_empty() && recv.is_some_and(|r| array_items(r).is_some()) => {
            let desc = recv
                .and_then(array_items)
                .map(|(d, _)| d)
                .unwrap_or_default();
            return Some(Ok(Value::Int(array_content_hash(&desc, items) as i64)));
        }
        // `contentEquals` compares two arrays ELEMENT-WISE with `equals`, where
        // `==` on arrays is identity. A null argument is unequal.
        "contentEquals" if args.len() == 1 => {
            let other = list_snapshot(&args[0]);
            return Some(Ok(Value::Bool(other.is_some_and(|o| {
                o.len() == items.len() && o.iter().zip(items.iter()).all(|(a, b)| value_eq(a, b))
            }))));
        }
        // `asReversed()` is a REVERSED VIEW on the receiver, where `reversed()`
        // copies: a later write to the backing list shows through it.
        "asReversed" => {
            let rev = items.iter().rev().cloned().collect();
            // A `MutableList`'s reversed view is a `MutableList` that writes
            // through (see [`reversed_write`]); any other receiver's is read-only.
            let mutable = recv.is_some_and(|r| {
                ro_list(r).is_none()
                    && with_obj(r, |o| matches!(o, HeapObj::List(_))).unwrap_or(false)
            });
            let view = if mutable {
                alloc(HeapObj::List(rev))
            } else {
                alloc_ro_list(rev)
            };
            if let (Some(backing), Value::Obj(v)) = (recv, &view) {
                track_view(&view, backing);
                REVERSED_VIEWS.with(|t| t.borrow_mut().insert(*v, backing.clone()));
            }
            return Some(Ok(view));
        }
        // `orEmpty()` is declared on the NULLABLE receiver and answers an empty
        // collection for null. A receiver that reached here is not null, so the
        // member is the identity — the empty half never applies.
        "orEmpty" if recv.is_some() => return Some(Ok(recv.unwrap().clone())),
        "reversed" => {
            // `IntRange.reversed()` is an `IntProgression` counting down; a
            // list's is a plain reversed list.
            return Some(Ok(match range {
                Some((first, last)) => {
                    let unsigned = unsigned_box(&first).map_or(0, |u| u.0);
                    // A `ULongRange` stores its endpoints sign-flipped.
                    let bias = if unsigned == 64 { i64::MIN } else { 0 };
                    alloc(HeapObj::Range(RangeObj {
                        first: num_of(&last) ^ bias,
                        end: num_of(&first) ^ bias,
                        step: -1,
                        progression: true,
                        is_char: is_char(&first),
                        unsigned,
                        long: i64_box(&first).is_some(),
                    }))
                }
                None => alloc_ro_list(items.iter().rev().cloned().collect()),
            }));
        }
        _ => return None,
    };
    Some(Ok(v))
}

/// `componentN` for the ordered heap kinds (data-class field / list element /
/// pair half) — 1-based, as Kotlin destructuring uses.
fn component(recv: &Value, n: usize) -> Result<Value, String> {
    with_obj(recv, |o| match o {
        // `componentN` counts from the first primary-constructor property, so
        // destructuring an inheriting `data class` skips its inherited fields.
        HeapObj::Instance {
            fields,
            data_from,
            data_len,
            ..
        } => (n <= *data_len)
            .then(|| fields.get(data_from + n - 1).map(|(_, v)| v.clone()))
            .flatten(),
        HeapObj::List(items) | HeapObj::Set(items) | HeapObj::Array { items, .. } => {
            items.get(n - 1).cloned()
        }
        // `for ((k, v) in map)` destructures an entry exactly as it does a
        // pair — the two differ in display and equality, not in arity.
        // A `by lazy` cell has no components; the compiler forces every read of
        // one, so it never reaches user code in the first place.
        HeapObj::Lazy { .. } | HeapObj::Res { .. } => None,
        HeapObj::Triple(a, b, c) => match n {
            1 => Some(a.clone()),
            2 => Some(b.clone()),
            3 => Some(c.clone()),
            _ => None,
        },
        HeapObj::Pair(a, b) | HeapObj::Entry(a, b) => match n {
            1 => Some(a.clone()),
            2 => Some(b.clone()),
            _ => None,
        },
        HeapObj::Map(_)
        | HeapObj::Closure { .. }
        | HeapObj::Comparator(_)
        | HeapObj::Random(_)
        | HeapObj::JRandom(_)
        | HeapObj::Regex(_)
        | HeapObj::RegexMatch { .. }
        | HeapObj::MatchGroup { .. }
        | HeapObj::Coro { .. }
        | HeapObj::CoroIter { .. }
        | HeapObj::GenIter { .. }
        | HeapObj::Observed { .. }
        | HeapObj::F32(_)
        | HeapObj::I64(_)
        | HeapObj::Narrow { .. }
        | HeapObj::Unsigned { .. }
        | HeapObj::Big(_)
        | HeapObj::Gen { .. }
        | HeapObj::Grouping { .. }
        | HeapObj::Iter { .. }
        | HeapObj::Klass { .. }
        | HeapObj::Range(_)
        | HeapObj::FloatRange { .. }
        | HeapObj::Builder { .. }
        | HeapObj::Exc { .. } => None,
    })
    .flatten()
    .ok_or_else(|| {
        // `List.componentN` / `Array.componentN` are `get(N - 1)`, so a short
        // receiver raises the same index fault `get` does.
        let len = with_obj(recv, |o| match o {
            HeapObj::List(items) | HeapObj::Array { items, .. } => Some(items.len()),
            _ => None,
        })
        .flatten();
        match len {
            Some(len) => index_fault(seq_kind_of(recv), Some(recv), n as i64 - 1, len),
            None => format!("no component{n} on {}", obj_label(recv)),
        }
    })
}

/// Whether `v` is an `IntArray` (or a `ShortArray`/`ByteArray`, which Kotlin
/// sums as `Int`).
fn is_int_array(v: &Value) -> bool {
    with_obj(
        v,
        |o| matches!(o, HeapObj::Array { desc, .. } if matches!(desc.as_str(), "[I" | "[S" | "[B")),
    )
    .unwrap_or(false)
}

/// Sum a list of numbers — `Int` result when every element is integral, else
/// `Double` (Kotlin `List<Int>.sum()` / `List<Double>.sum()`).
///
/// Integral totals wrap at 64 bits; `int32` (an `IntArray` receiver) wraps them
/// at 32, as Kotlin's `Int` addition does. A plain `List` cannot say whether
/// its integers are `Int`s or unboxed `Long`s, so its width is applied by the
/// compiler, from the static element type.
fn sum_values(items: &[Value], int32: bool) -> Value {
    // `Iterable<UInt>.sum()` is a `UInt` (`ULong` over `ULong`s), wrapping at
    // its width; `UByte`/`UShort` sums are `UInt`s too.
    let unsigned: Option<Vec<(u8, u64)>> = items.iter().map(unsigned_box).collect();
    if let Some(us) = unsigned.filter(|us| !us.is_empty()) {
        let bits = us.iter().map(|u| u.0).max().unwrap_or(32).max(32);
        return make_unsigned(bits, us.iter().fold(0u64, |t, u| t.wrapping_add(u.1)));
    }
    // Integral totals WRAP, as the JVM's `long` (and, narrowed by the
    // caller, `int`) addition does — `longArrayOf(Long.MAX_VALUE, 1).sum()` is
    // `Long.MIN_VALUE`, not an overflow.
    let wrapping = |items: &[Value]| items.iter().map(num_i64).fold(0i64, i64::wrapping_add);
    // `Iterable<Byte>.sum()` / `Iterable<Short>.sum()` are `Int` totals.
    if items.iter().any(|v| narrow_box(v).is_some())
        && items
            .iter()
            .all(|v| narrow_box(v).is_some() || matches!(v, Value::Int(_)))
    {
        return Value::Int(i64::from(wrapping(items) as i32));
    }
    if items.iter().all(|v| matches!(v, Value::Int(_))) {
        let total = wrapping(items);
        return Value::Int(if int32 {
            i64::from(total as i32)
        } else {
            total
        });
    }
    // `LongArray.sum()` / `List<Long>.sum()` answers a `Long`, so a run of boxed
    // ones sums integrally and re-boxes rather than widening to `Double`.
    if !items.is_empty()
        && items
            .iter()
            .all(|v| i64_box(v).is_some() || matches!(v, Value::Int(_)))
    {
        return box_i64(wrapping(items));
    }
    // `List<Float>.sum()` accumulates at 32-bit width and answers a `Float`, so
    // it neither widens the elements nor renders through `Double`'s rules.
    if !items.is_empty() && items.iter().all(|v| f32_box(v).is_some()) {
        let total: f32 = items.iter().map(|v| num_f64(v) as f32).sum();
        return box_f32(total as f64);
    }
    Value::Float(items.iter().map(num_f64).sum())
}

/// `recv[index]` — list element (bounds-checked) or map value (null if absent).
fn index_get(vm: &mut VM, recv: &Value, index: &Value) -> Result<Value, String> {
    note_op("get", recv, 1);
    comod_check(recv)?;
    // An in-range read of a `subList`/`asList` view is a read of its backing
    // list, with no re-copy of the view: what keeps an indexed loop over a
    // view linear while the backing is being written.
    if let (Some((backing, from, to)), Value::Int(i)) = (sublist_of(recv), index) {
        if (0..(to - from) as i64).contains(i) {
            return index_get(vm, &backing, &Value::Int(from as i64 + i));
        }
    }
    // `s[i]` is a `Char`, indexed by UTF-16 code unit — the same basis
    // `String.length` uses.
    if let Value::Str(s) = recv {
        let i = index.to_int();
        let len = s.encode_utf16().count();
        return match usize::try_from(i)
            .ok()
            .and_then(|i| s.encode_utf16().nth(i))
        {
            Some(u) => Ok(char_of(u as i64)),
            None => Err(sioobe_index(i, len)),
        };
    }
    // `sb[i]` indexes the builder's code units, with the same diagnostic a
    // `String` gives.
    if let Some(units) = builder_units(recv) {
        let i = index.to_int();
        return match usize::try_from(i).ok().and_then(|i| units.get(i)) {
            Some(u) => Ok(char_of(*u as i64)),
            None => Err(sioobe_index(i, units.len())),
        };
    }
    if let Some(r) = named_group(recv, index) {
        return r;
    }
    // A `Map` key search runs first and OUTSIDE the heap borrow below: it is
    // hash-gated container equality, which re-enters the VM for a user
    // `equals`/`hashCode`.
    if with_obj(recv, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false) {
        let at = key_position(vm, recv, index);
        // Map get returns null (Kotlin `V?`) when the key is absent.
        return Ok(at
            .and_then(|i| {
                with_obj(recv, |o| match o {
                    HeapObj::Map(entries) => entries.get(i).map(|(_, v)| v.clone()),
                    _ => None,
                })
                .flatten()
            })
            .unwrap_or(Value::Undef));
    }
    // `xs[i]` and `xs.get(i)` are the same call in Kotlin and must fault
    // identically, so both route through [`index_fault`] — which for a `List`
    // names the implementation class its provenance recorded. The array arm
    // keeps the JVM's `aaload` exception; a `Set` reaches here only defensively
    // (Kotlin gives it no positional `get`) and is read as an array.
    let out = with_obj(recv, |o| {
        let (items, kind) = match o {
            HeapObj::List(items) => (items, SeqKind::List),
            HeapObj::Set(items) | HeapObj::Array { items, .. } => (items, SeqKind::Array),
            _ => return Err(format!("{} does not support indexing", obj_label(recv))),
        };
        let i = index.to_int();
        match usize::try_from(i).ok().and_then(|i| items.get(i)) {
            Some(v) => Ok(v.clone()),
            None => Err(index_fault(kind, Some(recv), i, items.len())),
        }
    });
    out.unwrap_or_else(|| Err("indexing a non-object value".to_string()))
}

/// A hashable stand-in for the [`Value`]s a `Map` key can take, used only to
/// bucket them inside [`KeyIndex`].
///
/// Two keys that [`member_eq`] calls equal MUST produce the same `IndexKey`, or
/// a lookup would MISS where the scan it replaces would hit. The reverse costs
/// nothing — candidates in a bucket are all confirmed with `member_eq` — so a
/// collision is free and only a missing one would be a bug. [`index_key`]
/// therefore declines, answering `None`, for every value whose equality is not
/// decidable from its representation alone.
#[derive(PartialEq, Eq, Hash)]
enum IndexKey {
    Int(i64),
    Str(String),
    Bool(bool),
    /// A `Char`, whose reserved-region handle IS its value.
    Char(u32),
    Null,
}

/// The bucket `v` belongs in, or `None` when no provably-correct one exists.
///
/// Every REAL heap object declines, and that is the whole safety argument: a
/// class instance compares through a user `equals`/`hashCode` override that only
/// the VM can run, a `List`/`Map` compares structurally through its elements,
/// and neither answer is a function of the handle. A `Char` is the one `Obj`
/// that is exempt, its handle being its value.
///
/// A `Float` declines too. A map is a HASHED collection here, so its equality is
/// `hashCode` then `equals` (see [`hash_eq_vm`]) rather than the numeric
/// [`value_eq`], and `1.hashCode()` is `1` where `(1.0).hashCode()` is
/// `1072693248` — so an `Int` and a `Float` of the same magnitude are NOT the
/// same key, and bucketing a float alongside an integer would only add a
/// collision. Declining keeps the float out of the index entirely, which is the
/// same answer with less machinery.
fn index_key(v: &Value) -> Option<IndexKey> {
    Some(match v {
        Value::Int(n) => IndexKey::Int(*n),
        Value::Str(s) => IndexKey::Str(s.as_str().to_string()),
        Value::Bool(b) => IndexKey::Bool(*b),
        Value::Undef => IndexKey::Null,
        Value::Obj(id) => match char_code(v) {
            Some(_) => IndexKey::Char(*id),
            None => return None,
        },
        _ => return None,
    })
}

/// A `Map`'s key → position accelerator.
///
/// Entries live in a `Vec` because insertion position is what every iteration,
/// every `toString` and the `HashMap` bucket reordering are derived from, so
/// finding a key was a linear scan — and `key_position` CLONED every key before
/// scanning, so `n` puts cost O(n²) in both comparisons and allocations. 20k
/// puts took 38.25s against 2.20s for 5k.
///
/// The index is an accelerator, never the authority. Three things follow from
/// that and are what make it safe:
///
///   * A candidate is confirmed with [`member_eq`] — the same predicate the scan
///     used — so a bucket collision cannot produce a wrong hit.
///   * A key with no [`IndexKey`] sets `unindexed`, and while that is non-zero
///     the index declines every lookup and the scan runs. So a map keyed by
///     class instances behaves exactly as it did.
///   * `built_len` records how many entries the index was built over.
///     `entries.len()` larger means keys were APPENDED — the shape a loop
///     filling a map takes — and only the tail is indexed. Smaller means a
///     removal shifted positions, and the index is rebuilt. Both are checked on
///     every lookup, so no write site has to remember to call anything.
///
/// The one shape those checks cannot see is a permutation that leaves the length
/// alone, which is what `HashMap`'s bucket [`reorder`] does; that calls
/// [`invalidate_key_index`] itself.
#[derive(Default)]
struct KeyIndex {
    by_key: std::collections::HashMap<IndexKey, Vec<usize>>,
    /// Indexed keys that had no `IndexKey`. While non-zero the index declines.
    unindexed: usize,
    /// How many entries `by_key` covers.
    built_len: usize,
}

thread_local! {
    /// Heap handle → that `Map`'s [`KeyIndex`].
    ///
    /// A side table for the same reason [`COLL_ORDER`] is one: `HeapObj::Map` is
    /// matched at ~55 sites that want the entries and nothing else.
    static MAP_INDEX: RefCell<std::collections::HashMap<u32, KeyIndex>> =
        RefCell::new(std::collections::HashMap::new());
}

/// Drop a map's index, forcing a rebuild on its next lookup. Called where
/// entries MOVE without the length changing — the one mutation `built_len`
/// cannot detect.
fn invalidate_key_index(v: &Value) {
    if let Value::Obj(id) = v {
        MAP_INDEX.with(|t| t.borrow_mut().remove(id));
    }
}

/// Candidate positions for `q` among `recv`'s map keys, or `None` when the index
/// declines and the caller must scan.
///
/// The heap borrow and the `MAP_INDEX` borrow are both released before the
/// caller confirms, because [`member_eq`] can re-enter the VM and allocate.
fn key_index_candidates(recv: &Value, q: &Value) -> Option<Vec<usize>> {
    let Value::Obj(id) = recv else { return None };
    let key = index_key(q)?;
    MAP_INDEX.with(|t| {
        let mut table = t.borrow_mut();
        let idx = table.entry(*id).or_default();
        // Bring the index up to date with what the map now holds, under one
        // short heap borrow. A pure append costs only the appended keys.
        let repaired = with_obj(recv, |o| {
            let HeapObj::Map(entries) = o else {
                return false;
            };
            if entries.len() < idx.built_len {
                idx.by_key.clear();
                idx.unindexed = 0;
                idx.built_len = 0;
            }
            for (i, (k, _)) in entries.iter().enumerate().skip(idx.built_len) {
                match index_key(k) {
                    Some(key) => idx.by_key.entry(key).or_default().push(i),
                    None => idx.unindexed += 1,
                }
            }
            idx.built_len = entries.len();
            true
        })
        .unwrap_or(false);
        if !repaired || idx.unindexed > 0 {
            return None;
        }
        Some(idx.by_key.get(&key).cloned().unwrap_or_default())
    })
}

/// The index of the element (or map key) of `recv` that equals `v`.
///
/// Kept apart from the mutating members that need it because structural equality
/// re-enters the heap — comparing two lists compares their elements — so the
/// search must run under a *shared* borrow. Nesting it inside the `borrow_mut`
/// the mutation takes would panic, which is why every mutator below locates
/// first and mutates second.
fn key_position(vm: &mut VM, recv: &Value, v: &Value) -> Option<usize> {
    // A sorted collection built with a comparator finds its element by that
    // comparator alone, as `TreeMap.getEntryUsingComparator` does — `equals`
    // and `hashCode` never enter it, so the key index cannot answer either.
    if let Some(cmp) = comparator_of(recv) {
        let keys = with_obj(recv, |o| match o {
            HeapObj::Set(items) => items.clone(),
            HeapObj::Map(entries) => entries.iter().map(|(k, _)| k.clone()).collect(),
            _ => Vec::new(),
        })
        .unwrap_or_default();
        return keys.iter().position(|k| cmp_same(vm, &cmp, v, k));
    }
    // A `Map` asks its [`KeyIndex`] first. The candidates it answers with are
    // still confirmed below with the same `member_eq` the scan uses, so this
    // changes which keys are COMPARED and nothing about the verdict.
    if let Some(cands) = key_index_candidates(recv, v) {
        for i in cands {
            let k = with_obj(recv, |o| match o {
                HeapObj::Map(entries) => entries.get(i).map(|(k, _)| k.clone()),
                _ => None,
            })
            .flatten();
            match k {
                Some(k) if member_eq(vm, &k, v, true) => return Some(i),
                Some(_) => {}
                // The map shrank under us; fall through to the scan.
                None => break,
            }
        }
        // A complete index that named no match IS the answer: every stored key
        // has an `IndexKey`, and two equal keys share one.
        if with_obj(recv, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false) {
            return None;
        }
    }
    // Extracted before the scan for the reason above, and because a user
    // `equals` re-enters the VM and can allocate.
    let (keys, hashed) = with_obj(recv, |o| match o {
        HeapObj::List(items) | HeapObj::Array { items, .. } => (items.clone(), false),
        HeapObj::Set(items) => (items.clone(), true),
        HeapObj::Map(entries) => (entries.iter().map(|(k, _)| k.clone()).collect(), true),
        _ => (Vec::new(), false),
    })?;
    keys.iter().position(|x| member_eq(vm, x, v, hashed))
}

/// Store `value` at `i`, or the JVM's out-of-bounds diagnostic.
///
/// `kind` is the exception-class prefix: `"Array"` for an array store, which
/// the JVM checks with `aastore` and reports as
/// `ArrayIndexOutOfBoundsException`, and `""` for a `MutableList` store, which
/// goes through `ArrayList.set` and reports the plain
/// `IndexOutOfBoundsException`. Both carry the same message text.
fn store_at(items: &mut [Value], i: i64, value: Value, kind: &str) -> Result<(), String> {
    match usize::try_from(i).ok().and_then(|i| items.get_mut(i)) {
        Some(slot) => {
            *slot = value;
            Ok(())
        }
        None => Err(format!(
            "java.lang.{kind}IndexOutOfBoundsException: Index {i} out of bounds for length {}",
            items.len()
        )),
    }
}

/// `recv[index] = value` — list set (bounds-checked) or map put.
fn index_set(vm: &mut VM, recv: &Value, index: &Value, value: Value) -> Result<(), String> {
    // `m[k] = v` through a `withDefault` view writes the map it wraps.
    if let Some((map, _)) = default_map_of(recv) {
        return index_set(vm, &map, index, value);
    }
    note_op("set", recv, 2);
    comod_check(recv)?;
    // `range[k] = v` on a sorted map's range view is its `put`.
    refresh_sorted_view(vm, recv);
    if let Some(r) = sorted_view_write(vm, recv, "put", &[index.clone(), value.clone()]) {
        return r.map(|_| ());
    }
    let before = mod_len(recv);
    let out = index_set_inner(vm, recv, index, value);
    // A new key appended to a `HashMap` belongs in its bucket, not at the end —
    // which the next reader of its order will put it in. A write over an
    // existing key moves nothing.
    if before.is_none() || mod_len(recv) != before {
        mark_unordered(recv);
    }
    note_mod(recv, "set", before);
    out
}

fn index_set_inner(vm: &mut VM, recv: &Value, index: &Value, value: Value) -> Result<(), String> {
    // A `ByteArray`/`ShortArray` element is stored boxed (see [`narrow_elem`]),
    // and the box is allocated before the heap is borrowed for the store.
    let desc = with_obj(recv, |o| match o {
        HeapObj::Array { desc, .. } => Some(desc.clone()),
        _ => None,
    })
    .flatten();
    let value = match desc {
        Some(d) => narrow_elem(&d, value),
        None => value,
    };
    let pair = [index.clone(), value.clone()];
    if let Some(r) = sublist_write(vm, recv, "set", &pair, &mut |vm| {
        index_set(vm, recv, &pair[0], pair[1].clone()).map(|()| Value::Undef)
    }) {
        return r.map(|_| ());
    }
    if let Some(e) = ro_list_fault(vm, recv, "set", &[index.clone(), value.clone()]) {
        return Err(e.to_string());
    }
    if let Some(e) = ro_coll_fault(vm, recv, "put", &[index.clone(), value.clone()]) {
        return Err(e.to_string());
    }
    // Only a `Map` looks its slot up by equality; a list/array indexes by
    // position, so it must not pay for the scan.
    let is_map = with_obj(recv, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false);
    let at = if is_map {
        key_position(vm, recv, index)
    } else {
        None
    };
    let out = with_obj_mut(recv, |o| match o {
        // A store past the end names its bound, and the two receivers do not
        // raise the same class: an array's store is a JVM `aastore`, so it
        // faults as `ArrayIndexOutOfBoundsException`, where a `MutableList`'s
        // goes through `ArrayList.set` and faults as the plain
        // `IndexOutOfBoundsException`. The message text is shared.
        HeapObj::List(items) => store_at(items, index.to_int(), value, ""),
        HeapObj::Array { items, .. } => store_at(items, index.to_int(), value, "Array"),
        HeapObj::Map(entries) => {
            match at.and_then(|i| entries.get_mut(i)) {
                Some(slot) => slot.1 = value,
                None => entries.push((index.clone(), value)),
            }
            Ok(())
        }
        // `sb[i] = c` — `kotlin.text`'s operator spelling of `setCharAt`.
        HeapObj::Builder { units, .. } => {
            let i = index.to_int();
            match usize::try_from(i).ok().filter(|i| *i < units.len()) {
                Some(i) => {
                    units[i] = char_code(&value).unwrap_or_else(|| value.to_int()) as u16;
                    Ok(())
                }
                None => Err(sioobe_index(i, units.len())),
            }
        }
        _ => Err(format!(
            "{} does not support indexed assignment",
            obj_label(recv)
        )),
    });
    let _ = vm;
    out.unwrap_or_else(|| Err("indexing a non-object value".to_string()))
}

/// Structural equality — `==` over heap objects (recursively) and value
/// equality over primitives, class first the way a boxed number's `equals`
/// is: an integral value never equals a floating-point one.
pub fn value_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        // An unsigned value equals one of its own type and value only: a
        // `UInt` is never equal to an `Int` or a `ULong`.
        _ if unsigned_box(a).is_some() || unsigned_box(b).is_some() => {
            unsigned_box(a) == unsigned_box(b)
        }
        // `BigInteger.equals` holds only against another `BigInteger`.
        _ if big_box(a).is_some() || big_box(b).is_some() => big_box(a) == big_box(b),
        // A boxed `Float` compares by its VALUE and not by its handle, which is
        // what Kotlin's `==` (`equals`) does for a boxed primitive. `Float
        // .equals` compares `floatToIntBits`, so — like `Double.equals` below —
        // `NaN` equals itself and `0.0f` does not equal `-0.0f`.
        _ if f32_box(a).is_some() || f32_box(b).is_some() => {
            match (f32_box(a), f32_box(b)) {
                (Some(x), Some(y)) => (x.is_nan() && y.is_nan()) || x.to_bits() == y.to_bits(),
                // A box against anything else is unequal: `Float.equals` checks
                // the class first, so `(2.0f as Any) == (2.0 as Any)` is false.
                // A bare `Value::Float` is a `Double` here — every erased
                // position a `Float` can reach this function from boxes it
                // (`compile_erased`, the `when` arm, collection elements and
                // arguments), as the JVM boxes it to `java.lang.Float`.
                _ => false,
            }
        }
        // A boxed `Byte`/`Short` equals only a box of its own class and value:
        // `java.lang.Byte.equals` checks the class first, like `Long`'s.
        _ if narrow_box(a).is_some() || narrow_box(b).is_some() => {
            narrow_box(a).is_some() && narrow_box(a) == narrow_box(b)
        }
        // A boxed `Long` compares by VALUE against another boxed `Long`, and is
        // NOT equal to a bare `Int` of the same magnitude — `Long.equals` checks
        // the class first, so `(1 as Any) == (1L as Any)` is false on the JVM.
        // That asymmetry is the whole point of the box.
        _ if i64_box(a).is_some() || i64_box(b).is_some() => {
            match (i64_box(a), i64_box(b)) {
                (Some(x), Some(y)) => x == y,
                // A `Long` never equals a `Double` or a `Float` either: `Long
                // .equals` is false for any other class, and Kotlin refuses a
                // typed `1L == 1.0` at compile time, so no numeric position
                // reaches here with one.
                _ => false,
            }
        }
        // The same handle is the same object — this is what makes the identity
        // equality an array inherits from `Object` come out `true` for `a == a`
        // while `arrayOf(1) == arrayOf(1)` stays `false`. It is also all a
        // `Char` needs, its handle being its value, and it is checked before the
        // heap is touched so neither answer takes a borrow it does not need.
        (Value::Obj(ia), Value::Obj(ib)) if ia == ib => true,
        (Value::Obj(ia), Value::Obj(ib)) => HEAP.with(|h| {
            refresh_view(*ia);
            refresh_view(*ib);
            let h = h.borrow();
            match (h.get(*ia as usize), h.get(*ib as usize)) {
                (Some(oa), Some(ob)) => heap_eq(oa, ob),
                _ => false,
            }
        }),
        (Value::Obj(_), _) | (_, Value::Obj(_)) => false,
        (Value::Int(x), Value::Int(y)) => x == y,
        // `Double.equals`, NOT `==`. Kotlin has both, and they disagree on two
        // values: the boxed form compares `doubleToLongBits`, so `NaN` equals
        // itself and `0.0` does NOT equal `-0.0` — the exact reverse of the IEEE
        // comparison. Which one runs is decided statically: two `Double`-typed
        // operands under `==` reach `Op::NumEq` (IEEE) and never come here,
        // while `equals`, an `Any`-typed `==`, and every collection membership
        // test (`contains`, `indexOf`, `distinct`, `Set`/`Map` keys, `minus`,
        // `intersect`) route through this function. Answering IEEE here made
        // `listOf(NaN).contains(NaN)` false and `setOf(0.0, -0.0).size` 2 where
        // the JVM answers true and 1.
        (Value::Float(x), Value::Float(y)) => {
            (x.is_nan() && y.is_nan()) || x.to_bits() == y.to_bits()
        }
        // An integral value never equals a floating-point one. A bare
        // `Value::Int` is an `Int`, `Short`, `Byte` or unboxed `Long`, a bare
        // `Value::Float` a `Double` or unboxed `Float`, and every one of their
        // boxes checks the class before the value: `(2.0 as Any) == 2`,
        // `2.0 in listOf(1, 2, 3)` and `2 in listOf(2.0)` are all `false`.
        // Kotlin rejects a TYPED `2.0 == 2` at compile time, so the only `==`
        // that reaches here across the two kinds is the erased one.
        (Value::Int(_), Value::Float(_)) | (Value::Float(_), Value::Int(_)) => false,
        (Value::Undef, Value::Undef) => true,
        _ => a == b,
    }
}

/// Referential identity — `===`, which asks whether two expressions denote the
/// SAME object rather than equal ones.
///
/// For a heap value that is the handle, full stop: `listOf(1, 2) === listOf(1,
/// 2)` is `false` where `==` is `true`, and a `data class`'s `equals` override
/// changes only the latter. `Char` rides in the reserved handle range and so
/// falls out of the same comparison, its handle being its value.
///
/// Everything else is unboxed here — kotlinrs has no `java.lang.Integer` — so
/// identity on a non-heap value is value equality. That agrees with the JVM
/// wherever a Kotlin program can see the answer without boxing: `1 === 1` is
/// `true` at declared `Int`, `null === null` is `true`, and a `String` literal
/// is interned so `"x" === "x"` is `true`. It DIVERGES on the two answers that
/// are artifacts of boxing rather than of the language — an `Any`-typed `1000`
/// (outside the `Integer` cache, so `false` on the JVM) and a `String` built at
/// run time (`false` on the JVM, since only constants are interned). Modelling
/// either would mean modelling the box, which nothing else in this runtime has.
fn identical(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Obj(ia), Value::Obj(ib)) => ia == ib,
        (Value::Obj(_), _) | (_, Value::Obj(_)) => false,
        // Not `value_eq`: that one crosses widths, and `1 === 1.0` does not
        // even compile on Kotlin, so there is no cross-width answer to give.
        _ => a == b,
    }
}

/// The primary-constructor slice of an instance's field record — what every
/// `data class`-derived member reads. Clamped so a malformed record cannot
/// panic.
fn data_slice(fields: &[(String, Value)], from: usize, len: usize) -> &[(String, Value)] {
    let from = from.min(fields.len());
    let to = (from + len).min(fields.len());
    &fields[from..to]
}

/// Structural equality between two heap objects.
fn heap_eq(a: &HeapObj, b: &HeapObj) -> bool {
    match (a, b) {
        (
            HeapObj::Instance {
                class: ca,
                fields: fa,
                data_from: da,
                data_len: la,
                is_data: ia,
            },
            HeapObj::Instance {
                class: cb,
                fields: fb,
                data_from: db,
                data_len: lb,
                ..
            },
        ) => {
            // A class that declares NEITHER `equals` NOR `data` inherits
            // `Any.equals`, which is reference identity — two separately
            // constructed `Foo(1)` are NOT equal on the JVM. Distinct handles
            // are all that reach here (the same handle short-circuits in
            // `value_eq`), so the answer is `false`.
            //
            // A declared `equals` is answered by `equal_vm`, which needs the VM
            // to run the body; this VM-less path cannot, and reports the
            // identity its caller would otherwise get wrong in the other
            // direction.
            if !*ia {
                return false;
            }
            // A `data class`'s generated `equals` compares the primary-
            // constructor properties only, so neither an inherited field nor a
            // body property is part of the comparison even though the record
            // carries both.
            let (fa, fb) = (data_slice(fa, *da, *la), data_slice(fb, *db, *lb));
            ca == cb
                && fa.len() == fb.len()
                && fa.iter().zip(fb).all(|((_, x), (_, y))| value_eq(x, y))
        }
        (HeapObj::List(xa), HeapObj::List(xb)) => {
            xa.len() == xb.len() && xa.iter().zip(xb).all(|(x, y)| value_eq(x, y))
        }
        // A `Set`'s equality is order-INSENSITIVE (`setOf(1, 2) == setOf(2, 1)`),
        // unlike a `List`'s, and a Set never equals a List.
        (HeapObj::Set(xa), HeapObj::Set(xb)) => {
            xa.len() == xb.len() && xa.iter().all(|x| xb.iter().any(|y| value_eq(x, y)))
        }
        (HeapObj::Pair(a1, a2), HeapObj::Pair(b1, b2)) => value_eq(a1, b1) && value_eq(a2, b2),
        (HeapObj::Triple(a1, a2, a3), HeapObj::Triple(b1, b2, b3)) => {
            value_eq(a1, b1) && value_eq(a2, b2) && value_eq(a3, b3)
        }
        // An entry equals an entry, never a pair: `mapOf(1 to "a").entries
        // .first() == (1 to "a")` is `false` in Kotlin.
        (HeapObj::Entry(k1, v1), HeapObj::Entry(k2, v2)) => value_eq(k1, k2) && value_eq(v1, v2),
        (HeapObj::Map(ea), HeapObj::Map(eb)) => {
            ea.len() == eb.len()
                && ea
                    .iter()
                    .all(|(k, v)| eb.iter().any(|(k2, v2)| value_eq(k, k2) && value_eq(v, v2)))
        }
        // `IntRange`/`IntProgression` define structural `equals`; two empty
        // ranges are equal regardless of their endpoints, as in Kotlin. Each
        // class's `equals` checks the class first, so an `IntRange` never
        // equals a `LongRange` with the same elements.
        (HeapObj::Range(a), HeapObj::Range(b)) if a.long == b.long => {
            let (ea, eb) = (a.count() == 0, b.count() == 0);
            (ea && eb)
                || (!ea && !eb && a.first == b.first && a.last() == b.last() && a.step == b.step)
        }
        // `ClosedDoubleRange.equals`: two empty ranges are equal, otherwise the
        // endpoints compare with the IEEE `==` — so `0.0..1.0 == -0.0..1.0`.
        (
            HeapObj::FloatRange { start: sa, end: ea },
            HeapObj::FloatRange { start: sb, end: eb },
        ) => {
            let (sa, ea, sb, eb) = (num_f64(sa), num_f64(ea), num_f64(sb), num_f64(eb));
            let (empty_a, empty_b) = (float_range_empty(sa, ea), float_range_empty(sb, eb));
            (empty_a && empty_b) || (!empty_a && !empty_b && sa == sb && ea == eb)
        }
        // A JVM array inherits `Object.equals`, i.e. reference identity —
        // `arrayOf(1) == arrayOf(1)` is `false`. Two handles reaching here are
        // distinct objects by construction, so this is always false.
        (HeapObj::Array { .. }, HeapObj::Array { .. }) => false,
        _ => false,
    }
}

/// Kotlin `Int.hashCode()` — the value itself — and `Long.hashCode()`, the
/// JVM's `(int)(v ^ (v >>> 32))` fold of the two 32-bit halves.
///
/// Every Kotlin integer is one `i64` at run time, so the two cannot be told
/// apart from the value alone. They only DISAGREE for a negative number inside
/// `Int` range (`(-1).hashCode()` is `-1`, `(-1L).hashCode()` is `0`): a
/// non-negative one folds against a zero high half, and one outside `Int` range
/// can only be a `Long`. `long` therefore carries the static answer wherever the
/// compiler had one — a direct `x.hashCode()` pushes its receiver width, and a
/// `data class` field consults its declared type — and falls back to the
/// magnitude, which is exact except in that one case.
fn int_hash(n: i64, long: bool) -> i32 {
    if long || i32::try_from(n).is_err() {
        (n ^ ((n as u64) >> 32) as i64) as i32
    } else {
        n as i32
    }
}

/// `String.hashCode()` — the JVM's `s[0]*31^(n-1) + s[1]*31^(n-2) + …` over
/// UTF-16 code units, so a non-BMP character contributes its surrogate pair.
fn string_hash(s: &str) -> i32 {
    s.encode_utf16()
        .fold(0i32, |h, u| h.wrapping_mul(31).wrapping_add(u as i32))
}

/// `Double.hashCode()` — the JVM folds the two halves of `doubleToLongBits`,
/// which canonicalizes every NaN to one bit pattern and keeps `-0.0` distinct
/// from `0.0`.
fn double_hash(f: f64) -> i32 {
    let bits = if f.is_nan() {
        0x7ff8_0000_0000_0000u64
    } else {
        f.to_bits()
    };
    (bits ^ (bits >> 32)) as u32 as i32
}

/// Kotlin's `hashCode()` for any value, following the JVM contract exactly so a
/// hash is reproducible across runs and matches the reference toolchain.
///
/// `long` resolves the `Int`/`Long` ambiguity for the RECEIVER only (see
/// [`int_hash`]); nested values fall back to the magnitude rule.
///
/// The identity-hashed kinds — a non-`data` class instance, an array, a
/// throwable, a lambda — inherit `Object.hashCode`, which is the JVM's
/// per-object identity value and is not reproducible in Kotlin either. They
/// answer their heap handle: deterministic within a run, and never equal for two
/// distinct objects, which is all the contract requires.
fn value_hash(v: &Value, long: bool) -> i32 {
    if let Some(code) = char_code(v) {
        return code as i32;
    }
    match v {
        Value::Undef => 0,
        Value::Bool(b) => {
            if *b {
                1231
            } else {
                1237
            }
        }
        Value::Int(n) => int_hash(*n, long),
        Value::Float(f) => double_hash(*f),
        Value::Str(s) => string_hash(s),
        Value::Obj(id) => obj_hash(v).unwrap_or(*id as i32),
        _ => 0,
    }
}

/// `java.util.Arrays.hashCode` over an array's elements: seed 1, folded
/// `31 * h + element`, a `long[]`'s elements at the `Long` fold.
fn array_content_hash(desc: &str, items: &[Value]) -> i32 {
    items.iter().fold(1i32, |h, x| {
        h.wrapping_mul(31).wrapping_add(value_hash(x, desc == "[J"))
    })
}

/// The descriptor and elements of an array value, or `None` for anything else.
fn array_items(v: &Value) -> Option<(String, Vec<Value>)> {
    with_obj(v, |o| match o {
        HeapObj::Array { items, desc } => Some((desc.clone(), items.clone())),
        _ => None,
    })
    .flatten()
}

/// The `hashCode()` of a heap object, or `None` when the object is one of the
/// identity-hashed kinds (see [`value_hash`]).
fn obj_hash(recv: &Value) -> Option<i32> {
    let widths = instance_tag(recv).and_then(long_fields);
    with_obj(recv, |o| match o {
        // A `data class` hashes over exactly what its `equals` compares — its
        // own (primary-constructor) properties, folded `h = h * 31 + field`.
        // A declared-`Long` field takes the `Long` fold; `widths` carries the
        // per-property answer the compiler registered at class declaration.
        HeapObj::Instance {
            fields,
            data_from,
            data_len,
            is_data,
            ..
        } => {
            if !*is_data {
                return None;
            }
            let own = data_slice(fields, *data_from, *data_len);
            let mut h: i32 = 0;
            for (i, (_, v)) in own.iter().enumerate() {
                let long = widths
                    .as_ref()
                    .and_then(|w| w.as_bytes().get(i))
                    .is_some_and(|c| *c == b'l');
                // An array-typed property folds with `Arrays.hashCode`: seed
                // 1, `h = 31 * h + element`, each element at the array's width.
                let arr = widths
                    .as_ref()
                    .and_then(|w| w.as_bytes().get(i))
                    .is_some_and(|c| *c == b'a');
                let e = match array_items(v).filter(|_| arr) {
                    Some((desc, items)) => array_content_hash(&desc, &items),
                    None => value_hash(v, long),
                };
                h = if i == 0 {
                    e
                } else {
                    h.wrapping_mul(31).wrapping_add(e)
                };
            }
            Some(h)
        }
        // `List.hashCode()` seeds at 1 and folds `h = h * 31 + element`.
        HeapObj::List(items) => Some(items.iter().fold(1i32, |h, v| {
            h.wrapping_mul(31).wrapping_add(value_hash(v, false))
        })),
        // A `Set` hashes order-independently: the SUM of its element hashes, so
        // two equal sets built in different insertion orders agree.
        HeapObj::Set(items) => Some(
            items
                .iter()
                .fold(0i32, |h, v| h.wrapping_add(value_hash(v, false))),
        ),
        // A `Map` sums its entry hashes, and an entry's is `key ^ value`.
        HeapObj::Map(entries) => Some(entries.iter().fold(0i32, |h, (k, v)| {
            h.wrapping_add(value_hash(k, false) ^ value_hash(v, false))
        })),
        // A `by lazy` cell inherits `Object.hashCode` — identity, which
        // `value_hash` reports by answering `None`. So does an iterator cursor.
        HeapObj::Lazy { .. }
        | HeapObj::Res { .. }
        | HeapObj::Iter { .. }
        | HeapObj::Coro { .. }
        | HeapObj::CoroIter { .. }
        | HeapObj::GenIter { .. }
        | HeapObj::Observed { .. }
        | HeapObj::Klass { .. } => None,
        // `java.lang.Float.hashCode()` is `floatToIntBits`, which is NOT the
        // `Double` fold of the same magnitude — `1.0f` hashes to `1065353216`
        // where `1.0` hashes to `1072693248`.
        HeapObj::F32(f) => Some(f.to_bits() as i32),
        // `java.lang.Long.hashCode()` folds the two halves together, which
        // agrees with `Integer`'s for every value that fits in 32 bits — so a
        // boxed `Long` and an `Int` of the same small magnitude land in the same
        // bucket and are separated by `equals`, exactly as on the JVM.
        HeapObj::I64(n) => Some(int_hash(*n, true)),
        // `Byte.hashCode()`/`Short.hashCode()` are the value itself.
        HeapObj::Narrow { v, .. } => Some(i32::from(*v)),
        HeapObj::Unsigned { bits, v } => Some(unsigned_hash(*bits, *v)),
        HeapObj::Big(b) => Some(crate::bigint::hash(b)),
        // `Map.Entry.hashCode()` is `key ^ value`; a `Pair` is a `data class`,
        // so it folds like one.
        HeapObj::Entry(k, v) => Some(value_hash(k, false) ^ value_hash(v, false)),
        HeapObj::Pair(a, b) => Some(
            value_hash(a, false)
                .wrapping_mul(31)
                .wrapping_add(value_hash(b, false)),
        ),
        // A `Triple` folds like the three-property `data class` it is.
        HeapObj::Triple(a, b, c) => Some(
            value_hash(a, false)
                .wrapping_mul(31)
                .wrapping_add(value_hash(b, false))
                .wrapping_mul(31)
                .wrapping_add(value_hash(c, false)),
        ),
        // An empty progression hashes to -1. `IntRange` folds `31 * first +
        // last`; `IntProgression` adds the step, `31 * (31 * first + last) +
        // step`. `last` is the last ELEMENT, not the written endpoint.
        // `LongRange` folds each `Long` through its own hash, `x xor (x ushr
        // 32)`, combines in `Long` arithmetic and narrows the result.
        HeapObj::Range(r) if r.long => Some(if r.count() == 0 {
            -1
        } else {
            let fold = |x: i64| x ^ ((x as u64) >> 32) as i64;
            let base = fold(r.first).wrapping_mul(31).wrapping_add(fold(r.last()));
            let full = if r.progression {
                base.wrapping_mul(31).wrapping_add(fold(r.step))
            } else {
                base
            };
            full as i32
        }),
        HeapObj::Range(r) => Some(if r.count() == 0 {
            -1
        } else {
            let base = (r.first as i32)
                .wrapping_mul(31)
                .wrapping_add(r.last() as i32);
            if r.progression {
                base.wrapping_mul(31).wrapping_add(r.step as i32)
            } else {
                base
            }
        }),
        // `ClosedDoubleRange.hashCode()`: -1 when empty, else `31 * start
        // .hashCode() + endInclusive.hashCode()` — each endpoint hashing at its
        // own width, which is why `1.0f..3.0f` and `1.0..3.0` differ.
        HeapObj::FloatRange { start, end } => {
            Some(if float_range_empty(num_f64(start), num_f64(end)) {
                -1
            } else {
                value_hash(start, false)
                    .wrapping_mul(31)
                    .wrapping_add(value_hash(end, false))
            })
        }
        // Identity-hashed: `Object.hashCode`.
        HeapObj::Array { .. }
        | HeapObj::Builder { .. }
        | HeapObj::Closure { .. }
        | HeapObj::Comparator(_)
        | HeapObj::Random(_)
        | HeapObj::JRandom(_)
        | HeapObj::Regex(_)
        | HeapObj::RegexMatch { .. }
        | HeapObj::MatchGroup { .. }
        | HeapObj::Gen { .. }
        | HeapObj::Grouping { .. }
        | HeapObj::Exc { .. } => None,
    })
    .flatten()
}

/// A coarse label for a heap object, for `unresolved reference` diagnostics.
fn obj_label(recv: &Value) -> String {
    if matches!(recv, Value::Str(_)) {
        return "String".to_string();
    }
    if is_char(recv) {
        return "Char".to_string();
    }
    with_obj(recv, |o| match o {
        HeapObj::Instance { class, .. } => class.clone(),
        HeapObj::List(_) => "List".to_string(),
        HeapObj::Set(_) => "Set".to_string(),
        HeapObj::Map(_) => "Map".to_string(),
        HeapObj::Pair(_, _) => "Pair".to_string(),
        HeapObj::Triple(_, _, _) => "Triple".to_string(),
        HeapObj::Lazy { .. } => "Lazy".to_string(),
        HeapObj::Res { .. } => "Result".to_string(),
        HeapObj::Entry(_, _) => "Map.Entry".to_string(),
        HeapObj::Closure { .. } => "Function".to_string(),
        HeapObj::Comparator(_) => "Comparator".to_string(),
        HeapObj::Random(_) => "Random".to_string(),
        HeapObj::JRandom(_) => "Random".to_string(),
        HeapObj::Regex(_) => "Regex".to_string(),
        HeapObj::RegexMatch { .. } => "MatchResult".to_string(),
        HeapObj::MatchGroup { .. } => "MatchGroup".to_string(),
        HeapObj::F32(_) => "Float".to_string(),
        HeapObj::I64(_) => "Long".to_string(),
        HeapObj::Narrow { bits, .. } => if *bits == 8 { "Byte" } else { "Short" }.to_string(),
        HeapObj::Unsigned { bits, .. } => unsigned_name(*bits).to_string(),
        HeapObj::Big(_) => "BigInteger".to_string(),
        HeapObj::Klass { java, .. } => if *java { "Class" } else { "KClass" }.to_string(),
        HeapObj::Iter { .. } => "Iterator".to_string(),
        HeapObj::Gen { .. } => "Sequence".to_string(),
        HeapObj::Coro { .. } => "SequenceScope".to_string(),
        HeapObj::CoroIter { .. } | HeapObj::GenIter { .. } => "Iterator".to_string(),
        HeapObj::Observed { .. } => "ObservableProperty".to_string(),
        HeapObj::Grouping { .. } => "Grouping".to_string(),
        HeapObj::Range(r) => r.class_name().to_string(),
        HeapObj::FloatRange { start, .. } => float_range_class(start).to_string(),
        HeapObj::Array { .. } => "Array".to_string(),
        HeapObj::Builder { .. } => "StringBuilder".to_string(),
        HeapObj::Exc { class, .. } => class.rsplit('.').next().unwrap_or(class).to_string(),
    })
    .unwrap_or_else(|| "value".to_string())
}

/// Kotlin display form for a heap object — `data` class `C(x=1, y=2)`, a plain
/// class `C@<hash>`, a `List` `[a, b]`, a `Map` `{k=v, …}`, a `Pair` `(a, b)`.
fn display_obj(id: u32) -> String {
    refresh_view(id);
    HEAP.with(|h| {
        let h = h.borrow();
        let Some(o) = h.get(id as usize) else {
            return "null".to_string();
        };
        match o {
            HeapObj::Instance {
                class,
                is_data,
                fields,
                data_from,
                data_len,
            } => {
                if class == "java.lang.StackTraceElement" {
                    return stack_element_string(fields);
                }
                if *is_data {
                    // Only the primary-constructor properties, which is what
                    // Kotlin's generated `toString` renders. Guarded like a
                    // container: `data class D(var next: Any?)` holding itself
                    // recurses here, and the JVM's generated `toString` has no
                    // self-check — it raises `StackOverflowError`, which is what
                    // `RENDER_DEPTH_LIMIT` delivers.
                    //
                    // An ARRAY-typed property renders through
                    // `Arrays.toString`, element by element; any other declared
                    // type holding an array keeps the identity form.
                    let me = Value::Obj(id);
                    let widths = long_fields(class.clone()).unwrap_or_default();
                    rendering(&me, || {
                        let body = data_slice(fields, *data_from, *data_len)
                            .iter()
                            .enumerate()
                            .map(|(i, (n, v))| {
                                let content = (widths.as_bytes().get(i) == Some(&b'a'))
                                    .then(|| array_items(v))
                                    .flatten()
                                    .map(|(_, items)| {
                                        let parts: Vec<String> =
                                            items.iter().map(kotlin_string).collect();
                                        format!("[{}]", parts.join(", "))
                                    });
                                format!("{n}={}", content.unwrap_or_else(|| kotlin_string(v)))
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        // The SIMPLE name: Kotlin's generated `toString` calls
                        // the class `Circ(r=2)` even when it is nested, where
                        // the identity and throwable forms below print the
                        // binary name the frontend carries (`Sd$Circ`). Measured
                        // against the reference toolchain, which prints
                        // `Circ(r=2)` and `Sd$Plain@1b6d` for the same pair.
                        format!("{}({body})", simple_of(class))
                    })
                    .unwrap_or_default()
                } else if is_enum_class(class) {
                    // `Enum.toString()` is the constant's name.
                    match fields.iter().find(|(n, _)| n == "name") {
                        Some((_, v)) => kotlin_string(v),
                        None => class.clone(),
                    }
                } else if type_is_throwable(class) {
                    // A user class extending a built-in throwable inherits
                    // `Throwable.toString()`, not `Object`'s identity form.
                    match fields.iter().find(|(n, _)| n == "message") {
                        Some((_, Value::Undef)) | None => class.clone(),
                        Some((_, m)) => format!("{class}: {}", kotlin_string(m)),
                    }
                } else {
                    format!("{class}@{id:x}")
                }
            }
            // A `Set` prints exactly like a `List` in Kotlin — square brackets,
            // elements in iteration (insertion) order.
            HeapObj::List(items) | HeapObj::Set(items) => {
                let me = Value::Obj(id);
                rendering(&me, || {
                    let body = items
                        .iter()
                        .map(|x| match self_reference(x, false) {
                            Some(s) => s.to_string(),
                            None => kotlin_string(x),
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("[{body}]")
                })
                .unwrap_or_default()
            }
            HeapObj::Map(entries) => {
                let me = Value::Obj(id);
                rendering(&me, || {
                    let body = entries
                        .iter()
                        .map(|(k, v)| {
                            let ks = match self_reference(k, true) {
                                Some(s) => s.to_string(),
                                None => kotlin_string(k),
                            };
                            let vs = match self_reference(v, true) {
                                Some(s) => s.to_string(),
                                None => kotlin_string(v),
                            };
                            format!("{ks}={vs}")
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{{{body}}}")
                })
                .unwrap_or_default()
            }
            HeapObj::Pair(a, b) => format!("({}, {})", kotlin_string(a), kotlin_string(b)),
            // Kotlin's `Lazy.toString()` reports whether the value has been
            // computed; a forced cell renders as the value it holds.
            // Kotlin renders a `Result` as `Success(v)` / `Failure(<throwable>)`.
            HeapObj::Res { value, err } => match err {
                Some(e) => format!("Failure({})", throwable_str(e)),
                None => format!("Success({})", kotlin_string(value)),
            },
            HeapObj::Lazy { value, .. } => match value {
                Some(v) => kotlin_string(v),
                None => "Lazy value not initialized yet.".to_string(),
            },
            HeapObj::Triple(a, b, c) => format!(
                "({}, {}, {})",
                kotlin_string(a),
                kotlin_string(b),
                kotlin_string(c)
            ),
            // `Map.Entry.toString()` is `key=value` — the form a printed `Map`
            // is built from, and NOT the pair's `(key, value)`.
            HeapObj::Entry(k, v) => format!("{}={}", kotlin_string(k), kotlin_string(v)),
            // Kotlin renders a lambda as an opaque `Function` reference; the exact
            // JVM form is `(kotlin.jvm.functions.FunctionN)…`, which we don't
            // reproduce — a stable placeholder is enough (lambdas are rarely
            // printed, only invoked).
            HeapObj::Closure { params, .. } => format!("(lambda arity={params})"),
            // A `Comparator` is an anonymous JVM object with no printed form
            // worth reproducing; like a lambda it exists to be invoked.
            HeapObj::Comparator(keys) => format!("(comparator keys={})", keys.len()),
            // `XorWowRandom` inherits `Object.toString`; the identity hash is the
            // handle, as it is for every other identity-hashed kind.
            HeapObj::Random(_) => format!("kotlin.random.XorWowRandom@{id:x}"),
            HeapObj::JRandom(_) => format!("java.util.Random@{id:x}"),
            // `Regex.toString()` is its pattern; `MatchResult` inherits
            // `Object.toString`; `MatchGroup` is a data class.
            HeapObj::Regex(re) => re.pattern.clone(),
            HeapObj::RegexMatch { .. } => format!("kotlin.text.MatcherMatchResult@{id:x}"),
            HeapObj::MatchGroup { value, first, last } => {
                format!("MatchGroup(value={value}, range={first}..{last})")
            }
            // A lazy sequence has no printed form worth reproducing either —
            // the JVM renders it as `kotlin.sequences.GeneratorSequence@…`,
            // an identity hash. It exists to be consumed, not displayed.
            HeapObj::Gen { stages, .. } => format!("(sequence stages={})", stages.len()),
            // A parked block is never a value a program holds — it is reached
            // only through the `Gen` that pulls from it — so this is a shape
            // for a diagnostic and not a rendering Kotlin has.
            // A delegate is never a value a program holds — it is reached only
            // through the property it backs — so this is a shape for a
            // diagnostic and not a rendering Kotlin has.
            HeapObj::Observed { vetoable, .. } => {
                format!(
                    "(delegate {})",
                    if *vetoable { "vetoable" } else { "observable" }
                )
            }
            HeapObj::Coro { state, .. } => format!(
                "(sequence block {})",
                match state {
                    CoroState::Fresh => "unstarted",
                    CoroState::Suspended => "suspended",
                    CoroState::Done => "done",
                }
            ),
            // A `Grouping` is an anonymous object on the JVM, so it has no
            // meaningful printed form; it exists to be consumed by a terminal
            // operation, not displayed. Nor has an iterator cursor, which the
            // JVM renders as `java.util.ArrayList$Itr@…` — an identity hash.
            HeapObj::Grouping { items, .. } => format!("(grouping size={})", items.len()),
            // The whole reason the box exists: 32-bit width in a position where
            // only the value can carry it, so it renders through
            // `Float.toString` and not `Double`'s.
            HeapObj::F32(f) => format_float(*f),
            // A `Long` renders exactly as an `Int` of the same value does; the
            // box exists for identity and equality, not for display.
            HeapObj::I64(n) => n.to_string(),
            HeapObj::Narrow { v, .. } => v.to_string(),
            HeapObj::Unsigned { v, .. } => v.to_string(),
            HeapObj::Big(b) => b.to_string(),
            // `Class.toString` is `class <name>` — except for a PRIMITIVE
            // class, which prints its bare name. `KClass.toString` is
            // `class <qualifiedName>` for every class.
            HeapObj::Klass {
                qualified,
                primitive,
                ..
            } => {
                if *primitive {
                    qualified.clone()
                } else {
                    format!("class {qualified}")
                }
            }
            HeapObj::Iter { at, .. } => format!("(iterator at={at})"),
            HeapObj::CoroIter { .. } => "(iterator block)".to_string(),
            HeapObj::GenIter { .. } => "(sequence iterator)".to_string(),
            // `IntRange.toString` is `first..last`; `IntProgression.toString` is
            // `first..last step n` ascending and `first downTo last step n`
            // descending, where `last` is the last element actually reached
            // (`1..10 step 2` prints `1..9 step 2`).
            HeapObj::Range(r) => {
                // A `CharRange` prints its endpoints as characters (`a..e`);
                // the `step` count stays a number in both.
                let (first, last, end) = (
                    r.elem_string(r.first),
                    r.elem_string(r.last()),
                    r.elem_string(r.end),
                );
                if !r.progression {
                    format!("{first}..{end}")
                } else if r.step > 0 {
                    format!("{first}..{last} step {}", r.step)
                } else {
                    format!("{first} downTo {last} step {}", -r.step)
                }
            }
            // `ClosedDoubleRange.toString()` is `"$start..$endInclusive"`, each
            // endpoint rendered at its own width (`1.0..Infinity`).
            HeapObj::FloatRange { start, end } => {
                format!("{}..{}", kotlin_string(start), kotlin_string(end))
            }
            // An array inherits `Object.toString`: its JVM type descriptor and
            // identity hash. The hash is the JVM's per-run object address, which
            // no reimplementation can reproduce — the heap handle stands in, so
            // the SHAPE matches (`[I@1b6d3586`) but the digits do not.
            // An unsigned array is a value class over a signed one, whose
            // generated `toString` renders the storage's elements:
            // `UIntArray(storage=[1, 2])`.
            HeapObj::Array { desc, items } if unsigned_array_storage(desc).is_some() => {
                let elems: Vec<String> = items
                    .iter()
                    .map(|v| kotlin_string(&unsigned_storage_value(v)))
                    .collect();
                format!(
                    "{}(storage=[{}])",
                    desc.trim_start_matches("kotlin."),
                    elems.join(", ")
                )
            }
            HeapObj::Array { desc, .. } => format!("{desc}@{id:x}"),
            // `StringBuilder.toString()` is its content, which is why an
            // interpolated or printed builder reads as plain text.
            HeapObj::Builder { units, .. } => utf16_to_string(units),
            // `Throwable.toString()`: the qualified class name, plus `": " +
            // message` when the constructor was given one.
            HeapObj::Exc { class, msg } => match msg {
                Some(m) => format!("{class}: {m}"),
                None => class.clone(),
            },
        }
    })
}

/// Whether `v`'s runtime kind matches the Kotlin type name `ty` — backs
/// `when`'s `is Type` check.
/// The JVM binary name of the class `ty` names, and whether it lives in
/// `java.base`.
///
/// `None` for a name kotlinrs cannot resolve to ONE JVM class. A Kotlin `List`
/// is the case that matters: `listOf(1)` is a
/// `java.util.Collections$SingletonList`, `listOf(1, 2)` an
/// `java.util.Arrays$ArrayList` and `mutableListOf()` a `java.util.ArrayList`,
/// and one `HeapObj::List` carries all three — so any single name would be
/// right for a third of the receivers and confidently wrong for the rest.
fn jvm_class(ty: &str) -> Option<(&'static str, bool)> {
    Some(match ty {
        "Int" => ("java.lang.Integer", true),
        "Long" => ("java.lang.Long", true),
        "Short" => ("java.lang.Short", true),
        "Byte" => ("java.lang.Byte", true),
        "Double" => ("java.lang.Double", true),
        "Float" => ("java.lang.Float", true),
        "Boolean" => ("java.lang.Boolean", true),
        "Char" => ("java.lang.Character", true),
        "String" => ("java.lang.String", true),
        "StringBuilder" => ("java.lang.StringBuilder", true),
        "UByte" => ("kotlin.UByte", false),
        "UShort" => ("kotlin.UShort", false),
        "UInt" => ("kotlin.UInt", false),
        "ULong" => ("kotlin.ULong", false),
        _ => return None,
    })
}

/// The Kotlin builtin a type NAME denotes, as `(simpleName, qualifiedName)`.
fn kotlin_class(ty: &str) -> Option<(&'static str, &'static str)> {
    Some(match ty {
        "Int" => ("Int", "kotlin.Int"),
        "Long" => ("Long", "kotlin.Long"),
        "Short" => ("Short", "kotlin.Short"),
        "Byte" => ("Byte", "kotlin.Byte"),
        "Double" => ("Double", "kotlin.Double"),
        "Float" => ("Float", "kotlin.Float"),
        "Boolean" => ("Boolean", "kotlin.Boolean"),
        "Char" => ("Char", "kotlin.Char"),
        "String" => ("String", "kotlin.String"),
        "Unit" => ("Unit", "kotlin.Unit"),
        "Any" => ("Any", "kotlin.Any"),
        "UByte" => ("UByte", "kotlin.UByte"),
        "UShort" => ("UShort", "kotlin.UShort"),
        "UInt" => ("UInt", "kotlin.UInt"),
        "ULong" => ("ULong", "kotlin.ULong"),
        _ => return None,
    })
}

/// The PRIMITIVE java class a Kotlin type name compiles to when the receiver's
/// static type is that type rather than a supertype. `1.javaClass` is `int`
/// where `(1 as Any).javaClass` is `java.lang.Integer`, and the difference is
/// the static type alone.
fn java_primitive(ty: &str) -> Option<&'static str> {
    Some(match ty {
        "Int" => "int",
        "Long" => "long",
        "Short" => "short",
        "Byte" => "byte",
        "Double" => "double",
        "Float" => "float",
        "Boolean" => "boolean",
        "Char" => "char",
        _ => return None,
    })
}

/// The simple name of a binary one — the last segment after a `.` or a `$`, so
/// `java.util.Collections$SingletonList` is `SingletonList`.
fn simple_of(binary: &str) -> String {
    binary
        .rsplit(['.', '$'])
        .next()
        .unwrap_or(binary)
        .to_string()
}

/// The class object for `v`, given the receiver's static type `hint` (empty
/// when the frontend could not name it). See [`KT_CLASS_REF`].
fn class_ref(v: &Value, hint: &str, java: bool, reified: bool) -> Value {
    // A primitive static type is the one case the runtime value cannot answer,
    // and it only changes the JAVA class: `1::class` is `kotlin.Int` either way.
    if java && !reified {
        if let Some(prim) = java_primitive(hint) {
            return alloc(HeapObj::Klass {
                simple: prim.to_string(),
                qualified: prim.to_string(),
                java: true,
                primitive: true,
                reified,
            });
        }
    }
    // A TYPE in receiver position — `P::class`, `String::class` — comes with no
    // value at all, so the hint IS the answer. A Kotlin builtin has a qualified
    // name of its own (`kotlin.String`); anything else is a class this program
    // declared, whose simple and qualified names are the same unqualified one.
    if matches!(v, Value::Undef) && !hint.is_empty() {
        let (simple, qualified) = match kotlin_class(hint) {
            Some((s, q)) => (s.to_string(), q.to_string()),
            None => (hint.to_string(), hint.to_string()),
        };
        let binary = jvm_class(hint)
            .map(|(n, _)| n.to_string())
            .unwrap_or_else(|| qualified.clone());
        return alloc(HeapObj::Klass {
            simple: if java { simple_of(&binary) } else { simple },
            qualified: if java { binary } else { qualified },
            java,
            primitive: false,
            reified,
        });
    }
    // A user class, an `object`, an enum constant or a throwable names itself.
    let named = instance_tag(v).or_else(|| {
        with_obj(v, |o| match o {
            HeapObj::Exc { class, .. } => Some(class.clone()),
            _ => None,
        })
        .flatten()
    });
    if let Some(class) = named {
        return alloc(HeapObj::Klass {
            simple: simple_of(&class),
            qualified: class,
            java,
            primitive: false,
            reified,
        });
    }
    // A container, whose class turns on how the handle was built.
    if let Some((binary, _)) = runtime_jvm_class(v) {
        let simple = simple_of(&binary);
        return alloc(HeapObj::Klass {
            simple,
            qualified: binary,
            java,
            primitive: false,
            reified,
        });
    }
    // A scalar. The hint names its Kotlin type where the frontend had one;
    // otherwise the runtime kind does, which cannot separate `Int` from `Long`
    // (one `Value::Int`) or `Double` from a boxed `Float` (told apart by the
    // box, which is why the box is checked first).
    let ty = if kotlin_class(hint).is_some() {
        hint.to_string()
    } else {
        match v {
            _ if f32_box(v).is_some() => "Float",
            _ if i64_box(v).is_some() => "Long",
            _ if narrow_box(v).is_some_and(|(b, _)| b == 8) => "Byte",
            _ if narrow_box(v).is_some() => "Short",
            _ if char_code(v).is_some() => "Char",
            Value::Int(_) => "Int",
            Value::Float(_) => "Double",
            Value::Bool(_) => "Boolean",
            Value::Str(_) => "String",
            _ => "Any",
        }
        .to_string()
    };
    let (simple, qualified) = kotlin_class(&ty).unwrap_or(("Any", "kotlin.Any"));
    if java {
        let binary = jvm_class(&ty).map(|(n, _)| n).unwrap_or("java.lang.Object");
        return alloc(HeapObj::Klass {
            simple: simple_of(binary),
            qualified: binary.to_string(),
            java: true,
            primitive: false,
            reified,
        });
    }
    alloc(HeapObj::Klass {
        simple: simple.to_string(),
        qualified: qualified.to_string(),
        java: false,
        primitive: false,
        reified,
    })
}

/// The JVM binary name of the class a runtime VALUE is, and whether it lives in
/// `java.base`.
///
/// [`jvm_class`] answers for a type NAME, which cannot resolve a container:
/// `List` is three different JVM classes depending on how the handle was built.
/// A VALUE can be resolved, because the provenance those classes turn on is
/// already recorded — [`ListImpl`] for lists, the descriptor for arrays — and
/// the rest are one class each. Naming them is not invention: every row below
/// was read off `kotlinc` 2.4.10 / JDK 21.0.12, and the short Kotlin labels
/// this replaces (`class List cannot be cast to class String`) are a spelling
/// no JVM produces.
///
/// `Set` and `Map` are deliberately absent. Their class turns on the same
/// literal-versus-mutable provenance a list's does — `setOf()` is a
/// `kotlin.collections.EmptySet` where `mutableSetOf()` is a
/// `java.util.LinkedHashSet` — and kotlinrs records no such tag for them, so
/// there is nothing here to read. They keep the approximate label rather than
/// take a guess that would be wrong for half the receivers.
fn runtime_jvm_class(v: &Value) -> Option<(String, bool)> {
    let len = with_obj(v, |o| match o {
        HeapObj::List(items) => Some(items.len()),
        _ => None,
    })
    .flatten();
    let impl_tag = match v {
        Value::Obj(id) => LIST_IMPL.with(|t| t.borrow().get(id).copied()),
        _ => None,
    };
    with_obj(v, |o| match o {
        // An array's descriptor IS its binary name, and every array class is in
        // `java.base`.
        HeapObj::Array { desc, .. } => Some((desc.clone(), true)),
        HeapObj::List(_) => {
            let n = len.unwrap_or(0);
            Some(match (impl_tag, n) {
                (Some(ListImpl::Builder), _) => {
                    ("kotlin.collections.builders.ListBuilder".to_string(), false)
                }
                (Some(ListImpl::Deque), _) => ("kotlin.collections.ArrayDeque".to_string(), false),
                (Some(ListImpl::Linked), _) => ("java.util.LinkedList".to_string(), true),
                // `optimizeReadOnlyList` collapses every read-only builder at
                // the two small sizes, exactly as the index diagnostics do.
                (Some(_), 0) => ("kotlin.collections.EmptyList".to_string(), false),
                (Some(_), 1) => ("java.util.Collections$SingletonList".to_string(), true),
                (Some(ListImpl::Literal | ListImpl::Sorted), _) => {
                    ("java.util.Arrays$ArrayList".to_string(), true)
                }
                // A read-only member's own list, and every untagged handle.
                _ => ("java.util.ArrayList".to_string(), true),
            })
        }
        // A `Set`/`Map`'s class turns on the same literal-versus-mutable
        // provenance a list's does, plus the iteration discipline: a read-only
        // literal collapses onto `EmptySet`/`SingletonSet` at the two small
        // sizes, `hashSetOf` is a `HashSet` and `sortedSetOf` a `TreeSet`, and
        // everything else is the `LinkedHashSet` the mutable builders answer.
        HeapObj::Set(items) => Some(coll_jvm_class(v, items.len(), true)),
        HeapObj::Map(entries) => Some(coll_jvm_class(v, entries.len(), false)),
        HeapObj::Unsigned { bits, .. } => Some((format!("kotlin.{}", unsigned_name(*bits)), false)),
        HeapObj::Big(_) => Some(("java.math.BigInteger".to_string(), true)),
        HeapObj::Pair(_, _) => Some(("kotlin.Pair".to_string(), false)),
        HeapObj::Triple(_, _, _) => Some(("kotlin.Triple".to_string(), false)),
        HeapObj::Range(r) if r.unsigned > 0 => Some((
            format!(
                "kotlin.ranges.{}{}",
                if r.unsigned == 64 { "ULong" } else { "UInt" },
                if r.progression {
                    "Progression"
                } else {
                    "Range"
                }
            ),
            false,
        )),
        HeapObj::Range(r) => Some((format!("kotlin.ranges.{}", r.class_name()), false)),
        HeapObj::FloatRange { start, .. } => {
            Some((format!("kotlin.ranges.{}", float_range_class(start)), false))
        }
        _ => None,
    })
    .flatten()
}

/// The JVM class of a `Set` (`set`) or a `Map`, from its discipline, its
/// read-only tag and its size. See [`runtime_jvm_class`].
fn coll_jvm_class(v: &Value, len: usize, set: bool) -> (String, bool) {
    match order_of(v) {
        Some(CollOrder::Hash(_)) => {
            return (
                if set {
                    "java.util.HashSet"
                } else {
                    "java.util.HashMap"
                }
                .to_string(),
                true,
            )
        }
        Some(CollOrder::Sorted) => {
            return (
                if set {
                    "java.util.TreeSet"
                } else {
                    "java.util.TreeMap"
                }
                .to_string(),
                true,
            )
        }
        None => {}
    }
    let literal = match v {
        Value::Obj(id) => COLL_LITERAL_TAG.with(|t| t.borrow().contains(id)),
        _ => false,
    };
    match (literal, len) {
        (true, 0) => (
            if set {
                "kotlin.collections.EmptySet"
            } else {
                "kotlin.collections.EmptyMap"
            }
            .to_string(),
            false,
        ),
        (true, 1) => (
            if set {
                "java.util.Collections$SingletonSet"
            } else {
                "java.util.Collections$SingletonMap"
            }
            .to_string(),
            true,
        ),
        _ => (
            if set {
                "java.util.LinkedHashSet"
            } else {
                "java.util.LinkedHashMap"
            }
            .to_string(),
            true,
        ),
    }
}

/// Where a class lives, as the JVM's `ClassCastException` spells it.
fn class_home(java_base: bool) -> &'static str {
    if java_base {
        "module java.base of loader 'bootstrap'"
    } else {
        "unnamed module of loader 'app'"
    }
}

/// The `ClassCastException` a failed `as` raises.
///
/// The JVM names both classes in FULL and appends where each one lives, and it
/// merges the two locations when they agree — three message shapes, not one.
/// Falls back to the short Kotlin labels when either side is a kind kotlinrs
/// cannot name exactly (see [`jvm_class`]); inventing a `java.util` name there
/// would trade a visibly approximate message for an invisibly wrong one.
fn cast_failure(v: &Value, ty: &str) -> String {
    let from_label = obj_label(v);
    // The receiver is nameable when it is a primitive/`String` box or a user
    // instance; the TARGET when it is one of those names or a name that is not
    // a builtin container at all, which is what `value_is_type` treats as a
    // user class.
    let is_instance = with_obj(v, |o| matches!(o, HeapObj::Instance { .. })).unwrap_or(false);
    // A primitive's BOX is the class the JVM reports, and `obj_label` has no
    // name for one — it answers the placeholder `value`. Kotlin's `Int`, `Long`,
    // `Byte` and `Short` all share `Value::Int` here, so the box named is the
    // one the majority of them are: an autoboxed literal is an `Integer`.
    let boxed = match v {
        Value::Int(_) => jvm_class("Int"),
        Value::Float(_) => jvm_class("Double"),
        Value::Bool(_) => jvm_class("Boolean"),
        _ => None,
    };
    // `obj_label` first: it already names `String` and `Char`, and a `Char` is
    // carried as an `Int` here, so the box table below would claim it.
    let recv = jvm_class(&from_label)
        .or(boxed)
        .map(|(n, b)| (n.to_string(), b))
        .or_else(|| runtime_jvm_class(v))
        .or_else(|| is_instance.then(|| (from_label.clone(), false)));
    let target = jvm_class(ty)
        .or_else(|| jvm_interface(ty))
        .map(|(n, b)| (n.to_string(), b))
        .or_else(|| (!is_builtin_type_name(ty)).then(|| (ty.to_string(), false)));
    let (Some((a, a_base)), Some((b, b_base))) = (recv, target) else {
        return format!(
            "java.lang.ClassCastException: class {from_label} cannot be cast to class {ty}"
        );
    };
    let home = if a_base == b_base {
        format!("{a} and {b} are in {}", class_home(a_base))
    } else {
        format!(
            "{a} is in {}; {b} is in {}",
            class_home(a_base),
            class_home(b_base)
        )
    };
    format!("java.lang.ClassCastException: class {a} cannot be cast to class {b} ({home})")
}

/// Whether `ty` is a name [`value_is_type`] answers WITHOUT consulting the user
/// class registry — the builtin containers and the type names that stand for a
/// whole family. Their JVM class is not fixed, so a failed cast to one of them
/// keeps the short Kotlin label.
fn is_builtin_type_name(ty: &str) -> bool {
    matches!(
        ty,
        "Any"
            | "Unit"
            | "Nothing"
            | "Number"
            | "Comparable"
            | "CharSequence"
            | "StringBuffer"
            | "Appendable"
            | "List"
            | "MutableList"
            | "Iterable"
            | "Collection"
            | "Set"
            | "MutableSet"
            | "Map"
            | "MutableMap"
            | "Pair"
            | "Triple"
            | "Array"
            | "IntArray"
            | "DoubleArray"
            | "CharArray"
            | "BooleanArray"
            | "LongArray"
            | "FloatArray"
            | "ShortArray"
            | "ByteArray"
    )
}

fn value_is_type(v: &Value, ty: &str) -> bool {
    match ty {
        "Unit" => is_unit(v),
        // A `Char` has its own runtime representation, so `is Char` and `is Int`
        // answer for exactly one value kind each.
        "Char" => is_char(v),
        // Only a BOXED `Long` answers `is Long`, and a bare `Value::Int` answers
        // `is Int`. The compiler boxes an `is` operand whose static type is
        // `Long`, so `1L is Long` is true and `(5 as Any) is Long` is false —
        // which is the whole distinction, and it cannot be made from the value
        // alone because both are one `Value::Int`.
        "Long" => i64_box(v).is_some(),
        // A `Byte`/`Short` answers only through its box, as a `Long` does.
        "Int" => matches!(v, Value::Int(_)),
        "Byte" => matches!(narrow_box(v), Some((8, _))),
        "Short" => matches!(narrow_box(v), Some((16, _))),
        // A boxed `Float` answers `is Float` and NOT `is Double`, which is the
        // one place the two runtime forms of a floating value are told apart.
        // A bare `Value::Float` is a `Double`: an `is` operand whose static
        // type is `Float` is boxed before the test, as a `Long` one is.
        "Float" => f32_box(v).is_some(),
        "Double" => matches!(v, Value::Float(_)),
        "Boolean" => matches!(v, Value::Bool(_)),
        "String" => matches!(v, Value::Str(_)),
        // A `StringBuilder` is a `CharSequence` alongside `String`, but neither
        // is the other: `sb is String` and `"x" is StringBuilder` are both
        // false on the JVM. `Appendable` is the builder's alone.
        "CharSequence" => {
            matches!(v, Value::Str(_))
                || with_obj(v, |o| matches!(o, HeapObj::Builder { .. })).unwrap_or(false)
        }
        "StringBuilder" | "StringBuffer" | "Appendable" => {
            with_obj(v, |o| matches!(o, HeapObj::Builder { .. })).unwrap_or(false)
        }
        // `Any` matches any non-null value; unknown names never match.
        "Any" => !matches!(v, Value::Undef),
        // `kotlin.Number` is the supertype of every boxed numeric type — and
        // of nothing else: `Char` and `Boolean` are not numbers.
        "Number" => is_number(v) || big_box(v).is_some(),
        "BigInteger" | "java.math.BigInteger" => big_box(v).is_some(),
        // `Comparable`: the numbers, `String`, `Char`, `Boolean`, every enum
        // constant, `StringBuilder` (`Comparable<StringBuilder>` since JDK 11),
        // and a user class that declares it.
        // The unsigned types are `Comparable` and not `Number`s.
        "UByte" | "UShort" | "UInt" | "ULong" => {
            unsigned_box(v).is_some_and(|(bits, _)| unsigned_bits(ty) == Some(bits))
        }
        "Comparable" => {
            unsigned_box(v).is_some()
                || big_box(v).is_some()
                || is_number(v)
                || matches!(v, Value::Str(_) | Value::Bool(_))
                || is_char(v)
                || enum_ordinal(v).is_some()
                || with_obj(v, |o| match o {
                    HeapObj::Builder { .. } => true,
                    HeapObj::Instance { class, .. } => type_is_a(class, "Comparable"),
                    _ => false,
                })
                .unwrap_or(false)
        }
        // The built-in container types. Type arguments are erased on the JVM,
        // so `is List<String>` can only ever test the container kind — which is
        // why the parser drops them.
        //
        // A `Set` is a `Collection` but NOT a `List`, so the two names cannot
        // share an arm: `setOf(1) is List<*>` is `false` in Kotlin.
        "List" => with_obj(v, |o| matches!(o, HeapObj::List(_))).unwrap_or(false),
        // `kotlin.collections.EmptyList` — what an empty `listOf()`,
        // `emptyList()` and every collapsing member answer — implements the
        // read-only `List` only, where every other list class is a
        // `java.util.List` and so passes as a `MutableList`.
        // So is `ReversedListReadOnly`, a read-only list's `asReversed()`.
        "MutableList" => {
            with_obj(v, |o| matches!(o, HeapObj::List(_))).unwrap_or(false)
                && ro_list(v) != Some(RoList::Empty)
                && !is_ro_reversed(v)
        }
        // A range is an `Iterable` but not a `Collection`: `IntRange` implements
        // no `size`.
        "Iterable" => with_obj(v, |o| match o {
            HeapObj::List(_) | HeapObj::Set(_) | HeapObj::Range(_) => true,
            // A user class implementing `Iterable`.
            HeapObj::Instance { class, .. } => type_is_a(class, "Iterable"),
            _ => false,
        })
        .unwrap_or(false),
        // `IntRange`/`CharRange` and the floating-point ranges implement
        // `ClosedRange`; a progression does not.
        "ClosedRange" => with_obj(v, |o| match o {
            HeapObj::Range(r) => !r.progression,
            HeapObj::FloatRange { .. } => true,
            _ => false,
        })
        .unwrap_or(false),
        "ClosedFloatingPointRange" => {
            with_obj(v, |o| matches!(o, HeapObj::FloatRange { .. })).unwrap_or(false)
        }
        "Collection" => {
            with_obj(v, |o| matches!(o, HeapObj::List(_) | HeapObj::Set(_))).unwrap_or(false)
        }
        "Set" => with_obj(v, |o| matches!(o, HeapObj::Set(_))).unwrap_or(false),
        "Map" => with_obj(v, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false),
        // `EmptySet`/`EmptyMap` implement the read-only interfaces only.
        "MutableSet" => {
            with_obj(v, |o| matches!(o, HeapObj::Set(_))).unwrap_or(false) && !is_empty_literal(v)
        }
        "MutableMap" => {
            with_obj(v, |o| matches!(o, HeapObj::Map(_))).unwrap_or(false) && !is_empty_literal(v)
        }
        "Pair" => with_obj(v, |o| matches!(o, HeapObj::Pair(_, _))).unwrap_or(false),
        "Triple" => with_obj(v, |o| matches!(o, HeapObj::Triple(_, _, _))).unwrap_or(false),
        // A signed range is its own class, and every `…Range` extends the
        // `…Progression` of its element type: `(1..3) is IntProgression` holds,
        // `(1L..3L) is IntRange` does not.
        "IntRange" | "LongRange" | "CharRange" | "IntProgression" | "LongProgression"
        | "CharProgression" => with_obj(v, |o| match o {
            HeapObj::Range(r) if r.unsigned == 0 => {
                let class = r.class_name();
                class == ty || class.replace("Range", "Progression") == ty
            }
            _ => false,
        })
        .unwrap_or(false),
        // Each array type is its own JVM class, told apart by the descriptor:
        // `Array<T>` is a reference array (`[L…;`), and a primitive array is
        // NOT one — `intArrayOf(1) is Array<*>` is `false`.
        "Array" | "IntArray" | "DoubleArray" | "CharArray" | "BooleanArray" | "LongArray"
        | "FloatArray" | "ShortArray" | "ByteArray" => {
            let want = match ty {
                "IntArray" => "[I",
                "LongArray" => "[J",
                "DoubleArray" => "[D",
                "FloatArray" => "[F",
                "CharArray" => "[C",
                "BooleanArray" => "[Z",
                "ShortArray" => "[S",
                "ByteArray" => "[B",
                _ => "[L",
            };
            with_obj(
                v,
                |o| matches!(o, HeapObj::Array { desc, .. } if desc.starts_with(want)),
            )
            .unwrap_or(false)
        }
        other => {
            // A class instance matches its own class and every supertype it
            // registered — the `is Dog` / `is Animal` / `is Greeter` chain.
            let inst = with_obj(v, |o| match o {
                HeapObj::Instance { class, .. } => Some(class.clone()),
                _ => None,
            })
            .flatten();
            if let Some(class) = inst {
                return type_is_a(&class, other);
            }
            // A built-in throwable matches its own class and every supertype it
            // reaches, so `when (e) { is RuntimeException -> … }` behaves like a
            // `catch` arm.
            match thrown_class(v) {
                Some(c) => other == "Throwable" || throwable_is_a(&c, other),
                None => false,
            }
        }
    }
}

/// A coarse Kotlin type label for `recv`, for the `unresolved reference`
/// diagnostic. Not a full type name — just enough to identify the receiver kind.
fn type_label(v: &Value) -> &'static str {
    match v {
        Value::Bool(_) => "Boolean",
        Value::Int(_) => "Int",
        Value::Float(_) => "Double",
        Value::Str(_) => "String",
        _ if is_char(v) => "Char",
        _ => "value",
    }
}

/// Kotlin `Any?.toString()` for the value kinds kotlinrs produces.
pub fn kotlin_string(v: &Value) -> String {
    if is_unit(v) {
        return "kotlin.Unit".to_string();
    }
    match v {
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Float(f) => format_double(*f),
        Value::Str(s) => s.to_string(),
        // Kotlin `null` (carried as `Undef`) stringifies to `null` in
        // interpolation / `println`. `Unit` is a value of its own
        // ([`unit_value`]), answered above.
        Value::Undef => "null".to_string(),
        // A `Char` is a handle in the reserved region, not a heap object, so it
        // renders as its character wherever a value is displayed — including
        // inside a printed `List`/`Set`/`Map`, which is what `Char`-as-an-`Int`
        // could not do.
        Value::Obj(id) => match char_code(v) {
            Some(code) => char_string(code),
            None => display_obj(*id),
        },

        other => other.to_str(),
    }
}

/// Kotlin `Float.toString()` — the JVM's rendering, at 32-bit width.
pub fn format_float(f: f32) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    // `f32`'s longest exact decimal expansion is the smallest subnormal's, at
    // 105 significant digits.
    let (digits, exp) = java_decimal(
        &format!("{:e}", f.abs()),
        &|k| format!("{:.*e}", k, f.abs()),
        120,
    );
    render_decimal(f.is_sign_negative(), &digits, exp)
}

/// Kotlin `Double.toString()`: shortest round-trip, whole values keep a trailing
/// `.0`, and the non-finite forms are `NaN` / `Infinity` / `-Infinity`.
pub fn format_double(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if f == 0.0 {
        // The signed zeroes are distinguished: `-0.0` prints with its sign.
        return if f.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    // `f64`'s longest exact decimal expansion is the smallest subnormal's, at
    // 751 significant digits.
    let (digits, exp) = java_decimal(
        &format!("{:e}", f.abs()),
        &|k| format!("{:.*e}", k, f.abs()),
        800,
    );
    render_decimal(f.is_sign_negative(), &digits, exp)
}

/// Split Rust's `{:e}` form into its significant digits and its decimal
/// exponent, so that the value is `d1.d2…dn × 10^exp`.
fn split_sci(s: &str) -> (String, i32) {
    let (mant, exp) = s.split_once('e').unwrap_or((s, "0"));
    let digits: String = mant.chars().filter(|c| c.is_ascii_digit()).collect();
    (digits, exp.parse().unwrap_or(0))
}

/// The decimal `Float.toString` / `Double.toString` renders, as significant
/// digits plus the exponent of the leading one. `v` is finite, positive and
/// non-zero; `sci` is its shortest round-trip `{:e}` form and `round_to(k)` its
/// `{:.k$e}` form. `exact_digits` is a significant-digit count that exceeds the
/// type's longest exact decimal expansion.
///
/// Rust's shortest round-trip form is the answer in the common case, but the
/// JVM's two rules for choosing among the decimals that round to `v` diverge
/// from it in two places, both of which running programs hit:
///
///   * **A minimum of TWO significant digits.** Where one digit already
///     round-trips, the JVM still picks the closest decimal of length one *or
///     two*, which is the two-digit one. `Float.MIN_VALUE` is `1.4E-45` and not
///     the `1E-45` that round-trips just as well, and `Double.MIN_VALUE` is
///     `4.9E-324`, not `5E-324`.
///   * **Ties break to the EVEN last digit.** An `f32`/`f64` whose exact value
///     sits midway between two decimals of the chosen length has two shortest
///     round-trip forms, and Rust rounds such a tie away from zero where the
///     JVM takes the even one: `16777217.0f * 0.2f` is exactly `3355443.25`,
///     which Rust renders `3355443.3` and Kotlin `3355443.2`.
///
/// The exact expansion is only consulted when the digit past the chosen length
/// rounds to `5`, which is the only way a tie can present — so the ordinary
/// value pays two cheap formats and nothing else.
fn java_decimal(
    sci: &str,
    round_to: &dyn Fn(usize) -> String,
    exact_digits: usize,
) -> (String, i32) {
    let (short_digits, short_exp) = split_sci(sci);
    // Two significant digits minimum, but ONLY where the value renders in
    // scientific form: what the JVM requires is a fractional digit in the
    // rendered mantissa, and the plain form's `0.1` / `100.0` already has one
    // while `1E-45`'s does not. That is why `Float.MIN_VALUE` is `1.4E-45`
    // while `0.1f`, whose shortest form is one digit too, stays `0.1`.
    let p = if short_digits.len() < 2 && !is_plain(short_exp) {
        2
    } else {
        short_digits.len()
    };
    let (cand, cand_exp) = split_sci(&round_to(p - 1));

    // A tie shows as an exact `5` one digit past the chosen length. Anything
    // else there rules one out, and that is the overwhelmingly common case.
    let (probe, _) = split_sci(&round_to(p));
    if !probe.ends_with('5') {
        return (cand, cand_exp);
    }

    let (exact, exact_exp) = split_sci(&round_to(exact_digits));
    let tail = &exact[p.min(exact.len())..];
    let is_tie = tail.starts_with('5') && tail[1..].bytes().all(|b| b == b'0');
    if !is_tie {
        return (cand, cand_exp);
    }
    // `cand` rounded the tie away from zero, so it is the UPPER of the two
    // candidates and the lower one is the exact expansion truncated. Exactly one
    // of the two ends in an even digit.
    let lower = &exact[..p];
    if lower.as_bytes()[p - 1] % 2 == 0 {
        (lower.to_string(), exact_exp)
    } else {
        (cand, cand_exp)
    }
}

/// Whether a decimal with this leading-digit exponent renders in plain form.
/// The JVM's window is `[1e-3, 1e7)`, which is `-3 <= exp <= 6`.
fn is_plain(exp: i32) -> bool {
    (-3..=6).contains(&exp)
}

/// Render a chosen decimal — the value `d1.d2…dn × 10^exp` — the way the JVM
/// does: plain decimal inside `[1e-3, 1e7)`, "computerized scientific notation"
/// outside it, always with at least one digit on each side of the point.
fn render_decimal(neg: bool, digits: &str, exp: i32) -> String {
    let sign = if neg { "-" } else { "" };
    if is_plain(exp) {
        if exp < 0 {
            // `0.00…d1d2…` — the leading zero, then `-exp - 1` more.
            let lead = "0".repeat((-exp - 1) as usize);
            return format!("{sign}0.{lead}{digits}");
        }
        let point = exp as usize + 1;
        return if point >= digits.len() {
            // More integer places than digits: pad, and the fraction is `.0`.
            let pad = "0".repeat(point - digits.len());
            format!("{sign}{digits}{pad}.0")
        } else {
            format!("{sign}{}.{}", &digits[..point], &digits[point..])
        };
    }
    let frac = if digits.len() > 1 { &digits[1..] } else { "0" };
    format!("{sign}{}.{frac}E{exp}", &digits[..1])
}

// ── kotlin.random ───────────────────────────────────────────────────────────

/// `XorWowRandom(seed1, seed2)` — the state `Random(seed)` starts from, before
/// the constructor's 64 discarded draws.
///
/// `Random(seed: Int)` is `XorWowRandom(seed, seed shr 31)` and
/// `Random(seed: Long)` is `XorWowRandom(seed.toInt(), (seed shr 32).toInt())`;
/// for every seed an `Int` can hold those are the same two words, so one
/// constructor serves both.
fn xorwow_new(seed: i64) -> Result<[i32; 6], String> {
    let (s1, s2) = (seed as i32, (seed >> 32) as i32);
    let mut st = [s1, s2, 0, 0, !s1, (s1 << 10) ^ ((s2 as u32) >> 4) as i32];
    if (st[0] | st[1] | st[2] | st[3] | st[4]) == 0 {
        return Err(
            "java.lang.IllegalArgumentException: Initial state must have at least one non-zero element."
                .to_string(),
        );
    }
    for _ in 0..64 {
        xorwow_next(&mut st);
    }
    Ok(st)
}

/// `XorWowRandom.nextInt()` — Marsaglia's xorwow step.
fn xorwow_next(st: &mut [i32; 6]) -> i32 {
    let mut t = st[0];
    t ^= ((t as u32) >> 2) as i32;
    st[0] = st[1];
    st[1] = st[2];
    st[2] = st[3];
    let v0 = st[4];
    st[3] = v0;
    t = (t ^ (t << 1)) ^ v0 ^ (v0 << 4);
    st[4] = t;
    st[5] = st[5].wrapping_add(362437);
    t.wrapping_add(st[5])
}

/// `nextBits(n)`: the top `n` bits of the next draw (`takeUpperBits`).
fn xorwow_bits(st: &mut [i32; 6], n: u32) -> i32 {
    let r = xorwow_next(st);
    if n == 0 {
        0
    } else {
        ((r as u32) >> (32 - n)) as i32
    }
}

/// `Random.nextInt(from, until)`: a power-of-two span takes the top bits, any
/// other span rejection-samples, and a span wider than `Int` draws until a
/// value lands inside.
fn xorwow_int_in(st: &mut [i32; 6], from: i32, until: i32) -> Result<i32, String> {
    if until <= from {
        return Err(format!(
            "java.lang.IllegalArgumentException: Random range is empty: [{from}, {until})."
        ));
    }
    let n = until.wrapping_sub(from);
    if n > 0 || n == i32::MIN {
        let rnd = if n & n.wrapping_neg() == n {
            xorwow_bits(st, 31 - n.leading_zeros())
        } else {
            loop {
                let bits = ((xorwow_next(st) as u32) >> 1) as i32;
                let v = bits % n;
                if bits.wrapping_sub(v).wrapping_add(n - 1) >= 0 {
                    break v;
                }
            }
        };
        Ok(from.wrapping_add(rnd))
    } else {
        loop {
            let r = xorwow_next(st);
            if (from..until).contains(&r) {
                return Ok(r);
            }
        }
    }
}

/// `Random.nextLong()`.
fn xorwow_long(st: &mut [i32; 6]) -> i64 {
    let hi = i64::from(xorwow_next(st));
    let lo = i64::from(xorwow_next(st));
    (hi << 32).wrapping_add(lo)
}

/// `Random.nextLong(from, until)`, on the same plan as the `Int` form.
fn xorwow_long_in(st: &mut [i32; 6], from: i64, until: i64) -> Result<i64, String> {
    if until <= from {
        return Err(format!(
            "java.lang.IllegalArgumentException: Random range is empty: [{from}, {until})."
        ));
    }
    let n = until.wrapping_sub(from);
    if n > 0 {
        let rnd = if n & n.wrapping_neg() == n {
            let (n_low, n_high) = (n as i32, (n as u64 >> 32) as i32);
            if n_low != 0 {
                i64::from(xorwow_bits(st, 31 - n_low.leading_zeros())) & 0xFFFF_FFFF
            } else if n_high == 1 {
                i64::from(xorwow_next(st)) & 0xFFFF_FFFF
            } else {
                let hi = i64::from(xorwow_bits(st, 31 - n_high.leading_zeros()));
                (hi << 32).wrapping_add(i64::from(xorwow_next(st)) & 0xFFFF_FFFF)
            }
        } else {
            loop {
                let bits = ((xorwow_long(st) as u64) >> 1) as i64;
                let v = bits % n;
                if bits.wrapping_sub(v).wrapping_add(n - 1) >= 0 {
                    break v;
                }
            }
        };
        Ok(from.wrapping_add(rnd))
    } else {
        loop {
            let r = xorwow_long(st);
            if (from..until).contains(&r) {
                return Ok(r);
            }
        }
    }
}

/// `Random.nextDouble()`: 53 bits, as `doubleFromParts(nextBits(26), nextBits(27))`.
fn xorwow_double(st: &mut [i32; 6]) -> f64 {
    let hi = i64::from(xorwow_bits(st, 26));
    let lo = i64::from(xorwow_bits(st, 27));
    ((hi << 27) + lo) as f64 / (1u64 << 53) as f64
}

/// `Random.nextDouble(from, until)`, including the halved-span path for a span
/// that overflows to infinity and the clamp that keeps the answer below `until`.
fn xorwow_double_in(st: &mut [i32; 6], from: f64, until: f64) -> Result<f64, String> {
    if until.is_nan() || from.is_nan() || until <= from {
        return Err(format!(
            "java.lang.IllegalArgumentException: Random range is empty: [{}, {}).",
            kotlin_string(&Value::Float(from)),
            kotlin_string(&Value::Float(until))
        ));
    }
    let size = until - from;
    let r = if size.is_infinite() && from.is_finite() && until.is_finite() {
        let r1 = xorwow_double(st) * (until / 2.0 - from / 2.0);
        from + r1 + r1
    } else {
        from + xorwow_double(st) * size
    };
    Ok(if r >= until { next_down(until) } else { r })
}

/// `Math.nextDown` for a finite, non-zero-crossing `f64`.
fn next_down(x: f64) -> f64 {
    if x.is_nan() || x == f64::NEG_INFINITY {
        x
    } else if x == 0.0 {
        -f64::from_bits(1)
    } else if x > 0.0 {
        f64::from_bits(x.to_bits() - 1)
    } else {
        f64::from_bits(x.to_bits() + 1)
    }
}

thread_local! {
    /// `Random.Default`: one generator for the run, seeded from the clock, which
    /// the unseeded `shuffled()`/`random()`/`Random.nextInt()` all draw from.
    static RANDOM_DEFAULT: RefCell<Option<Value>> = const { RefCell::new(None) };
}

/// The `Random.Default` handle.
fn random_default() -> Value {
    RANDOM_DEFAULT.with(|c| {
        c.borrow_mut()
            .get_or_insert_with(|| {
                let seed = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as i64)
                    .unwrap_or(1)
                    | 1;
                alloc(HeapObj::Random(
                    xorwow_new(seed).unwrap_or([1, 0, 0, 0, 0, 0]),
                ))
            })
            .clone()
    })
}

/// Run `f` on the state of the generator `rng`, writing the advanced state
/// back. `None` when `rng` is not a `Random`.
fn with_rng<T>(rng: &Value, f: impl FnOnce(&mut [i32; 6]) -> T) -> Option<T> {
    with_obj_mut(rng, |o| match o {
        HeapObj::Random(st) => Some(f(st)),
        _ => None,
    })
    .flatten()
}

/// `KT_RANDOM`: `arg` 0 builds `Random(seed)` from the value on top; `arg` 1
/// pushes `Random.Default`.
fn b_random(vm: &mut VM, arg: u8) {
    if arg == 1 {
        vm.push(random_default());
        return;
    }
    let seed = vm.pop();
    match xorwow_new(seed.to_int()) {
        Ok(st) => vm.push(alloc(HeapObj::Random(st))),
        Err(e) => {
            fault(vm, e);
            vm.push(Value::Undef);
        }
    }
}

/// The multiplier, increment and 48-bit mask of `java.util.Random`'s LCG.
const JRANDOM_MULT: i64 = 0x5_DEEC_E66D;
const JRANDOM_ADD: i64 = 0xB;
const JRANDOM_MASK: i64 = (1 << 48) - 1;

/// `new java.util.Random(seed)`: the seed is scrambled once, as `setSeed` does.
fn jrandom_new(seed: i64) -> Value {
    alloc(HeapObj::JRandom((seed ^ JRANDOM_MULT) & JRANDOM_MASK))
}

/// `Random.next(bits)` on a `java.util.Random` receiver, advancing it. `None`
/// for any other receiver.
fn jrandom_next(rng: &Value, bits: u32) -> Option<i32> {
    with_obj_mut(rng, |o| match o {
        HeapObj::JRandom(seed) => {
            *seed = (seed.wrapping_mul(JRANDOM_MULT).wrapping_add(JRANDOM_ADD)) & JRANDOM_MASK;
            Some((*seed >> (48 - bits)) as i32)
        }
        _ => None,
    })
    .flatten()
}

/// `java.util.Random.nextInt(bound)`, the JDK's rejection loop included.
/// `None` when `rng` is not a `java.util.Random`.
fn jrandom_next_int(rng: &Value, bound: i32) -> Option<Result<i32, String>> {
    let mut r = jrandom_next(rng, 31)?;
    if bound <= 0 {
        return Some(Err(
            "java.lang.IllegalArgumentException: bound must be positive".to_string(),
        ));
    }
    let m = bound - 1;
    if bound & m == 0 {
        return Some(Ok(((i64::from(bound) * i64::from(r)) >> 31) as i32));
    }
    let mut u = r;
    loop {
        r = u % bound;
        if u.wrapping_sub(r).wrapping_add(m) >= 0 {
            return Some(Ok(r));
        }
        u = jrandom_next(rng, 31)?;
    }
}

/// The members of a `java.util.Random` receiver, or `None` for any other.
fn jrandom_method(recv: &Value, name: &str, args: &[Value]) -> Option<Result<Value, String>> {
    if !matches!(
        with_obj(recv, |o| matches!(o, HeapObj::JRandom(_))),
        Some(true)
    ) {
        return None;
    }
    let next = |bits| jrandom_next(recv, bits).unwrap_or(0);
    Some(Ok(match (name, args) {
        ("nextInt", []) => Value::Int(i64::from(next(32))),
        ("nextInt", [b]) => {
            return jrandom_next_int(recv, b.to_int() as i32)
                .map(|r| r.map(|i| Value::Int(i64::from(i))))
        }
        ("nextLong", []) => {
            let hi = i64::from(next(32));
            let lo = i64::from(next(32));
            box_i64((hi << 32).wrapping_add(lo))
        }
        ("nextDouble", []) => {
            let hi = i64::from(next(26));
            let lo = i64::from(next(27));
            Value::Float(((hi << 27) + lo) as f64 * (1.0 / (1u64 << 53) as f64))
        }
        ("nextFloat", []) => box_f32(f64::from(next(24) as f32 / (1 << 24) as f32)),
        ("nextBoolean", []) => Value::Bool(next(1) != 0),
        _ => return Some(Err(format!("unresolved reference: {name} on Random"))),
    }))
}

/// The members of a `Random` receiver, or `None` for any other receiver.
fn random_method(recv: &Value, name: &str, args: &[Value]) -> Option<Result<Value, String>> {
    if !matches!(
        with_obj(recv, |o| matches!(o, HeapObj::Random(_))),
        Some(true)
    ) {
        return None;
    }
    // A `Float`, boxed so it renders through `Float.toString` — and boxed
    // AFTER the draw, since allocating inside the generator's heap borrow
    // would borrow the heap twice.
    if name == "nextFloat" && args.is_empty() {
        let bits = with_rng(recv, |st| xorwow_bits(st, 24))?;
        return Some(Ok(box_f32(f64::from(bits as f32 / (1 << 24) as f32))));
    }
    let int = |i: usize| args.get(i).map(|v| v.to_int()).unwrap_or(0);
    let dbl = |i: usize| args.get(i).map(|v| v.to_float()).unwrap_or(0.0);
    with_rng(recv, |st| match (name, args.len()) {
        ("nextInt", 0) => Ok(Value::Int(i64::from(xorwow_next(st)))),
        ("nextInt", 1) => xorwow_int_in(st, 0, int(0) as i32).map(|v| Value::Int(i64::from(v))),
        ("nextInt", 2) => {
            xorwow_int_in(st, int(0) as i32, int(1) as i32).map(|v| Value::Int(i64::from(v)))
        }
        ("nextLong", 0) => Ok(Value::Int(xorwow_long(st))),
        ("nextLong", 1) => xorwow_long_in(st, 0, int(0)).map(Value::Int),
        ("nextLong", 2) => xorwow_long_in(st, int(0), int(1)).map(Value::Int),
        ("nextDouble", 0) => Ok(Value::Float(xorwow_double(st))),
        ("nextDouble", 1) => xorwow_double_in(st, 0.0, dbl(0)).map(Value::Float),
        ("nextDouble", 2) => xorwow_double_in(st, dbl(0), dbl(1)).map(Value::Float),
        ("nextBoolean", 0) => Ok(Value::Bool(xorwow_bits(st, 1) != 0)),
        ("nextBits", 1) => Ok(Value::Int(i64::from(xorwow_bits(st, int(0) as u32)))),
        _ => Err(format!("unresolved reference: {name} on Random")),
    })
}

/// The `Regex` behind `v`, when `v` is one.
fn regex_of(v: &Value) -> Option<Rc<KRegex>> {
    with_obj(v, |o| match o {
        HeapObj::Regex(re) => Some(re.clone()),
        _ => None,
    })
    .flatten()
}

/// The UTF-16 index of byte offset `byte` in `text` — the unit every Kotlin
/// `String` position is counted in.
fn utf16_index(text: &str, byte: usize) -> i64 {
    text[..byte].encode_utf16().count() as i64
}

/// The byte offset of UTF-16 index `index` in `text`, or `None` for an index
/// outside `0..=length`.
fn byte_of_utf16(text: &str, index: i64) -> Option<usize> {
    let len = text.encode_utf16().count() as i64;
    if !(0..=len).contains(&index) {
        return None;
    }
    let mut units = 0i64;
    for (b, c) in text.char_indices() {
        if units >= index {
            return Some(b);
        }
        units += c.len_utf16() as i64;
    }
    Some(text.len())
}

/// The `IntRange` Kotlin reports for the byte span `start..end` of `text`:
/// inclusive, so an empty match at 3 is `3..2`.
fn utf16_range(text: &str, start: usize, end: usize) -> Value {
    let first = utf16_index(text, start);
    let last = utf16_index(text, end) - 1;
    alloc(HeapObj::Range(RangeObj::new(
        first,
        last,
        RangeForm::Inclusive,
        false,
    )))
}

fn alloc_match(re: &Rc<KRegex>, text: &Rc<str>, m: Match) -> Value {
    alloc(HeapObj::RegexMatch {
        re: re.clone(),
        text: text.clone(),
        groups: m.groups,
    })
}

/// A nullable `MatchResult` — `find`/`matchEntire` answer `null` for no match.
fn match_or_null(re: &Rc<KRegex>, text: &Rc<str>, m: Option<Match>) -> Value {
    m.map_or(Value::Undef, |m| alloc_match(re, text, m))
}

/// `regex.replace(input, …)` / `input.replace(regex, …)`: every match (or only
/// the first) replaced by the expanded `with` string, or by what a
/// `(MatchResult) -> CharSequence` lambda answers for it — which, unlike the
/// string, is inserted literally.
fn regex_replace(
    vm: &mut VM,
    re: &Rc<KRegex>,
    input: &str,
    with: &Value,
    first_only: bool,
) -> Result<Value, String> {
    let text: Rc<str> = Rc::from(input);
    let mut matches = re.find_all(input, 0)?;
    if first_only {
        matches.truncate(1);
    }
    let lambda = closure_meta(with).is_some();
    let mut out = String::new();
    let mut last = 0;
    for m in matches {
        out.push_str(&input[last..m.start()]);
        let end = m.end();
        if lambda {
            let arg = alloc_match(re, &text, m);
            out.push_str(&kotlin_string(&invoke_closure(vm, with, &[arg])?));
        } else {
            out.push_str(&re.expand(input, &m, &kotlin_string(with))?);
        }
        last = end;
    }
    out.push_str(&input[last..]);
    Ok(Value::str(out))
}

/// `Regex(pattern)` / `pattern.toRegex()`.
fn new_regex(pattern: &str) -> Result<Value, String> {
    Ok(alloc(HeapObj::Regex(Rc::new(KRegex::new(pattern)?))))
}

/// The members of `Regex`, `MatchResult`, and `MatchGroup`, and the `String`
/// members that take a `Regex` — or `None` for any other receiver.
fn regex_method(
    vm: &mut VM,
    recv: &Value,
    name: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    if let Value::Str(s) = recv {
        if name == "toRegex" && args.is_empty() {
            return Some(new_regex(s));
        }
        let re = args.first().and_then(regex_of)?;
        let input = s.to_string();
        return Some(match (name, args.len()) {
            ("replace", 2) => regex_replace(vm, &re, &input, &args[1], false),
            ("replaceFirst", 2) => regex_replace(vm, &re, &input, &args[1], true),
            ("matches", 1) => re.match_entire(&input).map(|m| Value::Bool(m.is_some())),
            ("contains", 1) => re.contains_match(&input).map(Value::Bool),
            ("split", 1 | 2) => regex_split(&re, &input, args.get(1)),
            _ => return None,
        });
    }
    if let Some(re) = regex_of(recv) {
        let input = args.first().map(kotlin_string).unwrap_or_default();
        let text: Rc<str> = Rc::from(input.as_str());
        // The optional `startIndex`. An index outside the input is refused
        // in two wordings: `find` passes it to `Matcher.find(int)`, while
        // `findAll` checks it in Kotlin first.
        let start = args.get(1).map_or(0, |v| v.to_int());
        let from = |refusal: String| -> Result<usize, String> {
            byte_of_utf16(&input, start)
                .ok_or_else(|| format!("java.lang.IndexOutOfBoundsException: {refusal}"))
        };
        let len = input.encode_utf16().count();
        return Some(match (name, args.len()) {
            ("pattern" | "toString", 0) => Ok(Value::str(re.pattern.clone())),
            ("matches", 1) => re.match_entire(&input).map(|m| Value::Bool(m.is_some())),
            ("containsMatchIn", 1) => re.contains_match(&input).map(Value::Bool),
            ("matchEntire", 1) => re
                .match_entire(&input)
                .map(|m| match_or_null(&re, &text, m)),
            ("find", 1 | 2) => from("Illegal start index".to_string())
                .and_then(|at| re.find_at(&input, at))
                .map(|m| match_or_null(&re, &text, m)),
            ("findAll", 1 | 2) => from(format!(
                "Start index out of bounds: {start}, input length: {len}"
            ))
            .and_then(|at| re.find_all(&input, at))
            .map(|ms| {
                let items = ms.into_iter().map(|m| alloc_match(&re, &text, m)).collect();
                tag_sequence(alloc(HeapObj::List(items)))
            }),
            ("replace", 2) => regex_replace(vm, &re, &input, &args[1], false),
            ("replaceFirst", 2) => regex_replace(vm, &re, &input, &args[1], true),
            ("split", 1 | 2) => regex_split(&re, &input, args.get(1)),
            _ => Err(format!("unresolved reference: {name} on Regex")),
        });
    }
    let found = with_obj(recv, |o| match o {
        HeapObj::RegexMatch { re, text, groups } => {
            Some((re.clone(), text.clone(), groups.clone()))
        }
        _ => None,
    })
    .flatten();
    if let Some((re, text, groups)) = found {
        let slice = |g: &Option<(usize, usize)>| g.map(|(s, e)| text[s..e].to_string());
        let (start, end) = groups[0].unwrap_or((0, 0));
        return Some(match (name, args.len()) {
            ("value", 0) => Ok(Value::str(text[start..end].to_string())),
            ("range", 0) => Ok(utf16_range(&text, start, end)),
            ("groupValues", 0) => Ok(alloc_ro_list(
                groups
                    .iter()
                    .map(|g| Value::str(slice(g).unwrap_or_default()))
                    .collect(),
            )),
            // `destructured` is the groups after the whole match, taken apart
            // through `component1()`…, which a list answers.
            ("destructured", 0) => Ok(alloc_ro_list(
                groups
                    .iter()
                    .skip(1)
                    .map(|g| Value::str(slice(g).unwrap_or_default()))
                    .collect(),
            )),
            ("groups", 0) => {
                let list = alloc_ro_list(
                    groups
                        .iter()
                        .map(|g| match g {
                            Some((s, e)) => alloc(HeapObj::MatchGroup {
                                value: text[*s..*e].to_string(),
                                first: utf16_index(&text, *s),
                                last: utf16_index(&text, *e) - 1,
                            }),
                            None => Value::Undef,
                        })
                        .collect(),
                );
                if let Value::Obj(id) = list {
                    MATCH_GROUPS.with(|t| t.borrow_mut().insert(id, re.clone()));
                }
                Ok(list)
            }
            ("next", 0) => {
                let m = Match { groups };
                match next_search(&text, &m) {
                    Some(at) => re.find_at(&text, at).map(|n| match_or_null(&re, &text, n)),
                    None => Ok(Value::Undef),
                }
            }
            _ => Err(format!("unresolved reference: {name} on MatchResult")),
        });
    }
    let group = with_obj(recv, |o| match o {
        HeapObj::MatchGroup { value, first, last } => Some((value.clone(), *first, *last)),
        _ => None,
    })
    .flatten()?;
    let (value, first, last) = group;
    let range = || {
        alloc(HeapObj::Range(RangeObj::new(
            first,
            last,
            RangeForm::Inclusive,
            false,
        )))
    };
    Some(match (name, args.len()) {
        ("value" | "component1", 0) => Ok(Value::str(value)),
        ("range" | "component2", 0) => Ok(range()),
        _ => Err(format!("unresolved reference: {name} on MatchGroup")),
    })
}

/// `groups["name"]` / `groups.get("name")` on a `MatchResult.groups` list: the
/// group declared under that name, or `Matcher`'s refusal for a name the
/// pattern does not declare. `None` for any other receiver or a non-`String`
/// index.
fn named_group(recv: &Value, index: &Value) -> Option<Result<Value, String>> {
    let (Value::Obj(id), Value::Str(name)) = (recv, index) else {
        return None;
    };
    let re = MATCH_GROUPS.with(|t| t.borrow().get(id).cloned())?;
    Some(match re.group_index(name) {
        Some(i) => Ok(list_snapshot(recv)
            .and_then(|items| items.get(i).cloned())
            .unwrap_or(Value::Undef)),
        None => Err(format!(
            "java.lang.IllegalArgumentException: No group with name <{name}>"
        )),
    })
}

/// `split(regex, limit)` in either spelling. A negative limit is Kotlin's
/// `IllegalArgumentException`.
fn regex_split(re: &KRegex, input: &str, limit: Option<&Value>) -> Result<Value, String> {
    let limit = limit.map_or(0, |v| v.to_int());
    if limit < 0 {
        return Err(format!(
            "java.lang.IllegalArgumentException: Limit must be non-negative, but was {limit}"
        ));
    }
    let parts = re.split(input, limit as usize)?;
    Ok(alloc_ro_list(parts.into_iter().map(Value::str).collect()))
}

/// `shuffle(random)`'s walk: from the last index down to 1, swap each slot with
/// one drawn from `0..=i`. `shuffled` runs it on a copy.
fn shuffle_with(items: &mut [Value], rng: &Value) -> Result<(), String> {
    for i in (1..items.len()).rev() {
        let j = random_index(rng, i + 1)
            .map_err(|_| format!("unresolved reference: shuffle on {}", obj_label(rng)))?;
        items.swap(i, j);
    }
    Ok(())
}

/// `random(random)` over a receiver of `n` elements: the index the draw picks.
fn random_index(rng: &Value, n: usize) -> Result<usize, String> {
    // A `java.util.Random` draws with its own `nextInt(bound)` — the draw
    // `Collections.shuffle(list, rnd)` makes, over the same descending walk.
    if let Some(r) = jrandom_next_int(rng, n as i32) {
        return r.map(|i| i as usize);
    }
    with_rng(rng, |st| xorwow_int_in(st, 0, n as i32))
        .ok_or_else(|| format!("unresolved reference: random on {}", obj_label(rng)))?
        .map(|i| i as usize)
}

/// `java.util.Arrays.deepToString`, ported from its recursive helper: elements
/// joined by `", "` inside `[` `]`, an element that is an array (object or
/// primitive) rendered recursively, and an array already on the rendering
/// path — a self-reference — written as `[...]`. `null` is `"null"`.
fn deep_to_string(a: &Value, seen: &mut Vec<u32>, out: &mut String) {
    let Value::Obj(id) = a else { return };
    let Some(items) = with_obj(a, |o| match o {
        HeapObj::Array { items, .. } => Some(items.clone()),
        _ => None,
    })
    .flatten() else {
        return;
    };
    seen.push(*id);
    out.push('[');
    for (i, e) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let is_array = with_obj(e, |o| matches!(o, HeapObj::Array { .. })).unwrap_or(false);
        match e {
            Value::Obj(eid) if is_array && seen.contains(eid) => out.push_str("[...]"),
            _ if is_array => deep_to_string(e, seen, out),
            _ => out.push_str(&kotlin_string(e)),
        }
    }
    out.push(']');
    seen.pop();
}

/// Whether `v` is a `kotlin.Number`: an `Int`/`Short`/`Byte`, a `Double`, or a
/// boxed `Long`/`Float`.
fn is_number(v: &Value) -> bool {
    matches!(v, Value::Int(_) | Value::Float(_))
        || i64_box(v).is_some()
        || f32_box(v).is_some()
        || narrow_box(v).is_some()
}

/// Whether `v` is a floating-point number: a `Double` or a boxed `Float`.
fn is_float(v: &Value) -> bool {
    matches!(v, Value::Float(_)) || f32_box(v).is_some()
}

/// The `ClosedFloatingPointRange` behind `v`, as `(start, end)`, or `None`.
fn float_range_of(v: &Value) -> Option<(Value, Value)> {
    with_obj(v, |o| match o {
        HeapObj::FloatRange { start, end } => Some((start.clone(), end.clone())),
        _ => None,
    })
    .flatten()
}

/// The stdlib class behind a floating-point range, told from an endpoint's
/// width: `1.0f..3.0f` is a `ClosedFloatRange`, every other a
/// `ClosedDoubleRange`.
fn float_range_class(start: &Value) -> &'static str {
    if f32_box(start).is_some() {
        "ClosedFloatRange"
    } else {
        "ClosedDoubleRange"
    }
}

/// The members a `ClosedFloatingPointRange` has: the two endpoints, the IEEE
/// membership test (`lessThanOrEquals` is `<=`, so `NaN` is never in a range
/// and `-0.0 in 0.0..1.0` holds), and `isEmpty()`, which is `!(start <= end)`.
fn float_range_method(start: &Value, end: &Value, name: &str, args: &[Value]) -> Option<Value> {
    let (lo, hi) = (num_f64(start), num_f64(end));
    match (name, args) {
        ("start", []) => Some(start.clone()),
        ("endInclusive", []) => Some(end.clone()),
        ("isEmpty", []) => Some(Value::Bool(float_range_empty(lo, hi))),
        ("contains", [v]) => Some(Value::Bool(float_range_contains(lo, hi, v))),
        _ => None,
    }
}

/// `v in lo..hi` for a floating-point range. Only a `Double`/`Float` can reach
/// it on the reference — `2 in 1.0..3.0` is a compile error there — so a
/// non-number answers `false` rather than being coerced.
fn float_range_contains(lo: f64, hi: f64, v: &Value) -> bool {
    is_number(v) && {
        let x = num_f64(v);
        lo <= x && x <= hi
    }
}

/// The first and last element of an integral range VALUE (`1..3`, `'a'..'f'`),
/// or `None` for anything else — including a progression with a step, which has
/// no single clamp interval.
fn range_ends(v: &Value) -> Option<(i64, i64)> {
    with_obj(v, |o| match o {
        HeapObj::Range(r) if !r.progression => Some((r.first, r.end)),
        _ => None,
    })
    .flatten()
}

/// `KT_SYSTEM` — see [`KT_SYSTEM`].
fn b_system(vm: &mut VM, argc: u8) -> Value {
    use std::io::Write;
    let name = vm.pop().to_str();
    let mut args = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        args.push(vm.pop());
    }
    args.reverse();
    let text = |args: &[Value]| args.first().map(|v| v.to_str()).unwrap_or_default();
    match name.as_str() {
        // Stop the run and hand the status back to the runner rather than
        // ending the process: the CLI exits with it, an embedded run reports it.
        // Like the JVM's, no `finally` block runs on the way out.
        "exit" => {
            let code = args.first().map_or(0, |v| v.to_int()) as i32;
            EXIT_CODE.with(|c| c.set(Some(code)));
            vm.request_halt();
            Value::Undef
        }
        // `readLine()` is null at end of input; `readln()` throws there.
        "readLine" | "readln" => {
            if unwinding() {
                return Value::Undef;
            }
            match read_stdin_line() {
                Some(line) => Value::str(line),
                None if name == "readln" => {
                    fault(
                        vm,
                        "kotlin.io.ReadAfterEOFException: EOF has already been reached",
                    );
                    Value::Undef
                }
                None => Value::Undef,
            }
        }
        "currentTimeMillis" => {
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            Value::Int(ms as i64)
        }
        "nanoTime" => Value::Int(system_nanos()),
        "elapsedMillis" | "elapsedNanos" => {
            let since = args.first().map_or(0, |v| v.to_int());
            let ns = system_nanos() - since;
            Value::Int(if name == "elapsedMillis" {
                ns / 1_000_000
            } else {
                ns
            })
        }
        "lineSeparator" => Value::str("\n"),
        // `Thread.sleep(millis)`; a negative duration is the JDK's
        // `IllegalArgumentException: timeout value is negative`.
        "sleep" => {
            let ms = args.first().map_or(0, |v| v.to_int());
            if ms < 0 {
                fault(
                    vm,
                    "java.lang.IllegalArgumentException: timeout value is negative",
                );
            } else {
                std::thread::sleep(std::time::Duration::from_millis(ms as u64));
            }
            Value::Undef
        }
        "getenv" => match std::env::var(text(&args)) {
            Ok(v) => Value::str(v),
            Err(_) => Value::Undef,
        },
        "err.println" | "err.print" => {
            if !unwinding() {
                let _ = std::io::stdout().flush();
                if name == "err.println" {
                    eprintln!("{}", text(&args));
                } else {
                    eprint!("{}", text(&args));
                }
            }
            Value::Undef
        }
        _ => Value::Undef,
    }
}

/// `System.nanoTime()`: nanoseconds on a monotonic clock whose origin is the
/// first read, which is all the JVM promises about the value.
fn system_nanos() -> i64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_nanos() as i64
}

/// The element count of a list-backed receiver, 0 for anything else.
fn deque_len(recv: &Value) -> usize {
    with_obj(recv, |o| match o {
        HeapObj::List(items) => items.len(),
        _ => 0,
    })
    .unwrap_or(0)
}

thread_local! {
    /// The `kotlin.Unit` object — see [`unit_value`].
    static UNIT: RefCell<Option<Value>> = const { RefCell::new(None) };
}

/// `kotlin.Unit` as a VALUE: a heap object of its own, so it is not `null`
/// (`{ println() }() == null` is false, and an elvis does not take it) and it
/// prints `kotlin.Unit` wherever it lands — a list, a template, an `Any`.
/// What a `Unit` function or lambda answers, and what the name `Unit` reads.
fn unit_value() -> Value {
    UNIT.with(|u| {
        let mut u = u.borrow_mut();
        if u.is_none() {
            *u = Some(alloc(HeapObj::List(Vec::new())));
        }
        u.clone().unwrap_or(Value::Undef)
    })
}

fn is_unit(v: &Value) -> bool {
    matches!(v, Value::Obj(_))
        && UNIT.with(
            |u| matches!((u.borrow().as_ref(), v), (Some(Value::Obj(a)), Value::Obj(b)) if a == b),
        )
}

thread_local! {
    /// Collection handle → its structural modification count — the JDK's
    /// `modCount`, which an iterator compares to raise
    /// `ConcurrentModificationException`. See [`note_mod`].
    static MOD_COUNTS: RefCell<std::collections::HashMap<u32, u64>> =
        RefCell::new(std::collections::HashMap::new());
}

fn mod_count(v: &Value) -> u64 {
    let Value::Obj(id) = v else { return 0 };
    MOD_COUNTS.with(|t| t.borrow().get(id).copied().unwrap_or(0))
}

/// A collection's size before a member call, when it is one.
fn mod_len(v: &Value) -> Option<i64> {
    with_obj(v, |o| {
        matches!(o, HeapObj::List(_) | HeapObj::Set(_) | HeapObj::Map(_))
    })
    .unwrap_or(false)
    .then(|| iter_len(v))
    .flatten()
}

/// Count a structural modification of `v` by the member `name`: any change of
/// size, and the in-place sorts and `replaceAll` of a list of two or more,
/// which `ArrayList` counts too. A `set` and a `put` over an existing key are
/// not structural, as on the JDK.
fn note_mod(v: &Value, name: &str, before: Option<i64>) {
    let Some(before) = before else { return };
    let after = iter_len(v).unwrap_or(before);
    let is_list = with_obj(v, |o| matches!(o, HeapObj::List(_))).unwrap_or(false);
    let reorder = is_list
        && after > 1
        && matches!(
            name,
            "sort" | "sortDescending" | "sortWith" | "sortBy" | "sortByDescending" | "replaceAll"
        );
    if after != before || reorder {
        if let Value::Obj(id) = v {
            MOD_COUNTS.with(|t| *t.borrow_mut().entry(*id).or_insert(0) += 1);
        }
    }
}

/// Whether `v` is an EMPTY read-only `Set`/`Map` literal — Kotlin's
/// `EmptySet`/`EmptyMap`, which no `MutableSet`/`MutableMap` cast accepts.
fn is_empty_literal(v: &Value) -> bool {
    let Value::Obj(id) = v else { return false };
    COLL_LITERAL_TAG.with(|t| t.borrow().contains(id))
        && with_obj(v, |o| match o {
            HeapObj::Set(items) => items.is_empty(),
            HeapObj::Map(entries) => entries.is_empty(),
            _ => false,
        })
        .unwrap_or(false)
}

/// Mark `v` as built by a collapsing read-only builder — see [`COLL_LITERAL`] —
/// and hand it back.
fn tag_literal(v: &Value) -> Value {
    if let Value::Obj(id) = v {
        COLL_LITERAL_TAG.with(|t| {
            t.borrow_mut().insert(*id);
        });
    }
    v.clone()
}

/// The JDK interface a Kotlin collection type NAME erases to, as a cast's
/// TARGET names it: `x as List<*>` checks `java.util.List`, which the mutable
/// and read-only spellings share. Only for the target — a receiver is named by
/// its runtime class ([`runtime_jvm_class`]), never by an interface.
fn jvm_interface(ty: &str) -> Option<(&'static str, bool)> {
    Some(match ty {
        "List" | "MutableList" => ("java.util.List", true),
        "Set" | "MutableSet" => ("java.util.Set", true),
        "Map" | "MutableMap" => ("java.util.Map", true),
        "Collection" | "MutableCollection" => ("java.util.Collection", true),
        "Iterable" | "MutableIterable" => ("java.lang.Iterable", true),
        _ => return None,
    })
}

/// Whether a floating-point range `lo..hi` is empty: `!(lo <= hi)`, which a
/// NaN endpoint makes true as well as `lo > hi` — `ClosedFloatingPointRange
/// .isEmpty()`'s own definition.
fn float_range_empty(lo: f64, hi: f64) -> bool {
    !matches!(
        lo.partial_cmp(&hi),
        Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
    )
}
