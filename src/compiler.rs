//! Lower the Kotlin AST to a `fusevm::Chunk`.
//!
//! Design: kotlinrs carries no VM or JIT. Arithmetic, comparison, control flow,
//! locals, and calls lower to *native* fusevm ops (`Add`, `NumLt`, `JumpIfFalse`,
//! `GetSlot`, `Op::Call`, `PrintLn`, …) so fusevm's Cranelift JIT can trace hot
//! loops. Only the three Kotlin-specific behaviors that the universal ops can't
//! express go through the extension handler (see [`crate::host`]).
//!
//! ## Invariant
//! Every `compile_expr` leaves **exactly one** value on the stack (Unit is a
//! pushed `Undef`), and every `compile_stmt` is stack-neutral. This keeps the
//! stack balanced across `if`/`while`/`for` without a separate analysis pass.
//!
//! ## Layout of the emitted chunk
//! ```text
//! [preamble]  push main's args · Call(main) · Pop · Jump(END)
//! [bodies]    each `fun` as a sub (add_sub_entry): prologue binds params to
//!             slots, then the compiled body, then a fallthrough Unit return
//! END:        one past the last op — the VM halts here
//! ```

use crate::ast::*;
use crate::host::{
    COLL_COPY, COLL_DEFAULT_CAP, COLL_HASH, COLL_LITERAL, COLL_SORTED, KT_ARRAY, KT_ARRAY_INIT,
    KT_ARRAY_NEW, KT_AS, KT_BOX_F32, KT_BOX_I64, KT_BOX_NARROW, KT_BUILDER, KT_CHR_STRING,
    KT_CLASSOF, KT_CLASS_REF, KT_CLOSURE_CALL, KT_COLL_HOF, KT_COMPARATOR, KT_COMPARE_REG,
    KT_COMPARE_VM, KT_DBG_LINE, KT_DDIV, KT_DELEG_GET, KT_DELEG_SET, KT_DEPTH_GUARD, KT_DISPLAY,
    KT_ENUM_REG, KT_EQUALS_REG, KT_EXC_ABORT, KT_EXC_CAUSE_SET, KT_EXC_CUT, KT_EXC_DEPTH,
    KT_EXC_MATCH, KT_EXC_NEW, KT_EXC_PENDING, KT_EXC_STASH, KT_EXC_TAKE, KT_EXC_THROW,
    KT_EXC_UNSTASH, KT_EXTEND, KT_EXTREMUM_VM, KT_F32, KT_F32_ARITH, KT_F32_STR, KT_FFI_CALL,
    KT_FFI_COMPILE, KT_GENSEQ, KT_GETFIELD, KT_HASH_REG, KT_IDENTITY, KT_IDIV, KT_IMOD,
    KT_INDEX_GET_VM, KT_INDEX_SET_VM, KT_IN_VM, KT_IS, KT_ISNULL, KT_ITER_END, KT_ITER_GET,
    KT_ITER_MORE, KT_ITER_PULL, KT_ITER_SIZE, KT_ITER_SRC, KT_ITER_SRC_LAZY, KT_JOIN, KT_LATEINIT,
    KT_LAZY_GET, KT_LAZY_NEW, KT_LIST, KT_LIST_RO, KT_LIST_TAG, KT_MAKE_CLOSURE, KT_MAP_VM,
    KT_MATH, KT_METHOD_VM, KT_MODCOUNT, KT_NEW, KT_NLR_MATCH, KT_NLR_RAISE, KT_NLR_TAKE,
    KT_NOTNULL, KT_OBJEQ_VM, KT_OBJ_INIT_ENTER, KT_OBJ_INIT_EXIT, KT_OBSERVE, KT_OPER_REG,
    KT_OPER_VM, KT_PAIR, KT_PRECOND, KT_PRINT, KT_PRINTLN, KT_RANDOM, KT_RANGE, KT_RANGE_STEP,
    KT_REIFIED, KT_REIFY, KT_RESULT_HOF, KT_RUN_CATCHING, KT_SCOPE_FN, KT_SEQ_NEW, KT_SETFIELD,
    KT_SET_VM, KT_STR_ORDER, KT_SYSTEM, KT_TOSTRING_REG, KT_TO_STRING, KT_TYPE_REG, KT_UNIT,
    KT_UNSIGNED, KT_YIELD,
};
use fusevm::{Chunk, ChunkBuilder, Op, Value};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};

/// The stdlib supertypes a class may declare that contribute NOTHING to
/// dispatch: every member they declare is abstract, so the class supplies its
/// own and nothing is inherited to lose. Naming them is what lets
/// `class Op(val v: Int) : Comparable<Op>` compile, where the `compareTo` the
/// `<` operator resolves against is the class's own override either way.
///
/// `Iterator` is here because `for` drives a user iterator through its own
/// `hasNext`/`next` (see `Compiler::user_iterator_loop`). `Iterable` is here
/// because its one member is `iterator()`, and every `Iterable` EXTENSION
/// (`map`, `filter`, `toList`, …) called on such a class runs over the
/// elements its iterator yields (see `Compiler::drained_iterable`). The other
/// collection interfaces promise members (`size`, `get`, …) that are not
/// modelled, and stay unresolved.
fn is_marker_supertype(name: &str) -> bool {
    matches!(
        name,
        "Comparable"
            | "Comparator"
            | "Cloneable"
            | "Serializable"
            | "Runnable"
            | "AutoCloseable"
            | "Closeable"
            | "Iterator"
            | "MutableIterator"
            | "Iterable"
            | "MutableIterable"
            | "Sequence"
    )
}

/// Whether the marker supertype `parent` declares a member of this name and
/// arity, so an `override` of it in an implementing class overrides something.
///
/// The members are abstract in each of these interfaces, which is why
/// [`is_marker_supertype`] can accept the supertype without modelling it: there
/// is no body to inherit, only a name the class must supply.
fn marker_member(parent: &str, name: &str, arity: usize) -> bool {
    match parent {
        "Comparable" => name == "compareTo" && arity == 1,
        "Comparator" => name == "compare" && arity == 2,
        "Runnable" => name == "run" && arity == 0,
        "AutoCloseable" | "Closeable" => name == "close" && arity == 0,
        // An `Iterator` is driven by `for` through its own two members (see
        // `Compiler::user_iterator_loop`), so they are all it promises here.
        "Iterator" | "MutableIterator" => {
            matches!((name, arity), ("hasNext", 0) | ("next", 0) | ("remove", 0))
        }
        "Iterable" | "MutableIterable" | "Sequence" => name == "iterator" && arity == 0,
        _ => false,
    }
}

/// Whether `name` spells one of Kotlin's builtin types, so `name::class` is a
/// class reference rather than a read of a value called `name`.
fn is_builtin_type_name(name: &str) -> bool {
    matches!(
        name,
        "Int"
            | "Long"
            | "Short"
            | "Byte"
            | "Double"
            | "Float"
            | "Boolean"
            | "Char"
            | "String"
            | "Unit"
            | "Any"
    )
}

/// Whether `name` spells a type that compiles to a JVM PRIMITIVE, which is the
/// only static type `javaClass` answers differently for.
fn is_primitive_type_name(name: &str) -> bool {
    matches!(
        name,
        "Int" | "Long" | "Short" | "Byte" | "Double" | "Float" | "Boolean" | "Char"
    )
}

/// The type-argument name a [`REIFY_CALL`] wrapper carries, when it is a plain
/// one — which is the only shape the parser builds.
fn reify_arg_name(e: &Expr) -> Option<String> {
    match e {
        Expr::Str(parts) => match parts.as_slice() {
            [StrExpr::Text(n)] if !n.contains(',') => Some(n.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// Every type-argument name a [`REIFY_CALL`] wrapper carries: one, or the
/// comma-joined several the parser writes for `mutableMapOf<Long, Long>()`.
fn reify_arg_list(e: &Expr) -> Vec<String> {
    match e {
        Expr::Str(parts) => match parts.as_slice() {
            [StrExpr::Text(n)] => n.split(',').map(str::to_string).collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Whether `e` is a `Delegates.observable`/`vetoable` factory call — the
/// delegate shapes this frontend supplies itself, which name no class.
fn is_observable_delegate(e: &Expr) -> bool {
    match e {
        Expr::MethodCall { recv, name, .. } => {
            matches!(name.as_str(), "observable" | "vetoable" | "notNull")
                && is_delegates_object(recv)
        }
        _ => false,
    }
}

/// Whether `e` spells the `Delegates` object: bare, or fully qualified as
/// `kotlin.properties.Delegates`.
fn is_delegates_object(e: &Expr) -> bool {
    match e {
        Expr::Var(v) => v == "Delegates",
        Expr::Member { recv, name, .. } if name == "Delegates" => matches!(
            &**recv,
            Expr::Member { recv: k, name: p, .. }
                if p == "properties" && matches!(&**k, Expr::Var(v) if v == "kotlin")
        ),
        _ => false,
    }
}

/// The loop variable `yieldAll(xs)` desugars through. Not a name a Kotlin
/// program can spell, so it cannot shadow or be shadowed by one.
const YIELD_ALL_VAR: &str = "$yieldAll";

/// The intrinsic `compile_member_boxed` wraps a `Float` or `Long` argument in,
/// so the box is emitted through the ordinary call path rather than by
/// rewriting the argument list into bytecode by hand. Not a name any Kotlin
/// program can spell.
const BOX_WIDTH: &str = "__box_width";

/// The intrinsic `expand_args` wraps a lambda literal in when the parameter it is
/// bound to has a function type WITH a receiver. Its arguments are the lambda,
/// the number of parameters after the receiver, the receiver's type as a
/// [`type_code`], and its class name (empty for none). The wrapping is what lets
/// every call path — function, method, constructor, extension — bind the
/// receiver as `this` without each one knowing about it.
const RECV_LAMBDA: &str = "__recv_lambda";

/// The members whose ARGUMENT is a key or a stored element rather than a
/// number to compute with — the argument positions that erase a `Float`'s or a
/// `Long`'s width the way a collection literal's elements do.
///
/// Deliberately a short explicit list and not "every stdlib member", and the
/// asymmetry is the point: a name wrongly LEFT OFF answers as it did before —
/// `m.containsKey(2L)` missing a boxed key — while a name wrongly INCLUDED
/// hands a box to a member that reads it as a NUMBER (`pow`,
/// `coerceAtLeast`), which would read the handle instead of the value.
fn width_erasing_member(name: &str) -> bool {
    matches!(
        name,
        "contains"
            | "containsKey"
            | "containsValue"
            | "containsAll"
            | "indexOf"
            | "lastIndexOf"
            | "add"
            | "addAll"
            | "addFirst"
            | "addLast"
            | "offer"
            | "offerFirst"
            | "offerLast"
            | "push"
            | "put"
            | "putIfAbsent"
            | "equals"
            | "get"
            | "getOrDefault"
            | "getValue"
            | "getOrPut"
            | "getOrElse"
            | "set"
            | "replace"
            | "remove"
            | "format"
    )
}

/// The builders whose ARGUMENTS are the elements, so a written element type
/// (`listOf<Long>(1)`, `val xs: List<Long> = listOf(1)`) types each of them.
fn element_builder(name: &str) -> bool {
    matches!(
        name,
        "listOf"
            | "mutableListOf"
            | "arrayListOf"
            | "setOf"
            | "mutableSetOf"
            | "hashSetOf"
            | "linkedSetOf"
            | "sortedSetOf"
            | "listOfNotNull"
            | "sequenceOf"
            | "arrayOf"
    )
}

/// The collection builders and constructors whose ONE type argument is the
/// element type: the element builders and the ones that take none
/// (`emptyList<Long>()`, `ArrayDeque<Long>()`).
fn element_typed_builder(name: &str) -> bool {
    element_builder(name)
        || matches!(
            name,
            "emptyList"
                | "emptySet"
                | "emptySequence"
                | "ArrayDeque"
                | "LinkedList"
                | "ArrayList"
                | "HashSet"
                | "LinkedHashSet"
                | "TreeSet"
                | "arrayOfNulls"
        )
}

/// The `Map` builders and constructors, whose two type arguments are the key
/// and value types.
fn map_builder(name: &str) -> bool {
    matches!(
        name,
        "mapOf"
            | "mutableMapOf"
            | "hashMapOf"
            | "linkedMapOf"
            | "sortedMapOf"
            | "emptyMap"
            | "HashMap"
            | "LinkedHashMap"
            | "TreeMap"
    )
}

/// The members whose LAST argument is an element of the receiver: what a
/// `MutableList<Long>`'s `add(1)` types as a `Long` — Kotlin types an integer
/// literal by the parameter it is passed to.
fn element_param_member(name: &str) -> bool {
    matches!(
        name,
        "add"
            | "addFirst"
            | "addLast"
            | "set"
            | "contains"
            | "indexOf"
            | "lastIndexOf"
            | "remove"
            | "fill"
    )
}

/// The call an unsigned literal (`5u`, `7uL`) parses to: its bits as a `Long`
/// and the type name, lowered to a [`crate::host::KT_UNSIGNED`] box.
const UNSIGNED_LIT: &str = "__unsigned";

/// The desugar target a `rust { ... }` block lowers to (see [`crate::rust_ffi`]).
const RUST_COMPILE: &str = "__rust_compile";

/// A single name binding: its slot, coarse type, and whether it is a `var`
/// (reassignable) or a `val` (write-once).
#[derive(Clone)]
struct Binding {
    slot: u16,
    /// The static type AS WRITTEN — the annotation, or the explicit type
    /// arguments of the construction that initialized it — for the variance
    /// checks (see [`crate::variance`]). A smart cast clears it.
    written: Option<TypeExpr>,
    ty: Type,
    mutable: bool,
    /// The class/container name when `ty == Type::Obj` (e.g. `Person`, `List`),
    /// so member access on this binding can dispatch to the right method sub.
    class: Option<String>,
    /// The ELEMENT type when this binding holds a sequence — the type of what a
    /// `for` variable or a lambda parameter over it receives. `Unknown` for
    /// everything else, and for a sequence whose elements do not agree.
    ///
    /// It exists so `listOf(1, 2).map { it * it }` can know `it` is an `Int` and
    /// wrap the product at 32 bits: Kotlin's integer width is a property of the
    /// STATIC TYPE, so an untyped lambda parameter is a place the frontend gave
    /// up, not a place the information was absent.
    elem: Type,
    /// The RESULT type when this binding holds a function value declared with a
    /// function type (`val f: (Int) -> Int`). `Unknown` for everything else,
    /// including a lambda whose type was inferred rather than written down.
    ///
    /// A call through the binding has this width, and Kotlin's integer width is
    /// a property of the STATIC type: without it `f(7) / f(2)` took the IEEE
    /// division path and answered `3.5` where the reference toolchain truncates
    /// to `3`, and `f(a) + f(b)` skipped the 32-bit wrap.
    fn_ret: Type,
    /// How many parameters follow the receiver, when this binding holds a value
    /// of a function type WITH a receiver (`f: Html.(Int) -> Unit`). A call
    /// through it may then leave the receiver implicit or write it as `r.f(…)`.
    fn_recv: Option<usize>,
    /// The TYPE ARGUMENTS of this binding's class, when it holds an instance of
    /// a generic class — `val b = Box(65536)` records `[Int]`. Empty for
    /// everything else, including a generic class whose argument the frontend
    /// could not resolve.
    ///
    /// A read of a `T`-typed property through the binding answers the argument
    /// at `T`'s index, which is what gives `b.v * b.v` its 32-bit wrap.
    type_args: Vec<TypeArg>,
    /// This `var` lives in a one-element heap cell rather than directly in its
    /// slot, because a lambda in the same frame ASSIGNS to it. A closure
    /// captures by value, so the only way a write inside the lambda can be seen
    /// by the frame that declared the variable is for both to hold the same heap
    /// handle and read/write through it — which is what the JVM backend does
    /// with its `Ref.IntRef` wrappers.
    boxed: bool,
    /// This `val` was declared `by lazy`, so the slot holds an unforced cell
    /// and every read forces it (see [`crate::host::KT_LAZY_GET`]).
    lazy: bool,
    /// Declared `by <delegate>` with something other than `lazy`: the slot
    /// holds the delegate and every read is a `getValue` on it.
    delegated: bool,
    /// This slot is a `lateinit` property during its class's construction, so
    /// a read checks it for the unset marker — the `init` block that reads one
    /// before assigning it raises exactly as a read through the instance does.
    lateinit: bool,
    /// The user class the binding's ANNOTATION named, where `class` follows the
    /// initializer instead (`val a: Animal = Dog()` dispatches as the `Dog` it
    /// holds). Overload selection reads this one: Kotlin picks an overload by
    /// the static type, so `describe(a)` is `describe(Animal)`. Dropped by a
    /// smart cast, which changes what the static type is.
    declared: Option<String>,
}

/// A checkpoint of scope state, taken on block entry and restored on block exit
/// so bindings declared inside a nested block drop when the block ends. See
/// [`Scope::enter`] / [`Scope::exit`].
struct ScopeMark {
    next_slot: u16,
    undo_len: usize,
}

/// Per-function lowering scope: lexical name → binding, with nested-block
/// entry/exit so inner declarations don't leak and shadowing is restored on
/// exit. Slots are freed (reused) when a block ends; the VM's slot frame is
/// sized to the high-water mark, so reuse is safe.
/// How many visible bindings a scope must hold before a lambda's captures are
/// FILTERED to the names its body mentions instead of taken whole.
///
/// Both answers are correct — capturing a name the body never reads costs an
/// unused slot and changes nothing observable — so this trades one compile-time
/// cost against another. Capturing whole is O(scope) per lambda, which is
/// quadratic in a function holding n bindings and n lambdas. Filtering is
/// O(body) per lambda, which is not, but it walks the body twice and interns
/// every name it finds, and that is pure overhead when the scope was small
/// enough that copying it was nearly free.
///
/// Measured on generated programs at both extremes, minimum of 70 interleaved
/// runs against a baseline built from the previous commit, with an A/A control
/// under 1.4ms:
///
/// * 1600 probes accumulating bindings in ONE scope: 494ms taken whole, 81ms
///   filtered — the quadratic, and why filtering exists at all.
/// * 1600 probes each inside its own `run { … }`, so every scope stays tiny:
///   123ms taken whole, 138ms filtered — the overhead, and why it is gated.
///
/// The floor is above the scope size of ordinary hand-written Kotlin (a
/// function with more than this many simultaneously-visible locals is already
/// unusual) and far below where the quadratic is measurable, so realistic code
/// takes the cheap path and generated code takes the scalable one.
const CAPTURE_SCAN_FLOOR: usize = 32;

#[derive(Clone)]
struct Scope {
    map: HashMap<String, Binding>,
    next_slot: u16,
    /// Undo log: each `declare` records the name and the binding it displaced
    /// (`None` if the name was previously unbound). [`Scope::exit`] replays it
    /// back to a mark, restoring shadowed outer bindings.
    undo: Vec<(String, Option<Binding>)>,
}

impl Scope {
    fn new() -> Self {
        Scope {
            map: HashMap::new(),
            next_slot: 0,
            undo: Vec::new(),
        }
    }
    /// Declare (or shadow) `name`. `mutable` is `true` for `var`, `false` for
    /// `val`. Returns the assigned slot.
    fn declare(&mut self, name: &str, ty: Type, mutable: bool) -> u16 {
        self.declare_obj(name, ty, mutable, None)
    }
    /// Declare a binding that may carry a class/container name (`Type::Obj`).
    fn declare_obj(&mut self, name: &str, ty: Type, mutable: bool, class: Option<String>) -> u16 {
        self.declare_full(name, ty, mutable, class, Type::Unknown)
    }
    /// Declare a sequence-valued binding, recording its ELEMENT type so a
    /// lambda or `for` over it can type its variable (see [`Binding::elem`]).
    fn declare_elem(&mut self, name: &str, ty: Type, mutable: bool, elem: Type) -> u16 {
        self.declare_full(name, ty, mutable, None, elem)
    }
    fn declare_full(
        &mut self,
        name: &str,
        ty: Type,
        mutable: bool,
        class: Option<String>,
        elem: Type,
    ) -> u16 {
        let slot = self.next_slot;
        self.next_slot += 1;
        let prev = self.map.insert(
            name.to_string(),
            Binding {
                slot,
                ty,
                written: None,
                mutable,
                class,
                elem,
                fn_ret: Type::Unknown,
                fn_recv: None,
                type_args: Vec::new(),
                boxed: false,
                lazy: false,
                delegated: false,
                lateinit: false,
                declared: None,
            },
        );
        self.undo.push((name.to_string(), prev));
        slot
    }
    /// A fresh anonymous slot (loop end/step temporaries). Reclaimed on the next
    /// enclosing [`Scope::exit`] via the `next_slot` restore.
    fn temp(&mut self) -> u16 {
        let slot = self.next_slot;
        self.next_slot += 1;
        slot
    }
    /// Open a nested block. Pair with [`Scope::exit`].
    fn enter(&self) -> ScopeMark {
        ScopeMark {
            next_slot: self.next_slot,
            undo_len: self.undo.len(),
        }
    }
    /// Close a nested block: undo every declaration made since the matching
    /// [`Scope::enter`] (restoring any shadowed outer binding) and free the
    /// slots the block used.
    fn exit(&mut self, mark: ScopeMark) {
        while self.undo.len() > mark.undo_len {
            let (name, prev) = self.undo.pop().unwrap();
            match prev {
                Some(b) => {
                    self.map.insert(name, b);
                }
                None => {
                    self.map.remove(&name);
                }
            }
        }
        self.next_slot = mark.next_slot;
    }
    fn slot(&self, name: &str) -> Option<u16> {
        self.map.get(name).map(|b| b.slot)
    }
    fn ty(&self, name: &str) -> Type {
        self.map.get(name).map(|b| b.ty).unwrap_or(Type::Unknown)
    }
    /// Retype an existing binding until the enclosing [`Scope::exit`] — a
    /// smart cast. The slot is the same one; only what the frontend knows
    /// about its contents changes.
    fn narrow(&mut self, name: &str, ty: Type) {
        if let Some(b) = self.map.get(name).cloned() {
            let narrowed = Binding {
                ty,
                class: None,
                written: None,
                declared: None,
                ..b.clone()
            };
            self.map.insert(name.to_string(), narrowed);
            self.undo.push((name.to_string(), Some(b)));
        }
    }
    /// Apply the smart casts `cond` holding (or failing, `holds == false`)
    /// implies: the primitive retypes of [`smart_casts`], and the USER-CLASS
    /// ones of [`class_casts`], which only overload selection reads (see
    /// [`Binding::declared`]).
    fn narrow_cond(&mut self, cond: &Expr, holds: bool) {
        let casts = smart_casts(self, cond, holds);
        self.narrow_all(&casts);
        for (n, c) in class_casts(self, cond, holds) {
            self.narrow_declared(&n, c);
        }
    }
    /// Retype `name`'s STATIC class to `class` until the enclosing
    /// [`Scope::exit`] — a smart cast `x is C` to a user class.
    fn narrow_declared(&mut self, name: &str, class: String) {
        if let Some(b) = self.map.get(name).cloned() {
            let narrowed = Binding {
                declared: Some(class),
                written: None,
                ..b.clone()
            };
            self.map.insert(name.to_string(), narrowed);
            self.undo.push((name.to_string(), Some(b)));
        }
    }
    /// Apply every `(name, type)` smart cast in `casts`. See [`smart_casts`].
    fn narrow_all(&mut self, casts: &[(String, Type)]) {
        for (n, t) in casts {
            self.narrow(n, *t);
        }
    }
    /// Record the user class `name`'s annotation named — see [`Binding::declared`].
    fn set_declared(&mut self, name: &str, class: String) {
        if let Some(b) = self.map.get_mut(name) {
            b.declared = Some(class);
        }
    }
    /// The user class `name`'s annotation named, if it named one.
    fn declared_of(&self, name: &str) -> Option<String> {
        self.map.get(name).and_then(|b| b.declared.clone())
    }
    /// The class/container name bound to `name`, if any.
    fn class_of(&self, name: &str) -> Option<String> {
        self.map.get(name).and_then(|b| b.class.clone())
    }
    /// The element type recorded for a sequence-valued binding.
    fn elem_of(&self, name: &str) -> Type {
        self.map.get(name).map(|b| b.elem).unwrap_or(Type::Unknown)
    }
    /// Record the type ARGUMENTS of a generic-class binding — see
    /// [`Binding::type_args`].
    fn set_type_args(&mut self, name: &str, args: Vec<TypeArg>) {
        if let Some(b) = self.map.get_mut(name) {
            b.type_args = args;
        }
    }
    /// The type arguments recorded for `name`, empty when it holds no instance
    /// of a generic class or the arguments could not be resolved.
    /// Record the written static type of `name` — see [`Binding::written`].
    fn set_written(&mut self, name: &str, written: Option<TypeExpr>) {
        if let Some(b) = self.map.get_mut(name) {
            b.written = written;
        }
    }
    /// The written static type of `name`, when one was recorded.
    fn written_of(&self, name: &str) -> Option<TypeExpr> {
        self.map.get(name).and_then(|b| b.written.clone())
    }
    fn type_args_of(&self, name: &str) -> Vec<TypeArg> {
        self.map
            .get(name)
            .map(|b| b.type_args.clone())
            .unwrap_or_default()
    }
    /// Record the declared RESULT type of a function-typed binding — see
    /// [`Binding::fn_ret`].
    fn set_fn_recv(&mut self, name: &str, extra: usize) {
        if let Some(b) = self.map.get_mut(name) {
            b.fn_recv = Some(extra);
        }
    }
    /// How many parameters follow the receiver of the function value `name`, if
    /// it was declared with a function type that has one.
    fn fn_recv_of(&self, name: &str) -> Option<usize> {
        self.map.get(name).and_then(|b| b.fn_recv)
    }
    fn set_fn_ret(&mut self, name: &str, ret: Type) {
        if let Some(b) = self.map.get_mut(name) {
            b.fn_ret = ret;
        }
    }
    /// The declared result type of a call through `name`, `Unknown` when the
    /// binding is not a function value with a written-down type.
    fn fn_ret_of(&self, name: &str) -> Type {
        self.map
            .get(name)
            .map(|b| b.fn_ret)
            .unwrap_or(Type::Unknown)
    }
    /// Whether `name` is currently bound as a reassignable `var`.
    fn is_mutable(&self, name: &str) -> Option<bool> {
        self.map.get(name).map(|b| b.mutable)
    }
    /// The visible bindings a lambda body could reach — the subset of
    /// the enclosing scope whose names the body actually MENTIONS (see
    /// [`mentioned_names`]).
    ///
    /// This is a filter on WHICH bindings are captured, not on what a captured
    /// one means, so it changes nothing a program can observe: a name the body
    /// never spells cannot be read from it, and dropping it only removes a slot
    /// nothing addressed. What it changes is the COST. Capturing the whole
    /// visible set made every lambda O(enclosing scope) to compile and to
    /// create at run time, so a function holding n bindings and n lambdas was
    /// quadratic in both — measured at 3.90s to lower one 1600-probe generated
    /// program against 0.04s for a 100-probe one, where the linear shape
    /// predicts 0.64s.
    ///
    /// The lookup goes from the MENTIONED names into the scope rather than the
    /// other way around, so the cost is the body's size and not the scope's.
    /// Every currently-visible binding as a capture, ordered by slot.
    ///
    /// Correct for any lambda — a name the body never reads costs an unused
    /// slot and nothing else — and CHEAPER than [`Scope::visible_mentioned`]
    /// whenever the scope is small, because it copies what is there instead of
    /// walking the body to find out what is wanted. See [`CAPTURE_SCAN_FLOOR`]
    /// for which of the two a given lambda gets.
    fn visible(&self) -> Vec<Captured> {
        let mut out: Vec<Captured> = self
            .map
            .iter()
            .map(|(n, b)| Captured {
                name: n.clone(),
                slot: b.slot,
                ty: b.ty,
                class: b.class.clone(),
                elem: b.elem,
                boxed: b.boxed,
                lateinit: b.lateinit,
                fn_recv: b.fn_recv,
            })
            .collect();
        out.sort_by_key(|c| c.slot);
        out
    }
    fn visible_mentioned(&self, mentioned: &HashSet<String>) -> Vec<Captured> {
        let mut out: Vec<Captured> = mentioned
            .iter()
            .filter_map(|n| self.map.get_key_value(n.as_str()))
            .map(|(n, b)| Captured {
                name: n.clone(),
                slot: b.slot,
                ty: b.ty,
                class: b.class.clone(),
                elem: b.elem,
                boxed: b.boxed,
                lateinit: b.lateinit,
                fn_recv: b.fn_recv,
            })
            .collect();
        // By SLOT, not by name: the capture layout has to be deterministic
        // (two lowerings of one program must agree), and a hash set's order is
        // not. Slots are unique per binding, so this is a total order.
        out.sort_by_key(|c| c.slot);
        out
    }
    /// Move `name`'s binding into a heap cell (see [`Binding::boxed`]).
    fn box_binding(&mut self, name: &str) {
        if let Some(b) = self.map.get_mut(name) {
            b.boxed = true;
        }
    }
    fn is_boxed(&self, name: &str) -> bool {
        self.map.get(name).is_some_and(|b| b.boxed)
    }
    fn mark_lazy(&mut self, name: &str) {
        if let Some(b) = self.map.get_mut(name) {
            b.lazy = true;
        }
    }
    fn is_lazy(&self, name: &str) -> bool {
        self.map.get(name).is_some_and(|b| b.lazy)
    }
    fn mark_lateinit(&mut self, name: &str) {
        if let Some(b) = self.map.get_mut(name) {
            b.lateinit = true;
        }
    }
    fn is_lateinit(&self, name: &str) -> bool {
        self.map.get(name).is_some_and(|b| b.lateinit)
    }
    fn mark_delegated(&mut self, name: &str) {
        if let Some(b) = self.map.get_mut(name) {
            b.delegated = true;
        }
    }
    fn is_delegated(&self, name: &str) -> bool {
        self.map.get(name).is_some_and(|b| b.delegated)
    }
}

/// A stored property of a class (or `object`).
#[derive(Clone)]
struct PropMeta {
    name: String,
    ty: Type,
    class: Option<String>,
    mutable: bool,
    /// Declared `by lazy` — the stored value is a cell, so every read forces it
    /// (see [`crate::host::KT_LAZY_GET`]).
    lazy: bool,
    /// Declared `by <delegate>` — the field stores the DELEGATE, and the class
    /// whose `getValue`/`setValue` every access routes through.
    delegate: Option<String>,
    /// See [`crate::ast::CtorProp::type_param_of`] — the index into the OWNING
    /// class's type-parameter list this property's declared type named, so a
    /// read resolves against the receiver's type argument.
    ///
    /// Only a class's OWN properties carry it. An inherited one is dropped to
    /// `None` in the flattened record below: the index is positional against the
    /// ANCESTOR's list, and the subclass's own list need not agree with it —
    /// `class Sub(x: Int) : Box<Int>(x)` has no type parameters at all.
    ///
    /// …unless the subclass WROTE the argument, which is exactly what
    /// `: Box<Int>` does. That case is resolved when the record is flattened:
    /// the index is substituted away and the concrete type lands in `ty` /
    /// `class` / `type_args` below, so what survives here is only the
    /// still-positional case.
    type_param_of: Option<usize>,
    /// The type arguments this property's declared type WROTE — the `[Int]` of
    /// `val b: Box<Int>`. Concrete rather than positional, so unlike
    /// `type_param_of` it survives inheritance untouched. See
    /// [`crate::ast::TypeArg`].
    type_args: Vec<TypeArg>,
}

/// Static signature of a user function or class method.
#[derive(Clone)]
struct FnSig {
    ret: Type,
    ret_class: Option<String>,
    /// See [`crate::ast::FunDecl::ret_type_param_of`] — the argument index a
    /// type-variable result reads its width from.
    ret_type_param_of: Option<usize>,
    /// See [`crate::ast::FunDecl::ret_class_type_param_of`] — the index into the
    /// owning class's type-parameter list a type-variable result names, read off
    /// the RECEIVER's type argument.
    ret_class_type_param_of: Option<usize>,
    /// See [`crate::ast::FunDecl::ret_type_args`] — the arguments the return
    /// annotation wrote, which is the only source of a generic result's width
    /// when neither an argument nor the receiver carries one.
    ret_type_args: Vec<TypeArg>,
    /// The receiver type of an extension, whose members its parameter defaults
    /// may name (see [`Compiler::needs_callee_frame`]); `None` otherwise.
    owner: Option<String>,
    arity: usize,
    /// The parameters in declaration order. Names are what a named argument
    /// (`f(count = 3)`) binds against; the defaults and the `vararg` marker are
    /// what [`Compiler::expand_args`] fills an under-supplied call from.
    params: Vec<Param>,
    /// `inline fun` — see [`crate::ast::FunDecl::is_inline`].
    inline: bool,
}

impl FnSig {
    /// Whether a call with `argc` arguments can bind: no fewer than the
    /// parameters that have neither a default nor `vararg`, and no more than
    /// there are (a `vararg` takes any number).
    fn accepts(&self, argc: usize) -> bool {
        let required = self
            .params
            .iter()
            .filter(|p| p.default.is_none() && p.vararg.is_none())
            .count();
        let variadic = self.params.iter().any(|p| p.vararg.is_some());
        argc >= required && (variadic || argc <= self.arity)
    }
    fn of(f: &FunDecl) -> FnSig {
        FnSig {
            ret: f.ret,
            ret_class: f.ret_class.clone(),
            ret_type_param_of: f.ret_type_param_of,
            ret_class_type_param_of: f.ret_class_type_param_of,
            ret_type_args: f.ret_type_args.clone(),
            arity: f.params.len(),
            owner: f.recv.as_ref().map(|(r, _, _)| r.clone()),
            params: f.params.clone(),
            inline: f.is_inline,
        }
    }
}

/// A function with an EXPRESSION body and no written return type takes its type
/// from the body, and the coarse type system reads nothing out of a body. The
/// one shape that names a class by its syntax — a constructor call of a
/// declared class, `fun mk() = V(9)`, `operator fun plus(o: V) = V(x + o.x)` —
/// is written back onto the declaration, where every later lookup reads it.
/// Without it `V(1) + V(2) + V(3)` could not find `plus` on the middle result
/// and added two handles natively.
/// The class an unannotated expression-bodied function returns by construction,
/// or `None` when it is annotated or its body is anything else.
fn constructor_return(f: &FunDecl, is_class: impl Fn(&str) -> bool) -> Option<String> {
    if f.ret != Type::Unknown || f.ret_class.is_some() {
        return None;
    }
    match f.body.as_slice() {
        [Stmt {
            kind: StmtKind::Return(Some(Expr::Call { name, .. })),
            ..
        }] if is_class(name) => Some(name.clone()),
        _ => None,
    }
}

fn infer_constructor_returns(program: &Program) -> Program {
    let classes: std::collections::HashSet<String> =
        program.classes.iter().map(|c| c.name.clone()).collect();
    let annotate = |f: &mut FunDecl| {
        if let Some(c) = constructor_return(f, |n| classes.contains(n)) {
            f.ret = Type::Obj;
            f.ret_class = Some(c);
        }
    };
    let mut out = program.clone();
    out.funs.iter_mut().for_each(annotate);
    for c in &mut out.classes {
        c.methods.iter_mut().for_each(annotate);
        if let Some(comp) = c.companion.as_mut() {
            comp.methods.iter_mut().for_each(annotate);
        }
    }
    out
}

/// The name prefix the parser gives a hoisted object expression. The parse
/// sequence number follows it, and an object nested in another one's body is
/// always numbered after it.
const ANON_OBJECT: &str = "<anonymous>$";

/// The parse sequence number of a hoisted object expression.
fn anon_seq(name: &str) -> Option<usize> {
    name.strip_prefix(ANON_OBJECT)?.parse().ok()
}

/// A hoisted class's position in the sequence object expressions and local
/// classes share; `None` for a class declared at the top level or in a class.
fn hoist_seq(cd: &ClassDecl) -> Option<usize> {
    anon_seq(&cd.name).or(cd.local_seq)
}

/// One body an object expression can be constructed in: a function, a method,
/// or a class's construction-time code (property initializers, `init` blocks,
/// superclass arguments). `owner` is the class a method or initializer belongs
/// to, which is how a capture reaches an object built inside ANOTHER object.
struct CaptureCtx {
    owner: Option<String>,
    /// The names a construction in this body can pass: its parameters and
    /// locals, plus the owning class's read-only properties.
    available: HashSet<String>,
    /// The names this body assigns or increments anywhere.
    written: HashSet<String>,
    /// The object expressions constructed directly in this body.
    objects: Vec<String>,
    /// The local `fun`s this body declares: a capture of one is passed as a
    /// callable reference, since the name is not a value.
    local_funs: HashSet<String>,
}

/// The local `fun`s `body` declares, at any depth.
fn local_fun_names(body: &[Stmt]) -> HashSet<String> {
    let out = RefCell::new(HashSet::new());
    stmt_any(body, &|k| {
        if let StmtKind::LocalFun(lf) = k {
            out.borrow_mut().insert(lf.name.clone());
        }
        false
    });
    out.into_inner()
}

/// Every name `body` DECLARES — locals, loop variables, destructured names,
/// local `fun`s and their parameters, lambda parameters and `catch` names, at
/// any depth.
fn declared_names(body: &[Stmt]) -> HashSet<String> {
    let out = RefCell::new(HashSet::new());
    stmt_any(body, &|k| {
        let mut o = out.borrow_mut();
        match k {
            StmtKind::Let { name, .. } => {
                o.insert(name.clone());
            }
            StmtKind::Destructure { names, .. } => o.extend(names.iter().cloned()),
            StmtKind::For { var, .. } => {
                o.insert(var.clone());
            }
            StmtKind::ForIn { var, parts, .. } => {
                o.insert(var.clone());
                o.extend(parts.iter().cloned());
            }
            StmtKind::LocalFun(lf) => {
                o.insert(lf.name.clone());
                o.extend(lf.params.iter().map(|p| p.name.clone()));
            }
            _ => {}
        }
        false
    });
    body_any(body, &|e| {
        let mut o = out.borrow_mut();
        match e {
            Expr::Lambda { params, .. } => o.extend(params.iter().map(|(n, _)| n.clone())),
            Expr::Try(t) => o.extend(t.catches.iter().map(|c| c.name.clone())),
            _ => {}
        }
        false
    });
    out.into_inner()
}

/// Every name `body` writes: an assignment target or an `++`/`--` operand.
fn written_names(body: &[Stmt]) -> HashSet<String> {
    let out = RefCell::new(HashSet::new());
    stmt_any(body, &|k| {
        if let StmtKind::Assign { name, .. } = k {
            out.borrow_mut().insert(name.clone());
        }
        false
    });
    body_any(body, &|e| {
        if let Expr::IncDec { target, .. } = e {
            if let Expr::Var(n) = &**target {
                out.borrow_mut().insert(n.clone());
            }
        }
        false
    });
    out.into_inner()
}

/// The hoisted classes (`hoisted`: object expressions and local classes)
/// `body` constructs directly (not inside another object's members, which are
/// bodies of their own).
fn constructed_objects(body: &[Stmt], hoisted: &HashSet<String>) -> Vec<String> {
    let out = RefCell::new(Vec::new());
    body_any(body, &|e| {
        if let Expr::Call { name, .. } = e {
            if hoisted.contains(name) && !out.borrow().contains(name) {
                out.borrow_mut().push(name.clone());
            }
        }
        false
    });
    out.into_inner()
}

/// A class's construction-time code as one statement list: property
/// initializers, `init` blocks, superclass and delegate arguments.
fn class_init_body(cd: &ClassDecl) -> Vec<Stmt> {
    let wrap = |e: &Expr| Stmt::new(cd.line, StmtKind::Expr(e.clone()));
    cd.obj_props
        .iter()
        .map(|p| wrap(&p.init))
        .chain(cd.super_args.iter().map(wrap))
        .chain(cd.delegates.iter().map(|(_, e)| wrap(e)))
        .chain(cd.inits.iter().flat_map(|b| b.body.iter().cloned()))
        .collect()
}

/// Every member name a body inside `cd` reaches through implicit `this`: its
/// own and its user-declared ancestors' properties, constructor parameters and
/// methods. Kotlin resolves those BEFORE an enclosing function's locals, so
/// none of them is a capture.
fn member_names(cd: &ClassDecl, by_name: &HashMap<&str, &ClassDecl>) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut todo = vec![cd];
    let mut seen = HashSet::new();
    while let Some(c) = todo.pop() {
        if !seen.insert(c.name.clone()) {
            continue;
        }
        out.extend(c.params.iter().map(|p| p.name.clone()));
        out.extend(c.obj_props.iter().map(|p| p.name.clone()));
        out.extend(c.abstract_props.iter().map(|p| p.name.clone()));
        out.extend(c.methods.iter().map(|m| m.name.clone()));
        todo.extend(
            c.parents
                .iter()
                .filter_map(|p| by_name.get(p.as_str()).copied()),
        );
    }
    out
}

/// Let an object expression — or a LOCAL class — close over the locals of the
/// function it is written in.
///
/// The parser hoists `object : T { … }` to a top-level class, so its body
/// cannot see the enclosing frame. Kotlin's object expression captures exactly
/// like a lambda does, so this pass gives the hoisted class one hidden trailing
/// constructor property per captured local and appends the matching argument at
/// the construction site. A `var` written on either side travels as its heap
/// cell (the `CAPTURE_CELL` intrinsic) so both sides see every write, the
/// boxing a lambda gets through [`shared_captures`].
///
/// A captured name is one the object's members mention, that is not one of the
/// object's own (or inherited) members, not declared inside the object, and
/// that the construction site has in scope. An object built inside another
/// object's member forwards what it needs through the outer object's own
/// captures, so the inner sets are computed first.
///
/// A local class differs from an object expression in two ways the pass
/// accounts for: it may be constructed in several places (its own members
/// included, where a capture reads the hidden property of the same name), and
/// its constructor has parameters of its own, possibly defaulted, so the
/// captures are passed as NAMED arguments rather than appended positionally.
fn capture_object_locals(program: &mut Program) {
    let mut anon: Vec<(usize, String)> = program
        .classes
        .iter()
        .filter_map(|c| hoist_seq(c).map(|n| (n, c.name.clone())))
        .collect();
    if anon.is_empty() {
        return;
    }
    anon.sort();
    let hoisted: HashSet<String> = anon.iter().map(|(_, n)| n.clone()).collect();
    let local_classes: HashSet<String> = program
        .classes
        .iter()
        .filter(|c| c.local_seq.is_some())
        .map(|c| c.name.clone())
        .collect();

    // Where each object is constructed, and what that body can pass.
    let mut ctxs: Vec<CaptureCtx> = Vec::new();
    let fun_ctx = |f: &FunDecl, owner: Option<String>, extra: &HashSet<String>| {
        let mut available = declared_names(&f.body);
        available.extend(f.params.iter().map(|p| p.name.clone()));
        available.extend(extra.iter().cloned());
        CaptureCtx {
            owner,
            available,
            written: written_names(&f.body),
            objects: constructed_objects(&f.body, &hoisted),
            local_funs: local_fun_names(&f.body),
        }
    };
    for f in &program.funs {
        ctxs.push(fun_ctx(f, None, &HashSet::new()));
    }
    for cd in &program.classes {
        // A read-only property of the owning class reads the same through a
        // copy as through `this`; a `var` one would not, so it is left out.
        let vals: HashSet<String> = cd
            .params
            .iter()
            .filter(|p| p.kind == PropKind::Val)
            .map(|p| p.name.clone())
            .chain(
                cd.obj_props
                    .iter()
                    .filter(|p| !p.mutable && !p.lazy && !p.delegate)
                    .map(|p| p.name.clone()),
            )
            .collect();
        for m in &cd.methods {
            ctxs.push(fun_ctx(m, Some(cd.name.clone()), &vals));
        }
        let init = class_init_body(cd);
        let mut available = declared_names(&init);
        available.extend(cd.params.iter().map(|p| p.name.clone()));
        available.extend(cd.obj_props.iter().map(|p| p.name.clone()));
        ctxs.push(CaptureCtx {
            owner: Some(cd.name.clone()),
            available,
            written: written_names(&init),
            objects: constructed_objects(&init, &hoisted),
            local_funs: local_fun_names(&init),
        });
    }
    // A hoisted class and its hoisted subclasses, transitively: an `abstract`
    // local class is never constructed itself, only through a subclass's
    // super call, so a subclass's construction is where its captures come
    // from too.
    let family = |name: &str| {
        let mut out = vec![name.to_string()];
        let mut i = 0;
        while i < out.len() {
            for c in &program.classes {
                if hoisted.contains(&c.name)
                    && c.parents.first() == Some(&out[i])
                    && !out.contains(&c.name)
                {
                    out.push(c.name.clone());
                }
            }
            i += 1;
        }
        out
    };
    // The body that supplies the captures: the first one constructing the
    // class (or a subclass of it) other than the family's own members (a local
    // class building another instance of itself passes its own hidden
    // properties on).
    let site_of = |name: &str| {
        let fam = family(name);
        ctxs.iter().position(|c| {
            !c.owner.as_ref().is_some_and(|o| fam.contains(o))
                && c.objects.iter().any(|o| fam.contains(o))
        })
    };

    // Bottom-up (innermost object first): what each object needs from outside
    // itself, and what it writes, nested objects included.
    let by_name: HashMap<&str, &ClassDecl> = program
        .classes
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect();
    let mut free: HashMap<String, HashSet<String>> = HashMap::new();
    let mut writes: HashMap<String, HashSet<String>> = HashMap::new();
    for (_, name) in anon.iter().rev() {
        let cd = by_name[name.as_str()];
        let mut bodies: Vec<Stmt> = class_init_body(cd);
        for m in &cd.methods {
            bodies.extend(m.body.iter().cloned());
        }
        let mut local = declared_names(&bodies);
        for m in &cd.methods {
            local.extend(m.params.iter().map(|p| p.name.clone()));
        }
        local.extend(member_names(cd, &by_name));
        local.insert("this".into());
        local.insert("it".into());
        let mut need = referenced_names(&bodies);
        let mut wrote = written_names(&bodies);
        for (_, inner) in anon.iter().filter(|(_, n)| {
            site_of(n).is_some_and(|s| ctxs[s].owner.as_deref() == Some(name.as_str()))
        }) {
            need.extend(free.get(inner).into_iter().flatten().cloned());
            wrote.extend(writes.get(inner).into_iter().flatten().cloned());
        }
        need.retain(|n| !local.contains(n));
        free.insert(name.clone(), need);
        writes.insert(name.clone(), wrote);
    }
    // A hoisted class extending another one constructs it through its super
    // call, so it needs — and writes — everything its superclass does. A
    // chain of local subclasses closes in as many rounds as it is deep.
    loop {
        let mut changed = false;
        for (_, name) in &anon {
            let Some(parent) = by_name[name.as_str()]
                .parents
                .first()
                .filter(|p| hoisted.contains(*p))
            else {
                continue;
            };
            for map in [&mut free, &mut writes] {
                let add: Vec<String> = map[parent].difference(&map[name]).cloned().collect();
                changed |= !add.is_empty();
                map.get_mut(name).into_iter().for_each(|s| s.extend(add.iter().cloned()));
            }
        }
        if !changed {
            break;
        }
    }

    // Top-down (outermost first): what each construction site can supply.
    let mut captures: HashMap<String, Vec<ObjCapture>> = HashMap::new();
    for (_, name) in &anon {
        let Some(site) = site_of(name) else {
            continue;
        };
        let ctx = &ctxs[site];
        let mut available = ctx.available.clone();
        if let Some(outer) = ctx.owner.as_ref().and_then(|o| captures.get(o)) {
            available.extend(outer.iter().map(|c| c.name.clone()));
        }
        let mut names: Vec<&String> = free[name]
            .iter()
            .filter(|n| available.contains(*n))
            .collect();
        names.sort();
        let caps: Vec<ObjCapture> = names
            .into_iter()
            .map(|n| ObjCapture {
                name: n.clone(),
                shared: ctx.written.contains(n) || writes[name].contains(n),
                is_fun: ctx.local_funs.contains(n),
            })
            .collect();
        if !caps.is_empty() {
            captures.insert(name.clone(), caps);
        }
    }
    if captures.is_empty() {
        return;
    }

    // Declare the hidden properties, then pass them at every construction.
    for cd in &mut program.classes {
        if let Some(caps) = captures.get(&cd.name) {
            cd.params.extend(caps.iter().map(|c| CtorProp {
                name: c.name.clone(),
                ty: Type::Unknown,
                class: None,
                kind: PropKind::Val,
                default: None,
                type_param_of: None,
                type_args: Vec::new(),
            }));
            cd.has_primary = true;
            cd.captures = caps.clone();
            // A secondary constructor of a local class is called with the
            // same named captures, so it takes them as trailing parameters
            // and forwards them through its `this(…)`, the way an enum's
            // secondary takes and forwards `name` and `ordinal`.
            for sec in &mut cd.secondaries {
                sec.params.extend(caps.iter().map(|c| Param {
                    name: c.name.clone(),
                    written: None,
                    ty: Type::Unknown,
                    class: None,
                    default: None,
                    vararg: None,
                    type_args: Vec::new(),
                    type_param_of: None,
                    fn_recv: None,
                }));
                if let Some(d) = sec.deleg.as_mut().filter(|d| !d.is_super) {
                    d.args.extend(caps.iter().map(|c| Expr::Named {
                        name: c.name.clone(),
                        value: Box::new(Expr::Var(c.name.clone())),
                    }));
                }
            }
        }
    }
    // The argument one construction passes for capture `c`: the local itself,
    // or its heap cell when the `var` is shared.
    let capture_arg = |c: &ObjCapture, named: bool, line: u32| {
        let v = Expr::Var(c.name.clone());
        let v = if c.is_fun {
            Expr::FunRef {
                recv: None,
                name: c.name.clone(),
                line,
            }
        } else if c.shared {
            Expr::Call {
                name: CAPTURE_CELL.into(),
                args: vec![v],
                line,
            }
        } else {
            v
        };
        if named {
            Expr::Named {
                name: c.name.clone(),
                value: Box::new(v),
            }
        } else {
            v
        }
    };
    // A hoisted class extending a capturing one passes the superclass's
    // captures on through its super call, out of its own hidden properties.
    for cd in &mut program.classes {
        let Some(caps) = cd.parents.first().and_then(|p| captures.get(p)) else {
            continue;
        };
        cd.super_args
            .extend(caps.iter().map(|c| capture_arg(c, true, cd.line)));
    }
    let pass = |e: &mut Expr| {
        if let Expr::Call { name, args, line } = e {
            if let Some(caps) = captures.get(name.as_str()) {
                let named = local_classes.contains(name.as_str());
                args.extend(caps.iter().map(|c| capture_arg(c, named, *line)));
            }
        }
    };
    program_exprs_mut(program, &pass);
}

/// `java.math.BigInteger`'s constructors and statics, lowered onto the host
/// members that build one (see `host::big_member`): `BigInteger(text)` and
/// `BigInteger(text, radix)` become `text.#bigParse(radix)`,
/// `BigInteger.valueOf(n)` becomes `n.#bigOf()`, and the `ONE`/`ZERO`/`TWO`/
/// `TEN` constants parse their digit. The class is reached by its bare name
/// only under an `import` of it (or of `java.math.*`), under an alias when
/// imported as one, and always by its qualified spelling — unless the program
/// declares a class of that name itself.
///
/// Answers whether the program builds one at all — by these constructors or
/// by Kotlin's `toBigInteger` extensions.
fn lower_big_integer(program: &mut Program) -> bool {
    let used = std::cell::Cell::new(false);
    let mut names: Vec<String> = program
        .imports
        .iter()
        .filter_map(|i| match (i.path.as_str(), &i.alias) {
            ("java.math.BigInteger", Some(a)) => Some(a.clone()),
            ("java.math.BigInteger" | "java.math.*", None) => Some("BigInteger".to_string()),
            _ => None,
        })
        .collect();
    names.retain(|n| !program.classes.iter().any(|c| &c.name == n));
    let java_math = |e: &Expr| {
        matches!(e, Expr::Member { recv: pkg, name: math, safe: false, .. }
            if math == "math" && matches!(&**pkg, Expr::Var(j) if j == "java"))
    };
    // `BigInteger` or `java.math.BigInteger` as the receiver of a static.
    let is_class = |e: &Expr| match e {
        Expr::Var(n) => names.contains(n),
        Expr::Member {
            recv,
            name,
            safe: false,
            ..
        } => name == "BigInteger" && java_math(recv),
        _ => false,
    };
    let parse = |text: Expr, radix: Option<Expr>, line: u32| Expr::MethodCall {
        recv: Box::new(text),
        name: "#bigParse".into(),
        args: radix.into_iter().collect(),
        safe: false,
        line,
    };
    program_exprs_mut(program, &|e: &mut Expr| {
        if matches!(e, Expr::MethodCall { name, .. }
            if name == "toBigInteger" || name == "toBigIntegerOrNull")
        {
            used.set(true);
        }
        let rewritten = match e {
            Expr::Member {
                recv,
                name,
                safe: false,
                line,
            } if is_class(recv) => {
                let digit = match name.as_str() {
                    "ZERO" => "0",
                    "ONE" => "1",
                    "TWO" => "2",
                    "TEN" => "10",
                    _ => return,
                };
                parse(Expr::Str(vec![StrExpr::Text(digit.into())]), None, *line)
            }
            Expr::MethodCall {
                recv,
                name,
                args,
                safe: false,
                line,
            } if name == "valueOf" && args.len() == 1 && is_class(recv) => Expr::MethodCall {
                recv: Box::new(args[0].clone()),
                name: "#bigOf".into(),
                args: Vec::new(),
                safe: false,
                line: *line,
            },
            // `java.math.BigInteger(text…)`, written qualified.
            Expr::MethodCall {
                recv,
                name,
                args,
                safe: false,
                line,
            } if name == "BigInteger" && java_math(recv) && matches!(args.len(), 1 | 2) => {
                parse(args[0].clone(), args.get(1).cloned(), *line)
            }
            Expr::Call { name, args, line } if names.contains(name) && matches!(args.len(), 1 | 2) => {
                parse(args[0].clone(), args.get(1).cloned(), *line)
            }
            _ => return,
        };
        used.set(true);
        *e = rewritten;
    });
    used.get()
}

/// `java.util.TreeMap<K, V>()` and the other JDK collection classes spelled
/// fully qualified are the same constructors their bare names reach, so the
/// qualified spelling is rewritten to the bare call before anything — typing
/// included — looks at it.
fn unqualify_jdk_ctors(program: &mut Program) {
    program_exprs_mut(program, &|e: &mut Expr| {
        let Expr::MethodCall {
            recv,
            name,
            args,
            safe: false,
            line,
        } = e
        else {
            return;
        };
        let in_java_util = matches!(&**recv, Expr::Member { recv: pkg, name: util, safe: false, .. }
            if util == "util" && matches!(&**pkg, Expr::Var(j) if j == "java"));
        if in_java_util && is_jdk_collection_ctor(name) {
            *e = Expr::Call {
                name: std::mem::take(name),
                args: std::mem::take(args),
                line: *line,
            };
        }
    });
}

/// The `java.util.stream` operations that keep a pipeline a `Stream`.
fn is_stream_intermediate(name: &str) -> bool {
    matches!(
        name,
        "filter"
            | "map"
            | "mapToInt"
            | "mapToLong"
            | "mapToDouble"
            | "mapToObj"
            | "boxed"
            | "flatMap"
            | "sorted"
            | "distinct"
            | "limit"
            | "skip"
            | "peek"
    )
}

/// The intermediate operations that keep a pipeline `SIZED` in the JDK (21):
/// the element count passes through them unchanged — or, for `limit`/`skip`,
/// adjusted by their argument — so `count()` can answer it without running
/// them.
fn stream_keeps_size(name: &str) -> bool {
    matches!(
        name,
        "map"
            | "mapToInt"
            | "mapToLong"
            | "mapToDouble"
            | "mapToObj"
            | "boxed"
            | "sorted"
            | "peek"
            | "limit"
            | "skip"
    )
}

/// The source of a `Stream` pipeline: `coll.stream()`, `Stream.of(…)`,
/// `IntStream.range(a, b)` / `rangeClosed(a, b)`.
fn is_stream_source(e: &Expr) -> bool {
    match e {
        Expr::MethodCall { name, args, .. } if name == "stream" && args.is_empty() => true,
        Expr::MethodCall {
            recv, name, args, ..
        } => match (&**recv, name.as_str(), args.len()) {
            (Expr::Var(s), "of", _) => s == "Stream",
            (Expr::Var(s), "range" | "rangeClosed", 2) => s == "IntStream" || s == "LongStream",
            _ => false,
        },
        _ => false,
    }
}

/// The host member a `DoubleStream.sum()` lowers to (see
/// `crate::host`'s `double_stream_sum`). `#` cannot appear in a Kotlin name.
const DOUBLE_STREAM_SUM: &str = "#doubleStreamSum";

/// Whether the stream pipeline `e` is a `DoubleStream`: its nearest
/// conversion is `mapToDouble`. (`map` keeps whichever kind it is applied to.)
fn is_double_stream(e: &Expr) -> bool {
    match e {
        Expr::MethodCall { recv, name, .. } if !is_stream_source(e) => match name.as_str() {
            "mapToDouble" => true,
            "mapToInt" | "mapToLong" | "mapToObj" | "boxed" => false,
            _ => is_double_stream(recv),
        },
        _ => false,
    }
}

/// Whether `e` evaluates to a `Stream`: a source, then intermediate operations.
fn is_stream_chain(e: &Expr) -> bool {
    is_stream_source(e)
        || matches!(e, Expr::MethodCall { recv, name, .. }
            if is_stream_intermediate(name) && is_stream_chain(recv))
}

/// Whether every operation between `e` and its source keeps the pipeline
/// `SIZED` (see [`stream_keeps_size`]).
fn stream_stays_sized(e: &Expr) -> bool {
    is_stream_source(e)
        || matches!(e, Expr::MethodCall { recv, name, .. }
            if stream_keeps_size(name) && stream_stays_sized(recv))
}

/// The source of the stream pipeline `e`, which [`is_stream_chain`] accepted.
fn stream_source(e: &Expr) -> &Expr {
    match e {
        Expr::MethodCall { recv, .. } if !is_stream_source(e) => stream_source(recv),
        _ => e,
    }
}

/// Lower a `java.util.stream` pipeline onto Kotlin's `Sequence`, which
/// evaluates the same way: lazily, one element through every stage before the
/// next, with `sorted` the barrier in both. The Java spellings are renamed to
/// the sequence operations they are (`limit` → `take`, `peek` → `onEach`,
/// `anyMatch` → `any`, `reduce(identity, op)` → `fold`, the `mapTo…` and
/// `boxed` conversions → `map` and nothing), and the `Collectors` this
/// frontend models become their terminal (`toList()`, `toSet()`,
/// `joining(…)` → `joinToString(…)`).
///
/// `count()` on a pipeline that stays `SIZED` answers the source's size and
/// runs none of its stages, as the JDK (9 and later) does: `peek { print(it) }
/// .count()` prints nothing.
///
/// A program that declares its own `stream` member or extension keeps its own
/// meaning; nothing in it is rewritten.
fn lower_java_streams(program: &mut Program) {
    let user_stream = program.funs.iter().any(|f| f.name == "stream")
        || program
            .classes
            .iter()
            .any(|c| c.methods.iter().any(|m| m.name == "stream"));
    if user_stream {
        return;
    }
    program_exprs_mut(program, &|e: &mut Expr| {
        // A rewrite can expose another node to rewrite in the same position
        // (`boxed()` is replaced by its receiver), so this repeats until
        // nothing changes.
        while lower_stream_op(e) {}
    });
}

/// One step of [`lower_java_streams`] at `e`; `true` when `e` changed.
fn lower_stream_op(e: &mut Expr) -> bool {
    let source = is_stream_source(e);
    let Expr::MethodCall {
        recv,
        name,
        args,
        line,
        ..
    } = e
    else {
        return false;
    };
    let line = *line;
    let call = |name: &str, args: Vec<Expr>| Expr::Call {
        name: name.to_string(),
        args,
        line,
    };
    let method = |recv: Expr, name: &str, args: Vec<Expr>| Expr::MethodCall {
        recv: Box::new(recv),
        name: name.to_string(),
        args,
        safe: false,
        line,
    };
    // The sources.
    if source {
        *e = match name.as_str() {
            "stream" => method(
                std::mem::replace(&mut **recv, Expr::Null),
                "asSequence",
                Vec::new(),
            ),
            "of" => call("sequenceOf", std::mem::take(args)),
            _ => {
                let end = args.pop().unwrap_or(Expr::Null);
                let start = args.pop().unwrap_or(Expr::Null);
                let kind = if name == "range" {
                    RangeKind::Until
                } else {
                    RangeKind::Inclusive
                };
                let range = Expr::Range {
                    start: Box::new(start),
                    end: Box::new(end),
                    kind,
                };
                method(range, "asSequence", Vec::new())
            }
        };
        return true;
    }
    if !is_stream_chain(recv) {
        return false;
    }
    // The terminals that answer a `java.util.Optional`/`OptionalDouble`,
    // which is not modelled. The sequence member of the same name answers the
    // bare value (`max` → `3` where Java prints `Optional[3]`), so they are
    // refused at compile time rather than lowered.
    if matches!(
        (name.as_str(), args.len()),
        ("findFirst" | "findAny" | "average" | "max" | "min", 0) | ("max" | "min" | "reduce", 1)
    ) {
        *e = call(
            &format!("Stream.{name} (its java.util.Optional result is not modelled)"),
            Vec::new(),
        );
        return true;
    }
    let renamed = match (name.as_str(), args.len()) {
        ("limit", 1) => "take",
        ("skip", 1) => "drop",
        ("peek", 1) => "onEach",
        ("anyMatch", 1) => "any",
        ("allMatch", 1) => "all",
        ("noneMatch", 1) => "none",
        ("mapToInt" | "mapToLong" | "mapToDouble" | "mapToObj", 1) => "map",
        ("sorted", 1) => "sortedWith",
        ("reduce", 2) => "fold",
        // `DoubleStream.sum()` is compensated (Kahan) summation, not the
        // plain left fold `Sequence<Double>.sum()` is.
        ("sum", 0) if is_double_stream(recv) => DOUBLE_STREAM_SUM,
        ("boxed", 0) => {
            *e = std::mem::replace(&mut **recv, Expr::Null);
            return true;
        }
        ("count", 0) if stream_stays_sized(recv) => {
            // The source's own size; the stages never run. A collection's
            // `stream()` counts the collection; the other sources are lowered
            // to the sequence they are first.
            let sized = match stream_source(recv).clone() {
                Expr::MethodCall {
                    recv: coll, name, ..
                } if name == "stream" => *coll,
                mut other => {
                    lower_stream_op(&mut other);
                    other
                }
            };
            // Then each `limit(k)` caps it and each `skip(k)` lowers it, from
            // the source outward.
            let mut slices = Vec::new();
            let mut at: &Expr = recv;
            while let Expr::MethodCall {
                recv: inner,
                name,
                args,
                ..
            } = at
            {
                if is_stream_source(at) {
                    break;
                }
                if matches!(name.as_str(), "limit" | "skip") {
                    slices.push((name.clone(), args[0].clone()));
                }
                at = inner;
            }
            let mut count = method(sized, "count", Vec::new());
            for (op, k) in slices.into_iter().rev() {
                count = if op == "limit" {
                    call("minOf", vec![count, k])
                } else {
                    let rest = Expr::Binary {
                        op: BinOp::Sub,
                        l: Box::new(count),
                        r: Box::new(k),
                    };
                    call("maxOf", vec![Expr::Int(0), rest])
                };
            }
            *e = count;
            return true;
        }
        ("collect", 1) => {
            let Expr::MethodCall {
                recv: c,
                name: coll,
                args: cargs,
                ..
            } = &mut args[0]
            else {
                return false;
            };
            if !matches!(&**c, Expr::Var(v) if v == "Collectors") {
                return false;
            }
            let (terminal, targs) = match (coll.as_str(), cargs.len()) {
                ("toList", 0) => ("toList", Vec::new()),
                // `Collectors.toSet()` collects into a `HashSet`, which iterates in
                // bucket order.
                ("toSet", 0) => ("toHashSet", Vec::new()),
                // `joining()` separates with nothing, where `joinToString`'s
                // default separator is `", "`.
                ("joining", 0) => ("joinToString", vec![Expr::Str(Vec::new())]),
                ("joining", 1 | 3) => ("joinToString", std::mem::take(cargs)),
                _ => return false,
            };
            *name = terminal.to_string();
            *args = targs;
            return true;
        }
        _ => return false,
    };
    *name = renamed.to_string();
    true
}

/// Apply `f` to every expression of the program: function and method bodies,
/// class construction code, and top-level property initializers.
fn program_exprs_mut(program: &mut Program, f: &dyn Fn(&mut Expr)) {
    for fun in &mut program.funs {
        each_expr_mut(&mut fun.body, f);
    }
    for p in &mut program.props {
        expr_each_mut(&mut p.init, f);
    }
    for cd in &mut program.classes {
        for m in &mut cd.methods {
            each_expr_mut(&mut m.body, f);
        }
        for p in &mut cd.obj_props {
            expr_each_mut(&mut p.init, f);
        }
        for a in &mut cd.super_args {
            expr_each_mut(a, f);
        }
        for (_, a) in &mut cd.delegates {
            expr_each_mut(a, f);
        }
        for b in &mut cd.inits {
            each_expr_mut(&mut b.body, f);
        }
        for s in &mut cd.secondaries {
            each_expr_mut(&mut s.body, f);
        }
    }
}

/// Apply `f` to every expression in `body`, outermost first, descending into
/// nested statements, lambdas and local `fun`s — the mutable counterpart of
/// [`body_any`].
fn each_expr_mut(body: &mut [Stmt], f: &dyn Fn(&mut Expr)) {
    for s in body {
        match &mut s.kind {
            StmtKind::Empty
            | StmtKind::Return(None)
            | StmtKind::Break(_)
            | StmtKind::Continue(_) => {}
            StmtKind::Let { init, .. } | StmtKind::Destructure { init, .. } => {
                expr_each_mut(init, f)
            }
            StmtKind::Assign { value, .. } => expr_each_mut(value, f),
            StmtKind::SetMember { recv, value, .. } => {
                expr_each_mut(recv, f);
                expr_each_mut(value, f);
            }
            StmtKind::SetIndex {
                recv, index, value, ..
            } => {
                expr_each_mut(recv, f);
                expr_each_mut(index, f);
                expr_each_mut(value, f);
            }
            StmtKind::LocalFun(lf) => each_expr_mut(&mut lf.body, f),
            StmtKind::Return(Some(e)) | StmtKind::Expr(e) => expr_each_mut(e, f),
            StmtKind::While { cond, body, .. } | StmtKind::DoWhile { cond, body, .. } => {
                expr_each_mut(cond, f);
                each_expr_mut(body, f);
            }
            StmtKind::For {
                start,
                end,
                step,
                body,
                ..
            } => {
                expr_each_mut(start, f);
                expr_each_mut(end, f);
                if let Some(e) = step {
                    expr_each_mut(e, f);
                }
                each_expr_mut(body, f);
            }
            StmtKind::ForIn { iter, body, .. } => {
                expr_each_mut(iter, f);
                each_expr_mut(body, f);
            }
            StmtKind::If(ie) => if_each_mut(ie, f),
            StmtKind::When(w) => when_each_mut(w, f),
        }
    }
}

fn if_each_mut(ie: &mut IfExpr, f: &dyn Fn(&mut Expr)) {
    expr_each_mut(&mut ie.cond, f);
    each_expr_mut(&mut ie.then, f);
    if let Some(b) = &mut ie.els {
        each_expr_mut(b, f);
    }
}

fn when_each_mut(w: &mut WhenExpr, f: &dyn Fn(&mut Expr)) {
    if let Some(e) = &mut w.subject {
        expr_each_mut(e, f);
    }
    for arm in &mut w.arms {
        if let WhenGuard::Conds(conds) = &mut arm.guard {
            for c in conds {
                match c {
                    WhenCond::Expr(e) => expr_each_mut(e, f),
                    WhenCond::InRange { start, end, .. } => {
                        expr_each_mut(start, f);
                        expr_each_mut(end, f);
                    }
                    WhenCond::In { container, .. } => expr_each_mut(container, f),
                    WhenCond::Is { .. } => {}
                }
            }
        }
        each_expr_mut(&mut arm.body, f);
    }
}

/// [`each_expr_mut`] for one expression and everything inside it.
fn expr_each_mut(e: &mut Expr, f: &dyn Fn(&mut Expr)) {
    f(e);
    match e {
        Expr::Call { args, .. } => args.iter_mut().for_each(|a| expr_each_mut(a, f)),
        Expr::Invoke { target, args, .. } => {
            expr_each_mut(target, f);
            args.iter_mut().for_each(|a| expr_each_mut(a, f));
        }
        Expr::MethodCall { recv, args, .. } => {
            expr_each_mut(recv, f);
            args.iter_mut().for_each(|a| expr_each_mut(a, f));
        }
        Expr::Member { recv: x, .. }
        | Expr::Named { value: x, .. }
        | Expr::Spread(x)
        | Expr::As { value: x, .. }
        | Expr::Unary { expr: x, .. }
        | Expr::NotNull(x)
        | Expr::Is { value: x, .. }
        | Expr::IncDec { target: x, .. }
        | Expr::Throw(x) => expr_each_mut(x, f),
        Expr::Binary { l: a, r: b, .. }
        | Expr::Elvis { left: a, right: b }
        | Expr::Index {
            recv: a, index: b, ..
        }
        | Expr::Pair {
            first: a,
            second: b,
        }
        | Expr::Range {
            start: a, end: b, ..
        }
        | Expr::Step { recv: a, by: b }
        | Expr::In {
            value: a,
            container: b,
            ..
        } => {
            expr_each_mut(a, f);
            expr_each_mut(b, f);
        }
        Expr::Seq { binds, value } => {
            binds.iter_mut().for_each(|(_, b)| expr_each_mut(b, f));
            expr_each_mut(value, f);
        }
        Expr::Jump(s) => each_expr_mut(std::slice::from_mut(s.as_mut()), f),
        Expr::Lambda { body, .. } => each_expr_mut(body, f),
        Expr::FunRef { recv, .. } => {
            if let Some(r) = recv {
                expr_each_mut(r, f);
            }
        }
        Expr::If(ie) => if_each_mut(ie, f),
        Expr::When(w) => when_each_mut(w, f),
        Expr::Try(t) => {
            each_expr_mut(&mut t.body, f);
            for c in &mut t.catches {
                each_expr_mut(&mut c.body, f);
            }
            each_expr_mut(&mut t.finally_body, f);
        }
        Expr::Str(parts) => {
            for p in parts {
                if let StrExpr::Expr(x) = p {
                    expr_each_mut(x, f);
                }
            }
        }
        Expr::Int(_)
        | Expr::Long(_)
        | Expr::Float(_)
        | Expr::Float32(_)
        | Expr::Bool(_)
        | Expr::Char(_)
        | Expr::Null
        | Expr::LateinitUnset
        | Expr::Super { .. }
        | Expr::Var(_) => {}
    }
}

/// The names `body` reads or writes AS VARIABLES — a bare read, an
/// assignment target, or a call through a name (which may be a local holding a
/// function). Unlike [`mentioned_names`] it leaves out member names: `l.size`
/// does not reference a local called `size`.
fn referenced_names(body: &[Stmt]) -> HashSet<String> {
    let out = RefCell::new(HashSet::new());
    body_any(body, &|e| {
        if let Expr::Var(n) | Expr::Call { name: n, .. } = e {
            out.borrow_mut().insert(n.clone());
        }
        false
    });
    out.borrow_mut().extend(written_names(body));
    out.into_inner()
}

/// The mangled sub name an extension function's body is emitted under. `$`
/// cannot appear in a Kotlin identifier, so it can never collide with a free
/// function, a method, or another receiver's extension of the same name.
fn ext_sub_name(recv: &str, name: &str) -> String {
    format!("{recv}$ext${name}")
}

/// Compile-time metadata for a `class` / `data class` / `object` / `interface`,
/// driving constructor lowering, field access, method dispatch, and (for `data`)
/// synthesized-member routing.
#[derive(Clone)]
struct ClassMeta {
    /// See [`ClassDecl::companion_alias`].
    companion_alias: Option<String>,
    name: String,
    /// How many type parameters the class declares — the length of the type
    /// ARGUMENT vector an instantiation of it produces. See [`TypeArg`].
    type_param_count: usize,
    is_data: bool,
    is_object: bool,
    /// `enum class` — its constants are singletons on its companion, it displays
    /// as its `name` and it orders by `ordinal`.
    is_enum: bool,
    is_interface: bool,
    /// `abstract class` / `sealed class` — has a constructor its subclasses call
    /// but cannot itself be instantiated.
    is_abstract: bool,
    /// Every stored field an instance carries, base-most first: the ancestors'
    /// fields, then this class's own. Drives property lookup and `data` display.
    props: Vec<PropMeta>,
    /// This class's own stored fields only — what its constructor contributes on
    /// top of the base instance. Equal to `props` for a class with no superclass.
    /// Primary-constructor properties first, then the body ones.
    own_props: Vec<PropMeta>,
    /// How many leading entries of `own_props` came from the primary
    /// constructor. A `data class`'s `toString`/`equals`/`hashCode`/`componentN`
    /// read only those — `data class D(val a: Int) { val b = 2 }` prints
    /// `D(a=1)` — so the count travels to the runtime in the meta string.
    data_len: usize,
    /// The primary-constructor parameters in declaration order, including the
    /// ones that are *not* stored properties (`class Dog(name: String, …)`,
    /// whose `name` is forwarded to the superclass rather than kept).
    ctor_params: Vec<CtorProp>,
    /// method name → its signature; own methods first, then inherited ones.
    methods: HashMap<String, FnSig>,
    /// The method names this class *implements* itself (a non-`abstract` body),
    /// which is what `super.m()` resolves against.
    own_methods: HashSet<String>,
    /// Self first, then every user-declared ancestor (superclass and
    /// interfaces), nearest first. See [`linearize`].
    mro: Vec<String>,
    /// The direct supertypes as written.
    parents: Vec<String>,
    /// The superclass whose constructor this class's constructor calls — the
    /// first parent that is a user `class` (an `interface` has no constructor).
    base: Option<String>,
    /// The superclass constructor arguments of `: Super(a, b)`.
    super_args: Vec<Expr>,
    /// Whether a primary constructor was written. Without one, a `C()` call
    /// selects a no-argument SECONDARY rather than the implicit primary.
    has_primary: bool,
    /// The parameter counts of the secondary constructors, in declaration
    /// order. Constructor selection at a `C(args)` site is by arity first, then
    /// by argument type where more than one candidate takes that many.
    sec_arities: Vec<usize>,
    /// The secondary constructors' parameters, parallel to `sec_arities`, for
    /// binding named and defaulted arguments.
    sec_params: Vec<Vec<Param>>,
    /// The built-in JVM throwable this class ultimately extends, if any
    /// (`class MyError(m: String) : Exception(m)` → `Some("Exception")`). Such a
    /// class carries a synthetic `message` field and displays / is caught like
    /// the built-in throwables.
    throwable_base: Option<String>,
    /// `inner class`: the enclosing class whose instance the hidden first
    /// constructor property [`INNER_OUTER_FIELD`] holds. See
    /// [`ClassDecl::inner_of`].
    outer: Option<String>,
    /// The locals an object expression closes over, in hidden-constructor-
    /// property order. See [`ClassDecl::captures`].
    captures: Vec<ObjCapture>,
}

impl ClassMeta {
    fn prop(&self, name: &str) -> Option<&PropMeta> {
        self.props.iter().find(|p| p.name == name)
    }
    /// The `KT_NEW` / `KT_EXTEND` metadata string for this class's OWN fields:
    /// `"Name\x1f(d|c)\x1fdataLen\x1fwidths\x1ffield0\x1f…"`. A subclass's base
    /// fields ride on the base instance `KT_EXTEND` builds from, so they are not
    /// repeated here.
    ///
    /// `dataLen` is how many of the own fields the primary constructor
    /// contributed — the ones a `data class`'s derived members read (see
    /// [`ClassMeta::data_len`]).
    ///
    /// `widths` is one character per own property, `'l'` for a declared `Long`
    /// and `'.'` otherwise. A `data class`'s generated `hashCode` needs it: the
    /// `Long` fold differs from the `Int` one and the two types share a runtime
    /// representation, so the declared width has to travel with the class (see
    /// [`crate::host`]'s `LONG_FIELDS`).
    ///
    /// An ARRAY-typed property is `'a'`: the generated `toString` renders it
    /// with `Arrays.toString` and `hashCode` folds it with `Arrays.hashCode`,
    /// where a property of any other declared type holding the same array keeps
    /// the array's own identity `toString`/`hashCode`.
    fn meta_string(&self) -> String {
        let mut s = self.name.clone();
        s.push('\u{1f}');
        s.push(if self.is_data { 'd' } else { 'c' });
        s.push('\u{1f}');
        s.push_str(&self.data_len.to_string());
        s.push('\u{1f}');
        for p in &self.own_props {
            s.push(if p.ty == Type::Long {
                'l'
            } else if p.class.as_deref().is_some_and(is_array_class) {
                'a'
            } else {
                '.'
            });
        }
        for p in &self.own_props {
            s.push('\u{1f}');
            s.push_str(&p.name);
        }
        s
    }
    /// Whether this type can be written as a constructor call.
    fn instantiable(&self) -> bool {
        !self.is_object && !self.is_interface && !self.is_abstract
    }
}

/// Whether a declared class name is one of Kotlin's array types — the
/// properties a `data class` renders and hashes by CONTENT (see
/// [`ClassMeta::meta_string`]).
fn is_array_class(name: &str) -> bool {
    matches!(
        name,
        "Array"
            | "IntArray"
            | "LongArray"
            | "ShortArray"
            | "ByteArray"
            | "CharArray"
            | "BooleanArray"
            | "FloatArray"
            | "DoubleArray"
    )
}

/// The class an unannotated body property's initializer produces, where the
/// initializer names it syntactically: a constructor call for a declared class,
/// or one of the collection builders. `None` when the initializer is anything
/// else, which leaves the property's declared type alone.
///
/// This runs in the pre-pass that BUILDS the class table, so it cannot consult
/// [`Compiler::infer`] — that needs the very table being built. Only the two
/// forms whose class is visible in the syntax are answered; anything subtler
/// keeps the `Unknown` it had.
fn body_prop_class(p: &BodyProp, by_name: &HashMap<&str, &ClassDecl>) -> Option<String> {
    // A `by lazy`/delegated property stores a cell or a delegate, not the value.
    if p.lazy || p.delegate {
        return None;
    }
    match &p.init {
        Expr::Call { name, .. } if by_name.contains_key(name.as_str()) => Some(name.clone()),
        Expr::Call { name, .. } => match name.as_str() {
            "listOf" | "mutableListOf" | "arrayListOf" | "emptyList" => Some("List".to_string()),
            "setOf" | "mutableSetOf" | "hashSetOf" | "linkedSetOf" | "sortedSetOf" | "emptySet" => {
                Some("Set".to_string())
            }
            "mapOf" | "mutableMapOf" | "hashMapOf" | "emptyMap" => Some("Map".to_string()),
            _ => None,
        },
        // A lambda literal is a function value: `obj.f()` invokes it.
        Expr::Lambda { .. } => Some("Function".to_string()),
        _ => None,
    }
}

/// The class of a property's delegate, read off the `by <expr>` initializer.
/// Only a direct constructor call names it — anything else leaves the delegate
/// unresolvable at compile time, which is reported where the access is emitted
/// rather than here.
///
/// `Delegates.observable`/`vetoable` answer [`HOST_DELEGATE`]: a stdlib factory
/// names no user class, and the delegate it builds is the host's own
/// `ObservableProperty`, read and written through `KT_DELEG_GET`/`KT_DELEG_SET`.
fn delegate_class_of(init: &Expr) -> Option<String> {
    match init {
        Expr::Call { name, .. } => Some(name.clone()),
        _ if is_observable_delegate(init) => Some(HOST_DELEGATE.to_string()),
        _ => None,
    }
}

/// Whether `init` is a bare name that the declaring class gives a `Map` type — a
/// constructor parameter or an earlier body property declared `Map<…>` — which
/// makes `by init` the map delegate: a read is `map[propertyName]`, a write on a
/// `MutableMap` stores under it.
fn map_delegate(cd: &ClassDecl, init: &Expr) -> bool {
    let Expr::Var(n) = init else {
        return false;
    };
    let is_map = |c: &Option<String>| c.as_deref().is_some_and(is_map_class);
    cd.params.iter().any(|p| p.name == *n && is_map(&p.class))
        || cd
            .obj_props
            .iter()
            .any(|p| p.name == *n && is_map(&p.class))
}

/// The `Map` classes a delegate may be.
fn is_map_class(c: &str) -> bool {
    matches!(
        c,
        "Map" | "MutableMap" | "HashMap" | "LinkedHashMap" | "TreeMap" | "SortedMap"
    )
}

/// The pseudo-class [`delegate_class_of`] records for a delegate the host
/// supplies rather than a user class. `$` cannot start a Kotlin identifier, so
/// it never names a declared class.
const HOST_DELEGATE: &str = "$ObservableProperty";

/// The `KProperty` argument a delegated access passes: a one-field data
/// instance carrying the property's name, which is what `property.name` reads.
fn kproperty_meta() -> String {
    "KProperty\u{1f}d\u{1f}1\u{1f}.\u{1f}name".to_string()
}

/// The mangled sub name for a class method (`Person#greet`).
fn method_sub_name(class: &str, method: &str) -> String {
    format!("{class}#{method}")
}

/// The mangled sub name for a class constructor (`Person#$init`). `$` cannot
/// appear in a Kotlin identifier, so the name can never collide with a method.
fn ctor_sub_name(class: &str) -> String {
    format!("{class}#$init")
}

/// The entry that runs a chained-scheme class's constructors over an instance
/// that already exists — see `Compiler::compile_ctor_chained`.
fn ctor_into_sub_name(class: &str) -> String {
    format!("{class}#$into")
}

/// The subroutine that builds a lazily initialized `object` on first use.
fn object_init_sub_name(class: &str) -> String {
    format!("{class}#$clinit")
}

/// The built-in throwables that declare the `(message, cause)` and `(cause)`
/// constructors — read off `javap -public` on the JDK; `ArithmeticException`,
/// `NullPointerException`, `NumberFormatException`, `ClassCastException` and the
/// index faults declare only `()` and `(message)`.
fn takes_cause(name: &str) -> bool {
    matches!(
        name,
        "Throwable"
            | "Exception"
            | "Error"
            | "RuntimeException"
            | "IllegalArgumentException"
            | "IllegalStateException"
            | "UnsupportedOperationException"
            | "ConcurrentModificationException"
            | "NoSuchElementException"
    )
}

/// The mangled sub name for a class's Nth secondary constructor
/// (`Person#$ctor0`), numbered in declaration order.
fn sec_ctor_sub_name(class: &str, idx: usize) -> String {
    format!("{class}#$ctor{idx}")
}

/// The chained scheme's into form of a secondary constructor
/// (`Person#$ctor0$into`) — see `Compiler::compile_secondary_ctor`.
fn sec_ctor_into_sub_name(class: &str, idx: usize) -> String {
    format!("{class}#$ctor{idx}$into")
}

/// The constructor a secondary constructor that says `: super(args)` chains
/// through — `Person#$init$super0` / `Person#$into$super0`, numbered like the
/// secondary itself. Kotlin only allows that clause in a class with NO primary
/// constructor, where the secondary takes the primary's place: its own
/// parameters are what the superclass arguments are written in terms of, so it
/// gets a constructor of the primary's shape with those parameters and those
/// arguments, built by the same lowering (see [`CtorShape`]).
fn sec_super_init_sub_name(class: &str, idx: usize) -> String {
    format!("{class}#$init$super{idx}")
}

fn sec_super_into_sub_name(class: &str, idx: usize) -> String {
    format!("{class}#$into$super{idx}")
}

/// The arguments of a secondary constructor's `: super(args)` clause, when it
/// has one WITH arguments. An empty `: super()` chains through the implicit
/// primary constructor exactly as an absent clause does, so it is not one.
fn super_delegation(sec: &SecondaryCtor) -> Option<&[Expr]> {
    sec.deleg
        .as_ref()
        .filter(|d| d.is_super && !d.args.is_empty())
        .map(|d| d.args.as_slice())
}

/// What a class-constructor subroutine is built FROM: the sub names it is
/// published under and the parameters and superclass arguments it binds.
///
/// The primary constructor's shape is the class's own (`Class#$init`, its
/// `ctor_params`, its `: Super(args)`). A secondary that delegates with
/// `: super(args)` supplies a second shape over the same class — its own
/// parameters and its own argument list — so that one lowering serves both
/// and the property initializers and `init` blocks run once either way.
struct CtorShape {
    init_name: String,
    /// Chained scheme only: the entry that runs the constructors over an
    /// already-allocated instance (see `Compiler::compile_ctor_chained`).
    into_name: String,
    params: Vec<CtorProp>,
    super_args: Vec<Expr>,
}

impl CtorShape {
    /// The primary constructor's shape.
    fn primary(meta: &ClassMeta) -> Self {
        CtorShape {
            init_name: ctor_sub_name(&meta.name),
            into_name: ctor_into_sub_name(&meta.name),
            params: meta.ctor_params.clone(),
            super_args: meta.super_args.clone(),
        }
    }

    /// The shape of the `idx`th secondary's `: super(args)` chain: the
    /// secondary's parameters, none of them a stored property, and the
    /// arguments it wrote.
    fn secondary_super(class: &str, idx: usize, sec: &SecondaryCtor, args: &[Expr]) -> Self {
        let params = sec
            .params
            .iter()
            .map(|p| CtorProp {
                name: p.name.clone(),
                ty: p.ty,
                class: p.class.clone(),
                kind: PropKind::None,
                // The secondary's own frame has already filled every default
                // and forwards complete values.
                default: None,
                type_param_of: p.type_param_of,
                type_args: p.type_args.clone(),
            })
            .collect();
        CtorShape {
            init_name: sec_super_init_sub_name(class, idx),
            into_name: sec_super_into_sub_name(class, idx),
            params,
            super_args: args.to_vec(),
        }
    }

    /// The class metadata with this shape's parameters and superclass
    /// arguments in place of the primary's, which is all the two constructor
    /// lowerings read.
    fn meta(&self, mut meta: ClassMeta) -> ClassMeta {
        meta.ctor_params = self.params.clone();
        meta.super_args = self.super_args.clone();
        meta
    }
}

/// The synthetic field a class extending a built-in throwable stores its
/// `Exception(message)` argument in, so `e.message` and the `Class: message`
/// display form both work.
const MESSAGE_FIELD: &str = "message";

/// The binding [`Compiler::compile_safe_member`] parks a `?.` receiver in so the
/// not-null path can re-enter the ordinary member lowering with a slot standing
/// in for the receiver. The `$` cannot appear in a lexed identifier, so this can
/// never shadow a name the program itself declares.
const SAFE_RECV: &str = "$safe";

/// Depth-first supertype order for `name`: the type itself, then each direct
/// parent's own order, keeping the first occurrence of a repeat. This is the
/// order an override resolves in — the class before what it inherits from, and
/// an earlier-listed supertype before a later one, which is how Kotlin resolves
/// an unqualified `super` call when only one supertype implements the member.
///
/// The depth cap makes a cyclic `: A`/`: B` hierarchy terminate rather than
/// recurse forever; the cycle is reported separately.
fn linearize(name: &str, parents: &HashMap<String, Vec<String>>) -> Vec<String> {
    fn go(name: &str, parents: &HashMap<String, Vec<String>>, out: &mut Vec<String>, depth: u32) {
        if depth > 64 || out.iter().any(|x| x == name) {
            return;
        }
        out.push(name.to_string());
        if let Some(ps) = parents.get(name) {
            for p in ps {
                go(p, parents, out, depth + 1);
            }
        }
    }
    let mut out = Vec::new();
    go(name, parents, &mut out, 0);
    out
}

pub struct Compiler {
    b: ChunkBuilder,
    /// `(first op, line)` of every statement lowered, patched into the
    /// chunk's line table once it is built (see the end of `compile_catchable`).
    stmt_lines: Vec<(usize, u32)>,
    /// Declared variance and written member signatures of every generic
    /// class, for the use-site variance checks (see [`crate::variance`]).
    variance: crate::variance::VarianceTable,
    /// name → signature for user functions, filled before lowering.
    fun_sig: HashMap<String, FnSig>,
    /// A top-level function name declared more than once → the mangled names
    /// its overloads were renamed to, in declaration order (see
    /// [`mangle_overloads`]). Each lives in `fun_sig` under its mangled name;
    /// a call selects one with [`Compiler::select_overload`].
    overloads: HashMap<String, Vec<String>>,
    /// The method names some class declares more than once — each declaration
    /// renamed by its parameter types (see [`mangle_member_overloads`]), and a
    /// call picking one by its arguments ([`Compiler::select_member_overload`]).
    member_overloads: HashSet<String>,
    /// The `sealed` classes and interfaces — whose `when` must be exhaustive.
    sealed: HashSet<String>,
    /// Each `enum class`'s constants, in declaration order.
    enum_constants: HashMap<String, Vec<String>>,
    /// The function names that can reach themselves through calls by name —
    /// the ones whose entry carries the `KT_DEPTH_GUARD` test (see
    /// [`recursive_names`]).
    recursive: HashSet<String>,
    /// `(receiver type name, function name)` → signature, for the extension
    /// functions the program declares (`fun Int.dbl()`). Keyed on the receiver
    /// because the same name may be extended onto several types.
    extensions: HashMap<(String, String), FnSig>,
    /// class/object name → metadata, filled before lowering.
    classes: HashMap<String, ClassMeta>,
    /// An alternate spelling of a NESTED class's name → the hoisted name it
    /// stands for: `"Sd.Circ"` and (when unambiguous) `"Circ"` both → `"Sd$Circ"`.
    /// Empty for a program that nests nothing. Built by [`class_aliases`]; every
    /// name that reaches [`Compiler::classes`] goes through
    /// [`Compiler::class_meta`] or [`Compiler::canon_class`] so both spellings
    /// land on one entry.
    class_alias: HashMap<String, String>,
    /// Top-level `val`/`var` properties by name. They live in chunk globals, so
    /// every function sees them; a local of the same name shadows one, which is
    /// why the slot lookup always runs first.
    globals: HashMap<String, PropMeta>,
    /// The top-level properties declared `lateinit`: every read of one checks
    /// its global for the unset marker, and `::name.isInitialized` asks it.
    lateinit_globals: HashSet<String>,
    /// method name → the `(runtime class tag, owning type)` pairs a call on that
    /// name may land in. Backs virtual dispatch; see [`build_method_index`].
    method_index: HashMap<String, Vec<(String, String)>>,
    /// The class whose method is currently being lowered (enables implicit
    /// `this` for member/method access). `None` at top level and in free funcs.
    cur_class: Option<String>,
    /// Set by a construction of an `inner class` that already carries the
    /// enclosing instance as its first argument; read and cleared by the very
    /// next [`Compiler::compile_call`]. See there.
    outer_supplied: bool,
    /// The static type, class and element type each object-expression capture
    /// had at its construction site, keyed `(object, name)`. The hidden
    /// constructor property itself is untyped, so this is what types the
    /// captured name inside the object's constructor and members — which are
    /// compiled after the site for exactly that reason.
    capture_types: HashMap<(String, String), (Type, Option<String>, Type)>,
    /// The `object` whose property initializers are being lowered right now.
    ///
    /// [`Compiler::build_object`] evaluates every initializer into a local slot
    /// and only publishes the singleton to its global once they are all done, so
    /// while it runs the global still holds nothing. A later initializer naming
    /// an earlier property through the QUALIFIED form — `val entries =
    /// listOf(Dir.NORTH)` inside `Dir`'s own companion, which is legal Kotlin and
    /// what the `enum` lowering emits — would therefore read an unset global and
    /// fail at runtime. Recording the object being built lets that read resolve
    /// to the slot instead, which is what the unqualified `NORTH` already does.
    building_object: Option<String>,
    /// The `object`s built on FIRST USE rather than at program start: the ones
    /// whose initializers have an effect a program can see (an `init` block, or
    /// a property initialized by a call). Kotlin initializes every object
    /// lazily; an object of constants cannot tell, so it keeps the cheap form.
    lazy_objects: HashSet<String>,
    /// Each class's body-property initializers by property name, so the zero a
    /// field holds before its initializer runs can take the initializer's type.
    prop_inits: HashMap<String, HashMap<String, Expr>>,
    /// Set by the static `String.format(fmt, …)` spelling for the one member
    /// call it forwards to; see the `Locale?` overload rule in `compile_member`.
    static_format: bool,
    /// When true, emit a per-statement `Op::Extended(KT_DBG_LINE, 0)` marker
    /// (carrying the statement's source line) before each statement, so the
    /// `--dap` debugger can stop at breakpoints and step. Off for normal runs —
    /// they carry zero extra ops.
    debug: bool,
    /// True when the program contains a `rust { ... }` FFI block (a
    /// `__rust_compile` call). Only then does an unresolved call name lower to a
    /// runtime FFI dispatch instead of a compile error — so non-FFI programs keep
    /// their exact "unresolved reference" compile-time diagnostic.
    has_ffi: bool,
    /// Stack of enclosing loops, innermost last. Each records the (labeled) loop
    /// so `break`/`continue` can backpatch their jumps to the loop's exit /
    /// next-iteration point. See [`LoopCtx`].
    loops: Vec<LoopCtx>,
    /// Lambda bodies discovered while lowering, awaiting emission as subroutine
    /// regions after all functions/methods (a queue because emitting one lambda
    /// may enqueue further nested lambdas). See [`Compiler::compile_lambda`].
    pending_lambdas: Vec<PendingLambda>,
    /// The function or lambda body being lowered, innermost last, for the JVM
    /// name each lambda literal inside it gets (see [`LambdaCtx`]).
    lambda_ctx: Vec<LambdaCtx>,
    /// Monotonic id for synthetic lambda sub names (`$lambda$0`, `$lambda$1`, …).
    lambdas_seen: u32,
    /// Local `fun`s discovered while lowering, awaiting emission as ordinary
    /// subroutines once the enclosing body is finished (emitting one mid-body
    /// would splice it into the caller's instruction stream).
    pending_local_funs: Vec<PendingLocalFun>,
    /// Visible local-`fun` name → the unique sub its body was emitted under.
    /// Saved and restored around each `fun` body, so a local name is visible for
    /// the rest of its enclosing function and never leaks past it.
    local_funs: HashMap<String, String>,
    /// The signatures of those same local `fun`s. Kept apart from `fun_sig` so a
    /// local declaration cannot leak into another function's name resolution;
    /// it shadows a top-level function of the same name while in scope.
    local_sigs: HashMap<String, FnSig>,
    /// The enclosing-frame bindings each of those local `fun`s closes over, in
    /// the order the call site pushes them. Saved and restored alongside
    /// `local_funs`, and consulted TRANSITIVELY: a local `fun` that calls
    /// another inherits the callee's captures, since it is the one that has to
    /// supply them.
    local_caps: HashMap<String, Vec<LocalCap>>,
    /// Monotonic id for the mangled local-`fun` sub names.
    local_funs_seen: u32,
    /// The names a lambda somewhere in the CURRENT frame's body assigns to. A
    /// `var` declared in this frame under one of them is stored boxed, so the
    /// lambda's write is visible to the frame (see [`Binding::boxed`]).
    /// Recomputed on entry to each `fun`/lambda body.
    boxed_vars: HashSet<String>,
    /// Parameter types for the NEXT lambda literal to be lowered, published by
    /// the call site that is about to consume it (see
    /// [`Compiler::compile_coll_hof`]) and taken by [`Compiler::compile_lambda`].
    ///
    /// Kotlin infers a lambda parameter's type from the callee, and the width of
    /// an integer is part of that type. Without this the frontend saw only
    /// `it` — an operand of no known type — and had to keep every result 64 bits
    /// wide in case it was a `Long`, which silently skipped the `Int` wrap that
    /// `listOf(2000000000).map { it + it }` needs.
    /// Each entry is `(type, element type)`: the parameter's own type, and —
    /// when it is itself a sequence (a `windowed` group, a nested list) — the
    /// type of ITS elements, so a second lambda one level down is typed too.
    lambda_hint: Option<Vec<(Type, Type)>>,
    /// The RECEIVER type for the next lambda literal, published by a
    /// receiver-scope call site (`x.run { … }`, `x.apply { … }`,
    /// `with(x) { … }`). It makes the block's first parameter `this` instead of
    /// `it`, which is the only difference between the two families of scope
    /// function — and what lets the block name the receiver's members with no
    /// qualifier.
    lambda_recv: Option<(Type, Option<String>)>,
    /// Set with `lambda_recv` when the function type the lambda is passed as
    /// also takes ONE more parameter, which a lambda that names none reads as
    /// `it`.
    lambda_recv_it: bool,
    /// The BODY of a lambda literal passed where the expected function type
    /// has NO parameters (`runCatching { … }`, `getOrPut(k) { … }`), which
    /// therefore declares no implicit `it` — a bare `it` in it is the
    /// enclosing lambda's. Identified by the body slice's address, which is
    /// the literal's own and unique while it is being lowered.
    zero_arity_body: Option<*const Stmt>,
    /// How the JVM back end compiles a lambda literal, by its body's address,
    /// where that is not the default (see [`LambdaFrame`]).
    lambda_frame: HashMap<usize, LambdaFrame>,
    /// The receiver expression of the member call that is the FALLBACK half of
    /// an extension's runtime receiver check (see [`Compiler::compile_member`]),
    /// which must not pick the same extension again. Identified by address.
    skip_ext_recv: Option<*const Expr>,
    /// Set while compiling the stdlib half of a runtime overload test (see
    /// [`Compiler::compile_member`]), whose member name is the unmangled one.
    skip_overload: bool,
    /// The `kotlin.math` names the program's imports brought into scope, as
    /// *visible spelling* → *runtime name*. Kotlin does NOT auto-import
    /// `kotlin.math`, so `abs`/`sqrt`/`PI` are compile errors without an import,
    /// a single-name import brings in only that name, and `as` renames it — all
    /// three are reproduced by resolving through this table.
    /// (`java.lang.Math` is auto-imported, so `Math.abs` never needs an entry.)
    math_scope: HashMap<String, String>,
    /// Set by `import kotlin.math.*`, which puts every math name in scope.
    math_star: bool,
    /// Whether `import kotlin.random.Random` (or `kotlin.random.*`) put the
    /// bare name `Random` in scope. Like `kotlin.math`, `kotlin.random` is not
    /// auto-imported, so without it only the qualified spelling resolves.
    random_imported: bool,
    /// Whether `java.util.Random` is in scope by an `import` (the class
    /// itself, or `java.util.*`).
    jrandom_imported: bool,
    /// Whether `java.util.PriorityQueue` is in scope by an `import` (the
    /// class itself, or `java.util.*`), which is what makes a bare
    /// `PriorityQueue(…)` resolve.
    pq_imported: bool,
    /// Whether the program builds a `java.math.BigInteger` anywhere (see
    /// `lower_big_integer`), which makes an operator over untyped operands a
    /// run-time choice.
    uses_big: bool,
    /// `import kotlin.properties.Delegates` (or `.*`): `kotlin.properties` is not
    /// a default import, so the bare `Delegates` needs one.
    delegates_imported: bool,
    /// True when the program contains a `try`/`throw` anywhere. Only then are the
    /// per-statement unwind checks (and the suppressible print builtins) emitted,
    /// so an exception-free program keeps byte-identical bytecode — and its
    /// speed. See the “Exception unwinding” section in [`crate::host`].
    has_try: bool,
    /// The declared return type of the function whose body is being lowered, so
    /// a `return` knows whether it is handing a value to a position that keeps
    /// the static type. `fun g(): Any = 1.0f / 3.0f` is the case that needs it:
    /// the value leaves as an `Any` and only a box can carry its width past the
    /// frame. `None` outside a function body.
    cur_ret: Option<Type>,
    /// The function a non-local `return` written in the body being lowered
    /// leaves — its sub name and declared return type. Set by a function body
    /// and inherited by every lambda written inside it, however deeply nested.
    nlr_target: Option<(String, Type)>,
    /// The sub name of the function being lowered when its body holds a
    /// non-local `return` (in some lambda), so its own frame boundary claims
    /// one aimed at it. `None` in a lambda body, which never claims one.
    nlr_catch: Option<String>,
    /// The `when`s (by address) that sit in the TAIL of the lambda body being
    /// lowered — its last statement, and recursively the tails of that
    /// statement's `if`/`try`/`when` branches. A lambda's last statement is
    /// its result, but `kotlinc` does not hold a non-exhaustive `when` there
    /// to the exhaustiveness rule: it is a statement and the lambda answers
    /// `Unit`. Everywhere else a `when` whose value is used must be exhaustive.
    tail_whens: Vec<usize>,
    /// The `reified` type-parameter names of the function whose body is being
    /// lowered. A `T::class`, `x is T` or `x as T` naming one of these reads
    /// the type the CALL bound rather than a constant. Empty everywhere else.
    cur_reified: Vec<String>,
    /// Where a pending exception unwinds to from the statement being compiled —
    /// innermost last. Empty means “leave this frame”.
    unwind: Vec<UnwindFrame>,
    /// The enclosing `try`s that own a `finally`, innermost last. A `return`
    /// inside one cannot jump straight out — the finalizer has to run first — so
    /// it parks its value here and jumps to that `try`'s return path instead.
    /// Cleared on entry to a `fun`/lambda body: a `return` belongs to its own
    /// frame.
    finally_returns: Vec<FinallyReturn>,
    finally_exits: Vec<FinallyExit>,
}

/// One enclosing `try`-with-`finally`'s return path: the slot a pending return
/// value waits in, and the jumps from each `return` statement inside it.
struct FinallyReturn {
    slot: u16,
    jumps: Vec<usize>,
}

/// The parked `break`/`continue` jumps of a `try` that owns a `finally`, for
/// exits whose target loop lies OUTSIDE that `try` — leaving it has to run the
/// finalizer first. An exit to a loop *inside* the `try` crosses nothing and is
/// never parked here.
struct FinallyExit {
    /// `self.loops.len()` when the `try` was entered. A target loop at a lower
    /// index is outside the `try`, which is exactly the crossing test.
    loops_at_entry: usize,
    /// `(jump site, is_break, label)` — the label decides which loop the exit
    /// resumes at once the finalizer has run.
    jumps: Vec<(usize, bool, Option<String>)>,
}

/// Where the unwind check emitted after a statement jumps when an exception is
/// in flight. The variants compose: a `throw` inside a loop inside a `fun`
/// inside a `try` breaks the loop, returns from the frame, then lands in the
/// `catch` dispatch.
#[derive(Clone, Copy, PartialEq)]
enum UnwindKind {
    /// Into the enclosing `try`'s `catch` dispatch (or, from a handler body,
    /// past the handlers into its `finally`).
    Try,
    /// Out of the enclosing loop; the check after the loop statement continues
    /// the walk outward.
    Loop,
    /// Out of the enclosing `fun`/method/lambda frame, returning a placeholder;
    /// the caller's own check resumes the walk there.
    Frame,
}

/// One entry of [`Compiler::unwind`]: the target kind plus the forward jumps
/// awaiting patching to it. `Frame` needs no jump list (it returns inline), but
/// carrying one uniformly keeps the push/pop protocol simple.
struct UnwindFrame {
    kind: UnwindKind,
    jumps: Vec<usize>,
}

/// Build the visible-name → runtime-name table for the `kotlin.math` imports.
fn math_scope(imports: &[ImportDecl]) -> (HashMap<String, String>, bool) {
    let mut scope = HashMap::new();
    let mut star = false;
    for imp in imports.iter().filter(|i| i.package() == "kotlin.math") {
        let name = imp.tail();
        if name == "*" {
            star = true;
        } else if is_math_fn(name) || is_math_const(name) || is_math_ext(name) {
            let visible = imp.alias.clone().unwrap_or_else(|| name.to_string());
            scope.insert(visible, name.to_string());
        }
    }
    (scope, star)
}

/// A local `fun` queued for emission, with the name environment its body must
/// see. Both tables are snapshots taken at the declaration: the body has to
/// resolve ITS OWN name (that is what makes a local `fun` able to recurse where
/// a closure cannot) and every local `fun` declared before it, and nothing that
/// the enclosing function declared afterwards.
struct PendingLocalFun {
    decl: FunDecl,
    local_funs: HashMap<String, String>,
    local_sigs: HashMap<String, FnSig>,
    /// The enclosing-frame bindings this body names, bound as trailing
    /// parameters. See [`LocalCap`].
    caps: Vec<LocalCap>,
    local_caps: HashMap<String, Vec<LocalCap>>,
    /// The user class whose members were in implicit scope at the declaration.
    /// A local `fun` inside a method captures `this`, so it can reach fields the
    /// same way the method does — but only if it also inherits the class context
    /// that lowers a bare field name to a read through `this`.
    class_ctx: Option<String>,
}

/// A lambda body queued for emission as a subroutine. `params` already has the
/// implicit `it` injected when the literal had no explicit parameters. `captures`
/// are the enclosing-frame bindings the lambda closes over (its upvalues), in the
/// same order the make-closure site pushed their values and the body's prologue
/// pops them into slots. `class` carries the enclosing class context so a lambda
/// defined inside a method can still reach `this`/fields.
/// Where a lambda literal sits, for the name `kotlinc` gives its class:
/// `main$lambda$1` for the second literal in `main`, `main$lambda$3$0` for
/// the first one inside that. Every literal counts, inlined or not.
struct LambdaCtx {
    /// The owning class's JVM name, empty for the file facade.
    class: String,
    /// The JVM method name of the function or lambda.
    method: String,
    /// The body's own token (`fn:<sub>` / `lam:<id>`) — what a literal inside
    /// it records as its parent.
    token: String,
    /// Literals seen in this body so far.
    next: usize,
}

/// The stack-trace frame a lambda literal runs in on the JVM, where the
/// default — a frame of its own unless the body it was written in runs it,
/// which is an inlined stdlib call — is not the answer.
#[derive(Clone)]
enum LambdaFrame {
    /// A value — a `val` initializer — called later: always its own
    /// `method$lambda$N` frame, even when invoked from the body it sits in.
    Own,
    /// Passed straight to a user `inline fun`: copied into the caller, with
    /// no frame of its own.
    Inlined,
    /// An unannotated `val name = { … throw … }`: its type is `() -> Nothing`,
    /// which `kotlinc` compiles to a class `Outer$method$name$1` rather than
    /// an `invokedynamic` lambda. It runs as that class's `invoke`, under the
    /// generic bridge `invoke`, so it has two frames, and it takes no
    /// `$lambda$N` index.
    Class(String),
}

struct PendingLambda {
    name_idx: u16,
    /// `(class, JVM method, own id)` — this lambda's own [`LambdaCtx`].
    jvm: Option<(String, String, u32)>,
    /// `(name, type, element type)` per parameter — the element type is what a
    /// lambda nested one level deeper types ITS parameter from.
    params: Vec<(String, Type, Type)>,
    captures: Vec<Captured>,
    body: Vec<Stmt>,
    class: Option<String>,
    /// The class/container name of a receiver-scope block's `this`, when the
    /// frontend could name it. Distinct from `class`, which is the *user* class
    /// whose members are in implicit scope: a `String` receiver names no user
    /// class but still binds `this`.
    recv_class: Option<String>,
    /// The local-`fun` environment visible at the literal, snapshotted for the
    /// same reason a queued local `fun` snapshots one: the body is emitted long
    /// after the frame that declared those names finished lowering.
    local_funs: HashMap<String, String>,
    local_sigs: HashMap<String, FnSig>,
    /// The capture lists of those local `fun`s, so a call to one from inside
    /// this lambda pushes the same bindings an outer call would.
    local_caps: HashMap<String, Vec<LocalCap>>,
    /// The function a non-local `return` in this body leaves (see
    /// [`Compiler::nlr_target`]), snapshotted because the body is emitted
    /// after that function's lowering finished.
    nlr_target: Option<(String, Type)>,
    /// The literal's catch tag (see [`LABELED_RETURN`]): the frame claims a
    /// `return@label` a nested lambda aims at it.
    catch_tag: Option<String>,
    /// The `reified` type-parameter names in scope at the literal. A lambda
    /// inside a `reified` body sees them — Kotlin inlines the lambda into that
    /// body, so `xs.firstOrNull { it is T }` is a test against the CALL's type
    /// argument — and the body is emitted long after that function's own
    /// lowering finished, so they are snapshotted here too.
    reified: Vec<String>,
}

/// One captured binding as a lambda sees it. `slot` is the ENCLOSING frame's,
/// read at closure-creation time; the lambda body re-declares the name in its
/// own frame. `boxed` travels because a captured heap cell must still be
/// read/written through, not treated as the value itself.
#[derive(Clone)]
struct Captured {
    name: String,
    slot: u16,
    ty: Type,
    class: Option<String>,
    elem: Type,
    boxed: bool,
    /// The binding is a `lateinit` one, so a read through the capture checks
    /// it for the unset marker the same way the declaring frame does.
    lateinit: bool,
    /// The binding is a function value with a receiver (see [`Binding::fn_recv`]).
    fn_recv: Option<usize>,
}

/// One enclosing-frame binding a local `fun` closes over, passed as a
/// SYNTHESIZED TRAILING PARAMETER rather than as a closure upvalue.
///
/// A local `fun` is emitted as an ordinary subroutine so that it can call
/// itself (a closure captures by value at creation, so a self-reference would
/// read an uninitialized slot). Appending its free variables to its parameter
/// list keeps that property — inside the body a capture is an ordinary
/// parameter at a known slot, so the recursive call passes it on exactly as the
/// outer call did — while giving the body the enclosing locals it names.
///
/// No slot travels here, unlike [`Captured`]: the call site resolves each
/// capture BY NAME in whatever scope the call is written in, which is what
/// makes a call from inside another local `fun` (whose captures are its own
/// parameters) push the same binding the outer call pushed.
#[derive(Clone)]
struct LocalCap {
    /// The name as the source spells it.
    name: String,
    ty: Type,
    class: Option<String>,
    elem: Type,
    boxed: bool,
    /// See [`Captured::lateinit`].
    lateinit: bool,
    /// See [`Captured::fn_recv`].
    fn_recv: Option<usize>,
}

/// The scope key a captured `name` is bound under inside a local `fun` whose
/// own parameters shadow it.
///
/// `$` is not legal in a Kotlin identifier, so this key can only ever be
/// reached through a synthesized capture — which is the point. In
/// `fun a(k: Int) { b() }` where `b` captures an OUTER `k`, `a` receives that
/// outer `k` under this key, so the push for `b` finds the enclosing binding
/// while `a`'s own body still reads its parameter for a bare `k`.
fn cap_key(name: &str) -> String {
    format!("{name}$cap")
}

/// Push `cap`'s current value, resolving it by name in `sc`.
///
/// The shadow key wins when it is bound, for the reason [`cap_key`] gives.
fn cap_slot(sc: &Scope, cap: &LocalCap) -> Option<u16> {
    sc.slot(&cap_key(&cap.name)).or_else(|| sc.slot(&cap.name))
}

/// Backpatch bookkeeping for one enclosing loop. `break`/`continue` emit a
/// `Jump(0)` and stash its op index here; the loop patches them once its exit
/// and continue targets are known.
struct LoopCtx {
    label: Option<String>,
    /// Op indices of `break` jumps — patched to the loop's exit.
    breaks: Vec<usize>,
    /// Op indices of `continue` jumps — patched to the loop's next-iteration
    /// point (the `while` condition, or the `for` increment).
    continues: Vec<usize>,
}

/// The `kotlin.Any` members every class already inherits. They are `open`
/// there, and overriding one needs no *user* supertype to declare it — so the
/// "overrides nothing" check below must let them through.
const ANY_MEMBERS: &[&str] = &["toString", "equals", "hashCode"];

/// Where a virtual call may land, and whether the receiver's class is known.
///
/// `static_recv` is what decides if the runtime class-tag test may be skipped
/// for a single candidate: with a KNOWN receiver class every instance reaching
/// the site runs the same body, while with an unknown one the receiver may not
/// be a candidate at all and the test is load-bearing.
#[derive(Clone, Copy)]
struct Targets<'a> {
    cands: &'a [(String, String)],
    static_recv: bool,
}

impl<'a> Targets<'a> {
    /// The receiver's static class picked these candidates.
    fn statik(cands: &'a [(String, String)]) -> Self {
        Self {
            cands,
            static_recv: true,
        }
    }

    /// The receiver's class is unknown; these are every class declaring the name.
    fn dynamic(cands: &'a [(String, String)]) -> Self {
        Self {
            cands,
            static_recv: false,
        }
    }
}

/// Enforce Kotlin's inheritance modifiers on `cd`.
///
/// Four rules, each rejecting a program `kotlinc` also rejects:
///
/// * a class may only extend a `class` marked `open` / `abstract` / `sealed`
///   (an `interface` is always implementable, and a built-in throwable parent
///   has no declaration here to check);
/// * `override` must have something to override;
/// * a member that *does* redeclare a supertype's must say `override`;
/// * and what it overrides must be overridable — `open`, `abstract`, or itself
///   an `override` (which Kotlin leaves open unless marked `final`). Every
///   member of an `interface` is implicitly open.
///
/// A member is matched by name **and** arity, because a same-named member at a
/// different arity is an overload, not an override.
fn check_modifiers(
    cd: &ClassDecl,
    mro: &[String],
    by_name: &HashMap<&str, &ClassDecl>,
) -> Result<(), String> {
    // Overloads are renamed by signature before this runs (see
    // `mangle_member_overloads`), so a name seen twice here is two declarations
    // with the SAME parameters — Kotlin's conflicting overloads.
    let mut seen: HashSet<&str> = HashSet::new();
    for m in &cd.methods {
        if !seen.insert(m.name.as_str()) {
            return Err(format!(
                "class {}: conflicting overloads: method {} is declared twice with the same \
                 parameters (line {})",
                cd.name,
                unmangled(&m.name),
                m.line
            ));
        }
    }
    for p in &cd.parents {
        if let Some(d) = by_name.get(p.as_str()) {
            if !d.is_interface && !(d.is_open || d.is_abstract || d.is_sealed) {
                return Err(format!(
                    "class {}: {p} is final, so it cannot be inherited from (line {})",
                    cd.name, cd.line
                ));
            }
        }
    }
    // Where each inherited member is declared, nearest supertype first.
    let inherited = |name: &str, arity: usize| -> Option<(&ClassDecl, &FunDecl)> {
        mro[1..]
            .iter()
            .filter_map(|a| by_name.get(a.as_str()))
            .find_map(|d| {
                d.methods
                    .iter()
                    .find(|m| m.name == name && m.params.len() == arity)
                    .map(|m| (*d, m))
            })
    };
    // A supertype's DECLARED property (`val name: String` in an interface,
    // `abstract val` in a class) is overridable too, and an implementor may
    // satisfy it either with a stored `override val` or with a getter — which
    // lowers to a zero-argument method. So a zero-argument `override` also
    // counts as overriding a declared property of that name.
    //
    // A STORED property of an open supertype is overridable the same way:
    // `open val kind = "vehicle"` in the base, `override val kind: String
    // get() = "car"` in the subclass. Reads through the base then dispatch
    // virtually (see the stored-property read in `compile_member`).
    let inherited_prop = |name: &str, arity: usize| -> bool {
        arity == 0
            && mro[1..]
                .iter()
                .filter_map(|a| by_name.get(a.as_str()))
                .any(|d| {
                    d.abstract_props.iter().any(|p| p.name == name)
                        || d.obj_props.iter().any(|p| p.name == name)
                        || d.params
                            .iter()
                            .any(|p| p.name == name && p.kind != PropKind::None)
                })
    };
    check_inherited_conflicts(cd, by_name)?;
    for m in &cd.methods {
        let found = inherited(&m.name, m.params.len());
        match (m.is_override, found) {
            (true, None)
                if !ANY_MEMBERS.contains(&m.name.as_str())
                    && !inherited_prop(&m.name, m.params.len())
                    && !cd
                        .parents
                        .iter()
                        .any(|p| marker_member(p, &m.name, m.params.len()))
                    // A stdlib collection interface implemented `by` a delegate
                    // declares members this frontend does not list; an override of
                    // one is taken on trust, as the forwarding is.
                    && !cd.parents.iter().any(|p| crate::parser::is_collection_iface(p)) =>
            {
                return Err(format!(
                    "class {}: `{}` overrides nothing (line {})",
                    cd.name, m.name, m.line
                ));
            }
            (false, Some((owner, _))) if !m.is_abstract => {
                return Err(format!(
                    "class {}: `{}` hides a member of supertype {} and needs an `override` \
                     modifier (line {})",
                    cd.name, m.name, owner.name, m.line
                ));
            }
            (true, Some((owner, base))) => {
                let overridable = owner.is_interface
                    || base.is_abstract
                    || base.is_open
                    || (base.is_override && !base.is_final);
                if !overridable {
                    return Err(format!(
                        "class {}: `{}` in {} is final and cannot be overridden (line {})",
                        cd.name, m.name, owner.name, m.line
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The first of `later` that `body` reads before it is initialized: a bare
/// name or `this.name`. A lambda's body runs later, so it is not looked into.
fn first_uninit_read(body: &[Stmt], later: &[&str]) -> Option<String> {
    let mut body = body.to_vec();
    each_expr_mut(&mut body, &|x| {
        if matches!(x, Expr::Lambda { .. }) {
            *x = Expr::Null;
        }
    });
    // A local of the same name declared in the body shadows the property.
    let shadowed = |n: &str| {
        stmt_any(
            &body,
            &|k| matches!(k, StmtKind::Let { name, .. } if name == n),
        )
    };
    let found = std::cell::RefCell::new(None);
    body_any(&body, &|x| {
        let name = match x {
            Expr::Var(n) => n,
            Expr::Member { recv, name, .. } if matches!(&**recv, Expr::Var(t) if t == "this") => {
                name
            }
            _ => return false,
        };
        let hit = later.contains(&name.as_str()) && !shadowed(name);
        if hit {
            *found.borrow_mut() = Some(name.clone());
        }
        hit
    });
    found.into_inner()
}

/// Kotlin initializes properties (and runs `init` blocks) in declaration
/// order, and refuses an initializer that reads one declared below it:
/// `variable 'b' must be initialized.` A constructor parameter of the same
/// name is what such a read means, so `params` are never "later".
fn check_props_init_order(
    props: &[BodyProp],
    params: &[&str],
    inits: &[InitBlock],
) -> Result<(), String> {
    let later = |from: usize| -> Vec<&str> {
        props[from..]
            .iter()
            .filter(|p| !p.deferred && !params.contains(&p.name.as_str()))
            .map(|p| p.name.as_str())
            .collect()
    };
    let refuse = |n: String| Err(format!("variable '{n}' must be initialized."));
    for k in 0..=props.len() {
        for b in inits.iter().filter(|b| b.after_props == k) {
            if let Some(n) = first_uninit_read(&b.body, &later(k)) {
                return refuse(n);
            }
        }
        let Some(p) = props.get(k) else { break };
        if p.lazy || p.delegate || p.deferred {
            continue;
        }
        let stmt = [Stmt::new(0, StmtKind::Expr(p.init.clone()))];
        if let Some(n) = first_uninit_read(&stmt, &later(k)) {
            return refuse(n);
        }
    }
    Ok(())
}

/// [`check_props_init_order`] for a class body.
fn check_init_order(cd: &ClassDecl) -> Result<(), String> {
    let params: Vec<&str> = cd.params.iter().map(|p| p.name.as_str()).collect();
    check_props_init_order(&cd.obj_props, &params, &cd.inits)
}

/// The declarations of member `name`/`arity` that supertype `d` hands down:
/// its own, or else those its supertypes hand down to it. A diamond yields one
/// declaration twice, which the caller folds by owner.
fn handed_down<'a>(
    d: &'a ClassDecl,
    name: &str,
    arity: usize,
    by_name: &HashMap<&str, &'a ClassDecl>,
    out: &mut Vec<(&'a ClassDecl, &'a FunDecl)>,
) {
    if let Some(m) = d
        .methods
        .iter()
        .find(|m| m.name == name && m.params.len() == arity)
    {
        out.push((d, m));
        return;
    }
    for p in &d.parents {
        if let Some(pd) = by_name.get(p.as_str()) {
            handed_down(pd, name, arity, by_name, out);
        }
    }
}

/// A class or interface that inherits two DIFFERENT declarations of one member,
/// at least one of them with a body, and declares none of its own, must
/// override it: Kotlin will not pick between them. `kotlinc` words it by what
/// is inherited — `multiple implementations` when a superclass supplies one,
/// `multiple interface methods` otherwise.
fn check_inherited_conflicts(
    cd: &ClassDecl,
    by_name: &HashMap<&str, &ClassDecl>,
) -> Result<(), String> {
    if cd.parents.len() < 2 {
        return Ok(());
    }
    let mut members: Vec<(&str, usize)> = Vec::new();
    for p in &cd.parents {
        let Some(pd) = by_name.get(p.as_str()) else {
            continue;
        };
        let mut stack = vec![*pd];
        while let Some(d) = stack.pop() {
            for m in &d.methods {
                if !members.contains(&(m.name.as_str(), m.params.len())) {
                    members.push((m.name.as_str(), m.params.len()));
                }
            }
            stack.extend(d.parents.iter().filter_map(|q| by_name.get(q.as_str())));
        }
    }
    for (name, arity) in members {
        if cd
            .methods
            .iter()
            .any(|m| m.name == name && m.params.len() == arity)
        {
            continue;
        }
        let mut found = Vec::new();
        for p in &cd.parents {
            if let Some(pd) = by_name.get(p.as_str()) {
                handed_down(pd, name, arity, by_name, &mut found);
            }
        }
        let mut owners: Vec<&str> = found.iter().map(|(d, _)| d.name.as_str()).collect();
        owners.sort_unstable();
        owners.dedup();
        if owners.len() < 2 || found.iter().all(|(_, m)| m.is_abstract) {
            continue;
        }
        let what = if found.iter().any(|(d, m)| !d.is_interface && !m.is_abstract) {
            "implementations"
        } else {
            "interface methods"
        };
        let kind = if cd.is_interface {
            "interface"
        } else {
            "class"
        };
        return Err(format!(
            "{kind} '{}' must override '{}' because it inherits multiple {what} for it. (line {})",
            cd.name,
            unmangled(name),
            cd.line
        ));
    }
    Ok(())
}

/// Whether `data class` `cd` generates its own `m` rather than inheriting the
/// one supertype `owner` declares. Kotlin derives `toString`/`equals`/
/// `hashCode` for a data class unless the class body declares the member
/// itself or the supertype's is `final` — an inherited `override` is not
/// enough, so `data class Cat(…) : Animal(…)` prints `Cat(name=…)` even when
/// `Animal` overrides `toString`.
fn data_regenerates(cd: &ClassDecl, owner: &ClassDecl, m: &FunDecl) -> bool {
    cd.is_data
        && owner.name != cd.name
        && !m.is_final
        && match m.name.as_str() {
            "toString" | "hashCode" => m.params.is_empty(),
            "equals" => m.params.len() == 1,
            _ => false,
        }
}

/// The properties `d` gives STORAGE: its `val`/`var` constructor parameters and
/// its body properties. A property with a custom getter is not among them — it
/// lowers to a zero-argument method.
fn stored_prop_names(d: &ClassDecl) -> impl Iterator<Item = &str> {
    d.params
        .iter()
        .filter(|p| p.kind != PropKind::None)
        .map(|p| p.name.as_str())
        .chain(d.obj_props.iter().map(|p| p.name.as_str()))
}

/// Index every declared `class`/`object`/`interface`: its linearized ancestry,
/// its flattened field record, and the method set an instance responds to.
fn build_class_meta(program: &Program) -> Result<HashMap<String, ClassMeta>, String> {
    let mut by_name: HashMap<&str, &ClassDecl> = HashMap::new();
    for cd in &program.classes {
        if by_name.insert(cd.name.as_str(), cd).is_some() {
            return Err(format!("conflicting declarations for class {}", cd.name));
        }
    }
    // Only USER supertypes take part in the linearization; a built-in throwable
    // parent (`: Exception(msg)`) has no declaration to inherit fields or method
    // bodies from and is tracked separately as `throwable_base`.
    let parent_map: HashMap<String, Vec<String>> = program
        .classes
        .iter()
        .map(|cd| {
            let ps = cd
                .parents
                .iter()
                .filter(|p| by_name.contains_key(p.as_str()))
                .cloned()
                .collect();
            (cd.name.clone(), ps)
        })
        .collect();

    let mut classes: HashMap<String, ClassMeta> = HashMap::new();
    for cd in &program.classes {
        let mro = linearize(&cd.name, &parent_map);
        // A supertype that is neither declared nor a built-in throwable would
        // silently vanish from dispatch, so it is rejected up front.
        for p in &cd.parents {
            if !by_name.contains_key(p.as_str())
                && crate::host::throwable_fqn(p).is_none()
                && !is_marker_supertype(p)
                && !(crate::parser::is_collection_iface(p)
                    && cd
                        .obj_props
                        .iter()
                        .any(|bp| bp.name == crate::parser::delegate_field(p)))
            {
                return Err(format!("unresolved supertype {p} of class {}", cd.name));
            }
        }
        if cd.parents.iter().any(|p| p == &cd.name) || mro[1..].iter().any(|a| a == &cd.name) {
            return Err(format!("class {} is its own supertype", cd.name));
        }
        check_modifiers(cd, &mro, &by_name)?;
        check_init_order(cd)?;

        // A `by <delegate>` whose class cannot be named at compile time has no
        // `getValue` to call. Rejected here rather than left to become a plain
        // stored field, which would silently print the DELEGATE where the
        // property's value belongs.
        //
        // `kotlin.properties.Delegates.observable` / `vetoable` name no class but
        // are supplied by the frontend itself ([`HOST_DELEGATE`]), and the access
        // lowering below handles them on a class property as it does on a local
        // and a top-level one.
        for p in cd.obj_props.iter().filter(|p| p.delegate) {
            if !delegate_class_of(&p.init)
                .is_some_and(|c| c == HOST_DELEGATE || by_name.contains_key(c.as_str()))
                && !map_delegate(cd, &p.init)
            {
                return Err(format!(
                    "class {}: property {} delegates to a value whose class is not a \
                     user class declaring `operator fun getValue`; only that form of \
                     `by` is supported (besides `by lazy`)",
                    cd.name, p.name
                ));
            }
        }

        let own_field = |p: &CtorProp| PropMeta {
            name: p.name.clone(),
            ty: p.ty,
            class: p.class.clone(),
            mutable: p.kind == PropKind::Var,
            lazy: false,
            delegate: None,
            type_param_of: p.type_param_of,
            type_args: p.type_args.clone(),
        };
        // The superclass whose constructor this one chains to (interfaces have
        // none), and the built-in throwable the ancestry ultimately reaches.
        let base = cd
            .parents
            .iter()
            .find(|p| by_name.get(p.as_str()).is_some_and(|d| !d.is_interface))
            .cloned();
        let throwable_base = mro
            .iter()
            .filter_map(|a| by_name.get(a.as_str()))
            .flat_map(|d| d.parents.iter())
            .find(|p| crate::host::throwable_fqn(p).is_some())
            .cloned();

        let mut own_props: Vec<PropMeta> = Vec::new();
        // A throwable subclass stores its `Exception(message)` argument in a
        // synthetic leading field, which is what `e.message` reads and what the
        // `Class: message` display form prints.
        if throwable_base.is_some()
            && cd
                .parents
                .iter()
                .any(|p| Some(p) == throwable_base.as_ref())
        {
            own_props.push(PropMeta {
                name: MESSAGE_FIELD.to_string(),
                ty: Type::NullableString,
                class: None,
                mutable: false,
                lazy: false,
                delegate: None,
                // A throwable's `message` is a `String?`, never a type variable.
                type_param_of: None,
                type_args: Vec::new(),
            });
        }
        own_props.extend(
            cd.params
                .iter()
                .filter(|p| p.kind != PropKind::None)
                .map(own_field),
        );
        // Everything up to here comes from the primary constructor, which is
        // exactly what a `data class`'s derived members read (see `data_len`).
        // A local `data class`'s captures are trailing constructor properties
        // the source never wrote, so they stay out of that count.
        let data_len = own_props.len() - cd.captures.len();
        own_props.extend(cd.obj_props.iter().map(|p| {
            PropMeta {
                name: p.name.clone(),
                ty: match (p.ty, body_prop_class(p, &by_name)) {
                    // An unannotated body property holding a heap object types as
                    // one. Without this its type stays `Unknown`, and a comparison
                    // of two of them (`O.a == O.b`) would miss the object-equality
                    // path and compare the raw handles with the native op.
                    (Type::Unknown, Some(_)) => Type::Obj,
                    // An unannotated `val n = 7` is an `Int`: the literal says so.
                    (Type::Unknown, None) => literal_type(&p.init),
                    (t, _) => t,
                },
                class: p.class.clone().or_else(|| body_prop_class(p, &by_name)),
                // A `val` an `init` block assigns is stored like any other.
                mutable: p.mutable || p.deferred,
                lazy: p.lazy,
                // The delegate's class, taken from the initializer — `by Upper()`
                // names `Upper`, whose `getValue`/`setValue` the accesses call.
                delegate: p
                    .delegate
                    .then(|| delegate_class_of(&p.init))
                    .flatten()
                    .or_else(|| {
                        (p.delegate && map_delegate(cd, &p.init)).then(|| HOST_DELEGATE.to_string())
                    }),
                // A BODY property does not FIX a type argument — it is not a
                // constructor parameter — but it does READ the one the construction
                // site fixed, exactly as a `T`-returning method does off its
                // receiver. `class Box<T>(v: T) { val w: T = v }` therefore answers
                // `Int` for `Box(65536).w`.
                type_param_of: p.type_param_of,
                type_args: p.type_args.clone(),
            }
        }));

        // The type argument this class WROTE for a DIRECT supertype's `k`th type
        // parameter: `class Sub : Box<Int>()` answers `Int` for `("Box", 0)`.
        //
        // Only a direct parent is substituted. A grandparent's variable is
        // positional against the parent's list, and carrying it further would
        // mean composing substitutions through an intermediate class that may
        // pass its OWN variable up (`class B<U> : A<U>()`) — a type expression
        // the coarse system cannot represent. Every unsubstituted position stays
        // as it was, which narrows nothing.
        let written_arg = |anc: &str, k: usize| -> Option<TypeArg> {
            let at = cd.parents.iter().position(|p| p == anc)?;
            let arg = cd.parent_args.get(at)?.get(k)?;
            (!arg.is_unknown()).then(|| arg.clone())
        };
        // The same field seen from a SUBCLASS. A type-variable index is
        // positional against the ANCESTOR's list, which the subclass's own need
        // not share, so it is dropped — unless the subclass wrote the argument
        // in its supertype list, in which case the variable resolves to it and
        // the field is concrete from here down.
        let inherited = |anc: &str, p: &PropMeta| -> PropMeta {
            match p.type_param_of.and_then(|k| written_arg(anc, k)) {
                Some(arg) => PropMeta {
                    ty: arg.ty,
                    class: arg.class,
                    type_param_of: None,
                    type_args: arg.args,
                    ..p.clone()
                },
                None => PropMeta {
                    type_param_of: None,
                    ..p.clone()
                },
            }
        };

        // The full field record, base-most first — the order `KT_EXTEND` builds
        // an instance in, so property lookup and `data` display agree with it.
        let mut props: Vec<PropMeta> = Vec::new();
        for anc in mro.iter().skip(1).rev() {
            let Some(d) = by_name.get(anc.as_str()) else {
                continue;
            };
            for p in d.params.iter().filter(|p| p.kind != PropKind::None) {
                if !props.iter().any(|x| x.name == p.name) {
                    props.push(inherited(anc, &own_field(p)));
                }
            }
            // An ancestor's body properties are stored fields too, and sit after
            // its constructor ones — the same order its own constructor built
            // them in, which is what keeps the flat record aligned with the
            // instance.
            for p in &d.obj_props {
                if !props.iter().any(|x| x.name == p.name) {
                    props.push(inherited(
                        anc,
                        &PropMeta {
                            name: p.name.clone(),
                            ty: p.ty,
                            class: p.class.clone(),
                            mutable: p.mutable,
                            lazy: p.lazy,
                            delegate: p
                                .delegate
                                .then(|| delegate_class_of(&p.init))
                                .flatten()
                                .or_else(|| {
                                    (p.delegate && map_delegate(d, &p.init))
                                        .then(|| HOST_DELEGATE.to_string())
                                }),
                            type_param_of: p.type_param_of,
                            type_args: p.type_args.clone(),
                        },
                    ));
                }
            }
        }
        for p in &own_props {
            if !props.iter().any(|x| x.name == p.name) {
                props.push(p.clone());
            }
        }
        // A property this type only DECLARES (`val name: String` in an
        // interface, `abstract val` in a class). It reserves the name so a
        // receiver of this type resolves the read — and so an inherited default
        // method's body can name it — while owning no field: the read lands on
        // the storage the implementor's own `override val` contributed, which is
        // already in the record above for a class that has one.
        //
        // Appended LAST, and never into `own_props`, so it cannot shift the
        // field layout `KT_NEW`/`KT_EXTEND` build an instance in.
        for p in &cd.abstract_props {
            if !props.iter().any(|x| x.name == p.name) {
                props.push(PropMeta {
                    name: p.name.clone(),
                    ty: p.ty,
                    class: p.class.clone(),
                    mutable: p.kind == PropKind::Var,
                    lazy: false,
                    delegate: None,
                    type_param_of: None,
                    type_args: p.type_args.clone(),
                });
            }
        }
        // Kotlin's `data` members are derived from the primary constructor
        // alone. The flat field record keeps the inherited fields too (property
        // lookup needs them), so the *instance* records where this class's own
        // fields begin and the derived members read only from there — see
        // `HeapObj::Instance::data_from`.

        // Methods, own first: the class's own declaration shadows an inherited
        // one, and an earlier-listed supertype shadows a later one.
        //
        // A STORED property shadows a supertype's getter of the same name the
        // way a method would: `override val name = "sq"` over an interface's
        // `val name get() = "shape"` leaves the instance with storage and no
        // getter to call. And a `data class` regenerates the `Any` members a
        // supertype overrode without closing (see [`data_regenerates`]).
        let mut methods: HashMap<String, FnSig> = HashMap::new();
        let mut stored: HashSet<&str> = HashSet::new();
        for anc in &mro {
            let Some(d) = by_name.get(anc.as_str()) else {
                continue;
            };
            stored.extend(stored_prop_names(d));
            for m in &d.methods {
                if m.params.is_empty() && stored.contains(m.name.as_str()) {
                    continue;
                }
                if data_regenerates(cd, d, m) {
                    continue;
                }
                // An override restates no defaults — it inherits the nearest
                // overridden declaration's — so the entry already recorded for
                // this name (the subclass's own) takes any it lacks from here.
                match methods.entry(m.name.clone()) {
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(FnSig::of(m));
                    }
                    std::collections::hash_map::Entry::Occupied(mut o) => {
                        let sig = o.get_mut();
                        if sig.arity == m.params.len() {
                            for (mine, inherited) in sig.params.iter_mut().zip(&m.params) {
                                if mine.default.is_none() && mine.vararg.is_none() {
                                    mine.default = inherited.default.clone();
                                }
                            }
                        }
                    }
                }
            }
        }
        let own_methods = cd
            .methods
            .iter()
            .filter(|m| !m.is_abstract)
            .map(|m| m.name.clone())
            .collect();

        classes.insert(
            cd.name.clone(),
            ClassMeta {
                name: cd.name.clone(),
                type_param_count: cd.type_params.len(),
                is_data: cd.is_data,
                is_object: cd.is_object,
                is_enum: cd.is_enum,
                is_interface: cd.is_interface,
                is_abstract: cd.is_abstract || cd.is_sealed,
                props,
                own_props,
                data_len,
                ctor_params: cd.params.clone(),
                methods,
                own_methods,
                mro,
                parents: cd.parents.clone(),
                base,
                super_args: cd.super_args.clone(),
                has_primary: cd.has_primary,
                companion_alias: cd.companion_alias.clone(),
                sec_arities: cd.secondaries.iter().map(|s| s.params.len()).collect(),
                sec_params: cd.secondaries.iter().map(|s| s.params.clone()).collect(),
                throwable_base,
                outer: cd.inner_of.clone(),
                captures: cd.captures.clone(),
            },
        );
    }
    Ok(classes)
}

/// The runtime dispatch table: for every method name, the concrete class tags
/// that respond to it paired with the type owning the implementation. A call on
/// a receiver whose static class is a supertype tests the tag at runtime and
/// lands in the right `Owner#method` sub — virtual dispatch, without a vtable
/// the VM has no notion of.
fn build_method_index(
    program: &Program,
    classes: &HashMap<String, ClassMeta>,
) -> HashMap<String, Vec<(String, String)>> {
    let by_name: HashMap<&str, &ClassDecl> = program
        .classes
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect();
    let mut index: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for (tag, meta) in classes {
        // Only a type that can exist at runtime is a dispatch tag: an interface
        // or an abstract class is never a receiver's own class.
        if meta.is_interface || meta.is_abstract {
            continue;
        }
        let Some(own) = by_name.get(tag.as_str()) else {
            continue;
        };
        let mut seen: HashSet<&str> = HashSet::new();
        // A stored property reserves its name against a supertype's getter, and
        // a data class against the `Any` members it regenerates, exactly as in
        // `build_class_meta`.
        let mut stored: HashSet<&str> = HashSet::new();
        for owner in &meta.mro {
            let Some(d) = by_name.get(owner.as_str()) else {
                continue;
            };
            stored.extend(stored_prop_names(d));
            for m in &d.methods {
                if m.params.is_empty() && stored.contains(m.name.as_str()) {
                    continue;
                }
                if data_regenerates(own, d, m) {
                    continue;
                }
                // An `abstract` declaration reserves the name so a later
                // supertype's stale implementation cannot shadow the override
                // that a nearer type supplied.
                if seen.insert(&m.name) && !m.is_abstract {
                    index
                        .entry(m.name.clone())
                        .or_default()
                        .push((tag.clone(), owner.clone()));
                }
            }
        }
    }
    // A stable order keeps the emitted dispatch chain reproducible.
    for v in index.values_mut() {
        v.sort();
    }
    index
}

/// Compile a program to a runnable chunk. Requires a `fun main`.
/// Rename every member of a top-level OVERLOAD SET — a function name declared
/// more than once, with no receiver — to `name$ov<k>`, `k` its declaration
/// index, and answer each original name's mangled set. Every later table
/// (`fun_sig`, the emitted subs) then holds each overload under its own name,
/// and a call picks one by its arguments ([`Compiler::select_overload`]).
/// `main` is never mangled: it is the entry point, found by that name.
fn mangle_overloads(program: &mut Program) -> HashMap<String, Vec<String>> {
    let mut count: HashMap<String, usize> = HashMap::new();
    for f in &program.funs {
        if f.recv.is_none() && f.name != "main" {
            *count.entry(f.name.clone()).or_default() += 1;
        }
    }
    let mut sets: HashMap<String, Vec<String>> = HashMap::new();
    for f in program.funs.iter_mut() {
        if f.recv.is_none() && count.get(&f.name).is_some_and(|n| *n > 1) {
            let set = sets.entry(f.name.clone()).or_default();
            let mangled = format!("{}$ov{}", f.name, set.len());
            set.push(mangled.clone());
            f.name = mangled;
        }
    }
    sets
}

/// The arity of the declaration the host calls BY NAME on a user object
/// (`toString()`, `equals(other)`, an iterator's `next()`, …), for a member it
/// calls; `None` for every other name. In an overload set of one of these, the
/// declaration the host calls keeps its plain name.
fn host_called_arity(name: &str) -> Option<usize> {
    Some(match name {
        "toString" | "hashCode" | "iterator" | "hasNext" | "next" | "close" => 0,
        "equals" | "compareTo" => 1,
        "getValue" => 2,
        "setValue" => 3,
        _ => return None,
    })
}

/// Rename every method of a member OVERLOAD SET — a name some class declares
/// more than once — to `name$ov(T1,T2)` by its parameter types, in EVERY class
/// that declares the name. The key is the signature, not a declaration index,
/// so an `override` in a subclass lands on the same name as what it overrides.
/// Answers the overloaded names.
fn mangle_member_overloads(program: &mut Program) -> HashSet<String> {
    let mut names = HashSet::new();
    for cd in &program.classes {
        let mut seen = HashSet::new();
        for m in &cd.methods {
            if !seen.insert(m.name.as_str()) {
                names.insert(m.name.clone());
            }
        }
    }
    let key = |p: &Param| p.class.clone().unwrap_or_else(|| format!("{:?}", p.ty));
    for cd in program.classes.iter_mut() {
        // Of a host-called name, the declaration the host calls — the
        // `override` of that arity, else the first of that arity — keeps its
        // plain name; every other declaration of an overloaded name is renamed.
        let kept: Vec<usize> = names
            .iter()
            .filter_map(|n| {
                let arity = host_called_arity(n)?;
                let fits = |m: &FunDecl| &m.name == n && m.params.len() == arity;
                let ms = &cd.methods;
                ms.iter()
                    .position(|m| fits(m) && m.is_override)
                    .or_else(|| ms.iter().position(fits))
            })
            .collect();
        for (i, m) in cd.methods.iter_mut().enumerate() {
            if names.contains(&m.name) && !kept.contains(&i) {
                let sig: Vec<String> = m.params.iter().map(key).collect();
                m.name = format!("{}$ov({})", m.name, sig.join(","));
            }
        }
    }
    names
}

/// Each `enum class`'s constants: the properties of its companion that
/// construct the enum (or a constant's own body subclass).
fn enum_constants(program: &Program) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    for e in program.classes.iter().filter(|c| c.is_enum) {
        let companion = format!("{}$Companion", e.name);
        let Some(cd) = program.classes.iter().find(|c| c.name == companion) else {
            continue;
        };
        let own = format!("{}$", e.name);
        let names = cd
            .obj_props
            .iter()
            .filter(|p| matches!(&p.init, Expr::Call { name, .. } if *name == e.name || name.starts_with(&own)))
            .map(|p| p.name.clone())
            .collect();
        out.insert(e.name.clone(), names);
    }
    out
}

/// The name a mangled overload was written with — what a diagnostic names.
fn unmangled(name: &str) -> &str {
    name.split_once("$ov").map_or(name, |(base, _)| base)
}

pub fn compile(program: &Program) -> Result<Chunk, String> {
    compile_with(program, false)
}

/// Compile with per-statement DAP line markers enabled (`kotlin --dap`).
pub fn compile_debug(program: &Program) -> Result<Chunk, String> {
    compile_with(program, true)
}

/// Compile a program to a runnable chunk, optionally instrumented with debug
/// line markers. Requires a `fun main`.
pub fn compile_with(program: &Program, debug: bool) -> Result<Chunk, String> {
    compile_catchable(program, debug).map(|(chunk, _)| chunk)
}

/// [`compile_with`], also handing back whether the program CATCHES — the answer
/// [`uses_exceptions`] gives, which the runtime needs in order to decide whether
/// a runtime fault may be delivered to a handler.
///
/// It comes back from here because the compiler already had to compute it (only
/// a catching program gets the per-statement unwind checks), and it is a full
/// walk of every function, method and property initializer in the program.
/// Asking for it again after compiling — which the runtime and the debug
/// adapter both did — walked the whole AST a second time for an answer that was
/// already in hand.
pub fn compile_catchable(program: &Program, debug: bool) -> Result<(Chunk, bool), String> {
    let mut annotated = infer_constructor_returns(program);
    unqualify_jdk_ctors(&mut annotated);
    let uses_big = lower_big_integer(&mut annotated);
    lower_java_streams(&mut annotated);
    capture_object_locals(&mut annotated);
    let overloads = mangle_overloads(&mut annotated);
    let member_overloads = mangle_member_overloads(&mut annotated);
    let program = &annotated;
    // Extensions live in their own table keyed by `(receiver type, name)`: they
    // are NOT callable as free functions, and two receivers may each declare one
    // of the same name.
    let mut fun_sig = HashMap::new();
    let mut extensions: HashMap<(String, String), FnSig> = HashMap::new();
    for f in &program.funs {
        match &f.recv {
            Some((recv, _, _)) => {
                if extensions
                    .insert((recv.clone(), f.name.clone()), FnSig::of(f))
                    .is_some()
                {
                    return Err(format!("conflicting declarations for {recv}.{}", f.name));
                }
            }
            None => {
                fun_sig.insert(f.name.clone(), FnSig::of(f));
            }
        }
    }

    check_props_init_order(&program.props, &[], &[])?;
    let mut globals: HashMap<String, PropMeta> = HashMap::new();
    for p in &program.props {
        if globals
            .insert(
                p.name.clone(),
                PropMeta {
                    name: p.name.clone(),
                    ty: p.ty,
                    class: p.class.clone(),
                    mutable: p.mutable,
                    lazy: p.lazy,
                    delegate: p.delegate.then(|| delegate_class_of(&p.init)).flatten(),
                    // A top-level property belongs to no class, so it has no
                    // type parameter to name.
                    type_param_of: None,
                    type_args: p.type_args.clone(),
                },
            )
            .is_some()
        {
            return Err(format!("conflicting declarations for top-level {}", p.name));
        }
    }

    crate::variance::check_declaration_variance(program)?;
    let classes = build_class_meta(program)?;
    let method_index = build_method_index(program, &classes);
    let class_alias = if program.nested.is_empty() {
        HashMap::new()
    } else {
        let declared: Vec<String> = classes.keys().cloned().collect();
        class_aliases(&declared, &program.nested)
    };

    let main = program
        .funs
        .iter()
        .find(|f| f.name == "main")
        .ok_or("no `fun main` found")?;

    let has_ffi = program.funs.iter().any(|f| body_has_ffi(&f.body));

    let mut c = Compiler {
        b: ChunkBuilder::new(),
        stmt_lines: Vec::new(),
        variance: crate::variance::VarianceTable::new(program),
        fun_sig,
        overloads,
        member_overloads,
        sealed: program
            .classes
            .iter()
            .filter(|c| c.is_sealed)
            .map(|c| c.name.clone())
            .collect(),
        enum_constants: enum_constants(program),
        recursive: recursive_names(program),
        extensions,
        classes,
        class_alias,
        globals,
        lateinit_globals: program
            .props
            .iter()
            .filter(|p| matches!(p.init, Expr::LateinitUnset))
            .map(|p| p.name.clone())
            .collect(),
        method_index,
        cur_class: None,
        outer_supplied: false,
        capture_types: HashMap::new(),
        building_object: None,
        lazy_objects: HashSet::new(),
        prop_inits: program
            .classes
            .iter()
            .map(|k| {
                let inits = k.obj_props.iter().map(|p| (p.name.clone(), p.init.clone()));
                (k.name.clone(), inits.collect())
            })
            .collect(),
        static_format: false,
        debug,
        has_ffi,
        loops: Vec::new(),
        pending_lambdas: Vec::new(),
        lambda_ctx: Vec::new(),
        lambdas_seen: 0,
        pending_local_funs: Vec::new(),
        local_funs: HashMap::new(),
        local_sigs: HashMap::new(),
        local_caps: HashMap::new(),
        local_funs_seen: 0,
        boxed_vars: HashSet::new(),
        lambda_hint: None,
        lambda_recv: None,
        lambda_recv_it: false,
        zero_arity_body: None,
        lambda_frame: HashMap::new(),
        skip_ext_recv: None,
        skip_overload: false,
        math_scope: HashMap::new(),
        math_star: false,
        random_imported: false,
        pq_imported: false,
        uses_big: false,
        delegates_imported: false,
        jrandom_imported: false,
        has_try: uses_exceptions(program),
        cur_ret: None,
        nlr_target: None,
        nlr_catch: None,
        tail_whens: Vec::new(),
        cur_reified: Vec::new(),
        unwind: Vec::new(),
        finally_returns: Vec::new(),
        finally_exits: Vec::new(),
    };
    (c.math_scope, c.math_star) = math_scope(&program.imports);
    c.jrandom_imported = program
        .imports
        .iter()
        .any(|i| i.alias.is_none() && (i.path == "java.util.Random" || i.path == "java.util.*"));
    c.uses_big = uses_big;
    c.pq_imported = program.imports.iter().any(|i| {
        i.alias.is_none() && (i.path == "java.util.PriorityQueue" || i.path == "java.util.*")
    });
    c.delegates_imported = program.imports.iter().any(|i| {
        i.alias.is_none()
            && (i.path == "kotlin.properties.Delegates" || i.path == "kotlin.properties.*")
    });
    c.random_imported = program.imports.iter().any(|i| {
        i.alias.is_none() && (i.path == "kotlin.random.Random" || i.path == "kotlin.random.*")
    });

    // Backfill the CLASS of an unannotated top-level property from its
    // initializer. `PropMeta.class` above copies the *annotation*, so
    // `val p: Op = Op(1)` carried `Op` and `val p = Op(1)` carried nothing —
    // and `infer_class` reads exactly that field for a global. Everything that
    // keys off a receiver's class therefore stopped at the file scope while
    // working inside a function, where the local binding table records it:
    // `Op(1) + Op(2)` and a local `val a = Op(1); a + b` both resolved the
    // `plus` convention, and the same two objects held in top-level `val`s
    // failed to compile with `unresolved reference: plus on Op`.
    //
    // A single forward pass in declaration order is enough for a chain
    // (`val a = Op(1)` then `val b = a`) because that is the order the
    // initializers run in — a property may only name one declared before it.
    for p in &program.props {
        if p.class.is_some() || p.lazy || p.delegate {
            continue;
        }
        let sc = Scope::new();
        if let Some(cls) = c.infer_class(&sc, &p.init) {
            if let Some(g) = c.globals.get_mut(&p.name) {
                g.class = Some(cls);
            }
        }
    }

    // Preamble: publish each declared type's supertypes to the runtime (which
    // `is` checks, `catch` matching, and the throwable display form all consult),
    // build `object` singletons into globals, then bind main's args (an empty
    // Array per declared parameter — the program-args wiring is an M0 stub),
    // call main, discard its Unit, skip the bodies.
    for cd in &program.classes {
        let meta = &c.classes[&cd.name];
        let supers = c.runtime_supers(meta).join(",");
        let (name, line) = (cd.name.clone(), cd.line);
        let n = c.b.add_constant(Value::str(name));
        c.b.emit(Op::LoadConst(n), line);
        let s = c.b.add_constant(Value::str(supers));
        c.b.emit(Op::LoadConst(s), line);
        c.b.emit(Op::Extended(KT_TYPE_REG, 0), line);
    }
    c.emit_tostring_registry();
    c.emit_equality_registry();
    c.emit_enum_registry(program);
    c.emit_lateinit_getters(program);
    let user_calls: HashSet<String> = program
        .funs
        .iter()
        .map(|f| f.name.clone())
        .chain(
            program
                .classes
                .iter()
                .flat_map(|k| k.methods.iter().map(|m| m.name.clone())),
        )
        .chain(["println".to_string(), "print".to_string()])
        .collect();
    for cd in &program.classes {
        // Anything but a literal can throw (`error("boom")`, `1 / 0`), and a
        // throw from an initializer is observable — it is the access that
        // raises `ExceptionInInitializerError` — so only an object of literal
        // constants keeps the eager form.
        let effectful = !cd.inits.is_empty()
            || cd.obj_props.iter().any(|p| {
                expr_names(&p.init).iter().any(|n| user_calls.contains(n)) || !is_literal(&p.init)
            });
        if cd.is_object && effectful && c.object_chained(cd) {
            c.lazy_objects.insert(cd.name.clone());
        }
    }
    for cd in &program.classes {
        if cd.is_object {
            if c.lazy_objects.contains(&cd.name) {
                continue;
            }
            c.build_object(cd)?;
        }
    }
    // Top-level properties initialize in declaration order, before `main`. A
    // `by lazy` one stores an unforced cell instead — its thunk runs at the
    // first READ, which is the whole difference between the two forms.
    for p in &program.props {
        let mut sc = Scope::new();
        c.mark_value_lambda(p);
        let t = c.compile_expr(&mut sc, &p.init)?;
        if p.lazy {
            c.b.emit(Op::Extended(KT_LAZY_NEW, 0), 0);
        } else if p.delegate {
            // The global holds the DELEGATE; the property's type is what
            // `getValue` answers, never the delegate's own.
            let dc = c.globals[&p.name].delegate.clone();
            if !dc.as_deref().is_some_and(|d| {
                d == HOST_DELEGATE
                    || c.classes
                        .get(d)
                        .is_some_and(|m| m.methods.contains_key("getValue"))
            }) {
                return Err(format!(
                    "top-level {}: delegates to a value whose class is not a user class \
                     declaring `operator fun getValue`; only that form of `by` is \
                     supported (besides `by lazy`)",
                    p.name
                ));
            }
        } else if c.globals[&p.name].ty == Type::Unknown {
            // An unannotated global takes the initializer's type.
            if let Some(g) = c.globals.get_mut(&p.name) {
                g.ty = t;
            }
        }
        let g = c.b.add_name(&p.name);
        c.b.emit(Op::SetVar(g), 0);
    }

    let main_idx = c.b.add_name("main");
    // `main(args: Array<String>)` receives an empty `String` array: the script
    // runner passes the program no arguments.
    for _ in &main.params {
        let didx = c.b.add_constant(Value::str("[Ljava.lang.String;"));
        c.b.emit(Op::LoadConst(didx), main.line);
        c.b.emit(Op::Extended(KT_ARRAY, 0), main.line);
    }
    c.b.emit(Op::Call(main_idx, main.params.len() as u8), main.line);
    c.b.emit(Op::Pop, main.line);
    // An exception that walked out of `main` reached the top: report it the way
    // the JVM does and stop with a non-zero status.
    if c.has_try {
        c.b.emit(Op::CallBuiltin(KT_EXC_PENDING, 0), main.line);
        let ok = c.b.emit(Op::JumpIfFalse(0), main.line);
        c.b.emit(Op::CallBuiltin(KT_EXC_ABORT, 0), main.line);
        c.b.emit(Op::Pop, main.line);
        let after = c.b.current_pos();
        c.b.patch_jump(ok, after);
    }
    let end_jump = c.b.emit(Op::Jump(0), main.line);

    for f in &program.funs {
        // An `inline fun` owns no frame on the JVM; the marker name tells the
        // stack-trace builder which sub it is.
        if f.is_inline {
            let sub = match &f.recv {
                Some((recv, _, _)) => ext_sub_name(recv, &f.name),
                None => f.name.clone(),
            };
            c.b.add_name(&format!("{}{sub}", crate::host::INLINE_MARK));
        }
        c.compile_fun(f, None)?;
    }
    // Class/object methods lower as subs named `Class#method`, with `this`
    // (slot 0) as an implicit first parameter of the enclosing class type. An
    // `abstract` declaration owns no body — it only reserves the name so a
    // subtype's override is reachable through the dispatch chain.
    //
    // An object expression that captures locals is compiled LAST, outermost
    // first, each after the queues have drained: its captures are typed from
    // its construction site (see [`Compiler::capture_types`]), which may sit in
    // a lambda or in another object's member, so every body that can hold
    // that site has to be lowered before it.
    let mut capturing: Vec<&ClassDecl> = Vec::new();
    for cd in &program.classes {
        if cd.captures.is_empty() {
            c.compile_class_bodies(cd)?;
        } else {
            capturing.push(cd);
        }
    }
    c.drain_pending()?;
    capturing.sort_by_key(|cd| hoist_seq(cd));
    for cd in capturing {
        c.compile_class_bodies(cd)?;
        c.drain_pending()?;
    }

    let end = c.b.current_pos();
    c.b.patch_jump(end_jump, end);
    let catchable = c.has_try;
    let mut chunk = c.b.build();
    // A statement's first op carries the statement's line when it was
    // lowered without one, so an op later in the statement that also has none
    // (a division, an operator call) is attributed to the statement — the line
    // the JVM's line table gives it — rather than to whatever earlier
    // statement last set a line.
    for (at, line) in c.stmt_lines {
        if let Some(l) = chunk.lines.get_mut(at).filter(|l| **l == 0) {
            *l = line;
        }
    }
    Ok((chunk, catchable))
}

impl Compiler {
    /// Lower a class's constructors and method bodies.
    fn compile_class_bodies(&mut self, cd: &ClassDecl) -> Result<(), String> {
        if cd.is_object && self.lazy_objects.contains(&cd.name) {
            self.build_object_in_place(cd, true)?;
        }
        if !cd.is_object && !cd.is_interface {
            let meta = self.classes[&cd.name].clone();
            if self.implicit_primary_needed(cd, &meta) {
                self.compile_ctor_shape(cd, &CtorShape::primary(&meta))?;
            }
            for (i, sec) in cd.secondaries.iter().enumerate() {
                // Kotlin's `primary constructor call expected`: with a primary
                // constructor declared, every secondary must reach it, and the
                // superclass call belongs to the header — `: super()` included.
                if cd.has_primary && sec.deleg.as_ref().is_some_and(|d| d.is_super) {
                    return Err(format!(
                        "class {}: a secondary constructor may not call `super(…)` when the \
                         class has a primary constructor; delegate with `this(…)` instead \
                         (line {})",
                        cd.name, sec.line
                    ));
                }
                if let Some(args) = super_delegation(sec) {
                    let shape = CtorShape::secondary_super(&cd.name, i, sec, args);
                    self.compile_ctor_shape(cd, &shape)?;
                }
                self.compile_secondary_ctor(cd, i, sec)?;
            }
        }
        for m in &cd.methods {
            if !m.is_abstract {
                self.compile_fun(m, Some(&cd.name))?;
            }
        }
        Ok(())
    }

    /// Bind an object expression's capture `cap` in `sc`, typed as its
    /// construction site saw it, and boxed when it travels as a heap cell.
    fn declare_capture(&mut self, sc: &mut Scope, object: &str, cap: &ObjCapture) -> u16 {
        let (ty, class, elem) = self
            .capture_types
            .get(&(object.to_string(), cap.name.clone()))
            .cloned()
            .unwrap_or((Type::Unknown, None, Type::Unknown));
        let slot = sc.declare_full(&cap.name, ty, cap.shared, class, elem);
        if cap.shared {
            sc.box_binding(&cap.name);
        }
        slot
    }

    /// Emit every queued lambda body) and local `fun` body as a subroutine.
    /// Lambda bodies and local `fun` bodies both emit after everything that can
    /// enqueue them, and each may enqueue the other (or a further one of its own
    /// kind), so the two queues drain together until both are empty.
    fn drain_pending(&mut self) -> Result<(), String> {
        loop {
            if let Some(pl) = self.pending_lambdas.pop() {
                self.compile_lambda_body(pl)?;
                continue;
            }
            match self.pending_local_funs.pop() {
                Some(pf) => {
                    self.local_funs = pf.local_funs;
                    self.local_sigs = pf.local_sigs;
                    self.local_caps = pf.local_caps;
                    self.compile_fun_captured(&pf.decl, None, &pf.caps, pf.class_ctx.as_deref())?;
                    self.local_funs.clear();
                    self.local_sigs.clear();
                    self.local_caps.clear();
                }
                None => return Ok(()),
            }
        }
    }

    /// [`Compiler::build_object`] for a singleton whose initializers may call
    /// its own members or name `this`: the instance exists, at zero values and
    /// published in its global, before the first initializer runs. A property
    /// then reads back through the instance, which is where a member called
    /// from an initializer finds it.
    ///
    /// Not for an object with a superclass or captures. The companion that
    /// holds an `enum`'s constants IS chained, which is what builds them on
    /// the enum's first use (the JVM's class initialization) rather than at
    /// program start; a constant read back while the companion is still being
    /// built finds the field already written, as on the JVM.
    fn object_chained(&self, cd: &ClassDecl) -> bool {
        let m = &self.classes[&cd.name];
        m.base.is_none() && m.throwable_base.is_none() && m.captures.is_empty() && !m.is_enum
    }

    /// With `as_sub`, the object is built by the subroutine `Object#$clinit`, which
    /// the first reference to it calls (see [`Compiler::lazy_objects`]) and which
    /// answers the instance; otherwise it is built inline, at program start.
    fn build_object_in_place(&mut self, cd: &ClassDecl, as_sub: bool) -> Result<(), String> {
        let meta = self.classes[&cd.name].clone();
        let mut sc = Scope::new();
        if as_sub {
            let entry = self.b.current_pos();
            let name_idx = self.b.add_name(&object_init_sub_name(&cd.name));
            self.b.add_sub_entry(name_idx, entry);
            self.push_unwind(UnwindKind::Frame);
        }
        let meta_idx = self.b.add_constant(Value::str(meta.meta_string()));
        self.b.emit(Op::LoadConst(meta_idx), cd.line);
        for p in &meta.own_props {
            let ty = self.field_zero_type(&cd.name, p);
            self.compile_expr(&mut sc, &jvm_default(ty))?;
        }
        self.b
            .emit(Op::Extended(KT_NEW, meta.own_props.len() as u8), cd.line);
        let g = self.b.add_name(&cd.name);
        self.b.emit(Op::SetVar(g), cd.line);
        let this = sc.declare_obj("this", Type::Obj, false, Some(cd.name.clone()));
        self.b.emit(Op::GetVar(g), cd.line);
        self.b.emit(Op::SetSlot(this), cd.line);

        let outer_class = self.cur_class.replace(cd.name.clone());
        let ctor_body: Vec<Stmt> = cd
            .obj_props
            .iter()
            .map(|p| Stmt::new(cd.line, StmtKind::Expr(p.init.clone())))
            .chain(cd.inits.iter().flat_map(|b| b.body.iter().cloned()))
            .collect();
        let outer_boxed = std::mem::replace(&mut self.boxed_vars, shared_captures(&ctor_body));
        let res: Result<(), String> = (|| {
            for (i, p) in cd.obj_props.iter().enumerate() {
                self.emit_init_blocks(&mut sc, cd, i)?;
                self.mark_value_lambda(p);
                self.mark_stmt_line(p.line);
                self.compile_expr(&mut sc, &p.init)?;
                if p.lazy {
                    self.b.emit(Op::Extended(KT_LAZY_NEW, 0), cd.line);
                }
                let held = sc.temp();
                self.b.emit(Op::SetSlot(held), cd.line);
                self.emit_set_this_field(&cd.name, &p.name, this, held, cd.line)?;
            }
            self.emit_init_blocks(&mut sc, cd, cd.obj_props.len())
        })();
        self.boxed_vars = outer_boxed;
        self.cur_class = outer_class;
        if as_sub {
            let here = self.b.current_pos();
            self.pop_unwind_to(here);
            let g = self.b.add_name(&cd.name);
            self.b.emit(Op::GetVar(g), cd.line);
            self.b.emit(Op::ReturnValue, cd.line);
        }
        res
    }

    /// After the object's global has been read onto the stack: if the object is
    /// built on first use and has not been yet, build it now and use the
    /// instance. Leaves one value, as the read did.
    fn emit_object_first_use(&mut self, obj: &str) {
        if !self.lazy_objects.contains(obj) {
            return;
        }
        self.b.emit(Op::Dup, 0);
        self.b.emit(Op::Extended(KT_ISNULL, 0), 0);
        let built = self.b.emit(Op::JumpIfFalse(0), 0);
        self.b.emit(Op::Pop, 0);
        // The initializer runs bracketed by `KT_OBJ_INIT_ENTER`/`EXIT`, which
        // turn an exception it throws into the JVM's
        // `ExceptionInInitializerError` and a later access to the failed
        // object into `NoClassDefFoundError`.
        let name = self.b.add_constant(Value::str(obj.to_string()));
        self.b.emit(Op::LoadConst(name), 0);
        self.b.emit(Op::Extended(KT_OBJ_INIT_ENTER, 0), 0);
        let failed = self.b.emit(Op::JumpIfFalse(0), 0);
        let init = self.b.add_name(&object_init_sub_name(obj));
        self.b.emit(Op::Call(init, 0), 0);
        self.b.emit(Op::LoadConst(name), 0);
        self.b.emit(Op::Extended(KT_OBJ_INIT_EXIT, 0), 0);
        // A failed initializer leaves its half-built instance in the global;
        // clearing it routes the next access back through `ENTER`, which
        // answers `NoClassDefFoundError`.
        let ok = self.b.emit(Op::JumpIfFalse(0), 0);
        self.b.emit(Op::LoadUndef, 0);
        let g = self.b.add_name(obj);
        self.b.emit(Op::SetVar(g), 0);
        let here = self.b.current_pos();
        self.b.patch_jump(ok, here);
        let done = self.b.emit(Op::Jump(0), 0);
        let at = self.b.current_pos();
        self.b.patch_jump(failed, at);
        self.b.emit(Op::LoadUndef, 0);
        let end = self.b.current_pos();
        self.b.patch_jump(built, end);
        self.b.patch_jump(done, end);
    }

    /// Initialize the companion of `class` — Kotlin runs it with the class's
    /// own static initializer, before the first instance exists.
    fn emit_companion_first_use(&mut self, class: &str) {
        if let Some(comp) = self
            .companion_of(class)
            .filter(|c| self.lazy_objects.contains(c))
        {
            let g = self.b.add_name(&comp);
            self.b.emit(Op::GetVar(g), 0);
            self.emit_object_first_use(&comp);
            self.b.emit(Op::Pop, 0);
        }
    }

    /// Evaluate an `object`'s property initializers) and construct its singleton
    /// once, storing the handle in a global named after the object.
    fn build_object(&mut self, cd: &ClassDecl) -> Result<(), String> {
        if self.object_chained(cd) {
            return self.build_object_in_place(cd, false);
        }
        let meta = self.classes[&cd.name].clone();
        let meta_idx = self.b.add_constant(Value::str(meta.meta_string()));
        self.b.emit(Op::LoadConst(meta_idx), cd.line);
        let mut sc = Scope::new();
        // Each initializer is evaluated in order and bound to a slot, so a later
        // one can name an earlier property (`val a = 1; val b = a + 1`). The
        // slots are read back below in field order.
        let outer = self.building_object.replace(cd.name.clone());
        for p in &cd.obj_props {
            self.mark_value_lambda(p);
            let t = self.compile_expr(&mut sc, &p.init)?;
            if p.lazy {
                self.b.emit(Op::Extended(KT_LAZY_NEW, 0), cd.line);
            }
            let ty = if p.ty == Type::Unknown { t } else { p.ty };
            let slot = sc.declare_obj(&p.name, ty, p.mutable, p.class.clone());
            if matches!(p.init, Expr::LateinitUnset) {
                sc.mark_lateinit(&p.name);
            }
            self.b.emit(Op::SetSlot(slot), cd.line);
        }
        self.building_object = outer;
        for p in &cd.obj_props {
            let slot = sc.slot(&p.name).expect("body property just declared");
            self.b.emit(Op::GetSlot(slot), cd.line);
        }
        self.b
            .emit(Op::Extended(KT_NEW, meta.own_props.len() as u8), cd.line);
        let g = self.b.add_name(&cd.name);
        self.b.emit(Op::SetVar(g), cd.line);
        Ok(())
    }

    /// The supertype names an instance of `meta` answers `is` / `catch` with:
    /// its user-declared ancestors, then the built-in throwable chain it reaches
    /// (so `class MyError : Exception(…)` is caught by `catch (e: Exception)` and
    /// `catch (e: Throwable)` alike).
    fn runtime_supers(&self, meta: &ClassMeta) -> Vec<String> {
        let mut out: Vec<String> = meta.mro[1..].to_vec();
        // The library interfaces a class or one of its ancestors names
        // (`Comparable`, `Comparator`, …), so `x is Comparable<*>` holds.
        for anc in &meta.mro {
            let marks = self
                .classes
                .get(anc)
                .map(|m| m.parents.clone())
                .unwrap_or_default();
            for p in marks {
                if is_marker_supertype(&p) && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        if let Some(t) = &meta.throwable_base {
            for name in crate::host::throwable_ancestry(t) {
                if !out.iter().any(|x| x == name) {
                    out.push(name.to_string());
                }
            }
        }
        out
    }

    /// Whether `class` is built by the allocate-then-initialize scheme (see
    /// [`Compiler::compile_ctor_chained`]) rather than by building each
    /// superclass instance and extending it.
    ///
    /// The extending scheme has no object until its last initializer has run,
    /// so an `init` block or property initializer cannot call a member, and a
    /// virtual call from a superclass initializer lands on the superclass's own
    /// method. Left on it: a throwable (its message and cause are assembled
    /// around the finished instance), an object expression (its captures are
    /// hidden fields the creating frame supplies), an enum, and anything whose
    /// superclass is one of those — the chained form can only initialize INTO a
    /// superclass that has an `into` entry.
    fn ctor_chained(&self, class: &str) -> bool {
        let Some(m) = self.classes.get(class) else {
            return false;
        };
        m.throwable_base.is_none()
            && m.captures.is_empty()
            && !m.is_object
            && !m.is_interface
            && m.base.as_deref().map_or(true, |b| self.ctor_chained(b))
    }

    /// Emit one constructor of `cd` under the scheme the class is on.
    fn compile_ctor_shape(&mut self, cd: &ClassDecl, shape: &CtorShape) -> Result<(), String> {
        if self.ctor_chained(&cd.name) {
            self.compile_ctor_chained(cd, shape)
        } else {
            self.compile_ctor(cd, shape)
        }
    }

    /// Whether the class's own `Class#$init` has to exist.
    ///
    /// Kotlin synthesizes the implicit no-argument primary constructor only
    /// when a class declares no constructor at all. A class with secondaries
    /// alone has no primary, and building one anyway would check an empty
    /// `: Super()` against a superclass that takes arguments — a compile error
    /// for a program Kotlin accepts (`class Kid : Base { constructor(n: Int) :
    /// super(n) }`). It is still built when a secondary reaches it: one with no
    /// delegation clause or an empty `: super()`, or a `: this(…)` that no
    /// secondary takes.
    fn implicit_primary_needed(&self, cd: &ClassDecl, meta: &ClassMeta) -> bool {
        if cd.has_primary || cd.secondaries.is_empty() {
            return true;
        }
        cd.secondaries.iter().any(|sec| match &sec.deleg {
            None => true,
            Some(d) if d.is_super => d.args.is_empty(),
            Some(d) => {
                let mut sc = Scope::new();
                for p in &sec.params {
                    sc.declare_obj(&p.name, p.ty, false, p.class.clone());
                }
                self.select_ctor(&sc, meta, &d.args).0.is_none()
            }
        })
    }

    /// The type whose zero a property of `class` holds before its initializer
    /// runs: the declared one, or — for an unannotated property — what its
    /// initializer infers to.
    fn field_zero_type(&mut self, class: &str, p: &PropMeta) -> Type {
        if p.ty != Type::Unknown {
            return p.ty;
        }
        let Some(init) = self
            .prop_inits
            .get(class)
            .and_then(|m| m.get(&p.name))
            .cloned()
        else {
            return Type::Unknown;
        };
        let outer = self.cur_class.replace(class.to_string());
        let t = self.infer(&Scope::new(), &init);
        self.cur_class = outer;
        t
    }

    /// The constructor of a class on the chained scheme: `Class#$init` allocates
    /// the WHOLE instance — every field of every class up the chain at its zero
    /// value, tagged with this class — and `Class#$into` runs the constructors
    /// over it, superclass first.
    ///
    /// That is the object the JVM has, which is what makes three things
    /// observable that the extending scheme cannot show: a member called from an
    /// initializer sees the instance, a virtual call from a superclass
    /// initializer reaches the subclass's override, and that override reads the
    /// subclass's fields at their zero values (`null`/`0`) because its own
    /// initializers have not run.
    ///
    /// `shape` names the subroutines and supplies the parameters and superclass
    /// arguments: the class's own for the primary constructor, a secondary's
    /// for its `: super(args)` chain (see [`CtorShape`]).
    fn compile_ctor_chained(&mut self, cd: &ClassDecl, shape: &CtorShape) -> Result<(), String> {
        let meta = shape.meta(self.classes[&cd.name].clone());
        let n = meta.ctor_params.len();

        // `Class#$init(args…)` — allocate, then initialize into the instance.
        let entry = self.b.current_pos();
        let name_idx = self.b.add_name(&shape.init_name);
        self.b.add_sub_entry(name_idx, entry);
        for i in (0..n).rev() {
            self.b.emit(Op::SetSlot(i as u16), cd.line);
        }
        self.emit_companion_first_use(&cd.name);
        self.emit_alloc_whole_instance(cd)?;
        let this = n as u16;
        self.b.emit(Op::SetSlot(this), cd.line);
        self.b.emit(Op::GetSlot(this), cd.line);
        for i in 0..n {
            self.b.emit(Op::GetSlot(i as u16), cd.line);
        }
        let into = self.b.add_name(&shape.into_name);
        self.b.emit(Op::Call(into, (n + 1) as u8), cd.line);
        self.b.emit(Op::Pop, cd.line);
        self.b.emit(Op::GetSlot(this), cd.line);
        self.b.emit(Op::ReturnValue, cd.line);

        // `Class#$into(this, args…)` — the constructor proper.
        let entry = self.b.current_pos();
        let this = 0u16;
        let name_idx = self.b.add_name(&shape.into_name);
        self.b.add_sub_entry(name_idx, entry);
        let mut sc = Scope::new();
        sc.declare_obj("this", Type::Obj, false, Some(cd.name.clone()));
        for p in &meta.ctor_params {
            sc.declare_obj(&p.name, p.ty, false, p.class.clone());
        }
        for i in (0..=n).rev() {
            self.b.emit(Op::SetSlot(i as u16), cd.line);
        }
        let ctor_params: Vec<Param> = meta.ctor_params.iter().map(|p| p.as_param()).collect();
        let defaults: Vec<Option<Expr>> = ctor_params
            .iter()
            .enumerate()
            .map(|(i, p)| {
                p.default
                    .clone()
                    .filter(|d| self.needs_callee_frame(None, &ctor_params[..i], d))
            })
            .collect();
        let outer_class = self.cur_class.replace(cd.name.clone());
        let outer_returns = std::mem::take(&mut self.finally_returns);
        let outer_exits = std::mem::take(&mut self.finally_exits);
        self.push_unwind(UnwindKind::Frame);
        let res: Result<(), String> = (|| {
            self.emit_callee_defaults(&mut sc, &ctor_params, &defaults, cd.line)?;
            // The superclass constructor runs first, over the same instance.
            if let Some(base) = &meta.base {
                let (sub, full) = self.select_super_ctor(&sc, base, &meta.super_args, true)?;
                self.b.emit(Op::GetSlot(this), cd.line);
                for a in &full {
                    self.compile_expr(&mut sc, a)?;
                }
                let idx = self.b.add_name(&sub);
                self.b.emit(Op::Call(idx, (full.len() + 1) as u8), cd.line);
                self.b.emit(Op::Pop, cd.line);
            }
            // Constructor properties take their arguments before any initializer.
            for p in meta.ctor_params.iter().filter(|p| p.kind != PropKind::None) {
                let slot = sc.slot(&p.name).expect("parameter bound above");
                self.emit_set_this_field(&cd.name, &p.name, this, slot, cd.line)?;
            }
            let ctor_body: Vec<Stmt> = cd
                .obj_props
                .iter()
                .map(|p| Stmt::new(cd.line, StmtKind::Expr(p.init.clone())))
                .chain(cd.inits.iter().flat_map(|b| b.body.iter().cloned()))
                .collect();
            let outer_boxed = std::mem::replace(&mut self.boxed_vars, shared_captures(&ctor_body));
            let res: Result<(), String> = (|| {
                for (i, p) in cd.obj_props.iter().enumerate() {
                    self.emit_init_blocks(&mut sc, cd, i)?;
                    self.mark_value_lambda(p);
                    self.mark_stmt_line(p.line);
                    self.compile_expr(&mut sc, &p.init)?;
                    if p.lazy {
                        self.b.emit(Op::Extended(KT_LAZY_NEW, 0), cd.line);
                    }
                    let held = sc.temp();
                    self.b.emit(Op::SetSlot(held), cd.line);
                    self.emit_set_this_field(&cd.name, &p.name, this, held, cd.line)?;
                }
                self.emit_init_blocks(&mut sc, cd, cd.obj_props.len())
            })();
            self.boxed_vars = outer_boxed;
            res
        })();
        self.cur_class = outer_class;
        self.finally_returns = outer_returns;
        self.finally_exits = outer_exits;
        let here = self.b.current_pos();
        self.pop_unwind_to(here);
        res?;
        self.b.emit(Op::LoadUndef, cd.line);
        self.b.emit(Op::ReturnValue, cd.line);
        Ok(())
    }

    /// Allocate the WHOLE instance of a chained-scheme class `cd` and leave it
    /// on the stack: every field of every class up the chain at its zero value,
    /// tagged with `cd`. The constructors then run over it — see
    /// `Compiler::compile_ctor_chained`.
    fn emit_alloc_whole_instance(&mut self, cd: &ClassDecl) -> Result<(), String> {
        let mut chain = vec![cd.name.clone()];
        while let Some(b) = self.classes[chain.last().expect("non-empty")].base.clone() {
            chain.push(b);
        }
        let mut sc = Scope::new();
        for (k, class) in chain.iter().rev().enumerate() {
            let m = self.classes[class].clone();
            let midx = self.b.add_constant(Value::str(m.meta_string()));
            self.b.emit(Op::LoadConst(midx), cd.line);
            let own: Vec<&PropMeta> = m.own_props.iter().collect();
            for p in &own {
                let ty = self.field_zero_type(class, p);
                self.compile_expr(&mut sc, &jvm_default(ty))?;
            }
            let op = if k == 0 { KT_NEW } else { KT_EXTEND };
            self.b.emit(Op::Extended(op, own.len() as u8), cd.line);
        }
        Ok(())
    }

    /// The superclass constructor a `: Super(args)` header or a secondary's
    /// `: super(args)` runs, selected the way a `Super(args)` call site selects
    /// one — the primary, or a secondary of the matching arity and parameter
    /// types — together with the arguments as that constructor takes them,
    /// defaults filled and named arguments placed. `into` asks for the chained
    /// scheme's `$into` form, which runs over an instance that already exists.
    fn select_super_ctor(
        &mut self,
        sc: &Scope,
        base: &str,
        args: &[Expr],
        into: bool,
    ) -> Result<(String, Vec<Expr>), String> {
        let bmeta = self.classes[base].clone();
        let (sec, params) = self.select_ctor(sc, &bmeta, args);
        let full = self.expand_args(
            &format!("superclass constructor {base}"),
            None,
            &params,
            args,
        )?;
        let sub = match (sec, into) {
            (Some(i), true) => sec_ctor_into_sub_name(base, i),
            (Some(i), false) => sec_ctor_sub_name(base, i),
            (None, true) => ctor_into_sub_name(base),
            (None, false) => ctor_sub_name(base),
        };
        Ok((sub, full))
    }

    /// Store the value in slot `value` into the field `name` that class `cd`
    /// itself declares, over the instance in slot `this`. The field is addressed
    /// by POSITION — every ancestor's own fields come first — so a property a
    /// subclass redeclares keeps the superclass's separate, as the JVM does.
    fn emit_set_this_field(
        &mut self,
        cd: &str,
        name: &str,
        this: u16,
        value: u16,
        line: u32,
    ) -> Result<(), String> {
        let mut above = 0usize;
        let mut up = self.classes[cd].base.clone();
        while let Some(b) = up {
            above += self.classes[&b].own_props.len();
            up = self.classes[&b].base.clone();
        }
        let within = self.classes[cd]
            .own_props
            .iter()
            .position(|p| p.name == name)
            .ok_or_else(|| format!("class {cd}: no field {name}"))?;
        self.b.emit(Op::GetSlot(this), line);
        self.b.emit(Op::GetSlot(value), line);
        self.b.emit(Op::LoadInt((above + within) as i64), line);
        self.b.emit(Op::Extended(KT_SETFIELD, 1), line);
        Ok(())
    }

    /// Emit a class's constructor subroutine `Class#$init`.
    ///
    /// The subroutine exists (rather than an inline `KT_NEW` at every `C(...)`
    /// site) because a subclass's superclass arguments are written in terms of
    /// its own constructor parameters — `class Dog(name: String) : Animal(name)`
    /// — which only a frame that has bound those parameters can evaluate. The
    /// body is one of three shapes:
    ///
    /// * **superclass** — evaluate the `: Super(args)`, call `Super#$init` to get
    ///   the base instance, then `KT_EXTEND` it with this class's own fields
    ///   under this class's runtime tag. Nesting takes care of deeper ancestries.
    /// * **built-in throwable superclass** — no base instance exists, so the
    ///   `Exception(message)` argument lands in the synthetic `message` field.
    /// * **no superclass** — a plain `KT_NEW` over the class's own fields.
    ///
    /// `shape` names the subroutine and supplies the parameters and superclass
    /// arguments — see [`CtorShape`] and `Compiler::compile_ctor_chained`.
    fn compile_ctor(&mut self, cd: &ClassDecl, shape: &CtorShape) -> Result<(), String> {
        let meta = shape.meta(self.classes[&cd.name].clone());
        let entry = self.b.current_pos();
        let name_idx = self.b.add_name(&shape.init_name);
        self.b.add_sub_entry(name_idx, entry);

        // Bind the primary-constructor parameters to slots, deepest last.
        let mut sc = Scope::new();
        for p in &meta.ctor_params {
            match meta.captures.iter().find(|c| c.name == p.name) {
                Some(cap) => {
                    self.declare_capture(&mut sc, &cd.name, cap);
                }
                None => {
                    sc.declare_obj(&p.name, p.ty, false, p.class.clone());
                }
            }
        }
        for i in (0..meta.ctor_params.len()).rev() {
            self.b.emit(Op::SetSlot(i as u16), cd.line);
        }
        self.emit_companion_first_use(&cd.name);
        let ctor_params: Vec<Param> = meta.ctor_params.iter().map(|p| p.as_param()).collect();
        let defaults: Vec<Option<Expr>> = ctor_params
            .iter()
            .enumerate()
            .map(|(i, p)| {
                p.default
                    .clone()
                    .filter(|d| self.needs_callee_frame(None, &ctor_params[..i], d))
            })
            .collect();
        self.emit_callee_defaults(&mut sc, &ctor_params, &defaults, cd.line)?;

        // The base instance, when there is a superclass to chain to.
        if let Some(base) = &meta.base {
            let (sub, full) = self.select_super_ctor(&sc, base, &meta.super_args, false)?;
            for a in &full {
                self.compile_expr(&mut sc, a)?;
            }
            let idx = self.b.add_name(&sub);
            self.b.emit(Op::Call(idx, full.len() as u8), cd.line);
            // Bind the INHERITED properties to slots, read off the base
            // instance the call just returned. A body property initializer and
            // an `init` block may both name one — `class Sub(x: Int) : Base(x)
            // { init { println(b) } }` — and at this point the subclass
            // instance does not exist yet, so there is no `this` to read them
            // through. The base instance is left back on the stack for the
            // `KT_EXTEND` at the end.
            //
            // Not every name in the record, though: one this class redeclares
            // (`override val name`) or takes as a constructor parameter already
            // means that declaration inside the constructor, and binding the
            // base's value over it would shadow it — `class Sub(x: Int) :
            // Base(x * 2) { val y = x }` reads the PARAMETER.
            let inherited: Vec<PropMeta> = meta
                .props
                .iter()
                .take(meta.props.len() - meta.own_props.len())
                .filter(|p| {
                    !meta.own_props.iter().any(|o| o.name == p.name)
                        && !meta.ctor_params.iter().any(|c| c.name == p.name)
                })
                .cloned()
                .collect();
            if !inherited.is_empty() {
                let base_slot = sc.declare_obj("$base", Type::Obj, false, Some(base.clone()));
                self.b.emit(Op::SetSlot(base_slot), cd.line);
                for p in &inherited {
                    self.b.emit(Op::GetSlot(base_slot), cd.line);
                    let nidx = self.b.add_constant(Value::str(p.name.clone()));
                    self.b.emit(Op::LoadConst(nidx), cd.line);
                    self.b.emit(Op::Extended(KT_GETFIELD, 0), cd.line);
                    let slot = sc.declare_obj(&p.name, p.ty, p.mutable, p.class.clone());
                    self.b.emit(Op::SetSlot(slot), cd.line);
                }
                self.b.emit(Op::GetSlot(base_slot), cd.line);
            }
        }

        // Body properties (`class C { var c = 0 }`) initialize after the
        // superclass constructor has run — Kotlin's own order — and each binds a
        // slot so a later initializer can name an earlier property. The base
        // instance is already on the stack; every initializer is stack-neutral
        // (push then `SetSlot`), so it stays put.
        //
        // `init { … }` blocks are INTERLEAVED here rather than run as a group:
        // Kotlin executes the property initializers and the `init` blocks in
        // one declaration-order pass, so a block sees every property declared
        // above it and none below it. Each block records how many properties
        // preceded it, which is what drives the interleaving.
        // A property initializer or an `init` block may contain a lambda that
        // WRITES an enclosing property (`val n = run { log += "x"; 1 }`). Such a
        // variable has to live in a box the closure shares, exactly as in a
        // function body — without this the write is compiled against the
        // constructor's own slot, which the closure only ever sees a copy of.
        let ctor_body: Vec<Stmt> = cd
            .obj_props
            .iter()
            .map(|p| Stmt::new(cd.line, StmtKind::Expr(p.init.clone())))
            .chain(cd.inits.iter().flat_map(|b| b.body.iter().cloned()))
            .collect();
        let outer_boxed = std::mem::replace(&mut self.boxed_vars, shared_captures(&ctor_body));
        let res: Result<(), String> = (|| {
            for (i, p) in cd.obj_props.iter().enumerate() {
                self.emit_init_blocks(&mut sc, cd, i)?;
                self.mark_value_lambda(p);
                self.mark_stmt_line(p.line);
                let t = self.compile_expr(&mut sc, &p.init)?;
                if p.lazy {
                    self.b.emit(Op::Extended(KT_LAZY_NEW, 0), cd.line);
                }
                let ty = if p.ty == Type::Unknown { t } else { p.ty };
                // A deferred `val` is assigned by an `init` block below, so the
                // constructor's binding of it is writable.
                let slot = sc.declare_obj(&p.name, ty, p.mutable || p.deferred, p.class.clone());
                if matches!(p.init, Expr::LateinitUnset) {
                    sc.mark_lateinit(&p.name);
                }
                self.b.emit(Op::SetSlot(slot), cd.line);
            }
            self.emit_init_blocks(&mut sc, cd, cd.obj_props.len())
        })();
        self.boxed_vars = outer_boxed;
        res?;

        let midx = self.b.add_constant(Value::str(meta.meta_string()));
        self.b.emit(Op::LoadConst(midx), cd.line);
        // A throwable subclass's first own field is the synthetic `message`.
        let direct_throwable = meta
            .throwable_base
            .as_ref()
            .is_some_and(|t| meta.parents.iter().any(|p| p == t));
        // The first super argument is evaluated ONCE: it is the message, and —
        // when it is a throwable, `RuntimeException(cause)` — the cause as well.
        let first_arg = sc.temp();
        if direct_throwable {
            match meta.super_args.first() {
                Some(a) => {
                    let t = self.compile_expr(&mut sc, a)?;
                    self.b.emit(Op::SetSlot(first_arg), cd.line);
                    self.b.emit(Op::GetSlot(first_arg), cd.line);
                    self.emit_display(t);
                }
                // `class E : Exception()` — `E().message` is Kotlin `null`.
                None => {
                    self.b.emit(Op::LoadUndef, cd.line);
                }
            }
        }
        for p in meta.own_props.iter().filter(|p| p.name != MESSAGE_FIELD) {
            let slot = sc
                .slot(&p.name)
                .ok_or_else(|| format!("class {}: unbound property {}", cd.name, p.name))?;
            self.b.emit(Op::GetSlot(slot), cd.line);
        }
        let n = meta.own_props.len() as u8;
        let op = if meta.base.is_some() {
            Op::Extended(KT_EXTEND, n)
        } else {
            Op::Extended(KT_NEW, n)
        };
        self.b.emit(op, cd.line);
        // `Exception(message, cause)` / `RuntimeException(cause)` in the
        // supertype call: the cause is recorded on the finished instance.
        if direct_throwable {
            match meta.super_args.as_slice() {
                [_, cause] => {
                    self.compile_expr(&mut sc, cause)?;
                }
                [_] => {
                    self.b.emit(Op::GetSlot(first_arg), cd.line);
                }
                _ => {
                    self.b.emit(Op::LoadUndef, cd.line);
                }
            }
            self.b.emit(Op::CallBuiltin(KT_EXC_CAUSE_SET, 2), cd.line);
        }
        self.b.emit(Op::ReturnValue, cd.line);
        Ok(())
    }

    /// Emit every `init { … }` block declared after exactly `done` body
    /// properties, in source order.
    ///
    /// The instance does not exist yet at this point — it is allocated at the
    /// very end of the constructor — so a block reads the properties from the
    /// constructor frame's slots, which is where the initializers above it just
    /// put them. That is enough for the observable ordering Kotlin specifies;
    /// what it cannot do is call a method on the not-yet-built `this`.
    fn emit_init_blocks(
        &mut self,
        sc: &mut Scope,
        cd: &ClassDecl,
        done: usize,
    ) -> Result<(), String> {
        for blk in cd.inits.iter().filter(|b| b.after_props == done) {
            for s in &blk.body {
                self.compile_stmt(sc, s)?;
            }
        }
        Ok(())
    }

    /// Emit a secondary constructor's subroutine `Class#$ctorN`.
    ///
    /// The lowering mirrors the order Kotlin specifies and `kotlinc` shows:
    /// the delegated constructor runs to completion FIRST — property
    /// initializers, `init` blocks and, for a `: this(…)` chain, the other
    /// secondary's body included — and only then does this body run, on the
    /// instance that came back. The instance is bound as `this`, so the body
    /// assigns properties through the ordinary field path.
    ///
    /// On the chained scheme (see `Compiler::compile_ctor_chained`) the
    /// constructor proper is the INTO form, `Class#$ctorN$into(this, params…)`,
    /// which runs over an instance that already exists — the form a subclass's
    /// `: Super(args)` that selects this secondary calls, exactly as it calls
    /// the primary's `$into` — and `Class#$ctorN` is allocate-then-into, like
    /// `$init`. On the extending scheme there is only `Class#$ctorN`, and the
    /// constructor it delegates to hands back the instance.
    fn compile_secondary_ctor(
        &mut self,
        cd: &ClassDecl,
        idx: usize,
        sec: &SecondaryCtor,
    ) -> Result<(), String> {
        let chained = self.ctor_chained(&cd.name);
        let n = sec.params.len();
        if chained {
            // `Class#$ctorN(params…)` — allocate, then initialize into the instance.
            let entry = self.b.current_pos();
            let name_idx = self.b.add_name(&sec_ctor_sub_name(&cd.name, idx));
            self.b.add_sub_entry(name_idx, entry);
            for i in (0..n).rev() {
                self.b.emit(Op::SetSlot(i as u16), sec.line);
            }
            self.emit_companion_first_use(&cd.name);
            self.emit_alloc_whole_instance(cd)?;
            let this = n as u16;
            self.b.emit(Op::SetSlot(this), sec.line);
            self.b.emit(Op::GetSlot(this), sec.line);
            for i in 0..n {
                self.b.emit(Op::GetSlot(i as u16), sec.line);
            }
            let into = self.b.add_name(&sec_ctor_into_sub_name(&cd.name, idx));
            self.b.emit(Op::Call(into, (n + 1) as u8), sec.line);
            self.b.emit(Op::Pop, sec.line);
            self.b.emit(Op::GetSlot(this), sec.line);
            self.b.emit(Op::ReturnValue, sec.line);
        }

        // The constructor proper.
        let entry = self.b.current_pos();
        let name = if chained {
            sec_ctor_into_sub_name(&cd.name, idx)
        } else {
            sec_ctor_sub_name(&cd.name, idx)
        };
        let name_idx = self.b.add_name(&name);
        self.b.add_sub_entry(name_idx, entry);

        let mut sc = Scope::new();
        // The into form takes the instance first; the extending form binds
        // `this` only once the delegated constructor has built it.
        let this_slot =
            chained.then(|| sc.declare_obj("this", Type::Obj, false, Some(cd.name.clone())));
        for p in &sec.params {
            sc.declare_obj(&p.name, p.ty, false, p.class.clone());
        }
        for i in (0..n + usize::from(chained)).rev() {
            self.b.emit(Op::SetSlot(i as u16), sec.line);
        }
        let defaults: Vec<Option<Expr>> = sec
            .params
            .iter()
            .enumerate()
            .map(|(i, p)| {
                p.default
                    .clone()
                    .filter(|d| self.needs_callee_frame(None, &sec.params[..i], d))
            })
            .collect();
        self.emit_callee_defaults(&mut sc, &sec.params, &defaults, sec.line)?;

        let meta = self.classes[&cd.name].clone();
        // Where the delegation goes:
        //
        // * no clause, or an empty `: super()` — the primary, with no
        //   arguments. This is the shape a class with no primary constructor
        //   has, and it is what makes its property initializers and `init`
        //   blocks run exactly once, before this body.
        // * `: this(…)` — the same selection a `C(args)` call site uses, so
        //   defaults are filled and named arguments reordered identically. A
        //   secondary that selected ITSELF would recurse forever, which Kotlin
        //   rejects outright.
        // * `: super(args)` — this secondary's own constructor of the primary's
        //   shape (`Class#$init$superN`, see [`CtorShape::secondary_super`]),
        //   which takes the secondary's parameters as they are — every default
        //   is filled above — and evaluates the superclass arguments against
        //   them. `None` for the argument list says "forward the parameters".
        let explicit_this = sec.deleg.as_ref().filter(|d| !d.is_super);
        let (target, params, args): (String, Vec<Param>, Option<Vec<Expr>>) =
            if super_delegation(sec).is_some() {
                let target = if chained {
                    sec_super_into_sub_name(&cd.name, idx)
                } else {
                    sec_super_init_sub_name(&cd.name, idx)
                };
                (target, sec.params.clone(), None)
            } else {
                // An enum's primary also takes the two `Enum` properties, which
                // every enum secondary carries as its trailing parameters (see
                // `thread_enum_props` in the parser); a secondary with no clause
                // forwards them, and nothing else, to it.
                let args: Vec<Expr> = match explicit_this {
                    Some(d) => d.args.clone(),
                    None if meta.is_enum => ["name", "ordinal"]
                        .map(|p| Expr::Named {
                            name: p.to_string(),
                            value: Box::new(Expr::Var(p.to_string())),
                        })
                        .to_vec(),
                    None => Vec::new(),
                };
                let (target_sec, params) = match explicit_this {
                    Some(_) => self.select_ctor(&sc, &meta, &args),
                    None => (
                        None,
                        meta.ctor_params.iter().map(|p| p.as_param()).collect(),
                    ),
                };
                if target_sec == Some(idx) {
                    return Err(format!(
                        "class {}: secondary constructor delegates to itself (line {})",
                        cd.name, sec.line
                    ));
                }
                let target = match (target_sec, chained) {
                    (Some(i), true) => sec_ctor_into_sub_name(&cd.name, i),
                    (Some(i), false) => sec_ctor_sub_name(&cd.name, i),
                    (None, true) => ctor_into_sub_name(&cd.name),
                    (None, false) => ctor_sub_name(&cd.name),
                };
                (target, params, Some(args))
            };
        self.cur_class = Some(cd.name.clone());
        let outer_boxed = std::mem::replace(&mut self.boxed_vars, shared_captures(&sec.body));
        let res: Result<(), String> = (|| {
            if let Some(this) = this_slot {
                self.b.emit(Op::GetSlot(this), sec.line);
            }
            match &args {
                Some(args) => {
                    let full =
                        self.expand_args(&format!("constructor {}", cd.name), None, &params, args)?;
                    for a in &full {
                        self.compile_expr(&mut sc, a)?;
                    }
                }
                None => {
                    for p in &params {
                        let slot = sc.slot(&p.name).expect("parameter bound above");
                        self.b.emit(Op::GetSlot(slot), sec.line);
                    }
                }
            }
            let tidx = self.b.add_name(&target);
            self.b.emit(
                Op::Call(tidx, (params.len() + usize::from(chained)) as u8),
                sec.line,
            );
            let this = match this_slot {
                // The into form ran over the instance it was handed.
                Some(this) => {
                    self.b.emit(Op::Pop, sec.line);
                    this
                }
                // The delegated constructor's result is the instance; bind it
                // as `this` so the body's property reads and writes resolve.
                None => {
                    let this = sc.declare_obj("this", Type::Obj, false, Some(cd.name.clone()));
                    self.b.emit(Op::SetSlot(this), sec.line);
                    this
                }
            };
            for s in &sec.body {
                self.compile_stmt(&mut sc, s)?;
            }
            // A constructor evaluates to the instance it built; the into form
            // leaves that to its caller.
            if chained {
                self.b.emit(Op::LoadUndef, sec.line);
            } else {
                self.b.emit(Op::GetSlot(this), sec.line);
            }
            Ok(())
        })();
        self.boxed_vars = outer_boxed;
        self.cur_class = None;
        res?;
        self.b.emit(Op::ReturnValue, sec.line);
        Ok(())
    }

    /// Whether the program declares a `toString()` override, which is what makes
    /// display route through the re-entrant [`KT_DISPLAY`] builtin instead of the
    /// VM-less `KT_TO_STRING` extension op.
    fn has_tostring_override(&self) -> bool {
        self.method_index
            .get("toString")
            .is_some_and(|t| !t.is_empty())
    }

    /// Publish each overriding class's `toString()` subroutine to the runtime, so
    /// [`KT_DISPLAY`] can invoke it for a receiver whose class is only known
    /// there. Emitted once, before `main`, and only when an override exists.
    fn emit_tostring_registry(&mut self) {
        if !self.has_tostring_override() {
            return;
        }
        self.emit_member_registry("toString", KT_TOSTRING_REG);
    }

    /// Publish each overriding class's `equals(Any?)` and `hashCode()` to the
    /// runtime, the same way [`Self::emit_tostring_registry`] publishes
    /// `toString`.
    ///
    /// These two are what `==` and every hash-based container consult, and both
    /// are silently wrong without the registry: `==` would run the built-in
    /// structural compare over a class whose author said otherwise, and a `Set`
    /// would fold an identity hash where the user supplied one.
    fn emit_equality_registry(&mut self) {
        // `compareTo` joins them for the same reason: `<` on a declaring class
        // resolves statically, but `sorted()`/`max()` reach the runtime with two
        // handles and no static type, and without the registry they ordered a
        // user `Comparable` by heap slot.
        for name in ["equals", "hashCode", "compareTo"] {
            if self.method_index.get(name).map_or(true, |t| t.is_empty()) {
                continue;
            }
            let op = match name {
                "equals" => KT_EQUALS_REG,
                "hashCode" => KT_HASH_REG,
                _ => KT_COMPARE_REG,
            };
            self.emit_member_registry(name, op);
        }
        // The iterator protocol, for an `Iterable` user object that reaches a
        // collection member with no static type (`b.let { it.toList() }`):
        // the host drains it through these (see `host::drain_user_iterable`).
        for name in ["iterator", "hasNext", "next"] {
            for (tag, owner) in self.method_index.get(name).cloned().unwrap_or_default() {
                let arity_ok = self.classes[&tag]
                    .methods
                    .get(name)
                    .is_some_and(|s| s.arity == 0);
                if !arity_ok {
                    continue;
                }
                let t = self.b.add_constant(Value::str(tag));
                self.b.emit(Op::LoadConst(t), 0);
                let n = self.b.add_constant(Value::str(name));
                self.b.emit(Op::LoadConst(n), 0);
                let sub = self.b.add_name(&method_sub_name(&owner, name));
                self.b.emit(Op::LoadInt(sub as i64), 0);
                self.b.emit(Op::Extended(KT_OPER_REG, 0), 0);
            }
        }
        // The arithmetic conventions, for an operand that reaches `+` with no
        // static type — a lambda parameter over a list of a user class.
        for name in ["plus", "minus", "times", "div", "rem"] {
            for (tag, owner) in self.method_index.get(name).cloned().unwrap_or_default() {
                let t = self.b.add_constant(Value::str(tag));
                self.b.emit(Op::LoadConst(t), 0);
                let n = self.b.add_constant(Value::str(name));
                self.b.emit(Op::LoadConst(n), 0);
                let sub = self.b.add_name(&method_sub_name(&owner, name));
                self.b.emit(Op::LoadInt(sub as i64), 0);
                self.b.emit(Op::Extended(KT_OPER_REG, 0), 0);
            }
        }
        // A user `Comparator` (`object : Comparator<T> { override fun compare(a,
        // b) … }`) reaches `sortedWith` and the sorted collections as a plain
        // handle, so its `compare` is published the same way.
        for (tag, owner) in self
            .method_index
            .get("compare")
            .cloned()
            .unwrap_or_default()
        {
            if !self.classes[&tag].mro.iter().any(|a| {
                self.classes
                    .get(a)
                    .is_some_and(|m| m.parents.iter().any(|p| p == "Comparator"))
            }) {
                continue;
            }
            let t = self.b.add_constant(Value::str(tag));
            self.b.emit(Op::LoadConst(t), 0);
            let n = self.b.add_constant(Value::str("compare"));
            self.b.emit(Op::LoadConst(n), 0);
            let sub = self.b.add_name(&method_sub_name(&owner, "compare"));
            self.b.emit(Op::LoadInt(sub as i64), 0);
            self.b.emit(Op::Extended(KT_OPER_REG, 0), 0);
        }
    }

    /// Emit one `tag → subroutine` publication per class that declares `name`.
    fn emit_member_registry(&mut self, name: &str, op: u16) {
        for (tag, owner) in self.method_index[name].clone() {
            let t = self.b.add_constant(Value::str(tag));
            self.b.emit(Op::LoadConst(t), 0);
            let sub = self.b.add_name(&method_sub_name(&owner, name));
            self.b.emit(Op::LoadInt(sub as i64), 0);
            self.b.emit(Op::Extended(op, 0), 0);
        }
    }

    /// Publish the getter frame of every non-`private` `lateinit` property, for
    /// each class that inherits it (in resolution order, so the most derived
    /// declaration registers first) and for the file facade: a read before the
    /// first write raises inside that getter on the JVM. See `KT_LATEINIT` arg 4.
    fn emit_lateinit_getters(&mut self, program: &Program) {
        let getter = |p: &str| {
            let mut cs = p.chars();
            match (cs.next(), p.strip_prefix("is")) {
                (_, Some(rest)) if rest.starts_with(|c: char| c.is_uppercase()) => p.to_string(),
                (Some(f), _) => format!("get{}{}", f.to_uppercase(), cs.as_str()),
                (None, _) => String::new(),
            }
        };
        let declared: HashMap<&str, Vec<(&str, u32)>> = program
            .classes
            .iter()
            .map(|c| {
                let props = c
                    .obj_props
                    .iter()
                    .filter_map(|p| Some((p.name.as_str(), p.lateinit_getter?)))
                    .collect();
                (c.name.as_str(), props)
            })
            .collect();
        let mut regs: Vec<(String, String, String, u32)> = Vec::new();
        let mut tags: Vec<&String> = self.classes.keys().collect();
        tags.sort();
        for tag in tags {
            for owner in &self.classes[tag].mro {
                for (name, line) in declared.get(owner.as_str()).into_iter().flatten() {
                    regs.push((format!("{tag}\0{name}"), owner.clone(), getter(name), *line));
                }
            }
        }
        for p in &program.props {
            if let Some(line) = p.lateinit_getter {
                regs.push((
                    format!("\0{}", p.name),
                    String::new(),
                    getter(&p.name),
                    line,
                ));
            }
        }
        for (key, class, method, line) in regs {
            for s in [key, class, method] {
                let k = self.b.add_constant(Value::str(s));
                self.b.emit(Op::LoadConst(k), 0);
            }
            self.b.emit(Op::LoadInt(i64::from(line)), 0);
            self.b.emit(Op::Extended(KT_LATEINIT, 4), 0);
        }
    }

    /// Publish every `enum` class tag, so the runtime can give its constants the
    /// `toString` and the ordering an enum has (see [`KT_ENUM_REG`]).
    fn emit_enum_registry(&mut self, program: &Program) {
        for cd in program.classes.iter().filter(|c| c.is_enum) {
            let t = self.b.add_constant(Value::str(cd.name.clone()));
            self.b.emit(Op::LoadConst(t), cd.line);
            self.b.emit(Op::Extended(KT_ENUM_REG, 0), cd.line);
        }
    }

    /// Lower a free function (`class` = `None`) or a class method (`class` =
    /// `Some(name)`, adding an implicit `this` in slot 0).
    fn compile_fun(&mut self, f: &FunDecl, class: Option<&str>) -> Result<(), String> {
        self.compile_fun_captured(f, class, &[], None)
    }

    /// The enclosing-frame bindings a local `fun` has to be handed, computed at
    /// its declaration — which is exactly where Kotlin's own scoping says its
    /// free names resolve.
    ///
    /// Two sources, and they are filtered differently:
    ///
    /// * The names the body itself MENTIONS (see [`mentioned_names`], the same
    ///   over-approximation a lambda's captures use), minus the ones the
    ///   function's own parameters bind — a parameter is not a free variable.
    /// * The captures of every local `fun` the body names, which this one is
    ///   the caller of and therefore has to supply. These are NOT filtered by
    ///   the parameter list: `fun a(k: Int) { b() }` where `b` closes over an
    ///   outer `k` still has to carry that outer `k`, and it rides under the
    ///   shadow key ([`cap_key`]) so `a`'s own `k` is untouched.
    ///
    /// The callee's captures are already transitively closed when this runs,
    /// because a local `fun` is only visible after its declaration — so one
    /// pass reaches a fixpoint.
    fn local_fun_caps(&self, sc: &Scope, lf: &FunDecl) -> Vec<LocalCap> {
        let mentioned = mentioned_names(&lf.body);
        let mut wanted: BTreeSet<&str> = BTreeSet::new();
        for n in &mentioned {
            if !lf.params.iter().any(|p| p.name == *n) && sc.map.contains_key(n.as_str()) {
                wanted.insert(n.as_str());
            }
            for c in self.local_caps.get(n).into_iter().flatten() {
                if sc.map.contains_key(c.name.as_str()) {
                    wanted.insert(c.name.as_str());
                }
            }
        }
        // Ordered by name: the push order at every call site and the bind order
        // in the body read the SAME list, but a hash set's iteration order is
        // not stable across runs and the two must agree for every lowering of
        // one program.
        wanted
            .into_iter()
            .filter_map(|n| sc.map.get_key_value(n))
            .map(|(n, b)| LocalCap {
                name: n.clone(),
                ty: b.ty,
                class: b.class.clone(),
                elem: b.elem,
                boxed: b.boxed,
                lateinit: b.lateinit,
                fn_recv: b.fn_recv,
            })
            .collect()
    }

    /// [`Compiler::compile_fun`] for a queued local `fun`: `caps` are the
    /// enclosing-frame bindings its body names, bound as trailing parameters
    /// after the declared ones (see [`LocalCap`]), and `class_ctx` is the user
    /// class whose members were in implicit scope where it was declared.
    fn compile_fun_captured(
        &mut self,
        f: &FunDecl,
        class: Option<&str>,
        caps: &[LocalCap],
        class_ctx: Option<&str>,
    ) -> Result<(), String> {
        let sub_name = match (class, &f.recv) {
            (Some(cls), _) => method_sub_name(cls, &f.name),
            (None, Some((recv, _, _))) => ext_sub_name(recv, &f.name),
            (None, None) => f.name.clone(),
        };
        self.lambda_ctx.push(LambdaCtx {
            class: class.map(|c| c.replace('.', "$")).unwrap_or_default(),
            method: unmangled(&f.name).to_string(),
            token: format!("fn:{sub_name}"),
            next: 0,
        });
        let r = self.compile_fun_captured_inner(f, class, caps, class_ctx);
        self.lambda_ctx.pop();
        r
    }

    fn compile_fun_captured_inner(
        &mut self,
        f: &FunDecl,
        class: Option<&str>,
        caps: &[LocalCap],
        class_ctx: Option<&str>,
    ) -> Result<(), String> {
        // A function that can recurse tests its depth on entry, so an
        // unbounded recursion raises `StackOverflowError` as on the JVM. The
        // test is the entry's one op; the `return` it takes while that error
        // unwinds is the stub just before the entry, which nothing falls into
        // (see `KT_DEPTH_GUARD`).
        let recursive = self.recursive.contains(unmangled(&f.name));
        if recursive {
            self.b.emit(Op::LoadUndef, f.line);
            self.b.emit(Op::ReturnValue, f.line);
        }
        let entry = self.b.current_pos();
        if recursive {
            self.b.emit(Op::Extended(KT_DEPTH_GUARD, 0), f.line);
        }
        let sub_name = match (class, &f.recv) {
            (Some(cls), _) => method_sub_name(cls, &f.name),
            (None, Some((recv, _, _))) => ext_sub_name(recv, &f.name),
            (None, None) => f.name.clone(),
        };
        let name_idx = self.b.add_name(&sub_name);
        self.b.add_sub_entry(name_idx, entry);

        let mut sc = Scope::new();
        let mut nslots = f.params.len();
        // A method receives `this` (the instance handle) as arg 0; an extension
        // receives its receiver there under the same name, which is what makes
        // `this` — and, for a user-class receiver, a bare property name — read
        // inside the body exactly as it does inside a method.
        if let Some(cls) = class {
            sc.declare_obj("this", Type::Obj, false, Some(cls.to_string()));
            nslots += 1;
        } else if let Some((_, ty, cls)) = &f.recv {
            sc.declare_obj("this", *ty, false, cls.clone());
            nslots += 1;
        }
        // Parameters occupy the following slots in declaration order. Kotlin
        // function parameters are read-only (`val`), so declared immutable.
        for p in &f.params {
            sc.declare_obj(&p.name, p.ty, false, p.class.clone());
            sc.set_written(&p.name, p.written.clone());
            // `fun f(b: Box<Int>)` — the annotation is the only place the width
            // of a read through `b` is written down; the caller's construction
            // site is on the other side of the call.
            if !p.type_args.is_empty() {
                sc.set_type_args(&p.name, p.type_args.clone());
            }
            if let Some(r) = &p.fn_recv {
                sc.set_fn_recv(&p.name, r.extra);
            }
        }
        // Then the synthesized captures, which the call site pushed after the
        // real arguments. A capture whose name one of the declared parameters
        // already spells is bound under the shadow key instead, so the
        // parameter keeps the bare name (see [`cap_key`]).
        for c in caps {
            let shadowed = f.params.iter().any(|p| p.name == c.name);
            let key = if shadowed {
                cap_key(&c.name)
            } else {
                c.name.clone()
            };
            sc.declare_full(&key, c.ty, c.boxed, c.class.clone(), c.elem);
            if c.boxed {
                sc.box_binding(&key);
            }
            if c.lateinit {
                sc.mark_lateinit(&key);
            }
            if let Some(extra) = c.fn_recv {
                sc.set_fn_recv(&key, extra);
            }
            nslots += 1;
        }
        // Bind args (stack top = last arg) into slots, deepest last.
        for i in (0..nslots).rev() {
            self.b.emit(Op::SetSlot(i as u16), f.line);
        }
        // An object expression's captures live in hidden fields; each member
        // binds them as locals of its own frame, so a read, a write and a
        // lambda's capture of one all take the ordinary slot paths (a shared
        // one through its heap cell).
        let caps = class
            .and_then(|c| self.classes.get(c))
            .map(|m| m.captures.clone())
            .unwrap_or_default();
        for cap in caps
            .iter()
            .filter(|c| !f.params.iter().any(|p| p.name == c.name))
        {
            self.b.emit(Op::GetSlot(0), f.line);
            let nidx = self.b.add_constant(Value::str(cap.name.clone()));
            self.b.emit(Op::LoadConst(nidx), f.line);
            self.b.emit(Op::Extended(KT_GETFIELD, 0), f.line);
            let slot = self.declare_capture(&mut sc, class.unwrap_or_default(), cap);
            self.b.emit(Op::SetSlot(slot), f.line);
        }

        // An extension on a user class puts that class's members in implicit
        // scope too — `fun Person.loud() = name.uppercase()` reads `this.name`.
        self.cur_class = class.map(|s| s.to_string()).or_else(|| {
            f.recv
                .as_ref()
                .and_then(|(_, _, c)| c.clone())
                .filter(|c| self.classes.contains_key(c))
        });
        // A local `fun` declares no receiver, so the line above leaves it with
        // no class context — but it captured the enclosing method's `this`, and
        // a bare field name only lowers to a read through `this` when the
        // owning class is known here.
        if let Some(cc) = class_ctx {
            self.cur_class = Some(cc.to_string());
        }
        // The frame is its own unwind boundary: an exception with no handler
        // inside it leaves the frame, and the caller's check resumes the walk.
        // A `return` likewise belongs to this frame, so an enclosing `try`'s
        // return path (from a lambda's definition site) must not capture it.
        self.push_unwind(UnwindKind::Frame);
        let outer_returns = std::mem::take(&mut self.finally_returns);
        let outer_exits = std::mem::take(&mut self.finally_exits);
        let outer_boxed = std::mem::replace(&mut self.boxed_vars, shared_captures(&f.body));
        // Local `fun` names belong to the body being lowered. The tables are
        // snapshotted rather than cleared, because a queued local `fun`'s own
        // body is compiled with the environment its declaration saw — which is
        // what the drain loop installs before calling here.
        let outer_locals = self.local_funs.clone();
        let outer_local_sigs = self.local_sigs.clone();
        let outer_local_caps = self.local_caps.clone();
        let outer_ret = self.cur_ret.replace(f.ret);
        let outer_reified = std::mem::replace(&mut self.cur_reified, f.reified.clone());
        let outer_nlr = self.nlr_target.replace((sub_name.clone(), f.ret));
        let outer_catch = std::mem::replace(
            &mut self.nlr_catch,
            has_nonlocal_return(&f.body).then(|| sub_name.clone()),
        );
        let owner = class.or(f.recv.as_ref().map(|(r, _, _)| r.as_str()));
        let defaults: Vec<Option<Expr>> = (0..f.params.len())
            .map(|i| self.callee_default(owner, f, i))
            .collect();
        let res: Result<(), String> = (|| {
            self.emit_callee_defaults(&mut sc, &f.params, &defaults, f.line)?;
            for s in &f.body {
                self.compile_stmt(&mut sc, s)?;
            }
            Ok(())
        })();
        self.cur_ret = outer_ret;
        self.cur_reified = outer_reified;
        self.nlr_target = outer_nlr;
        self.nlr_catch = outer_catch;
        self.local_funs = outer_locals;
        self.local_sigs = outer_local_sigs;
        self.local_caps = outer_local_caps;
        self.boxed_vars = outer_boxed;
        self.cur_class = None;
        self.finally_returns = outer_returns;
        self.finally_exits = outer_exits;
        let here = self.b.current_pos();
        self.pop_unwind_to(here);
        res?;
        // Fallthrough Unit return for `Unit` functions / a missing `return`.
        // `kotlin.Unit` itself, so the result is not `null` where it lands.
        self.b.emit(Op::Extended(KT_UNIT, 0), f.line);
        self.b.emit(Op::ReturnValue, f.line);
        Ok(())
    }

    // ── Exception unwinding (compile-time half) ────────────────────
    //
    // See the “Exception unwinding” section in [`crate::host`] for the protocol.
    // A statement boundary is the only point where the operand stack is known to
    // be balanced, so that is where the check goes; the handler's `KT_EXC_CUT`
    // mops up anything a *nested* abandoned expression left behind.

    /// Emit the post-statement pending test and the jump the innermost enclosing
    /// construct wants for it. A no-op in a program without a `try`.
    fn unwind_check(&mut self) {
        self.unwind_check_dropping(0);
    }

    /// [`Compiler::unwind_check`] at a point where `drop` values sit on the
    /// operand stack: they are popped on the unwind path so the jump leaves the
    /// stack balanced.
    ///
    /// The `drop == 1` form guards a binding store. Without it a raise while
    /// computing an initializer would still commit the resulting garbage to the
    /// `val`/`var` before control reached the handler, so a handler reading that
    /// binding would see `null` instead of its previous value.
    fn unwind_check_dropping(&mut self, drop: usize) {
        if !self.has_try {
            return;
        }
        self.b.emit(Op::CallBuiltin(KT_EXC_PENDING, 0), 0);
        let ok = self.b.emit(Op::JumpIfFalse(0), 0);
        for _ in 0..drop {
            self.b.emit(Op::Pop, 0);
        }
        match self.unwind.last().map(|f| f.kind) {
            // A `try` body or a loop body: jump forward to the construct's
            // exceptional exit, patched by whoever pushed the frame.
            Some(UnwindKind::Try) | Some(UnwindKind::Loop) => {
                let j = self.b.emit(Op::Jump(0), 0);
                self.unwind
                    .last_mut()
                    .expect("just matched a frame")
                    .jumps
                    .push(j);
            }
            // A `fun`/method/lambda body: return a placeholder immediately so the
            // frame is popped (`Op::ReturnValue` truncates the value stack to the
            // frame base, so the abandoned operands cost nothing). The caller's
            // own check resumes the walk.
            //
            // A function a lambda inside it non-locally returns from first asks
            // whether the unwind is that return, aimed at it — and if so ends
            // the walk here, returning the parked value.
            Some(UnwindKind::Frame) | None => {
                if let Some(target) = self.nlr_catch.clone() {
                    let t = self.b.add_constant(Value::str(target));
                    self.b.emit(Op::LoadConst(t), 0);
                    self.b.emit(Op::CallBuiltin(KT_NLR_MATCH, 1), 0);
                    let other = self.b.emit(Op::JumpIfFalse(0), 0);
                    self.b.emit(Op::CallBuiltin(KT_NLR_TAKE, 0), 0);
                    self.b.emit(Op::ReturnValue, 0);
                    let at = self.b.current_pos();
                    self.b.patch_jump(other, at);
                }
                self.b.emit(Op::LoadUndef, 0);
                self.b.emit(Op::ReturnValue, 0);
            }
        }
        let at = self.b.current_pos();
        self.b.patch_jump(ok, at);
    }

    fn push_unwind(&mut self, kind: UnwindKind) {
        self.unwind.push(UnwindFrame {
            kind,
            jumps: Vec::new(),
        });
    }

    /// Pop the innermost unwind frame and patch its collected jumps to `target`.
    fn pop_unwind_to(&mut self, target: usize) {
        if let Some(f) = self.unwind.pop() {
            for j in f.jumps {
                self.b.patch_jump(j, target);
            }
        }
    }

    // ── Statements (stack-neutral) ─────────────────────────────────

    /// Compile one statement, then — in a program that contains a `try` — the
    /// unwind check that carries an in-flight exception outward.
    fn compile_stmt(&mut self, sc: &mut Scope, s: &Stmt) -> Result<(), String> {
        self.compile_stmt_inner(sc, s)?;
        self.unwind_check();
        Ok(())
    }

    fn compile_stmt_inner(&mut self, sc: &mut Scope, s: &Stmt) -> Result<(), String> {
        self.mark_stmt_line(s.line);
        // In debug mode, a stack-neutral marker carrying this statement's source
        // line precedes the statement — the `--dap` hook reads it to decide
        // whether to stop here. `Op::Extended(KT_DBG_LINE, 0)` pushes nothing (the
        // host handler is a no-op on the value stack), so the balance invariant
        // holds.
        if self.debug && s.line != 0 {
            self.b.emit(Op::Extended(KT_DBG_LINE, 0), s.line);
        }
        match &s.kind {
            // A local `fun` emits no code here: it is registered under a unique
            // sub name and queued for emission after the enclosing body, so a
            // call to it — including a call from its own body — is an ordinary
            // direct `Op::Call`. Registration happens at the declaration's
            // position, which is where Kotlin makes the name visible.
            // The declaration was hoisted to the top level at parse time, so
            // nothing is left to emit here.
            StmtKind::Empty => {}
            StmtKind::LocalFun(lf) => {
                if lf.recv.is_some() {
                    return Err(format!(
                        "local fun {}: an extension receiver is only supported at the top level",
                        lf.name
                    ));
                }
                let caps = self.local_fun_caps(sc, lf);
                let id = self.local_funs_seen;
                self.local_funs_seen += 1;
                let sub = format!("{}$local${id}", lf.name);
                self.local_funs.insert(lf.name.clone(), sub.clone());
                // A local `fun mk() = V(9)` takes its class from the constructor
                // call it returns, as a top-level one does (see
                // [`infer_constructor_returns`]).
                let mut sig = FnSig::of(lf);
                if let Some(c) = constructor_return(lf, |n| self.classes.contains_key(n)) {
                    sig.ret = Type::Obj;
                    sig.ret_class = Some(c);
                }
                self.local_sigs.insert(lf.name.clone(), sig);
                self.local_caps.insert(lf.name.clone(), caps.clone());
                let mut decl = lf.clone();
                decl.name = sub;
                self.pending_local_funs.push(PendingLocalFun {
                    decl,
                    local_funs: self.local_funs.clone(),
                    local_sigs: self.local_sigs.clone(),
                    caps,
                    local_caps: self.local_caps.clone(),
                    class_ctx: self.cur_class.clone(),
                });
            }
            StmtKind::Let {
                name,
                ty,
                class: annotated_class,
                fn_params,
                fn_ret,
                fn_recv,
                type_args: annotated,
                init,
                mutable,
                lazy,
                delegated,
                written,
                init_written,
            } => {
                // A lambda held in a local is a value: it keeps its own frame
                // wherever it is called from.
                if let Expr::Lambda { body, .. } = init {
                    let nothing = ty.is_none()
                        && fn_ret.is_none()
                        && annotated_class.is_none()
                        && matches!(
                            body.last().map(|s| &s.kind),
                            Some(StmtKind::Expr(Expr::Throw(_)))
                        );
                    let frame = if nothing {
                        LambdaFrame::Class(name.clone())
                    } else {
                        LambdaFrame::Own
                    };
                    self.lambda_frame.insert(body.as_ptr() as usize, frame);
                }
                // `val xs: List<Long> = listOf(1)` is `listOf<Long>(1)`: the
                // annotation is the expected type the literal elements take.
                let written_elem = annotated_elem(annotated_class.as_deref(), annotated);
                let typed_init;
                let init = match init {
                    // `val b: UByte = 255u` — the literal takes the declared
                    // unsigned type.
                    Expr::Call {
                        name: lit,
                        args: lit_args,
                        line: l,
                    } if lit == UNSIGNED_LIT
                        && matches!(
                            annotated_class.as_deref(),
                            Some("UByte" | "UShort" | "UInt" | "ULong")
                        ) =>
                    {
                        let kind = annotated_class.clone().unwrap_or_default();
                        typed_init = Expr::Call {
                            name: lit.clone(),
                            args: vec![lit_args[0].clone(), Expr::Str(vec![StrExpr::Text(kind)])],
                            line: *l,
                        };
                        &typed_init
                    }
                    Expr::Call { name: b, .. }
                        if int_literal_conv(written_elem).is_some() && element_builder(b) =>
                    {
                        let elem = match written_elem {
                            Type::Byte => "Byte",
                            Type::Short => "Short",
                            _ => "Long",
                        };
                        typed_init = Expr::Call {
                            name: REIFY_CALL.to_string(),
                            args: vec![Expr::Str(vec![StrExpr::Text(elem.into())]), init.clone()],
                            line: 0,
                        };
                        &typed_init
                    }
                    _ => init,
                };
                // The initializer names the class where it can, and the
                // annotation stands in where it cannot. `= null` is the case
                // that needs it: `val l: List<Int>? = null` has to know `l` is a
                // `List` for `l.orEmpty()` to resolve, and nothing about the
                // value says so. The initializer wins where both speak, so a
                // `val x: List<Int> = mutableListOf()` keeps dispatching as the
                // ArrayList it is.
                let class = self
                    .infer_class(sc, init)
                    .or_else(|| annotated_class.clone());
                // Read the initializer's element type BEFORE lowering, while
                // the initializer expression is still in hand: it is what a
                // later `xs.map { … }` types its parameter from.
                let elem = match written_elem {
                    Type::Unknown => self.infer_elem(sc, init),
                    t => t,
                };
                // Likewise the TYPE ARGUMENTS, when the initializer constructs a
                // generic class: `val b = Box(65536)` binds `T` to `Int` for
                // every read of a `T`-typed member through `b`.
                //
                // A WRITTEN annotation wins: `val b: Box<Int> = mk()` states the
                // static type outright, and the initializer need not reveal it
                // (a call through an opaque `fun mk(): Box<Int>` does not).
                let type_args = if annotated.is_empty() {
                    self.gen_ty(sc, init).args
                } else {
                    annotated.clone()
                };
                // `val f: (Int) -> Int = { it * 2 }` — the annotation IS the
                // lambda's parameter list, so publish it the same way a
                // collection HOF publishes its element type.
                if !fn_params.is_empty() {
                    self.lambda_hint =
                        Some(fn_params.iter().map(|t| (*t, Type::Unknown)).collect());
                }
                if let (Some(r), Expr::Lambda { .. }) = (fn_recv, init) {
                    self.lambda_recv = Some((r.ty, r.class.clone()));
                    self.lambda_recv_it = r.extra == 1;
                }
                // `val x: Any = 1.0f` is an erased position as much as a list
                // element is: the declaration throws the width away, so the
                // value has to carry it. A `val x: Float` / `val x: Long` or an
                // unannotated one keeps the static type and needs no box — and
                // must not get one: a BOXED `Long` in a `Long`-typed slot reached
                // the integer division as a handle, and `x / 2` answered `0.0`.
                // Kotlin converts no number implicitly: a numeric declaration
                // takes only its own type (an integer literal adopting it where
                // it fits).
                let static_written = self.check_written_initializer(
                    sc,
                    written.as_ref(),
                    init_written.as_ref(),
                    init,
                )?;
                if let Some(t) = ty {
                    if let Some(actual) = self.num_mismatch(sc, *t, init) {
                        return Err(format!(
                            "initializer type mismatch: expected '{}', actual '{}'.",
                            num_label(*t),
                            num_label(actual)
                        ));
                    }
                }
                let it = match ty {
                    Some(t) if !boxes_width(*t) => self.compile_erased(sc, init)?,
                    _ => self.compile_expr(sc, init)?,
                };
                let mut vty = ty.unwrap_or(it);
                // A binding with a known class/container is a heap object.
                if class.is_some() {
                    vty = Type::Obj;
                }
                self.lambda_hint = None;
                // A `var` that a lambda in this frame writes to is stored in a
                // one-element heap cell instead of directly in the slot, so the
                // closure's captured copy of the HANDLE still reaches the same
                // storage (see [`Binding::boxed`]).
                let boxed = *mutable && self.boxed_vars.contains(name);
                if boxed {
                    self.b.emit(Op::Extended(KT_LIST, 1), 0);
                }
                // `val x by lazy { … }`: the slot holds the unforced CELL, not
                // the value, so the thunk on the stack is wrapped rather than
                // called. Every read of the binding forces it below.
                if *lazy {
                    self.b.emit(Op::Extended(KT_LAZY_NEW, 0), 0);
                    vty = Type::Unknown;
                }
                // The slot's value is the delegate, not the property, so the
                // binding carries no useful static type — what a READ answers is
                // whatever `getValue` returns.
                if *delegated {
                    vty = Type::Unknown;
                }
                // The delegate's CLASS, which is what names the `getValue` /
                // `setValue` subroutine each access calls. Recorded on the
                // binding, exactly as a class property records it.
                let class = if *delegated {
                    // The class must declare `getValue`, not merely exist: the
                    // access below is a DIRECT call to its subroutine, and a
                    // class without one would fail as a missing sub long after
                    // the declaration that named it.
                    let dc = delegate_class_of(init).filter(|c| {
                        self.classes
                            .get(c)
                            .is_some_and(|m| m.methods.contains_key("getValue"))
                    });
                    // `Delegates.observable`/`vetoable` name no class — they are
                    // stdlib FACTORY calls — so the delegate they answer is one
                    // this frontend supplies and the accesses go through the
                    // host ops rather than a subroutine.
                    let map_valued = self.infer_class(sc, init).is_some_and(|c| is_map_class(&c));
                    if dc.is_none() && (is_observable_delegate(init) || map_valued) {
                        None
                    } else if dc.is_none() {
                        return Err(format!(
                            "local {name}: delegates to a value whose class is not a user \
                             class declaring `operator fun getValue`; only that form of \
                             `by` is supported (besides `by lazy`)"
                        ));
                    } else {
                        dc
                    }
                } else {
                    class
                };
                let slot = sc.declare_full(name, vty, *mutable, class, elem);
                sc.set_written(name, static_written);
                if let Some(ann) = annotated_class
                    .clone()
                    .filter(|c| self.classes.contains_key(c))
                {
                    sc.set_declared(name, ann);
                }
                if !type_args.is_empty() {
                    sc.set_type_args(name, type_args);
                }
                if *lazy {
                    sc.mark_lazy(name);
                }
                // A delegated local holds the DELEGATE; every read below is a
                // `getValue` on it and every write a `setValue`.
                if *delegated {
                    sc.mark_delegated(name);
                }
                if let Some(r) = fn_ret {
                    sc.set_fn_ret(name, *r);
                }
                if let Some(r) = fn_recv {
                    sc.set_fn_recv(name, r.extra);
                }
                if boxed {
                    sc.box_binding(name);
                }
                // `lateinit var x: T` holds the unset marker until its first
                // write, and every read checks for it.
                if matches!(init, Expr::LateinitUnset) {
                    sc.mark_lateinit(name);
                }
                // A raise inside the initializer must not commit its garbage
                // result to the new binding.
                self.unwind_check_dropping(1);
                self.b.emit(Op::SetSlot(slot), 0);
            }
            StmtKind::Assign { name, op, value } => {
                // A `val` (write-once) binding cannot be reassigned — Kotlin
                // reports this at compile time.
                if sc.is_mutable(name) == Some(false) {
                    // …but `val c = mutableListOf(1); c += 2` is not a
                    // reassignment. It is the `plusAssign` convention, which
                    // MUTATES the object the name is bound to and leaves the
                    // binding itself alone (see `operator_assign_fn`).
                    if self.compile_val_assign_op(sc, &Expr::Var(name.clone()), op, value)? {
                        return Ok(());
                    }
                    return Err(format!("val cannot be reassigned: {name}"));
                }
                // A delegated local: the slot holds the delegate, so the write
                // is `delegate.setValue(null, null, value)` and the compound
                // form reads through `getValue` first.
                if let Some(slot) = sc.slot(name).filter(|_| sc.is_delegated(name)) {
                    let full = match op {
                        None => value.clone(),
                        Some(binop) => Expr::Binary {
                            op: *binop,
                            l: Box::new(Expr::Var(name.clone())),
                            r: Box::new(value.clone()),
                        },
                    };
                    let dc = sc.class_of(name);
                    self.b.emit(Op::GetSlot(slot), 0);
                    self.emit_receiverless_delegate_args(name);
                    self.compile_expr(sc, &full)?;
                    self.emit_delegate_set(dc)?;
                    return Ok(());
                }
                // A numeric local takes only its own type, and a compound
                // assignment's result must be that type too: `b += 1` on a
                // `Byte` is an `Int`.
                if sc.slot(name).is_some() {
                    let want = sc.ty(name);
                    let actual = match op {
                        None => self.num_mismatch(sc, want, value),
                        Some(binop) if is_num_type(want) && arith_op(*binop) => self
                            .certain_num(sc, value)
                            .map(|u| promote_num(want, u))
                            .filter(|r| *r != want),
                        Some(_) => None,
                    };
                    if let Some(actual) = actual {
                        return Err(format!(
                            "assignment type mismatch: actual type is '{}', but '{}' was expected.",
                            num_label(actual),
                            num_label(want)
                        ));
                    }
                }
                // A bare `name = …` that is not a local but is a property of the
                // enclosing class is an implicit-`this` field write.
                if sc.slot(name).is_none() {
                    if let Some(cls) = self.cur_class.clone() {
                        if self
                            .classes
                            .get(&cls)
                            .is_some_and(|m| m.prop(name).is_some())
                        {
                            return self.compile_set_member(
                                sc,
                                &Expr::Var("this".into()),
                                name,
                                op,
                                value,
                            );
                        }
                    }
                    // A property of an enclosing class, from an `inner class`.
                    if let Some(recv) = self.outer_receiver(sc, |m| m.prop(name).is_some()) {
                        return self.compile_set_member(sc, &recv, name, op, value);
                    }
                    // A companion property named without a qualifier from inside
                    // the owning class (`companion object { var count = 0 }` and
                    // `init { count++ }`): the write goes to the companion
                    // singleton, as the read of the same name does.
                    if let Some(comp) = self
                        .cur_class
                        .clone()
                        .and_then(|c| self.companion_of(&c))
                        .filter(|c| self.classes[c].prop(name).is_some())
                    {
                        return self.compile_set_member(sc, &Expr::Var(comp), name, op, value);
                    }
                }
                // A top-level `var`.
                if sc.slot(name).is_none() {
                    if let Some(p) = self.globals.get(name).cloned() {
                        if !p.mutable {
                            let recv = Expr::Var(name.clone());
                            if self.compile_val_assign_op(sc, &recv, op, value)? {
                                return Ok(());
                            }
                            return Err(format!("val cannot be reassigned: {name}"));
                        }
                        let full = match op {
                            None => value.clone(),
                            Some(binop) => Expr::Binary {
                                op: *binop,
                                l: Box::new(Expr::Var(name.clone())),
                                r: Box::new(value.clone()),
                            },
                        };
                        let g = self.b.add_name(name);
                        // A delegated top-level property: the global holds the
                        // delegate, and the write is its `setValue(null,
                        // property, value)`.
                        if p.delegate.is_some() {
                            self.b.emit(Op::GetVar(g), 0);
                            self.emit_receiverless_delegate_args(name);
                            self.compile_expr(sc, &full)?;
                            return self.emit_delegate_set(p.delegate);
                        }
                        self.compile_expr(sc, &full)?;
                        self.b.emit(Op::SetVar(g), 0);
                        return Ok(());
                    }
                }
                let slot = sc
                    .slot(name)
                    .ok_or_else(|| format!("unresolved reference: {name}"))?;
                // A reassignment that does not agree with the recorded type
                // arguments drops them. Well-typed Kotlin fixes a `var`'s type
                // arguments at its declaration and cannot change them, so this
                // fires only where the frontend resolved one side and not the
                // other — and an unresolved argument is the conservative answer
                // (it narrows nothing) where a stale one would not be.
                let assigned = sc.type_args_of(name);
                if !assigned.is_empty() && self.gen_ty(sc, value).args != assigned {
                    sc.set_type_args(name, Vec::new());
                }
                // A boxed `var` is written through its cell: the slot itself
                // holds the handle and never changes.
                if sc.is_boxed(name) {
                    let full = match op {
                        None => value.clone(),
                        Some(binop) => Expr::Binary {
                            op: *binop,
                            l: Box::new(Expr::Var(name.clone())),
                            r: Box::new(value.clone()),
                        },
                    };
                    self.b.emit(Op::GetSlot(slot), 0);
                    self.b.emit(Op::LoadInt(0), 0);
                    self.compile_expr(sc, &full)?;
                    self.b.emit(Op::CallBuiltin(KT_INDEX_SET_VM, 3), 0);
                    self.b.emit(Op::Pop, 0);
                    return Ok(());
                }
                match op {
                    None => {
                        self.compile_expr(sc, value)?;
                    }
                    Some(binop) => {
                        // `x op= v` == `x = x op v`.
                        let lhs = Expr::Var(name.clone());
                        let expr = Expr::Binary {
                            op: *binop,
                            l: Box::new(lhs),
                            r: Box::new(value.clone()),
                        };
                        self.compile_expr(sc, &expr)?;
                    }
                }
                // As with a `val` initializer: a raise mid-value must leave the
                // variable's previous value intact (`acc += 10 / 0`).
                self.unwind_check_dropping(1);
                self.b.emit(Op::SetSlot(slot), 0);
            }
            StmtKind::SetMember {
                recv,
                name,
                op,
                value,
            } => {
                if op.is_none() {
                    self.check_projected_assign(sc, recv, name, value)?;
                }
                self.compile_set_member(sc, recv, name, op, value)?
            }
            StmtKind::SetIndex {
                recv,
                index,
                op,
                value,
            } => {
                if op.is_none() {
                    self.check_projected_call(sc, recv, "set", 2, true)?;
                }
                match self.collection_delegate(sc, recv, "set") {
                    Some(field) => self.compile_set_index(sc, &field, index, op, value)?,
                    None => self.compile_set_index(sc, recv, index, op, value)?,
                }
            }
            StmtKind::Destructure { names, init } => self.compile_destructure(sc, names, init)?,
            StmtKind::Return(e) => {
                match e {
                    Some(e) => {
                        // A value returned into a position that is not declared
                        // `Float` leaves the frame with its static type behind
                        // it, so the width goes in the box.
                        match self.cur_ret {
                            Some(Type::Float) => {
                                self.compile_expr(sc, e)?;
                            }
                            _ => {
                                self.compile_erased(sc, e)?;
                            }
                        }
                    }
                    None => {
                        self.b.emit(Op::Extended(KT_UNIT, 0), 0);
                    }
                }
                // `return xs.map { if (…) return … }` — a lambda in the
                // returned expression may have non-locally returned from THIS
                // function, and its value, not the half-computed one, is the
                // answer. The frame's own check claims it.
                if self.nlr_catch.is_some() {
                    self.unwind_check_dropping(1);
                }
                // Inside a `try` that owns a `finally`, the finalizer must run
                // before the frame is left: park the value and jump to that
                // `try`'s return path, which runs the `finally` (and any outer
                // one) and then returns.
                match self.finally_returns.last().map(|f| f.slot) {
                    Some(slot) => {
                        self.b.emit(Op::SetSlot(slot), 0);
                        let j = self.b.emit(Op::Jump(0), 0);
                        self.finally_returns
                            .last_mut()
                            .expect("just matched a frame")
                            .jumps
                            .push(j);
                    }
                    None => {
                        self.b.emit(Op::ReturnValue, 0);
                    }
                }
            }
            // `while (cond) { … }`, lowered **rotated**: the test is emitted
            // once as an entry guard and once at the bottom, so the loop closes
            // with a *conditional* backward branch rather than an unconditional
            // `Jump` back to a test at the top.
            //
            // That shape is what fusevm's tracing JIT needs: it closes a trace
            // only on a conditional backward branch. Emitted the other way,
            // `kotlin --tiers` reported `trace-eligible=true traced=false` and
            // `reaches native code false` for every loop kotlinrs produced, so
            // the hottest shape a Kotlin program has stayed in the interpreter
            // however hot it got. Rotation costs one copy of the condition's
            // code and saves one jump per iteration; the evaluation count is
            // unchanged, since a top-test loop runs the test n + 1 times for n
            // iterations and so does this.
            //
            // Every other loop form below is rotated the same way.
            StmtKind::While { cond, body, label } => {
                self.compile_expr(sc, cond)?;
                let jf = self.b.emit(Op::JumpIfFalse(0), 0);
                self.loops.push(LoopCtx {
                    label: label.clone(),
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                // A raise inside the body (or in the entry condition just
                // evaluated) leaves the loop; the check after the loop statement
                // carries it further out.
                self.push_unwind(UnwindKind::Loop);
                self.unwind_check();
                let top = self.b.current_pos();
                let mark = sc.enter();
                for s in body {
                    self.compile_stmt(sc, s)?;
                }
                sc.exit(mark);
                let ctx = self.loops.pop().unwrap();
                // `continue` re-tests the condition, which is now the bottom
                // copy of it.
                let test = self.b.current_pos();
                for j in &ctx.continues {
                    self.b.patch_jump(*j, test);
                }
                self.compile_expr(sc, cond)?;
                // A raise while evaluating the bottom test would otherwise take
                // the back edge on a garbage value and spin; the check drops the
                // condition's value and leaves the loop.
                self.unwind_check_dropping(1);
                self.b.emit(Op::JumpIfTrue(top), 0);
                let end = self.b.current_pos();
                self.b.patch_jump(jf, end);
                self.pop_unwind_to(end);
                for j in &ctx.breaks {
                    self.b.patch_jump(*j, end);
                }
            }
            // `do { … } while (cond)` — the body first, then the test as a
            // conditional backward branch. `continue` targets the *test*, not
            // the loop top, so the condition still runs on the iteration it
            // skipped out of.
            StmtKind::DoWhile { cond, body, label } => {
                let start = self.b.current_pos();
                self.loops.push(LoopCtx {
                    label: label.clone(),
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                self.push_unwind(UnwindKind::Loop);
                let mark = sc.enter();
                for s in body {
                    self.compile_stmt(sc, s)?;
                }
                sc.exit(mark);
                let ctx = self.loops.pop().unwrap();
                let test = self.b.current_pos();
                for j in &ctx.continues {
                    self.b.patch_jump(*j, test);
                }
                self.compile_expr(sc, cond)?;
                // A raise while evaluating the condition would otherwise take
                // the back edge on a garbage value and spin here forever, so the
                // check goes between the test and the branch and drops the
                // condition's value; it leaves the loop at `end`, where the
                // statement's own check carries the raise outward.
                self.unwind_check_dropping(1);
                self.b.emit(Op::JumpIfTrue(start), 0);
                let end = self.b.current_pos();
                self.pop_unwind_to(end);
                for j in &ctx.breaks {
                    self.b.patch_jump(*j, end);
                }
            }
            StmtKind::For {
                var,
                start,
                end,
                kind,
                step,
                body,
                label,
            } => {
                // `for (i in 0u until n)` walks a `UIntRange`, whose elements
                // are unsigned boxes the native counted loop cannot step.
                if self.unsigned_class(sc, start).is_some()
                    || self.unsigned_class(sc, end).is_some()
                {
                    let range = Expr::Range {
                        start: Box::new(start.clone()),
                        end: Box::new(end.clone()),
                        kind: *kind,
                    };
                    let iter = match step {
                        Some(by) => Expr::Step {
                            recv: Box::new(range),
                            by: Box::new(by.clone()),
                        },
                        None => range,
                    };
                    self.compile_for_in(sc, var, &[], &iter, body, label)?;
                } else {
                    self.compile_for(sc, var, start, end, *kind, step, body, label)?;
                }
            }
            StmtKind::ForIn {
                var,
                parts,
                iter,
                body,
                label,
            } => {
                // `for (x in obj)` over a user class: Kotlin's iterator
                // protocol — `obj.iterator()` then `hasNext()`/`next()` —
                // written out as the loop it is.
                if let Some(lowered) =
                    self.user_iterator_loop(sc, var, parts, iter, body, label, s.line)
                {
                    let mark = sc.enter();
                    let r = lowered.iter().try_for_each(|st| self.compile_stmt(sc, st));
                    sc.exit(mark);
                    r?;
                } else {
                    self.compile_for_in(sc, var, parts, iter, body, label)?;
                }
            }
            StmtKind::Break(label) => {
                let j = self.b.emit(Op::Jump(0), 0);
                self.route_loop_exit(j, true, label, s.line)?;
            }
            StmtKind::Continue(label) => {
                let j = self.b.emit(Op::Jump(0), 0);
                self.route_loop_exit(j, false, label, s.line)?;
            }
            StmtKind::If(ie) => {
                self.compile_if_stmt(sc, ie)?;
            }
            StmtKind::When(w) => {
                self.compile_when_stmt(sc, w)?;
            }
            StmtKind::Expr(e) => {
                // An `if`/`try` statement's value is discarded, so a `when` in
                // the tail of one of its branches is a statement too.
                let outer = self.tail_whens.len();
                tail_whens(std::slice::from_ref(s), &mut self.tail_whens);
                let res = self.compile_expr(sc, e);
                self.tail_whens.truncate(outer);
                res?;
                self.b.emit(Op::Pop, 0);
            }
        }
        Ok(())
    }

    /// Resolve the [`LoopCtx`] a `break`/`continue` targets: the innermost loop
    /// for a bare form, or the nearest enclosing loop carrying `label`. Errors if
    /// used outside a loop or the label is unknown (both Kotlin compile errors).
    /// The index in `self.loops` of the loop a `break`/`continue` targets: the
    /// nearest one carrying `label`, or the innermost when unlabeled.
    fn loop_index(&self, label: &Option<String>, line: u32) -> Result<usize, String> {
        match label {
            Some(l) => self
                .loops
                .iter()
                .rposition(|c| c.label.as_deref() == Some(l.as_str()))
                .ok_or_else(|| format!("unresolved label: {l} (line {line})")),
            None => self
                .loops
                .len()
                .checked_sub(1)
                .ok_or_else(|| format!("break/continue outside a loop (line {line})")),
        }
    }

    /// Send an emitted `break`/`continue` jump to its destination.
    ///
    /// Normally that is the target loop's own jump list. But when the exit
    /// leaves a `try` that owns a `finally`, the finalizer must run first, so
    /// the jump is parked on that `try` instead and [`Compiler::compile_try`]
    /// re-dispatches it after emitting a copy of the finalizer. The test is
    /// positional: a target loop opened BEFORE the `try` is outside it.
    fn route_loop_exit(
        &mut self,
        jump: usize,
        is_break: bool,
        label: &Option<String>,
        line: u32,
    ) -> Result<(), String> {
        let target = self.loop_index(label, line)?;
        if let Some(f) = self.finally_exits.last_mut() {
            if target < f.loops_at_entry {
                f.jumps.push((jump, is_break, label.clone()));
                return Ok(());
            }
        }
        let ctx = &mut self.loops[target];
        if is_break {
            ctx.breaks.push(jump);
        } else {
            ctx.continues.push(jump);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_for(
        &mut self,
        sc: &mut Scope,
        var: &str,
        start: &Expr,
        end: &Expr,
        kind: RangeKind,
        step: &Option<Expr>,
        body: &[Stmt],
        label: &Option<String>,
    ) -> Result<(), String> {
        // The loop variable and end/step temporaries live in the loop's own
        // scope: they drop when the loop ends and are invisible afterward.
        let mark = sc.enter();
        // Loop counter (Kotlin's `for` variable is read-only `val`; the
        // compiler-emitted increment writes the slot directly, bypassing the
        // user-facing `val` reassignment check).
        // A bound of either width makes a `LongRange`, and its variable a `Long`:
        // `for (i in 1L..n) i * 2_000_000_000` must not wrap at 32 bits.
        let var_ty = if self.infer(sc, start) == Type::Long || self.infer(sc, end) == Type::Long {
            Type::Long
        } else {
            Type::Int
        };
        let vslot = sc.declare(var, var_ty, false);
        self.compile_expr(sc, start)?;
        self.b.emit(Op::SetSlot(vslot), 0);
        let eslot = sc.temp();
        self.compile_expr(sc, end)?;
        self.b.emit(Op::SetSlot(eslot), 0);
        let sslot = if let Some(st) = step {
            let s = sc.temp();
            self.compile_expr(sc, st)?;
            self.b.emit(Op::SetSlot(s), 0);
            Some(s)
        } else {
            None
        };

        // Rotated: the counter test is emitted once as an entry guard and once
        // at the bottom as a conditional backward branch. See
        // the note on `while` in [`Compiler::compile_stmt_inner`]. Both copies
        // read slots, so neither can raise
        // and neither needs an unwind check of its own.
        self.emit_range_test(vslot, eslot, kind);
        let jf = self.b.emit(Op::JumpIfFalse(0), 0);

        self.loops.push(LoopCtx {
            label: label.clone(),
            breaks: Vec::new(),
            continues: Vec::new(),
        });
        self.push_unwind(UnwindKind::Loop);
        self.unwind_check();
        let top = self.b.current_pos();
        for s in body {
            self.compile_stmt(sc, s)?;
        }
        let ctx = self.loops.pop().unwrap();
        // `continue` skips the rest of the body but still advances the counter,
        // so it targets the increment section below.
        let cont_target = self.b.current_pos();
        for j in &ctx.continues {
            self.b.patch_jump(*j, cont_target);
        }

        // counter += step (or -= step for downTo).
        self.b.emit(Op::GetSlot(vslot), 0);
        match sslot {
            Some(s) => self.b.emit(Op::GetSlot(s), 0),
            None => self.b.emit(Op::LoadInt(1), 0),
        };
        self.b.emit(
            if kind == RangeKind::DownTo {
                Op::Sub
            } else {
                Op::Add
            },
            0,
        );
        self.b.emit(Op::SetSlot(vslot), 0);
        self.emit_range_test(vslot, eslot, kind);
        self.b.emit(Op::JumpIfTrue(top), 0);
        let done = self.b.current_pos();
        self.b.patch_jump(jf, done);
        self.pop_unwind_to(done);
        for j in &ctx.breaks {
            self.b.patch_jump(*j, done);
        }
        sc.exit(mark);
        Ok(())
    }

    /// The counted `for`'s bounds test — `counter <op> limit`, both read from
    /// their slots. Emitted twice per loop (entry guard and bottom branch), so
    /// it lives in one place.
    fn emit_range_test(&mut self, vslot: u16, eslot: u16, kind: RangeKind) {
        self.b.emit(Op::GetSlot(vslot), 0);
        self.b.emit(Op::GetSlot(eslot), 0);
        self.b.emit(
            match kind {
                RangeKind::Inclusive => Op::NumLe,
                RangeKind::Until => Op::NumLt,
                RangeKind::DownTo => Op::NumGe,
            },
            0,
        );
    }

    /// `for (v in iterable)` over a value — a `List`, an array, or a range held
    /// in a variable. The iterable is evaluated ONCE into a slot (Kotlin
    /// evaluates the header expression once), its length read once, and the loop
    /// then walks indices with native ops, fetching each element through
    /// `KT_ITER_GET`. Counted ranges never reach here; the parser routes those to
    /// [`Compiler::compile_for`], which needs no host call per iteration.
    fn compile_for_in(
        &mut self,
        sc: &mut Scope,
        var: &str,
        parts: &[String],
        iter: &Expr,
        body: &[Stmt],
        label: &Option<String>,
    ) -> Result<(), String> {
        // A class implementing a collection interface `by` a delegate iterates
        // as its delegate.
        if let Some(field) = self.collection_delegate(sc, iter, "iterator") {
            return self.compile_for_in(sc, var, parts, &field, body, label);
        }
        let mark = sc.enter();
        // Iterating a `String` yields `Char`s. The runtime element is an integer
        // code unit like every other kotlinrs `Char`, so the element type has to
        // be decided here — otherwise `println(c)` would print the code, not the
        // character.
        // Every other iterable takes its element type from the receiver, so a
        // `for` variable over `listOf(1, 2)` is an `Int` and arithmetic on it
        // narrows to 32 bits like Kotlin's.
        let elem_ty = if self.infer(sc, iter).is_str() {
            Type::Char
        } else {
            self.infer_elem(sc, iter)
        };
        // The iterable and the loop's index/length temporaries.
        let cslot = sc.temp();
        self.compile_expr(sc, iter)?;
        // A header the frontend cannot prove indexable may be a LAZY source —
        // a pipeline or an `iterator { … }` cursor — which the loop then pulls
        // one element per pass (`KT_ITER_SRC_LAZY` / `KT_ITER_PULL`), so the
        // source's side effects interleave with the body's as Kotlin's
        // iterator protocol does. A header that is known indexable keeps the
        // cheaper extension-op walk.
        let lazy = !self.indexable_header(sc, iter);
        if lazy {
            self.b.emit(Op::CallBuiltin(KT_ITER_SRC_LAZY, 1), 0);
        } else {
            self.b.emit(Op::CallBuiltin(KT_ITER_SRC, 1), 0);
        }
        self.b.emit(Op::SetSlot(cslot), 0);
        let nslot = sc.temp();
        self.b.emit(Op::GetSlot(cslot), 0);
        self.b.emit(Op::Extended(KT_ITER_SIZE, 0), 0);
        self.b.emit(Op::SetSlot(nslot), 0);
        let islot = sc.temp();
        self.b.emit(Op::LoadInt(0), 0);
        self.b.emit(Op::SetSlot(islot), 0);
        // The element binding is a `val` (Kotlin's `for` variable is read-only).
        // Iterating a list OF lists keeps the inner element type, so a nested
        // `for` types its own variable too.
        let inner = self.infer_elem(sc, iter);
        // The element's CLASS where the iterable names it, so a property read on
        // the loop variable resolves to its declared type.
        let elem_cls = self.infer_elem_class(sc, iter);
        let elem_ty = if elem_ty == Type::Unknown && elem_cls.is_some() {
            Type::Obj
        } else {
            elem_ty
        };
        let vslot = sc.declare_full(
            var,
            elem_ty,
            false,
            elem_cls,
            if elem_ty == Type::Unknown {
                inner
            } else {
                Type::Unknown
            },
        );

        // A collection the body may resize is tested with `KT_ITER_MORE`,
        // which raises `ConcurrentModificationException` as the JDK
        // iterator does; a string, an array or a range cannot change size and
        // keeps the native compare.
        let checked = !self.fixed_size_header(sc, iter);
        // The collection's modification count at the head, which the test
        // compares as the JDK iterator compares `modCount`.
        let mslot = sc.temp();
        if checked {
            self.b.emit(Op::GetSlot(cslot), 0);
            self.b.emit(Op::Extended(KT_MODCOUNT, 0), 0);
            self.b.emit(Op::SetSlot(mslot), 0);
        }
        // Rotated, like every other loop here: the index test guards the entry
        // and closes the loop as a conditional backward branch. See
        // the note on `while` in [`Compiler::compile_stmt_inner`].
        self.emit_loop_test(checked, cslot, islot, nslot, mslot);
        let jf = self.b.emit(Op::JumpIfFalse(0), 0);
        let top = self.b.current_pos();
        self.b.emit(Op::GetSlot(cslot), 0);
        self.b.emit(Op::GetSlot(islot), 0);
        let mut dry = None;
        if lazy {
            self.b.emit(Op::CallBuiltin(KT_ITER_PULL, 2), 0);
            self.b.emit(Op::Dup, 0);
            self.b.emit(Op::Extended(KT_ITER_END, 0), 0);
            dry = Some(self.b.emit(Op::JumpIfTrue(0), 0));
        } else {
            self.b.emit(Op::Extended(KT_ITER_GET, 0), 0);
        }
        self.b.emit(Op::SetSlot(vslot), 0);
        // `for ((k, v) in map)` — split the element into its components. This
        // runs per iteration, so the names are declared once (outside the loop
        // body's own scope) and only re-stored here.
        let part_slots: Vec<u16> = parts
            .iter()
            .map(|nm| sc.declare(nm, Type::Unknown, false))
            .collect();
        for (i, (nm, slot)) in parts.iter().zip(&part_slots).enumerate() {
            if nm == "_" {
                continue; // `_` discards the component
            }
            self.b.emit(Op::GetSlot(vslot), 0);
            let cidx = self
                .b
                .add_constant(Value::str(format!("component{}", i + 1)));
            self.b.emit(Op::LoadConst(cidx), 0);
            self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), 0);
            self.b.emit(Op::SetSlot(*slot), 0);
        }

        self.loops.push(LoopCtx {
            label: label.clone(),
            breaks: Vec::new(),
            continues: Vec::new(),
        });
        self.push_unwind(UnwindKind::Loop);
        self.unwind_check();
        for s in body {
            self.compile_stmt(sc, s)?;
        }
        let ctx = self.loops.pop().unwrap();
        let cont_target = self.b.current_pos();
        for j in &ctx.continues {
            self.b.patch_jump(*j, cont_target);
        }
        self.b.emit(Op::GetSlot(islot), 0);
        self.b.emit(Op::LoadInt(1), 0);
        self.b.emit(Op::Add, 0);
        self.b.emit(Op::SetSlot(islot), 0);
        self.emit_loop_test(checked, cslot, islot, nslot, mslot);
        self.b.emit(Op::JumpIfTrue(top), 0);
        // A lazy source that ran dry left the end marker on the stack.
        if let Some(dry) = dry {
            let over = self.b.emit(Op::Jump(0), 0);
            let at = self.b.current_pos();
            self.b.patch_jump(dry, at);
            self.b.emit(Op::Pop, 0);
            let after = self.b.current_pos();
            self.b.patch_jump(over, after);
        }
        let done = self.b.current_pos();
        self.b.patch_jump(jf, done);
        self.pop_unwind_to(done);
        for j in &ctx.breaks {
            self.b.patch_jump(*j, done);
        }
        sc.exit(mark);
        Ok(())
    }

    /// Whether a `for` header is statically a value the indexed walk handles
    /// without pulling — a `String`, an array, a range, a `List`/`Set`/`Map`
    /// or another eager container. Anything else may be a lazy source.
    fn indexable_header(&self, sc: &Scope, iter: &Expr) -> bool {
        // A lazy intermediate keeps its receiver's kind, so a chain is only as
        // indexable as its source: `gen().map { … }` over a function answering
        // a `Sequence` is lazy whatever a bare `map` is assumed to answer.
        if let Expr::MethodCall { recv, name, .. } = iter {
            if sequence_keeps_kind(name) && !self.indexable_header(sc, recv) {
                return false;
            }
        }
        if self.infer(sc, iter).is_str() || matches!(iter, Expr::Range { .. } | Expr::Step { .. }) {
            return true;
        }
        self.infer_class(sc, iter).is_some_and(|c| {
            is_array_class(&c)
                || matches!(
                    c.as_str(),
                    "List"
                        | "MutableList"
                        | "ArrayList"
                        | "Set"
                        | "MutableSet"
                        | "HashSet"
                        | "LinkedHashSet"
                        | "TreeSet"
                        | "Map"
                        | "MutableMap"
                        | "HashMap"
                        | "LinkedHashMap"
                        | "TreeMap"
                        | "Collection"
                        | "ArrayDeque"
                        | "IntRange"
                        | "LongRange"
                        | "CharRange"
                        | "IntProgression"
                        | "LongProgression"
                        | "CharProgression"
                        | "String"
                        | "StringBuilder"
                )
        })
    }

    /// `for (v in iterable)`'s bounds test — `index < length`, both read from
    /// their slots. Emitted twice per loop, for the reason
    /// [`Compiler::emit_range_test`] gives.
    /// The `for`-in loop test: [`Compiler::emit_index_test`], or
    /// `KT_ITER_MORE` over the iterable for a header that may be resized.
    fn emit_loop_test(&mut self, checked: bool, cslot: u16, islot: u16, nslot: u16, mslot: u16) {
        if !checked {
            return self.emit_index_test(islot, nslot);
        }
        self.b.emit(Op::GetSlot(cslot), 0);
        self.b.emit(Op::GetSlot(islot), 0);
        self.b.emit(Op::GetSlot(nslot), 0);
        self.b.emit(Op::GetSlot(mslot), 0);
        self.b.emit(Op::Extended(KT_ITER_MORE, 0), 0);
    }

    /// Whether a `for` header is statically a value whose size cannot change
    /// while the loop runs: a `String`, an array or a range.
    fn fixed_size_header(&self, sc: &Scope, iter: &Expr) -> bool {
        if self.infer(sc, iter).is_str() || matches!(iter, Expr::Range { .. } | Expr::Step { .. }) {
            return true;
        }
        self.infer_class(sc, iter).is_some_and(|c| {
            is_array_class(&c)
                || matches!(
                    c.as_str(),
                    "IntRange"
                        | "LongRange"
                        | "CharRange"
                        | "IntProgression"
                        | "LongProgression"
                        | "CharProgression"
                        | "String"
                )
        })
    }

    fn emit_index_test(&mut self, islot: u16, nslot: u16) {
        self.b.emit(Op::GetSlot(islot), 0);
        self.b.emit(Op::GetSlot(nslot), 0);
        self.b.emit(Op::NumLt, 0);
    }

    // ── Expressions (leave exactly one value) ──────────────────────

    fn compile_expr(&mut self, sc: &mut Scope, e: &Expr) -> Result<Type, String> {
        if let Expr::MethodCall {
            recv, name, args, ..
        } = e
        {
            self.check_projected_call(sc, recv, name, args.len(), false)?;
        }
        match e {
            // `super` is a receiver, never a value — `compile_member` takes it
            // before it can be compiled on its own, so reaching here means the
            // program wrote it somewhere Kotlin does not allow it either.
            Expr::Super { .. } => Err("`super` is not an expression".to_string()),
            Expr::Seq { binds, value } => {
                for (name, init) in binds {
                    let ty = self.compile_expr(sc, init)?;
                    let class = self.infer_class(sc, init);
                    let slot = sc.declare_obj(name, ty, false, class);
                    self.b.emit(Op::SetSlot(slot), 0);
                }
                self.compile_expr(sc, value)
            }
            // A named argument is bound by the callee (see [`bind_args`]).
            // Reaching here means it was written where no parameter names are
            // known — a stdlib member or a lambda invocation.
            Expr::Named { name, .. } => Err(format!(
                "named argument `{name}` is not supported for this callee"
            )),
            // A spread is expanded by the call that holds it (see
            // [`spread_concat`]); reaching here means that call takes no
            // `vararg`, which Kotlin rejects too.
            Expr::Spread(_) => {
                Err("the spread operator `*` needs a `vararg` parameter to pass into".to_string())
            }
            Expr::Int(n) => {
                self.b.emit(Op::LoadInt(*n), 0);
                Ok(Type::Int)
            }
            Expr::Long(n) => {
                self.b.emit(Op::LoadInt(*n), 0);
                Ok(Type::Long)
            }
            Expr::Float(f) => {
                self.b.emit(Op::LoadFloat(*f), 0);
                Ok(Type::Double)
            }
            // The lexer already rounded the digits to 32 bits, so the constant
            // loaded here is what a `float` register would hold and no
            // narrowing op is needed at the literal.
            Expr::Float32(f) => {
                self.b.emit(Op::LoadFloat(*f), 0);
                Ok(Type::Float)
            }
            Expr::Bool(b) => {
                self.b
                    .emit(if *b { Op::LoadTrue } else { Op::LoadFalse }, 0);
                Ok(Type::Boolean)
            }
            // A `Char` is a runtime type of its own (`crate::host::CHAR_TAG`),
            // not an `Int` the static type happens to call a character, so the
            // literal loads the char value itself.
            Expr::Char(c) => {
                let idx = self.b.add_constant(crate::host::char_of(*c));
                self.b.emit(Op::LoadConst(idx), 0);
                Ok(Type::Char)
            }
            // Kotlin `null` is fusevm `Undef`.
            Expr::Null => {
                self.b.emit(Op::LoadUndef, 0);
                Ok(Type::Unknown)
            }
            Expr::LateinitUnset => {
                self.b.emit(Op::Extended(KT_LATEINIT, 0), 0);
                Ok(Type::Unknown)
            }
            Expr::Str(parts) => {
                self.compile_str(sc, parts)?;
                Ok(Type::String)
            }
            Expr::Var(name) => {
                if let Some(slot) = sc.slot(name) {
                    self.b.emit(Op::GetSlot(slot), 0);
                    // A boxed `var` holds a one-element cell; the value is
                    // element 0 of it.
                    if sc.is_boxed(name) {
                        self.b.emit(Op::LoadInt(0), 0);
                        self.b.emit(Op::CallBuiltin(KT_INDEX_GET_VM, 2), 0);
                    }
                    // A `by lazy` local holds a cell too, and reading it is what
                    // runs the thunk — the first read only.
                    if sc.is_lazy(name) {
                        self.b.emit(Op::CallBuiltin(KT_LAZY_GET, 0), 0);
                    }
                    if sc.is_lateinit(name) {
                        self.emit_lateinit_check(name, 0);
                    }
                    // A delegated local holds the DELEGATE, and reading it is
                    // `delegate.getValue(thisRef, property)`. Both arguments are
                    // null: a local has no receiver, and the `KProperty` a real
                    // one is handed carries only reflection this frontend has no
                    // value for.
                    if sc.is_delegated(name) {
                        self.emit_delegate_get(sc.class_of(name), name)?;
                    }
                    return Ok(sc.ty(name));
                }
                // Implicit `this`: a bare name that is a property of the class
                // whose method we're lowering resolves to `this.name`.
                if let Some(cls) = self.cur_class.clone() {
                    if self.classes.get(&cls).is_some_and(|m| {
                        m.prop(name).is_some() || m.methods.get(name).is_some_and(|s| s.arity == 0)
                    }) {
                        return self.compile_member(
                            sc,
                            &Expr::Var("this".into()),
                            name,
                            &[],
                            false,
                            0,
                        );
                    }
                }
                // Inside an `inner class`, a member of an enclosing class.
                if let Some(recv) = self.outer_receiver(sc, |m| {
                    m.prop(name).is_some() || m.methods.get(name).is_some_and(|s| s.arity == 0)
                }) {
                    return self.compile_member(sc, &recv, name, &[], false, 0);
                }
                // `this@Outer` — a qualified `this`.
                if let Some(label) = name.strip_prefix("this@") {
                    let recv = self
                        .this_label(sc, label)
                        .ok_or_else(|| format!("unresolved label: this@{label}"))?;
                    return self.compile_expr(sc, &recv);
                }
                // A companion property named without a qualifier from inside the
                // owning class — `companion object { val K = 7 }` makes `K`
                // visible to every member.
                if let Some(comp) = self
                    .cur_class
                    .clone()
                    .and_then(|c| self.companion_of(&c))
                    .filter(|c| self.classes[c].prop(name).is_some())
                {
                    return self.compile_member(sc, &Expr::Var(comp), name, &[], false, 0);
                }
                // A top-level property. Declared after the local lookup, so a
                // local of the same name shadows it as Kotlin's does.
                if let Some(p) = self.globals.get(name).cloned() {
                    let g = self.b.add_name(name);
                    self.b.emit(Op::GetVar(g), 0);
                    if p.lazy {
                        self.b.emit(Op::CallBuiltin(KT_LAZY_GET, 0), 0);
                    }
                    if p.delegate.is_some() {
                        self.emit_delegate_get(p.delegate, name)?;
                    }
                    if self.lateinit_globals.contains(name) {
                        self.emit_lateinit_check(&format!("\0{name}"), 0);
                    }
                    return Ok(p.ty);
                }
                // A bare reference to an `object` singleton loads its global.
                // A nested one is reached through its hoisted name, which is
                // what the global is keyed by.
                if let Some(obj) = self
                    .class_meta(name)
                    .filter(|m| m.is_object)
                    .map(|m| m.name.clone())
                {
                    let g = self.b.add_name(&obj);
                    self.b.emit(Op::GetVar(g), 0);
                    self.emit_object_first_use(&obj);
                    return Ok(Type::Obj);
                }
                // `kotlin.math.PI` / `.E`, in scope only under the import.
                if let Some(rt) = self.resolve_math_const(name) {
                    return self.compile_math_const(&rt, 0);
                }
                // Inside a receiver scope whose receiver is NOT a user class — a
                // `String`/`List`/range block from `run`/`apply`/`with`, or an
                // extension on one — a bare name is a member of that receiver:
                // `"abc".run { length }`. Restricted to that case so an
                // unresolved name inside a class method keeps its compile-time
                // diagnostic, where the member set IS statically known.
                if sc.slot("this").is_some() && self.cur_class.is_none() {
                    return self.compile_member(sc, &Expr::Var("this".into()), name, &[], false, 0);
                }
                // The `Unit` object. Its representation is the absent value; the
                // static type is what makes it display as `kotlin.Unit`.
                if name == "Unit" {
                    self.b.emit(Op::Extended(KT_UNIT, 0), 0);
                    return Ok(Type::Unit);
                }
                Err(format!("unresolved reference: {name}"))
            }
            Expr::Unary { op, expr } => {
                // `-x` is the `unaryMinus` convention and `!x` the `not` one, so
                // a class declaring either gets its own method rather than the
                // numeric/boolean instruction.
                let fname = match op {
                    UnOp::Neg => "unaryMinus",
                    UnOp::Not => "not",
                };
                if self.declares_operator(sc, expr, fname)
                    || (*op == UnOp::Neg && self.is_big(sc, expr))
                {
                    return self.compile_member(sc, expr, fname, &[], false, 0);
                }
                let t = self.compile_expr(sc, expr)?;
                match op {
                    UnOp::Neg => {
                        self.b.emit(Op::Negate, 0);
                        let ty = match t {
                            Type::Double => Type::Double,
                            // Negation is exact at every width, so the `f32`
                            // stays one and needs no narrowing op.
                            Type::Float => Type::Float,
                            Type::Long => Type::Long,
                            _ => Type::Int,
                        };
                        // `-Int.MIN_VALUE` is `Int.MIN_VALUE`: negation is the
                        // one unary operator that can leave the `Int` range.
                        if ty == Type::Int && is_int_width(t) {
                            self.emit_wrap32();
                        }
                        Ok(ty)
                    }
                    UnOp::Not => {
                        self.b.emit(Op::LogNot, 0);
                        Ok(Type::Boolean)
                    }
                }
            }
            Expr::Binary { op, l, r } => self.compile_binary(sc, *op, l, r),
            Expr::Call { name, args, line } => self.compile_call(sc, name, args, *line),
            Expr::Invoke { target, args, line } => self.compile_invoke(sc, target, args, *line),
            Expr::Member {
                recv,
                name,
                safe,
                line,
            } => self.compile_member(sc, recv, name, &[], *safe, *line),
            // `Sd.Circ(2)` — a CONSTRUCTION of a class declared inside `Sd`'s
            // body. Rewritten here rather than in `compile_member`, because
            // only the node shape says whether the name was CALLED: a bare
            // `Reg.Kind` is a qualifier for the member behind it (`Reg.Kind.A`)
            // and must not construct anything.
            Expr::MethodCall {
                recv,
                name,
                args,
                line,
                ..
            } if self.nests() && self.nested_ctor(recv, name).is_some() => {
                let target = self.nested_ctor(recv, name).expect("guarded above");
                let (args, line) = (args.clone(), *line);
                self.compile_call(sc, &target, &args, line)
            }
            // `outer.In(args)` — constructing an `inner class` on an instance
            // of its enclosing class, which becomes the hidden first argument.
            Expr::MethodCall {
                recv,
                name,
                args,
                line,
                ..
            } if self.nests() && self.inner_ctor(sc, recv, name).is_some() => {
                let target = self.inner_ctor(sc, recv, name).expect("guarded above");
                let mut full = vec![(**recv).clone()];
                full.extend(args.iter().cloned());
                self.outer_supplied = true;
                self.compile_call(sc, &target, &full, *line)
            }
            // `b.onClick()` — a CALL, with no arguments, of a property holding a
            // function. `compile_member` reads a zero-argument member as the
            // property itself (right for `b.onClick`), which yielded the closure
            // unevaluated here; the one-or-more-argument spelling was already a
            // field read followed by an invocation.
            Expr::MethodCall {
                recv,
                name,
                args,
                safe: false,
                line,
            } if args.is_empty() && self.is_fn_prop(sc, recv, name) => {
                let target = Expr::Member {
                    recv: recv.clone(),
                    name: name.clone(),
                    safe: false,
                    line: *line,
                };
                self.compile_invoke(sc, &target, &[], *line)
            }
            Expr::MethodCall {
                recv,
                name,
                args,
                safe,
                line,
            } => match self.long_element_args(sc, recv, name, args) {
                Some(widened) => self.compile_member(sc, recv, name, &widened, *safe, *line),
                None => self.compile_member(sc, recv, name, args, *safe, *line),
            },
            Expr::Elvis { left, right } => self.compile_elvis(sc, left, right),
            Expr::NotNull(inner) => {
                let t = self.compile_expr(sc, inner)?;
                self.b.emit(Op::Extended(KT_NOTNULL, 0), 0);
                Ok(t)
            }
            Expr::Index { recv, index, line } => {
                // `a[i]` is the `get` convention.
                if let Some(field) = self.collection_delegate(sc, recv, "get") {
                    let inner = Expr::Index {
                        recv: Box::new(field),
                        index: index.clone(),
                        line: *line,
                    };
                    return self.compile_expr(sc, &inner);
                }
                if self.declares_operator(sc, recv, "get") {
                    return self.compile_member(
                        sc,
                        recv,
                        "get",
                        std::slice::from_ref(index),
                        false,
                        *line,
                    );
                }
                let ty = self.index_elem_ty(sc, recv);
                self.compile_expr(sc, recv)?;
                // A `Float` INDEX can only be a `Map` key — a list indexes by
                // `Int` — and a hashed lookup asks `hashCode` first, so the
                // query has to be the same boxed shape the stored key is — a
                // `Map<Long, _>`'s `m[1]` asks with the `Long` `1`.
                let key = self.as_long_if(sc, index, self.map_kv(sc, recv).0);
                self.compile_erased(sc, &key)?;
                self.b.emit(Op::CallBuiltin(KT_INDEX_GET_VM, 2), *line);
                Ok(ty)
            }
            Expr::Pair { first, second } => {
                self.compile_erased(sc, first)?;
                self.compile_erased(sc, second)?;
                self.b.emit(Op::Extended(KT_PAIR, 0), 0);
                Ok(Type::Obj)
            }
            Expr::Range { start, end, kind } => {
                // `a..b` is the `rangeTo` convention. Only the `..` form is one:
                // `until`/`downTo` are ordinary infix functions, so a class
                // wanting those declares them by name and reaches them as
                // methods.
                if *kind == RangeKind::Inclusive && self.declares_operator(sc, start, "rangeTo") {
                    return self.compile_member(
                        sc,
                        start,
                        "rangeTo",
                        std::slice::from_ref(end),
                        false,
                        0,
                    );
                }
                // A `Float` or `Long` endpoint is boxed so the range keeps its
                // width: `1.0f..3.0f` is a `ClosedFloatRange` that renders and
                // hashes its endpoints as `Float`s, and `1L..3L` (or `1..3L`,
                // `Int.rangeTo(Long)`) a `LongRange` whose elements are `Long`s.
                // An `Int` endpoint stays bare — an `IntRange` reads it as a
                // plain number.
                for bound in [start, end] {
                    self.compile_erased(sc, bound)?;
                }
                self.b.emit(Op::Extended(KT_RANGE, range_form(*kind)), 0);
                Ok(Type::Obj)
            }
            Expr::Step { recv, by } => {
                self.compile_expr(sc, recv)?;
                self.compile_expr(sc, by)?;
                self.b.emit(Op::Extended(KT_RANGE_STEP, 0), 0);
                Ok(Type::Obj)
            }
            Expr::In {
                value,
                container,
                negated,
            } => {
                // `a in b` is the `contains` convention on the CONTAINER, with
                // the operands the other way round: it is `b.contains(a)`.
                if self.declares_operator(sc, container, "contains") {
                    self.compile_member(
                        sc,
                        container,
                        "contains",
                        std::slice::from_ref(value),
                        false,
                        0,
                    )?;
                    if *negated {
                        self.b.emit(Op::LogNot, 0);
                    }
                    return Ok(Type::Boolean);
                }
                // A class implementing a collection interface `by` a delegate.
                if let Some(field) = self.collection_delegate(sc, container, "contains") {
                    let inner = Expr::In {
                        value: value.clone(),
                        container: Box::new(field),
                        negated: *negated,
                    };
                    return self.compile_expr(sc, &inner);
                }
                // A user `Iterable` with no `contains` of its own: the
                // `Iterable.contains` extension over its elements.
                if let Some(drained) = self.drained_iterable(sc, container, "contains", 0) {
                    self.compile_member(
                        sc,
                        &drained,
                        "contains",
                        std::slice::from_ref(value),
                        false,
                        0,
                    )?;
                    if *negated {
                        self.b.emit(Op::LogNot, 0);
                    }
                    return Ok(Type::Boolean);
                }
                // Against a collection the test is `equals` on each element, and
                // a `Long` element is a box, so a `Long` value is boxed to match;
                // a range compares the number and takes it unboxed.
                let elements = self.infer_class(sc, container).is_some_and(|c| {
                    is_element_collection(&c) || is_map_class(&c) || is_array_class(&c)
                });
                if elements {
                    // `3 in xs` on a `Set<Long>` asks for the `Long` `3`; on a
                    // `Map<Long, _>` for that key.
                    let want = match self.map_kv(sc, container).0 {
                        Type::Unknown => self.infer_elem(sc, container),
                        key => key,
                    };
                    let value = &self.as_long_if(sc, value, want);
                    self.compile_erased(sc, value)?;
                    self.compile_expr(sc, container)?;
                    self.b.emit(Op::CallBuiltin(KT_IN_VM, 2), 0);
                } else {
                    // A value statically `Int` or `Long` selects a range's
                    // numeric `contains` overloads, which take either width; an
                    // erased one compares by `equals` against the elements (see
                    // `RangeObj::holds`). The flag is what tells `5 in 1L..10L`
                    // from `(5 as Any) in 1L..10L`.
                    let typed = matches!(self.infer(sc, value), Type::Int | Type::Long);
                    self.compile_expr(sc, value)?;
                    self.compile_expr(sc, container)?;
                    let flag = self.b.add_constant(Value::Bool(typed));
                    self.b.emit(Op::LoadConst(flag), 0);
                    self.b.emit(Op::CallBuiltin(KT_IN_VM, 3), 0);
                }
                if *negated {
                    self.b.emit(Op::LogNot, 0);
                }
                Ok(Type::Boolean)
            }
            // `x is T` / `x as T` / `T::class` where `T` is the enclosing
            // function's `reified` parameter: the type name is not a constant
            // here, it is whatever the CALL bound. See
            // [`crate::host::KT_REIFY`].
            Expr::Is {
                value,
                ty,
                negated,
                nullable,
            } if self.cur_reified.contains(ty) => {
                self.compile_erased(sc, value)?;
                self.b.emit(Op::Extended(KT_REIFIED, 0), 0);
                self.b.emit(Op::Extended(KT_IS, 0), 0);
                if *negated {
                    self.b.emit(Op::LogNot, 0);
                }
                Ok(Type::Boolean)
            }
            Expr::As {
                value,
                ty,
                safe,
                nullable,
                ..
            } if self.cur_reified.contains(ty) => {
                self.compile_erased(sc, value)?;
                self.b.emit(Op::Extended(KT_REIFIED, 0), 0);
                self.b.emit(
                    Op::Extended(KT_AS, u8::from(*safe) | (u8::from(*nullable) << 1)),
                    0,
                );
                Ok(Type::Unknown)
            }
            Expr::Is {
                value,
                ty,
                negated,
                nullable,
            } => {
                // The operand is BOXED when its static type is one the runtime
                // cannot tell apart on its own, because that is exactly what
                // `is Long` and `is Float` ask about. Without it `1L is Long`
                // reaches a bare `Value::Int` and answers for an `Int`.
                self.compile_erased(sc, value)?;
                let nidx = self.b.add_constant(Value::str(self.canon_class(ty)));
                self.b.emit(Op::LoadConst(nidx), 0);
                // The operand says whether the tested type was written `T?`,
                // which is the only thing that decides a null operand's answer.
                self.b.emit(Op::Extended(KT_IS, u8::from(*nullable)), 0);
                if *negated {
                    self.b.emit(Op::LogNot, 0);
                }
                Ok(Type::Boolean)
            }
            // `x as T` — the value passes through unchanged; what the cast
            // supplies is the STATIC type `T`, which is what decides integer
            // width and `/` dispatch from here on. The runtime op only enforces
            // the check (throw for `as`, null for `as?`).
            Expr::As {
                value,
                ty,
                safe,
                nullable,
                ..
            } => {
                // A cast to a type that keeps no width — `1L as Any` — is an
                // erased position: the value leaves with the cast's static type
                // and its own is gone. A cast that KEEPS the width (`x as Long`)
                // needs no box, and taking one would put the native path behind
                // a heap object.
                match cast_type(ty, *safe, *nullable) {
                    Type::Long | Type::Float => {
                        self.compile_expr(sc, value)?;
                    }
                    _ => {
                        self.compile_erased(sc, value)?;
                    }
                }
                let nidx = self.b.add_constant(Value::str(self.canon_class(ty)));
                self.b.emit(Op::LoadConst(nidx), 0);
                self.b.emit(
                    Op::Extended(KT_AS, u8::from(*safe) | (u8::from(*nullable) << 1)),
                    0,
                );
                Ok(cast_type(ty, *safe, *nullable))
            }
            Expr::IncDec {
                target,
                inc,
                prefix,
            } => self.compile_incdec(sc, target, *inc, *prefix),
            Expr::Lambda {
                params,
                body,
                catch_tag,
            } => self.compile_lambda(sc, params, body, catch_tag.as_deref()),
            Expr::FunRef { recv, name, line } => {
                self.compile_fun_ref(sc, recv.as_deref(), name, *line)
            }
            Expr::If(ie) => self.compile_if(sc, ie),
            Expr::When(w) => self.compile_when(sc, w),
            Expr::Try(t) => self.compile_try(sc, t),
            // `return`/`break`/`continue` as an operand: the jump is the whole
            // effect, and the placeholder after it keeps the stack balanced for
            // the code that is never reached.
            Expr::Jump(s) => {
                self.compile_stmt(sc, s)?;
                self.b.emit(Op::LoadUndef, 0);
                Ok(Type::Unknown)
            }
            Expr::Throw(e) => {
                self.compile_expr(sc, e)?;
                self.b.emit(Op::CallBuiltin(KT_EXC_THROW, 1), 0);
                // The builtin leaves a placeholder so the expression is stack-
                // balanced; nothing observes it, because the enclosing
                // statement's unwind check jumps before the value is used.
                Ok(Type::Unknown)
            }
        }
    }

    /// Lower `try { … } catch (e: T) { … }* [finally { … }]` as a value.
    ///
    /// The shape, in order:
    ///
    /// ```text
    ///   depth = KT_EXC_DEPTH        ; operand-stack depth at entry
    ///   <body>              -> res  ; unwind checks inside jump to `dispatch`
    ///   Jump fin
    /// dispatch:                     ; exceptional exit — `res` is null
    ///   KT_EXC_CUT(depth)           ; drop what the abandoned statement pushed
    ///   <catch arms>        -> res  ; each arm: KT_EXC_MATCH, then KT_EXC_TAKE
    /// fin:
    ///   KT_EXC_STASH                ; park any still-in-flight exception …
    ///   <finally>                   ; … so the finalizer runs to completion …
    ///   KT_EXC_UNSTASH              ; … then resume unwinding it
    ///   load res
    /// ```
    ///
    /// The result travels in a synthetic local rather than on the operand stack
    /// because the exceptional path enters at `dispatch` from an arbitrary
    /// statement boundary inside the body, where nothing has been pushed.
    ///
    /// The handler arms run under their own unwind frame targeting `fin`, so an
    /// exception thrown *by* a handler still runs the `finally` before
    /// propagating — the JVM's ordering. The `finally` body is emitted once, on
    /// the single path both exits converge to.
    fn compile_try(&mut self, sc: &mut Scope, t: &TryExpr) -> Result<Type, String> {
        // A `return`, `break` or `continue` that leaves a `try` owning a
        // `finally` all route the same way: park the jump, run the finalizer on
        // a dedicated copy, then resume the exit. See the return path and the
        // loop-exit path at the end of this function.
        let has_finally = !t.finally_body.is_empty();
        let mark = sc.enter();
        let res = sc.temp();
        let depth = sc.temp();
        if has_finally {
            let slot = sc.temp();
            self.finally_returns.push(FinallyReturn {
                slot,
                jumps: Vec::new(),
            });
            self.finally_exits.push(FinallyExit {
                loops_at_entry: self.loops.len(),
                jumps: Vec::new(),
            });
        }
        self.b.emit(Op::CallBuiltin(KT_EXC_DEPTH, 0), t.line);
        self.b.emit(Op::SetSlot(depth), t.line);

        // ── guarded body ──
        self.push_unwind(UnwindKind::Try);
        let body_ty = self.compile_block_value(sc, &t.body)?;
        self.b.emit(Op::SetSlot(res), 0);
        // The body's tail expression has no statement after it, so its own check
        // goes here — a raise in the last expression must still dispatch.
        self.unwind_check_dropping(0);
        let to_fin = self.b.emit(Op::Jump(0), 0);

        // ── handler dispatch ──
        let dispatch = self.b.current_pos();
        self.pop_unwind_to(dispatch);
        self.b.emit(Op::GetSlot(depth), 0);
        self.b.emit(Op::CallBuiltin(KT_EXC_CUT, 1), 0);
        self.b.emit(Op::Pop, 0);
        self.b.emit(Op::LoadUndef, 0);
        self.b.emit(Op::SetSlot(res), 0);

        self.push_unwind(UnwindKind::Try);
        let mut arm_ty: Option<Type> = None;
        let mut handled = Vec::new();
        for arm in &t.catches {
            let tidx = self.b.add_constant(Value::str(self.canon_class(&arm.ty)));
            self.b.emit(Op::LoadConst(tidx), 0);
            self.b.emit(Op::CallBuiltin(KT_EXC_MATCH, 1), 0);
            let next_arm = self.b.emit(Op::JumpIfFalse(0), 0);
            // Matched: claim the exception (so the handler body runs with
            // side-effecting builtins live again) and bind it.
            let amark = sc.enter();
            let slot = sc.declare_obj(&arm.name, Type::Obj, false, Some(arm.ty.clone()));
            self.b.emit(Op::CallBuiltin(KT_EXC_TAKE, 0), 0);
            self.b.emit(Op::SetSlot(slot), 0);
            let t_arm = self.compile_block_value(sc, &arm.body)?;
            arm_ty = Some(join_ty(arm_ty, t_arm));
            self.b.emit(Op::SetSlot(res), 0);
            self.unwind_check_dropping(0);
            sc.exit(amark);
            handled.push(self.b.emit(Op::Jump(0), 0));
            let next = self.b.current_pos();
            self.b.patch_jump(next_arm, next);
        }
        // Falling off the last arm leaves the exception in flight: unhandled
        // here, it keeps unwinding once the `finally` has run.

        // ── finally (both paths converge here) ──
        let fin = self.b.current_pos();
        self.pop_unwind_to(fin);
        self.b.patch_jump(to_fin, fin);
        for j in handled {
            self.b.patch_jump(j, fin);
        }
        let (pending_ret, pending_exit) = if has_finally {
            self.emit_finally(sc, &t.finally_body)?;
            // Both frames pop BEFORE their paths are emitted, so a parked exit
            // that is itself inside an enclosing `finally` re-parks there rather
            // than on this one.
            (self.finally_returns.pop(), self.finally_exits.pop())
        } else {
            (None, None)
        };
        self.b.emit(Op::GetSlot(res), 0);

        // ── return path ──
        // A `return` inside the body or a handler parked its value and jumped
        // here, so the finalizer runs on that path too. The `finally` body is
        // emitted a second time rather than shared through a subroutine: fusevm's
        // frames are for calls, not for local jumps, so a shared copy would need
        // a return address. Duplication is what `javac` itself does since `jsr`
        // was dropped.
        if let Some(ret) = pending_ret.filter(|r| !r.jumps.is_empty()) {
            let over = self.b.emit(Op::Jump(0), 0);
            let ret_path = self.b.current_pos();
            for j in ret.jumps {
                self.b.patch_jump(j, ret_path);
            }
            self.emit_finally(sc, &t.finally_body)?;
            self.b.emit(Op::GetSlot(ret.slot), 0);
            // An enclosing `try` with its own `finally` must run that one too, so
            // the value hops to its return path instead of leaving the frame.
            match self.finally_returns.last().map(|f| f.slot) {
                Some(outer) => {
                    self.b.emit(Op::SetSlot(outer), 0);
                    let j = self.b.emit(Op::Jump(0), 0);
                    self.finally_returns
                        .last_mut()
                        .expect("just matched a frame")
                        .jumps
                        .push(j);
                }
                None => {
                    self.b.emit(Op::ReturnValue, 0);
                }
            }
            let after = self.b.current_pos();
            self.b.patch_jump(over, after);
        }

        // ── loop-exit path ──
        // A `break`/`continue` whose target loop is outside this `try` parked
        // its jump; the finalizer runs here and the exit then resumes. Exits
        // sharing a target share one copy of the finalizer, so the common case
        // (a single `break`) emits it exactly once.
        if let Some(exit) = pending_exit.filter(|e| !e.jumps.is_empty()) {
            let over = self.b.emit(Op::Jump(0), 0);
            let mut groups: Vec<(bool, Option<String>, Vec<usize>)> = Vec::new();
            for (j, is_break, label) in exit.jumps {
                match groups
                    .iter_mut()
                    .find(|(b, l, _)| *b == is_break && *l == label)
                {
                    Some(g) => g.2.push(j),
                    None => groups.push((is_break, label, vec![j])),
                }
            }
            for (is_break, label, jumps) in groups {
                let path = self.b.current_pos();
                for j in jumps {
                    self.b.patch_jump(j, path);
                }
                self.emit_finally(sc, &t.finally_body)?;
                let resume = self.b.emit(Op::Jump(0), 0);
                self.route_loop_exit(resume, is_break, &label, t.line)?;
            }
            let after = self.b.current_pos();
            self.b.patch_jump(over, after);
        }
        sc.exit(mark);
        Ok(join_ty(arm_ty, body_ty))
    }

    /// Emit one copy of a `finally` body, bracketed by the stash/unstash pair
    /// that parks any in-flight exception across it — otherwise the finalizer's
    /// own statements would be suppressed (and immediately unwound) by the very
    /// exception it is cleaning up after. A raise inside the finalizer jumps
    /// straight to the unstash, which keeps the NEW exception and discards the
    /// parked one: the JVM's rule.
    fn emit_finally(&mut self, sc: &mut Scope, body: &[Stmt]) -> Result<(), String> {
        self.b.emit(Op::CallBuiltin(KT_EXC_STASH, 0), 0);
        self.b.emit(Op::Pop, 0);
        self.push_unwind(UnwindKind::Try);
        for s in body {
            self.compile_stmt(sc, s)?;
        }
        let unstash = self.b.current_pos();
        self.pop_unwind_to(unstash);
        self.b.emit(Op::CallBuiltin(KT_EXC_UNSTASH, 0), 0);
        self.b.emit(Op::Pop, 0);
        Ok(())
    }

    /// `x++` / `x--` / `++x` / `--x` in either statement or expression position.
    ///
    /// The update reuses the ordinary assignment lowering, so the increment
    /// covers a variable, a property, and an indexed element identically — and,
    /// as with `x += 1`, a non-variable target has its receiver evaluated twice.
    /// The distinction between the two forms is only WHICH value is left on the
    /// stack: a postfix increment saves the pre-update value into a temp and
    /// pushes that afterwards, a prefix one re-reads the target.
    fn compile_incdec(
        &mut self,
        sc: &mut Scope,
        target: &Expr,
        inc: bool,
        prefix: bool,
    ) -> Result<Type, String> {
        let ty = self.infer(sc, target);
        let op = if inc { BinOp::Add } else { BinOp::Sub };
        // `x++` is the `inc` convention, NOT `x = x + 1`: a class declaring
        // `operator fun inc()` is stepped by that method, and it need not agree
        // with any `plus` the class also declares.
        let step = if inc { "inc" } else { "dec" };
        let conv = self
            .declares_operator(sc, target, step)
            .then(|| Expr::MethodCall {
                recv: Box::new(target.clone()),
                name: step.to_string(),
                args: Vec::new(),
                safe: false,
                line: 0,
            });
        let mark = sc.enter();
        // Postfix yields the value from BEFORE the update, so capture it first.
        let saved = if prefix {
            None
        } else {
            self.compile_expr(sc, target)?;
            let slot = sc.temp();
            self.b.emit(Op::SetSlot(slot), 0);
            Some(slot)
        };
        // With an `inc`/`dec` convention the update is a plain `=` of the
        // method's result; without one it is the `+= 1` the primitive types use.
        // A `Byte`/`Short` steps through `inc()`/`dec()`, which narrow the sum
        // back to the type's width (`127` steps to `-128`).
        let (upd_op, upd_value) = match conv {
            Some(call) => (None, call),
            None if matches!(ty, Type::Byte | Type::Short) => (
                None,
                narrow_to(
                    Expr::Binary {
                        op,
                        l: Box::new(target.clone()),
                        r: Box::new(Expr::Int(1)),
                    },
                    ty,
                ),
            ),
            None => (Some(op), Expr::Int(1)),
        };
        let update = match target {
            Expr::Var(name) => StmtKind::Assign {
                name: name.clone(),
                op: upd_op,
                value: upd_value,
            },
            Expr::Member {
                recv,
                name,
                safe: false,
                ..
            } => StmtKind::SetMember {
                recv: (**recv).clone(),
                name: name.clone(),
                op: upd_op,
                value: upd_value,
            },
            Expr::Index { recv, index, .. } => StmtKind::SetIndex {
                recv: (**recv).clone(),
                index: (**index).clone(),
                op: upd_op,
                value: upd_value,
            },
            _ => {
                return Err("the operand of ++/-- must be a variable, property, or element".into())
            }
        };
        // `compile_stmt_inner`, not `compile_stmt`: this synthetic statement sits
        // mid-expression, where an unwind jump would strand the operands the
        // enclosing expression has already pushed. The enclosing statement's own
        // check picks up any exception the update raised.
        self.compile_stmt_inner(sc, &Stmt::new(0, update))?;
        match saved {
            Some(slot) => {
                self.b.emit(Op::GetSlot(slot), 0);
            }
            // Prefix: the value is the target AFTER the update, so re-read it.
            None => {
                self.compile_expr(sc, target)?;
            }
        }
        sc.exit(mark);
        Ok(ty)
    }

    /// Emit the ops that turn the top-of-stack value of static type `t` into its
    /// Kotlin `toString()` display form. `String` is already displayable;
    /// `Char` uses the char-coercion op; `Unit` becomes the literal
    /// `kotlin.Unit`; everything else routes through the generic coercion.
    fn emit_display(&mut self, t: Type) {
        match t {
            Type::String => {}
            Type::Char => {
                self.b.emit(Op::Extended(KT_CHR_STRING, 0), 0);
            }
            // A `Float` and a `Double` are the same bits here; only the width
            // the shortest-repr is taken at differs, and that is the whole
            // observable difference between `0.33333334` and
            // `0.3333333432674408`.
            Type::Float => {
                self.b.emit(Op::Extended(KT_F32_STR, 0), 0);
            }
            Type::Unit => {
                self.b.emit(Op::Pop, 0);
                let idx = self.b.add_constant(Value::str("kotlin.Unit"));
                self.b.emit(Op::LoadConst(idx), 0);
            }
            // A value that may be a class instance goes through the re-entrant
            // display builtin when the program declares a `toString()` override,
            // so the override is honoured for a receiver whose class is only
            // known at runtime — and for one nested inside a printed
            // collection. Every other program emits the single host op it did.
            Type::Obj | Type::Unknown if self.has_tostring_override() => {
                self.b.emit(Op::CallBuiltin(KT_DISPLAY, 1), 0);
            }
            _ => {
                self.b.emit(Op::Extended(KT_TO_STRING, 0), 0);
            }
        }
    }

    /// Elvis `left ?: right`: evaluate `left`; if it is `null`, discard it and
    /// yield `right`, otherwise keep `left`.
    fn compile_elvis(&mut self, sc: &mut Scope, left: &Expr, right: &Expr) -> Result<Type, String> {
        // `x?.let { println(it) } ?: other` — a scope block whose value is
        // `Unit` makes the left side NON-null whenever `x` is, but `Unit` and
        // `null` are one runtime value here. Decided by the receiver instead:
        // the right side runs exactly when `x` is null.
        if let Expr::MethodCall {
            recv,
            name,
            args,
            safe: true,
            line,
        } = left
        {
            let unit_block = matches!(name.as_str(), "let" | "run")
                && matches!(args.as_slice(), [Expr::Lambda { body, .. }]
                    if body.last().is_some_and(|s| self.infer_stmt(sc, s) == Type::Unit));
            if unit_block {
                let mark = sc.enter();
                let t = self.compile_expr(sc, recv)?;
                let held = "$elvisRecv";
                let slot = sc.declare_obj(held, t, false, self.infer_class(sc, recv));
                self.b.emit(Op::SetSlot(slot), *line);
                let call = Expr::MethodCall {
                    recv: Box::new(Expr::Var(held.to_string())),
                    name: name.clone(),
                    args: args.clone(),
                    safe: false,
                    line: *line,
                };
                let lowered = Expr::If(IfExpr {
                    cond: Box::new(Expr::Binary {
                        op: BinOp::Eq,
                        l: Box::new(Expr::Var(held.to_string())),
                        r: Box::new(Expr::Null),
                    }),
                    then: vec![Stmt::new(*line, StmtKind::Expr(right.clone()))],
                    els: Some(vec![Stmt::new(*line, StmtKind::Expr(call))]),
                    line: *line,
                });
                let ty = self.compile_expr(sc, &lowered);
                sc.exit(mark);
                return ty;
            }
        }
        let lt = self.compile_expr(sc, left)?; // [L]
        self.b.emit(Op::Dup, 0); // [L, L]
        self.b.emit(Op::Extended(KT_ISNULL, 0), 0); // [L, isNull]
                                                    // Not null → jump to end keeping L; null → fall through and replace.
        let jf = self.b.emit(Op::JumpIfFalse(0), 0); // pops isNull → [L]
        self.b.emit(Op::Pop, 0); // drop the null L → []
        let rt = self.compile_expr(sc, right)?; // [R]
        let end = self.b.current_pos();
        self.b.patch_jump(jf, end);
        // A right side that never produces a value (`?: return`, `?: throw`)
        // leaves the type to the left.
        let diverges = matches!(right, Expr::Throw(_) | Expr::Jump(_));
        Ok(if lt == rt || diverges {
            lt
        } else {
            Type::Unknown
        })
    }

    /// Lower a member/method access to a `KT_METHOD` host dispatch. The receiver
    /// and arguments are pushed deepest-first, then the member name (a `Str`
    /// constant) on top; the extension `arg` carries the argument count. A bare
    /// property read (`recv.property`) passes `args = []` (arg count 0).
    #[allow(clippy::too_many_arguments)]
    fn compile_member(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        safe: bool,
        line: u32,
    ) -> Result<Type, String> {
        // A range is an `Iterable`, not a `List`: the members only `List`
        // declares do not exist on it.
        if list_only_member(name) {
            if let Some(class) = self.infer_class(sc, recv).filter(|c| c.ends_with("Range")) {
                let elem = match self.infer_elem(sc, recv) {
                    Type::Char => "Char",
                    Type::Long => "Long",
                    _ => "Int",
                };
                let kind = match recv {
                    Expr::Step { .. } => "Progression",
                    _ => "Range",
                };
                if matches!(class.as_str(), "IntRange" | "LongRange")
                    && !self
                        .extensions
                        .contains_key(&(class.clone(), name.to_string()))
                {
                    return Err(format!(
                        "unresolved reference '{name}' on receiver of type '{elem}{kind}'."
                    ));
                }
            }
        }
        // A member overload set: the declaration the arguments select.
        if self.member_overloads.contains(name) && !std::mem::take(&mut self.skip_overload) {
            let known = self
                .infer_class(sc, recv)
                .is_some_and(|c| self.classes.contains_key(&c));
            match self.select_member_overload(sc, recv, name, args) {
                // The plain declaration of a host-called name: compiled as
                // the ordinary member it is.
                Some(m) if m == name => {}
                Some(m) if known => return self.compile_member(sc, recv, &m, args, safe, line),
                // A receiver of no static class may be a user object or a
                // stdlib one with a member of the same name (`xs.add(1)`), so
                // the value decides: the selected declaration on an instance
                // of a class declaring it, the plain member otherwise.
                Some(m) => return self.compile_overload_test(sc, recv, name, &m, args, safe, line),
                None if known => {
                    return Err(format!(
                        "overload resolution ambiguity: no single `{name}` fits these arguments (line {line})"
                    ))
                }
                None => {}
            }
        }
        // `String.hello()` / `Foo.bar` for an extension declared on the type's
        // companion (`fun String.Companion.hello()`): a call on the TYPE name.
        if let Some((sub, sig)) = self.companion_ext(sc, recv, name) {
            let full = self.expand_args(name, sig.owner.as_deref(), &sig.params, args)?;
            let Expr::Var(t) = recv else {
                unreachable!("companion_ext matched a type name")
            };
            // A user class's companion is an object to bind as `this`; a stdlib
            // type's carries nothing this frontend models.
            let companion = format!("{t}$Companion");
            if self.classes.contains_key(&companion) {
                self.compile_expr(sc, &Expr::Var(companion))?;
            } else {
                self.b.emit(Op::LoadUndef, line);
            }
            self.compile_call_args(sc, &sig.params, &full)?;
            let idx = self.b.add_name(&sub);
            self.b.emit(Op::Call(idx, (full.len() + 1) as u8), line);
            return Ok(sig.ret);
        }
        // The deprecated `sumBy { }` / `sumByDouble { }` — still accepted with a
        // warning — are `sumOf` at a fixed width: `sumBy`'s selector and total
        // are `Int`, so the total wraps at 32 bits whatever inference saw.
        if matches!(name, "sumBy" | "sumByDouble")
            && args.len() == 1
            && !safe
            && !self
                .infer_class(sc, recv)
                .and_then(|c| self.classes.get(&c))
                .is_some_and(|m| m.methods.contains_key(name))
        {
            self.compile_coll_hof(sc, recv, "sumOf", args, line)?;
            if name == "sumBy" {
                self.emit_wrap32();
                return Ok(Type::Int);
            }
            return Ok(Type::Double);
        }
        // A class implementing a stdlib collection interface `by` a delegate
        // forwards every member it does not declare to that delegate —
        // `size`, `add`, `map`, `joinToString` — as Kotlin's delegation does.
        // `Any`'s members stay the class's own.
        if !matches!(name, "toString" | "equals" | "hashCode" | "javaClass") && !is_scope_fn(name) {
            if let Some(field) = self.collection_delegate(sc, recv, name) {
                return self.compile_member(sc, &field, name, args, safe, line);
            }
        }
        // An `Iterable` EXTENSION on a user class that implements `Iterable`
        // and does not declare the member itself: the elements its iterator
        // yields, drained into a list the member then runs over. `Any`'s own
        // members and the scope functions keep the object.
        if !safe && !self.is_iterable_receiver_member(name) {
            if let Some(drained) = self.drained_iterable(sc, recv, name, line) {
                return self.compile_member(sc, &drained, name, args, false, line);
            }
        }
        // `minOfWith(cmp) { sel }` and its three siblings are the selector's
        // results reduced by the comparator: `map(sel).minWith(cmp)`, with the
        // `…OrNull` forms answering `null` for an empty receiver.
        if let ("minOfWith" | "maxOfWith" | "minOfWithOrNull" | "maxOfWithOrNull", 2, false) =
            (name, args.len(), safe)
        {
            let declared = self
                .infer_class(sc, recv)
                .and_then(|c| self.classes.get(&c))
                .is_some_and(|m| m.methods.contains_key(name));
            if !declared {
                let mapped = Expr::MethodCall {
                    recv: Box::new(recv.clone()),
                    name: "map".into(),
                    args: vec![args[1].clone()],
                    safe: false,
                    line,
                };
                let reduce = name.replace("Of", "");
                return self.compile_member(sc, &mapped, &reduce, &args[..1], false, line);
            }
        }
        // `s.chunkedSequence(n)` / `s.windowedSequence(n, …)` over a string are
        // the `chunked`/`windowed` parts as a sequence.
        if matches!(name, "chunkedSequence" | "windowedSequence")
            && !safe
            && self.infer(sc, recv).is_str()
        {
            let parts = Expr::MethodCall {
                recv: Box::new(recv.clone()),
                name: name.trim_end_matches("Sequence").to_string(),
                args: args.to_vec(),
                safe: false,
                line,
            };
            return self.compile_member(sc, &parts, "asSequence", &[], false, line);
        }
        // `s.lineSequence()` is `s.lines().asSequence()`: the same split, lazily.
        if name == "lineSequence" && args.is_empty() && !safe && self.infer(sc, recv).is_str() {
            let lines = Expr::MethodCall {
                recv: Box::new(recv.clone()),
                name: "lines".to_string(),
                args: Vec::new(),
                safe: false,
                line,
            };
            return self.compile_member(sc, &lines, "asSequence", &[], false, line);
        }
        // `x.toBits()` / `x.toRawBits()` read the IEEE pattern at the
        // receiver's STATIC width — a `Float` is 32 bits, a `Double` 64 — and
        // `toBits` folds every NaN to the canonical one.
        if matches!(name, "toBits" | "toRawBits") && args.is_empty() && !safe {
            let width = match self.infer(sc, recv) {
                Type::Float => Some("float"),
                Type::Double => Some("double"),
                _ => None,
            };
            if let Some(width) = width {
                self.compile_expr(sc, recv)?;
                let nidx = self.b.add_constant(Value::str(format!("#{width}{name}")));
                self.b.emit(Op::LoadConst(nidx), line);
                self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), line);
                return Ok(if width == "float" {
                    Type::Int
                } else {
                    Type::Long
                });
            }
        }
        // `pattern.toRegex(option)` / `toRegex(setOf(options))`.
        if name == "toRegex" && args.len() == 1 && !safe {
            if let Some(src) = regex_with_options(recv, &args[0], line) {
                return self.compile_call(sc, "Regex", &[src], line);
            }
        }
        // `recv.f(args)` where `f` is a local of a function type with a receiver:
        // the receiver is the closure's first argument.
        if sc.fn_recv_of(name) == Some(args.len()) && !safe {
            let mut with = vec![recv.clone()];
            with.extend(args.iter().cloned());
            return self.compile_call(sc, name, &with, line);
        }
        // `Owner.Factory` where `Factory` is the name its `companion object` was
        // declared with: the companion singleton itself, which `Owner` reaches
        // anyway.
        if let Expr::Var(owner) = recv {
            if sc.slot(owner).is_none() && args.is_empty() {
                if let Some(comp) = self
                    .companion_of(owner)
                    .filter(|c| self.classes[c].companion_alias.as_deref() == Some(name))
                {
                    return self.compile_expr(sc, &Expr::Var(comp));
                }
            }
        }
        if let Expr::Member {
            recv: inner,
            name: alias,
            ..
        } = recv
        {
            if let Expr::Var(owner) = &**inner {
                if sc.slot(owner).is_none()
                    && self.companion_of(owner).is_some_and(|c| {
                        self.classes[&c].companion_alias.as_deref() == Some(alias.as_str())
                    })
                {
                    return self.compile_member(sc, inner, name, args, safe, line);
                }
            }
        }
        // `x.coerceIn(lo..hi)` written with a range LITERAL is `coerceIn(lo, hi)`.
        if name == "coerceIn" && args.len() == 1 {
            if let Expr::Range {
                start,
                end,
                kind: RangeKind::Inclusive,
            } = &args[0]
            {
                let bounds = [(**start).clone(), (**end).clone()];
                return self.compile_member(sc, recv, name, &bounds, safe, line);
            }
        }
        // `a.equals(b)` between two DIFFERENT numeric types is `false`: the boxes
        // are different classes, whatever value they hold. The runtime has one
        // representation for `Int` and `Long` and one for `Float` and `Double`,
        // so only the static types can say.
        if name == "equals" && args.len() == 1 && !safe {
            let numeric = |t: Type| {
                matches!(
                    t,
                    Type::Int | Type::Byte | Type::Short | Type::Long | Type::Double | Type::Float
                )
            };
            let (rt, at) = (self.infer(sc, recv), self.infer(sc, &args[0]));
            if numeric(rt) && numeric(at) && rt != at {
                self.compile_expr(sc, recv)?;
                self.b.emit(Op::Pop, line);
                self.compile_expr(sc, &args[0])?;
                self.b.emit(Op::Pop, line);
                self.b.emit(Op::LoadFalse, line);
                return Ok(Type::Boolean);
            }
        }
        // `Unit.toString()` — the object is the absent value, so the receiver
        // alone cannot say what it displays as.
        if name == "toString"
            && args.is_empty()
            && matches!(recv, Expr::Var(n) if n == "Unit" && sc.slot(n).is_none())
        {
            let idx = self.b.add_constant(Value::str("kotlin.Unit"));
            self.b.emit(Op::LoadConst(idx), line);
            return Ok(Type::String);
        }
        // A lambda passed as a `() -> R` declares no implicit `it`.
        if zero_arity_member(name) {
            self.mark_zero_arity_lambda(args);
        }
        // `Comparator.naturalOrder()` / `Comparator.reverseOrder()` — the JDK
        // statics, the same comparators as Kotlin's top-level functions.
        if matches!(name, "naturalOrder" | "reverseOrder")
            && args.is_empty()
            && matches!(
                self.qualifier(sc, recv).as_deref(),
                Some("Comparator" | "java.util.Comparator")
            )
        {
            return self.compile_call(sc, name, &[], line);
        }
        // `String.CASE_INSENSITIVE_ORDER` — the JDK comparator, which is
        // `compareToIgnoreCase` and therefore Kotlin's
        // `a.compareTo(b, ignoreCase = true)`. Lowered to that lambda, so every
        // `sortedWith`/`maxWith`/`Comparator` consumer takes it as it takes any
        // other two-argument comparator.
        if name == "CASE_INSENSITIVE_ORDER"
            && args.is_empty()
            && matches!(
                self.qualifier(sc, recv).as_deref(),
                Some("String" | "kotlin.String" | "java.lang.String")
            )
        {
            let (a, b) = ("#cio_a".to_string(), "#cio_b".to_string());
            let body = Expr::MethodCall {
                recv: Box::new(Expr::Var(a.clone())),
                name: "compareTo".to_string(),
                args: vec![Expr::Var(b.clone()), Expr::Bool(true)],
                safe: false,
                line,
            };
            let lambda = Expr::Lambda {
                params: vec![(a, Type::String), (b, Type::String)],
                body: vec![Stmt::new(line, StmtKind::Expr(body))],
                catch_tag: None,
            };
            return self.compile_expr(sc, &lambda);
        }
        // `this::name.isInitialized` / `::name.isInitialized` — whether a
        // `lateinit` property of the receiver has been written. Read without
        // the unset check every ordinary property read makes.
        if name == "isInitialized" && args.is_empty() {
            if let Expr::FunRef {
                recv: target,
                name: prop,
                ..
            } = recv
            {
                // `::top.isInitialized` on a top-level `lateinit var`, which
                // has no receiver: ask its global. A property of the enclosing
                // class of the same name is what the bare `::name` means there.
                let member = self
                    .cur_class
                    .clone()
                    .is_some_and(|c| self.class_meta(&c).is_some_and(|m| m.prop(prop).is_some()));
                if target.is_none() && !member && self.lateinit_globals.contains(prop) {
                    let g = self.b.add_name(prop);
                    self.b.emit(Op::GetVar(g), line);
                    self.b.emit(Op::Extended(KT_LATEINIT, 3), line);
                    return Ok(Type::Boolean);
                }
                match target.as_deref() {
                    None => self.compile_expr(sc, &Expr::Var("this".into()))?,
                    Some(t) => self.compile_expr(sc, t)?,
                };
                let nidx = self.b.add_constant(Value::str(prop.clone()));
                self.b.emit(Op::LoadConst(nidx), line);
                self.b.emit(Op::Extended(KT_LATEINIT, 1), line);
                return Ok(Type::Boolean);
            }
        }
        // `fmt.format(*args)` — the arguments packed into one array, which the
        // host's `format*` member spreads back into the formatter.
        if name == "format" && args.iter().any(|a| matches!(a, Expr::Spread(_))) {
            self.compile_expr(sc, recv)?;
            self.compile_expr(sc, &spread_concat(Type::Unknown, args))?;
            let nidx = self.b.add_constant(Value::str("format*"));
            self.b.emit(Op::LoadConst(nidx), line);
            self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 1), line);
            return Ok(Type::String);
        }
        // `Int.floorDiv(Int)` can leave the `Int` range — `Int.MIN_VALUE
        // .floorDiv(-1)` overflows back to `Int.MIN_VALUE` — and the host
        // divides in 64 bits with no receiver width to narrow by, so a
        // statically-`Int` call is narrowed here, as `Int` arithmetic is.
        if !safe
            && name == "floorDiv"
            && args.len() == 1
            && self.infer(sc, recv) == Type::Int
            && self.infer(sc, &args[0]) == Type::Int
        {
            self.compile_expr(sc, recv)?;
            self.compile_expr(sc, &args[0])?;
            let nidx = self.b.add_constant(Value::str(name.to_string()));
            self.b.emit(Op::LoadConst(nidx), line);
            self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 1), line);
            self.emit_wrap32();
            return Ok(Type::Int);
        }
        // A `kotlin.math` EXTENSION member on a numeric receiver is gated on
        // the import, exactly as a bare `abs` is: `3.7.roundToInt()` in a file
        // with no import line is `unresolved reference 'roundToInt'` in the
        // reference toolchain, not `4`. The RECEIVER's type is what makes the
        // name that extension rather than a member of a user class, so a
        // declared `fun pow(…)` on a class of one's own is untouched — which is
        // why the numeric test gates both arms below.
        //
        // An ALIASED import moves the spelling rather than adding one:
        // `import kotlin.math.roundToInt as rti` makes `3.7.rti()` the call
        // that resolves and `3.7.roundToInt()` the one that does not. So the
        // WRITTEN name is resolved through the import table first, and the
        // runtime name it names is what the rest of the lowering dispatches on.
        // The NAME is tested before the receiver, and that order is load-bearing
        // for compile time rather than for meaning: `math_ext_target` is a hash
        // lookup on a table with at most five entries, while `infer` walks the
        // receiver expression. Asking `infer` first ran a full inference on the
        // receiver of EVERY member call in the program — measured at +33% to
        // lower a 1600-probe generated program — to answer a question only the
        // handful of calls naming a `kotlin.math` extension can be affected by.
        let ext = self.math_ext_target(name);
        let alias_rt;
        let name = if (ext.is_none() && !is_math_ext(name))
            || !matches!(
                self.infer(sc, recv),
                Type::Int | Type::Long | Type::Double | Type::Float
            ) {
            name
        } else {
            match ext {
                Some(rt) => {
                    alias_rt = rt;
                    alias_rt.as_str()
                }
                // No import puts the `kotlin.math` extension in scope, so a
                // program's own extension of that name on the receiver's type
                // is the only candidate and resolves — `infix fun Int.pow(…)`.
                None if self.resolve_ext(sc, recv, name).is_some() => name,
                None => return Err(format!("unresolved reference: {name}")),
            }
        };
        // `withSign`/`nextUp`/`nextDown`/`nextTowards`/`ulp` exist on `Double`
        // and `Float` only, and answer the receiver's width. A `Float` receiver
        // selects the 32-bit overload by its `#f32` runtime name, since the
        // value itself does not carry its width.
        if is_ieee_neighbour(name) && !safe {
            let rt = self.infer(sc, recv);
            if !matches!(rt, Type::Double | Type::Float) {
                return Err(format!("unresolved reference: {name}"));
            }
            self.compile_expr(sc, recv)?;
            for a in args {
                self.compile_expr(sc, a)?;
            }
            let rt_name = if rt == Type::Float {
                format!("#f32{name}")
            } else {
                name.to_string()
            };
            let nidx = self.b.add_constant(Value::str(rt_name));
            self.b.emit(Op::LoadConst(nidx), line);
            self.b
                .emit(Op::CallBuiltin(KT_METHOD_VM, args.len() as u8), line);
            return Ok(rt);
        }
        // `Float.pow(…)` is the `Float` overload: `Math.pow` over the widened
        // operands, narrowed once to a `Float` — `2f.pow(0.5f)` is `1.4142135`.
        if name == "pow" && args.len() == 1 && !safe && self.infer(sc, recv) == Type::Float {
            self.compile_expr(sc, recv)?;
            self.compile_expr(sc, &args[0])?;
            let nidx = self.b.add_constant(Value::str("pow"));
            self.b.emit(Op::LoadConst(nidx), line);
            self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 1), line);
            self.b.emit(Op::Extended(KT_F32, 0), line);
            return Ok(Type::Float);
        }
        // `Int.absoluteValue` is `Math.abs(int)`, which leaves `Int.MIN_VALUE`
        // as itself — its negation does not fit. The host negates in 64 bits
        // with no receiver width to narrow by, so a statically-`Int` receiver
        // is narrowed here, exactly as the `abs(Int)` call is.
        if name == "absoluteValue" && args.is_empty() && !safe && self.infer(sc, recv) == Type::Int
        {
            self.compile_expr(sc, recv)?;
            let nidx = self.b.add_constant(Value::str("absoluteValue"));
            self.b.emit(Op::LoadConst(nidx), line);
            self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), line);
            self.emit_wrap32();
            return Ok(Type::Int);
        }
        // `Pair.copy(…)` / `Triple.copy(…)` — both are `data class`es in the
        // stdlib, so `copy` takes each component by position or by name and
        // defaults the rest to the receiver's. Lowered to the constructor over
        // a receiver evaluated once into a hidden local.
        if name == "copy" && !safe {
            let fields: &[&str] = match self.infer_class(sc, recv).as_deref() {
                Some("Pair") if self.class_meta("Pair").is_none() => &["first", "second"],
                Some("Triple") if self.class_meta("Triple").is_none() => {
                    &["first", "second", "third"]
                }
                _ => &[],
            };
            if !fields.is_empty() {
                return self.compile_tuple_copy(sc, recv, fields, args, line);
            }
        }
        // `res.use { … }` on a user class implementing `AutoCloseable` (or
        // `java.io.Closeable`) that does not declare a `use` of its own.
        if name == "use" && args.len() == 1 && !safe {
            if let Some(cls) = self.infer_class(sc, recv) {
                // The marker interfaces stay out of the linearization, so each
                // class on it is asked for its own written supertypes.
                let closeable = self.classes.get(&cls).is_some_and(|m| {
                    !m.methods.contains_key("use")
                        && m.mro.iter().any(|a| {
                            self.classes.get(a).is_some_and(|am| {
                                am.parents
                                    .iter()
                                    .any(|p| matches!(p.as_str(), "AutoCloseable" | "Closeable"))
                            })
                        })
                });
                if closeable {
                    return self.compile_use(sc, recv, &cls, &args[0], line);
                }
            }
        }
        // A named argument on a STDLIB member. A user function binds its names
        // in `bind_args` from the declaration; a builtin has no declaration
        // here, so the parameter list comes from [`builtin_params`] and the
        // arguments are rewritten into positional order before any routing
        // below sees them.
        //
        // Only when no USER declaration claims the call: a `data class`'s
        // generated `copy(a = 8)` and a declared method both bind their names
        // from the declaration in `bind_args`, and rewriting those here against
        // a stdlib parameter list would reject them outright.
        let bound;
        let args = if args.iter().any(|a| matches!(a, Expr::Named { .. }))
            && (builtin_params(name).is_some() || matches!(name, "split" | "splitToSequence"))
            && !self
                .infer_class(sc, recv)
                .and_then(|c| self.classes.get(&c).cloned())
                .is_some_and(|m| m.methods.contains_key(name) || name == "copy")
        {
            bound = bind_named_builtin(name, args)?;
            &bound[..]
        } else {
            args
        };
        // A safe call `recv?.member` short-circuits to null when the receiver is
        // null: evaluate the receiver into a slot, branch on null, and only
        // dispatch the member on the non-null path.
        if safe {
            return self.compile_safe_member(sc, recv, name, args, line);
        }
        // `(1..5).step(2)` — the METHOD spelling of the `step` infix. Kotlin
        // declares one `IntProgression.step` and the two spellings are the same
        // call, but only the infix form reaches the parser's [`Expr::Step`], so
        // the method form used to answer `unresolved reference: step on
        // IntRange` while `1..5 step 2` worked. Rewriting to the same node
        // keeps ONE lowering, which is what keeps the non-positive-step fault
        // identical between them.
        if name == "step"
            && args.len() == 1
            && self.infer_class(sc, recv).is_some_and(|c| {
                matches!(
                    c.as_str(),
                    "IntRange"
                        | "LongRange"
                        | "CharRange"
                        | "IntProgression"
                        | "LongProgression"
                        | "CharProgression"
                )
            })
        {
            let stepped = Expr::Step {
                recv: Box::new(recv.clone()),
                by: Box::new(args[0].clone()),
            };
            return self.compile_expr(sc, &stepped);
        }
        // The unary operator conventions and `rangeTo`/`rangeUntil` in their
        // METHOD spelling on a primitive receiver: `5.inc()`, `x.unaryMinus()`,
        // `flag.not()`, `1.rangeTo(3)`. Each IS the operator Kotlin compiles
        // its symbol to, so it lowers to the same node — which keeps the 32-bit
        // `Int` wrap, the `Char` arithmetic and the range kind identical
        // between the two spellings. The name is tested before `infer` walks
        // the receiver, which every other member call would otherwise pay for.
        if matches!(
            name,
            "inc" | "dec" | "unaryMinus" | "unaryPlus" | "not" | "rangeTo" | "rangeUntil"
        ) {
            let rty = self.infer(sc, recv);
            let numeric = matches!(
                rty,
                Type::Int
                    | Type::Byte
                    | Type::Short
                    | Type::Long
                    | Type::Double
                    | Type::Float
                    | Type::Char
            );
            let one = || Box::new(Expr::Int(1));
            // `Byte.inc()` answers a `Byte` — the sum narrowed back to 8 bits —
            // while `Byte.unaryPlus()` answers the promoted `Int`.
            let rewritten = match (name, args.len()) {
                ("inc", 0) if numeric => Some(narrow_to(
                    Expr::Binary {
                        op: BinOp::Add,
                        l: Box::new(recv.clone()),
                        r: one(),
                    },
                    rty,
                )),
                ("dec", 0) if numeric => Some(narrow_to(
                    Expr::Binary {
                        op: BinOp::Sub,
                        l: Box::new(recv.clone()),
                        r: one(),
                    },
                    rty,
                )),
                ("unaryMinus", 0) if numeric && rty != Type::Char => Some(Expr::Unary {
                    op: UnOp::Neg,
                    expr: Box::new(recv.clone()),
                }),
                ("unaryPlus", 0) if matches!(rty, Type::Byte | Type::Short) => {
                    Some(narrow_to(recv.clone(), Type::Int))
                }
                ("unaryPlus", 0) if numeric && rty != Type::Char => Some(recv.clone()),
                ("not", 0) if rty == Type::Boolean => Some(Expr::Unary {
                    op: UnOp::Not,
                    expr: Box::new(recv.clone()),
                }),
                ("rangeTo" | "rangeUntil", 1)
                    if matches!(
                        rty,
                        Type::Int | Type::Byte | Type::Short | Type::Long | Type::Char
                    ) =>
                {
                    Some(Expr::Range {
                        start: Box::new(recv.clone()),
                        end: Box::new(args[0].clone()),
                        kind: if name == "rangeTo" {
                            RangeKind::Inclusive
                        } else {
                            RangeKind::Until
                        },
                    })
                }
                _ => None,
            };
            if let Some(e) = rewritten {
                return self.compile_expr(sc, &e);
            }
        }
        // `x.toSortedSet()` — a `TreeSet` of the receiver's elements (a
        // `String`'s characters), built by the same constructor the program
        // could have written.
        if name == "toSortedSet" && args.is_empty() && !safe && self.class_meta("TreeSet").is_none()
        {
            let elems = Expr::MethodCall {
                recv: Box::new(recv.clone()),
                name: "toList".to_string(),
                args: Vec::new(),
                safe: false,
                line,
            };
            return self.compile_expr(
                sc,
                &Expr::Call {
                    name: "TreeSet".to_string(),
                    args: vec![elems],
                    line,
                },
            );
        }
        // `x.toSortedSet(comparator)` — a `TreeSet` ordered by the comparator,
        // holding the receiver's elements: `TreeSet(comparator)` and then its
        // `addAll`, as the stdlib's `toCollection(TreeSet(comparator))` is.
        if name == "toSortedSet"
            && args.len() == 1
            && !safe
            && !self.infer(sc, recv).is_str()
            && self.class_meta("TreeSet").is_none()
        {
            let tmp = format!("$sortedSet{}", self.b.current_pos());
            let mark = sc.enter();
            self.compile_expr(
                sc,
                &Expr::Call {
                    name: "TreeSet".to_string(),
                    args: args.to_vec(),
                    line,
                },
            )?;
            let slot = sc.declare_obj(&tmp, Type::Obj, false, Some("TreeSet".to_string()));
            self.b.emit(Op::SetSlot(slot), line);
            let add = Expr::MethodCall {
                recv: Box::new(Expr::Var(tmp.clone())),
                name: "addAll".to_string(),
                args: vec![Expr::MethodCall {
                    recv: Box::new(recv.clone()),
                    name: "toList".to_string(),
                    args: Vec::new(),
                    safe: false,
                    line,
                }],
                safe: false,
                line,
            };
            self.compile_expr(sc, &add)?;
            self.b.emit(Op::Pop, line);
            self.b.emit(Op::GetSlot(slot), line);
            sc.exit(mark);
            return Ok(Type::Obj);
        }
        // `x.orEmpty()` — the nullable-receiver extension, lowered as the elvis
        // it is defined to be. The EMPTY it falls back to depends on the
        // receiver's declared type and not on its value (a `null` `String?`
        // yields `""` where a `null` `List?` yields `[]`), and at run time the
        // two are the same absent value — so this is the compiler's to answer,
        // and it declines rather than guesses where the type does not say.
        // `compile_elvis` evaluates its left side ONCE, which is what keeps
        // `f().orEmpty()` from calling `f` twice.
        if name == "orEmpty" && args.is_empty() {
            if let Some(empty) = self.empty_of_type(sc, recv) {
                return self.compile_elvis(sc, recv, &empty);
            }
        }
        // `Result.success(v)` / `Result.failure(e)` — the two companion
        // factories, lowered onto `runCatching`, which is the same object:
        // `runCatching { v }` IS a successful `Result` holding `v` and
        // `runCatching { throw e }` IS a failed one holding `e`. Going through
        // the block rather than allocating a `Result` directly means the two
        // spellings can never disagree about what a `Result` is.
        if args.len() == 1
            && matches!(name, "success" | "failure")
            && self.qualifier(sc, recv).as_deref() == Some("Result")
        {
            {
                let body = if name == "success" {
                    StmtKind::Expr(args[0].clone())
                } else {
                    StmtKind::Expr(Expr::Throw(Box::new(args[0].clone())))
                };
                let block = Expr::Lambda {
                    params: Vec::new(),
                    body: vec![Stmt::new(line, body)],
                    catch_tag: None,
                };
                return self.compile_call(sc, "runCatching", &[block], line);
            }
        }
        // `Delegates.observable(initial) { … }` / `Delegates.vetoable(…)`.
        // A stdlib factory on an object this frontend does not otherwise model,
        // so the receiver is recognized by spelling and the call becomes the
        // intrinsic that builds the delegate.
        let delegates = match self.qualifier(sc, recv).as_deref() {
            Some("kotlin.properties.Delegates") => true,
            Some("Delegates") if matches!(name, "observable" | "vetoable" | "notNull") => {
                if !self.delegates_imported {
                    return Err("unresolved reference: Delegates".to_string());
                }
                true
            }
            _ => false,
        };
        if matches!(name, "observable" | "vetoable") && args.len() == 2 && delegates {
            return self.compile_call(sc, &format!("__{name}"), args, line);
        }
        if name == "notNull" && args.is_empty() && delegates {
            self.b.emit(Op::LoadUndef, line);
            self.b.emit(Op::LoadUndef, line);
            self.b.emit(Op::Extended(KT_OBSERVE, 2), line);
            return Ok(Type::Obj);
        }
        // `x::class` / `Type::class` and `x.javaClass` — the two class-object
        // spellings. Both need the receiver's STATIC type, which is the only
        // thing that separates `1.javaClass` (the primitive `int`) from
        // `(1 as Any).javaClass` (`java.lang.Integer`), so it rides along as a
        // hint string rather than being inferred from the value.
        if matches!(name, CLASS_REF | "javaClass") && args.is_empty() {
            let java = name == "javaClass";
            // A TYPE in receiver position — `Int::class`, `P::class` — names its
            // own class and has no value to read. `LoadUndef` stands in for the
            // receiver; the hint is what answers. A local binding of the same
            // spelling shadows the type, exactly as it does everywhere else.
            // `T::class` inside a `reified` body: the type is not a name here,
            // it is whatever the CALL bound, so the hint comes off the binding
            // stack rather than out of the constant pool.
            if let Expr::Var(n) = recv {
                if self.cur_reified.contains(n) {
                    self.b.emit(Op::LoadUndef, line);
                    self.b.emit(Op::Extended(KT_REIFIED, 0), line);
                    // Bit 1 says the hint came from a reified binding, whose
                    // java class is the BOXED one: `Int::class.java` is `int`
                    // where `T::class.java` with T reified to Int is
                    // `java.lang.Integer`.
                    self.b
                        .emit(Op::Extended(KT_CLASS_REF, u8::from(java) | 2), line);
                    return Ok(Type::Obj);
                }
            }
            let type_ref = match recv {
                Expr::Var(n) => (!self.declares_local(sc, n)
                    && (self.classes.contains_key(n) || is_builtin_type_name(n)))
                .then(|| n.clone()),
                _ => None,
            };
            let hint = match type_ref {
                Some(n) => {
                    self.b.emit(Op::LoadUndef, line);
                    n
                }
                None => {
                    self.compile_expr(sc, recv)?;
                    // Only a PRIMITIVE static type is passed on. `javaClass` is
                    // `getClass()`, which answers the RUNTIME class — `val x:
                    // Any = 5; x.javaClass` is `java.lang.Integer` and not
                    // `java.lang.Object` — and the single exception is a
                    // receiver whose static type is a primitive, where Kotlin
                    // compiles the primitive class instead. Handing the runtime
                    // any wider a hint would answer for the DECLARED type.
                    self.recv_type_name(sc, recv)
                        .filter(|n| is_primitive_type_name(n))
                        .unwrap_or_default()
                }
            };
            let hidx = self.b.add_constant(Value::str(hint));
            self.b.emit(Op::LoadConst(hidx), line);
            self.b
                .emit(Op::Extended(KT_CLASS_REF, u8::from(java)), line);
            return Ok(Type::Obj);
        }
        // `"%b %b".format(null, "x")` — a literal `null` FIRST resolves to the
        // `format(locale: Locale?, vararg args: Any?)` overload, so it is the
        // locale (null: no localization) and not an argument. The call then
        // has one argument fewer and the last specifier faults with
        // `MissingFormatArgumentException`; `"%b".format(null)` has none.
        // Packing the `null` as an element instead made `%b` render an absent
        // value, which is `false` — the right answer for a call nobody wrote.
        // The static `String.format(fmt, null)` has no such overload: its first
        // parameter is the format, so the `null` is an argument.
        let static_format = std::mem::take(&mut self.static_format);
        if name == "format" && !static_format && matches!(args.first(), Some(Expr::Null)) {
            return self.compile_member(sc, recv, name, &args[1..], false, line);
        }
        // A `Float` or a `Long` handed to a member that stores it or looks it UP
        // by value is in an erased position, so it is boxed like a collection
        // element.
        // `setOf(1.0f).contains(1.0f)` needs it on both sides: a hashed lookup
        // asks `hashCode` first, and `java.lang.Float`'s is not
        // `java.lang.Double`'s, so an unboxed query misses a boxed element.
        // `format`'s `vararg args: Any?` is the same position by another name.
        if width_erasing_member(name)
            && (args.iter().any(|a| boxes_width(self.infer(sc, a)))
                || (name == "equals" && boxes_width(self.infer(sc, recv))))
        {
            return self.compile_member_boxed(sc, recv, name, args, line);
        }
        // `f.hashCode()` on a statically-`Float` receiver is
        // `java.lang.Float.hashCode` — `floatToIntBits`, not the `Double` fold.
        if name == "hashCode" && args.is_empty() && self.infer(sc, recv) == Type::Float {
            self.compile_expr(sc, recv)?;
            self.b.emit(Op::Extended(KT_BOX_F32, 0), line);
            let nidx = self.b.add_constant(Value::str("hashCode"));
            self.b.emit(Op::LoadConst(nidx), line);
            self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), line);
            return Ok(Type::Int);
        }
        // `f.toString()` on a statically-`Float` receiver is `Float.toString`,
        // not the runtime-value one every other receiver reaches: only the
        // static type says the bits are a 32-bit value, so the host's generic
        // dispatch would render `(1.0f / 3.0f).toString()` through `Double`'s
        // rules and answer `0.3333333432674408`.
        if name == "toString" && args.is_empty() && self.infer(sc, recv) == Type::Float {
            self.compile_expr(sc, recv)?;
            self.emit_display(Type::Float);
            return Ok(Type::String);
        }
        // `super.m(args)` — the *statically* resolved supertype implementation,
        // never the virtual one, which is the whole point of the keyword.
        if let Expr::Super { qualifier } = recv {
            return self.compile_super_call(sc, qualifier.as_deref(), name, args, line);
        }
        // `java.lang.Math` statics. Kotlin auto-imports `java.lang.*` on the JVM,
        // so `Math.abs(-3)` compiles with no import — unlike the `kotlin.math`
        // top-level spellings. `Math.round` is NOT `kotlin.math.round`: it is
        // half-up and returns a `Long`, so it dispatches under its own name.
        // A fully-qualified reference, written out instead of imported. Kotlin
        // resolves `kotlin.math.floor(x)` with no `import` line at all, and the
        // two `java.lang` statics below are auto-imported on the JVM the same
        // way `Math` is.
        if let Some(path) = self.qualifier(sc, recv) {
            match path.as_str() {
                // `kotlin.random.Random(seed)`, spelled out.
                "kotlin.random" if name == "Random" && args.len() == 1 => {
                    self.compile_expr(sc, &args[0])?;
                    self.b.emit(Op::Extended(KT_RANDOM, 0), line);
                    return Ok(Type::Obj);
                }
                // `Random.Default` and the companion's own draws
                // (`Random.nextInt(10)`), which are `Random.Default`'s.
                "kotlin.random.Random" | "Random"
                    if path != "Random"
                        || (self.random_imported && !self.classes.contains_key("Random")) =>
                {
                    self.b.emit(Op::Extended(KT_RANDOM, 1), line);
                    if name == "Default" && args.is_empty() {
                        return Ok(Type::Obj);
                    }
                    for a in args {
                        self.compile_expr(sc, a)?;
                    }
                    let nidx = self.b.add_constant(Value::str(name.to_string()));
                    self.b.emit(Op::LoadConst(nidx), line);
                    self.b
                        .emit(Op::CallBuiltin(KT_METHOD_VM, args.len() as u8), line);
                    return Ok(match name {
                        "nextInt" | "nextBits" => Type::Int,
                        "nextLong" => Type::Long,
                        "nextDouble" => Type::Double,
                        "nextFloat" => Type::Float,
                        "nextBoolean" => Type::Boolean,
                        _ => Type::Unknown,
                    });
                }
                "kotlin.math" => {
                    return match name {
                        "PI" | "E" => self.compile_math_const(name, line),
                        _ if is_math_fn(name) => self.compile_math(sc, name, args, line),
                        _ => Err(format!("unresolved reference: kotlin.math.{name}")),
                    }
                }
                // `String.format(fmt, args…)` — the static spelling of the
                // `fmt.format(args…)` member, with the receiver moved into the
                // first argument position.
                // `java.lang.String.valueOf(x)` is `String.valueOf(Object)`:
                // `x.toString()`, `null` for null — a string template of it.
                // The `char[]` overload builds the string FROM the array,
                // which a template would not, so that one is left unresolved.
                "java.lang.String"
                    if name == "valueOf"
                        && args.len() == 1
                        && self.infer_class(sc, &args[0]).as_deref() != Some("CharArray") =>
                {
                    let shown = Expr::Str(vec![StrExpr::Expr(Box::new(args[0].clone()))]);
                    return self.compile_expr(sc, &shown);
                }
                "String" | "java.lang.String" if name == "format" && !args.is_empty() => {
                    self.static_format = true;
                    return self.compile_member(sc, &args[0], "format", &args[1..], false, line);
                }
                // `Integer.parseInt` / `Integer.valueOf` are `String.toInt()`
                // under another name — same parse, same NumberFormatException.
                "Integer" | "java.lang.Integer"
                    if matches!(name, "parseInt" | "valueOf") && args.len() == 1 =>
                {
                    return self.compile_member(sc, &args[0], "toInt", &[], false, line)
                }
                // The other box classes' parsers, under the same rewrite.
                "Double" | "java.lang.Double" | "Long" | "java.lang.Long" | "Boolean"
                | "java.lang.Boolean" | "Float" | "java.lang.Float"
                    if args.len() == 1
                        && matches!(
                            name,
                            "parseDouble" | "parseLong" | "parseBoolean" | "parseFloat" | "valueOf"
                        ) =>
                {
                    let member = match name {
                        "parseDouble" => "toDouble",
                        "parseLong" => "toLong",
                        "parseBoolean" => "toBoolean",
                        "parseFloat" => "toFloat",
                        _ => match path.rsplit('.').next().unwrap_or("") {
                            "Double" => "toDouble",
                            "Long" => "toLong",
                            "Float" => "toFloat",
                            _ => "toBoolean",
                        },
                    };
                    return self.compile_member(sc, &args[0], member, &[], false, line);
                }
                // `Integer.toBinaryString`/`toHexString`/`toOctalString` are NOT
                // `Int.toString(radix)`: they render the UNSIGNED 32-bit
                // pattern, so `-1` is thirty-two `1`s where `(-1).toString(2)`
                // is `-1`. Moved onto the argument as a member, the same way
                // `parseInt` above becomes `String.toInt()`.
                "Integer" | "java.lang.Integer"
                    if matches!(name, "toBinaryString" | "toHexString" | "toOctalString")
                        && args.len() == 1 =>
                {
                    return self.compile_member(sc, &args[0], name, &[], false, line)
                }
                // `Regex.escape(s)` is `Pattern.quote`; `Regex.escapeReplacement(s)`
                // backslash-escapes `\` and `$`.
                "Regex" | "kotlin.text.Regex" if name == "fromLiteral" && args.len() == 1 => {
                    let quoted = Expr::MethodCall {
                        recv: recv.clone().into(),
                        name: "escape".to_string(),
                        args: args.to_vec(),
                        safe: false,
                        line,
                    };
                    return self.compile_call(sc, "Regex", &[quoted], line);
                }
                "Regex" | "kotlin.text.Regex"
                    if matches!(name, "escape" | "escapeReplacement") && args.len() == 1 =>
                {
                    let member = format!("#regex{name}");
                    return self.compile_member(sc, &args[0], &member, &[], false, line);
                }
                // The `Long` spellings read the 64-bit pattern.
                "Long" | "java.lang.Long"
                    if matches!(name, "toBinaryString" | "toHexString" | "toOctalString")
                        && args.len() == 1 =>
                {
                    let member = format!("#long{name}");
                    return self.compile_member(sc, &args[0], &member, &[], false, line);
                }
                "Character" | "java.lang.Character"
                    if name == "getNumericValue" && args.len() == 1 =>
                {
                    return self.compile_member(sc, &args[0], "#getNumericValue", &[], false, line);
                }
                "Character" | "java.lang.Character" if name == "toString" && args.len() == 1 => {
                    self.compile_member(sc, &args[0], "toChar", &[], false, line)?;
                    let nidx = self.b.add_constant(Value::str("toString"));
                    self.b.emit(Op::LoadConst(nidx), line);
                    self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), line);
                    return Ok(Type::String);
                }
                // `java.util.PriorityQueue(…)`, written out instead of imported.
                "java.util" if name == "PriorityQueue" && args.len() <= 2 => {
                    return self.compile_priority_queue(sc, args, line);
                }
                "java.util" if name == "Random" && args.len() <= 1 => {
                    return self.compile_jrandom(sc, args, line);
                }
                // `Double.fromBits(bits)` / `Float.fromBits(bits)` — the
                // companions' inverses of `toRawBits`.
                "Double" | "Float" if name == "fromBits" && args.len() == 1 => {
                    let width = if path == "Float" { "float" } else { "double" };
                    self.compile_expr(sc, &args[0])?;
                    let nidx = self.b.add_constant(Value::str(format!("#{width}fromBits")));
                    self.b.emit(Op::LoadConst(nidx), line);
                    self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), line);
                    return Ok(if width == "float" {
                        Type::Float
                    } else {
                        Type::Double
                    });
                }
                // The `Integer`/`Long` statics with no Kotlin member to move
                // onto — bit reversal, the sign, the unsigned family — as host
                // members on the first argument, at the class's own width.
                "Integer" | "java.lang.Integer" | "java.lang.Long"
                    if matches!(args.len(), 1 | 2)
                        && matches!(
                            name,
                            "reverse"
                                | "reverseBytes"
                                | "signum"
                                | "toUnsignedString"
                                | "toUnsignedLong"
                                | "divideUnsigned"
                                | "remainderUnsigned"
                                | "compareUnsigned"
                                | "hashCode"
                        ) =>
                {
                    let width = if path.ends_with("Long") {
                        "long"
                    } else {
                        "int"
                    };
                    let member = format!("#{width}{name}");
                    return self.compile_member(sc, &args[0], &member, &args[1..], false, line);
                }
                // `java.lang.Double`/`Float`/`Boolean` statics are the members
                // of the argument — `Double.compare` IS `compareTo`'s total
                // order — or the plain operations they name.
                "java.lang.Double" | "java.lang.Float" | "java.lang.Boolean"
                    if match name {
                        "compare" | "max" | "min" | "sum" => args.len() == 2,
                        "isNaN" | "isInfinite" | "isFinite" | "toString" | "hashCode" => {
                            args.len() == 1
                        }
                        _ => false,
                    } =>
                {
                    return match name {
                        "compare" => {
                            self.compile_member(sc, &args[0], "compareTo", &args[1..], false, line)
                        }
                        "max" | "min" => self.compile_math(sc, name, args, line),
                        "sum" => self.compile_expr(
                            sc,
                            &Expr::Binary {
                                op: BinOp::Add,
                                l: Box::new(args[0].clone()),
                                r: Box::new(args[1].clone()),
                            },
                        ),
                        _ => self.compile_member(sc, &args[0], name, &args[1..], false, line),
                    };
                }
                // The JDK's bit statics on `Integer`/`Long` are the `kotlin`
                // members on the argument, which carry its width.
                "Integer" | "java.lang.Integer" | "java.lang.Long"
                    if jdk_bit_static(name).is_some() && matches!(args.len(), 1 | 2) =>
                {
                    let member = jdk_bit_static(name).unwrap_or(name);
                    return self.compile_member(sc, &args[0], member, &args[1..], false, line);
                }
                // `Integer.toString(i)` / `Integer.toString(i, radix)` and
                // `Integer.parseInt(s, radix)` — the members under their JDK
                // names.
                "Integer" | "java.lang.Integer" | "java.lang.Long"
                    if name == "toString" && matches!(args.len(), 1 | 2) =>
                {
                    return self.compile_member(sc, &args[0], "toString", &args[1..], false, line)
                }
                "Integer" | "java.lang.Integer" if name == "parseInt" && args.len() == 2 => {
                    return self.compile_member(sc, &args[0], "toInt", &args[1..], false, line)
                }
                // `Integer.compare(a, b)` is `a.compareTo(b)`; `Integer.max`/
                // `min`/`sum` are the plain two-operand operations.
                "Integer" | "java.lang.Integer" | "java.lang.Long"
                    if args.len() == 2 && matches!(name, "compare" | "max" | "min" | "sum") =>
                {
                    return match name {
                        "compare" => {
                            self.compile_member(sc, &args[0], "compareTo", &args[1..], false, line)
                        }
                        "sum" => self.compile_expr(
                            sc,
                            &Expr::Binary {
                                op: BinOp::Add,
                                l: Box::new(args[0].clone()),
                                r: Box::new(args[1].clone()),
                            },
                        ),
                        _ => self.compile_math(sc, name, args, line),
                    };
                }
                // The `java.lang.Character` classification statics are the
                // `Char` members under another name, moved onto the argument.
                // `isWhitespace` is the one that is NOT: Kotlin's member adds
                // `Character.isSpaceChar`, so the JDK method has its own name.
                "Character" | "java.lang.Character" if args.len() == 1 => {
                    let member = match name {
                        "isDigit" | "isLetter" | "isLetterOrDigit" | "isUpperCase"
                        | "isLowerCase" => Some(name),
                        "toUpperCase" => Some("uppercaseChar"),
                        "toLowerCase" => Some("lowercaseChar"),
                        "isWhitespace" => Some("#javaIsWhitespace"),
                        _ => None,
                    };
                    if let Some(m) = member {
                        return self.compile_member(sc, &args[0], m, &[], false, line);
                    }
                }
                // `java.util.Objects` statics, as the Kotlin forms they abbreviate.
                // `hash` is `Arrays.hashCode`, which is `List.hashCode` of the
                // arguments.
                "Objects" | "java.util.Objects" if name == "hash" => {
                    let list = Expr::Call {
                        name: "listOf".to_string(),
                        args: args.to_vec(),
                        line,
                    };
                    return self.compile_member(sc, &list, "hashCode", &[], false, line);
                }
                "Objects" | "java.util.Objects" if name == "equals" && args.len() == 2 => {
                    let eq = Expr::Binary {
                        op: BinOp::Eq,
                        l: Box::new(args[0].clone()),
                        r: Box::new(args[1].clone()),
                    };
                    return self.compile_expr(sc, &eq);
                }
                "Objects" | "java.util.Objects" if name == "isNull" && args.len() == 1 => {
                    let test = Expr::Binary {
                        op: BinOp::Eq,
                        l: Box::new(args[0].clone()),
                        r: Box::new(Expr::Null),
                    };
                    return self.compile_expr(sc, &test);
                }
                "Objects" | "java.util.Objects" if name == "nonNull" && args.len() == 1 => {
                    let test = Expr::Binary {
                        op: BinOp::Ne,
                        l: Box::new(args[0].clone()),
                        r: Box::new(Expr::Null),
                    };
                    return self.compile_expr(sc, &test);
                }
                "Objects" | "java.util.Objects" if name == "requireNonNull" && args.len() == 1 => {
                    return self.compile_expr(sc, &Expr::NotNull(Box::new(args[0].clone())));
                }
                // `java.lang.System` — auto-imported on the JVM like `Math` —
                // and `kotlin.system`, written out instead of imported.
                "System" | "java.lang.System" | "kotlin.system"
                    if is_system_member(name, args.len()) =>
                {
                    return self.compile_system(sc, name, args, line);
                }
                // `Thread.sleep(millis)` — `java.lang` is auto-imported.
                "Thread" | "java.lang.Thread" if name == "sleep" && args.len() == 1 => {
                    return self.compile_system(sc, "sleep", args, line);
                }
                "System.out" | "java.lang.System.out"
                    if matches!(name, "println" | "print") && args.len() <= 1 =>
                {
                    return self.compile_call(sc, name, args, line);
                }
                "System.out" | "java.lang.System.out" if name == "flush" && args.is_empty() => {
                    self.b.emit(Op::LoadUndef, line);
                    return Ok(Type::Unit);
                }
                "System.err" | "java.lang.System.err"
                    if matches!(name, "println" | "print") && args.len() <= 1 =>
                {
                    return self.compile_system(sc, &format!("err.{name}"), args, line);
                }
                // A default-imported package spelled out:
                // `kotlin.collections.listOf(1)` is the free function `listOf(1)`.
                "kotlin" | "kotlin.collections" | "kotlin.text" | "kotlin.io" | "kotlin.ranges"
                | "kotlin.sequences" | "kotlin.comparisons"
                    if name.starts_with(|c: char| c.is_ascii_lowercase()) =>
                {
                    return self.compile_call(sc, name, args, line);
                }
                // `Integer.MAX_VALUE`, `java.lang.Long.MIN_VALUE`, … — the JDK
                // box classes' constants are the Kotlin primitives' own.
                _ if args.is_empty() => {
                    if let Some((v, vty)) = jdk_box_const(&path, name) {
                        self.emit_const_value(v, line);
                        return Ok(vty);
                    }
                }
                _ => {}
            }
        }
        if self.is_java_math(sc, recv) {
            match name {
                "PI" | "E" => return self.compile_math_const(name, line),
                "round" => return self.compile_math(sc, "jround", args, line),
                _ if is_math_fn(name) => return self.compile_math(sc, name, args, line),
                _ => match java_math_only_fn(name) {
                    Some(target) => return self.compile_math(sc, target, args, line),
                    None => return Err(format!("unresolved reference: Math.{name}")),
                },
            }
        }
        // `Owner.Nested` where the name pair reaches a class declared inside
        // `Owner`'s body. With arguments it is a CONSTRUCTION (`Sd.Circ(2)`);
        // without them it is a reference to a nested `object` (`Sd.Empty`), and
        // both are compiled as the top-level forms the hoist made them. This
        // runs BEFORE the companion rewrite below, which would otherwise
        // swallow the access whenever the owner happens to declare a companion.
        // `Sd.Empty` — a reference to an `object` declared inside `Sd`'s body,
        // which is the singleton the hoist made a top-level one. The
        // CONSTRUCTION form is rewritten in `compile_expr`, where the node
        // shape still says whether the name was called.
        if self.nests() && args.is_empty() {
            if let Some(meta) = self.nested_class(recv, name).filter(|m| m.is_object) {
                let target = meta.name.clone();
                return self.compile_expr(sc, &Expr::Var(target));
            }
        }
        // `Owner.member` where `Owner` names a class with a `companion object`:
        // the companion singleton is the real receiver. A rewrite rather than a
        // dedicated path, so property reads and method calls both reach it
        // through what a named `object` already uses. The owner is resolved as
        // a type QUALIFIER, so a nested class reaches its own companion through
        // the same rule (`Reg.Kind.valueOf(…)`).
        if let Some(cls) = self.class_qualifier(recv) {
            if let Some(comp) = self.companion_of(&cls) {
                return self.compile_member(sc, &Expr::Var(comp), name, args, false, line);
            }
        }
        // A property of the `object` whose initializers are being lowered right
        // now, named through the qualified form. Its global is not published
        // until every initializer has run (see [`Compiler::building_object`]),
        // so the already-computed slot is the only place the value exists yet.
        if args.is_empty() {
            if let Expr::Var(obj) = recv {
                if self.building_object.as_deref() == Some(obj.as_str()) {
                    if let Some(slot) = sc.slot(name) {
                        self.b.emit(Op::GetSlot(slot), line);
                        return Ok(sc.ty(name));
                    }
                }
            }
        }
        // A companion constant on a primitive type (`Int.MAX_VALUE`,
        // `Double.NaN`). These are compile-time literals, so they fold here
        // rather than paying a host dispatch — and the receiver is a *type*
        // name, which has no runtime value to dispatch on at all.
        // `CharCategory.UPPERCASE_LETTER` — a constant of the stdlib enum, built
        // by the host from its name.
        if args.is_empty() {
            if let Expr::Var(q) = recv {
                // `UInt.MAX_VALUE`, `ULong.SIZE_BITS`, … — the unsigned
                // companions' constants.
                let bits = match q.as_str() {
                    "UByte" => 8,
                    "UShort" => 16,
                    "UInt" => 32,
                    "ULong" => 64,
                    _ => 0,
                };
                if bits > 0 && sc.slot(q).is_none() {
                    let lit = |v: u64| Expr::Call {
                        name: UNSIGNED_LIT.to_string(),
                        args: vec![
                            Expr::Long(v as i64),
                            Expr::Str(vec![StrExpr::Text(q.clone())]),
                        ],
                        line,
                    };
                    match name {
                        "MIN_VALUE" => return self.compile_expr(sc, &lit(0)),
                        "MAX_VALUE" => return self.compile_expr(sc, &lit(u64::MAX)),
                        "SIZE_BITS" | "SIZE_BYTES" => {
                            let n = if name == "SIZE_BITS" { bits } else { bits / 8 };
                            self.b.emit(Op::LoadInt(n), line);
                            return Ok(Type::Int);
                        }
                        _ => {}
                    }
                }
                if q == "CharCategory" && self.is_type_ref(sc, q) {
                    let n = self.b.add_constant(Value::str(name.to_string()));
                    self.b.emit(Op::LoadConst(n), line);
                    let m = self.b.add_constant(Value::str("#charCategory"));
                    self.b.emit(Op::LoadConst(m), line);
                    self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), line);
                    return Ok(Type::Obj);
                }
            }
        }
        // `IntRange.EMPTY` / `LongRange.EMPTY` / `CharRange.EMPTY` — the
        // companions' empty ranges, `1..0` (and `'\u0001'..'\u0000'`).
        if args.is_empty() && name == "EMPTY" {
            if let Expr::Var(ty) = recv {
                let ends = match ty.as_str() {
                    "IntRange" => Some((Expr::Int(1), Expr::Int(0))),
                    "LongRange" => Some((Expr::Long(1), Expr::Long(0))),
                    "CharRange" => Some((Expr::Char(1), Expr::Char(0))),
                    _ => None,
                };
                if let Some((start, end)) = ends.filter(|_| self.is_type_ref(sc, ty)) {
                    let range = Expr::Range {
                        start: Box::new(start),
                        end: Box::new(end),
                        kind: RangeKind::Inclusive,
                    };
                    return self.compile_expr(sc, &range);
                }
            }
        }
        if args.is_empty() {
            if let Expr::Var(ty) = recv {
                if self.is_type_ref(sc, ty) {
                    if let Some((v, vty)) = primitive_const(ty, name) {
                        self.emit_const_value(v, line);
                        return Ok(vty);
                    }
                }
            }
        }
        // `Char.toString()` must render the character, not its code. The runtime
        // value is an `Int`, so the host's generic `toString` can't tell it is a
        // Char — resolve it statically here from the receiver's coarse type.
        if name == "toString" && args.is_empty() && self.infer(sc, recv) == Type::Char {
            self.compile_expr(sc, recv)?;
            self.b.emit(Op::Extended(KT_CHR_STRING, 0), line);
            return Ok(Type::String);
        }
        // In a program with a `toString()` override, the two members that render
        // a value as a string route through the re-entrant display builtin so
        // the override is used — the host's own stringifier has no VM to run it
        // with. `Class#toString` itself must NOT be rerouted, or it would
        // recurse; a receiver whose static class implements the override is
        // dispatched directly below.
        if self.has_tostring_override() {
            let own_override = self.infer_class(sc, recv).is_some_and(|c| {
                self.classes
                    .get(&c)
                    .is_some_and(|m| m.methods.contains_key("toString"))
            });
            if name == "toString" && args.is_empty() && !own_override {
                self.compile_expr(sc, recv)?;
                self.b.emit(Op::CallBuiltin(KT_DISPLAY, 1), line);
                return Ok(Type::String);
            }
            // Only `joinToString()` / `joinToString(sep)` take this display
            // fast path. Every longer form carries an affix, a limit, or a
            // transform, and has to reach the full member (or the HOF) below.
            if name == "joinToString" && args.len() <= 1 && !args.iter().any(is_lambda) {
                self.compile_expr(sc, recv)?;
                for a in args {
                    let t = self.compile_expr(sc, a)?;
                    self.emit_display(t);
                }
                self.b
                    .emit(Op::CallBuiltin(KT_JOIN, args.len() as u8), line);
                return Ok(Type::String);
            }
        }
        // An extension function on this receiver's type. Kotlin resolves a
        // MEMBER of the same name first — an extension can never shadow one — so
        // a receiver whose static class declares the name at this arity skips
        // this arm and dispatches virtually below.
        // A member PROPERTY wins over an extension property of the same name
        // the same way (`class Q(val v: Int)` beside `val Q.v get() = -1`).
        let member_wins = self.infer_class(sc, recv).is_some_and(|c| {
            self.classes.get(&c).is_some_and(|m| {
                m.methods.get(name).is_some_and(|s| s.accepts(args.len()))
                    || (args.is_empty() && m.prop(name).is_some())
            })
        });
        let skip_ext = self.skip_ext_recv == Some(recv as *const Expr);
        if !member_wins {
            // A receiver the frontend cannot type, in a program declaring
            // extensions of this name on USER classes: which one applies — or
            // none, `3.also { }.plus(1)` being `Int.plus` beside an
            // `operator fun Box.plus(o: Box)` — is a RUNTIME question.
            let cands = self.class_ext_candidates(sc, recv, name, args.len());
            if !cands.is_empty() && !skip_ext {
                return self.compile_ext_chain(sc, recv, name, args, safe, line, cands);
            }
            // The chain's own fallback half must not land on one of those
            // class extensions again.
            let resolved = self.resolve_ext(sc, recv, name).filter(|(_, s)| {
                !(skip_ext
                    && s.owner
                        .as_ref()
                        .is_some_and(|o| self.classes.contains_key(o)))
            });
            if let Some((sub, sig)) = resolved {
                let full = self.expand_args(name, sig.owner.as_deref(), &sig.params, args)?;
                self.mark_inlined_lambdas(&sig, &full);
                self.compile_expr(sc, recv)?;
                self.compile_call_args(sc, &sig.params, &full)?;
                let idx = self.b.add_name(&sub);
                self.b.emit(Op::Call(idx, (full.len() + 1) as u8), line);
                return Ok(sig.ret);
            }
        }
        // Every arm from here to the user-class dispatch below intercepts a
        // STDLIB extension by name (`map`, `filter`, `let`, `thenBy`, …). A
        // member declared on the receiver's static class wins over any
        // extension in Kotlin, so `Box(2).map { … }` on a class declaring
        // `fun <R> map(f: (T) -> R)` must reach that method, not the
        // collection HOF that answered `unresolved reference: map on Box`.
        // `xs += x` / `xs -= x` spelled on a value (`m[k]!! += 2`): a mutable
        // collection's `plusAssign`/`minusAssign` is `add`/`addAll`/`remove`/
        // `removeAll`, by whether the operand is itself a collection.
        if matches!(name, "plusAssign" | "minusAssign") && args.len() == 1 && !member_wins {
            let many = matches!(
                self.infer_class(sc, &args[0]).as_deref(),
                Some(
                    "List"
                        | "MutableList"
                        | "Set"
                        | "MutableSet"
                        | "Collection"
                        | "Iterable"
                        | "Sequence"
                )
            );
            let member = match (name, many) {
                ("plusAssign", false) => "add",
                ("plusAssign", true) => "addAll",
                (_, false) => "remove",
                (_, true) => "removeAll",
            };
            self.compile_member(sc, recv, member, args, safe, line)?;
            self.b.emit(Op::Pop, line);
            self.b.emit(Op::Extended(KT_UNIT, 0), line);
            return Ok(Type::Unit);
        }
        // `+x` on a number is the number itself.
        if name == "unaryPlus"
            && args.is_empty()
            && !member_wins
            && matches!(
                self.infer(sc, recv),
                Type::Int | Type::Long | Type::Double | Type::Float
            )
        {
            return self.compile_expr(sc, recv);
        }
        // `r.mapCatching(f)` / `r.recoverCatching(f)` are `fold`s whose
        // transforming half runs inside `runCatching`, so an exception the
        // transform throws becomes the failure:
        // `r.fold({ v -> runCatching { f(v) } }, { e -> Result.failure(e) })`.
        if !member_wins && matches!(name, "mapCatching" | "recoverCatching") && args.len() == 1 {
            let v = format!("$catching{}", self.b.current_pos());
            let lam = |p: &str, body: Expr| Expr::Lambda {
                params: vec![(p.to_string(), Type::Unknown)],
                body: vec![Stmt::new(line, StmtKind::Expr(body))],
                catch_tag: None,
            };
            let catching = Expr::Call {
                name: "runCatching".to_string(),
                args: vec![Expr::Lambda {
                    params: Vec::new(),
                    body: vec![Stmt::new(
                        line,
                        StmtKind::Expr(Expr::Invoke {
                            target: Box::new(args[0].clone()),
                            args: vec![Expr::Var(v.clone())],
                            line,
                        }),
                    )],
                    catch_tag: None,
                }],
                line,
            };
            let wrap = |kind: &str| Expr::MethodCall {
                recv: Box::new(Expr::Var("Result".to_string())),
                name: kind.to_string(),
                args: vec![Expr::Var(v.clone())],
                safe: false,
                line,
            };
            let (on_success, on_failure) = if name == "mapCatching" {
                (lam(&v, catching), lam(&v, wrap("failure")))
            } else {
                (lam(&v, wrap("success")), lam(&v, catching))
            };
            return self.compile_member(sc, recv, "fold", &[on_success, on_failure], safe, line);
        }
        // The lambda-taking `Result` members. Routed before the collection HOFs
        // because `map`/`getOrElse` are spelled the same there and mean
        // something else — the receiver's static class is what tells them apart.
        if !member_wins
            && matches!(
                name,
                "getOrElse" | "onSuccess" | "onFailure" | "map" | "recover"
            )
            && args.len() == 1
            && self.infer_class(sc, recv).as_deref() == Some("Result")
        {
            self.compile_expr(sc, recv)?;
            self.compile_expr(sc, &args[0])?;
            let nidx = self.b.add_constant(Value::str(name.to_string()));
            self.b.emit(Op::LoadConst(nidx), line);
            self.b.emit(Op::CallBuiltin(KT_RESULT_HOF, 0), line);
            return Ok(Type::Unknown);
        }
        // Collection higher-order functions take a first-class lambda VALUE (a
        // trailing-lambda literal or a passed closure) and invoke it per element
        // at runtime via the `KT_COLL_HOF` builtin.
        if !member_wins && is_coll_hof(name) && !args.is_empty() {
            return self.compile_coll_hof(sc, recv, name, args, line);
        }
        // The overloaded forms route by whether a lambda was actually written.
        if !member_wins && is_optional_hof(name) && args.last().is_some_and(is_lambda) {
            return self.compile_coll_hof(sc, recv, name, args, line);
        }
        // `cmp.thenBy { … }` / `thenByDescending` extend a comparator with a
        // tiebreak key. The receiver is a `Comparator`, not a collection, so
        // this must precede nothing in particular — but it must not fall into
        // the member dispatch, which would look for the name on a heap kind
        // that has no members at all.
        if !member_wins
            && matches!(name, "thenBy" | "thenByDescending")
            && args.len() == 1
            && is_lambda(&args[0])
        {
            self.compile_expr(sc, recv)?;
            self.lambda_hint = Some(vec![(Type::Unknown, Type::Unknown)]);
            self.compile_expr(sc, &args[0])?;
            self.lambda_hint = None;
            let nidx = self.b.add_constant(Value::str(name.to_string()));
            self.b.emit(Op::LoadConst(nidx), line);
            self.b.emit(Op::CallBuiltin(KT_COMPARATOR, 1), line);
            return Ok(Type::Obj);
        }
        // Scope functions on any receiver. They split two ways: `let`/`also`/
        // `takeIf`/`takeUnless` hand the receiver to the block as the parameter
        // `it`, while `run`/`apply` bind it as the block's `this` — which is
        // what makes `"abc".run { length }` read a member with no qualifier.
        // The two are one lowering: both invoke a one-parameter closure with the
        // receiver, and only the parameter's NAME differs.
        if !member_wins && is_scope_fn(name) && args.len() == 1 {
            let rty = self.infer(sc, recv);
            let relem = self.infer_elem(sc, recv);
            let rcls = self.infer_class(sc, recv);
            self.compile_expr(sc, recv)?;
            if is_recv_scope_fn(name) {
                self.lambda_recv = Some((rty, rcls));
            } else {
                self.lambda_hint = Some(vec![(rty, relem)]);
            }
            self.compile_expr(sc, &args[0])?; // the lambda → closure value
            self.lambda_recv = None;
            self.lambda_hint = None;
            let nidx = self.b.add_constant(Value::str(name.to_string()));
            self.b.emit(Op::LoadConst(nidx), line);
            self.b.emit(Op::CallBuiltin(KT_SCOPE_FN, 0), line);
            return Ok(Type::Unknown);
        }
        // A statically-known user class: dispatch a user method, read a property
        // directly, or route a `data` member.
        let static_cls = self.infer_class(sc, recv);
        if let Some(cls) = &static_cls {
            if let Some(meta) = self.classes.get(cls).cloned() {
                // A user-declared method. The receiver's *runtime* class may be
                // any subtype of its static one, so the call resolves against
                // every candidate implementation (see [`Compiler::candidates`]).
                if let Some(sig) = meta.methods.get(name).cloned() {
                    let full = self.expand_args(
                        &format!("method {name} on {cls}"),
                        Some(cls),
                        &sig.params,
                        args,
                    )?;
                    let cands = self.candidates(Some(cls), name, sig.arity);
                    if !cands.is_empty() {
                        // A subclass that overrides this getter with STORAGE
                        // has no method to land in, so the tag test — and its
                        // host field-read fallback — must stay.
                        let targets = if sig.arity == 0 && self.stored_override_below(cls, name) {
                            Targets::dynamic(&cands)
                        } else {
                            Targets::statik(&cands)
                        };
                        self.emit_virtual_call(sc, recv, name, &full, targets, line)?;
                        // The result's width has to be the one `Compiler::infer`
                        // reports for the same node, or a type-variable result
                        // would narrow on one path and not the other.
                        return Ok(self.method_ret(sc, recv, &sig, args));
                    }
                }
                // A stored property read.
                if args.is_empty() {
                    // …unless a subclass overrides it with a GETTER, a
                    // zero-argument method: the instance may be of that
                    // subclass, so the read resolves by runtime class, falling
                    // back to the field for every other one.
                    let overriders = self.candidates(Some(cls), name, 0);
                    if meta.prop(name).is_some() && !overriders.is_empty() {
                        self.emit_virtual_call(
                            sc,
                            recv,
                            name,
                            &[],
                            Targets::dynamic(&overriders),
                            line,
                        )?;
                        return Ok(Type::Unknown);
                    }
                    if let Some(p) = meta.prop(name).cloned() {
                        // A delegated property has no storage: the read is the
                        // delegate's `getValue(thisRef, property)`.
                        if let Some(dc) = &p.delegate {
                            if dc != HOST_DELEGATE && !self.classes.contains_key(dc) {
                                return Err(format!(
                                    "property {name}: delegate {dc} is not a class declaring \
                                     `operator fun getValue`"
                                ));
                            }
                            self.emit_delegate_head(sc, recv, name, line)?;
                            self.emit_delegate_get_call(Some(dc), line);
                            return Ok(p.ty);
                        }
                        // Resolved before the receiver is lowered, so the answer
                        // is read off the scope the read is written against —
                        // and it must equal what `Compiler::infer` reports for
                        // this node, since that is what decides whether the
                        // enclosing arithmetic wraps at 32 bits.
                        let ty = match p.type_param_of {
                            Some(k) => self.type_arg_at(sc, recv, k).ty,
                            None => p.ty,
                        };
                        self.compile_expr(sc, recv)?;
                        let nidx = self.b.add_constant(Value::str(name.to_string()));
                        self.b.emit(Op::LoadConst(nidx), line);
                        self.b.emit(Op::Extended(KT_GETFIELD, 0), line);
                        // A `by lazy` property stores a cell; reading it is what
                        // runs the thunk, the first time.
                        if p.lazy {
                            self.b.emit(Op::CallBuiltin(KT_LAZY_GET, 0), line);
                        }
                        return Ok(ty);
                    }
                }
                // A property that HOLDS a function value, called through the
                // receiver: `box.f(5)`. The class declares no method `f`, so
                // this is a field read followed by an invocation — without it
                // the property read above would silently swallow the arguments
                // and yield the closure itself.
                if !args.is_empty() && !meta.methods.contains_key(name) {
                    if let Some(p) = meta.prop(name).cloned() {
                        self.compile_expr(sc, recv)?;
                        let nidx = self.b.add_constant(Value::str(name.to_string()));
                        self.b.emit(Op::LoadConst(nidx), line);
                        self.b.emit(Op::Extended(KT_GETFIELD, 0), line);
                        if p.lazy {
                            self.b.emit(Op::CallBuiltin(KT_LAZY_GET, 0), line);
                        }
                        for a in args {
                            self.compile_expr(sc, a)?;
                        }
                        self.b
                            .emit(Op::CallBuiltin(KT_CLOSURE_CALL, args.len() as u8), line);
                        return Ok(Type::Unknown);
                    }
                }
                // `data class` synthesized `copy(...)` — clone with positional
                // overrides applied in declaration order.
                if meta.is_data && name == "copy" {
                    return self.compile_copy(sc, recv, &meta, args, line);
                }
                // Other members (`toString`/`equals`/`hashCode`/`componentN`)
                // fall through to the host dispatch below.
            }
        }
        // An untyped receiver (a lambda parameter, a `List` element, a `when`
        // subject) that names a user method: decide by runtime class tag, with
        // the host stdlib dispatch as the fallback arm.
        //
        // A receiver whose coarse type is a PRIMITIVE is excluded: no user class
        // instance is an `Int`/`Long`/`Double`/`Boolean`/`Char`/`String`, so the
        // runtime tag can only ever take the fallback arm — and taking it that
        // way LOSES the receiver's static width, which the members below push
        // along as an argument. `(-7L).hashCode()` is `6` in Kotlin (the `Long`
        // fold) and `-7` under the 32-bit one; it answered `-7` in any program
        // where some user class happened to declare `hashCode`, because that
        // made the candidate list non-empty and swallowed the call here.
        //
        // A receiver typed `Any`, or a user class that does not declare the
        // member, reaches here too: the program compiled, so a smart cast the
        // frontend does not track (`if (a is Dog) a.fetch()` with `a: Animal`)
        // narrowed it to a subtype that does, and the candidates are that
        // class's subtypes.
        let narrowed_from = match static_cls.as_deref() {
            None | Some("Any") => Some(None),
            // A marker interface (`Iterator`, `Comparable`, …) is not a class
            // here, so a value typed as one — an `object : Iterator<T>` handed
            // back from a function — may be an instance of any implementor.
            Some(c) if is_marker_supertype(c) => Some(None),
            Some(c) => self
                .classes
                .get(c)
                .filter(|m| !m.methods.contains_key(name) && m.prop(name).is_none())
                .map(|_| Some(c)),
        };
        if let Some(within) = narrowed_from.filter(|_| !is_primitive_recv(self.infer(sc, recv))) {
            let cands = self.candidates(within, name, args.len());
            if !cands.is_empty() {
                // The receiver's class is not known, but the candidates agree on a
                // signature, so defaults, named arguments and receiver lambdas
                // bind against it exactly as they would for a known class.
                let sigs: Vec<FnSig> = cands
                    .iter()
                    .filter_map(|(t, _)| self.classes.get(t)?.methods.get(name).cloned())
                    .collect();
                let same = sigs.first().is_some_and(|f| {
                    sigs.iter().all(|s| {
                        s.arity == f.arity
                            && s.params
                                .iter()
                                .zip(&f.params)
                                .all(|(a, b)| a.name == b.name)
                    })
                });
                let full = match sigs.first() {
                    Some(f) if same => self.expand_args(
                        &format!("method {name}"),
                        Some(&cands[0].0),
                        &f.params,
                        args,
                    )?,
                    _ => args.to_vec(),
                };
                self.emit_virtual_call(sc, recv, name, &full, Targets::dynamic(&cands), line)?;
                return Ok(self.virtual_ret_type(&cands, name));
            }
        }
        // A `data class` `copy` whose receiver's class the frontend cannot see.
        // `xs.map { it.copy(y = 5) }` and `xs[0].copy(9)` are the canonical
        // Kotlin update idiom and neither has a written-down type: `copy` is
        // GENERATED rather than declared, so it is in no candidate set, and
        // every form of it — named, positional, and bare — was an unresolved
        // reference here.
        if name == "copy" && static_cls.is_none() {
            return self.compile_dynamic_copy(sc, recv, args, line);
        }
        // `f.invoke(args)` on a function value — the explicit spelling of
        // `f(args)`. A user class declaring its own `invoke` was already
        // dispatched above, so reaching here means the receiver is a closure.
        if name == "invoke" {
            self.compile_expr(sc, recv)?;
            for a in args {
                self.compile_expr(sc, a)?;
            }
            self.b
                .emit(Op::CallBuiltin(KT_CLOSURE_CALL, args.len() as u8), line);
            return Ok(Type::Unknown);
        }
        // The bitwise members (reached from their infix spelling, `x shl 4`).
        // `and`/`or`/`xor` cannot widen a value, so they only need a static
        // result type; the shifts and `inv` also need the RECEIVER'S WIDTH,
        // because Kotlin masks an `Int` shift count at 31 and truncates the
        // result to 32 bits where a `Long` masks at 63 and keeps all 64 (`1 shl
        // 32` is 1, `1L shl 32` is 4294967296). Every integer is one `i64` at
        // runtime, so the width cannot be recovered there — it is pushed as a
        // trailing argument and one host arm serves both.
        // `hashCode()` folds an `Int` and a `Long` differently (`(-1).hashCode()`
        // is -1, `(-1L).hashCode()` is 0) and the two share one runtime
        // representation, so the receiver's static width rides along exactly as
        // it does for the shifts below.
        // `n.toByte()` / `n.toShort()` on an `Int` — which is never boxed, so
        // the value is a bare integer — truncate with the native shifts, as
        // `emit_wrap32` does at 32 bits: `b++` on a `Byte` lowers to one, and a
        // host call there would take the loop out of the JIT.
        if matches!(name, "toByte" | "toShort")
            && args.is_empty()
            && !safe
            && self.infer(sc, recv) == Type::Int
        {
            self.compile_expr(sc, recv)?;
            let shift = if name == "toByte" { 56 } else { 48 };
            self.b.emit(Op::LoadInt(shift), line);
            self.b.emit(Op::Shl, line);
            self.b.emit(Op::LoadInt(shift), line);
            self.b.emit(Op::Shr, line);
            return Ok(if name == "toByte" {
                Type::Byte
            } else {
                Type::Short
            });
        }
        if name == "hashCode" && args.is_empty() {
            let rt = self.infer(sc, recv);
            self.compile_expr(sc, recv)?;
            self.b
                .emit(Op::LoadInt(if rt == Type::Long { 64 } else { 32 }), line);
            let nidx = self.b.add_constant(Value::str(name.to_string()));
            self.b.emit(Op::LoadConst(nidx), line);
            self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 1), line);
            return Ok(Type::Int);
        }
        if (matches!(name, "shl" | "shr" | "ushr" | "inv" | "and" | "or" | "xor")
            && args.len() == usize::from(name != "inv"))
            || (is_width_bit_member(name)
                && args.len() == usize::from(matches!(name, "rotateLeft" | "rotateRight")))
        {
            let rt = self.infer(sc, recv);
            if matches!(rt, Type::Int | Type::Long | Type::Unknown) {
                let ty = if rt == Type::Long && !name.starts_with("count") {
                    Type::Long
                } else {
                    Type::Int
                };
                if matches!(name, "shl" | "shr" | "ushr" | "inv") || is_width_bit_member(name) {
                    self.compile_expr(sc, recv)?;
                    for a in args {
                        self.compile_expr(sc, a)?;
                    }
                    self.b
                        .emit(Op::LoadInt(if rt == Type::Long { 64 } else { 32 }), line);
                    let nidx = self.b.add_constant(Value::str(name.to_string()));
                    self.b.emit(Op::LoadConst(nidx), line);
                    self.b
                        .emit(Op::CallBuiltin(KT_METHOD_VM, args.len() as u8 + 1), line);
                } else {
                    self.emit_kt_method(sc, recv, name, args, line)?;
                }
                return Ok(ty);
            }
        }
        // `sum()` answers at the ELEMENT width: an `Int` collection's total
        // wraps at 32 bits (`listOf(Int.MAX_VALUE, 1).sum()` is
        // `Int.MIN_VALUE`). Every integer is one `i64` at run time and an
        // `IntArray` and a `LongArray` hold the same values, so the host sums at
        // 64 bits and the width is applied here, from the static element type.
        if name == "sum"
            && args.is_empty()
            && !safe
            && self.index_elem_ty(sc, recv).promoted() == Type::Int
        {
            self.emit_kt_method(sc, recv, name, args, line)?;
            self.emit_wrap32();
            return Ok(Type::Int);
        }
        self.emit_kt_method(sc, recv, name, args, line)
    }

    /// The `(runtime tag, owning type)` pairs a call to `name` on a receiver of
    /// static class `cls` may land in: every instantiable type that is `cls` or
    /// a subtype of it and implements `name` at the requested arity. `cls` of
    /// `None` means "receiver type unknown" — every implementor is a candidate.
    /// Whether some instantiable subtype of `cls` stores a property `name` in
    /// place of the getter `cls` sees — `override val tag = "x"` over an
    /// `open val tag: String get() = …`.
    fn stored_override_below(&self, cls: &str, name: &str) -> bool {
        self.classes.values().any(|m| {
            !m.is_interface
                && !m.is_abstract
                && m.mro.iter().any(|a| a == cls)
                && !m.methods.contains_key(name)
                && m.prop(name).is_some()
        })
    }

    fn candidates(&self, cls: Option<&str>, name: &str, argc: usize) -> Vec<(String, String)> {
        let Some(all) = self.method_index.get(name) else {
            return Vec::new();
        };
        all.iter()
            .filter(|(tag, _)| match cls {
                Some(c) => self
                    .classes
                    .get(tag)
                    .is_some_and(|m| m.mro.iter().any(|a| a == c)),
                None => true,
            })
            .filter(|(tag, _)| {
                self.classes
                    .get(tag)
                    .and_then(|m| m.methods.get(name))
                    .is_some_and(|s| s.accepts(argc))
            })
            .cloned()
            .collect()
    }

    /// The declared return type shared by every candidate implementation, or
    /// `Unknown` when they disagree (nothing then relies on it statically).
    fn virtual_ret_type(&self, cands: &[(String, String)], name: &str) -> Type {
        let mut ty: Option<Type> = None;
        for (tag, _) in cands {
            let Some(sig) = self.classes.get(tag).and_then(|m| m.methods.get(name)) else {
                return Type::Unknown;
            };
            match ty {
                Some(t) if t != sig.ret => return Type::Unknown,
                _ => ty = Some(sig.ret),
            }
        }
        ty.unwrap_or(Type::Unknown)
    }

    /// Emit a call to `recv.name(args)` against a candidate set.
    ///
    /// A single candidate owner needs no test — every instance that reaches this
    /// site runs the same body, so the call is a direct `Op::Call` and the
    /// program pays nothing for the hierarchy. Otherwise the receiver is
    /// evaluated once into a slot, its runtime class tag read with
    /// [`KT_CLASSOF`], and each candidate's tag compared in turn; a receiver
    /// matching none falls through to the host stdlib dispatch, which is what
    /// keeps `x.length` working when `x` is a `String` rather than an instance.
    fn emit_virtual_call(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        targets: Targets<'_>,
        line: u32,
    ) -> Result<(), String> {
        let Targets { cands, static_recv } = targets;
        let owners: HashSet<&str> = cands.iter().map(|(_, o)| o.as_str()).collect();
        // One owner and a receiver whose class is already known: every instance
        // reaching this site runs the same body, so the call is direct and the
        // program pays nothing for the hierarchy.
        //
        // With an UNKNOWN receiver it is not the same call. The candidate set is
        // then "every class that declares `name`", and the receiver may be none
        // of them — so a direct call sends an `Int` into a user body. One class
        // declaring `hashCode` was enough to make `(0).hashCode()` run it and
        // fail with `unresolved reference` on the class's own field, in any
        // program that declared such an override.
        if owners.len() == 1 && static_recv {
            let owner = cands[0].1.clone();
            self.compile_expr(sc, recv)?;
            for a in args {
                self.compile_expr(sc, a)?;
            }
            let idx = self.b.add_name(&method_sub_name(&owner, name));
            self.b.emit(Op::Call(idx, (args.len() + 1) as u8), line);
            return Ok(());
        }
        let mark = sc.enter();
        self.compile_expr(sc, recv)?;
        let rslot = sc.temp();
        self.b.emit(Op::SetSlot(rslot), line);
        self.b.emit(Op::GetSlot(rslot), line);
        self.b.emit(Op::Extended(KT_CLASSOF, 0), line);
        let cslot = sc.temp();
        self.b.emit(Op::SetSlot(cslot), line);

        let mut done: Vec<usize> = Vec::new();
        for (tag, owner) in cands {
            self.b.emit(Op::GetSlot(cslot), line);
            let c = self.b.add_constant(Value::str(tag.clone()));
            self.b.emit(Op::LoadConst(c), line);
            self.b.emit(Op::StrEq, line);
            let miss = self.b.emit(Op::JumpIfFalse(0), line);
            self.b.emit(Op::GetSlot(rslot), line);
            for a in args {
                self.compile_expr(sc, a)?;
            }
            let idx = self.b.add_name(&method_sub_name(owner, name));
            self.b.emit(Op::Call(idx, (args.len() + 1) as u8), line);
            done.push(self.b.emit(Op::Jump(0), line));
            let next = self.b.current_pos();
            self.b.patch_jump(miss, next);
        }
        // Fallback: the universal host member dispatch on the stored receiver.
        self.b.emit(Op::GetSlot(rslot), line);
        for a in args {
            self.compile_expr(sc, a)?;
        }
        let nidx = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(nidx), line);
        self.b
            .emit(Op::CallBuiltin(KT_METHOD_VM, args.len() as u8), line);
        let end = self.b.current_pos();
        for j in done {
            self.b.patch_jump(j, end);
        }
        sc.exit(mark);
        Ok(())
    }

    /// Lower a `copy` whose receiver's class is not known until run time.
    ///
    /// A declared method reaches [`Self::emit_virtual_call`], which switches on
    /// the runtime class tag. `copy` cannot: it is GENERATED for every `data
    /// class` rather than declared, so it appears in no candidate set. This is
    /// the same switch built over the data classes instead — and it has to be a
    /// switch rather than one host-side field splice, for two reasons that both
    /// come from the receiver's own class:
    ///
    ///   * Kotlin's generated `copy` CALLS THE PRIMARY CONSTRUCTOR, so a class
    ///     with an `init` block or a body property re-runs them. Splicing
    ///     fields would skip both.
    ///   * Each class binds its OWN parameter names, so `it.copy(y = 5)` means
    ///     a different slot per class. That is why every arm compiles the
    ///     arguments itself, exactly as `emit_virtual_call` does.
    ///
    /// Only the classes whose parameter list ACCEPTS these arguments get an
    /// arm; if none does, the binding error from the first data class is
    /// reported rather than a silent fall-through to the unresolved-reference
    /// fault.
    fn compile_dynamic_copy(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        // Deterministic order: the switch is over string tags, so two
        // compilations of one program must lay the arms out the same way.
        let mut datas: Vec<ClassMeta> = self
            .classes
            .values()
            .filter(|m| m.is_data)
            .cloned()
            .collect();
        datas.sort_by(|a, b| a.name.cmp(&b.name));

        let mut arms: Vec<(ClassMeta, Vec<Option<&Expr>>)> = Vec::new();
        let mut first_err = None;
        for meta in datas {
            let names: Vec<String> = meta.ctor_params.iter().map(|p| p.name.clone()).collect();
            match bind_args(&format!("{}.copy", meta.name), &names, args) {
                Ok(slots) => arms.push((meta, slots)),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            };
        }
        // A `Pair`/`Triple` receiver — the stdlib's own data classes — binds
        // the same arguments against `first`/`second`/`third`, and is tried
        // after every user data class at run time.
        let tuple_names: Vec<String> = ["first", "second", "third"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let tuple = bind_args("Pair.copy", &tuple_names, args).ok();
        if arms.is_empty() && tuple.is_none() {
            return Err(
                first_err.unwrap_or_else(|| "copy: no data class in this program".to_string())
            );
        }

        let mark = sc.enter();
        self.compile_expr(sc, recv)?;
        let rslot = sc.temp();
        self.b.emit(Op::SetSlot(rslot), line);
        self.b.emit(Op::GetSlot(rslot), line);
        self.b.emit(Op::Extended(KT_CLASSOF, 0), line);
        let cslot = sc.temp();
        self.b.emit(Op::SetSlot(cslot), line);

        let mut done: Vec<usize> = Vec::new();
        for (meta, slots) in &arms {
            self.b.emit(Op::GetSlot(cslot), line);
            let c = self.b.add_constant(Value::str(meta.name.clone()));
            self.b.emit(Op::LoadConst(c), line);
            self.b.emit(Op::StrEq, line);
            let miss = self.b.emit(Op::JumpIfFalse(0), line);
            for (i, p) in meta.ctor_params.iter().enumerate() {
                match slots[i] {
                    Some(a) => {
                        self.compile_expr(sc, a)?;
                    }
                    None => {
                        // Unwritten parameters keep the receiver's value, read
                        // back off the instance the way the static lowering
                        // reads them.
                        self.b.emit(Op::GetSlot(rslot), line);
                        let nidx = self.b.add_constant(Value::str(p.name.clone()));
                        self.b.emit(Op::LoadConst(nidx), line);
                        self.b.emit(Op::Extended(KT_GETFIELD, 0), line);
                    }
                }
            }
            let idx = self.b.add_name(&ctor_sub_name(&meta.name));
            self.b
                .emit(Op::Call(idx, meta.ctor_params.len() as u8), line);
            done.push(self.b.emit(Op::Jump(0), line));
            let next = self.b.current_pos();
            self.b.patch_jump(miss, next);
        }
        // No arm matched: the receiver is not one of the data classes whose
        // parameters these arguments fit. Fall through to the host member
        // dispatch, which raises the same `unresolved reference: copy on X`
        // any other unknown member does — naming the class it actually was.
        self.b.emit(Op::GetSlot(rslot), line);
        match &tuple {
            // Every component, written or not, then a bit mask of the written
            // ones: a `null` argument is a value like any other, so absence
            // cannot ride in the component slot itself.
            Some(slots) => {
                let mut written = 0;
                for (i, s) in slots.iter().enumerate() {
                    match s {
                        Some(a) => {
                            self.compile_erased(sc, a)?;
                            written |= 1 << i;
                        }
                        None => {
                            self.b.emit(Op::LoadUndef, line);
                        }
                    }
                }
                self.b.emit(Op::LoadInt(written), line);
                let nidx = self.b.add_constant(Value::str("#tupleCopy".to_string()));
                self.b.emit(Op::LoadConst(nidx), line);
                self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 4), line);
            }
            None => {
                let nidx = self.b.add_constant(Value::str("copy".to_string()));
                self.b.emit(Op::LoadConst(nidx), line);
                self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), line);
            }
        }
        let end = self.b.current_pos();
        for j in done {
            self.b.patch_jump(j, end);
        }
        sc.exit(mark);
        Ok(Type::Obj)
    }

    /// Lower `super.m(args)` inside a method: resolve `m` against the enclosing
    /// class's ancestry — the nearest supertype that *implements* it — and call
    /// that body directly with the current `this`.
    fn compile_super_call(
        &mut self,
        sc: &mut Scope,
        qualifier: Option<&str>,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        let cls = self
            .cur_class
            .clone()
            .ok_or_else(|| format!("`super` outside a class (line {line})"))?;
        let meta = self.classes[&cls].clone();
        let implements = |a: &str| {
            self.classes
                .get(a)
                .is_some_and(|m| m.own_methods.contains(name))
        };
        // `super<T>.m()` names the supertype to run — the reason to write it is
        // that more than one supertype implements `m`, so resolving it by
        // supertype-list order (what the unqualified form does) would pick the
        // wrong body. `T` must be a *direct* supertype, as in Kotlin.
        let owner = match qualifier {
            Some(t) => {
                if !meta.parents.iter().any(|p| p == t) {
                    return Err(format!(
                        "{t} is not a direct supertype of {cls} (line {line})"
                    ));
                }
                if !implements(t) {
                    return Err(format!("{t} does not implement `{name}` (line {line})"));
                }
                t.to_string()
            }
            None => meta.mro[1..]
                .iter()
                .find(|a| implements(a))
                .cloned()
                .ok_or_else(|| {
                    format!("no supertype of {cls} implements `{name}` (line {line})")
                })?,
        };
        self.compile_expr(sc, &Expr::Var("this".into()))?;
        for a in args {
            self.compile_expr(sc, a)?;
        }
        let idx = self.b.add_name(&method_sub_name(&owner, name));
        self.b.emit(Op::Call(idx, (args.len() + 1) as u8), line);
        Ok(self
            .classes
            .get(&owner)
            .and_then(|m| m.methods.get(name))
            .map(|s| s.ret)
            .unwrap_or(Type::Unknown))
    }

    /// Emit a generic `KT_METHOD` host dispatch: push the receiver, then the
    /// arguments deepest-first, then the member name, and dispatch.
    fn emit_kt_method(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        self.compile_expr(sc, recv)?;
        for a in args {
            self.compile_expr(sc, a)?;
        }
        let nidx = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(nidx), line);
        self.b
            .emit(Op::CallBuiltin(KT_METHOD_VM, args.len() as u8), line);
        Ok(self.long_member_ret(sc, recv, name, args))
    }

    /// Lower a `data class` `copy(...)`: build a fresh instance whose fields are
    /// the receiver's, with the positional arguments overriding the leading
    /// properties (`p.copy(newX)` overrides the first property only).
    fn compile_copy(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        meta: &ClassMeta,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        // `copy` is where named arguments earn their keep — `p.copy(y = 2)`
        // rewrites one property and inherits the rest.
        let names: Vec<String> = meta.ctor_params.iter().map(|p| p.name.clone()).collect();
        let slots = bind_args(&format!("{}.copy", meta.name), &names, args)?;
        let mark = sc.enter();
        self.compile_expr(sc, recv)?; // [recv]
        let rslot = sc.temp();
        self.b.emit(Op::SetSlot(rslot), 0);
        // The arguments run in WRITTEN order after the receiver —
        // `d.copy(b = g(), a = h())` runs `g` first — so a reordered list is
        // bound to hidden locals here and read back in declaration order.
        let hoisted = hoist_written_order(&slots, args, false);
        if let Some((binds, _)) = &hoisted {
            for (name, init) in binds {
                let ty = self.compile_expr(sc, init)?;
                let class = self.infer_class(sc, init);
                let slot = sc.declare_obj(name, ty, false, class);
                self.b.emit(Op::SetSlot(slot), 0);
            }
        }
        for (i, p) in meta.ctor_params.iter().enumerate() {
            let read = hoisted.as_ref().and_then(|h| h.1[i].as_ref());
            match read.or(slots[i]) {
                Some(a) => {
                    self.compile_expr(sc, a)?;
                }
                None => {
                    // Keep the receiver's current value for this property.
                    self.b.emit(Op::GetSlot(rslot), 0);
                    let nidx = self.b.add_constant(Value::str(p.name.clone()));
                    self.b.emit(Op::LoadConst(nidx), 0);
                    self.b.emit(Op::Extended(KT_GETFIELD, 0), 0);
                }
            }
        }
        // Kotlin's generated `copy` *calls the primary constructor*, so a data
        // class under a superclass re-runs its `: Super(args)` header rather
        // than carrying the receiver's base fields over — which matters as soon
        // as those arguments are written in terms of the constructor
        // parameters.
        let idx = self.b.add_name(&ctor_sub_name(&meta.name));
        self.b
            .emit(Op::Call(idx, meta.ctor_params.len() as u8), line);
        sc.exit(mark);
        Ok(Type::Obj)
    }

    /// Build a first-class lambda value at its literal site. The body is queued
    /// for emission as a subroutine (`compile_lambda_body`); here we push each
    /// captured upvalue (read from the enclosing frame), then the body's name
    /// index, parameter count, and capture count, and register the closure via
    /// the `KT_MAKE_CLOSURE` builtin (which returns a `Value::Obj` handle). An
    /// implicit-`it` lambda (no explicit params) takes one parameter, `it`.
    fn compile_lambda(
        &mut self,
        sc: &mut Scope,
        params: &[(String, Type)],
        body: &[Stmt],
        catch_tag: Option<&str>,
    ) -> Result<Type, String> {
        // A receiver-scope block (`x.apply { … }`) takes the receiver as `this`
        // rather than as `it`, so it gets no implicit `it` at all.
        let recv = self.lambda_recv.take();
        let recv_it = std::mem::take(&mut self.lambda_recv_it);
        let zero_arity = self.zero_arity_body.take() == Some(body.as_ptr());
        let frame = self.lambda_frame.remove(&(body.as_ptr() as usize));
        // An unparameterized lambda has the single implicit parameter `it` —
        // unless the function type it is passed as takes none.
        let declared: Vec<(String, Type)> =
            if params.is_empty() && (recv.is_none() || recv_it) && !zero_arity {
                vec![("it".to_string(), Type::Unknown)]
            } else {
                params.to_vec()
            };
        // A parameter the source did not annotate takes its type from the call
        // site (see [`Compiler::lambda_hint`]), which is what lets `it` inside
        // `listOf(1, 2).map { … }` be an `Int` rather than a width the frontend
        // has to play safe with.
        let hint = self.lambda_hint.take().unwrap_or_default();
        let mut effective: Vec<(String, Type, Type)> = declared
            .into_iter()
            .enumerate()
            .map(|(i, (n, t))| {
                let (ht, he) = hint
                    .get(i)
                    .copied()
                    .unwrap_or((Type::Unknown, Type::Unknown));
                (n, if t == Type::Unknown { ht } else { t }, he)
            })
            .collect();
        if let Some((rty, _)) = &recv {
            effective.insert(0, ("this".to_string(), *rty, Type::Unknown));
        }
        // Capture the whole visible enclosing environment (by value), minus names
        // the lambda's own parameters shadow. Captures use slots after the params
        // in the body; the push order here matches the body prologue's pop order.
        let caps: Vec<Captured> = if sc.map.len() > CAPTURE_SCAN_FLOOR {
            sc.visible_mentioned(&self.lambda_mentioned(body))
        } else {
            sc.visible()
        }
        .into_iter()
        .filter(|c| !effective.iter().any(|(p, _, _)| *p == c.name))
        .collect();
        for c in &caps {
            self.b.emit(Op::GetSlot(c.slot), 0);
        }
        let id = self.lambdas_seen;
        self.lambdas_seen += 1;
        // The sub name carries the JVM frame the lambda runs as and the body it
        // was written in, which the host reads for a stack trace: the frame is
        // left out where the literal was invoked by its own enclosing body
        // (an inlined stdlib call), as the JVM leaves it out.
        let jvm = self.lambda_ctx.last_mut().map(|c| {
            let method = match &frame {
                // A class lambda's method field is its class's suffix.
                Some(LambdaFrame::Class(var)) => format!("${}${var}$1", c.method),
                _ => {
                    let i = c.next;
                    c.next += 1;
                    if c.token.starts_with("lam:") {
                        format!("{}${i}", c.method)
                    } else {
                        format!("{}$lambda${i}", c.method)
                    }
                }
            };
            (c.class.clone(), method, c.token.clone())
        });
        let mode = match frame {
            None => "",
            Some(LambdaFrame::Own) => "own",
            Some(LambdaFrame::Inlined) => "inl",
            Some(LambdaFrame::Class(_)) => "cls",
        };
        let sub = match &jvm {
            Some((class, method, parent)) => {
                format!("$lambda${id}\x1f{class}\x1f{method}\x1f{parent}\x1f{mode}")
            }
            None => format!("$lambda${id}"),
        };
        let name_idx = self.b.add_name(&sub);
        let jvm = jvm.map(|(class, method, _)| (class, method, id));
        let recv_class = recv.as_ref().and_then(|(_, c)| c.clone());
        self.pending_lambdas.push(PendingLambda {
            name_idx,
            jvm,
            params: effective.clone(),
            captures: caps.clone(),
            body: body.to_vec(),
            // A receiver block over a user class puts THAT class's members in
            // implicit scope, replacing any enclosing one.
            class: recv_class
                .clone()
                .filter(|c| self.classes.contains_key(c))
                .or_else(|| {
                    if recv.is_some() {
                        None
                    } else {
                        self.cur_class.clone()
                    }
                }),
            recv_class,
            local_funs: self.local_funs.clone(),
            local_sigs: self.local_sigs.clone(),
            local_caps: self.local_caps.clone(),
            reified: self.cur_reified.clone(),
            nlr_target: self.nlr_target.clone(),
            catch_tag: catch_tag.map(str::to_string),
        });
        // The body's first line rides on the name operand: the host reads it
        // as the line of a body frame whose ops carry none (`LAMBDA_LINES`).
        let body_line = body.first().map_or(0, |s| s.line);
        self.b.emit(Op::LoadInt(name_idx as i64), body_line);
        self.b.emit(Op::LoadInt(effective.len() as i64), 0);
        self.b.emit(Op::LoadInt(caps.len() as i64), 0);
        self.b.emit(Op::CallBuiltin(KT_MAKE_CLOSURE, 0), 0);
        Ok(Type::Unknown)
    }

    /// Emit a queued lambda body as a subroutine region. Slots hold the
    /// parameters first (`0..n`), then the captured upvalues (`n..n+k`); the
    /// prologue pops the pushed params + captures top-down into those slots. The
    /// body lowers as a block-value (its last expression is the lambda's result),
    /// then a `ReturnValue` hands that value back to the invoking builtin.
    /// A callable reference — `::inc`, `String::length`, `obj::method`.
    ///
    /// Kotlin's own definition is that the reference denotes a FUNCTION, so it
    /// lowers to the lambda that calls it: the arity comes from the callee's
    /// signature and the body is one call with the synthesized parameters
    /// forwarded. Everything downstream — capture, `Op::CallBuiltin`
    /// dispatch, passing it to `map`/`filter`/`sortedBy` — is then the closure
    /// path that already exists, which is why this needs no new runtime.
    ///
    /// The parameter names are unspellable in Kotlin source, so a reference
    /// written inside a lambda cannot collide with `it` or with anything the
    /// program bound.
    /// The declaration of the overloaded member `name` on `meta` whose
    /// parameters the expected function type names — [`Compiler::lambda_hint`],
    /// read from its `skip`-th parameter on (1 past an unbound reference's
    /// receiver). `None` unless exactly one declaration fits.
    fn overload_by_hint(&self, meta: &ClassMeta, name: &str, skip: usize) -> Option<String> {
        if !self.member_overloads.contains(name) {
            return None;
        }
        let hint = self.lambda_hint.as_ref()?;
        let wanted = hint.get(skip..)?;
        let mut fits = meta.methods.iter().filter(|(m, sig)| {
            unmangled(m) == name
                && sig.params.len() == wanted.len()
                && sig
                    .params
                    .iter()
                    .zip(wanted)
                    .all(|(p, (t, _))| *t == Type::Unknown || p.ty == *t)
        });
        let first = fits.next()?;
        fits.next().is_none().then(|| first.0.clone())
    }

    /// The constructor `::C` refers to. With one constructor it is that one.
    /// With several, Kotlin chooses by the expected function type —
    /// [`Compiler::lambda_hint`] — among those of its arity whose parameter
    /// types fit, and a reference that no expected type singles out is an
    /// `overload resolution ambiguity`, as `kotlinc` reports it.
    fn ctor_ref_target(
        &self,
        meta: &ClassMeta,
        name: &str,
        line: u32,
    ) -> Result<Vec<Param>, String> {
        let primary = meta.has_primary.then(|| {
            meta.ctor_params
                .iter()
                .map(|p| p.as_param())
                .collect::<Vec<Param>>()
        });
        let all: Vec<Vec<Param>> = primary
            .into_iter()
            .chain(meta.sec_params.iter().cloned())
            .collect();
        if all.len() <= 1 {
            return Ok(all
                .into_iter()
                .next()
                .unwrap_or_else(|| meta.ctor_params.iter().map(|p| p.as_param()).collect()));
        }
        let fits = |params: &&Vec<Param>| {
            self.lambda_hint.as_ref().is_some_and(|hint| {
                params.len() == hint.len()
                    && params.iter().zip(hint).all(|(p, (t, _))| {
                        *t == Type::Unknown || p.ty == *t || p.ty == Type::Obj && p.class.is_none()
                    })
            })
        };
        let mut fitting = all.iter().filter(fits);
        match (fitting.next(), fitting.next()) {
            (Some(one), None) => Ok(one.clone()),
            _ => Err(format!(
                "overload resolution ambiguity: no single constructor of `{name}` fits `::{name}` (line {line})"
            )),
        }
    }

    fn compile_fun_ref(
        &mut self,
        sc: &mut Scope,
        recv: Option<&Expr>,
        name: &str,
        line: u32,
    ) -> Result<Type, String> {
        let param = |i: usize| format!("<ref{i}>");
        let args = |n: usize| (0..n).map(|i| Expr::Var(param(i))).collect::<Vec<_>>();
        let lam = |n: usize, body: Expr| Expr::Lambda {
            params: (0..n).map(|i| (param(i), Type::Unknown)).collect(),
            body: vec![Stmt::new(line, StmtKind::Expr(body))],
            catch_tag: None,
        };

        let Some(recv) = recv else {
            // `::name` — a top-level function or a constructor.
            if let Some(sig) = self.fun_sig.get(name).or_else(|| self.local_sigs.get(name)) {
                let n = sig.arity;
                let body = Expr::Call {
                    name: name.to_string(),
                    args: args(n),
                    line,
                };
                return self.compile_expr(sc, &lam(n, body));
            }
            if let Some(meta) = self.classes.get(name).cloned() {
                // `::C` names one of C's constructors, all of its parameters
                // counted — including any that carry a default, which is the
                // type Kotlin gives the reference.
                let params = self.ctor_ref_target(&meta, name, line)?;
                let body = Expr::Call {
                    name: name.to_string(),
                    args: args(params.len()),
                    line,
                };
                // The parameters carry the constructor's own types, so the
                // call inside selects the constructor the reference named.
                let lam = Expr::Lambda {
                    params: params
                        .iter()
                        .enumerate()
                        .map(|(i, p)| (param(i), p.ty))
                        .collect(),
                    body: vec![Stmt::new(line, StmtKind::Expr(body))],
                    catch_tag: None,
                };
                return self.compile_expr(sc, &lam);
            }
            if matches!(name, "println" | "print") {
                let body = Expr::Call {
                    name: name.to_string(),
                    args: args(1),
                    line,
                };
                return self.compile_expr(sc, &lam(1, body));
            }
            return Err(format!("unresolved reference: {name}"));
        };

        // `Type::member` — an UNBOUND reference, whose function takes the
        // receiver as its first parameter. Recognized by the receiver naming a
        // type rather than a binding: a local of the same name shadows the type,
        // exactly as it does everywhere else.
        if let Expr::Var(t) = recv {
            let shadowed = sc.slot(t).is_some() || self.globals.contains_key(t);
            if !shadowed {
                if let Some(meta) = self.classes.get(t).cloned() {
                    // `C::f` of an overloaded `f`: the declaration the
                    // expected function type's parameters (after the receiver)
                    // select.
                    let picked = self.overload_by_hint(&meta, name, 1);
                    let name = picked.as_deref().unwrap_or(name);
                    if let Some(sig) = meta.methods.get(name) {
                        let n = sig.arity;
                        let body = Expr::MethodCall {
                            recv: Box::new(Expr::Var(param(0))),
                            name: name.to_string(),
                            args: (1..=n).map(|i| Expr::Var(param(i))).collect(),
                            safe: false,
                            line,
                        };
                        return self.compile_expr(sc, &lam(n + 1, body));
                    }
                    if meta.prop(name).is_some() {
                        let body = Expr::Member {
                            recv: Box::new(Expr::Var(param(0))),
                            name: name.to_string(),
                            safe: false,
                            line,
                        };
                        return self.compile_expr(sc, &lam(1, body));
                    }
                    return Err(format!("unresolved reference: {name} on {t}"));
                }
                // A BUILT-IN receiver type (`String::length`, `Int::toString`).
                // The frontend keeps no arity table for those members, so the
                // reference is lowered as a one-parameter member ACCESS — which
                // covers a property and a zero-argument method alike, since
                // `compile_member` dispatches both from the name. A member that
                // needs arguments is not expressible this way and fails there
                // with its own `unresolved reference` rather than silently
                // binding the wrong arity.
                // The members that take ONE argument besides the receiver
                // (`Int::plus`, `String::compareTo`) are the exception: lowered
                // as an access they answered the receiver and dropped the
                // argument, so `reduce(Int::plus)` answered the first element.
                if builtin_binary_member(t, name) && self.companion_of(t).is_none() {
                    let body = Expr::MethodCall {
                        recv: Box::new(Expr::Var(param(0))),
                        name: name.to_string(),
                        args: vec![Expr::Var(param(1))],
                        safe: false,
                        line,
                    };
                    return self.compile_expr(sc, &lam(2, body));
                }
                if t.starts_with(char::is_uppercase) && self.companion_of(t).is_none() {
                    let body = Expr::Member {
                        recv: Box::new(Expr::Var(param(0))),
                        name: name.to_string(),
                        safe: false,
                        line,
                    };
                    return self.compile_expr(sc, &lam(1, body));
                }
            }
        }

        // `expr::member` — a BOUND reference. Kotlin evaluates the receiver
        // where the reference is written, once, and the resulting function takes
        // only the member's own parameters. A plain name is captured directly; a
        // computed receiver is pinned to a temporary first, so `f()::g` calls
        // `f()` once rather than once per invocation.
        let bound = match recv {
            Expr::Var(n) => n.clone(),
            other => {
                let t = self.compile_expr(sc, other)?;
                let cls = self.infer_class(sc, other);
                let synth = format!("<refrecv{}>", self.lambdas_seen);
                let slot = sc.declare_obj(&synth, t, false, cls);
                self.b.emit(Op::SetSlot(slot), line);
                synth
            }
        };
        let meta = self
            .infer_class(sc, &Expr::Var(bound.clone()))
            .and_then(|c| self.classes.get(&c));
        let picked = meta.and_then(|m| self.overload_by_hint(m, name, 0));
        let name = picked.as_deref().unwrap_or(name);
        let n = meta.and_then(|m| m.methods.get(name)).map(|s| s.arity);
        let body = match n {
            Some(n) => Expr::MethodCall {
                recv: Box::new(Expr::Var(bound)),
                name: name.to_string(),
                args: args(n),
                safe: false,
                line,
            },
            // No method of that name on a class the frontend knows — a property,
            // or a member of a built-in receiver. Same reasoning as the unbound
            // built-in case above: lower it as a zero-parameter member access.
            None => Expr::Member {
                recv: Box::new(Expr::Var(bound)),
                name: name.to_string(),
                safe: false,
                line,
            },
        };
        self.compile_expr(sc, &lam(n.unwrap_or(0), body))
    }

    /// [`mentioned_names`] widened by the captures of every local `fun` the
    /// body calls.
    ///
    /// A lambda that calls a local `fun` is the one that has to push that
    /// function's captures, so it must hold them itself — even though it never
    /// spells them. Only the filtered path needs this: below
    /// [`CAPTURE_SCAN_FLOOR`] the whole visible scope is taken and they are
    /// already in it.
    fn lambda_mentioned(&self, body: &[Stmt]) -> HashSet<String> {
        let mut out = mentioned_names(body);
        let extra: Vec<String> = out
            .iter()
            .filter_map(|n| self.local_caps.get(n))
            .flatten()
            // Both spellings: the binding is under the bare name in the frame
            // that declared it, and under the shadow key in a local `fun` that
            // received it as a capture (see [`cap_key`]).
            .flat_map(|c| [c.name.clone(), cap_key(&c.name)])
            .collect();
        out.extend(extra);
        out
    }

    fn compile_lambda_body(&mut self, pl: PendingLambda) -> Result<(), String> {
        let ctx = pl.jvm.clone().map(|(class, method, id)| LambdaCtx {
            class,
            method,
            token: format!("lam:{id}"),
            next: 0,
        });
        let pushed = ctx.is_some();
        if let Some(c) = ctx {
            self.lambda_ctx.push(c);
        }
        let r = self.compile_lambda_body_inner(pl);
        if pushed {
            self.lambda_ctx.pop();
        }
        r
    }

    fn compile_lambda_body_inner(&mut self, pl: PendingLambda) -> Result<(), String> {
        let entry = self.b.current_pos();
        self.b.add_sub_entry(pl.name_idx, entry);

        let mut sc = Scope::new();
        for (p, ty, elem) in &pl.params {
            // `this` carries the receiver's class so member dispatch inside the
            // block resolves as it would on the receiver itself.
            if p == "this" {
                sc.declare_obj(p, *ty, false, pl.recv_class.clone());
            } else {
                sc.declare_elem(p, *ty, false, *elem);
            }
        }
        for c in &pl.captures {
            // A captured `var` stays mutable inside the lambda: the write goes
            // through the shared cell, so the enclosing frame sees it.
            sc.declare_full(&c.name, c.ty, c.boxed, c.class.clone(), c.elem);
            if c.boxed {
                sc.box_binding(&c.name);
            }
            if c.lateinit {
                sc.mark_lateinit(&c.name);
            }
            if let Some(extra) = c.fn_recv {
                sc.set_fn_recv(&c.name, extra);
            }
        }
        let total = pl.params.len() + pl.captures.len();
        for i in (0..total).rev() {
            self.b.emit(Op::SetSlot(i as u16), 0);
        }

        let saved = self.cur_class.take();
        self.cur_class = pl.class.clone();
        let outer_locals = std::mem::replace(&mut self.local_funs, pl.local_funs.clone());
        let outer_local_sigs = std::mem::replace(&mut self.local_sigs, pl.local_sigs.clone());
        let outer_local_caps = std::mem::replace(&mut self.local_caps, pl.local_caps.clone());
        let outer_boxed = std::mem::replace(&mut self.boxed_vars, shared_captures(&pl.body));
        // A lambda declares no return type, so a `return@label` inside one is
        // handing its value to the same erased position the fallthrough result
        // is. See the box after `compile_block_value` below.
        let outer_ret = self.cur_ret.take();
        // The `reified` names in scope where the literal was written. Kotlin
        // inlines the lambda into the reified body, so `xs.firstOrNull { it is
        // T }` is a test against the call's type argument and not an
        // unresolvable name.
        let outer_reified = std::mem::replace(&mut self.cur_reified, pl.reified.clone());
        let outer_nlr = std::mem::replace(&mut self.nlr_target, pl.nlr_target.clone());
        let outer_catch = std::mem::replace(&mut self.nlr_catch, pl.catch_tag.clone());
        // A lambda body is invoked through a nested `vm.run()`, so it is its own
        // frame for unwinding too: a raise inside it returns out, and the host
        // suppresses any further invocation while the exception is in flight.
        self.push_unwind(UnwindKind::Frame);
        let outer_returns = std::mem::take(&mut self.finally_returns);
        let outer_exits = std::mem::take(&mut self.finally_exits);
        let mut tails = Vec::new();
        tail_whens(&pl.body, &mut tails);
        let outer_tails = std::mem::replace(&mut self.tail_whens, tails);
        let res = self.compile_block_value(&mut sc, &pl.body);
        self.tail_whens = outer_tails;
        // `run outer@{ xs.forEach { return@outer 1 } }` — the RESULT
        // expression may itself be the call a nested lambda returned through,
        // and the parked value, not the half-computed one, is the answer.
        if res.is_ok() && pl.catch_tag.is_some() {
            self.unwind_check_dropping(1);
        }
        self.local_funs = outer_locals;
        self.local_sigs = outer_local_sigs;
        self.local_caps = outer_local_caps;
        self.boxed_vars = outer_boxed;
        self.cur_class = saved;
        self.finally_returns = outer_returns;
        self.finally_exits = outer_exits;
        self.cur_ret = outer_ret;
        self.cur_reified = outer_reified;
        self.nlr_target = outer_nlr;
        self.nlr_catch = outer_catch;
        let here = self.b.current_pos();
        self.pop_unwind_to(here);
        // A lambda's RESULT is an erased position: a closure carries no return
        // type, so the value goes into whatever the caller does with it — a
        // `map`'s output list, a `fold`'s accumulator — knowing only what it
        // itself is. `xs.map { it / 3.0f }` over a `List<Float>` is the shape:
        // the division is single-precision because both operands are typed, and
        // the box is what carries that into the list it lands in.
        //
        // A `Long` result boxes for the same reason, as every other erased
        // position's does: unboxed, `{ -1L }()` reached `"%x".format(…)` as an
        // `Int` and printed `ffffffff`.
        match res.as_ref() {
            // A lambda whose body ends in a `Unit` expression answers
            // `kotlin.Unit`, not `null`: `{ x: Int -> println(x) }(1)` prints it.
            Ok(Type::Unit) => {
                self.b.emit(Op::Pop, 0);
                self.b.emit(Op::Extended(KT_UNIT, 0), 0);
            }
            Ok(t) => self.emit_width_box(*t),
            _ => {}
        }
        res?;
        self.b.emit(Op::ReturnValue, 0);
        Ok(())
    }

    /// Lower a higher-order collection call `recv.name(extra…) { lambda }` to the
    /// `KT_COLL_HOF` builtin. The receiver, any leading non-closure args (e.g.
    /// `fold`'s initial), the closure (the last argument), and the method-name
    /// string are pushed; the builtin iterates and invokes the lambda per element.
    fn compile_coll_hof(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        // The lambda is always the last argument (trailing-lambda syntax, or a
        // passed closure value); anything before it is a leading value arg.
        let (closure, extras) = args.split_last().unwrap();
        // Publish the lambda's parameter types before lowering it, so an
        // unannotated `it` picks up the receiver's element type instead of
        // staying `Unknown` (see [`Compiler::lambda_hint`]).
        let elem = self.infer_elem(sc, recv);
        let hint = self.hof_param_types(sc, recv, into_base(name).unwrap_or(name), elem, {
            // A `…To` form's first extra is the destination, which the base
            // member's lambda knows nothing about.
            if into_base(name).is_some() {
                &extras[1.min(extras.len())..]
            } else {
                extras
            }
        });
        // `sumOf`'s overload — and so the width its total wraps at — is the
        // selector's result type: `sumOf { it }` over `Int`s is an `Int` sum.
        let sum_int = name == "sumOf" && self.infer_lambda_result(sc, closure, &hint) == Type::Int;
        self.compile_expr(sc, recv)?;
        for e in extras {
            self.compile_erased(sc, e)?;
        }
        if !hint.is_empty() {
            self.lambda_hint = Some(hint);
        }
        self.compile_expr(sc, closure)?;
        // A closure passed by NAME rather than written inline never reaches
        // `compile_lambda`, so clear any hint it left behind.
        self.lambda_hint = None;
        let nidx = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(nidx), line);
        self.b
            .emit(Op::CallBuiltin(KT_COLL_HOF, extras.len() as u8), line);
        if sum_int {
            self.emit_wrap32();
            return Ok(Type::Int);
        }
        Ok(hof_ret_type(name))
    }

    /// The static type of a lambda LITERAL's result, its parameters typed from
    /// `hint` (see [`Compiler::hof_param_types`]) where the source leaves them
    /// bare. `Unknown` for anything but a literal ending in an expression.
    fn infer_lambda_result(&self, sc: &Scope, lam: &Expr, hint: &[(Type, Type)]) -> Type {
        let Expr::Lambda { params, body, .. } = lam else {
            return Type::Unknown;
        };
        let Some(StmtKind::Expr(result)) = body.last().map(|s| &s.kind) else {
            return Type::Unknown;
        };
        let hinted = |i: usize| hint.get(i).map_or((Type::Unknown, Type::Unknown), |h| *h);
        let mut inner = sc.clone();
        if params.is_empty() {
            let (ty, elem) = hinted(0);
            inner.declare_elem("it", ty, false, elem);
        }
        for (i, (name, ty)) in params.iter().enumerate() {
            let (hty, elem) = hinted(i);
            let ty = if *ty == Type::Unknown { hty } else { *ty };
            inner.declare_elem(name, ty, false, elem);
        }
        self.infer(&inner, result)
    }

    /// `recv.field (op)= value` — an object property write.
    /// Push a delegated property's delegate, the `thisRef` it was declared in,
    /// and the `KProperty` naming it — the leading three arguments of both
    /// `getValue(thisRef, property)` and `setValue(thisRef, property, value)`.
    ///
    /// The receiver is compiled twice, which is why a delegated access is only
    /// emitted for a receiver that is a name or `this` — the shapes an access
    /// site actually takes.
    fn emit_delegate_head(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        name: &str,
        line: u32,
    ) -> Result<(), String> {
        self.compile_expr(sc, recv)?; // [recv]
        let fidx = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(fidx), line);
        self.b.emit(Op::Extended(KT_GETFIELD, 0), line); // [delegate]
        self.compile_expr(sc, recv)?; // [delegate, thisRef]
        self.emit_kproperty(name, line); // [delegate, thisRef, property]
        Ok(())
    }

    /// `c += x` where `c` is a `val`: not a reassignment but the
    /// `plusAssign`/`minusAssign` convention, which MUTATES the object `c`
    /// holds (see `operator_assign_fn`). Emitted, and `true` answered, when
    /// the target declares the operator or is a value of a non-primitive type
    /// (a collection, whose static type the frontend may not have tracked); a
    /// primitive or `String` `val` has no such operator and stays the
    /// reassignment error the caller raises.
    fn compile_val_assign_op(
        &mut self,
        sc: &mut Scope,
        target: &Expr,
        op: &Option<BinOp>,
        value: &Expr,
    ) -> Result<bool, String> {
        let Some(fname) = op.and_then(operator_assign_fn) else {
            return Ok(false);
        };
        if self.declares_operator(sc, target, fname) {
            self.compile_member(sc, target, fname, std::slice::from_ref(value), false, 0)?;
        } else if self.collection_delegate(sc, target, fname).is_some() {
            // `MutableCollection.plusAssign` is `this.add(element)` (`addAll`
            // for a collection) — a VIRTUAL call, so a class implementing the
            // interface `by` a delegate and overriding `add` gets its own.
            let many = matches!(
                self.infer_class(sc, value).as_deref(),
                Some("List" | "Set" | "Collection" | "Iterable" | "Sequence")
            );
            let member = match (fname, many) {
                ("plusAssign", false) => "add",
                ("plusAssign", true) => "addAll",
                (_, false) => "remove",
                (_, true) => "removeAll",
            };
            self.compile_member(sc, target, member, std::slice::from_ref(value), false, 0)?;
        } else if !is_primitive_recv(self.infer(sc, target)) {
            self.emit_operator_call(sc, target, value, fname)?;
        } else {
            return Ok(false);
        }
        self.b.emit(Op::Pop, 0);
        Ok(true)
    }

    fn compile_set_member(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        name: &str,
        op: &Option<BinOp>,
        value: &Expr,
    ) -> Result<(), String> {
        // `Owner.prop = …` where `Owner` names a class with a `companion
        // object`: the companion singleton is the receiver, as it is for the
        // read `Owner.prop` (see `compile_member`).
        if let Some(comp) = self
            .class_qualifier(recv)
            .and_then(|cls| self.companion_of(&cls))
        {
            return self.compile_set_member(sc, &Expr::Var(comp), name, op, value);
        }
        // A `var Recv.name` extension property: the write calls its setter,
        // the extension function `<set-name>`, unless the receiver's own class
        // declares a member of the name (a member always wins).
        let setter = format!("<set-{name}>");
        let member = self
            .infer_class(sc, recv)
            .and_then(|c| self.classes.get(&c))
            .is_some_and(|m| m.prop(name).is_some());
        if !member && self.resolve_ext(sc, recv, &setter).is_some() {
            let call = Expr::MethodCall {
                recv: Box::new(recv.clone()),
                name: setter,
                args: vec![self.compound_value(recv, name, None, op, value)],
                safe: false,
                line: 0,
            };
            self.compile_expr(sc, &call)?;
            self.b.emit(Op::Pop, 0);
            return Ok(());
        }
        // A `val` property cannot be reassigned (Kotlin compile-time error).
        if let Some(cls) = self.infer_class(sc, recv) {
            if let Some(p) = self.classes.get(&cls).and_then(|m| m.prop(name)) {
                if !p.mutable {
                    let target = Expr::Member {
                        recv: Box::new(recv.clone()),
                        name: name.to_string(),
                        safe: false,
                        line: 0,
                    };
                    if self.compile_val_assign_op(sc, &target, op, value)? {
                        return Ok(());
                    }
                    return Err(format!("val cannot be reassigned: {name}"));
                }
            }
        }
        // A delegated property has no storage: the write is the delegate's
        // `setValue(thisRef, property, value)`.
        if let Some(dc) = self
            .infer_class(sc, recv)
            .and_then(|c| self.classes.get(&c).and_then(|m| m.prop(name)).cloned())
            .and_then(|p| p.delegate)
        {
            if dc != HOST_DELEGATE && !self.classes.contains_key(&dc) {
                return Err(format!(
                    "property {name}: delegate {dc} is not a class declaring \
                     `operator fun setValue`"
                ));
            }
            self.emit_delegate_head(sc, recv, name, 0)?;
            let store = self.compound_value(recv, name, None, op, value);
            self.compile_expr(sc, &store)?; // [delegate, thisRef, property, value]
                                            // `setValue` answers Unit, which the helper pops.
            return self.emit_delegate_set(Some(dc));
        }
        self.compile_expr(sc, recv)?; // [obj]
        let store = self.compound_value(recv, name, None, op, value);
        self.compile_expr(sc, &store)?; // [obj, newval]
        let nidx = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(nidx), 0);
        self.b.emit(Op::Extended(KT_SETFIELD, 0), 0);
        Ok(())
    }

    /// `recv[index] (op)= value` — an indexed write.
    fn compile_set_index(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        index: &Expr,
        op: &Option<BinOp>,
        value: &Expr,
    ) -> Result<(), String> {
        // `a[i] = v` is the `set` convention. The compound `a[i] += v` reads
        // through `compound_value`, whose `Expr::Index` reaches `get`.
        if self.declares_operator(sc, recv, "set") {
            let store = self.compound_value(recv, "", Some(index), op, value);
            let args = [index.clone(), store];
            self.compile_member(sc, recv, "set", &args, false, 0)?;
            self.b.emit(Op::Pop, 0);
            return Ok(());
        }
        // `xs[0] = 5` into a `MutableList<Long>` stores a `Long`, and
        // `m[1] = 2` into a `MutableMap<Long, Long>` a `Long` under a `Long`.
        let (key, val) = self.map_kv(sc, recv);
        let elem = match (key, val) {
            (Type::Unknown, Type::Unknown) => self.infer_elem(sc, recv),
            _ => val,
        };
        self.compile_expr(sc, recv)?; // [recv]
                                      // The KEY erases the same way the value below does, and it has to: a
                                      // stored key that is not the shape a later lookup asks with would never
                                      // be found again.
        let key_expr = self.as_long_if(sc, index, key);
        self.compile_erased(sc, &key_expr)?; // [recv, index]
        let store = self.compound_value(recv, "", Some(index), op, value);
        let store = self.as_long_if(sc, &store, elem);
        // The stored value lands in a container that keeps no static type, so a
        // `Float` is boxed on the way in — `m["a"] = 1.0f / 3.0f` then
        // `println(m)` reads its width off the value and nothing else.
        self.compile_erased(sc, &store)?; // [recv, index, value]
        self.b.emit(Op::CallBuiltin(KT_INDEX_SET_VM, 3), 0);
        self.b.emit(Op::Pop, 0);
        Ok(())
    }

    /// Build the value expression for a (possibly compound) assignment. For a
    /// plain `=` it is just `value`; for `op=` it is `target op value`, where
    /// `target` is the member (`index == None`) or the indexed access.
    fn compound_value(
        &self,
        recv: &Expr,
        name: &str,
        index: Option<&Expr>,
        op: &Option<BinOp>,
        value: &Expr,
    ) -> Expr {
        match op {
            None => value.clone(),
            Some(binop) => {
                let target = match index {
                    Some(ix) => Expr::Index {
                        recv: Box::new(recv.clone()),
                        index: Box::new(ix.clone()),
                        line: 0,
                    },
                    None => Expr::Member {
                        recv: Box::new(recv.clone()),
                        name: name.to_string(),
                        safe: false,
                        line: 0,
                    },
                };
                Expr::Binary {
                    op: *binop,
                    l: Box::new(target),
                    r: Box::new(value.clone()),
                }
            }
        }
    }

    /// `val (a, b, …) = expr` — bind each name to `expr.componentN` (1-based).
    fn compile_destructure(
        &mut self,
        sc: &mut Scope,
        names: &[String],
        init: &Expr,
    ) -> Result<(), String> {
        let ty = self.compile_expr(sc, init)?; // [val]
                                               // A named stand-in, so each `componentN()` is an ordinary member call
                                               // on it: a user class's own `operator fun componentN` is found by its
                                               // static class, and the host's for anything else.
        let tmp = format!("$destructure{}", self.b.current_pos());
        let class = self.infer_class(sc, init);
        let tslot = sc.declare_obj(&tmp, ty, false, class);
        self.b.emit(Op::SetSlot(tslot), 0);
        for (i, nm) in names.iter().enumerate() {
            if nm == "_" {
                continue; // `_` discards the component
            }
            let call = Expr::MethodCall {
                recv: Box::new(Expr::Var(tmp.clone())),
                name: format!("component{}", i + 1),
                args: Vec::new(),
                safe: false,
                line: 0,
            };
            self.compile_expr(sc, &call)?;
            let slot = sc.declare(nm, Type::Unknown, false);
            self.b.emit(Op::SetSlot(slot), 0);
        }
        Ok(())
    }

    /// Lower a safe member/method access `recv?.member(args)`. Evaluates the
    /// receiver into a slot; if it is null the whole access is null, otherwise
    /// the member dispatches on the not-null path.
    ///
    /// That not-null path re-enters [`Compiler::compile_member`] with the slot
    /// standing in as the receiver, so `?.` reaches every routing the plain `.`
    /// does — collection higher-order functions (`xs?.map { … }`), the `it`-form
    /// scope functions (`s?.let { … }`), user-class virtual dispatch and
    /// property reads — instead of only the `KT_METHOD` stdlib table. The
    /// stand-in name carries a `$`, which the lexer never produces, so it cannot
    /// collide with a user binding, and it is declared inside this scope so
    /// nested safe calls each get their own slot.
    fn compile_safe_member(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        let mark = sc.enter();
        let rty = self.compile_expr(sc, recv)?; // [recv]
        let rclass = self.infer_class(sc, recv);
        let rslot = sc.declare_obj(SAFE_RECV, rty, false, rclass);
        self.b.emit(Op::SetSlot(rslot), 0); // []
        self.b.emit(Op::GetSlot(rslot), 0); // [recv]
        self.b.emit(Op::Extended(KT_ISNULL, 0), 0); // [isNull]
                                                    // Not null → jump to the call; null → fall through to the null result.
        let jf = self.b.emit(Op::JumpIfFalse(0), line);
        self.b.emit(Op::LoadUndef, 0); // [null]
        let jend = self.b.emit(Op::Jump(0), 0);
        let call_pos = self.b.current_pos();
        self.b.patch_jump(jf, call_pos);
        let stand_in = Expr::Var(SAFE_RECV.to_string());
        let ty = self.compile_member(sc, &stand_in, name, args, false, line)?;
        let end = self.b.current_pos();
        self.b.patch_jump(jend, end);
        sc.exit(mark);
        // The whole point of `?.` is that the result may be null, so the static
        // type has to be the nullable one.
        Ok(nullable_if_safe(ty, true))
    }

    fn compile_str(&mut self, sc: &mut Scope, parts: &[StrExpr]) -> Result<(), String> {
        if parts.is_empty() {
            let idx = self.b.add_constant(Value::str(""));
            self.b.emit(Op::LoadConst(idx), 0);
            return Ok(());
        }
        for (i, part) in parts.iter().enumerate() {
            match part {
                StrExpr::Text(t) => {
                    let idx = self.b.add_constant(Value::str(t.clone()));
                    self.b.emit(Op::LoadConst(idx), 0);
                }
                StrExpr::Expr(e) => {
                    let t = self.compile_expr(sc, e)?;
                    self.emit_display(t);
                }
            }
            if i > 0 {
                self.b.emit(Op::Concat, 0);
            }
        }
        Ok(())
    }

    fn compile_binary(
        &mut self,
        sc: &mut Scope,
        op: BinOp,
        l: &Expr,
        r: &Expr,
    ) -> Result<Type, String> {
        match op {
            BinOp::And => {
                self.compile_expr(sc, l)?;
                let j = self.b.emit(Op::JumpIfFalseKeep(0), 0);
                self.b.emit(Op::Pop, 0);
                // `x is Int && x > 3` — the right operand runs only where the
                // left held, so it sees the left's smart casts.
                let mark = sc.enter();
                sc.narrow_cond(l, true);
                let rt = self.compile_expr(sc, r);
                sc.exit(mark);
                rt?;
                let end = self.b.current_pos();
                self.b.patch_jump(j, end);
                return Ok(Type::Boolean);
            }
            BinOp::Or => {
                self.compile_expr(sc, l)?;
                let j = self.b.emit(Op::JumpIfTrueKeep(0), 0);
                self.b.emit(Op::Pop, 0);
                // `x !is Int || x > 3` — the right operand runs only where the
                // left failed.
                let mark = sc.enter();
                sc.narrow_cond(l, false);
                let rt = self.compile_expr(sc, r);
                sc.exit(mark);
                rt?;
                let end = self.b.current_pos();
                self.b.patch_jump(j, end);
                return Ok(Type::Boolean);
            }
            _ => {}
        }

        // `===`/`!==` never consult a type, an `equals` override or an operator
        // convention — they ask the host whether the two values are the same
        // object. So they resolve before every rule below, all of which exist
        // to pick a STRUCTURAL comparison.
        if matches!(op, BinOp::RefEq | BinOp::RefNe) {
            // Two operands statically `Double`/`Float` compare as primitives —
            // `0.0 === -0.0` is the IEEE `==`, `true`. Anywhere else a floating
            // operand is a box, and two boxes holding different bit patterns
            // are never one object: `compareValues(0.0, -0.0)`'s `a === b`
            // short-circuit is `false` there and the comparison goes on to
            // `compareTo`. The host's `1` variant asks for that box identity.
            let floating = |t: Type| matches!(t, Type::Double | Type::Float);
            let boxed = !(floating(self.infer(sc, l)) && floating(self.infer(sc, r)));
            self.compile_expr(sc, l)?;
            self.compile_expr(sc, r)?;
            self.b.emit(Op::Extended(KT_IDENTITY, u8::from(boxed)), 0);
            if op == BinOp::RefNe {
                self.b.emit(Op::LogNot, 0);
            }
            return Ok(Type::Boolean);
        }

        // `Byte` and `Short` operands are promoted to `Int` before every
        // operator, so the operator is selected on the promoted types.
        let lt = self.infer(sc, l).promoted();
        let rt = self.infer(sc, r).promoted();

        // `x == null` / `x != null` is a null test, not a value comparison: the
        // native numeric/string ops would compare an absent value's coerced form
        // (`0` / `""`) and answer `true` for a non-null `0`/`""` receiver. A
        // literal `null` operand is decided from the SYNTAX, so this precedes
        // the type-driven rule below and keeps the cheap one-operand op.
        if matches!(op, BinOp::Eq | BinOp::Ne)
            && (matches!(l, Expr::Null) || matches!(r, Expr::Null))
        {
            let value = if matches!(l, Expr::Null) { r } else { l };
            self.compile_expr(sc, value)?;
            self.b.emit(Op::Extended(KT_ISNULL, 0), 0);
            if op == BinOp::Ne {
                self.b.emit(Op::LogNot, 0);
            }
            return Ok(Type::Boolean);
        }

        // `==`/`!=` reaches the native ops only when the STATIC types say which
        // native op is right: both numeric/`Char`/`Boolean` (`Op::NumEq`) or
        // both `String` (`Op::StrEq`). Anything else — a heap object, or an
        // operand the frontend could not type — goes to the runtime-tagged
        // structural comparison, which reads each value's own kind.
        //
        // The `Unknown` half of that is not caution, it is a miscompile fixed:
        // `Op::NumEq` COERCES its operands, and two different strings both
        // coerce to `0`, so `xs.filter { it == "a" }` over a `List<String>`
        // reached through a declared parameter kept every element. `Unknown`
        // arises wherever inference stops — a declared `List<String>` parameter,
        // a `Map` entry half, a member call's result — and each of those can
        // hold a string just as easily as a number.
        let native_eq = (lt.is_str() && rt.is_str())
            || (matches!(
                lt,
                Type::Int | Type::Long | Type::Float | Type::Double | Type::Char | Type::Boolean
            ) && matches!(
                rt,
                Type::Int | Type::Long | Type::Float | Type::Double | Type::Char | Type::Boolean
            ));
        if matches!(op, BinOp::Eq | BinOp::Ne) && !native_eq {
            // Erased, because `equals` sees the BOXED operand: a statically
            // `Long` side is a `java.lang.Long`, equal to a boxed `Long` of the
            // same value — `{ 5L }() == 5L` — and never to an `Int`.
            self.compile_erased(sc, l)?;
            self.compile_erased(sc, r)?;
            // A builtin rather than the `KT_OBJEQ` extension op: a user `equals`
            // override runs re-entrantly, which an extension handler cannot host
            // (see `KT_OBJEQ_VM`).
            self.b.emit(Op::CallBuiltin(KT_OBJEQ_VM, 2), 0);
            if op == BinOp::Ne {
                self.b.emit(Op::LogNot, 0);
            }
            return Ok(Type::Boolean);
        }

        // The arithmetic operators are CONVENTIONS resolved against the LEFT
        // operand (see `operator_fn`), so this precedes the string rule below:
        // `listOf(1, 2) + "a"` is a List's `plus` and answers `[1, 2, a]`, while
        // `"a" + listOf(1, 2)` is a String's and answers `a[1, 2]`.
        if let Some(fname) = operator_fn(op) {
            // A user class that declares the convention. Resolved statically,
            // like every other member call on a known class.
            if self.declares_operator(sc, l, fname) {
                return self.compile_member(sc, l, fname, std::slice::from_ref(r), false, 0);
            }
            // An operator EXTENSION on the left operand's known type —
            // `operator fun Pair<Int, Int>.plus(o: Pair<Int, Int>)`.
            // A MEMBER wins over an extension of the same name, so where the
            // built-in operator applies to both operands' types the extension
            // is not consulted: `operator fun Int.times(v: V)` leaves
            // `x * k` over two `Int`s alone.
            if !builtin_operator_applies(fname, lt, rt)
                && self
                    .recv_type_name(sc, l)
                    .is_some_and(|t| self.extensions.contains_key(&(t, fname.to_string())))
            {
                return self.compile_member(sc, l, fname, std::slice::from_ref(r), false, 0);
            }
            // An operand of no known class where user-class EXTENSIONS supply
            // the convention: the runtime-tested chain of
            // [`Compiler::compile_ext_chain`], ending in the built-in operator.
            if matches!(lt, Type::Unknown | Type::Obj)
                && !self.class_ext_candidates(sc, l, fname, 1).is_empty()
            {
                return self.compile_member(sc, l, fname, std::slice::from_ref(r), false, 0);
            }
            // Any other heap receiver — a `List`, `Set`, `Map` or range.
            // Dispatched at run time because the frontend tracks these as one
            // `Type::Obj` and only the value knows which it is.
            if lt == Type::Obj
                // A member whose result is a collection by the stdlib's signature
                // (`arr.toList()`, `xs.sorted()`) even where the receiver's own
                // type went untracked, which left it `Unknown` and lowered
                // `arr.toList() + listOf(9)` to a numeric add answering `0.0`.
                || (lt == Type::Unknown
                    && matches!(
                        self.infer_class(sc, l).as_deref(),
                        Some("List" | "Set" | "Map" | "Sequence")
                    ))
                // An untyped operand in a program where some user class
                // declares this operator: only the value knows whether it is
                // one of those instances or a number.
                || (lt == Type::Unknown
                    && matches!(fname, "plus" | "minus" | "times" | "div" | "rem")
                    && self.method_index.get(fname).is_some_and(|v| !v.is_empty()))
                // Likewise in a program that builds a `BigInteger`: an untyped
                // operand (`it.first + it.second` over a `Pair` of them) may be
                // one, and only the value knows.
                || (lt == Type::Unknown
                    && self.uses_big
                    && matches!(fname, "plus" | "minus" | "times" | "div" | "rem"))
                // An untyped left operand against a HEAP right one: a native op
                // would coerce the handle to a number (`id(listOf(1)) +
                // listOf(2)` answered `0.0`), so the value decides.
                || (lt == Type::Unknown
                    && (rt == Type::Obj
                        || matches!(
                            self.infer_class(sc, r).as_deref(),
                            Some("List" | "Set" | "Map")
                        )))
            {
                self.emit_operator_call(sc, l, r, fname)?;
                return Ok(Type::Obj);
            }
            // An untyped left operand against a PRIMITIVE right one under the
            // two conventions a collection also answers: `id(xs) + 5` may be a
            // `List`'s `plus`, which a native op would answer by coercing the
            // handle to a number. The value decides, and the result stays
            // untyped — it is a number exactly when the operand was.
            if lt == Type::Unknown
                && matches!(fname, "plus" | "minus")
                && !matches!(rt, Type::Unknown | Type::Obj)
            {
                self.emit_operator_call(sc, l, r, fname)?;
                return Ok(Type::Unknown);
            }
        }

        // `<`/`>`/`<=`/`>=` on a class declaring `compareTo` are that
        // convention: the operator tests the SIGN of `a.compareTo(b)`.
        if matches!(op, BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge)
            && self.declares_operator(sc, l, "compareTo")
        {
            self.compile_member(sc, l, "compareTo", std::slice::from_ref(r), false, 0)?;
            self.b.emit(Op::LoadInt(0), 0);
            self.b.emit(
                match op {
                    BinOp::Lt => Op::NumLt,
                    BinOp::Gt => Op::NumGt,
                    BinOp::Le => Op::NumLe,
                    _ => Op::NumGe,
                },
                0,
            );
            return Ok(Type::Boolean);
        }

        // `+` is string concatenation when either side is a String.
        if op == BinOp::Add && (lt.is_str() || rt.is_str()) {
            self.compile_expr(sc, l)?;
            self.emit_display(lt);
            self.compile_expr(sc, r)?;
            self.emit_display(rt);
            self.b.emit(Op::Concat, 0);
            return Ok(Type::String);
        }

        // `<`/`>`/`<=`/`>=` where NEITHER static type picks a native compare — a
        // generic `T : Comparable<T>`, a user `Comparable` reached through `Any`,
        // two values inference lost — are `compareTo` at run time. The native
        // ops COERCE their operands: `NumGe` read two strings as `0 >= 0`, so
        // `a >= b` over two `T`s holding `"a"` and `"b"` was `true`, and a user
        // `compareTo` was never asked. One statically typed side is enough to
        // choose, because Kotlin only compares a value with its own kind.
        if matches!(op, BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge)
            && !native_compare(lt)
            && !native_compare(rt)
        {
            self.compile_expr(sc, l)?;
            self.compile_expr(sc, r)?;
            self.b.emit(Op::CallBuiltin(KT_COMPARE_VM, 2), 0);
            self.b.emit(Op::LoadInt(0), 0);
            self.b.emit(
                match op {
                    BinOp::Lt => Op::NumLt,
                    BinOp::Gt => Op::NumGt,
                    BinOp::Le => Op::NumLe,
                    _ => Op::NumGe,
                },
                0,
            );
            return Ok(Type::Boolean);
        }

        self.compile_expr(sc, l)?;
        self.compile_expr(sc, r)?;

        // `Float` arithmetic is the one case that cannot use a native op.
        // Kotlin rounds a `Float` operation ONCE, at 32 bits; computing it in
        // `f64` and narrowing afterwards rounds twice and can land a ulp away
        // (`16777217.0f * 0.2f` is `3355443.2`, not `3355443.4`). So the
        // operation itself moves to the host. Comparisons are exempt: both
        // operands already hold exactly-representable `f32` values, so the
        // native compare answers what a 32-bit compare would.
        if promote(lt, rt) == Type::Float {
            if let Some(code) = f32_op_code(op) {
                self.b.emit(Op::Extended(KT_F32_ARITH, code), 0);
                return Ok(Type::Float);
            }
        }

        let both_str = lt.is_str() && rt.is_str();
        // An ordering compare needs only ONE side to be a `String`: the other is
        // then a `String` too, however little inference knew about it.
        let str_cmp = lt.is_str() || rt.is_str();
        // A statically known `Double` on either side is the only thing that
        // forces IEEE division/remainder; every other combination is decided
        // from the runtime values by `KT_IDIV`/`KT_IMOD`.
        let known_double = lt == Type::Double || rt == Type::Double;
        let num_ty = promote(lt, rt);
        // Kotlin `Char` arithmetic: `Char + Int` / `Char - Int` → `Char`,
        // `Char - Char` → `Int`. Backed by the same integer ops; only the
        // result type (hence display) differs.
        let char_involved = lt == Type::Char || rt == Type::Char;
        let add_ty = if char_involved { Type::Char } else { num_ty };
        let sub_ty = if lt == Type::Char && rt == Type::Char {
            Type::Int
        } else if char_involved {
            Type::Char
        } else {
            num_ty
        };

        let ty = match op {
            BinOp::Add => {
                self.b.emit(Op::Add, 0);
                add_ty
            }
            BinOp::Sub => {
                self.b.emit(Op::Sub, 0);
                sub_ty
            }
            BinOp::Mul => {
                self.b.emit(Op::Mul, 0);
                num_ty
            }
            BinOp::Div => {
                if known_double {
                    // IEEE division, not the native op: Kotlin's `x / 0.0` is a
                    // signed infinity and `0.0 / 0.0` is NaN, where `Op::Div`
                    // yields `Undef` (which printed as `null`).
                    self.b.emit(Op::Extended(KT_DDIV, 0), 0);
                    Type::Double
                } else {
                    // `KT_IDIV` picks truncating or IEEE division from the
                    // RUNTIME values, so it is also the right op when an operand
                    // went untyped: an integral value at run time means Kotlin
                    // gave that expression an integral static type, and the two
                    // integral widths both truncate. Committing to IEEE instead
                    // made `f(10) / f(3)` answer `3.3333333333333335` for a
                    // `val f: (Int) -> Int`, and turned `x / 0` from an
                    // ArithmeticException into `Infinity`.
                    self.b.emit(Op::Extended(KT_IDIV, 0), 0);
                    num_ty
                }
            }
            BinOp::Mod => {
                // `KT_IMOD` is value-directed in the same way, so only the
                // RESULT type is in question here.
                self.b.emit(Op::Extended(KT_IMOD, 0), 0);
                if known_double {
                    Type::Double
                } else {
                    num_ty
                }
            }
            BinOp::Eq => {
                self.b.emit(if both_str { Op::StrEq } else { Op::NumEq }, 0);
                Type::Boolean
            }
            BinOp::Ne => {
                self.b.emit(if both_str { Op::StrNe } else { Op::NumNe }, 0);
                Type::Boolean
            }
            // A `String` orders by UTF-16 code unit — see `KT_STR_ORDER` — which
            // the native string ops, ordering UTF-8 bytes, do not.
            BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => {
                let (code, native) = match op {
                    BinOp::Lt => (0, Op::NumLt),
                    BinOp::Gt => (1, Op::NumGt),
                    BinOp::Le => (2, Op::NumLe),
                    _ => (3, Op::NumGe),
                };
                self.b.emit(
                    if str_cmp {
                        Op::Extended(KT_STR_ORDER, code)
                    } else {
                        native
                    },
                    0,
                );
                Type::Boolean
            }
            BinOp::And | BinOp::Or | BinOp::RefEq | BinOp::RefNe => {
                unreachable!("handled above")
            }
        };
        // An `Int`-precision arithmetic result wraps at 32 bits. A comparison
        // yields a Boolean, a `Char` result is truncated to 16 bits by the host's
        // `char_of`, and a `Long`/`Double` result keeps its full width — so this
        // fires only for the arithmetic operators on two `Int`-width operands.
        if ty == Type::Int
            && matches!(
                op,
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
            )
            && narrows_to_int(lt, rt)
        {
            self.emit_wrap32();
        }
        Ok(ty)
    }

    /// Check the value on the stack, read from the `lateinit` binding `name`,
    /// for the unset marker: raise `UninitializedPropertyAccessException` on
    /// it, leave any other value in place.
    fn emit_lateinit_check(&mut self, name: &str, line: u32) {
        // A top-level property arrives as `\0name` (see `KT_LATEINIT` arg 2).
        let nidx = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(nidx), line);
        self.b.emit(Op::Extended(KT_LATEINIT, 2), line);
    }

    /// The `KProperty` a delegated access hands its delegate: an instance
    /// carrying the property's name, which is what `property.name` reads.
    fn emit_kproperty(&mut self, name: &str, line: u32) {
        let midx = self.b.add_constant(Value::str(kproperty_meta()));
        self.b.emit(Op::LoadConst(midx), line);
        let nidx = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(nidx), line);
        self.b.emit(Op::Extended(KT_NEW, 1), line);
    }

    /// The `(thisRef, property)` a receiverless delegated property — a local or
    /// a top-level one — passes: Kotlin hands such a delegate a null `thisRef`
    /// and the property's own `KProperty`.
    fn emit_receiverless_delegate_args(&mut self, name: &str) {
        self.b.emit(Op::LoadUndef, 0);
        self.emit_kproperty(name, 0);
    }

    /// `delegate.getValue(null, property)` on the delegate already on the
    /// stack, for the receiverless property `name`.
    fn emit_delegate_get(&mut self, dc: Option<String>, name: &str) -> Result<(), String> {
        self.emit_receiverless_delegate_args(name);
        self.emit_delegate_get_call(dc.as_deref(), 0);
        Ok(())
    }

    /// The `getValue` call itself, with `[delegate, thisRef, property]` on the
    /// stack. A user class's is a direct call to its subroutine — the runtime
    /// member table has no entry for a user `getValue`; a delegate this
    /// frontend supplies (no class, or [`HOST_DELEGATE`]) goes through
    /// [`crate::host::KT_DELEG_GET`].
    fn emit_delegate_get_call(&mut self, dc: Option<&str>, line: u32) {
        match dc.filter(|d| *d != HOST_DELEGATE) {
            Some(dc) => {
                let idx = self.b.add_name(&method_sub_name(dc, "getValue"));
                self.b.emit(Op::Call(idx, 3), line);
            }
            None => {
                self.b.emit(Op::CallBuiltin(KT_DELEG_GET, 3), line);
            }
        }
    }

    /// `delegate.setValue(thisRef, property, value)`, with all four already on
    /// the stack. Leaves nothing: a property write is a statement.
    fn emit_delegate_set(&mut self, dc: Option<String>) -> Result<(), String> {
        let Some(dc) = dc.filter(|d| d != HOST_DELEGATE) else {
            self.b.emit(Op::CallBuiltin(KT_DELEG_SET, 4), 0);
            self.b.emit(Op::Pop, 0);
            return Ok(());
        };
        let idx = self.b.add_name(&method_sub_name(&dc, "setValue"));
        self.b.emit(Op::Call(idx, 4), 0);
        self.b.emit(Op::Pop, 0);
        Ok(())
    }

    /// Narrow the value on top of the stack to a signed 32-bit `Int` — Kotlin's
    /// `Int` overflow wrap.
    ///
    /// `Shl 32` then `Shr 32` sign-extends the low 32 bits, because fusevm's
    /// `Shr` is an ARITHMETIC shift in the interpreter, the tracing JIT and the
    /// AOT backend alike. Two native ops rather than a host call is what keeps a
    /// hot `Int` loop traceable: a `CallBuiltin`/`Extended` here would abort
    /// trace recording and cost the loop its JIT. The pair is a no-op for a value
    /// already inside the `Int` range.
    fn emit_wrap32(&mut self) {
        self.b.emit(Op::LoadInt(32), 0);
        self.b.emit(Op::Shl, 0);
        self.b.emit(Op::LoadInt(32), 0);
        self.b.emit(Op::Shr, 0);
    }

    /// `target(args)` where `target` is an arbitrary expression rather than a
    /// name — `f()()`, `lst[0](7)`, `{ … }(9)`.
    ///
    /// Kotlin spells this as the `invoke` operator, so an instance of a class
    /// that declares `operator fun invoke` routes to that method; everything
    /// else is a function value and goes through the closure-call builtin, the
    /// same one a named `f(args)` on a local uses.
    fn compile_invoke(
        &mut self,
        sc: &mut Scope,
        target: &Expr,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        if let Some(cls) = self.infer_class(sc, target) {
            if self
                .classes
                .get(&cls)
                .is_some_and(|m| m.methods.keys().any(|k| unmangled(k) == "invoke"))
            {
                return self.compile_member(sc, target, "invoke", args, false, line);
            }
        }
        // A target of no static class in a program that overloads `invoke`: the
        // member call, whose runtime test tells a user object from a function value.
        if self.member_overloads.contains("invoke") && self.infer_class(sc, target).is_none() {
            return self.compile_member(sc, target, "invoke", args, false, line);
        }
        self.compile_expr(sc, target)?;
        for a in args {
            self.compile_expr(sc, a)?;
        }
        self.b
            .emit(Op::CallBuiltin(KT_CLOSURE_CALL, args.len() as u8), line);
        Ok(Type::Unknown)
    }

    fn compile_call(
        &mut self,
        sc: &mut Scope,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        // `add(1, 2)` inside a class whose `add` is overloaded: the member the
        // arguments select, on the implicit `this`.
        if self.member_overloads.contains(name)
            && self.cur_class.is_some()
            && !self.local_sigs.contains_key(name)
        {
            let this = Expr::Var("this".to_string());
            if let Some(m) = self
                .select_member_overload(sc, &this, name, args)
                .filter(|m| m != name)
            {
                return self.compile_member(sc, &this, &m, args, false, line);
            }
        }
        // A lambda passed as a `() -> R` declares no implicit `it`.
        if zero_arity_free_fun(name) {
            self.mark_zero_arity_lambda(args);
        }
        // A call through a function value that has a receiver: the receiver may
        // be left implicit, in which case it is `this`.
        if sc.fn_recv_of(name) == Some(args.len()) && sc.slot("this").is_some() {
            let mut with = vec![Expr::Var("this".to_string())];
            with.extend(args.iter().cloned());
            return self.compile_call(sc, name, &with, line);
        }
        // A shared object-expression capture: the variable's heap cell, not
        // its value. A binding that is not boxed here (a parameter, or a name
        // the site reaches some other way) gets a fresh cell around its value.
        if name == CAPTURE_CELL {
            let Some(Expr::Var(v)) = args.first() else {
                return Err(format!("malformed capture at line {line}"));
            };
            match sc.slot(v) {
                Some(slot) if sc.is_boxed(v) => {
                    self.b.emit(Op::GetSlot(slot), line);
                }
                _ => {
                    self.compile_expr(sc, &args[0])?;
                    self.b.emit(Op::Extended(KT_LIST, 1), line);
                }
            }
            return Ok(Type::Obj);
        }
        // Constructing an object expression that captures: record what each
        // captured name is here, which is what types it inside the object.
        if let Some(meta) = self.class_meta(name).filter(|m| !m.captures.is_empty()) {
            let object = meta.name.clone();
            for cap in meta.captures.clone() {
                if sc.slot(&cap.name).is_some() {
                    let seen = (
                        sc.ty(&cap.name),
                        sc.class_of(&cap.name),
                        sc.elem_of(&cap.name),
                    );
                    self.capture_types.insert((object.clone(), cap.name), seen);
                }
            }
        }
        // A bare `In(args)` naming an `inner class` passes the enclosing
        // instance in scope as the hidden first argument. `outer_supplied`
        // marks the call that already carries it (this rewrite, or the
        // `outer.In(args)` spelling).
        let outer_supplied = std::mem::take(&mut self.outer_supplied);
        if !outer_supplied && sc.slot(name).is_none() {
            if let Some(meta) = self.class_meta(name).filter(|m| m.outer.is_some()) {
                let target = meta.name.clone();
                let outer = meta.outer.clone().unwrap_or_default();
                let recv = self
                    .enclosing_instance(sc, true, |m| m.mro.iter().any(|a| a == &outer))
                    .ok_or_else(|| {
                        format!(
                            "constructor of inner class {name} needs an enclosing \
                             instance of {outer} (line {line})"
                        )
                    })?;
                let mut full = vec![recv];
                full.extend(args.iter().cloned());
                self.outer_supplied = true;
                return self.compile_call(sc, &target, &full, line);
            }
        }
        // A spread into a stdlib factory — `listOf(*xs, 3)`, `arrayOf(*a)` — packs
        // its arguments the way a user `vararg` call does and converts the array
        // to what the factory returns. A user declaration of the name wins.
        if args.iter().any(|a| matches!(a, Expr::Spread(_)))
            && self.class_meta(name).is_none()
            && !self.local_sigs.contains_key(name)
            && !self.declares_fun(name)
        {
            if let Some((elem, conv)) = spread_factory(name) {
                let packed = spread_concat(elem, args);
                let e = match conv {
                    Some(m) => Expr::MethodCall {
                        recv: Box::new(packed),
                        name: m.to_string(),
                        args: Vec::new(),
                        safe: false,
                        line,
                    },
                    None => packed,
                };
                return self.compile_expr(sc, &e);
            }
        }
        // `__rust_compile("<base64>", line)` — the desugar target of a
        // `rust { ... }` block. Compile the base64 body string and hand it to the
        // FFI-compile extension op; the call evaluates to Unit.
        // The reification intrinsic (see [`crate::ast::REIFY_CALL`]): bind the
        // call's type argument, run the call, unbind. The bind is a no-op for
        // every callee that is not `reified`, which is why the parser can wrap
        // every generic call without knowing which is which.
        // `xs.filterIsInstance<T>()` — the type argument is the whole meaning,
        // so it becomes the member's argument: the class name the host tests
        // each element against.
        if name == REIFY_CALL && args.len() == 2 {
            if let (
                Some(ty),
                Expr::MethodCall {
                    recv,
                    name: member,
                    args: margs,
                    safe,
                    line: mline,
                },
            ) = (reify_arg_name(&args[0]), &args[1])
            {
                if member == "filterIsInstance" && margs.is_empty() {
                    let call = Expr::MethodCall {
                        recv: recv.clone(),
                        name: member.clone(),
                        args: vec![Expr::Str(vec![StrExpr::Text(self.canon_class(&ty))])],
                        safe: *safe,
                        line: *mline,
                    };
                    return self.compile_expr(sc, &call);
                }
            }
        }
        // `listOf<Long>(1, 2)`: Kotlin types each integer literal by the
        // element type written, so the elements are `Long`s.
        if name == REIFY_CALL && args.len() == 2 {
            if let (
                Some(ty),
                Expr::Call {
                    name: inner,
                    args: elems,
                    line: l,
                },
            ) = (reify_arg_name(&args[0]), &args[1])
            {
                let want = Type::from_name(&ty);
                if int_literal_conv(want).is_some()
                    && element_builder(inner)
                    && elems.iter().any(|a| self.infer(sc, a) == Type::Int)
                {
                    let call = Expr::Call {
                        name: inner.clone(),
                        args: self.retype_ints(sc, elems, want),
                        line: *l,
                    };
                    let wrapped = [args[0].clone(), call];
                    return self.compile_call(sc, REIFY_CALL, &wrapped, line);
                }
            }
        }
        // `mutableMapOf<Long, Long>()`: several type arguments are static
        // types only (see [`reify_arg_list`]) and bind nothing.
        if name == REIFY_CALL && args.len() == 2 && reify_arg_list(&args[0]).len() > 1 {
            return self.compile_expr(sc, &args[1]);
        }
        if name == REIFY_CALL && args.len() == 2 {
            // `tagged<U>(x)` inside a `reified U` body passes U's OWN binding
            // on, not the four characters `U`. The type argument is a literal
            // everywhere else.
            match reify_arg_name(&args[0]).filter(|n| self.cur_reified.contains(n)) {
                Some(_) => self.b.emit(Op::Extended(KT_REIFIED, 0), line),
                None => {
                    self.compile_expr(sc, &args[0])?;
                    0
                }
            };
            self.b.emit(Op::Extended(KT_REIFY, 0), line);
            let t = self.compile_expr(sc, &args[1])?;
            self.b.emit(Op::Extended(KT_REIFY, 1), line);
            return Ok(t);
        }
        // `P { … }` for a `fun interface P` — the SAM constructor, which builds
        // the interface's conversion class around the lambda.
        if args.len() == 1 && matches!(args[0], Expr::Lambda { .. } | Expr::FunRef { .. }) {
            let sam = format!("{name}$<sam>");
            if self.classes.contains_key(&sam) {
                return self.compile_call(sc, &sam, args, line);
            }
        }
        // `apply { … }` / `also { … }` / `let { … }` with no receiver, inside a
        // body that has a `this` — the scope functions are extensions on any
        // `T`, so the implicit receiver is the one they apply to:
        // `fun birthday() = apply { age++ }`. The block may be a function value
        // as well as a literal (`fun build(b: C.() -> Unit) = apply(b)`). A
        // user function or member of the same name is declared closer and wins.
        if matches!(name, "apply" | "also" | "let" | "takeIf" | "takeUnless")
            && args.len() == 1
            && sc.slot("this").is_some()
            && !self.declares_fun(name)
            && !self.local_sigs.contains_key(name)
            && !self
                .cur_class
                .as_ref()
                .and_then(|c| self.classes.get(c))
                .is_some_and(|m| m.methods.contains_key(name))
        {
            let call = Expr::MethodCall {
                recv: Box::new(Expr::Var("this".into())),
                name: name.to_string(),
                args: args.to_vec(),
                safe: false,
                line,
            };
            return self.compile_expr(sc, &call);
        }
        // A non-local `return` (see [`NONLOCAL_RETURN`]): the value, boxed for
        // the target function's declared result exactly as its own `return`
        // would box it, then the raise that carries it out of the lambda.
        if name == NONLOCAL_RETURN {
            let Some((target, ret)) = self.nlr_target.clone() else {
                return Err(format!("`return` is not allowed here (line {line})"));
            };
            match args.first() {
                Some(e) if ret == Type::Float => {
                    self.compile_expr(sc, e)?;
                }
                Some(e) => {
                    self.compile_erased(sc, e)?;
                }
                None => {
                    self.b.emit(Op::LoadUndef, line);
                }
            }
            let t = self.b.add_constant(Value::str(target));
            self.b.emit(Op::LoadConst(t), line);
            self.b.emit(Op::CallBuiltin(KT_NLR_RAISE, 2), line);
            return Ok(Type::Unit);
        }
        // `return@label` out of an enclosing lambda (see [`LABELED_RETURN`]):
        // the value goes to that lambda's erased result position, then the
        // raise carries it out through every frame in between.
        if name == LABELED_RETURN {
            let Some(Expr::Str(tag)) = args.first() else {
                return Err(format!("malformed labeled return (line {line})"));
            };
            match args.get(1) {
                Some(e) => {
                    self.compile_erased(sc, e)?;
                }
                None => {
                    self.b.emit(Op::LoadUndef, line);
                }
            }
            self.compile_expr(sc, &Expr::Str(tag.clone()))?;
            self.b.emit(Op::CallBuiltin(KT_NLR_RAISE, 2), line);
            return Ok(Type::Unit);
        }
        if name == RECV_LAMBDA {
            if let [lambda, Expr::Int(extra), Expr::Int(code), Expr::Str(cls)] = args {
                let class = match cls.as_slice() {
                    [StrExpr::Text(c)] if !c.is_empty() => Some(c.clone()),
                    _ => None,
                };
                self.lambda_recv = Some((type_from_code(*code), class));
                self.lambda_recv_it = *extra == 1;
                return self.compile_expr(sc, lambda);
            }
        }
        // The width-boxing intrinsic (see [`BOX_WIDTH`]).
        if name == BOX_WIDTH {
            if let Some(inner) = args.first() {
                self.compile_erased(sc, inner)?;
            }
            return Ok(Type::Obj);
        }
        if name == RUST_COMPILE {
            if let Some(body) = args.first() {
                self.compile_expr(sc, body)?;
                self.b.emit(Op::Extended(KT_FFI_COMPILE, 0), line);
            }
            self.b.emit(Op::LoadUndef, line);
            return Ok(Type::Unit);
        }
        // A call on a local binding invokes a first-class lambda value `f(args)`
        // — the local holds a closure handle. Locals win over same-named free
        // functions (lexical shadowing), matching Kotlin.
        if let Some(slot) = sc.slot(name) {
            // …unless the local holds an instance of a class declaring
            // `operator fun invoke`, in which case `b(5)` is that method, not a
            // closure call. Kotlin resolves the same way: the `invoke` operator
            // is what makes any value callable.
            if let Some(cls) = sc.class_of(name) {
                if self
                    .classes
                    .get(&cls)
                    .is_some_and(|m| m.methods.keys().any(|k| unmangled(k) == "invoke"))
                {
                    let recv = Expr::Var(name.to_string());
                    return self.compile_member(sc, &recv, "invoke", args, false, line);
                }
            }
            self.b.emit(Op::GetSlot(slot), line);
            for a in args {
                self.compile_expr(sc, a)?;
            }
            self.b
                .emit(Op::CallBuiltin(KT_CLOSURE_CALL, args.len() as u8), line);
            // The declared result type of the annotation, when there was one.
            // It has to agree with what `infer` answers for the same node, or
            // the two disagree on whether a result needs the 32-bit wrap:
            // `-f(Int.MIN_VALUE)` narrows only if this says `Int`.
            return Ok(sc.fn_ret_of(name));
        }
        // A user `fun` shadows a default-imported stdlib function of the same
        // name (`fun check(a: Int)`, `fun max(…)`): Kotlin resolves the file's
        // own package before the default imports, whenever the user function
        // accepts the call.
        if let Some((sub, sig)) = self.shadowing_user_fun(sc, name, args) {
            return self.compile_user_fun_call(sc, &sub, sig, args, line);
        }
        match name {
            "println" | "print" => {
                if args.len() > 1 {
                    return Err(format!("{name} takes at most one argument in M0"));
                }
                let argc = args.len() as u8;
                if let Some(a) = args.first() {
                    let t = self.compile_expr(sc, a)?;
                    self.emit_display(t);
                }
                // In a program that uses exceptions the print goes through a
                // host builtin that is suppressed while an exception unwinds, so
                // nothing is emitted between a `throw` and its handler. Without a
                // `try` the native op stays (and the builtin's Unit result stands
                // in for the `LoadUndef` the native form needs).
                if self.has_try {
                    let id = if name == "println" {
                        KT_PRINTLN
                    } else {
                        KT_PRINT
                    };
                    self.b.emit(Op::CallBuiltin(id, argc), line);
                } else {
                    self.b.emit(
                        match (name, argc) {
                            ("println", 0) => Op::PrintLn(0),
                            ("println", _) => Op::PrintLn(1),
                            (_, 0) => Op::Print(0),
                            _ => Op::Print(1),
                        },
                        line,
                    );
                    self.b.emit(Op::LoadUndef, line); // println returns Unit
                }
                Ok(Type::Unit)
            }
            // `with(x) { … }` — the free-function spelling of `x.run { … }`,
            // and the only scope function written as a call rather than on a
            // receiver. It routes through the same builtin.
            "with" if args.len() == 2 && is_lambda(&args[1]) => {
                self.compile_member(sc, &args[0], "run", &args[1..], false, line)
            }
            // `runCatching { … }` — run the block and package its outcome as a
            // `Result`. It is a catch, so the program counts as using
            // exceptions (see [`uses_exceptions`]) and the pending-slot
            // machinery is emitted.
            "runCatching" if args.len() == 1 && is_lambda(&args[0]) => {
                self.compile_expr(sc, &args[0])?;
                self.b.emit(Op::CallBuiltin(KT_RUN_CATCHING, 0), line);
                Ok(Type::Obj)
            }
            // `assert(cond) { msg }`: JVM assertions are off unless `-ea` is passed,
            // and neither `kotlin` nor `java` passes it, so the check never fires.
            // The condition is still evaluated (it is an ordinary argument);
            // the message lambda is lazy and never runs.
            "assert" if matches!(args.len(), 1 | 2) => {
                self.compile_expr(sc, &args[0])?;
                self.b.emit(Op::Pop, line);
                self.b.emit(Op::LoadUndef, line);
                Ok(Type::Unit)
            }
            "exitProcess" | "measureTimeMillis" | "measureNanoTime"
                if is_system_member(name, args.len()) =>
            {
                self.compile_system(sc, name, args, line)
            }
            // `kotlin.io` stdin reads, served by the same host builtin.
            "readLine" | "readln" if args.is_empty() => self.compile_system(sc, name, args, line),
            // `run { … }` with no receiver: a block evaluated on the spot for
            // its value. The closure takes no parameter at all, which is what
            // separates it from the receiver form.
            "run" if args.len() == 1 && is_lambda(&args[0]) => {
                self.compile_expr(sc, &args[0])?;
                self.b.emit(Op::CallBuiltin(KT_CLOSURE_CALL, 0), line);
                Ok(Type::Unknown)
            }
            // `lazy { … }` written as a VALUE rather than behind `by`. It builds
            // the very cell the delegate form stores, so the two share one
            // representation — the difference is only that a `by lazy` binding
            // is forced on every read, where this one is forced by `.value`.
            "lazy" if args.len() == 1 && is_lambda(&args[0]) => {
                self.compile_expr(sc, &args[0])?;
                self.b.emit(Op::Extended(KT_LAZY_NEW, 0), line);
                Ok(Type::Obj)
            }
            // `sequenceOf(a, b, c)` is a FINITE sequence, so it is the read-only
            // list its elements make, carrying the `Sequence` tag. The tag is
            // what its diagnostics name — `sequenceOf<Int>().first()` says
            // `Sequence is empty.`, not `List is empty.` — and applying it
            // through the same `asSequence` the member spelling uses keeps the
            // two builders from drifting.
            // `emptySequence()` is the empty `sequenceOf()`.
            "sequenceOf" | "emptySequence" if name == "sequenceOf" || args.is_empty() => {
                for a in args {
                    self.compile_erased(sc, a)?;
                }
                self.b
                    .emit(Op::Extended(KT_LIST_RO, args.len() as u8), line);
                let nidx = self.b.add_constant(Value::str("asSequence"));
                self.b.emit(Op::LoadConst(nidx), line);
                self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), line);
                Ok(Type::Obj)
            }
            // `generateSequence(seed) { next }` — the one sequence that is
            // genuinely lazy here, because it is the one that can be endless.
            // The step answers Kotlin `null` to end it.
            // `generateSequence { … }` — no seed: every element, the first
            // included, is the function's answer, until it answers `null`. The
            // lateinit marker in the seed position tells the host so.
            "generateSequence" if args.len() == 1 && is_lambda(&args[0]) => {
                self.b.emit(Op::Extended(KT_LATEINIT, 0), line);
                if let Expr::Lambda { body, .. } = &args[0] {
                    self.zero_arity_body = Some(body.as_ptr());
                }
                self.compile_expr(sc, &args[0])?;
                self.b.emit(Op::CallBuiltin(KT_GENSEQ, 0), line);
                Ok(Type::Obj)
            }
            "generateSequence" if args.len() == 2 && is_lambda(&args[1]) => {
                self.compile_erased(sc, &args[0])?;
                // The step's parameter is the seed's type, so `{ it + 1 }` over an
                // `Int` seed wraps at 32 bits as Kotlin's does.
                let seed_ty = match self.infer(sc, &args[0]) {
                    t @ (Type::Int | Type::Long | Type::Double | Type::Char) => t,
                    _ => Type::Unknown,
                };
                self.lambda_hint = Some(vec![(seed_ty, Type::Unknown)]);
                self.compile_expr(sc, &args[1])?;
                self.lambda_hint = None;
                self.b.emit(Op::CallBuiltin(KT_GENSEQ, 0), line);
                Ok(Type::Obj)
            }
            // `compareBy { … }` / `compareByDescending { … }` — a `Comparator`
            // over one or more key selectors, for `sortedWith`. The selectors
            // are ordinary one-parameter lambdas, so each is compiled to a
            // closure value and the host holds the chain.
            // `compareBy(comparator) { selector }` — the selector's results
            // ordered by `comparator` (`compareByDescending` swaps the operands):
            // `Comparator { a, b -> cmp.compare(sel(a), sel(b)) }`. Both are
            // evaluated once, into hidden locals the comparator captures.
            "compareBy" | "compareByDescending"
                if args.len() == 2
                    && !is_selector(&args[0])
                    && !self.declares_fun(name)
                    && !self.local_sigs.contains_key(name) =>
            {
                let id = HOIST_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (cmp, sel) = (format!("#cmpby_cmp{id}"), format!("#cmpby_sel{id}"));
                self.compile_expr(sc, &args[0])?;
                let slot = sc.declare(&cmp, Type::Obj, false);
                self.b.emit(Op::SetSlot(slot), line);
                self.compile_expr(sc, &args[1])?;
                let slot = sc.declare(&sel, Type::Obj, false);
                self.b.emit(Op::SetSlot(slot), line);
                let (a, b) = (format!("#cmpby_a{id}"), format!("#cmpby_b{id}"));
                let (l, r) = if name == "compareBy" {
                    (&a, &b)
                } else {
                    (&b, &a)
                };
                let key = |v: &str| Expr::Invoke {
                    target: Box::new(Expr::Var(sel.clone())),
                    args: vec![Expr::Var(v.to_string())],
                    line,
                };
                let body = Expr::MethodCall {
                    recv: Box::new(Expr::Var(cmp.clone())),
                    name: "compare".into(),
                    args: vec![key(l), key(r)],
                    safe: false,
                    line,
                };
                let lambda = Expr::Lambda {
                    params: vec![(a.clone(), Type::Unknown), (b.clone(), Type::Unknown)],
                    body: vec![Stmt::new(line, StmtKind::Expr(body))],
                    catch_tag: None,
                };
                self.compile_expr(sc, &lambda)?;
                Ok(Type::Obj)
            }
            // `compareValues(a, b)` — natural order with `null` first, which is
            // exactly `nullsFirst()`'s comparator.
            "compareValues"
                if args.len() == 2
                    && !self.declares_fun(name)
                    && !self.local_sigs.contains_key(name) =>
            {
                let call = Expr::MethodCall {
                    recv: Box::new(Expr::Call {
                        name: "nullsFirst".into(),
                        args: Vec::new(),
                        line,
                    }),
                    name: "compare".into(),
                    args: args.to_vec(),
                    safe: false,
                    line,
                };
                self.compile_expr(sc, &call)?;
                Ok(Type::Int)
            }
            // `compareValuesBy(a, b, sel…)` — the first selector whose
            // `compareValues` is non-zero decides; `0` when none is. `a` and `b`
            // are evaluated once, and each selector at most twice, in order.
            "compareValuesBy"
                if args.len() >= 3
                    && !self.declares_fun(name)
                    && !self.local_sigs.contains_key(name) =>
            {
                let id = HOIST_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (a, b) = (format!("#cvb_a{id}"), format!("#cvb_b{id}"));
                let var = |n: &str| Box::new(Expr::Var(n.to_string()));
                let mut acc = Expr::Int(0);
                for (i, sel) in args[2..].iter().enumerate().rev() {
                    let key = |v: &str| Expr::Invoke {
                        target: Box::new(sel.clone()),
                        args: vec![Expr::Var(v.to_string())],
                        line,
                    };
                    let c = format!("#cvb_c{id}_{i}");
                    let cmp = Expr::Call {
                        name: "compareValues".into(),
                        args: vec![key(&a), key(&b)],
                        line,
                    };
                    acc = Expr::Seq {
                        binds: vec![(c.clone(), cmp)],
                        value: Box::new(Expr::If(IfExpr {
                            cond: Box::new(Expr::Binary {
                                op: BinOp::Ne,
                                l: var(&c),
                                r: Box::new(Expr::Int(0)),
                            }),
                            then: vec![Stmt::new(line, StmtKind::Expr(Expr::Var(c.clone())))],
                            els: Some(vec![Stmt::new(line, StmtKind::Expr(acc))]),
                            line,
                        })),
                    };
                }
                let whole = Expr::Seq {
                    binds: vec![(a, args[0].clone()), (b, args[1].clone())],
                    value: Box::new(acc),
                };
                self.compile_expr(sc, &whole)?;
                Ok(Type::Int)
            }
            // The selectors may be lambdas or callable references
            // (`compareBy(String::length)`), each compiled to a closure value.
            "compareBy" | "compareByDescending"
                if !args.is_empty() && args.iter().all(is_selector) =>
            {
                for a in args {
                    if is_lambda(a) {
                        self.lambda_hint = Some(vec![(Type::Unknown, Type::Unknown)]);
                    }
                    self.compile_expr(sc, a)?;
                    self.lambda_hint = None;
                }
                let nidx = self.b.add_constant(Value::str(name.to_string()));
                self.b.emit(Op::LoadConst(nidx), line);
                self.b
                    .emit(Op::CallBuiltin(KT_COMPARATOR, args.len() as u8), line);
                Ok(Type::Obj)
            }
            // `Comparator { a, b -> … }` — the SAM constructor of
            // `java.util.Comparator`. Every comparator consumer already takes a
            // two-parameter closure as one, so the lambda IS the comparator.
            "Comparator"
                if args.len() == 1 && is_lambda(&args[0]) && !self.classes.contains_key(name) =>
            {
                self.lambda_hint = Some(vec![(Type::Unknown, Type::Unknown); 2]);
                self.compile_expr(sc, &args[0])?;
                self.lambda_hint = None;
                Ok(Type::Obj)
            }
            // `Pair(a, b)` / `Triple(a, b, c)` — the constructor spellings of
            // what `a to b` already builds.
            // `Random(seed)` / `Random()` under `import java.util.Random` (or
            // `java.util.*`) — the JDK's generator, not Kotlin's.
            "Random"
                if args.len() <= 1
                    && self.jrandom_imported
                    && !self.random_imported
                    && !self.classes.contains_key("Random") =>
            {
                self.compile_jrandom(sc, args, line)
            }
            // `Random(seed)` — the stdlib's seeded `XorWowRandom`.
            "Random"
                if args.len() == 1
                    && self.random_imported
                    && !self.classes.contains_key("Random") =>
            {
                self.compile_expr(sc, &args[0])?;
                self.b.emit(Op::Extended(KT_RANDOM, 0), line);
                Ok(Type::Obj)
            }
            // `Regex(pattern)` — the same value `pattern.toRegex()` builds, so it
            // lowers to that member call.
            // `Regex(pattern, option)` / `Regex(pattern, setOf(options))`: the
            // options are static, so they fold into the pattern as inline flags.
            "Regex" if args.len() == 2 && !self.classes.contains_key("Regex") => {
                let Some(src) = regex_with_options(&args[0], &args[1], line) else {
                    return Err("unresolved reference: RegexOption".to_string());
                };
                self.compile_call(sc, "Regex", &[src], line)
            }
            "Regex" if args.len() == 1 && !self.classes.contains_key("Regex") => {
                self.compile_expr(sc, &args[0])?;
                let nidx = self.b.add_constant(Value::str("toRegex"));
                self.b.emit(Op::LoadConst(nidx), line);
                self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), line);
                Ok(Type::Obj)
            }
            "Pair" if args.len() == 2 => {
                for a in args {
                    self.compile_erased(sc, a)?;
                }
                self.b.emit(Op::Extended(KT_PAIR, 0), line);
                Ok(Type::Obj)
            }
            // `String(chars)` — the `CharArray` constructor, which is
            // `chars.concatToString()` — and `String(bytes)`, the `ByteArray`
            // one, which decodes UTF-8. The host tells them apart by the
            // array's descriptor (`#stringOf`).
            "String" if args.len() == 1 && !self.classes.contains_key("String") => {
                let call = Expr::MethodCall {
                    recv: Box::new(args[0].clone()),
                    name: "#stringOf".to_string(),
                    args: Vec::new(),
                    safe: false,
                    line,
                };
                self.compile_expr(sc, &call)?;
                Ok(Type::String)
            }
            // `naturalOrder()` / `reverseOrder()` — the `Comparable` order and its
            // reverse, lowered to the two-argument comparator lambda every
            // `sortedWith`/`maxWith`/`toSortedMap` consumer already takes.
            "naturalOrder" | "reverseOrder"
                if args.is_empty()
                    && !self.declares_fun(name)
                    && !self.local_sigs.contains_key(name) =>
            {
                let (a, b) = ("#ord_a".to_string(), "#ord_b".to_string());
                let (l, r) = if name == "naturalOrder" {
                    (&a, &b)
                } else {
                    (&b, &a)
                };
                let body = Expr::MethodCall {
                    recv: Box::new(Expr::Var(l.clone())),
                    name: "compareTo".to_string(),
                    args: vec![Expr::Var(r.clone())],
                    safe: false,
                    line,
                };
                let lambda = Expr::Lambda {
                    params: vec![(a.clone(), Type::Unknown), (b.clone(), Type::Unknown)],
                    body: vec![Stmt::new(line, StmtKind::Expr(body))],
                    catch_tag: None,
                };
                self.compile_expr(sc, &lambda)?;
                Ok(Type::Obj)
            }
            // `nullsFirst(cmp)` / `nullsLast(cmp)` — the stdlib's
            // `Comparator { a, b -> when { a === b -> 0; a == null -> -1;
            // b == null -> 1; else -> cmp.compare(a, b) } }` (signs flipped for
            // `nullsLast`), and the no-argument forms over `naturalOrder()`.
            // `cmp` is evaluated once, into a hidden local the lambda captures.
            "nullsFirst" | "nullsLast"
                if args.len() <= 1
                    && !self.declares_fun(name)
                    && !self.local_sigs.contains_key(name) =>
            {
                let inner = match args.first() {
                    Some(a) => a.clone(),
                    None => Expr::Call {
                        name: "naturalOrder".into(),
                        args: Vec::new(),
                        line,
                    },
                };
                let cmp = format!("#{name}_cmp");
                self.compile_expr(sc, &inner)?;
                let slot = sc.declare(&cmp, Type::Obj, false);
                self.b.emit(Op::SetSlot(slot), line);
                let (a, b) = ("#nul_a".to_string(), "#nul_b".to_string());
                let null_first = if name == "nullsFirst" { -1 } else { 1 };
                let var = |n: &str| Box::new(Expr::Var(n.to_string()));
                let is_null = |n: &str| {
                    Box::new(Expr::Binary {
                        op: BinOp::Eq,
                        l: var(n),
                        r: Box::new(Expr::Null),
                    })
                };
                let arm = |cond: Box<Expr>, then: Expr, els: Expr| {
                    Expr::If(IfExpr {
                        cond,
                        then: vec![Stmt::new(line, StmtKind::Expr(then))],
                        els: Some(vec![Stmt::new(line, StmtKind::Expr(els))]),
                        line,
                    })
                };
                let body = arm(
                    Box::new(Expr::Binary {
                        op: BinOp::RefEq,
                        l: var(&a),
                        r: var(&b),
                    }),
                    Expr::Int(0),
                    arm(
                        is_null(&a),
                        Expr::Int(null_first),
                        arm(
                            is_null(&b),
                            Expr::Int(-null_first),
                            Expr::MethodCall {
                                recv: var(&cmp),
                                name: "compare".into(),
                                args: vec![Expr::Var(a.clone()), Expr::Var(b.clone())],
                                safe: false,
                                line,
                            },
                        ),
                    ),
                );
                let lambda = Expr::Lambda {
                    params: vec![(a, Type::Unknown), (b, Type::Unknown)],
                    body: vec![Stmt::new(line, StmtKind::Expr(body))],
                    catch_tag: None,
                };
                self.compile_expr(sc, &lambda)?;
                Ok(Type::Obj)
            }
            // `PriorityQueue()` and its overloads — see `compile_priority_queue`.
            "PriorityQueue"
                if args.len() <= 2 && self.pq_imported && self.class_meta(name).is_none() =>
            {
                self.compile_priority_queue(sc, args, line)
            }
            // `ArrayDeque()` / `ArrayDeque(capacity)` / `ArrayDeque(elements)` —
            // a mutable list tagged as the deque class, whose members word
            // their own faults (see `host::ListImpl::Deque`).
            // `java.util.LinkedList()` / `LinkedList(elements)` — a mutable
            // list tagged as the JDK class, which carries the `Deque` members
            // and words its index faults `Index: i, Size: n` (see
            // `host::ListImpl::Linked`).
            "LinkedList" if args.len() <= 1 && !self.classes.contains_key("LinkedList") => {
                match args.first() {
                    Some(a) => {
                        self.compile_member(sc, a, "toMutableList", &[], false, line)?;
                    }
                    None => {
                        self.b.emit(Op::Extended(KT_LIST, 0), line);
                    }
                }
                let tidx = self.b.add_constant(Value::str("linked"));
                self.b.emit(Op::LoadConst(tidx), line);
                self.b.emit(Op::Extended(KT_LIST_TAG, 0), line);
                Ok(Type::Obj)
            }
            "ArrayDeque" if args.len() <= 1 && !self.classes.contains_key("ArrayDeque") => {
                match args.first() {
                    Some(a) if !self.infer(sc, a).is_int() => {
                        self.compile_member(sc, a, "toMutableList", &[], false, line)?;
                    }
                    _ => {
                        self.b.emit(Op::Extended(KT_LIST, 0), line);
                    }
                }
                let tidx = self.b.add_constant(Value::str("deque"));
                self.b.emit(Op::LoadConst(tidx), line);
                self.b.emit(Op::Extended(KT_LIST_TAG, 0), line);
                Ok(Type::Obj)
            }
            // `Any()` — a bare `java.lang.Object`: an instance with no fields,
            // equal only to itself, rendered `java.lang.Object@<hash>`.
            "Any" if args.is_empty() && !self.classes.contains_key("Any") => {
                let meta = self.b.add_constant(Value::str("java.lang.Object\x1fc"));
                self.b.emit(Op::LoadConst(meta), line);
                self.b.emit(Op::Extended(KT_NEW, 0), line);
                Ok(Type::Obj)
            }
            // `synchronized(lock) { … }` on one thread is the block itself: the
            // monitor is never contended, so it is `lock` evaluated, then `run`.
            "synchronized"
                if args.len() == 2
                    && matches!(args[1], Expr::Lambda { .. })
                    && !self.fun_sig.contains_key("synchronized") =>
            {
                self.compile_expr(sc, &args[0])?;
                self.b.emit(Op::Pop, line);
                self.compile_call(sc, "run", &args[1..], line)
            }
            // `uintArrayOf(1u, 2u)` / `UIntArray(n)` / `UIntArray(n) { … }` —
            // an array of unsigned boxes, its literals taking the element type.
            "uintArrayOf" | "ulongArrayOf" | "ubyteArrayOf" | "ushortArrayOf" | "UIntArray"
            | "ULongArray" | "UByteArray" | "UShortArray"
                if !self.classes.contains_key(name) =>
            {
                let kind = match name {
                    "uintArrayOf" | "UIntArray" => "UInt",
                    "ulongArrayOf" | "ULongArray" => "ULong",
                    "ubyteArrayOf" | "UByteArray" => "UByte",
                    _ => "UShort",
                };
                let lit = |bits: Expr| Expr::Call {
                    name: UNSIGNED_LIT.to_string(),
                    args: vec![bits, Expr::Str(vec![StrExpr::Text(kind.to_string())])],
                    line,
                };
                let class = format!("kotlin.{kind}Array");
                if name.ends_with("Of") {
                    let elems: Vec<Expr> = args
                        .iter()
                        .map(|a| match a {
                            Expr::Call {
                                name: l, args: la, ..
                            } if l == UNSIGNED_LIT => lit(la[0].clone()),
                            other => other.clone(),
                        })
                        .collect();
                    self.compile_call(sc, "arrayOf", &elems, line)?;
                    return self.retag_array(&class, line);
                }
                let init = match args.get(1) {
                    Some(f) => f.clone(),
                    None => Expr::Lambda {
                        params: Vec::new(),
                        body: vec![Stmt {
                            line,
                            kind: StmtKind::Expr(lit(Expr::Long(0))),
                        }],
                        catch_tag: None,
                    },
                };
                let first = args.first().cloned().unwrap_or(Expr::Int(0));
                self.compile_call(sc, "Array", &[first, init], line)?;
                self.retag_array(&class, line)
            }
            // `5u` — the bits, then the type the box is of.
            UNSIGNED_LIT if args.len() == 2 => {
                self.compile_expr(sc, &args[0])?;
                self.compile_expr(sc, &args[1])?;
                self.b.emit(Op::Extended(KT_UNSIGNED, 0), line);
                Ok(Type::Obj)
            }
            "Triple" if args.len() == 3 => {
                for a in args {
                    self.compile_erased(sc, a)?;
                }
                self.b.emit(Op::Extended(KT_PAIR, 1), line);
                Ok(Type::Obj)
            }
            // `StringBuilder()` / `StringBuilder(text)` / `StringBuilder(cap)`.
            // The two one-argument overloads are told apart by the VALUE at
            // run time (see [`crate::host::new_builder`]) rather than here: a
            // frontend that inferred `Unknown` for the argument would otherwise
            // have to guess which constructor was written.
            "StringBuilder" | "StringBuffer" if args.len() <= 1 => {
                for a in args {
                    self.compile_expr(sc, a)?;
                }
                self.b
                    .emit(Op::Extended(KT_BUILDER, args.len() as u8), line);
                Ok(Type::Obj)
            }
            // `buildString { … }` / `buildList { … }` are `apply` over a fresh
            // mutable builder, with the result read back out — literally how
            // `kotlin.text` and `kotlin.collections` define them. Desugaring to
            // that instead of adding two more host ops means the block's
            // implicit `this` (`append(x)` with no qualifier) is the receiver
            // scope machinery already used by `apply`, not a second one.
            //
            // The capacity overload (`buildString(64) { … }`) is accepted and
            // its hint discarded: nothing observable depends on it.
            "buildString" | "buildList" | "buildMap" | "buildSet"
                if args.last().is_some_and(is_lambda) =>
            {
                let ctor = match name {
                    "buildString" => "StringBuilder",
                    "buildMap" => "mutableMapOf",
                    "buildSet" => "mutableSetOf",
                    _ => "mutableListOf",
                };
                let fresh = Expr::Call {
                    name: ctor.to_string(),
                    args: Vec::new(),
                    line,
                };
                let filled = Expr::MethodCall {
                    recv: Box::new(fresh),
                    name: "apply".to_string(),
                    args: vec![args[args.len() - 1].clone()],
                    safe: false,
                    line,
                };
                if name == "buildList" {
                    self.compile_expr(sc, &filled)?;
                    // The builder's own class, which does not collapse at any
                    // size and words its bounds fault differently from every
                    // other `List` — see `host::ListImpl::Builder`.
                    let tidx = self.b.add_constant(Value::str("builder"));
                    self.b.emit(Op::LoadConst(tidx), line);
                    self.b.emit(Op::Extended(KT_LIST_TAG, 0), line);
                    return Ok(Type::Obj);
                }
                self.compile_member(sc, &filled, "toString", &[], false, line)?;
                Ok(Type::String)
            }
            // `repeat(n) { … }` runs the block with the index `it`, exactly
            // what `(0 until n).forEach { … }` does — and Kotlin's own `repeat`
            // is that loop. Desugaring keeps the `it` binding, the `Unit`
            // result, and the zero-iteration case all on one code path.
            "repeat" if args.len() == 2 && is_lambda(&args[1]) => {
                let indices = Expr::Range {
                    start: Box::new(Expr::Int(0)),
                    end: Box::new(args[0].clone()),
                    kind: RangeKind::Until,
                };
                self.compile_member(sc, &indices, "forEach", &args[1..], false, line)
            }
            // The `kotlin` preconditions. Their message argument is passed
            // UNEVALUATED (as the lambda it was written as) so the failing path
            // is the only one that runs it; see [`KT_PRECOND`].
            "require" | "requireNotNull" | "check" | "checkNotNull" | "error" | "TODO"
                if args.len() <= 2 =>
            {
                for a in args {
                    self.compile_expr(sc, a)?;
                }
                let nidx = self.b.add_constant(Value::str(name.to_string()));
                self.b.emit(Op::LoadConst(nidx), line);
                self.b
                    .emit(Op::CallBuiltin(KT_PRECOND, args.len() as u8), line);
                // `requireNotNull`/`checkNotNull` answer their subject; the
                // rest answer `Unit` (or never return at all).
                Ok(match name {
                    "requireNotNull" | "checkNotNull" => Type::Unknown,
                    _ => Type::Unit,
                })
            }
            // `Delegates.observable(initial) { … }` / `vetoable`. Reached as a
            // member of `Delegates`, which is rewritten to this free call by the
            // qualifier arm in `compile_member`.
            "__observable" | "__vetoable" if args.len() == 2 => {
                self.compile_expr(sc, &args[0])?;
                self.compile_expr(sc, &args[1])?;
                let vetoable = u8::from(name == "__vetoable");
                self.b.emit(Op::Extended(KT_OBSERVE, vetoable), line);
                Ok(Type::Obj)
            }
            // `sequence { … }` — a lazy sequence whose block SUSPENDS at every
            // `yield`. The block is an ordinary closure here; what makes it a
            // coroutine is the op below, which parks it on a heap object the
            // pipeline pulls from. See [`crate::host::KT_YIELD`].
            "sequence" | "iterator" if args.len() == 1 => {
                self.compile_expr(sc, &args[0])?;
                self.b
                    .emit(Op::Extended(KT_SEQ_NEW, u8::from(name == "iterator")), line);
                Ok(Type::Obj)
            }
            // `yieldAll(xs)` is `for (x in xs) yield(x)` — the stdlib declares
            // it as exactly that, and lowering it that way keeps ONE suspension
            // path rather than a second one that would have to re-implement it.
            "yieldAll" if args.len() == 1 => {
                let body = vec![Stmt::new(
                    line,
                    StmtKind::Expr(Expr::Call {
                        name: "yield".to_string(),
                        args: vec![Expr::Var(YIELD_ALL_VAR.to_string())],
                        line,
                    }),
                )];
                self.compile_stmt(
                    sc,
                    &Stmt::new(
                        line,
                        StmtKind::ForIn {
                            var: YIELD_ALL_VAR.to_string(),
                            parts: Vec::new(),
                            iter: args[0].clone(),
                            body,
                            label: None,
                        },
                    ),
                )?;
                self.b.emit(Op::LoadUndef, line);
                Ok(Type::Unit)
            }
            // `yield(v)` inside such a block. Kotlin declares it on
            // `SequenceScope`, so it can only appear inside one; here it is a
            // free name, and a program that declares its own `fun yield` shadows
            // it through the local/global lookup that precedes this match.
            "yield" if args.len() == 1 => {
                // Erased: a `Long` element must carry its width into the sequence, or
                // a later `it == 2L` compares an `Int` against a `Long`.
                self.compile_erased(sc, &args[0])?;
                self.b.emit(Op::Extended(KT_YIELD, 0), line);
                Ok(Type::Unit)
            }
            // `IntRange(start, endInclusive)` / `LongRange(…)` — the
            // CONSTRUCTOR spelling of `start..endInclusive`, which is the same
            // object: Kotlin's `1..5` compiles to `new IntRange(1, 5)`. An
            // empty one (`IntRange(5, 1)`) is a range whose end precedes its
            // start, exactly as `5..1` is.
            // `LongRange(1, 3)` takes `Long`s, so its `Int` literals are widened
            // the way any `Long` parameter widens one.
            "IntRange" | "LongRange" if args.len() == 2 => {
                let ends = match name {
                    "LongRange" => self.retype_ints(sc, args, Type::Long),
                    _ => args.to_vec(),
                };
                self.compile_expr(
                    sc,
                    &Expr::Range {
                        start: Box::new(ends[0].clone()),
                        end: Box::new(ends[1].clone()),
                        kind: RangeKind::Inclusive,
                    },
                )
            }
            // `listOfNotNull(a, b, c)` is `listOf(a, b, c).filterNotNull()` —
            // the nulls are dropped at run time because the frontend cannot see
            // which arguments are null (`listOfNotNull(maybe, "b")` depends on
            // a value, not a type).
            "listOfNotNull" => {
                for a in args {
                    self.compile_erased(sc, a)?;
                }
                self.b.emit(Op::Extended(KT_LIST, args.len() as u8), line);
                let nidx = self.b.add_constant(Value::str("filterNotNull".to_string()));
                self.b.emit(Op::LoadConst(nidx), line);
                self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), line);
                // Kotlin declares TWO overloads and they hand back different
                // classes. The vararg one is `filterNotNull()`, a plain
                // `ArrayList` — what the above already produces. The
                // ONE-argument one is `if (element != null) listOf(element)
                // else emptyList()`, so it collapses onto `EmptyList` or
                // `SingletonList` and words its out-of-range fault the way a
                // literal does. Which one runs is decided by arity here, not by
                // any runtime value.
                if args.len() == 1 {
                    let tidx = self.b.add_constant(Value::str("literal"));
                    self.b.emit(Op::LoadConst(tidx), line);
                    self.b.emit(Op::Extended(KT_LIST_TAG, 0), line);
                }
                Ok(Type::Obj)
            }
            // `ArrayList(other)` copies a collection, where `ArrayList()` builds
            // an empty one. A `List` iterates in position order however it was
            // built, so unlike its `Set`/`Map` siblings it needs no order spec.
            // `ArrayList(initialCapacity)` — an `Int` argument is the capacity
            // constructor: an EMPTY list, refused for a negative capacity.
            "ArrayList"
                if args.len() == 1
                    && self.infer(sc, &args[0]) == Type::Int
                    && !self.declares_fun(name) =>
            {
                self.compile_member(sc, &args[0], "#arrayListCapacity", &[], false, line)?;
                Ok(Type::Obj)
            }
            "ArrayList" if args.len() == 1 => {
                self.compile_member(sc, &args[0], "toMutableList", &[], false, line)
            }
            // Collection builders → heap objects. `listOf`/`emptyList` take the
            // READ-ONLY op: Kotlin's read-only literal is not a `java.util
            // .ArrayList` — it is `EmptyList`, a `SingletonList` or an
            // array-backed `Arrays$ArrayList` depending on its length — and
            // that class decides the wording of an out-of-range index. The
            // mutable builders are `ArrayList`s and take the plain op. See
            // `host::ListImpl`.
            "listOf" | "emptyList" => {
                for a in args {
                    self.compile_erased(sc, a)?;
                }
                self.b
                    .emit(Op::Extended(KT_LIST_RO, args.len() as u8), line);
                Ok(Type::Obj)
            }
            "mutableListOf" | "arrayListOf" | "ArrayList" => {
                for a in args {
                    self.compile_erased(sc, a)?;
                }
                self.b.emit(Op::Extended(KT_LIST, args.len() as u8), line);
                Ok(Type::Obj)
            }
            // Array builders → a heap array.
            //
            // The PRIMITIVE builders know their descriptor from their own name:
            // `intArrayOf(1, 2)` is an `int[]`, which renders `[I@…`, and no
            // JVM ever renders it `[Ljava.lang.Integer;@…`. Inferring it from
            // the element values instead — which is all this used to do — gave
            // the boxed name to every one of them. Only `arrayOf` is left to
            // infer (see `crate::host::array_desc`), because its element type
            // is a static type argument this call does not carry.
            "arrayOf" | "intArrayOf" | "longArrayOf" | "doubleArrayOf" | "floatArrayOf"
            | "booleanArrayOf" | "charArrayOf" | "shortArrayOf" | "byteArrayOf" => {
                for a in args {
                    self.compile_erased(sc, a)?;
                }
                let didx = self.b.add_constant(Value::str(array_literal_desc(name)));
                self.b.emit(Op::LoadConst(didx), line);
                self.b.emit(Op::Extended(KT_ARRAY, args.len() as u8), line);
                Ok(Type::Obj)
            }
            // `IntArray(n)` / `DoubleArray(n)` / `BooleanArray(n)` — a zero-filled
            // primitive array — and the initializer form `IntArray(n) { it * 2 }`,
            // which fills each slot with the lambda applied to its index. The
            // generic `Array(n) { … }` exists only in the initializer form
            // (Kotlin has no zero-filled `Array(n)`), so its descriptor is
            // inferred from the elements the lambda produced.
            "IntArray" | "DoubleArray" | "BooleanArray" | "CharArray" | "LongArray"
            | "FloatArray" | "ShortArray" | "ByteArray" | "Array" => {
                let desc = match name {
                    "DoubleArray" => "[D",
                    "LongArray" => "[J",
                    "FloatArray" => "[F",
                    "ShortArray" => "[S",
                    "ByteArray" => "[B",
                    "BooleanArray" => "[Z",
                    "CharArray" => "[C",
                    "Array" => "",
                    _ => "[I",
                };
                match args.len() {
                    2 => {
                        self.compile_expr(sc, &args[0])?; // size
                        let didx = self.b.add_constant(Value::str(desc));
                        self.b.emit(Op::LoadConst(didx), line);
                        self.compile_expr(sc, &args[1])?; // the init lambda
                        self.b.emit(Op::CallBuiltin(KT_ARRAY_INIT, 0), line);
                    }
                    1 if name != "Array" => {
                        self.compile_expr(sc, &args[0])?;
                        let didx = self.b.add_constant(Value::str(desc));
                        self.b.emit(Op::LoadConst(didx), line);
                        self.b.emit(Op::Extended(KT_ARRAY_NEW, 0), line);
                    }
                    _ => {
                        return Err(format!(
                            "{name} takes a size and (for `Array`, requires) an \
                             `{name}(n) {{ … }}` initializer lambda"
                        ))
                    }
                }
                Ok(Type::Obj)
            }
            // `List(n) { … }` / `MutableList(n) { … }` — the stdlib's
            // `MutableList(size, init)`, an `ArrayList` filled with the lambda
            // applied to each index. It shares the array initializer's loop; the
            // `List` descriptor makes the host build a list and fault a negative
            // size the way `ArrayList(-1)` does.
            "List" | "MutableList" if args.len() == 2 && self.class_meta(name).is_none() => {
                self.compile_expr(sc, &args[0])?;
                let didx = self.b.add_constant(Value::str("List"));
                self.b.emit(Op::LoadConst(didx), line);
                self.compile_expr(sc, &args[1])?;
                self.b.emit(Op::CallBuiltin(KT_ARRAY_INIT, 0), line);
                Ok(Type::Obj)
            }
            // `emptyArray<T>()` — `arrayOf<T>()` with nothing in it.
            "emptyArray" if args.is_empty() && !self.declares_fun(name) => {
                let didx = self
                    .b
                    .add_constant(Value::str(array_literal_desc("arrayOf")));
                self.b.emit(Op::LoadConst(didx), line);
                self.b.emit(Op::Extended(KT_ARRAY, 0), line);
                Ok(Type::Obj)
            }
            // `arrayOfNulls<T>(n)` — an `Array<T?>` of `n` nulls: the generic
            // `Array(n) { null }`, which shares its size check and descriptor.
            "arrayOfNulls" if args.len() == 1 && !self.declares_fun(name) => {
                let fill = Expr::Lambda {
                    params: Vec::new(),
                    body: vec![Stmt::new(line, StmtKind::Expr(Expr::Null))],
                    catch_tag: None,
                };
                self.compile_expr(sc, &args[0])?;
                let didx = self.b.add_constant(Value::str(""));
                self.b.emit(Op::LoadConst(didx), line);
                self.compile_expr(sc, &fill)?;
                self.b.emit(Op::CallBuiltin(KT_ARRAY_INIT, 0), line);
                Ok(Type::Obj)
            }
            // `Char(code)` — the checked constructor. Unlike `code.toChar()`,
            // which truncates, a code outside `0..0xFFFF` is refused.
            "Char" if args.len() == 1 && self.class_meta(name).is_none() => {
                self.compile_expr(sc, &args[0])?;
                let nidx = self.b.add_constant(Value::str("#charOfCode"));
                self.b.emit(Op::LoadConst(nidx), line);
                self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), line);
                Ok(Type::Char)
            }
            // A built-in throwable constructor: `RuntimeException("boom")`,
            // `IllegalStateException()`. Only reached when no user class or local
            // shadows the name (the constructor/user-function arms run first).
            // The `(message, cause)` and `(cause)` constructors exist on the
            // throwables [`takes_cause`] lists; see [`crate::host::KT_EXC_NEW`]
            // for the three forms the builtin takes.
            _ if self.is_throwable_ctor(name)
                && (args.len() <= 1 || (args.len() == 2 && takes_cause(name))) =>
            {
                let fqn = crate::host::throwable_fqn(name).unwrap();
                let fidx = self.b.add_constant(Value::str(fqn));
                self.b.emit(Op::LoadConst(fidx), line);
                let form = match args {
                    [m, cause] => {
                        let t = self.compile_expr(sc, m)?;
                        self.emit_display(t);
                        self.compile_expr(sc, cause)?;
                        1
                    }
                    // A statically-`String` argument is the message. Anything
                    // else may be a throwable, which makes it the cause, so the
                    // host decides on the value.
                    [a] if self.infer(sc, a).is_str() => {
                        let t = self.compile_expr(sc, a)?;
                        self.emit_display(t);
                        0
                    }
                    [a] => {
                        self.compile_expr(sc, a)?;
                        2
                    }
                    // No message: `Throwable.message` is null.
                    _ => {
                        self.b.emit(Op::LoadUndef, line);
                        0
                    }
                };
                self.b.emit(Op::CallBuiltin(KT_EXC_NEW, form), line);
                Ok(Type::Obj)
            }
            // `kotlin.math` — resolvable only under `import kotlin.math.…`, which
            // is what Kotlin itself requires. `maxOf`/`minOf` live in the
            // auto-imported `kotlin` package and need no import.
            _ if self.resolve_math_fn(name).is_some() => {
                let rt = self.resolve_math_fn(name).unwrap();
                self.compile_math(sc, &rt, args, line)
            }
            // `Set` builders. `setOf`/`linkedSetOf` are `LinkedHashSet`-backed
            // and iterate in insertion order; `hashSetOf`/`HashSet` and
            // `sortedSetOf` do NOT, and the trailing spec argument says which
            // (see `COLL_HASH`).
            "setOf" | "mutableSetOf" | "hashSetOf" | "linkedSetOf" | "sortedSetOf" | "emptySet"
            | "HashSet" | "LinkedHashSet" | "TreeSet" => {
                for a in args {
                    self.compile_erased(sc, a)?;
                }
                self.emit_coll_spec(name, args.len());
                self.b
                    .emit(Op::CallBuiltin(KT_SET_VM, args.len() as u8), line);
                Ok(Type::Obj)
            }
            "mapOf" | "mutableMapOf" | "hashMapOf" | "emptyMap" | "HashMap" | "LinkedHashMap"
            | "linkedMapOf" | "sortedMapOf" | "TreeMap" => {
                // Each argument is a `k to v` Pair — except in the copy form
                // `HashMap(other)`, whose single argument is a whole map.
                for a in args {
                    self.compile_expr(sc, a)?;
                }
                self.emit_coll_spec(name, args.len());
                self.b
                    .emit(Op::CallBuiltin(KT_MAP_VM, args.len() as u8), line);
                Ok(Type::Obj)
            }
            _ => {
                // A constructor call `Class(args)`.
                if let Some(meta) = self.class_meta(name).cloned() {
                    return self.compile_construct(sc, &meta, args, line);
                }
                // A free user function — a top-level one only when no implicit
                // receiver declares the name (see `implicit_receiver_declares`).
                if let Some(sig) = self
                    .local_sigs
                    .get(name)
                    .or_else(|| self.top_level_sig(sc, name))
                    .cloned()
                {
                    return self.compile_user_fun_call(sc, name, sig, args, line);
                }
                // A TOP-LEVEL property holding a first-class function value:
                // `val f = { x: Int -> x + 1 }` at file scope, then `f(3)`.
                // The local-slot arm above already covers the same shape for a
                // `val` inside a function; without this arm a global one was an
                // `unresolved reference`, because every remaining arm looks for a
                // *callable declaration* and a property is not one. Placed AFTER
                // the free-function lookup so a top-level `fun f` still wins —
                // Kotlin keeps functions and properties in separate namespaces
                // and resolves a call against the function first.
                //
                // Gated on the property's type so `val n = 5; n(1)` keeps its
                // compile-time diagnostic instead of becoming a closure call that
                // only fails at run time: a lambda-valued global infers `Obj`
                // (a closure handle) and an annotated `(Int) -> Int` one infers
                // `Unknown`, and neither spelling can be a primitive.
                if let Some(p) = self.globals.get(name).cloned() {
                    if matches!(p.ty, Type::Obj | Type::Unknown) {
                        let g = self.b.add_name(name);
                        self.b.emit(Op::GetVar(g), line);
                        if p.lazy {
                            self.b.emit(Op::CallBuiltin(KT_LAZY_GET, 0), line);
                        }
                        if p.delegate.is_some() {
                            self.emit_delegate_get(p.delegate.clone(), name)?;
                        }
                        if self.lateinit_globals.contains(name) {
                            self.emit_lateinit_check(&format!("\0{name}"), line);
                        }
                        for a in args {
                            self.compile_expr(sc, a)?;
                        }
                        self.b
                            .emit(Op::CallBuiltin(KT_CLOSURE_CALL, args.len() as u8), line);
                        return Ok(Type::Unknown);
                    }
                }
                // An extension on the enclosing receiver, called without a
                // qualifier from inside a method or another extension.
                if sc.slot("this").is_some() {
                    let this = Expr::Var("this".into());
                    if self.resolve_ext(sc, &this, name).is_some() {
                        return self.compile_member(sc, &this, name, args, false, line);
                    }
                }
                // A companion method called without a qualifier from inside the
                // owning class.
                if let Some(comp) = self
                    .cur_class
                    .clone()
                    .and_then(|c| self.companion_of(&c))
                    .filter(|c| self.classes[c].methods.contains_key(name))
                {
                    return self.compile_member(sc, &Expr::Var(comp), name, args, false, line);
                }
                // Implicit `this.f(args)` where `f` is a PROPERTY holding a
                // function value — `class Box(val f: (Int) -> Int) { fun go(x:
                // Int) = f(x) }`. Checked before the method case only in the
                // sense that a class cannot have both; a method of the same
                // name wins below because `methods` is consulted first there.
                if let Some(cls) = self.cur_class.clone() {
                    let is_prop = self
                        .classes
                        .get(&cls)
                        .is_some_and(|m| !m.methods.contains_key(name) && m.prop(name).is_some());
                    if is_prop && sc.slot("this").is_some() {
                        return self.compile_member(
                            sc,
                            &Expr::Var("this".into()),
                            name,
                            args,
                            false,
                            line,
                        );
                    }
                }
                // Implicit `this.method(args)` inside a class method.
                if let Some(cls) = self.cur_class.clone() {
                    if self
                        .classes
                        .get(&cls)
                        .is_some_and(|m| m.methods.contains_key(name))
                    {
                        return self.compile_member(
                            sc,
                            &Expr::Var("this".into()),
                            name,
                            args,
                            false,
                            line,
                        );
                    }
                }
                // Implicit `this.sum()` inside a class implementing `Iterable`:
                // an `Iterable` extension called on the instance itself.
                if let Some(cls) = self.cur_class.clone() {
                    let iterable = self.classes.get(&cls).is_some_and(|m| {
                        m.mro.iter().chain(&m.parents).any(|p| {
                            matches!(p.as_str(), "Iterable" | "MutableIterable" | "Sequence")
                        }) || m
                            .parents
                            .iter()
                            .any(|p| crate::parser::is_collection_iface(p))
                    });
                    if iterable
                        && sc.slot("this").is_some()
                        && !self.local_sigs.contains_key(name)
                        && is_iterable_extension(name)
                    {
                        return self.compile_member(
                            sc,
                            &Expr::Var("this".into()),
                            name,
                            args,
                            false,
                            line,
                        );
                    }
                }
                // Inside an `inner class`, a method (or function-valued
                // property) of an enclosing class.
                if let Some(recv) = self.outer_receiver(sc, |m| {
                    m.methods.contains_key(name)
                        || m.prop(name)
                            .is_some_and(|p| p.class.as_deref() == Some("Function"))
                }) {
                    return self.compile_member(sc, &recv, name, args, false, line);
                }
                // Inside a receiver scope whose receiver is not a user class, an
                // unqualified call is a member of it: `with("x") { uppercase() }`.
                // The `Expr::Var` arm applies the same rule to a bare name.
                if sc.slot("this").is_some() && self.cur_class.is_none() {
                    return self.compile_member(
                        sc,
                        &Expr::Var("this".into()),
                        name,
                        args,
                        false,
                        line,
                    );
                }
                // Unknown name. With a `rust { ... }` block present it may be an
                // FFI export registered at runtime, so lower to a by-name FFI
                // dispatch; the args are pushed deepest-first, then the name.
                // Without any FFI block, it stays a compile-time error.
                if self.has_ffi {
                    for a in args {
                        self.compile_expr(sc, a)?;
                    }
                    let nidx = self.b.add_constant(Value::str(name.to_string()));
                    self.b.emit(Op::LoadConst(nidx), line);
                    self.b
                        .emit(Op::Extended(KT_FFI_CALL, args.len() as u8), line);
                    return Ok(Type::Unknown);
                }
                Err(format!("unresolved reference: {name}"))
            }
        }
    }

    /// Whether the default `d` of the parameter after `earlier` must run in the
    /// callee's frame: it names an earlier parameter, `this`, or a member of
    /// `owner` (the class, or extension receiver, the function belongs to).
    /// A constant — or anything that reads only globals — evaluates identically
    /// at either site, and stays at the call site.
    fn needs_callee_frame(&self, owner: Option<&str>, earlier: &[Param], d: &Expr) -> bool {
        let names = expr_names(d);
        if names.contains("this") || earlier.iter().any(|q| names.contains(&q.name)) {
            return true;
        }
        // An extension on a built-in type (`fun String.f(n: Int = length)`): its
        // members are not a table this compiler holds, so every name the default
        // spells is left for the callee, where `this` resolves them.
        if owner.is_some_and(|o| !self.classes.contains_key(o)) && !names.is_empty() {
            return true;
        }
        owner.and_then(|o| self.classes.get(o)).is_some_and(|m| {
            names
                .iter()
                .any(|n| m.prop(n).is_some() || m.methods.contains_key(n))
        })
    }

    /// The default a callee fills an unset parameter `i` from: its own, or — for
    /// an override, which may not restate one — the nearest ancestor method's.
    /// Only a default that [`Compiler::needs_callee_frame`] is returned, since
    /// the others were already supplied by the caller.
    fn callee_default(&self, owner: Option<&str>, f: &FunDecl, i: usize) -> Option<Expr> {
        let earlier = &f.params[..i];
        if let Some(d) = &f.params[i].default {
            return self
                .needs_callee_frame(owner, earlier, d)
                .then(|| d.clone());
        }
        let meta = self.classes.get(owner?)?;
        meta.mro.iter().skip(1).find_map(|anc| {
            let sig = self.classes.get(anc)?.methods.get(&f.name)?;
            let d = sig.params.get(i)?.default.as_ref()?;
            (sig.arity == f.params.len() && self.needs_callee_frame(Some(anc), earlier, d))
                .then(|| d.clone())
        })
    }

    /// The callee-side half of [`Compiler::expand_args`]: for each parameter
    /// whose default is evaluated in the callee's frame, replace the unset
    /// marker the caller passed with the default, evaluated now — after the
    /// earlier parameters are bound and with `this` in scope.
    fn emit_callee_defaults(
        &mut self,
        sc: &mut Scope,
        params: &[Param],
        defaults: &[Option<Expr>],
        line: u32,
    ) -> Result<(), String> {
        for (p, d) in params.iter().zip(defaults) {
            let (Some(d), Some(slot)) = (d, sc.slot(&p.name)) else {
                continue;
            };
            self.b.emit(Op::GetSlot(slot), line);
            self.b.emit(Op::Extended(KT_LATEINIT, 3), line);
            let set = self.b.emit(Op::JumpIfTrue(0), line);
            let d = recv_lambda(p, d).unwrap_or_else(|| d.clone());
            if p.ty == Type::Float {
                self.compile_expr(sc, &d)?;
            } else {
                self.compile_erased(sc, &d)?;
            }
            self.b.emit(Op::SetSlot(slot), line);
            let end = self.b.current_pos();
            self.b.patch_jump(set, end);
        }
        Ok(())
    }

    /// Rewrite a call's argument list into one expression per declared
    /// parameter, in declaration order — resolving named arguments, filling
    /// omitted ones from their defaults, and packing a `vararg` tail into an
    /// array literal.
    ///
    /// Doing it as an AST rewrite rather than at each emit site means every
    /// caller (free function, method, constructor, extension) gets defaults and
    /// `vararg` from one implementation, and the emit sites keep lowering a
    /// plain positional list.
    ///
    /// A default that names another parameter, `this` or a member of the callee's
    /// class is not evaluated here: it is evaluated in the callee's frame, which
    /// is where Kotlin evaluates every default, so the slot is filled with the
    /// unset marker and the callee's prologue replaces it (see
    /// [`Compiler::needs_callee_frame`], [`Compiler::emit_callee_defaults`]).
    /// `owner` is the class whose members such a default may name.
    /// A lambda literal handed straight to a user `inline fun` is copied into
    /// the caller along with the function, so neither owns a stack-trace
    /// frame: mark each literal argument of a call to `sig` when it is inline.
    fn mark_inlined_lambdas(&mut self, sig: &FnSig, args: &[Expr]) {
        if !sig.inline {
            return;
        }
        for a in args {
            let a = match a {
                Expr::Named { value, .. } => &**value,
                other => other,
            };
            if let Expr::Lambda { body, .. } = a {
                self.lambda_frame
                    .insert(body.as_ptr() as usize, LambdaFrame::Inlined);
            }
        }
    }

    fn expand_args(
        &self,
        callee: &str,
        owner: Option<&str>,
        params: &[Param],
        args: &[Expr],
    ) -> Result<Vec<Expr>, String> {
        // A `vararg` need not be last: the parameters after it are then
        // reachable only by NAME (or as the trailing lambda), which is exactly
        // how the collection below treats them.
        let vararg_at = params.iter().position(|p| p.vararg.is_some());
        let vararg_not_last = vararg_at.is_some_and(|v| v + 1 < params.len());
        // A TRAILING lambda binds the LAST parameter — Kotlin's rule — so
        // `f { … }` against `fun f(n: Int = 1, g: (Int) -> String)` fills `g`,
        // not `n`. The parser does not record whether a lambda sat inside the
        // parentheses, so the signature decides: a final lambda that the
        // positional rule would hand to an earlier parameter, when the last
        // parameter is function-typed, is the trailing one, and is bound by name.
        let mut args: Vec<Expr> = args.to_vec();
        if let (Some(Expr::Lambda { .. }), Some(last)) = (args.last(), params.last()) {
            if ((vararg_at.is_none() && args.len() < params.len()) || vararg_not_last)
                && last.class.as_deref() == Some("Function")
                && !args
                    .iter()
                    .any(|a| matches!(a, Expr::Named { name, .. } if *name == last.name))
            {
                let lambda = args.pop().expect("checked non-empty");
                args.push(Expr::Named {
                    name: last.name.clone(),
                    value: Box::new(lambda),
                });
            }
        }
        // The positional arguments a trailing `vararg` collects: everything from
        // its own position on, up to the first named argument.
        let mut rest: Vec<Expr> = Vec::new();
        let mut head: Vec<Expr> = args;
        if let Some(v) = vararg_at {
            let split = head
                .iter()
                .enumerate()
                .skip(v)
                .find(|(_, a)| matches!(a, Expr::Named { .. }))
                .map_or(head.len(), |(i, _)| i);
            if split > v {
                rest = head.drain(v..split).collect();
            }
        }
        let names = params.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
        let slots = bind_args(callee, &names, &head)?;
        let mut out = Vec::with_capacity(params.len());
        let hoisted = hoist_written_order(&slots, &head, vararg_at.is_some());
        for (i, p) in params.iter().enumerate() {
            let supplied = match hoisted.as_ref().and_then(|h| h.1[i].as_ref()) {
                Some(read) => Some(read),
                None => slots[i],
            };
            match (supplied, p.vararg, &p.default) {
                // A `vararg` given as a single named/positional argument passes
                // that value through — it is already the array (`f(xs = arr)`).
                (Some(a), Some(_), _) if rest.is_empty() => out.push(a.clone()),
                (Some(a), Some(elem), _) => {
                    rest.insert(0, a.clone());
                    out.push(spread_concat(elem, &rest));
                }
                (Some(a), None, _) => out.push(match recv_lambda(p, a) {
                    Some(wrapped) => wrapped,
                    None => self.sam_convert(p, a),
                }),
                (None, Some(elem), _) => out.push(spread_concat(elem, &rest)),
                (None, _, Some(d)) if self.needs_callee_frame(owner, &params[..i], d) => {
                    out.push(Expr::LateinitUnset)
                }
                (None, _, Some(d)) => out.push(recv_lambda(p, d).unwrap_or_else(|| d.clone())),
                (None, None, None) => {
                    return Err(format!("{callee} has no argument for `{}`", p.name))
                }
            }
        }
        if let (Some((binds, _)), Some(first)) = (hoisted, out.first_mut()) {
            let value = std::mem::replace(first, Expr::Null);
            *first = Expr::Seq {
                binds,
                value: Box::new(value),
            };
        }
        Ok(out)
    }

    /// SAM conversion: a lambda or function reference passed where a `fun
    /// interface` is expected becomes an instance of that interface's
    /// conversion class (see `Parser::sam_class`), which is what lets the
    /// callee call its member. Any other argument passes through.
    fn sam_convert(&self, p: &Param, a: &Expr) -> Expr {
        let sam = p.class.as_ref().map(|c| format!("{c}$<sam>"));
        match sam {
            Some(s)
                if self.classes.contains_key(&s)
                    && matches!(a, Expr::Lambda { .. } | Expr::FunRef { .. }) =>
            {
                Expr::Call {
                    name: s,
                    args: vec![a.clone()],
                    line: 0,
                }
            }
            _ => a.clone(),
        }
    }

    /// The extension declared for `name` on the receiver's static type, if the
    /// program has one: its `(mangled sub name, signature)`.
    ///
    /// Resolution is by the receiver's *spelled* type name so `fun Int.f()` and
    /// `fun Long.f()` stay apart. A receiver the frontend cannot type falls back
    /// to a sole program-wide extension of that name — the shape a generic or
    /// container receiver takes — and an ambiguous one is a compile error rather
    /// than an arbitrary pick.
    /// The extension `name` declared on the companion of the type `recv` names
    /// (`fun String.Companion.hello()` for `String.hello()`), when `recv` is a
    /// type name rather than a value in scope.
    fn companion_ext(&self, sc: &Scope, recv: &Expr, name: &str) -> Option<(String, FnSig)> {
        let Expr::Var(t) = recv else { return None };
        if sc.slot(t).is_some() || self.globals.contains_key(t) {
            return None;
        }
        let companion = format!("{t}$Companion");
        let sig = self
            .extensions
            .get(&(companion.clone(), name.to_string()))?;
        Some((ext_sub_name(&companion, name), sig.clone()))
    }

    fn resolve_ext(&self, sc: &Scope, recv: &Expr, name: &str) -> Option<(String, FnSig)> {
        if self.extensions.is_empty() {
            return None;
        }
        let known = self.recv_type_name(sc, recv);
        if let Some(tn) = known.clone() {
            if let Some(sig) = self.extensions.get(&(tn.clone(), name.to_string())) {
                return Some((ext_sub_name(&tn, name), sig.clone()));
            }
            // A user class inherits its supertypes' extensions.
            if let Some(meta) = self.classes.get(&tn) {
                for anc in meta.mro.iter().skip(1) {
                    if let Some(sig) = self.extensions.get(&(anc.clone(), name.to_string())) {
                        return Some((ext_sub_name(anc, name), sig.clone()));
                    }
                }
            }
        }
        // A receiver whose type IS known never falls back to an extension on a
        // different CONCRETE type: inside `operator fun Node.compareTo(o: Node)
        // = v.compareTo(o.v)` the `Int` receiver `v` is not a `Node`, and
        // taking the sole `compareTo` extension for it recursed into the wrong
        // body. Only an extension on a type the frontend cannot name (a type
        // variable, a container) is still a candidate.
        let concrete =
            |r: &str| is_primitive_type_name(r) || r == "String" || self.classes.contains_key(r);
        let mut hits = self
            .extensions
            .iter()
            .filter(|((r, n), _)| n == name && (known.is_none() || !concrete(r)))
            .map(|((r, n), s)| (ext_sub_name(r, n), s.clone()));
        let first = hits.next()?;
        hits.next().is_none().then_some(first)
    }

    /// `recv.$delegate$I` when `recv` is statically an instance of a class
    /// implementing the stdlib collection interface `I` `by` a delegate, and
    /// the class does not itself declare `name`.
    fn collection_delegate(&self, sc: &Scope, recv: &Expr, name: &str) -> Option<Expr> {
        let cls = self.infer_class(sc, recv)?;
        let meta = self.classes.get(&cls)?;
        if name.starts_with("$delegate$")
            || meta.methods.contains_key(name)
            || meta.prop(name).is_some()
        {
            return None;
        }
        let iface = meta
            .parents
            .iter()
            .find(|p| crate::parser::is_collection_iface(p))?;
        let field = crate::parser::delegate_field(iface);
        meta.prop(&field)?;
        Some(Expr::Member {
            recv: Box::new(recv.clone()),
            name: field,
            safe: false,
            line: 0,
        })
    }

    /// The members that act on an `Iterable` user object ITSELF rather than on
    /// its elements — `Any`'s and the scope functions — and so are never
    /// rerouted through [`Compiler::drained_iterable`].
    fn is_iterable_receiver_member(&self, name: &str) -> bool {
        is_scope_fn(name)
            || matches!(
                name,
                "toString" | "equals" | "hashCode" | "iterator" | "javaClass" | "with"
            )
    }

    /// `recv`'s elements as a list, when `recv` is statically an instance of a
    /// user class implementing `Iterable` that declares no member `name`:
    /// `run { val it = recv.iterator(); val l = mutableListOf(); while
    /// (it.hasNext()) l.add(it.next()); l }`. Kotlin's `Iterable` extensions
    /// walk the iterator the same way, once per call.
    fn drained_iterable(&mut self, sc: &Scope, recv: &Expr, name: &str, line: u32) -> Option<Expr> {
        let cls = self.infer_class(sc, recv)?;
        let meta = self.classes.get(&cls)?;
        let iterable = meta
            .mro
            .iter()
            .chain(&meta.parents)
            .any(|p| matches!(p.as_str(), "Iterable" | "MutableIterable" | "Sequence"));
        let sequence = meta
            .mro
            .iter()
            .chain(&meta.parents)
            .any(|p| p == "Sequence");
        if !iterable
            || meta.methods.contains_key(name)
            || meta.prop(name).is_some()
            || !meta.methods.contains_key("iterator")
        {
            return None;
        }
        let id = self.lambdas_seen;
        self.lambdas_seen += 1;
        let (cursor, list) = (format!("$drain_it{id}"), format!("$drain_l{id}"));
        let call = |recv: Expr, name: &str, args: Vec<Expr>| Expr::MethodCall {
            recv: Box::new(recv),
            name: name.to_string(),
            args,
            safe: false,
            line,
        };
        let let_ = |name: &str, init: Expr| {
            Stmt::new(
                line,
                StmtKind::Let {
                    name: name.to_string(),
                    ty: None,
                    class: None,
                    fn_params: Vec::new(),
                    fn_ret: None,
                    fn_recv: None,
                    type_args: Vec::new(),
                    init,
                    mutable: false,
                    lazy: false,
                    delegated: false,
                    written: None,
                    init_written: None,
                },
            )
        };
        // A user `Sequence` stays LAZY — it may be infinite — as a
        // `generateSequence` pulling its iterator: `run { val it =
        // recv.iterator(); generateSequence { if (it.hasNext()) it.next() else
        // null } }`.
        if sequence {
            let pull = Expr::If(IfExpr {
                cond: Box::new(call(Expr::Var(cursor.clone()), "hasNext", Vec::new())),
                then: vec![Stmt::new(
                    line,
                    StmtKind::Expr(call(Expr::Var(cursor.clone()), "next", Vec::new())),
                )],
                els: Some(vec![Stmt::new(line, StmtKind::Expr(Expr::Null))]),
                line,
            });
            let body = vec![
                let_(&cursor, call(recv.clone(), "iterator", Vec::new())),
                Stmt::new(
                    line,
                    StmtKind::Expr(Expr::Call {
                        name: "generateSequence".to_string(),
                        args: vec![Expr::Lambda {
                            params: Vec::new(),
                            body: vec![Stmt::new(line, StmtKind::Expr(pull))],
                            catch_tag: None,
                        }],
                        line,
                    }),
                ),
            ];
            return Some(Expr::Call {
                name: "run".to_string(),
                args: vec![Expr::Lambda {
                    params: Vec::new(),
                    body,
                    catch_tag: None,
                }],
                line,
            });
        }
        let body = vec![
            let_(&cursor, call(recv.clone(), "iterator", Vec::new())),
            let_(
                &list,
                Expr::Call {
                    name: "mutableListOf".to_string(),
                    args: Vec::new(),
                    line,
                },
            ),
            Stmt::new(
                line,
                StmtKind::While {
                    cond: call(Expr::Var(cursor.clone()), "hasNext", Vec::new()),
                    body: vec![Stmt::new(
                        line,
                        StmtKind::Expr(call(
                            Expr::Var(list.clone()),
                            "add",
                            vec![call(Expr::Var(cursor), "next", Vec::new())],
                        )),
                    )],
                    label: None,
                },
            ),
            Stmt::new(line, StmtKind::Expr(Expr::Var(list))),
        ];
        Some(Expr::Call {
            name: "run".to_string(),
            args: vec![Expr::Lambda {
                params: Vec::new(),
                body,
                catch_tag: None,
            }],
            line,
        })
    }

    /// The extensions named `name` on USER classes that a call on an UNTYPED
    /// receiver might mean: `(owner, sub, sig)`.
    /// Empty when the receiver's type is known — static resolution decides
    /// then (see [`Compiler::resolve_ext`]).
    fn class_ext_candidates(
        &self,
        sc: &Scope,
        recv: &Expr,
        name: &str,
        argc: usize,
    ) -> Vec<(String, String, FnSig)> {
        if self.extensions.is_empty() || self.recv_type_name(sc, recv).is_some() {
            return Vec::new();
        }
        let mut cands: Vec<(String, String, FnSig)> = self
            .extensions
            .iter()
            .filter(|((r, n), s)| n == name && self.classes.contains_key(r) && s.accepts(argc))
            .map(|((r, n), s)| (r.clone(), ext_sub_name(r, n), s.clone()))
            .collect();
        // Kotlin picks between extensions by the STATIC type, which is exactly
        // what is missing here. Where one instance could match two candidates
        // (`M.plus` and `N.plus` with `N : M`), the runtime class does not say
        // which the source meant, so the chain declines and the call resolves
        // as before. Otherwise at most one candidate can match any value.
        let overlap = self
            .classes
            .values()
            .any(|m| cands.iter().filter(|(o, _, _)| m.mro.contains(o)).count() > 1);
        if overlap {
            return Vec::new();
        }
        cands.sort_by(|a, b| a.0.cmp(&b.0));
        cands
    }

    /// Lower `recv.name(args)` on an untyped receiver as a runtime test of its
    /// class against each candidate extension's receiver type, in order, with
    /// the ordinary member dispatch when none matches. The receiver runs once.
    #[allow(clippy::too_many_arguments)]
    fn compile_ext_chain(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        safe: bool,
        line: u32,
        cands: Vec<(String, String, FnSig)>,
    ) -> Result<Type, String> {
        let mark = sc.enter();
        let tmp = format!(
            "$extrecv{}",
            HOIST_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        self.compile_expr(sc, recv)?;
        let slot = sc.declare_obj(&tmp, Type::Unknown, false, None);
        self.b.emit(Op::SetSlot(slot), line);
        let mut done = Vec::new();
        for (owner, sub, sig) in &cands {
            let full = self.expand_args(name, sig.owner.as_deref(), &sig.params, args)?;
            self.b.emit(Op::GetSlot(slot), line);
            let nidx = self.b.add_constant(Value::str(self.canon_class(owner)));
            self.b.emit(Op::LoadConst(nidx), line);
            self.b.emit(Op::Extended(KT_IS, 0), line);
            let next = self.b.emit(Op::JumpIfFalse(0), line);
            self.b.emit(Op::GetSlot(slot), line);
            self.compile_call_args(sc, &sig.params, &full)?;
            let idx = self.b.add_name(sub);
            self.b.emit(Op::Call(idx, (full.len() + 1) as u8), line);
            done.push(self.b.emit(Op::Jump(0), line));
            let here = self.b.current_pos();
            self.b.patch_jump(next, here);
        }
        let var = Expr::Var(tmp);
        let saved = self.skip_ext_recv.replace(&var as *const Expr);
        let res = self.compile_member(sc, &var, name, args, safe, line);
        self.skip_ext_recv = saved;
        res?;
        let end = self.b.current_pos();
        for j in done {
            self.b.patch_jump(j, end);
        }
        sc.exit(mark);
        Ok(Type::Unknown)
    }

    /// The declared `(return type, return class)` of the extension a call
    /// `recv.name(…)` resolves to, or `None` when it resolves to something else.
    ///
    /// It applies the same member-first rule as [`Compiler::compile_member`], so
    /// the static type this reports and the code that site emits can never
    /// disagree — which is what keeps integer narrowing and `/` dispatch correct
    /// through an extension's result.
    fn ext_ret(
        &self,
        sc: &Scope,
        recv: &Expr,
        name: &str,
        argc: usize,
    ) -> Option<(Type, Option<String>)> {
        let member_wins = self.infer_class(sc, recv).is_some_and(|c| {
            self.classes
                .get(&c)
                .and_then(|m| m.methods.get(name))
                .is_some_and(|s| s.accepts(argc))
        });
        if member_wins {
            return None;
        }
        // The runtime-checked chain `compile_member` emits for an untyped
        // receiver has no single static result.
        if !self.class_ext_candidates(sc, recv, name, argc).is_empty() {
            return None;
        }
        let (_, sig) = self.resolve_ext(sc, recv, name)?;
        Some((sig.ret, sig.ret_class))
    }

    /// The hoisted singleton name of `cls`'s `companion object`, if it declared
    /// one. `cls` must name a class rather than a value — a local of the same
    /// name shadows the type, exactly as in Kotlin.
    /// The metadata for the class `name` spells, following a nested class's
    /// alternate spellings (`Sd.Circ` / `Circ` → `Sd$Circ`). Every lookup that
    /// starts from a name a PROGRAM wrote goes through here; a lookup that
    /// starts from a name the frontend itself minted (an MRO entry, a parent, a
    /// `ClassMeta::name`) is already canonical and reads `classes` directly.
    /// Whether this program declares any nested class at all. Every
    /// nested-class rewrite is gated on it, so a program without one pays a
    /// single `is_empty` for the whole feature.
    fn nests(&self) -> bool {
        !self.class_alias.is_empty()
    }

    fn class_meta(&self, name: &str) -> Option<&ClassMeta> {
        if let Some(m) = self.classes.get(name) {
            return Some(m);
        }
        // A bare nested name resolves against the ENCLOSING declaration first,
        // which is Kotlin's own rule and the only thing that separates two
        // owners nesting the same simple name: inside `O2`, `D` is `O2$D` even
        // where `O$D` also exists. The walk strips one `$` at a time, so a
        // method of `A$B` sees `A$B`'s nested classes and then `A`'s, and a
        // companion (`A$Companion`) sees `A`'s.
        if let Some(cur) = &self.cur_class {
            let mut owner = cur.as_str();
            loop {
                if let Some(m) = self.classes.get(&nested_class_name(owner, name)) {
                    return Some(m);
                }
                match owner.rfind('$') {
                    Some(cut) => owner = &owner[..cut],
                    None => break,
                }
            }
        }
        self.classes.get(self.class_alias.get(name)?)
    }

    /// The canonical spelling of a written type name — unchanged unless it
    /// names a nested class. Used wherever a type name becomes a RUNTIME
    /// string (`is`, `as`, a `catch` arm), because the registry those match
    /// against is keyed by the hoisted name.
    fn canon_class(&self, name: &str) -> String {
        if self.classes.contains_key(name) {
            return name.to_string();
        }
        match self.class_alias.get(name) {
            Some(canon) => canon.clone(),
            None => name.to_string(),
        }
    }

    /// `outer.name` read as a NESTED class reference — the hoisted name, when
    /// `outer` is a class and `outer$name` is one of the classes declared
    /// inside it. This is what makes `Sd.Circ(2)` a construction and `Sd.Empty`
    /// a singleton read; both spellings arrive as a member access on a bare
    /// name, which is otherwise a companion lookup.
    fn nested_class(&self, outer: &Expr, name: &str) -> Option<&ClassMeta> {
        self.classes
            .get(&nested_class_name(&self.class_qualifier(outer)?, name))
    }

    /// The hoisted name `outer.name(…)` constructs, when the pair reaches a
    /// nested class that CAN be constructed. An `object` is excluded: it is a
    /// singleton read, never a call.
    fn nested_ctor(&self, outer: &Expr, name: &str) -> Option<String> {
        self.nested_class(outer, name)
            .filter(|m| !m.is_object)
            .map(|m| m.name.clone())
    }

    /// `outer.In(args)` — the hoisted name of the `inner class` that call
    /// constructs, when `outer`'s static class (or a supertype of it) declares
    /// one named `name`. The receiver becomes the enclosing instance.
    fn inner_ctor(&self, sc: &Scope, outer: &Expr, name: &str) -> Option<String> {
        let cls = self.infer_class(sc, outer)?;
        self.classes.get(&cls)?.mro.iter().find_map(|owner| {
            self.classes
                .get(&nested_class_name(owner, name))
                .filter(|m| m.outer.as_deref() == Some(owner.as_str()))
                .map(|m| m.name.clone())
        })
    }

    /// The innermost instance in scope accepted by `matches`, as an
    /// expression: `this`, else the enclosing instance an `inner class`
    /// carries, one `this$0` hop per level of nesting. `include_self: false`
    /// starts the search at the enclosing instance, which is what a bare name
    /// the current class does not declare resolves against.
    ///
    /// A primary constructor's property initializers and `init` blocks run
    /// before `this` exists; there the constructor parameters are locals, and
    /// the hidden enclosing instance is the local the walk starts from.
    fn enclosing_instance(
        &self,
        sc: &Scope,
        include_self: bool,
        matches: impl Fn(&ClassMeta) -> bool,
    ) -> Option<Expr> {
        let (mut recv, mut cls, mut is_self) = match &self.cur_class {
            Some(c) if sc.slot("this").is_some() => (Expr::Var("this".into()), c.clone(), true),
            _ if sc.slot(INNER_OUTER_FIELD).is_some() => (
                Expr::Var(INNER_OUTER_FIELD.into()),
                sc.class_of(INNER_OUTER_FIELD)?,
                false,
            ),
            _ => return None,
        };
        loop {
            let meta = self.classes.get(&cls)?;
            if (include_self || !is_self) && matches(meta) {
                return Some(recv);
            }
            cls = meta.outer.clone()?;
            recv = outer_hop(recv);
            is_self = false;
        }
    }

    /// The receiver through which a bare `name` inside an `inner class`
    /// reaches a member of an ENCLOSING class (`has` says which class
    /// declares it). `None` outside an inner class, or when none does.
    fn outer_receiver(&self, sc: &Scope, has: impl Fn(&ClassMeta) -> bool) -> Option<Expr> {
        self.enclosing_instance(sc, false, has)
    }

    /// `this@Label`: the enclosing class whose simple name is `label`.
    fn this_label(&self, sc: &Scope, label: &str) -> Option<Expr> {
        self.enclosing_instance(sc, true, |m| m.name.rsplit('$').next() == Some(label))
    }

    /// The canonical class name an expression denotes when it is read as a TYPE
    /// QUALIFIER rather than a value — `Sd` in `Sd.Circ`, and `A.B` in
    /// `A.B.C`, which arrives as a member access of its own.
    fn class_qualifier(&self, e: &Expr) -> Option<String> {
        match e {
            Expr::Var(n) => self.class_meta(n).map(|m| m.name.clone()),
            Expr::Member { recv, name, .. } => {
                self.nested_class(recv, name).map(|m| m.name.clone())
            }
            _ => None,
        }
    }

    /// Whether an unqualified call `name(…)` finds a candidate on an IMPLICIT
    /// RECEIVER — a method (own or inherited) or function-typed property of the
    /// class being lowered, a method of its companion, a method of an
    /// enclosing class reached from an `inner class`, or an extension on
    /// `this`. Kotlin's resolution tower consults every implicit receiver
    /// before the top-level scope, so any of these hides a top-level `fun` of
    /// the same name: `class A { val s = total(); fun total() = 1 }` calls the
    /// member even beside a top-level `fun total(vararg xs: Int)`. A local
    /// `fun` is closer still, and the caller tests it first.
    fn implicit_receiver_declares(&self, sc: &Scope, name: &str) -> bool {
        if sc.slot("this").is_none() {
            return false;
        }
        let declares = |m: &ClassMeta| {
            m.methods.keys().any(|k| unmangled(k) == name)
                || m.prop(name)
                    .is_some_and(|p| p.class.as_deref() == Some("Function"))
        };
        let cur = self.cur_class.as_ref();
        cur.and_then(|c| self.classes.get(c)).is_some_and(declares)
            || cur
                .and_then(|c| self.companion_of(c))
                .is_some_and(|c| self.classes[&c].methods.contains_key(name))
            || self.outer_receiver(sc, declares).is_some()
            || self
                .resolve_ext(sc, &Expr::Var("this".into()), name)
                .is_some()
    }

    /// The signature of the top-level `fun` an unqualified call to `name` would
    /// reach, or `None` when an implicit receiver hides it.
    fn top_level_sig(&self, sc: &Scope, name: &str) -> Option<&FnSig> {
        if self.implicit_receiver_declares(sc, name) {
            return None;
        }
        self.fun_sig.get(name)
    }

    fn companion_of(&self, cls: &str) -> Option<String> {
        let comp = companion_name(cls);
        (self.classes.contains_key(cls) && self.classes.contains_key(&comp)).then_some(comp)
    }

    /// Dispatch `recv.name(args)` with every `Float` argument boxed. Used for
    /// the members [`float_erasing_member`] names.
    fn compile_member_boxed(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        let boxed: Vec<Expr> = args
            .iter()
            .map(|a| match self.infer(sc, a) {
                t if boxes_width(t) => Expr::Call {
                    name: BOX_WIDTH.to_string(),
                    args: vec![a.clone()],
                    line,
                },
                _ => a.clone(),
            })
            .collect();
        // `equals` sees BOTH operands boxed: `5L.equals(5L)` is `Long.equals(Object)`.
        let boxed_recv;
        let recv = if name == "equals" && boxes_width(self.infer(sc, recv)) {
            boxed_recv = Expr::Call {
                name: BOX_WIDTH.to_string(),
                args: vec![recv.clone()],
                line,
            };
            &boxed_recv
        } else {
            recv
        };
        self.compile_member(sc, recv, name, &boxed, false, line)
    }

    /// Compile a call's arguments, boxing a `Float` whose PARAMETER is not
    /// declared `Float` — `id(1.0f / 3.0f)` for `fun id(x: Any)`. A parameter
    /// that IS declared `Float` keeps the static type on the callee's side and
    /// needs no box, which is what keeps an ordinary numeric call allocation-
    /// free.
    /// Call the user (top-level or local) `fun` `name` whose signature is
    /// `sig`: the arguments bound against its parameters, then any captures a
    /// local `fun` carries.
    fn compile_user_fun_call(
        &mut self,
        sc: &mut Scope,
        name: &str,
        sig: FnSig,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        let full = self.expand_args(
            &format!("function {}", unmangled(name)),
            sig.owner.as_deref(),
            &sig.params,
            args,
        )?;
        self.mark_inlined_lambdas(&sig, &full);
        // A numeric parameter takes only its own type. Checked for a
        // function with one declaration, where nothing else could be meant.
        if !self.overloads.contains_key(unmangled(name)) {
            for (p, a) in sig.params.iter().zip(&full) {
                if p.vararg.is_some() {
                    continue;
                }
                if let Some(actual) = self.num_mismatch(sc, p.ty, a) {
                    return Err(format!(
                        "argument type mismatch: actual type is '{}', but '{}' was expected.",
                        num_label(actual),
                        num_label(p.ty)
                    ));
                }
            }
        }
        self.compile_call_args(sc, &sig.params, &full)?;
        // A local `fun` shadows a top-level one of the same name and
        // lives under its mangled sub. Its captures follow the real
        // arguments as synthesized trailing ones (see [`LocalCap`]),
        // resolved by name HERE so a call from inside another local
        // `fun` — where they are that function's own parameters —
        // passes on the same bindings.
        let sub = self.local_funs.get(name).cloned();
        let caps = self.local_caps.get(name).cloned().unwrap_or_default();
        for c in &caps {
            match cap_slot(sc, c) {
                Some(slot) => self.b.emit(Op::GetSlot(slot), line),
                None => {
                    return Err(format!("unresolved reference: {}", c.name));
                }
            };
        }
        let idx = self.b.add_name(sub.as_deref().unwrap_or(name));
        self.b
            .emit(Op::Call(idx, (sig.arity + caps.len()) as u8), line);
        Ok(self.call_ret(sc, &sig, args))
    }

    /// The user `fun` a call to `name` resolves to AHEAD of a stdlib function
    /// of the same name: one declared in this file (or locally) whose
    /// parameter list accepts the call's arguments by count. Kotlin searches
    /// the file's own package before the default imports, so `fun check(a:
    /// Int)` makes `check(5)` the user's, and a call it cannot accept falls
    /// through to the stdlib as before.
    fn shadowing_user_fun(&self, sc: &Scope, name: &str, args: &[Expr]) -> Option<(String, FnSig)> {
        if self.class_meta(name).is_some() {
            return None;
        }
        if let Some(sig) = self.local_sigs.get(name) {
            let named = args.iter().any(|a| matches!(a, Expr::Named { .. }));
            return (named || call_fits(sig, args)).then(|| (name.to_string(), sig.clone()));
        }
        // A top-level function sits at the OUTERMOST level of the resolution
        // tower: a member or extension of an implicit receiver is found first.
        if self.implicit_receiver_declares(sc, name) {
            return None;
        }
        let Some(sig) = self.fun_sig.get(name) else {
            return self.select_overload(sc, name, args);
        };
        // A named argument the function lacks is ITS diagnostic, not a reason
        // to fall through to a stdlib function of the same name.
        let named = args.iter().any(|a| matches!(a, Expr::Named { .. }));
        (named || call_fits(sig, args)).then(|| (name.to_string(), sig.clone()))
    }

    /// Whether the program declares a top-level (or local) `fun name`, overloaded
    /// or not — what keeps a stdlib arm of the same name from claiming a call.
    fn declares_fun(&self, name: &str) -> bool {
        self.fun_sig.contains_key(name) || self.overloads.contains_key(name)
    }

    /// The overload of `name` a call with `args` runs: `(mangled sub, sig)`.
    ///
    /// The candidates are the ones that can bind the arguments at all. Among
    /// them each argument scores its parameter by how exactly its static type
    /// matches ([`Compiler::arg_fit`]), and the highest total wins — the
    /// most specific candidate, as Kotlin's resolution picks `f(Int)` over
    /// `f(Long)` and `f(Any)` for `f(1)`. A tie goes to the earlier
    /// declaration. A candidate one argument cannot reach is out.
    /// The member of `recv`'s class that a call of the overloaded `name` with
    /// `args` resolves to — its mangled name — by the scoring top-level
    /// overloads use. A receiver of no static class picks among every class's
    /// declarations: the mangled name is the SIGNATURE, so whichever class the
    /// value turns out to be dispatches it. `None` when no candidate accepts
    /// the arguments, or two fit equally well with different signatures.
    fn select_member_overload(
        &self,
        sc: &Scope,
        recv: &Expr,
        name: &str,
        args: &[Expr],
    ) -> Option<String> {
        let own = self
            .infer_class(sc, recv)
            .and_then(|c| self.classes.get(&c));
        let candidates: Vec<(&String, &FnSig)> = match own {
            Some(meta) => meta.methods.iter().collect(),
            None => self
                .classes
                .values()
                .flat_map(|m| m.methods.iter())
                .collect(),
        };
        let mut best: Option<(u32, &String)> = None;
        let mut tied = false;
        for (mangled, sig) in candidates {
            if unmangled(mangled) != name || !call_fits(sig, args) {
                continue;
            }
            let mut score = 0u32;
            let mut ok = true;
            for (i, a) in args.iter().enumerate() {
                let (p, value) = match a {
                    Expr::Named { name: n, value } => {
                        (sig.params.iter().find(|p| &p.name == n), &**value)
                    }
                    _ => (sig.params.get(i).or_else(|| sig.params.last()), a),
                };
                match p.and_then(|p| self.arg_fit(sc, value, p)) {
                    Some(s) => score += s,
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            // Ties go to the first name in a fixed order, so the pick never
            // depends on the method table's iteration order.
            if !ok {
                continue;
            }
            match best {
                Some((b, m)) if score == b && mangled != m => tied = true,
                Some((b, _)) if score <= b => {}
                _ => {
                    best = Some((score, mangled));
                    tied = false;
                }
            }
        }
        best.filter(|_| !tied).map(|(_, m)| m.clone())
    }

    /// `recv.name(args)` where `recv` has no static class but `mangled` is the
    /// user overload the arguments select: `mangled` on an instance of a class
    /// declaring it, the unmangled member on anything else.
    #[allow(clippy::too_many_arguments)]
    fn compile_overload_test(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        name: &str,
        mangled: &str,
        args: &[Expr],
        safe: bool,
        line: u32,
    ) -> Result<Type, String> {
        let tmp = format!("$ovr{}", self.b.current_pos());
        let mut owners: Vec<&String> = self
            .classes
            .iter()
            .filter(|(_, m)| m.own_methods.contains(mangled))
            .map(|(c, _)| c)
            .collect();
        owners.sort();
        let is = |c: &String| Expr::Is {
            value: Box::new(Expr::Var(tmp.clone())),
            ty: c.clone(),
            negated: false,
            nullable: false,
        };
        let Some(cond) = owners.iter().map(|c| is(c)).reduce(|a, b| Expr::Binary {
            op: BinOp::Or,
            l: Box::new(a),
            r: Box::new(b),
        }) else {
            return Err(format!("no class declares `{name}` (line {line})"));
        };
        let call = |n: &str| Expr::MethodCall {
            recv: Box::new(Expr::Var(tmp.clone())),
            name: n.to_string(),
            args: args.to_vec(),
            safe,
            line,
        };
        let mark = sc.enter();
        let rt = self.compile_expr(sc, recv)?;
        let class = self.infer_class(sc, recv);
        let slot = sc.declare_obj(&tmp, rt, false, class);
        self.b.emit(Op::SetSlot(slot), line);
        self.compile_expr(sc, &cond)?;
        let to_else = self.b.emit(Op::JumpIfFalse(0), line);
        self.compile_expr(sc, &call(mangled))?;
        let to_end = self.b.emit(Op::Jump(0), line);
        let at_else = self.b.current_pos();
        self.b.patch_jump(to_else, at_else);
        self.skip_overload = true;
        let r = self.compile_expr(sc, &call(name));
        self.skip_overload = false;
        r?;
        let end = self.b.current_pos();
        self.b.patch_jump(to_end, end);
        sc.exit(mark);
        Ok(Type::Unknown)
    }

    fn select_overload(&self, sc: &Scope, name: &str, args: &[Expr]) -> Option<(String, FnSig)> {
        let set = self.overloads.get(name)?;
        let mut best: Option<(u32, &String, &FnSig)> = None;
        for mangled in set {
            let Some(sig) = self.fun_sig.get(mangled) else {
                continue;
            };
            if !call_fits(sig, args) {
                continue;
            }
            let mut score = 0u32;
            let mut ok = true;
            for (i, a) in args.iter().enumerate() {
                let (p, value) = match a {
                    Expr::Named { name: n, value } => {
                        (sig.params.iter().find(|p| &p.name == n), &**value)
                    }
                    _ => (sig.params.get(i).or_else(|| sig.params.last()), a),
                };
                match p.and_then(|p| self.arg_fit(sc, value, p)) {
                    Some(s) => score += s,
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && !best.is_some_and(|(b, _, _)| score <= b) {
                best = Some((score, mangled, sig));
            }
        }
        best.map(|(_, m, s)| (m.clone(), s.clone()))
    }

    /// How well argument `a` fits parameter `p`: `3` for the parameter's own
    /// type, `2` for one it accepts by subtyping or by an integer literal
    /// taking a `Long`'s width, `1` where the static type does not say, and
    /// `None` where the argument cannot be passed at all.
    fn arg_fit(&self, sc: &Scope, a: &Expr, p: &Param) -> Option<u32> {
        if p.vararg.is_some() {
            return Some(1);
        }
        let at = self.infer(sc, a);
        let ac = match a {
            Expr::Var(n) => sc.declared_of(n).or_else(|| self.infer_class(sc, a)),
            _ => self.infer_class(sc, a),
        };
        let int_literal = matches!(a, Expr::Int(_))
            || matches!(a, Expr::Unary { op: UnOp::Neg, expr } if matches!(**expr, Expr::Int(_)));
        let primitive = |t: Type| {
            matches!(
                t,
                Type::Int
                    | Type::Byte
                    | Type::Short
                    | Type::Long
                    | Type::Float
                    | Type::Double
                    | Type::Boolean
                    | Type::Char
                    | Type::String
                    | Type::NullableString
            )
        };
        match p.ty {
            Type::Int
            | Type::Byte
            | Type::Short
            | Type::Long
            | Type::Float
            | Type::Double
            | Type::Boolean
            | Type::Char
            | Type::String => {
                if at == p.ty {
                    Some(3)
                } else if int_literal_conv(p.ty).is_some() && at == Type::Int && int_literal {
                    Some(2)
                } else if matches!(a, Expr::Null) {
                    // Only a `T?` parameter takes `null`, and nullability is not
                    // carried here, so this one ranks below any `Any?`.
                    Some(0)
                } else if at == Type::Unknown || (at == Type::Obj && ac.is_none()) {
                    Some(1)
                } else {
                    None
                }
            }
            Type::NullableString => match at {
                Type::String | Type::NullableString => Some(3),
                _ if matches!(a, Expr::Null) => Some(3),
                Type::Unknown => Some(1),
                _ => None,
            },
            _ => match p.class.as_deref() {
                // `Any` takes every argument and prefers none.
                None | Some("Any") => Some(1),
                // `null` reaches a class parameter only if it was written `C?`,
                // which is not carried — so below `Any?`, as for a primitive.
                Some(_) if matches!(a, Expr::Null) => Some(0),
                Some(c) => {
                    if ac.as_deref() == Some(c) {
                        Some(3)
                    } else if primitive(at) {
                        None
                    } else if let Some(ac) = ac.as_deref() {
                        let sub = self
                            .classes
                            .get(ac)
                            .is_some_and(|m| m.mro.iter().any(|x| x == c));
                        if sub {
                            Some(2)
                        } else if self.classes.contains_key(ac) || self.classes.contains_key(c) {
                            None
                        } else {
                            builtin_fit(ac, c)
                        }
                    } else {
                        Some(1)
                    }
                }
            },
        }
    }

    fn compile_call_args(
        &mut self,
        sc: &mut Scope,
        params: &[Param],
        full: &[Expr],
    ) -> Result<(), String> {
        for (i, a) in full.iter().enumerate() {
            // `f(5u)` into a `UByte` parameter: the literal takes its type.
            let typed;
            let a = match (a, params.get(i).and_then(|p| p.class.as_deref())) {
                (
                    Expr::Call { name, args, line },
                    Some(k @ ("UByte" | "UShort" | "UInt" | "ULong")),
                ) if name == UNSIGNED_LIT => {
                    typed = Expr::Call {
                        name: name.clone(),
                        args: vec![
                            args[0].clone(),
                            Expr::Str(vec![StrExpr::Text(k.to_string())]),
                        ],
                        line: *line,
                    };
                    &typed
                }
                _ => a,
            };
            // A lambda or callable reference bound to a function-typed
            // parameter takes that type's parameters as its expected ones, as
            // an annotated `val f: (String) -> P = ::P` does.
            let hinted = matches!(a, Expr::Lambda { .. } | Expr::FunRef { .. })
                .then(|| {
                    params
                        .get(i)
                        .and_then(|p| p.written.as_ref())
                        .and_then(written_fn_params)
                })
                .flatten();
            let had_hint = hinted.is_some();
            if let Some(h) = hinted {
                self.lambda_hint = Some(h.into_iter().map(|t| (t, Type::Unknown)).collect());
            }
            let res = match params.get(i).map(|p| p.ty) {
                Some(Type::Float) => self.compile_expr(sc, a),
                _ => self.compile_erased(sc, a),
            };
            if had_hint {
                self.lambda_hint = None;
            }
            res?;
        }
        Ok(())
    }

    /// Compile `e` for a position that ERASES its static type — a collection
    /// element, a `Pair` half, a `Map` value, an argument bound to a parameter
    /// the frontend cannot type — boxing a `Float` so its 32-bit width travels
    /// with the value.
    ///
    /// Two types need a box and no others: `Float`, which shares `Value::Float`
    /// with `Double`, and `Long`, which shares `Value::Int` with `Int`. Every
    /// other static type either has a runtime representation of its own
    /// (`String`, `Char`, `Boolean`) or IS the representation the erased
    /// position would have read anyway. See [`crate::host::KT_BOX_F32`] and
    /// [`crate::host::KT_BOX_I64`].
    ///
    /// Nothing on the native path passes through here, which is what makes the
    /// `Long` box affordable: `listOf(1, 2, 3)` holds `Int`s and boxes nothing,
    /// and every `Op::Add` still sees a `Value::Int`.
    /// Retag the array on the stack as the unsigned array class `class`
    /// (`kotlin.UIntArray`), which decides its printed form and `javaClass`.
    fn retag_array(&mut self, class: &str, line: u32) -> Result<Type, String> {
        let c = self.b.add_constant(Value::str(class));
        self.b.emit(Op::LoadConst(c), line);
        let n = self.b.add_constant(Value::str("#unsignedArray"));
        self.b.emit(Op::LoadConst(n), line);
        self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 1), line);
        Ok(Type::Obj)
    }

    /// `args` with every `Int`-typed one converted to `want` when `want` is an
    /// integral width an integer literal takes (`Long`, `Short`, `Byte`) — the
    /// arguments passed where an element of that width is expected. Kotlin
    /// accepts only an integer LITERAL there (an `Int` expression is a type
    /// error), and types it by the element; the conversion is what makes the
    /// stored element one.
    fn retype_ints(&self, sc: &Scope, args: &[Expr], want: Type) -> Vec<Expr> {
        args.iter()
            .map(|a| match int_literal_conv(want) {
                Some(conv) if self.infer(sc, a) == Type::Int => Expr::MethodCall {
                    recv: Box::new(a.clone()),
                    name: conv.to_string(),
                    args: Vec::new(),
                    safe: false,
                    line: 0,
                },
                _ => a.clone(),
            })
            .collect()
    }

    /// `xs.add(1)` on a receiver whose elements are `Long`, or `m.put(1, 2)`
    /// on a `Map<Long, Long>`: the arguments with each one that takes a `Long`
    /// element, key or value widened (see [`Compiler::retype_ints`]), or
    /// `None` when nothing changes. Of a list member only the LAST argument is
    /// an element — the first of `add(i, x)` and `set(i, x)` is an `Int` index.
    fn long_element_args(
        &self,
        sc: &Scope,
        recv: &Expr,
        name: &str,
        args: &[Expr],
    ) -> Option<Vec<Expr>> {
        let (key, value) = self.map_kv(sc, recv);
        let wanted: Vec<Type> = if key != Type::Unknown || value != Type::Unknown {
            match name {
                "put" | "putIfAbsent" | "getOrDefault" | "replace" => vec![key, value],
                "containsKey" | "get" | "remove" | "getValue" | "getOrPut" | "getOrElse" => {
                    vec![key]
                }
                "containsValue" => vec![value],
                _ => return None,
            }
        } else if element_param_member(name) && !args.is_empty() {
            let mut w = vec![Type::Unknown; args.len() - 1];
            w.push(self.infer_elem(sc, recv));
            w
        } else {
            return None;
        };
        let want = |i: usize| wanted.get(i).copied().unwrap_or(Type::Unknown);
        let widen = |i: usize, a: &Expr| {
            int_literal_conv(want(i)).is_some() && self.infer(sc, a) == Type::Int
        };
        if !args.iter().enumerate().any(|(i, a)| widen(i, a)) {
            return None;
        }
        Some(
            args.iter()
                .enumerate()
                .map(|(i, a)| self.as_long_if(sc, a, want(i)))
                .collect(),
        )
    }

    /// The static key and value types of a `Map` receiver, from its written
    /// or inferred type arguments; `Unknown` for each one not known, and for
    /// a receiver that is not a map.
    fn map_kv(&self, sc: &Scope, recv: &Expr) -> (Type, Type) {
        let g = self.gen_ty(sc, recv);
        match g.args.as_slice() {
            [k, v] if g.class.as_deref().is_some_and(is_map_class) => (k.ty, v.ty),
            _ => (Type::Unknown, Type::Unknown),
        }
    }

    /// `e` as a `Long` (`Short`, `Byte`) when it is an `Int` passed where
    /// `want` is that width.
    fn as_long_if(&self, sc: &Scope, e: &Expr, want: Type) -> Expr {
        self.retype_ints(sc, std::slice::from_ref(e), want)
            .remove(0)
    }

    /// The numeric type `e` certainly has, where the frontend can tell for
    /// sure: a literal, a numeric local, an arithmetic of such operands (at
    /// their promoted width), or a numeric conversion. `None` everywhere else,
    /// which is what keeps the declaration checks from guessing.
    fn certain_num(&self, sc: &Scope, e: &Expr) -> Option<Type> {
        let t = match e {
            Expr::Int(n) => {
                if i32::try_from(*n).is_ok() {
                    Type::Int
                } else {
                    Type::Long
                }
            }
            Expr::Long(_) => Type::Long,
            Expr::Float(_) => Type::Double,
            Expr::Float32(_) => Type::Float,
            Expr::Var(n) if sc.slot(n).is_some() => sc.ty(n),
            Expr::Unary {
                op: UnOp::Neg,
                expr,
            } => self.certain_num(sc, expr)?.promoted(),
            Expr::Binary { op, l, r } if arith_op(*op) => {
                promote_num(self.certain_num(sc, l)?, self.certain_num(sc, r)?)
            }
            Expr::MethodCall {
                recv,
                name,
                args,
                safe: false,
                ..
            } if args.is_empty() && self.certain_num(sc, recv).is_some() => match name.as_str() {
                "toByte" => Type::Byte,
                "toShort" => Type::Short,
                "toInt" => Type::Int,
                "toLong" => Type::Long,
                "toFloat" => Type::Float,
                "toDouble" => Type::Double,
                _ => return None,
            },
            _ => return None,
        };
        is_num_type(t).then_some(t)
    }

    /// The type `e` has when it cannot initialize (or be assigned to) a
    /// numeric binding of type `want`, else `None`. An integer literal adopts
    /// any integral `want` it fits; a floating literal only its own width.
    fn num_mismatch(&self, sc: &Scope, want: Type, e: &Expr) -> Option<Type> {
        if !is_num_type(want) {
            return None;
        }
        if let Some(n) = int_literal_of(e) {
            let fits = match want {
                Type::Byte => i8::try_from(n).is_ok(),
                Type::Short => i16::try_from(n).is_ok(),
                Type::Int => i32::try_from(n).is_ok(),
                Type::Long => true,
                _ => false,
            };
            let own = if i32::try_from(n).is_ok() {
                Type::Int
            } else {
                Type::Long
            };
            return (!fits).then_some(own);
        }
        let actual = self.certain_num(sc, e)?;
        (actual != want).then_some(actual)
    }

    fn compile_erased(&mut self, sc: &mut Scope, e: &Expr) -> Result<Type, String> {
        let t = self.compile_expr(sc, e)?;
        // A member the lowering answers untyped (a range's `first()`, a
        // `List<Long>` element) may still be one `infer` knows is a `Long`,
        // and the box is what `is Long` and `equals` read.
        let t = match t {
            Type::Unknown => match self.infer(sc, e) {
                t @ (Type::Long | Type::Byte | Type::Short) => t,
                _ => Type::Unknown,
            },
            other => other,
        };
        self.emit_width_box(t);
        Ok(t)
    }

    /// Box the value on the stack when its static type `t` is one whose width
    /// the runtime value cannot carry (see [`boxes_width`]); otherwise nothing.
    fn emit_width_box(&mut self, t: Type) {
        let op = match t {
            Type::Float => Op::Extended(KT_BOX_F32, 0),
            Type::Long => Op::Extended(KT_BOX_I64, 0),
            Type::Byte => Op::Extended(KT_BOX_NARROW, 8),
            Type::Short => Op::Extended(KT_BOX_NARROW, 16),
            _ => return,
        };
        self.b.emit(op, 0);
    }

    /// The empty value `x.orEmpty()` falls back to for a receiver of `recv`'s
    /// declared type, or `None` when the frontend cannot name that type — in
    /// which case the call is left unresolved rather than answered with a guess
    /// that could be the wrong KIND of empty.
    fn empty_of_type(&self, sc: &Scope, recv: &Expr) -> Option<Expr> {
        if self.infer(sc, recv).is_str() {
            return Some(Expr::Str(Vec::new()));
        }
        let builder = match self.infer_class(sc, recv).as_deref()? {
            "Map" | "MutableMap" | "HashMap" | "LinkedHashMap" | "TreeMap" => "mapOf",
            "Set" | "MutableSet" | "HashSet" | "LinkedHashSet" | "TreeSet" => "setOf",
            "List" | "MutableList" | "ArrayList" | "Collection" | "Iterable" => "listOf",
            _ => return None,
        };
        Some(Expr::Call {
            name: builder.to_string(),
            args: Vec::new(),
            line: 0,
        })
    }

    /// The receiver's spelled type name for extension lookup, or `None` when the
    /// frontend cannot name it.
    fn recv_type_name(&self, sc: &Scope, recv: &Expr) -> Option<String> {
        if let Some(cls) = self.infer_class(sc, recv) {
            return Some(cls);
        }
        match self.infer(sc, recv) {
            Type::Int => Some("Int".into()),
            Type::Long => Some("Long".into()),
            Type::Byte => Some("Byte".into()),
            Type::Short => Some("Short".into()),
            Type::Float => Some("Float".into()),
            Type::Double => Some("Double".into()),
            Type::Boolean => Some("Boolean".into()),
            Type::Char => Some("Char".into()),
            Type::String | Type::NullableString => Some("String".into()),
            _ => None,
        }
    }

    /// Whether `name` is a built-in throwable constructor (`RuntimeException`,
    /// `IllegalStateException`, …). A user `class`/`fun` of the same name
    /// shadows it, exactly as a user declaration shadows the imported JDK type.
    fn is_throwable_ctor(&self, name: &str) -> bool {
        crate::host::throwable_fqn(name).is_some()
            && !self.classes.contains_key(name)
            && !self.declares_fun(name)
    }

    /// Whether an ALIASED import has taken the ORIGINAL spelling of `name` out
    /// of scope, `name` being the RUNTIME name rather than a written one.
    ///
    /// An aliased import MOVES a name rather than adding one, and it wins over
    /// a star import of the same package. So a file holding both
    /// `import kotlin.math.*` and `import kotlin.math.abs as A` can call `A`
    /// and cannot call `abs` — the reference toolchain answers `unresolved
    /// reference 'abs'` — while `max`, which no alias renamed, still resolves
    /// through the star.
    ///
    /// Measured on all three kinds the star opens, since the rule is a property
    /// of imports and not of what is imported: `abs` (function), `PI`
    /// (constant) and `roundToInt` (extension) each become unresolved under
    /// their own alias, and each stays resolvable when the alias names a
    /// different member.
    ///
    /// Only the star branch of each resolver consults this. An explicit
    /// `import kotlin.math.abs` alongside `import kotlin.math.abs as A` puts
    /// the original spelling back in scope on its own account, and that import
    /// is matched by name before this is ever asked.
    fn math_alias_hides(&self, name: &str) -> bool {
        self.math_scope
            .iter()
            .any(|(visible, rt)| rt == name && visible != name)
    }

    /// Resolve a bare name to the math function it dispatches to, honouring the
    /// import rules: an auto-imported `kotlin` name always resolves, a star
    /// import opens every `kotlin.math` function, and a single-name import opens
    /// exactly the name (or alias) it declared.
    fn resolve_math_fn(&self, name: &str) -> Option<String> {
        if let Some(rt) = auto_math_fn(name) {
            return Some(rt.to_string());
        }
        if self.math_star && is_math_fn(name) && !self.math_alias_hides(name) {
            return Some(name.to_string());
        }
        self.math_scope
            .get(name)
            .filter(|rt| is_math_fn(rt))
            .cloned()
    }

    /// The `kotlin.math` EXTENSION member the WRITTEN name resolves to, or
    /// `None` when no import puts one in scope under that spelling.
    ///
    /// A star import opens every extension under its own name; a single-name
    /// import opens the one it named, under its ALIAS when it has one. The
    /// answer is the RUNTIME name rather than a yes/no because an aliased
    /// import moves the spelling instead of adding one — after
    /// `import kotlin.math.roundToInt as rti`, `3.7.rti()` is the call the
    /// reference toolchain accepts and `3.7.roundToInt()` is the one it
    /// rejects, so the caller has to rewrite `rti` to `roundToInt` and to
    /// reject the original spelling in the same step.
    fn math_ext_target(&self, name: &str) -> Option<String> {
        if let Some(rt) = self.math_scope.get(name).filter(|rt| is_math_ext(rt)) {
            return Some(rt.clone());
        }
        (self.math_star && is_math_ext(name) && !self.math_alias_hides(name))
            .then(|| name.to_string())
    }

    /// As [`Compiler::resolve_math_fn`], for the `kotlin.math` constants.
    fn resolve_math_const(&self, name: &str) -> Option<String> {
        if self.math_star && is_math_const(name) && !self.math_alias_hides(name) {
            return Some(name.to_string());
        }
        self.math_scope
            .get(name)
            .filter(|rt| is_math_const(rt))
            .cloned()
    }

    /// Whether `recv` is the `java.lang.Math` class reference rather than a
    /// value. A local binding or a user class named `Math` shadows it, so the
    /// name is only treated as the JVM class when nothing else claims it.
    fn is_java_math(&self, sc: &Scope, recv: &Expr) -> bool {
        matches!(
            self.qualifier(sc, recv).as_deref(),
            Some("Math") | Some("java.lang.Math")
        )
    }

    /// The dotted PATH a receiver expression spells, when it is nothing but a
    /// chain of plain names none of which is bound to anything —
    /// `kotlin.math`, `java.lang.Math`, `String`. `None` for any receiver that
    /// is a value.
    ///
    /// A fully-qualified reference reaches the compiler as ordinary member
    /// access (`kotlin.math.floor(x)` is `Member(Member(Var("kotlin"),
    /// "math"), "floor")` applied to an argument), so recognizing one means
    /// flattening the chain back to the name it spelled. The shadowing check is
    /// what keeps `val kotlin = 1; kotlin.math` from being a package: a local
    /// binding or a user class of that name wins, as it does for `Math`.
    fn qualifier(&self, sc: &Scope, recv: &Expr) -> Option<String> {
        match recv {
            Expr::Var(n) => (sc.slot(n).is_none()
                && !self.classes.contains_key(n)
                && self.companion_of(n).is_none())
            .then(|| n.clone()),
            Expr::Member {
                recv,
                name,
                safe: false,
                ..
            } => Some(format!("{}.{name}", self.qualifier(sc, recv)?)),
            _ => None,
        }
    }

    /// Whether a local binding of this name is in scope, which shadows a type
    /// of the same spelling.
    fn declares_local(&self, sc: &Scope, name: &str) -> bool {
        sc.slot(name).is_some()
    }

    /// Whether `name` names a built-in type (rather than a value) in this
    /// program — the receiver position of a companion constant. A local binding
    /// or a user class of the same name shadows it, exactly as with `Math`.
    fn is_type_ref(&self, sc: &Scope, name: &str) -> bool {
        sc.slot(name).is_none() && !self.classes.contains_key(name)
    }

    /// `pair.copy(second = 2)` — see the call site in `compile_member`. Each
    /// component takes the positional argument at its index, else the named
    /// one, else the receiver's own value; an unknown name is the reference
    /// compiler's `no parameter with name` error.
    fn compile_tuple_copy(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        fields: &[&str],
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        let mut bound: Vec<Option<Expr>> = vec![None; fields.len()];
        let mut next = 0;
        for a in args {
            let (at, value) = match a {
                Expr::Named { name, value } => match fields.iter().position(|f| f == name) {
                    Some(i) => (i, (**value).clone()),
                    None => return Err(format!("no parameter with name '{name}' found")),
                },
                other => {
                    next += 1;
                    (next - 1, other.clone())
                }
            };
            if at >= fields.len() {
                return Err(format!("copy: too many arguments (line {line})"));
            }
            bound[at] = Some(value);
        }
        let mark = sc.enter();
        self.compile_expr(sc, recv)?;
        let hidden = "$copy";
        let slot = sc.declare(hidden, Type::Obj, false);
        self.b.emit(Op::SetSlot(slot), line);
        let ctor_args = bound
            .into_iter()
            .zip(fields)
            .map(|(b, f)| {
                b.unwrap_or_else(|| Expr::Member {
                    recv: Box::new(Expr::Var(hidden.to_string())),
                    name: f.to_string(),
                    safe: false,
                    line,
                })
            })
            .collect();
        let ctor = Expr::Call {
            name: if fields.len() == 2 { "Pair" } else { "Triple" }.to_string(),
            args: ctor_args,
            line,
        };
        let t = self.compile_expr(sc, &ctor);
        sc.exit(mark);
        t
    }

    /// `res.use(block)` — `kotlin.io.use`: the block's result, with `close()`
    /// run after it whether it returned or threw. A throw from the block
    /// propagates past a throwing `close()` (the stdlib records that one as a
    /// suppressed exception, which nothing here can observe), and a `null`
    /// receiver is not closed.
    fn compile_use(
        &mut self,
        sc: &mut Scope,
        recv: &Expr,
        cls: &str,
        block: &Expr,
        line: u32,
    ) -> Result<Type, String> {
        let mark = sc.enter();
        self.compile_expr(sc, recv)?;
        let rslot = sc.declare_obj("$useRecv", Type::Obj, false, Some(cls.to_string()));
        self.b.emit(Op::SetSlot(rslot), line);
        self.compile_expr(sc, block)?;
        let bslot = sc.declare("$useBlock", Type::Unknown, false);
        self.b.emit(Op::SetSlot(bslot), line);
        let lowered = crate::parser::parse_synthetic_expr(
            "run { val `$useResult` = try { `$useBlock`(`$useRecv`) } \
             catch (`$useCause`: Throwable) { \
             try { `$useRecv`?.close() } catch (`$useClose`: Throwable) {}; throw `$useCause` }; \
             `$useRecv`?.close(); `$useResult` }",
        )?;
        let t = self.compile_expr(sc, &lowered);
        sc.exit(mark);
        t.map(|_| Type::Unknown)
    }

    /// `java.util.Random(seed)` / `java.util.Random()` — see
    /// `host::jrandom_method`. The seed (or `null` for an unseeded one) is the
    /// receiver of the host's constructor member.
    fn compile_jrandom(
        &mut self,
        sc: &mut Scope,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        match args.first() {
            Some(seed) => {
                self.compile_expr(sc, seed)?;
            }
            None => {
                self.b.emit(Op::LoadUndef, line);
            }
        }
        let nidx = self.b.add_constant(Value::str("#jrandomNew"));
        self.b.emit(Op::LoadConst(nidx), line);
        self.b.emit(Op::CallBuiltin(KT_METHOD_VM, 0), line);
        Ok(Type::Obj)
    }

    /// `java.util.PriorityQueue(…)`: an empty list tagged as the queue (see
    /// `host::ListImpl::PriorityQueue`), then the constructor arguments —
    /// capacity, comparator, source collection, sorted out by the host — and
    /// the heapify that needs the VM.
    fn compile_priority_queue(
        &mut self,
        sc: &mut Scope,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        self.b.emit(Op::Extended(KT_LIST, 0), line);
        let tidx = self.b.add_constant(Value::str("pq"));
        self.b.emit(Op::LoadConst(tidx), line);
        self.b.emit(Op::Extended(KT_LIST_TAG, 0), line);
        for a in args {
            // A two-parameter lambda is the comparator.
            if matches!(a, Expr::Lambda { .. }) {
                self.lambda_hint = Some(vec![(Type::Unknown, Type::Unknown); 2]);
            }
            self.compile_expr(sc, a)?;
            self.lambda_hint = None;
        }
        let nidx = self.b.add_constant(Value::str("#pqInit"));
        self.b.emit(Op::LoadConst(nidx), line);
        self.b
            .emit(Op::CallBuiltin(KT_METHOD_VM, args.len() as u8), line);
        Ok(Type::Obj)
    }

    /// The statements `for (var in iter) body` stands for when `iter`'s static
    /// class is a user class taking part in the iterator protocol: one that
    /// declares `operator fun iterator()`, or one that IS an iterator (it
    /// implements `Iterator`, whose `iterator()` extension answers the
    /// receiver). `None` for every other iterable, which `compile_for_in`
    /// lowers.
    #[allow(clippy::too_many_arguments)]
    fn user_iterator_loop(
        &mut self,
        sc: &Scope,
        var: &str,
        parts: &[String],
        iter: &Expr,
        body: &[Stmt],
        label: &Option<String>,
        line: u32,
    ) -> Option<Vec<Stmt>> {
        let cls = self.infer_class(sc, iter)?;
        let meta = self.classes.get(&cls)?;
        let has_iterator = meta.methods.get("iterator").is_some_and(|s| s.arity == 0);
        let is_iterator = meta.methods.contains_key("hasNext") && meta.methods.contains_key("next");
        if !has_iterator && !is_iterator {
            return None;
        }
        let id = self.lambdas_seen;
        self.lambdas_seen += 1;
        let cursor = format!("$iter{id}");
        let call = |recv: Expr, name: &str| Expr::MethodCall {
            recv: Box::new(recv),
            name: name.to_string(),
            args: Vec::new(),
            safe: false,
            line,
        };
        let init = if has_iterator {
            call(iter.clone(), "iterator")
        } else {
            iter.clone()
        };
        let next = call(Expr::Var(cursor.clone()), "next");
        let mut loop_body = vec![if parts.is_empty() {
            Stmt::new(
                line,
                StmtKind::Let {
                    name: var.to_string(),
                    ty: None,
                    class: None,
                    fn_params: Vec::new(),
                    fn_ret: None,
                    fn_recv: None,
                    type_args: Vec::new(),
                    init: next,
                    mutable: false,
                    lazy: false,
                    delegated: false,
                    written: None,
                    init_written: None,
                },
            )
        } else {
            Stmt::new(
                line,
                StmtKind::Destructure {
                    names: parts.to_vec(),
                    init: next,
                },
            )
        }];
        loop_body.extend(body.iter().cloned());
        Some(vec![
            Stmt::new(
                line,
                StmtKind::Let {
                    name: cursor.clone(),
                    ty: None,
                    class: None,
                    fn_params: Vec::new(),
                    fn_ret: None,
                    fn_recv: None,
                    type_args: Vec::new(),
                    init,
                    mutable: false,
                    lazy: false,
                    delegated: false,
                    written: None,
                    init_written: None,
                },
            ),
            Stmt::new(
                line,
                StmtKind::While {
                    cond: call(Expr::Var(cursor), "hasNext"),
                    body: loop_body,
                    label: label.clone(),
                },
            ),
        ])
    }

    /// A parameterless lambda literal that initializes a property with no
    /// written type is a `() -> R`: with no expected function type there is no
    /// `it` (see [`Compiler::zero_arity_body`]).
    fn mark_value_lambda(&mut self, p: &BodyProp) {
        if let Expr::Lambda { params, body, .. } = &p.init {
            if params.is_empty()
                && !p.lazy
                && !p.delegate
                && p.ty == Type::Unknown
                && p.class.is_none()
            {
                self.zero_arity_body = Some(body.as_ptr());
            }
        }
    }

    /// Mark `args`' trailing lambda literal, when it has no parameters, as one
    /// passed where a `() -> R` is expected (see [`Compiler::zero_arity_body`]).
    fn mark_zero_arity_lambda(&mut self, args: &[Expr]) {
        if let Some(Expr::Lambda { params, body, .. }) = args.last() {
            if params.is_empty() {
                self.zero_arity_body = Some(body.as_ptr());
            }
        }
    }

    /// Push a folded [`primitive_const`] value. A `Char` is a tagged handle
    /// rather than a number, so it rides in the constant pool exactly as a
    /// `'x'` literal does.
    fn emit_const_value(&mut self, v: Value, line: u32) {
        match v {
            Value::Int(n) => self.b.emit(Op::LoadInt(n), line),
            Value::Float(f) => self.b.emit(Op::LoadFloat(f), line),
            other => {
                let idx = self.b.add_constant(other);
                self.b.emit(Op::LoadConst(idx), line)
            }
        };
    }

    /// `Math.PI` / `kotlin.math.PI` — a literal `Double` constant, so it folds at
    /// compile time rather than paying a host dispatch.
    fn compile_math_const(&mut self, name: &str, line: u32) -> Result<Type, String> {
        let v = if name == "PI" {
            std::f64::consts::PI
        } else {
            std::f64::consts::E
        };
        self.b.emit(Op::LoadFloat(v), line);
        Ok(Type::Double)
    }

    /// Lower a math call to the `KT_MATH` host dispatch: arguments deepest-first,
    /// then the runtime function name, with the argument count in the extension
    /// payload — the same shape `KT_METHOD` uses.
    fn compile_math(
        &mut self,
        sc: &mut Scope,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        let mut tys = Vec::with_capacity(args.len());
        for a in args {
            tys.push(self.compile_expr(sc, a)?);
        }
        // `maxOf`/`minOf` over anything but numbers are the `Comparable<T>`
        // overloads, which answer an ARGUMENT by `compareTo` — and a user
        // `compareTo` re-enters the VM, which an extension op cannot host.
        if matches!(name, "max" | "min")
            && tys
                .iter()
                .any(|t| !matches!(t, Type::Int | Type::Long | Type::Float | Type::Double))
        {
            self.b.emit(Op::LoadInt(i64::from(name == "max")), line);
            self.b
                .emit(Op::CallBuiltin(KT_EXTREMUM_VM, args.len() as u8 + 1), line);
            return Ok(math_ret_type(name, &tys));
        }
        let nidx = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(nidx), line);
        self.b.emit(Op::Extended(KT_MATH, args.len() as u8), line);
        let ty = math_ret_type(name, &tys);
        // `abs(Int.MIN_VALUE)` is the one integral math result that leaves the
        // `Int` range — negating `Int.MIN_VALUE` does not fit — and the host has
        // no argument width to narrow it with, so it happens here.
        if ty == Type::Int && tys.iter().copied().all(is_int_width) {
            self.emit_wrap32();
        }
        // The `Float` overloads. `kotlin.math.sqrt(Float)` answers a `Float`,
        // and the host computed in `f64` — the same narrow-after the arithmetic
        // operators refuse. It is exact here and not there: these are single
        // correctly-rounded operations (`sqrt`) or exact ones (`abs`, `min`,
        // `max`, the rounding family), so narrowing the `f64` answer lands on
        // the `f32` the single-precision overload would have produced, whereas
        // an arithmetic CHAIN accumulates the intermediate `f64` rounding.
        if ty == Type::Float {
            self.b.emit(Op::Extended(KT_F32, 0), line);
        }
        Ok(ty)
    }

    /// Lower a constructor call `Class(args)`: push the class metadata string,
    /// then each stored-property value in declaration order, then `KT_NEW`. Only
    /// `val`/`var` primary-constructor params are stored; plain params are not
    /// modeled (they carry no property).
    /// Choose which constructor a `C(args)` call runs: `None` for the primary,
    /// `Some(i)` for the Nth secondary, together with that constructor's
    /// parameters.
    ///
    /// Arity narrows the field — a candidate must be able to take this many
    /// arguments, counting the primary's defaults. Where more than one still
    /// fits, the ARGUMENT TYPES decide, which is what tells
    /// `Def(2)` from `Def("xyz")` when `class Def(val a: Int, val b: Int = 5)`
    /// also declares `constructor(s: String)`. A class that wrote no primary
    /// constructor prefers a secondary outright, because Kotlin only
    /// synthesizes the implicit primary when nothing else is declared.
    fn select_ctor(
        &self,
        sc: &Scope,
        meta: &ClassMeta,
        args: &[Expr],
    ) -> (Option<usize>, Vec<Param>) {
        let primary: Vec<Param> = meta.ctor_params.iter().map(|p| p.as_param()).collect();
        let required = primary.iter().filter(|p| p.default.is_none()).count();
        let argc = args.len();
        let arg_types: Vec<Type> = args.iter().map(|a| self.infer(sc, a)).collect();
        // A spread `*arr` can only go into a `vararg`.
        let spread = args.iter().any(|a| matches!(a, Expr::Spread(_)));
        let takes_spread = |params: &[Param]| !spread || params.iter().any(|p| p.vararg.is_some());

        // A call with named arguments binds by name, so its arguments are
        // checked against the parameters they actually land on.
        let named = args.iter().any(|a| matches!(a, Expr::Named { .. }));
        let bound = |params: &[Param]| {
            if !takes_spread(params) {
                return None;
            }
            if named {
                return bind_named_args(params, args, &arg_types);
            }
            let required = params
                .iter()
                .filter(|p| p.default.is_none() && p.vararg.is_none())
                .count();
            // A `vararg` takes any number of trailing arguments.
            let unbounded = params.iter().any(|p| p.vararg.is_some());
            (argc >= required && (unbounded || argc <= params.len()))
                .then(|| (params.to_vec(), arg_types.clone()))
        };

        let primary_bound = if meta.has_primary {
            bound(&primary)
        } else {
            None
        };
        // The primary's own count check never let a `vararg` absorb extra
        // positional arguments; that is kept as it was.
        let primary_counts = named || (argc >= required && argc <= primary.len());
        if primary_counts
            && primary_bound
                .as_ref()
                .is_some_and(|(p, t)| params_accept(p, t))
        {
            return (None, primary);
        }
        let fitting: Vec<(usize, bool)> = (0..meta.sec_params.len())
            .filter_map(|i| bound(&meta.sec_params[i]).map(|(p, t)| (i, params_accept(&p, &t))))
            .collect();
        let sec = fitting
            .iter()
            // Prefer a secondary whose parameter types match; fall back to the
            // first of that arity so an unresolvable argument type still picks
            // one rather than failing.
            .find(|(_, accepts)| *accepts)
            .map(|(i, _)| *i)
            .or_else(|| {
                if named {
                    fitting
                        .first()
                        .map(|(i, _)| *i)
                        .filter(|_| primary_bound.is_none())
                } else {
                    meta.sec_arities
                        .iter()
                        .position(|n| *n == argc)
                        .filter(|_| !meta.has_primary || argc < required || argc > primary.len())
                }
            });
        match sec {
            Some(i) => (Some(i), meta.sec_params[i].clone()),
            None => (None, primary),
        }
    }

    fn compile_construct(
        &mut self,
        sc: &mut Scope,
        meta: &ClassMeta,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        // `Obj(args)` on an `object` is its `invoke` operator: the call
        // convention applied to the singleton the name denotes.
        if meta.is_object && meta.methods.contains_key("invoke") {
            let obj = Expr::Var(meta.name.clone());
            return self.compile_member(sc, &obj, "invoke", args, false, line);
        }
        if !meta.instantiable() {
            let what = if meta.is_object {
                "object"
            } else if meta.is_interface {
                "interface"
            } else {
                "abstract class"
            };
            return Err(format!("cannot construct {what} {}", meta.name));
        }
        let (sec, params) = self.select_ctor(sc, meta, args);
        let full = self.expand_args(&format!("constructor {}", meta.name), None, &params, args)?;
        // An instance's fields are a `(name, value)` list with no types in it,
        // so a `Float` property erases however it was declared — which is what
        // made a `data class`'s generated `toString` render one as a `Double`.
        for a in &full {
            self.compile_erased(sc, a)?;
        }
        let name = match sec {
            Some(i) => sec_ctor_sub_name(&meta.name, i),
            None => ctor_sub_name(&meta.name),
        };
        let idx = self.b.add_name(&name);
        self.b.emit(Op::Call(idx, params.len() as u8), line);
        Ok(Type::Obj)
    }

    /// `if` in STATEMENT position — stack-neutral, so neither branch produces a
    /// value and a missing `else` produces no code at all.
    ///
    /// Compiling it as an expression and popping the result costs a `LoadUndef`
    /// on the else path and a `Pop` on both, and `LoadUndef` is one of the ops
    /// fusevm's JIT refuses. A single `if` statement anywhere in a loop body
    /// therefore took the whole loop out of the tracing tier — `kotlin --tiers`
    /// reported `trace-eligible=false` — which is most loops worth compiling.
    fn compile_if_stmt(&mut self, sc: &mut Scope, ie: &IfExpr) -> Result<(), String> {
        self.compile_expr(sc, &ie.cond)?;
        let jf = self.b.emit(Op::JumpIfFalse(0), ie.line);
        let mark = sc.enter();
        sc.narrow_cond(&ie.cond, true);
        let then = self.compile_block_stmts(sc, &ie.then);
        sc.exit(mark);
        then?;
        match &ie.els {
            Some(els) => {
                let jmp = self.b.emit(Op::Jump(0), ie.line);
                let else_pos = self.b.current_pos();
                self.b.patch_jump(jf, else_pos);
                let mark = sc.enter();
                sc.narrow_cond(&ie.cond, false);
                let els = self.compile_block_stmts(sc, els);
                sc.exit(mark);
                els?;
                let end = self.b.current_pos();
                self.b.patch_jump(jmp, end);
            }
            None => {
                let end = self.b.current_pos();
                self.b.patch_jump(jf, end);
            }
        }
        Ok(())
    }

    /// A branch body in statement position: every statement compiled for effect,
    /// in its own lexical scope, leaving nothing on the stack.
    fn compile_block_stmts(&mut self, sc: &mut Scope, body: &[Stmt]) -> Result<(), String> {
        let mark = sc.enter();
        let mut res = Ok(());
        for s in body {
            if let Err(e) = self.compile_stmt(sc, s) {
                res = Err(e);
                break;
            }
        }
        sc.exit(mark);
        res
    }

    fn compile_if(&mut self, sc: &mut Scope, ie: &IfExpr) -> Result<Type, String> {
        self.compile_expr(sc, &ie.cond)?;
        let jf = self.b.emit(Op::JumpIfFalse(0), ie.line);
        let mark = sc.enter();
        sc.narrow_cond(&ie.cond, true);
        let tt = self.compile_block_value(sc, &ie.then);
        sc.exit(mark);
        let tt = tt?;
        let jmp = self.b.emit(Op::Jump(0), ie.line);
        let else_pos = self.b.current_pos();
        self.b.patch_jump(jf, else_pos);
        let et = match &ie.els {
            Some(els) => {
                let mark = sc.enter();
                sc.narrow_cond(&ie.cond, false);
                let et = self.compile_block_value(sc, els);
                sc.exit(mark);
                et?
            }
            None => {
                self.b.emit(Op::LoadUndef, ie.line);
                Type::Unit
            }
        };
        let end = self.b.current_pos();
        self.b.patch_jump(jmp, end);
        Ok(if tt == et { tt } else { Type::Unknown })
    }

    /// A `when` over a `sealed` type, an enum or a `Boolean` must cover every
    /// case or say `else` — in statement position as well, since Kotlin 1.7.
    /// The error names what is missing, as `kotlinc`'s does.
    ///
    /// `Ok(true)` when the arms are exhaustive — an `else`, or every case of
    /// one of those types covered — and `Ok(false)` for a `when` over any
    /// other subject (or none) without an `else`, which is only legal where its
    /// value is not used.
    fn check_exhaustive(&self, sc: &Scope, w: &WhenExpr) -> Result<bool, String> {
        if w.arms.iter().any(|a| matches!(a.guard, WhenGuard::Else)) {
            return Ok(true);
        }
        let Some(subject) = &w.subject else {
            return Ok(false);
        };
        let conds: Vec<&WhenCond> = w
            .arms
            .iter()
            .filter_map(|a| match &a.guard {
                WhenGuard::Conds(c) => Some(c.iter()),
                WhenGuard::Else => None,
            })
            .flatten()
            .collect();
        // The constant or object an `==` arm names, by its last segment.
        let named = |c: &WhenCond| match c {
            WhenCond::Expr(Expr::Var(n)) => Some(n.clone()),
            WhenCond::Expr(Expr::Member { name, .. }) => Some(name.clone()),
            _ => None,
        };
        let missing: Vec<String> = if self.infer(sc, subject) == Type::Boolean {
            ["true", "false"]
                .into_iter()
                .filter(|b| {
                    !conds
                        .iter()
                        .any(|c| matches!(c, WhenCond::Expr(Expr::Bool(v)) if v.to_string() == *b))
                })
                .map(str::to_string)
                .collect()
        } else {
            // The DECLARED type decides: `val s: S = B` is a `when` over `S`.
            let declared = match &**subject {
                Expr::Var(n) => sc.declared_of(n),
                _ => None,
            };
            let Some(class) = declared.or_else(|| self.infer_class(sc, subject)) else {
                // A subject this frontend cannot type may be a sealed or enum
                // value it cannot see (a `for` variable over a `List<S>`), so
                // only a known primitive type is open for certain.
                return Ok(!matches!(
                    self.infer(sc, subject).promoted(),
                    Type::Int
                        | Type::Long
                        | Type::Float
                        | Type::Double
                        | Type::Char
                        | Type::String
                        | Type::NullableString
                ));
            };
            if let Some(constants) = self.enum_constants.get(&class) {
                constants
                    .iter()
                    .filter(|k| {
                        !conds
                            .iter()
                            .any(|c| named(c).as_deref() == Some(k.as_str()))
                    })
                    .cloned()
                    .collect()
            } else if self.sealed.contains(&class) {
                let tested: Vec<String> = conds
                    .iter()
                    .filter_map(|c| match c {
                        WhenCond::Is {
                            negated: false, ty, ..
                        } => Some(self.canon_class(ty)),
                        _ => None,
                    })
                    .collect();
                let objects: Vec<String> = conds.iter().filter_map(|c| named(c)).collect();
                let mut out = Vec::new();
                self.uncovered_subclasses(&class, &tested, &objects, &mut out);
                out
            } else {
                return Ok(false);
            }
        };
        if missing.is_empty() {
            return Ok(true);
        }
        let what = missing
            .iter()
            .map(|m| format!("'{m}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let noun = if missing.len() == 1 {
            "branch"
        } else {
            "branches"
        };
        Err(format!(
            "'when' expression must be exhaustive. Add the {what} {noun} or an 'else' branch. (line {})",
            w.line
        ))
    }

    /// The direct subclasses of the sealed `class` no arm covers: one is
    /// covered by an `is` of it or of a supertype, an object by naming it, and
    /// a sealed one by covering all of its own. Pushed as `kotlinc` names them —
    /// `is B` for a class, `C` for an object.
    fn uncovered_subclasses(
        &self,
        class: &str,
        tested: &[String],
        objects: &[String],
        out: &mut Vec<String>,
    ) {
        let mut subs: Vec<(&String, &ClassMeta)> = self
            .classes
            .iter()
            .filter(|(_, m)| m.parents.iter().any(|p| self.canon_class(p) == class))
            .collect();
        subs.sort_by_key(|(n, _)| (*n).clone());
        for (name, meta) in subs {
            let short = name.rsplit(['.', '$']).next().unwrap_or(name).to_string();
            let covered = meta.mro.iter().any(|a| tested.contains(a))
                || (meta.is_object && (objects.contains(&short) || objects.contains(name)));
            if covered {
                continue;
            }
            if self.sealed.contains(name) {
                let mut inner = Vec::new();
                self.uncovered_subclasses(name, tested, objects, &mut inner);
                out.extend(inner);
            } else if meta.is_object {
                out.push(short);
            } else {
                out.push(format!("is {short}"));
            }
        }
    }

    /// Lower a `when` to a chain of guard tests. The subject (if any) is
    /// evaluated once into a temp slot; each arm's conditions are tested in
    /// order and the first match runs the arm body, whose value becomes the
    /// `when`'s value. With no matching arm and no `else`, the value is `null`
    /// (Unit in statement position, discarded by the caller).
    fn compile_when(&mut self, sc: &mut Scope, w: &WhenExpr) -> Result<Type, String> {
        self.compile_when_inner(sc, w, true)
    }

    /// `when` in STATEMENT position — stack-neutral, for the reason
    /// [`Compiler::compile_if_stmt`] gives: an arm body compiled for its value
    /// and popped, plus the `LoadUndef` a non-exhaustive `when` produces, take
    /// the enclosing loop out of fusevm's tracing tier.
    fn compile_when_stmt(&mut self, sc: &mut Scope, w: &WhenExpr) -> Result<(), String> {
        self.compile_when_inner(sc, w, false).map(|_| ())
    }

    /// The shared lowering. `want_value` picks between the expression form
    /// (every arm leaves one value, and a non-exhaustive `when` leaves `null`)
    /// and the statement form (every arm leaves nothing).
    fn compile_when_inner(
        &mut self,
        sc: &mut Scope,
        w: &WhenExpr,
        want_value: bool,
    ) -> Result<Type, String> {
        let exhaustive = self.check_exhaustive(sc, w)?;
        if want_value && !exhaustive {
            // A lambda's tail statement: not an expression to `kotlinc`, so the
            // `when` runs as a statement and the lambda answers `Unit`.
            if self.tail_whens.contains(&(w as *const WhenExpr as usize)) {
                self.compile_when_inner(sc, w, false)?;
                self.b.emit(Op::Extended(KT_UNIT, 0), w.line);
                return Ok(Type::Unit);
            }
            return Err(format!(
                "'when' expression must be exhaustive. Add an 'else' branch. (line {})",
                w.line
            ));
        }
        let mark = sc.enter();
        // Evaluate the subject once; remember its static type for `==` op choice.
        let subj = if let Some(subject) = &w.subject {
            let t = self.compile_expr(sc, subject)?;
            // The `when (val n = …)` form names that same slot, so an arm body
            // reads the subject through the binding with no second evaluation.
            let slot = match &w.binding {
                Some(n) => sc.declare_obj(n, t, false, self.infer_class(sc, subject)),
                None => sc.temp(),
            };
            self.b.emit(Op::SetSlot(slot), 0);
            Some((slot, t))
        } else {
            None
        };

        let mut end_jumps: Vec<usize> = Vec::new();
        let mut result_ty: Option<Type> = None;
        let mut has_else = false;

        for arm in &w.arms {
            match &arm.guard {
                WhenGuard::Else => {
                    has_else = true;
                    let t = self.compile_arm_body(sc, &arm.body, want_value)?;
                    result_ty = Some(join_ty(result_ty, t));
                    // `else` is terminal — later arms are unreachable.
                    break;
                }
                WhenGuard::Conds(conds) => {
                    // The arm matches if any condition holds: test each, jumping
                    // to the body on the first true; if none match, skip the body.
                    let mut hit_jumps: Vec<usize> = Vec::new();
                    for cond in conds {
                        self.compile_when_cond(sc, subj, cond)?; // [bool]
                        hit_jumps.push(self.b.emit(Op::JumpIfTrue(0), 0)); // pops bool
                    }
                    let skip = self.b.emit(Op::Jump(0), 0);
                    let body_pos = self.b.current_pos();
                    for j in hit_jumps {
                        self.b.patch_jump(j, body_pos);
                    }
                    // A single `is T` arm smart-casts a subject that names a
                    // local (or the `when (val n = …)` binding); a subjectless
                    // arm smart-casts by its condition, as an `if` does.
                    let casts = match (conds.as_slice(), &w.subject) {
                        (
                            [WhenCond::Is {
                                negated: false,
                                nullable: false,
                                ty,
                            }],
                            Some(subject),
                        ) => {
                            let name = match (&w.binding, &**subject) {
                                (Some(n), _) | (None, Expr::Var(n)) => Some(n.clone()),
                                _ => None,
                            };
                            name.and_then(|n| smart_cast_of(sc, &n, ty))
                                .into_iter()
                                .collect()
                        }
                        ([WhenCond::Expr(e)], None) => smart_casts(sc, e, true),
                        _ => Vec::new(),
                    };
                    let arm_mark = sc.enter();
                    sc.narrow_all(&casts);
                    // The user-class half, for overload selection in the arm.
                    match (conds.as_slice(), &w.subject) {
                        (
                            [WhenCond::Is {
                                negated: false,
                                nullable: false,
                                ty,
                            }],
                            Some(subject),
                        ) => {
                            let name = match (&w.binding, &**subject) {
                                (Some(n), _) | (None, Expr::Var(n)) => Some(n.clone()),
                                _ => None,
                            };
                            if let Some(n) = name.filter(|_| Type::from_name(ty) == Type::Unknown) {
                                sc.narrow_declared(&n, ty.clone());
                            }
                        }
                        ([WhenCond::Expr(e)], None) => {
                            for (n, c) in class_casts(sc, e, true) {
                                sc.narrow_declared(&n, c);
                            }
                        }
                        _ => {}
                    }
                    let t = self.compile_arm_body(sc, &arm.body, want_value);
                    sc.exit(arm_mark);
                    let t = t?;
                    result_ty = Some(join_ty(result_ty, t));
                    end_jumps.push(self.b.emit(Op::Jump(0), 0));
                    let next = self.b.current_pos();
                    self.b.patch_jump(skip, next);
                }
            }
        }
        // Non-exhaustive fallthrough: the value is `null` (Undef). In statement
        // position there is no value to leave, so nothing is emitted.
        if !has_else {
            if want_value {
                self.b.emit(Op::LoadUndef, 0);
            }
            result_ty = Some(join_ty(result_ty, Type::Unit));
        }
        let end = self.b.current_pos();
        for j in end_jumps {
            self.b.patch_jump(j, end);
        }
        sc.exit(mark);
        Ok(result_ty.unwrap_or(Type::Unit))
    }

    /// One `when` arm's body, in whichever of the two positions the `when`
    /// itself is in.
    fn compile_arm_body(
        &mut self,
        sc: &mut Scope,
        body: &[Stmt],
        want_value: bool,
    ) -> Result<Type, String> {
        if want_value {
            self.compile_block_value(sc, body)
        } else {
            self.compile_block_stmts(sc, body)?;
            Ok(Type::Unit)
        }
    }

    /// Compile one `when` arm condition, leaving a `Bool` on the stack.
    ///
    /// Subject form (`subj` is `Some`): `Expr` is an equality against the
    /// subject, `InRange` a range-membership test, `Is` a runtime type check.
    /// Subjectless form (`subj` is `None`): `Expr` is a standalone boolean.
    fn compile_when_cond(
        &mut self,
        sc: &mut Scope,
        subj: Option<(u16, Type)>,
        cond: &WhenCond,
    ) -> Result<(), String> {
        match cond {
            WhenCond::Expr(e) => match subj {
                // `null ->` is an identity test against the absent value. The
                // numeric comparison below would read an absent subject as `0` and
                // match the object whose heap handle is `0`.
                Some((slot, _)) if matches!(e, Expr::Null) => {
                    self.b.emit(Op::GetSlot(slot), 0);
                    self.b.emit(Op::Extended(KT_ISNULL, 0), 0);
                }
                Some((slot, sty)) => {
                    self.b.emit(Op::GetSlot(slot), 0);
                    // An erased comparison sees each side BOXED, as `==` does:
                    // a `Float` subject is a `java.lang.Float`, which no
                    // `Double` arm equals.
                    if self.infer(sc, e) == Type::Obj {
                        self.emit_width_box(sty);
                    }
                    let et = self.compile_expr(sc, e)?;
                    // A `when` arm is an `==` against the subject, so an object
                    // subject takes the same object equality `==` does — the
                    // native op would compare two heap HANDLES numerically and
                    // pick whichever arm happened to sit at the lower one.
                    if sty == Type::Obj || et == Type::Obj {
                        // `when (any) { 3f -> … }`: the `Float` arm is boxed.
                        if sty == Type::Obj {
                            self.emit_width_box(et);
                        }
                        self.b.emit(Op::CallBuiltin(KT_OBJEQ_VM, 2), 0);
                    } else {
                        let str_eq = sty.is_str() || et.is_str();
                        self.b.emit(if str_eq { Op::StrEq } else { Op::NumEq }, 0);
                    }
                }
                None => {
                    self.compile_expr(sc, e)?;
                }
            },
            // A subject of no primitive static type (`when (x: Any?)`) is not
            // compared numerically: `in 1..3` there is `contains` on the range
            // VALUE, which a `Double`, a `String` or `null` is never a member
            // of. The native comparisons below would read `2.0` as inside
            // `1..3`. The range is built and handed to the `in` lowering.
            WhenCond::InRange {
                negated,
                start,
                end,
                kind,
            } if !matches!(
                subj,
                Some((
                    _,
                    Type::Int | Type::Long | Type::Float | Type::Double | Type::Char
                ))
            ) =>
            {
                let container = Expr::Range {
                    start: Box::new(start.clone()),
                    end: Box::new(end.clone()),
                    kind: *kind,
                };
                let cond = WhenCond::In {
                    negated: *negated,
                    container,
                };
                return self.compile_when_cond(sc, subj, &cond);
            }
            WhenCond::InRange {
                negated,
                start,
                end,
                kind,
            } => {
                let (slot, _) = subj.ok_or("`in` condition requires a `when` subject")?;
                // subject >= lo AND subject <= hi (orientation depends on `kind`).
                let (lo_cmp, hi_cmp) = match kind {
                    RangeKind::Inclusive => (Op::NumGe, Op::NumLe),
                    RangeKind::Until => (Op::NumGe, Op::NumLt),
                    RangeKind::DownTo => (Op::NumLe, Op::NumGe),
                };
                self.b.emit(Op::GetSlot(slot), 0);
                self.compile_expr(sc, start)?;
                self.b.emit(lo_cmp, 0);
                self.b.emit(Op::GetSlot(slot), 0);
                self.compile_expr(sc, end)?;
                self.b.emit(hi_cmp, 0);
                self.b.emit(Op::LogAnd, 0);
                if *negated {
                    self.b.emit(Op::LogNot, 0);
                }
            }
            WhenCond::In { negated, container } => {
                let (slot, sty) = subj.ok_or("`in` condition requires a `when` subject")?;
                // The subject is bound to a hidden name so the arm lowers as
                // the `in` expression it is, user `contains` operator included.
                const SUBJ: &str = "$when_in_subject";
                let mark = sc.enter();
                let hidden = sc.declare(SUBJ, sty, false);
                self.b.emit(Op::GetSlot(slot), 0);
                self.b.emit(Op::SetSlot(hidden), 0);
                let test = Expr::In {
                    value: Box::new(Expr::Var(SUBJ.to_string())),
                    container: Box::new(container.clone()),
                    negated: *negated,
                };
                self.compile_expr(sc, &test)?;
                sc.exit(mark);
            }
            WhenCond::Is {
                negated,
                ty,
                nullable,
            } => {
                let (slot, sty) = subj.ok_or("`is` condition requires a `when` subject")?;
                self.b.emit(Op::GetSlot(slot), 0);
                // Boxed for the test exactly as an `is` expression's operand is
                // (see `compile_erased`): `is Float` / `is Long` answer for a
                // box, which is the only form that tells them apart.
                self.emit_width_box(sty);
                let nidx = self.b.add_constant(Value::str(self.canon_class(ty)));
                self.b.emit(Op::LoadConst(nidx), 0);
                // The operand says whether the tested type was written `T?`,
                // which is the only thing that decides a null operand's answer.
                self.b.emit(Op::Extended(KT_IS, u8::from(*nullable)), 0);
                if *negated {
                    self.b.emit(Op::LogNot, 0);
                }
            }
        }
        Ok(())
    }

    /// Compile a branch body leaving exactly one value: the last statement's
    /// expression value, or `Undef` (Unit). The body is its own lexical scope —
    /// bindings it declares drop at the block's end (see [`Scope::enter`]).
    fn compile_block_value(&mut self, sc: &mut Scope, body: &[Stmt]) -> Result<Type, String> {
        let mark = sc.enter();
        let res = self.compile_block_value_inner(sc, body);
        sc.exit(mark);
        res
    }

    fn compile_block_value_inner(&mut self, sc: &mut Scope, body: &[Stmt]) -> Result<Type, String> {
        if body.is_empty() {
            self.b.emit(Op::LoadUndef, 0);
            return Ok(Type::Unit);
        }
        let (last, init) = body.split_last().unwrap();
        for s in init {
            self.compile_stmt(sc, s)?;
        }
        // The last statement's value is the block's value. Its debug marker
        // precedes it so a breakpoint on the tail line fires. The `Expr`/`If`
        // arms compile the value directly (not via `compile_stmt`), so the marker
        // is emitted here; the fallback arm defers to `compile_stmt`, which emits
        // its own marker.
        let mark = |c: &mut Self| {
            if last.line != 0 {
                c.stmt_lines.push((c.b.current_pos(), last.line));
            }
            if c.debug && last.line != 0 {
                c.b.emit(Op::Extended(KT_DBG_LINE, 0), last.line);
            }
        };
        match &last.kind {
            StmtKind::Expr(e) => {
                mark(self);
                self.compile_expr(sc, e)
            }
            StmtKind::If(ie) => {
                mark(self);
                self.compile_if(sc, ie)
            }
            StmtKind::When(w) => {
                mark(self);
                self.compile_when(sc, w)
            }
            _ => {
                self.compile_stmt(sc, last)?;
                self.b.emit(Op::LoadUndef, 0);
                Ok(Type::Unit)
            }
        }
    }

    // ── Coarse type inference (no code emitted) ────────────────────

    fn infer(&self, sc: &Scope, e: &Expr) -> Type {
        // `+x` on a number has the number's type.
        if let Expr::MethodCall {
            recv, name, args, ..
        } = e
        {
            if name == "unaryPlus" && args.is_empty() {
                let t = self.infer(sc, recv);
                if matches!(t, Type::Int | Type::Long | Type::Double | Type::Float) {
                    return t;
                }
            }
        }
        if matches!(
            e,
            Expr::Call { .. } | Expr::MethodCall { .. } | Expr::Binary { .. } | Expr::Member { .. }
        ) && self.unsigned_class(sc, e).is_some()
        {
            return Type::Obj;
        }
        if self.is_big(sc, e) {
            return Type::Obj;
        }
        match e {
            // `emptyList<Int>()`: the parser wraps a generic call in the reification
            // intrinsic, which changes nothing about what the call evaluates to.
            Expr::Call { name, args, .. } if name == REIFY_CALL && args.len() == 2 => {
                self.infer(sc, &args[1])
            }
            // `Sd.Circ(2)` / `Sd.Empty` — a nested class reached by its
            // qualified spelling, which `compile_member` rewrites to the
            // top-level construction or singleton read the hoist made of it.
            // Inference has to agree, or the value would be compared and
            // displayed as an untyped one.
            Expr::MethodCall { recv, name, .. }
                if self.nests()
                    && (self.nested_ctor(recv, name).is_some()
                        || self.inner_ctor(sc, recv, name).is_some()) =>
            {
                Type::Obj
            }
            Expr::Member { recv, name, .. }
                if self.nests() && self.nested_class(recv, name).is_some_and(|m| m.is_object) =>
            {
                Type::Obj
            }
            // `x.ulp` keeps the receiver's width.
            Expr::Member { recv, name, .. }
                if name == "ulp" && matches!(self.infer(sc, recv), Type::Double | Type::Float) =>
            {
                self.infer(sc, recv)
            }
            // `x.absoluteValue` keeps the receiver's width, `Long` included.
            Expr::Member { recv, name, .. }
                if name == "absoluteValue"
                    && matches!(
                        self.infer(sc, recv),
                        Type::Int | Type::Long | Type::Double | Type::Float
                    ) =>
            {
                self.infer(sc, recv)
            }
            Expr::Super { .. } => Type::Unknown,
            // The result of invoking a function value. The declared return type
            // of a `(Int) -> Int` is not tracked through the value, so this is
            // the same `Unknown` a named call on a local lambda yields, and it
            // reaches the same runtime-tagged display path.
            Expr::Invoke { .. } => Type::Unknown,
            // A named argument types as the value it carries.
            Expr::Named { value, .. } => self.infer(sc, value),
            Expr::Seq { value, .. } => self.infer(sc, value),
            Expr::Spread(inner) => self.infer(sc, inner),
            Expr::Int(_) => Type::Int,
            Expr::Long(_) => Type::Long,
            Expr::Float(_) => Type::Double,
            Expr::Float32(_) => Type::Float,
            Expr::Bool(_) => Type::Boolean,
            Expr::Char(_) => Type::Char,
            Expr::Null => Type::Unknown,
            Expr::LateinitUnset => Type::Unknown,
            Expr::Str(_) => Type::String,
            Expr::Var(n) => {
                if sc.slot(n).is_some() {
                    return sc.ty(n);
                }
                // A bare name that is a property of the enclosing class, or of
                // its companion. This mirrors the resolution order the emitter
                // uses for the same node (local, then implicit `this`, then
                // companion, then global) and MUST agree with it: inferring
                // `Unknown` for a property the emitter reads as an `Int` sent
                // `x / 2` inside a method down the `Double` division path, so
                // `class V(val x: Int) { fun a() = x / 2 }` answered `3.5`
                // where the reference toolchain truncates to `3`.
                if let Some(t) = self
                    .cur_class
                    .as_ref()
                    .and_then(|c| self.classes.get(c))
                    .and_then(|m| m.prop(n))
                    .map(|p| p.ty)
                {
                    return t;
                }
                if let Some(t) = self
                    .cur_class
                    .as_ref()
                    .and_then(|c| self.companion_of(c))
                    .and_then(|c| self.classes.get(&c))
                    .and_then(|m| m.prop(n))
                    .map(|p| p.ty)
                {
                    return t;
                }
                if let Some(p) = self.globals.get(n) {
                    p.ty
                } else if self.resolve_math_const(n).is_some() {
                    Type::Double
                } else if n == "Unit" {
                    Type::Unit
                } else {
                    sc.ty(n)
                }
            }
            Expr::Unary { op, expr } => match op {
                UnOp::Not => Type::Boolean,
                UnOp::Neg => match self.infer(sc, expr) {
                    Type::Double => Type::Double,
                    Type::Float => Type::Float,
                    Type::Long => Type::Long,
                    _ => Type::Int,
                },
            },
            Expr::Binary { op, l, r } => match op {
                // An arithmetic operator is a CONVENTION resolved against the left
                // operand, and `compile_binary` lowers it that way first: a user
                // class declaring it answers its method's type, and any other heap
                // receiver — a `List`, `Set`, `Map` — answers a heap object. Typing
                // `listOf(0) + listOf(1)` numerically made the NEXT `+` in a chain
                // a native add, so `listOf(0) + listOf(1) + listOf(2)` printed
                // `0.0` and `listOf("a") + "b" + "c"` concatenated a handle.
                _ if operator_fn(*op).is_some()
                    && self.declares_operator(sc, l, operator_fn(*op).unwrap()) =>
                {
                    self.infer(
                        sc,
                        &Expr::MethodCall {
                            recv: l.clone(),
                            name: operator_fn(*op).unwrap().to_string(),
                            args: vec![(**r).clone()],
                            safe: false,
                            line: 0,
                        },
                    )
                }
                _ if operator_fn(*op).is_some() && self.infer(sc, l) == Type::Obj => Type::Obj,
                BinOp::Eq
                | BinOp::Ne
                | BinOp::RefEq
                | BinOp::RefNe
                | BinOp::Lt
                | BinOp::Gt
                | BinOp::Le
                | BinOp::Ge
                | BinOp::And
                | BinOp::Or => Type::Boolean,
                BinOp::Add => {
                    let lt = self.infer(sc, l);
                    let rt = self.infer(sc, r);
                    if lt.is_str() || rt.is_str() {
                        Type::String
                    } else if lt == Type::Char || rt == Type::Char {
                        Type::Char // Char + Int → Char
                    } else {
                        promote(lt, rt)
                    }
                }
                BinOp::Sub => {
                    let lt = self.infer(sc, l);
                    let rt = self.infer(sc, r);
                    if lt == Type::Char && rt == Type::Char {
                        Type::Int // Char - Char → Int
                    } else if lt == Type::Char || rt == Type::Char {
                        Type::Char // Char - Int → Char
                    } else {
                        promote(lt, rt)
                    }
                }
                BinOp::Mul | BinOp::Div | BinOp::Mod => {
                    promote(self.infer(sc, l), self.infer(sc, r))
                }
            },
            // A user `fun` shadowing a stdlib name types as the user's (see
            // [`Compiler::shadowing_user_fun`]).
            Expr::Call { name, args, .. } if self.shadowing_user_fun(sc, name, args).is_some() => {
                let (_, sig) = self
                    .shadowing_user_fun(sc, name, args)
                    .expect("just matched");
                self.call_ret(sc, &sig, args)
            }
            Expr::Call { name, args, .. } => match name.as_str() {
                "println" | "print" => Type::Unit,
                "readln" if args.is_empty() => Type::String,
                "listOf" | "mutableListOf" | "arrayListOf" | "emptyList" | "ArrayList"
                | "mapOf" | "mutableMapOf" | "hashMapOf" | "emptyMap" | "setOf"
                | "mutableSetOf" | "hashSetOf" | "linkedSetOf" | "sortedSetOf" | "emptySet"
                | "HashSet" | "LinkedHashSet" | "TreeSet" | "HashMap" | "LinkedHashMap"
                | "linkedMapOf" | "sortedMapOf" | "TreeMap" | "arrayOf" | "emptyArray"
                | "arrayOfNulls" | "intArrayOf" | "longArrayOf" | "doubleArrayOf"
                | "floatArrayOf" | "booleanArrayOf" | "charArrayOf" | "shortArrayOf"
                | "byteArrayOf" | "IntArray" | "DoubleArray" | "BooleanArray" | "CharArray"
                | "LongArray" | "FloatArray" | "ShortArray" | "ByteArray" | "Array" => Type::Obj,
                // `Pair`/`Triple`/`Result` are heap objects, and saying so is
                // what routes `==` on them to STRUCTURAL equality: the native
                // compare would coerce two handles to numbers and answer `true`
                // for any two of them.
                "Pair" if args.len() == 2 => Type::Obj,
                "Triple" if args.len() == 3 => Type::Obj,
                "runCatching" => Type::Obj,
                // A `StringBuilder` is a heap object, and saying so is what
                // keeps `==` on two of them IDENTITY (the JVM's, since
                // `StringBuilder` overrides no `equals`): left unknown, the
                // comparison coerces both handles and answers `true` for any
                // two builders. `buildList` yields a list; `buildString`
                // yields the plain `String` its `toString()` produced.
                "StringBuilder" | "StringBuffer" if args.len() <= 1 => Type::Obj,
                "buildList" | "buildMap" | "buildSet" | "listOfNotNull" => Type::Obj,
                // A sequence is a heap object too: left unknown, `seq - 2` lowered to
                // the numeric `Sub` and answered a `Double`.
                "sequenceOf" | "generateSequence" | "sequence" => Type::Obj,
                "buildString" => Type::String,
                // `with(x) { … }` / `run { … }` evaluate to their block, whose
                // type the frontend does not track.
                "with" | "run" => Type::Unknown,
                _ if self.class_meta(name).is_some() => Type::Obj, // constructor
                // A math call keeps its `Int` overload for integral arguments —
                // this is what makes `abs(-7) / 2` truncate rather than divide.
                _ if self.resolve_math_fn(name).is_some() => {
                    let tys: Vec<Type> = args.iter().map(|a| self.infer(sc, a)).collect();
                    math_ret_type(&self.resolve_math_fn(name).unwrap(), &tys)
                }
                _ => {
                    // A call through a binding whose function type was written
                    // down yields that type. Checked before the `fun` tables
                    // because a local of the same name shadows them, and it is
                    // the only place the result width survives — the value
                    // itself is an untyped closure handle.
                    if sc.slot(name).is_some() {
                        let r = sc.fn_ret_of(name);
                        if r != Type::Unknown {
                            return r;
                        }
                    }
                    // An unqualified call inside an extension body is a call on
                    // its receiver (`fun Int.quad() = dbl().dbl()`).
                    if (!self.declares_fun(name) || self.implicit_receiver_declares(sc, name))
                        && sc.slot("this").is_some()
                    {
                        if let Some(t) =
                            self.ext_ret(sc, &Expr::Var("this".into()), name, args.len())
                        {
                            return t.0;
                        }
                        // …and otherwise a member of it, which types as the same
                        // call written with the receiver spelled out.
                        if !self.local_sigs.contains_key(name) {
                            return self.infer(
                                sc,
                                &Expr::MethodCall {
                                    recv: Box::new(Expr::Var("this".into())),
                                    name: name.clone(),
                                    args: args.clone(),
                                    safe: false,
                                    line: 0,
                                },
                            );
                        }
                    }
                    match self.local_sigs.get(name).or_else(|| self.fun_sig.get(name)) {
                        Some(s) => self.call_ret(sc, s, args),
                        None => Type::Unknown,
                    }
                }
            },
            Expr::Index { recv, .. } => self.index_elem_ty(sc, recv),
            Expr::Pair { .. } => Type::Obj,
            // A range and an array are heap objects; `in` is a predicate.
            Expr::Range { .. } | Expr::Step { .. } => Type::Obj,
            Expr::In { .. } | Expr::Is { .. } => Type::Boolean,
            Expr::As {
                ty, safe, nullable, ..
            } => cast_type(ty, *safe, *nullable),
            // `++`/`--` keep the target's type, so `d++` on a `Double` stays a
            // `Double` for display and `/` dispatch.
            Expr::IncDec { target, .. } => self.infer(sc, target),
            // A lambda and a callable reference are both closure handles the
            // frontend does not type further.
            Expr::Lambda { .. } | Expr::FunRef { .. } => Type::Unknown,
            Expr::Member {
                recv, name, safe, ..
            } => {
                if self.is_java_math(sc, recv) {
                    return Type::Double; // `Math.PI` / `Math.E`
                }
                // A companion constant on a primitive type. It has to agree with
                // the type `compile_member` returns for the same node, or
                // `Int.MAX_VALUE + 1` would be inferred `Unknown` and skip the
                // 32-bit narrowing the emitted code needs.
                if let Expr::Var(tyname) = &**recv {
                    if self.is_type_ref(sc, tyname) {
                        if let Some((_, vty)) = primitive_const(tyname, name) {
                            return vty;
                        }
                    }
                }
                if let Some((_, vty)) = self
                    .qualifier(sc, recv)
                    .and_then(|path| jdk_box_const(&path, name))
                {
                    return vty;
                }
                // A property read on a known class yields the property's type —
                // or, for a property declared with one of the class's type
                // VARIABLES, the type argument the receiver's instantiation
                // supplied for it.
                if let Some(cls) = self.infer_class(sc, recv) {
                    // A COMPUTED property (`val d: Int get() = k`) is a
                    // zero-argument method wearing property syntax, and
                    // `compile_member` resolves it as one — before any stored
                    // property of the name. Inference has to look in the same
                    // order, or the two disagree on the width: left to the
                    // fallback below, `C(2000000000).d + C(2000000000).d` was
                    // untyped and skipped the 32-bit wrap the emitted code was
                    // already applying for `C(a).f() + C(b).f()`.
                    if let Some(sig) = self
                        .classes
                        .get(&cls)
                        .and_then(|m| m.methods.get(name))
                        .filter(|s| s.arity == 0)
                    {
                        return nullable_if_safe(self.method_ret(sc, recv, sig, &[]), *safe);
                    }
                    if let Some(p) = self.classes.get(&cls).and_then(|m| m.prop(name)) {
                        let ty = match p.type_param_of {
                            Some(k) => self.type_arg_at(sc, recv, k).ty,
                            None => p.ty,
                        };
                        return nullable_if_safe(ty, *safe);
                    }
                }
                nullable_if_safe(method_ret_type(name), *safe)
            }
            Expr::MethodCall {
                recv,
                name,
                args,
                safe,
                ..
            } => {
                // `super.m()` / `super<T>.m()` — see `super_ret`. Resolved
                // before the member rules below, which have no notion of the
                // `super` receiver and would answer `Unknown` for it.
                if let Expr::Super { qualifier } = &**recv {
                    if let Some(t) = self.super_ret(qualifier.as_deref(), name) {
                        return nullable_if_safe(t, *safe);
                    }
                }
                // An extension function's declared return type. Checked with
                // the same member-first rule `compile_member` applies, so the
                // two agree on the node — an `Int` extension returning `Int` has
                // to be inferable, or arithmetic on its result would skip the
                // 32-bit narrowing the emitted code performs.
                if let Some(t) = self.ext_ret(sc, recv, name, args.len()) {
                    return t.0;
                }
                // `Math.round` returns a `Long`; the rest follow the shared
                // math overload rule.
                if self.is_java_math(sc, recv) {
                    if name == "round" {
                        return Type::Long;
                    }
                    let tys: Vec<Type> = args.iter().map(|a| self.infer(sc, a)).collect();
                    return math_ret_type(name, &tys);
                }
                // `Float.pow` is the `Float` overload `compile_member` lowers.
                if name == "pow" && args.len() == 1 && !*safe && self.infer(sc, recv) == Type::Float
                {
                    return Type::Float;
                }
                // `withSign`/`nextUp`/… keep the receiver's width.
                if is_ieee_neighbour(name)
                    && matches!(self.infer(sc, recv), Type::Double | Type::Float)
                {
                    return self.infer(sc, recv);
                }
                // The bit counts answer an `Int` whatever the receiver's width.
                if name.starts_with("count") && is_width_bit_member(name) && args.is_empty() {
                    return Type::Int;
                }
                // A bitwise member keeps the receiver's width, so it must agree
                // with the type `compile_member` returns for the same node.
                if (matches!(
                    name.as_str(),
                    "shl" | "shr" | "ushr" | "inv" | "and" | "or" | "xor"
                ) && args.len() == usize::from(name != "inv"))
                    || (is_width_bit_member(name)
                        && args.len()
                            == usize::from(matches!(name.as_str(), "rotateLeft" | "rotateRight")))
                {
                    match self.infer(sc, recv) {
                        Type::Long => return Type::Long,
                        Type::Int | Type::Unknown => return Type::Int,
                        _ => {}
                    }
                }
                // The members that hand back one ELEMENT keep the receiver's
                // element type, so arithmetic on `it.first()` narrows the same
                // way arithmetic on the element itself does. Only the members
                // that cannot answer `null` are listed: an `…OrNull` result is
                // `T?`, whose display goes through the Kotlin stringifier.
                if matches!(
                    name.as_str(),
                    "first"
                        | "last"
                        | "get"
                        | "elementAt"
                        | "single"
                        | "random"
                        | "sum"
                        | "max"
                        | "min"
                        | "reduce"
                        | "maxBy"
                        | "minBy"
                ) {
                    let elem = self.infer_elem(sc, recv);
                    // A `Byte`/`Short` total is an `Int`.
                    let elem = if name == "sum" { elem.promoted() } else { elem };
                    if elem != Type::Unknown {
                        return nullable_if_safe(elem, *safe);
                    }
                }
                // `s.takeIf { … }` on a `String` is a `String?`: the receiver
                // or null. Typed so `.orEmpty()` and display on it know the
                // empty value and the `null` spelling.
                if matches!(name.as_str(), "takeIf" | "takeUnless")
                    && args.len() == 1
                    && self.infer(sc, recv).is_str()
                {
                    return Type::NullableString;
                }
                // A higher-order collection method's result type is fixed.
                if is_coll_hof(name) {
                    return nullable_if_safe(hof_ret_type(name), *safe);
                }
                if let Some(cls) = self.infer_class(sc, recv) {
                    if let Some(sig) = self.classes.get(&cls).and_then(|m| m.methods.get(name)) {
                        return nullable_if_safe(self.method_ret(sc, recv, sig, args), *safe);
                    }
                }
                nullable_if_safe(self.long_member_ret(sc, recv, name, args), *safe)
            }
            Expr::Elvis { left, right } => {
                let lt = self.infer(sc, left);
                if matches!(**right, Expr::Throw(_) | Expr::Jump(_)) {
                    return lt;
                }
                let rt = self.infer(sc, right);
                if lt == rt {
                    lt
                } else {
                    Type::Unknown
                }
            }
            Expr::NotNull(inner) => self.infer(sc, inner),
            Expr::If(ie) => {
                // Each branch is inferred under the smart casts its lowering
                // applies, so the two agree on the result's width.
                let branch = |then: bool, body: &[Stmt]| {
                    let casts = smart_casts(sc, &ie.cond, then);
                    let last = body.last();
                    if casts.is_empty() {
                        return last.map(|s| self.infer_stmt(sc, s)).unwrap_or(Type::Unit);
                    }
                    let mut narrowed = sc.clone();
                    narrowed.narrow_all(&casts);
                    last.map(|s| self.infer_stmt(&narrowed, s))
                        .unwrap_or(Type::Unit)
                };
                let tt = branch(true, &ie.then);
                match &ie.els {
                    Some(els) => {
                        let et = branch(false, els);
                        if tt == et {
                            tt
                        } else {
                            Type::Unknown
                        }
                    }
                    None => Type::Unit,
                }
            }
            // `when`'s result type isn't statically joined here (arms can be
            // heterogeneous); leave it `Unknown` so display routes through the
            // generic coercion, which is correct for the common Int/String cases.
            Expr::When(_) => Type::Unknown,
            // A `try`'s value is the body's or a handler's; joining them keeps
            // `val n = try { f() } catch (e: Exception) { 0 }` integral, which is
            // what decides whether a later `/` truncates.
            Expr::Try(t) => {
                let bt = t
                    .body
                    .last()
                    .map(|s| self.infer_stmt(sc, s))
                    .unwrap_or(Type::Unit);
                let mut joined = Some(bt);
                for arm in &t.catches {
                    let at = arm
                        .body
                        .last()
                        .map(|s| self.infer_stmt(sc, s))
                        .unwrap_or(Type::Unit);
                    joined = Some(join_ty(joined, at));
                }
                joined.unwrap_or(Type::Unit)
            }
            // `throw` is Kotlin's `Nothing`: it has no value to type.
            Expr::Jump(_) => Type::Unknown,
            Expr::Throw(_) => Type::Unknown,
        }
    }

    fn infer_stmt(&self, sc: &Scope, s: &Stmt) -> Type {
        match &s.kind {
            StmtKind::Expr(e) => self.infer(sc, e),
            StmtKind::If(ie) => self.infer(sc, &Expr::If(ie.clone())),
            StmtKind::When(w) => self.infer(sc, &Expr::When(w.clone())),
            _ => Type::Unit,
        }
    }

    /// The static element type of `recv[i]`.
    ///
    /// A `String` indexes to a `Char`, and the primitive array factories carry
    /// their element type in their name — which is what makes `ia[0] + 1` wrap
    /// at 32 bits and `ia[0] / 2` divide as integers. A `List`/`Map`/`Array`
    /// element can be anything, so it stays `Unknown` and skips both.
    fn index_elem_ty(&self, sc: &Scope, recv: &Expr) -> Type {
        if self.infer(sc, recv).is_str() {
            return Type::Char;
        }
        match self.infer_class(sc, recv).as_deref() {
            Some("IntArray") => Type::Int,
            Some("ShortArray") => Type::Short,
            Some("ByteArray") => Type::Byte,
            Some("LongArray") => Type::Long,
            Some("DoubleArray") => Type::Double,
            Some("FloatArray") => Type::Float,
            Some("CharArray") => Type::Char,
            Some("BooleanArray") => Type::Boolean,
            // `m[k]` on a `Map<K, V>` is a `V?` — the value type, which is
            // what `m[k]!! + 1` takes its width from.
            Some(c) if is_map_class(c) => nullable_if_safe(self.map_kv(sc, recv).1, true),
            // `xs[i]` is one element, so it has the receiver's element type.
            _ => self.infer_elem(sc, recv),
        }
    }

    /// The class/container name of an expression's value, when statically known:
    /// The static ELEMENT type of a sequence-valued expression — what a lambda
    /// over it, or a `for` variable bound to it, receives. `Unknown` when the
    /// frontend cannot see the elements.
    ///
    /// This is the static answer to a question that has no runtime one: every
    /// Kotlin integer is one `i64` at run time, so an `Int` element and a `Long`
    /// element are indistinguishable once inside a lambda — but Kotlin decides
    /// arithmetic width from the STATIC type, and that type is written right
    /// there in the receiver. Reading it here is what lets the per-site 32-bit
    /// narrowing fire inside a lambda instead of conservatively keeping 64 bits.
    ///
    /// Deliberately NOT covered: `map`/`flatMap`, whose element type is the
    /// lambda's return type and would need the lambda lowered first, and any
    /// receiver reached through a function return. Those keep `Unknown` and the
    /// conservative width.
    /// The CLASS of what iterating `e` yields, where the expression names it.
    ///
    /// [`Compiler::infer_elem`] answers the coarse type, which is `Obj` for every
    /// class alike; a `for` variable needs the class itself, or a property read
    /// on it (`for (c in Color.values()) c.rgb`) has no declared type and its
    /// arithmetic would not narrow — `rgb / 2` would divide as `Double`.
    fn infer_elem_class(&self, sc: &Scope, e: &Expr) -> Option<String> {
        match e {
            // `E.values()` / `E.entries` yield `E`. Both are synthesized by the
            // enum lowering onto the companion, so neither carries a declared
            // element type of its own.
            Expr::MethodCall { recv, name, .. } if name == "values" => match &**recv {
                Expr::Var(cls) if self.classes.get(cls).is_some_and(|m| m.is_enum) => {
                    Some(cls.clone())
                }
                _ => None,
            },
            Expr::Member { recv, name, .. } if name == "entries" => match &**recv {
                Expr::Var(cls) if self.classes.get(cls).is_some_and(|m| m.is_enum) => {
                    Some(cls.clone())
                }
                _ => None,
            },
            // A literal collection whose elements agree on a class.
            Expr::Call { name, args, .. }
                if matches!(
                    name.as_str(),
                    "listOf"
                        | "setOf"
                        | "mutableListOf"
                        | "mutableSetOf"
                        | "arrayOf"
                        | "listOfNotNull"
                        | "sequenceOf"
                ) =>
            {
                let mut it = args.iter().map(|a| self.infer_class(sc, a));
                let first = it.next().flatten()?;
                it.all(|c| c.as_deref() == Some(first.as_str()))
                    .then_some(first)
            }
            // The members that re-emit their receiver's own elements.
            Expr::MethodCall { recv, name, .. }
                if matches!(
                    name.as_str(),
                    "filter"
                        | "filterNot"
                        | "sorted"
                        | "sortedDescending"
                        | "sortedBy"
                        | "sortedByDescending"
                        | "sortedWith"
                        | "reversed"
                        | "take"
                        | "takeLast"
                        | "drop"
                        | "dropLast"
                        | "distinct"
                        | "toList"
                        | "toMutableList"
                        | "toSet"
                ) =>
            {
                self.infer_elem_class(sc, recv)
            }
            _ => None,
        }
    }

    fn infer_elem(&self, sc: &Scope, e: &Expr) -> Type {
        match e {
            // `mutableListOf<Long>()` / `ArrayDeque<Long>()`: the written type
            // argument IS the element type.
            Expr::Call { name, args, .. } if name == REIFY_CALL && args.len() == 2 => {
                match (reify_arg_name(&args[0]), &args[1]) {
                    (Some(t), Expr::Call { name: inner, .. }) if element_typed_builder(inner) => {
                        Type::from_name(&t)
                    }
                    _ => self.infer_elem(sc, &args[1]),
                }
            }
            // A binding whose initializer did not show its elements may still
            // have them written in its annotation — `fun f(xs: List<Int>)`.
            Expr::Var(n) => match sc.elem_of(n) {
                Type::Unknown => annotated_elem(sc.class_of(n).as_deref(), &sc.type_args_of(n)),
                t => t,
            },
            // A range's elements are its endpoints' type: `Int`, or `Char` for
            // `'a'..'e'`.
            Expr::Range { start, end, .. } => match (self.infer(sc, start), self.infer(sc, end)) {
                (Type::Char, _) => Type::Char,
                (Type::Long, _) | (_, Type::Long) => Type::Long,
                _ => Type::Int,
            },
            Expr::Step { recv, .. } => self.infer_elem(sc, recv),
            // A map's `keys` and `values` hold its key and value type
            // arguments, written or inferred from its `k to v` pairs.
            Expr::Member { recv, name, .. } if name == "keys" || name == "values" => {
                let map = self.gen_ty(sc, recv);
                let is_map = map.class.as_deref().is_some_and(|c| c.ends_with("Map"));
                match &map.args[..] {
                    [k, v] if is_map => {
                        if name == "keys" {
                            k.ty
                        } else {
                            v.ty
                        }
                    }
                    _ => Type::Unknown,
                }
            }
            Expr::Call { name, args, .. } => match name.as_str() {
                "listOf" | "setOf" | "mutableListOf" | "mutableSetOf" | "arrayOf"
                | "listOfNotNull" | "sequenceOf" => {
                    elem_of_args(&args.iter().map(|a| self.infer(sc, a)).collect::<Vec<_>>())
                }
                // `generateSequence(seed) { … }` yields the seed's type: the
                // step takes and answers a `T`.
                "generateSequence" if args.len() == 2 => match self.infer(sc, &args[0]) {
                    t @ (Type::Int | Type::Long | Type::Double | Type::Float | Type::Char) => t,
                    _ => Type::Unknown,
                },
                "intArrayOf" | "IntArray" => Type::Int,
                "shortArrayOf" | "ShortArray" => Type::Short,
                "byteArrayOf" | "ByteArray" => Type::Byte,
                "longArrayOf" | "LongArray" => Type::Long,
                // `LongRange(a, b)` / `IntRange(a, b)` — the constructor spellings.
                "LongRange" if args.len() == 2 => Type::Long,
                "IntRange" if args.len() == 2 => Type::Int,
                "doubleArrayOf" | "DoubleArray" => Type::Double,
                "floatArrayOf" | "FloatArray" => Type::Float,
                "charArrayOf" | "CharArray" => Type::Char,
                "booleanArrayOf" | "BooleanArray" => Type::Boolean,
                // `List(n) { i -> … }` and its siblings hold what the lambda answers.
                "List" | "MutableList" | "Array" if args.len() == 2 => {
                    self.infer_lambda_result(sc, &args[1], &[(Type::Int, Type::Unknown)])
                }
                _ => Type::Unknown,
            },
            // The members that re-emit their receiver's own elements. `sorted`
            // and friends reorder, `filter`/`take`/`drop` select — none of them
            // changes what an element IS.
            Expr::MethodCall {
                recv, name, args, ..
            } => match name.as_str() {
                "filter" | "filterNot" | "filterIndexed" | "filterNotNull" | "sorted"
                | "sortedDescending" | "sortedBy" | "sortedByDescending" | "sortedWith"
                | "reversed" | "asReversed" | "take" | "takeLast" | "takeWhile" | "drop"
                | "takeLastWhile" | "dropLastWhile" | "dropLast" | "dropWhile" | "distinct"
                | "toList" | "toMutableList" | "toSet" | "toMutableSet" | "shuffled" | "slice"
                | "subList" | "plus" | "minus" | "union" | "intersect" | "subtract"
                | "asSequence" | "asIterable" | "constrainOnce" | "onEach" | "asList"
                | "toTypedArray" | "copyOf" | "sliceArray" => self.infer_elem(sc, recv),
                // A transform's elements are what its lambda answers.
                "map" | "mapNotNull" | "mapIndexed" if args.len() == 1 => {
                    let elem = self.infer_elem(sc, recv);
                    let hint = self.hof_param_types(sc, recv, name, elem, &[]);
                    self.infer_lambda_result(sc, &args[0], &hint)
                }
                _ => Type::Unknown,
            },
            _ => Type::Unknown,
        }
    }

    /// The parameter types a collection HOF hands its lambda, given the
    /// receiver's element type and the leading value arguments. Anything not
    /// listed takes the element type for a single parameter, which is the shape
    /// of nearly every `Iterable` member.
    fn hof_param_types(
        &self,
        sc: &Scope,
        recv: &Expr,
        name: &str,
        elem: Type,
        extras: &[Expr],
    ) -> Vec<(Type, Type)> {
        let first_extra = || extras.first().map(|e| self.infer(sc, e));
        // What an ELEMENT's own elements are, for a lambda that goes one level
        // deeper (`listOf(listOf(1)).map { l -> l.map { … } }`).
        let inner = self.infer_inner_elem(sc, recv);
        let one = |t: Type| vec![(t, inner)];
        match name {
            // `fold(initial) { acc, e }` — the accumulator starts at the
            // initial value's type and, for the fold to be well-typed, stays
            // there.
            "fold" => vec![
                (first_extra().unwrap_or(Type::Unknown), Type::Unknown),
                (elem, inner),
            ],
            "reduce" | "reduceOrNull" => vec![(elem, inner), (elem, inner)],
            // The index-first pairs.
            "mapIndexed" | "filterIndexed" | "forEachIndexed" | "mapIndexedNotNull" => {
                vec![(Type::Int, Type::Unknown), (elem, inner)]
            }
            // The indexed folds: the position first, then the plain form's
            // accumulator and element in their usual order.
            "foldIndexed" | "runningFoldIndexed" | "scanIndexed" => vec![
                (Type::Int, Type::Unknown),
                (first_extra().unwrap_or(Type::Unknown), Type::Unknown),
                (elem, inner),
            ],
            "foldRightIndexed" => vec![
                (Type::Int, Type::Unknown),
                (elem, inner),
                (first_extra().unwrap_or(Type::Unknown), Type::Unknown),
            ],
            "reduceIndexed"
            | "reduceIndexedOrNull"
            | "runningReduceIndexed"
            | "reduceRightIndexed"
            | "reduceRightIndexedOrNull" => {
                vec![(Type::Int, Type::Unknown), (elem, inner), (elem, inner)]
            }
            // `zip(other) { a, b }` — one element from each side.
            "zip" => vec![
                (elem, inner),
                (
                    extras
                        .first()
                        .map(|e| self.infer_elem(sc, e))
                        .unwrap_or(Type::Unknown),
                    Type::Unknown,
                ),
            ],
            // `sortedWith(comparator)`'s lambda compares two elements, and so do
            // `maxWithOrNull`/`minWithOrNull`'s — all three take a COMPARATOR
            // rather than a selector.
            "sortedWith" | "sortWith" | "maxWithOrNull" | "minWithOrNull" => {
                vec![(elem, inner), (elem, inner)]
            }
            // These hand the lambda a GROUP of the receiver's elements, so the
            // group's ELEMENT type is the receiver's element type.
            "chunked" | "windowed" => vec![(Type::Obj, elem)],
            // `getOrElse` hands an index and `mapValues`/`mapKeys` an entry —
            // neither is the element type, so neither is hinted.
            "getOrElse" | "elementAtOrElse" | "mapValues" | "mapKeys" => Vec::new(),
            _ => one(elem),
        }
    }

    /// The element type of this sequence's ELEMENTS — one level further than
    /// [`Compiler::infer_elem`]. Only a literal spells it out; a sequence
    /// reached through a name keeps a single element type, so a nested list
    /// bound to a `val` answers `Unknown`.
    fn infer_inner_elem(&self, sc: &Scope, e: &Expr) -> Type {
        match e {
            Expr::Call { name, args, .. }
                if matches!(
                    name.as_str(),
                    "listOf" | "setOf" | "mutableListOf" | "mutableSetOf" | "arrayOf"
                ) =>
            {
                elem_of_args(
                    &args
                        .iter()
                        .map(|a| self.infer_elem(sc, a))
                        .collect::<Vec<_>>(),
                )
            }
            _ => Type::Unknown,
        }
    }

    /// a bound variable's class, a constructor call, `this`, a class-typed
    /// function return, or a class-typed property/method result. Drives method
    /// dispatch and property typing.
    /// The declared return type of the supertype implementation that
    /// `super.m()` / `super<T>.m()` resolves to, by the same owner rule
    /// [`Compiler::compile_super_call`] emits with.
    ///
    /// `infer` must agree with what the emitter produces for the node. Without
    /// this a `super` call inferred `Unknown`, so `super<Left>.pick() +
    /// super<Right>.pick()` on two `String`-returning members compiled as
    /// ARITHMETIC rather than concatenation. That went unnoticed because
    /// fusevm's `Op::Add` concatenates two strings anyway — until a genuinely
    /// `Int` operand joined the expression, which earned the whole thing the
    /// 32-bit narrowing and coerced the built string to `0`.
    fn super_ret(&self, qualifier: Option<&str>, name: &str) -> Option<Type> {
        let meta = self.classes.get(self.cur_class.as_ref()?)?;
        let owner = match qualifier {
            Some(t) => t.to_string(),
            None => meta.mro[1..]
                .iter()
                .find(|a| {
                    self.classes
                        .get(*a)
                        .is_some_and(|m| m.own_methods.contains(name))
                })
                .cloned()?,
        };
        self.classes
            .get(&owner)
            .and_then(|m| m.methods.get(name))
            .map(|s| s.ret)
    }

    /// Whether `e`'s static class declares the operator-convention method
    /// `name` — `operator fun plus`, `contains`, `get`, `compareTo`, …
    ///
    /// `ClassMeta::methods` is flattened over the MRO, so a convention a
    /// supertype declares counts for the subclass, as it does in Kotlin. The
    /// built-in collection tags [`Compiler::infer_class`] also answers
    /// (`"List"`, `"Map"`, …) are not user classes and never match here; they
    /// reach their conventions through the runtime dispatch instead.
    /// The type a call to `sig` yields, resolving a type-variable result from
    /// the argument that supplies the type argument (see
    /// [`crate::ast::FunDecl::ret_type_param_of`]).
    ///
    /// Both the emitter and [`Compiler::infer`] go through this, because they
    /// must agree on the result's width: the emitter's answer decides whether
    /// `-id(x)` narrows to 32 bits, and `infer`'s decides whether `id(a) + id(b)`
    /// does.
    ///
    /// A NAMED argument is not resolved — `f(b = 1, a = "x")` does not carry its
    /// types positionally, and guessing from the wrong one would be worse than
    /// leaving the call untyped.
    fn call_ret(&self, sc: &Scope, sig: &FnSig, args: &[Expr]) -> Type {
        if sig.ret != Type::Unknown {
            return sig.ret;
        }
        match sig.ret_type_param_of {
            Some(i) if i < args.len() && !args.iter().any(|a| matches!(a, Expr::Named { .. })) => {
                self.infer(sc, &args[i])
            }
            _ => sig.ret,
        }
    }

    /// The type a call to METHOD `sig` on `recv` yields.
    ///
    /// A type-variable result is resolved from the receiver's type argument
    /// first (`Box(65536).get()` is an `Int` because `Box(65536)` fixed `T`),
    /// then from the argument that carries the variable, exactly as
    /// [`Compiler::call_ret`] does for a free function. The receiver comes first
    /// because a method's own `<T>` list shadows nothing: a variable that
    /// resolves both ways resolves to the same type either way, and the receiver
    /// is the only source when the method takes no arguments.
    fn method_ret(&self, sc: &Scope, recv: &Expr, sig: &FnSig, args: &[Expr]) -> Type {
        if sig.ret != Type::Unknown {
            return sig.ret;
        }
        if let Some(k) = sig.ret_class_type_param_of {
            let t = self.type_arg_at(sc, recv, k).ty;
            if t != Type::Unknown {
                return t;
            }
        }
        self.call_ret(sc, sig, args)
    }

    /// The `k`th type argument of `recv`'s class, or the unknown join when the
    /// receiver's instantiation could not be resolved.
    fn type_arg_at(&self, sc: &Scope, recv: &Expr, k: usize) -> TypeArg {
        self.gen_ty(sc, recv)
            .args
            .get(k)
            .cloned()
            .unwrap_or_else(TypeArg::unknown)
    }

    /// The full generic type of `e` — its coarse type, its class, and the type
    /// arguments that class was instantiated with.
    ///
    /// This is [`Compiler::infer`] plus the type arguments, and it exists
    /// because a type VARIABLE has no width of its own: the width belongs to the
    /// instantiation, and only a walk back to the construction site can find it.
    ///
    /// The walk terminates because every recursive step moves to a strictly
    /// smaller expression (a receiver or an argument), and the fallback below
    /// re-enters `infer`/`infer_class` on `e` only for the node kinds
    /// [`Compiler::gen_ty_generic`] does NOT handle — so `infer`'s own member
    /// rules, which call back in on the RECEIVER, cannot cycle.
    fn gen_ty(&self, sc: &Scope, e: &Expr) -> TypeArg {
        if let Some(t) = self.gen_ty_generic(sc, e) {
            return t;
        }
        TypeArg::plain(self.infer(sc, e), self.infer_class(sc, e))
    }

    /// The type-argument-carrying cases of [`Compiler::gen_ty`]: a binding that
    /// holds a generic instance, a construction, and a read of a type-variable
    /// member. `None` for everything else, which the caller answers from the
    /// ordinary coarse inference.
    fn gen_ty_generic(&self, sc: &Scope, e: &Expr) -> Option<TypeArg> {
        match e {
            Expr::Var(n) => {
                let args = sc.type_args_of(n);
                if !args.is_empty() {
                    return Some(TypeArg {
                        ty: sc.ty(n),
                        class: sc.class_of(n),
                        args,
                    });
                }
                // A top-level property, whose annotation is the only place its
                // arguments were ever written (`val b: Box<Int> = mk()`). Only
                // consulted when the name is not a local, so a shadowing binding
                // still answers for itself.
                if sc.slot(n).is_some() {
                    return None;
                }
                let g = self.globals.get(n)?;
                Some(TypeArg {
                    ty: g.ty,
                    class: g.class.clone(),
                    args: nonempty(g.type_args.clone())?,
                })
            }
            // `mutableMapOf<Long, Long>()` / `ArrayDeque<Long>()`: the written
            // type arguments of a stdlib collection builder.
            Expr::Call { name, args, .. } if name == REIFY_CALL && args.len() == 2 => {
                let Expr::Call { name: inner, .. } = &args[1] else {
                    return None;
                };
                if !element_typed_builder(inner) && !map_builder(inner) {
                    return None;
                }
                let targs = reify_arg_list(&args[0])
                    .iter()
                    .map(|n| match Type::from_name(n) {
                        Type::Unknown if self.classes.contains_key(n) => {
                            TypeArg::plain(Type::Obj, Some(n.clone()))
                        }
                        t => TypeArg::plain(t, None),
                    })
                    .collect();
                Some(TypeArg {
                    ty: Type::Obj,
                    class: self.infer_class(sc, &args[1]),
                    args: targs,
                })
            }
            // `mutableMapOf(1L to 2L)`: the pairs' agreeing key and value types.
            Expr::Call { name, args, .. }
                if map_builder(name)
                    && !args.is_empty()
                    && args.iter().all(|a| matches!(a, Expr::Pair { .. })) =>
            {
                let part = |second: bool| {
                    let types: Vec<Type> = args
                        .iter()
                        .map(|a| match a {
                            Expr::Pair { first, second: s } => {
                                self.infer(sc, if second { s } else { first })
                            }
                            _ => Type::Unknown,
                        })
                        .collect();
                    TypeArg::plain(elem_of_args(&types), None)
                };
                Some(TypeArg {
                    ty: Type::Obj,
                    class: self.infer_class(sc, e),
                    args: vec![part(false), part(true)],
                })
            }
            Expr::Call { name, args, .. } if self.classes.contains_key(name) => Some(TypeArg {
                ty: Type::Obj,
                class: Some(name.clone()),
                args: self.ctor_type_args(sc, name, args),
            }),
            // A call to a user function whose RETURN annotation wrote its type
            // arguments: `fun mk(): Box<Int>` makes `mk().v * 2000000000` `Int`
            // arithmetic, with nothing at the call site to say so.
            Expr::Call { name, args, .. } => {
                let ov = self.select_overload(sc, name, args).map(|(_, s)| s);
                let sig = self
                    .local_sigs
                    .get(name)
                    .or_else(|| self.top_level_sig(sc, name))
                    .or(ov.as_ref())?;
                Some(TypeArg {
                    ty: sig.ret,
                    class: sig.ret_class.clone(),
                    args: nonempty(sig.ret_type_args.clone())?,
                })
            }
            // A stored `T`-typed property, a property whose annotation wrote its
            // arguments, or a computed one — the zero-argument method a
            // `val d: T get() = …` lowers to.
            Expr::Member { recv, name, .. } => {
                if let Some(p) = self.member_prop(sc, recv, name) {
                    if let Some(k) = p.type_param_of {
                        return Some(self.type_arg_at(sc, recv, k));
                    }
                    if !p.type_args.is_empty() {
                        return Some(TypeArg {
                            ty: p.ty,
                            class: p.class.clone(),
                            args: p.type_args.clone(),
                        });
                    }
                }
                let cls = self.infer_class(sc, recv)?;
                let sig = self.classes.get(&cls)?.methods.get(name)?;
                if sig.arity != 0 {
                    return None;
                }
                self.generic_result(sc, recv, sig, &[])
            }
            Expr::MethodCall {
                recv, name, args, ..
            } => {
                // Only a method the receiver's own class declares — an
                // extension or a stdlib member reaches none of this.
                let cls = self.infer_class(sc, recv)?;
                let sig = self.classes.get(&cls)?.methods.get(name)?;
                self.generic_result(sc, recv, sig, args)
            }
            // `x as Box<Int>` — the JVM erases the argument, but the cast's
            // STATIC type is what the width downstream is read off.
            Expr::As {
                ty,
                type_args,
                safe: false,
                ..
            } if !type_args.is_empty() => Some(TypeArg {
                ty: Type::Obj,
                class: Some(ty.clone()),
                args: type_args.clone(),
            }),
            _ => None,
        }
    }

    /// The generic type a call to `sig` on `recv` yields, from whichever of the
    /// three sources named it: the arguments the return annotation WROTE, the
    /// receiver's type argument for a `T`-typed result, or the argument that
    /// carries the result's type variable.
    ///
    /// The written annotation comes first because it is the only one that is
    /// concrete on its own; the other two are positional and resolve to
    /// `Unknown` wherever the instantiation could not be traced.
    fn generic_result(
        &self,
        sc: &Scope,
        recv: &Expr,
        sig: &FnSig,
        args: &[Expr],
    ) -> Option<TypeArg> {
        if !sig.ret_type_args.is_empty() {
            return Some(TypeArg {
                ty: sig.ret,
                class: sig.ret_class.clone(),
                args: sig.ret_type_args.clone(),
            });
        }
        if sig.ret != Type::Unknown {
            return None;
        }
        if let Some(k) = sig.ret_class_type_param_of {
            let t = self.type_arg_at(sc, recv, k);
            if t.ty != Type::Unknown {
                return Some(t);
            }
        }
        // A type variable the ARGUMENTS supply, the shape `Compiler::call_ret`
        // resolves for a free function.
        let i = sig.ret_type_param_of?;
        let a = args.get(i)?;
        if args.iter().any(|a| matches!(a, Expr::Named { .. })) {
            return None;
        }
        Some(self.gen_ty(sc, a))
    }

    /// The stored property `name` of `recv`'s class, or `None` when the
    /// receiver's class is not known or declares no such property.
    fn member_prop(&self, sc: &Scope, recv: &Expr, name: &str) -> Option<&PropMeta> {
        let cls = self.infer_class(sc, recv)?;
        self.classes.get(&cls)?.prop(name)
    }

    /// The type arguments a construction site `Class(args)` fixes, by matching
    /// each argument against the type variable its constructor parameter was
    /// declared with.
    ///
    /// The parameter list matched is the one [`Compiler::select_ctor`] answers,
    /// so a call that runs a SECONDARY constructor reads its type argument off
    /// that constructor's parameters rather than off the primary's — the two
    /// need not agree on what any position means, and asking the selector is the
    /// only way to know which is which.
    ///
    /// Otherwise deliberately conservative — an unresolved position stays
    /// `Unknown`, which is what the frontend answered for every position before
    /// this existed:
    ///
    /// * NAMED arguments defeat the positional match, exactly as they do in
    ///   [`Compiler::call_ret`].
    /// * Two parameters naming the same variable must agree on the type they
    ///   supply; Kotlin would infer their common supertype, which the coarse
    ///   type system cannot name.
    fn ctor_type_args(&self, sc: &Scope, class: &str, args: &[Expr]) -> Vec<TypeArg> {
        let Some(meta) = self.classes.get(class) else {
            return Vec::new();
        };
        if meta.type_param_count == 0 {
            return Vec::new();
        }
        let mut out = vec![TypeArg::unknown(); meta.type_param_count];
        if args.iter().any(|a| matches!(a, Expr::Named { .. })) {
            return out;
        }
        let (_, params) = self.select_ctor(sc, meta, args);
        let mut seen = vec![false; meta.type_param_count];
        for (p, a) in params.iter().zip(args) {
            let Some(k) = p.type_param_of.filter(|k| *k < out.len()) else {
                continue;
            };
            let t = self.gen_ty(sc, a);
            if seen[k] && out[k] != t {
                out[k] = TypeArg::unknown();
                continue;
            }
            seen[k] = true;
            out[k] = t;
        }
        out
    }

    fn declares_operator(&self, sc: &Scope, e: &Expr, name: &str) -> bool {
        self.infer_class(sc, e)
            .and_then(|c| self.classes.get(&c))
            .is_some_and(|m| {
                m.methods.contains_key(name)
                    // Every enum inherits `Comparable<E>.compareTo` from `Enum`,
                    // ordering by `ordinal`. The member is real but has no
                    // declaration to find here — it is implemented host-side for
                    // every enum at once — so the convention is recognized by the
                    // kind rather than by a method table entry.
                    || (m.is_enum && name == "compareTo")
            })
            || self.declares_ext_operator(sc, e, name)
    }

    /// Whether an `operator fun T.plus(…)`-style EXTENSION supplies the
    /// convention for `e`'s static type — `operator fun Node.plus(o: Node)`
    /// makes `a + b` call it, and `operator fun String.times(n: Int)` makes
    /// `"ab" * 3` call it.
    ///
    /// A member always wins over an extension, so a primitive receiver (whose
    /// arithmetic is all members) never takes one, and neither does a `String`
    /// convention `String` itself declares. A user class's own member is
    /// checked by the caller first.
    fn declares_ext_operator(&self, sc: &Scope, e: &Expr, name: &str) -> bool {
        let Some(tn) = self.recv_type_name(sc, e) else {
            return false;
        };
        if is_primitive_type_name(&tn) || builtin_binary_member(&tn, name) {
            return false;
        }
        if tn != "String" && !self.classes.contains_key(&tn) {
            return false;
        }
        let own = std::iter::once(tn.clone());
        let ancestors = self
            .classes
            .get(&tn)
            .map(|m| m.mro.clone())
            .unwrap_or_default();
        own.chain(ancestors)
            .any(|t| self.extensions.contains_key(&(t, name.to_string())))
    }

    /// Emit the trailing iteration-order spec a `Set`/`Map` builder passes to
    /// its host builtin — see [`COLL_HASH`].
    ///
    /// The JVM class the builder names decides how the result ITERATES, and
    /// only the call site knows it: every one of them lands in the same
    /// `HeapObj::Map`/`Set`. `HashMap()` and `HashMap(other)` differ too, and a
    /// runtime look at the arguments cannot separate them from `hashMapOf` —
    /// `hashSetOf(listOf(1))` is a set holding a list, not a copy of one.
    fn emit_coll_spec(&mut self, name: &str, argc: usize) {
        let order = match name {
            "hashSetOf" | "HashSet" | "hashMapOf" | "HashMap" => COLL_HASH,
            "sortedSetOf" | "TreeSet" | "sortedMapOf" | "TreeMap" => COLL_SORTED,
            _ => 0,
        };
        // The JVM constructors take a collection to copy, or nothing at all.
        // The Kotlin builders take their elements.
        let ctor = matches!(
            name,
            "HashSet" | "LinkedHashSet" | "TreeSet" | "HashMap" | "LinkedHashMap" | "TreeMap"
        );
        // The read-only literal builders, whose result collapses onto
        // `EmptySet`/`SingletonSet` at the two small sizes — see
        // [`COLL_LITERAL`].
        let literal = if matches!(name, "setOf" | "mapOf" | "emptySet" | "emptyMap") {
            COLL_LITERAL
        } else {
            0
        };
        let shape = match (ctor, argc) {
            // Both the JVM constructor and the Kotlin builder have a NO-ARGUMENT
            // overload that is the plain `HashMap()`/`HashSet()`, and so starts
            // from Java's default 16-bucket table. Only the vararg builder sizes
            // its table to what it was handed: `hashMapOf()` is `HashMap()`
            // while `hashMapOf(a, b)` is `HashMap(mapCapacity(2))`. Reading the
            // empty builder as a SIZED table of `mapCapacity(0)` — one bucket —
            // gave a filled-afterwards `hashMapOf<String, Int>()` a different
            // mask and so a different printed order from the reference.
            (_, 0) => COLL_DEFAULT_CAP,
            (true, _) => COLL_COPY,
            _ => 0,
        };
        self.b
            .emit(Op::LoadInt(i64::from(order | shape | literal)), 0);
    }

    /// Emit the runtime operator-convention dispatch for a heap receiver whose
    /// class the frontend could not name — a `List`/`Set`/`Map`/range.
    /// Stack: `[lhs, rhs, nameStr]`; see [`KT_OPER_VM`].
    fn emit_operator_call(
        &mut self,
        sc: &mut Scope,
        l: &Expr,
        r: &Expr,
        name: &str,
    ) -> Result<(), String> {
        // An operand that is a collection takes its element in an erased position:
        // `xs - 1L` removes a boxed `Long`. An untyped left operand may be a user
        // class whose `operator` declares a `Long` parameter, which wants the bare value.
        let coll = self.infer(sc, l) == Type::Obj
            || matches!(
                self.infer_class(sc, l).as_deref(),
                Some("List" | "Set" | "Map")
            );
        self.compile_expr(sc, l)?;
        if coll {
            // `xs += 3` on a `MutableList<Long>` adds the `Long` `3`.
            let r = &self.as_long_if(sc, r, self.infer_elem(sc, l));
            self.compile_erased(sc, r)?;
        } else {
            self.compile_expr(sc, r)?;
        }
        let n = self.b.add_constant(Value::str(name));
        self.b.emit(Op::LoadConst(n), 0);
        self.b.emit(Op::CallBuiltin(KT_OPER_VM, 3), 0);
        Ok(())
    }

    /// Whether `recv.name` is a property of function type on a user class that
    /// declares no method of that name — so `recv.name()` invokes the value.
    fn is_fn_prop(&self, sc: &Scope, recv: &Expr, name: &str) -> bool {
        self.infer_class(sc, recv)
            .and_then(|c| self.classes.get(&c))
            .is_some_and(|m| {
                !m.methods.contains_key(name)
                    && m.prop(name)
                        .is_some_and(|p| p.class.as_deref() == Some("Function"))
            })
    }

    /// The unsigned type (`UByte`/`UShort`/`UInt`/`ULong`) of `e`, when its
    /// static type is one: an unsigned literal, a conversion to one, a binding
    /// of one, a companion constant, or arithmetic and bitwise members over
    /// one. `UByte`/`UShort` arithmetic is `UInt`, and either side `ULong`
    /// makes it `ULong`, as in Kotlin.
    fn unsigned_class(&self, sc: &Scope, e: &Expr) -> Option<&'static str> {
        let named = |n: &str| {
            ["UByte", "UShort", "UInt", "ULong"]
                .into_iter()
                .find(|u| *u == n)
        };
        let promote = |a: Option<&'static str>, b: Option<&'static str>| {
            if a == Some("ULong") || b == Some("ULong") {
                Some("ULong")
            } else {
                a.or(b).map(|_| "UInt")
            }
        };
        match e {
            Expr::Call { name, args, .. } if name == UNSIGNED_LIT => match args.get(1) {
                Some(Expr::Str(parts)) => match parts.as_slice() {
                    [StrExpr::Text(k)] => named(k),
                    _ => None,
                },
                _ => None,
            },
            Expr::Var(n) => sc.class_of(n).as_deref().and_then(named),
            Expr::Member { recv, name, .. } => match &**recv {
                Expr::Var(t) if matches!(name.as_str(), "MIN_VALUE" | "MAX_VALUE") => named(t),
                _ => None,
            },
            Expr::MethodCall {
                recv, name, args, ..
            } => {
                if let Some(k) = name.strip_prefix("to").and_then(named) {
                    return Some(k);
                }
                let own = self.unsigned_class(sc, recv)?;
                match name.as_str() {
                    "plus" | "minus" | "times" | "div" | "rem" | "floorDiv" | "mod" => promote(
                        Some(own),
                        args.first().and_then(|a| self.unsigned_class(sc, a)),
                    ),
                    "and" | "or" | "xor" | "inv" | "inc" | "dec" | "shl" | "shr"
                    | "coerceAtLeast" | "coerceAtMost" | "coerceIn" => Some(own),
                    _ => None,
                }
            }
            Expr::Binary {
                op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod,
                l,
                r,
            } => promote(self.unsigned_class(sc, l), self.unsigned_class(sc, r)),
            _ => None,
        }
    }

    /// Whether `e` is statically a `java.math.BigInteger`: one built by the
    /// lowered constructors (see `lower_big_integer`) or Kotlin's
    /// `toBigInteger` extensions, a binding or declared value of that class,
    /// or a member or operator of one that answers another.
    fn is_big(&self, sc: &Scope, e: &Expr) -> bool {
        match e {
            Expr::Var(n) => sc.class_of(n).as_deref() == Some("BigInteger"),
            Expr::MethodCall { recv, name, .. } => {
                matches!(
                    name.as_str(),
                    "#bigParse" | "#bigOf" | "toBigInteger" | "toBigIntegerOrNull"
                ) || (self.is_big(sc, recv)
                    && matches!(
                        name.as_str(),
                        "add"
                            | "subtract"
                            | "multiply"
                            | "divide"
                            | "remainder"
                            | "mod"
                            | "modPow"
                            | "modInverse"
                            | "pow"
                            | "gcd"
                            | "min"
                            | "max"
                            | "negate"
                            | "abs"
                            | "not"
                            | "and"
                            | "or"
                            | "xor"
                            | "andNot"
                            | "inv"
                            | "shiftLeft"
                            | "shiftRight"
                            | "shl"
                            | "shr"
                            | "sqrt"
                            | "plus"
                            | "minus"
                            | "times"
                            | "div"
                            | "rem"
                            | "unaryMinus"
                            | "unaryPlus"
                            | "inc"
                            | "dec"
                    ))
            }
            Expr::Binary {
                op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod,
                l,
                ..
            } => self.is_big(sc, l),
            Expr::Unary { op: UnOp::Neg, expr } => self.is_big(sc, expr),
            _ => false,
        }
    }

    fn infer_class(&self, sc: &Scope, e: &Expr) -> Option<String> {
        if let Some(k) = self.unsigned_class(sc, e) {
            return Some(k.to_string());
        }
        if self.is_big(sc, e) {
            return Some("BigInteger".to_string());
        }
        match e {
            // The class half of the nested-class rewrite `infer` mirrors above.
            Expr::MethodCall { recv, name, .. } if self.nests() => {
                match self
                    .nested_ctor(recv, name)
                    .or_else(|| self.inner_ctor(sc, recv, name))
                {
                    Some(canon) => Some(canon),
                    None => self.infer_class_plain(sc, e),
                }
            }
            Expr::Member { recv, name, .. } if self.nests() => {
                match self.nested_class(recv, name).filter(|m| m.is_object) {
                    Some(meta) => Some(meta.name.clone()),
                    None => self.infer_class_plain(sc, e),
                }
            }
            _ => self.infer_class_plain(sc, e),
        }
    }

    /// not claim.
    fn infer_class_plain(&self, sc: &Scope, e: &Expr) -> Option<String> {
        match e {
            Expr::Call { name, args, .. } if name == REIFY_CALL && args.len() == 2 => {
                self.infer_class_plain(sc, &args[1])
            }
            // `a + b` on a class declaring `operator fun plus` IS `a.plus(b)`, so
            // its class is that call's — which is what lets the next operator in
            // a chain (`V(1) + V(2) + V(3)`) find `plus` on it too.
            Expr::Binary { op, l, r } => {
                let f = operator_fn(*op)?;
                if !self.declares_operator(sc, l, f) {
                    return None;
                }
                self.infer_class_plain(
                    sc,
                    &Expr::MethodCall {
                        recv: l.clone(),
                        name: f.to_string(),
                        args: vec![(**r).clone()],
                        safe: false,
                        line: 0,
                    },
                )
            }
            Expr::Var(n) => {
                if n == "this" {
                    return self.cur_class.clone().or_else(|| sc.class_of(n));
                }
                if let Some(c) = sc.class_of(n) {
                    return Some(c);
                }
                // Unbound but a property of the enclosing class → implicit this.
                if let Some(cls) = &self.cur_class {
                    if let Some(p) = self.classes.get(cls).and_then(|m| m.prop(n)) {
                        return p.class.clone();
                    }
                }
                if let Some(c) = self.globals.get(n).and_then(|p| p.class.clone()) {
                    return Some(c);
                }
                // An `object` singleton referenced by name.
                if let Some(obj) = self.class_meta(n).filter(|m| m.is_object) {
                    return Some(obj.name.clone());
                }
                // A class name in receiver position IS its companion object, and
                // `compile_member` rewrites the node that way. Inference has to
                // agree, or `Owner.a == Owner.b` would infer `Unknown` on both
                // sides and compile to the NATIVE equality — comparing two heap
                // handles numerically instead of as objects.
                if let Some(comp) = self.companion_of(n) {
                    return Some(comp);
                }
                None
            }
            Expr::Call { name, args, .. } => {
                if let Some(meta) = self.class_meta(name) {
                    return Some(meta.name.clone()); // constructor
                }
                match name.as_str() {
                    "listOf" | "mutableListOf" | "arrayListOf" | "emptyList" | "ArrayList" => {
                        return Some("List".to_string())
                    }
                    "setOf" | "mutableSetOf" | "hashSetOf" | "linkedSetOf" | "sortedSetOf"
                    | "emptySet" | "HashSet" | "LinkedHashSet" | "TreeSet" => {
                        return Some("Set".to_string())
                    }
                    "mapOf" | "mutableMapOf" | "hashMapOf" | "emptyMap" | "HashMap"
                    | "LinkedHashMap" | "linkedMapOf" | "sortedMapOf" | "TreeMap" => {
                        return Some("Map".to_string())
                    }
                    // The primitive array factories, whose name states the
                    // element type. `arrayOf`/`Array` are deliberately absent:
                    // their elements are unconstrained.
                    "runCatching" => return Some("Result".to_string()),
                    "Pair" => return Some("Pair".to_string()),
                    "sequence" | "generateSequence" | "sequenceOf" | "emptySequence" => {
                        return Some("Sequence".to_string())
                    }
                    "Triple" => return Some("Triple".to_string()),
                    "intArrayOf" | "IntArray" => return Some("IntArray".to_string()),
                    "longArrayOf" | "LongArray" => return Some("LongArray".to_string()),
                    "shortArrayOf" | "ShortArray" => return Some("ShortArray".to_string()),
                    "byteArrayOf" | "ByteArray" => return Some("ByteArray".to_string()),
                    "doubleArrayOf" | "DoubleArray" => return Some("DoubleArray".to_string()),
                    "floatArrayOf" | "FloatArray" => return Some("FloatArray".to_string()),
                    "charArrayOf" | "CharArray" => return Some("CharArray".to_string()),
                    "booleanArrayOf" | "BooleanArray" => return Some("BooleanArray".to_string()),
                    _ => {}
                }
                // A local `fun` shadows a top-level one, as at the call.
                match self
                    .local_sigs
                    .get(name)
                    .or_else(|| self.top_level_sig(sc, name))
                {
                    Some(s) => s.ret_class.clone(),
                    None => self
                        .select_overload(sc, name, args)
                        .and_then(|(_, s)| s.ret_class),
                }
            }
            Expr::Member { recv, name, .. } => {
                // A `T`-typed property names whatever class the receiver's type
                // argument does — `Box(Person("a")).v.name` has to reach
                // `Person` for the read to dispatch as one.
                if let Some(k) = self
                    .member_prop(sc, recv, name)
                    .and_then(|p| p.type_param_of)
                {
                    return self.type_arg_at(sc, recv, k).class;
                }
                let cls = self.infer_class(sc, recv)?;
                let meta = self.classes.get(&cls)?;
                // A computed property, resolved as the zero-argument method it
                // is — the same member-first order `infer` and `compile_member`
                // apply to the node.
                if let Some(sig) = meta.methods.get(name).filter(|s| s.arity == 0) {
                    if let Some(k) = sig
                        .ret_class_type_param_of
                        .filter(|_| sig.ret == Type::Unknown)
                    {
                        let t = self.type_arg_at(sc, recv, k);
                        if t.class.is_some() {
                            return t.class;
                        }
                    }
                    if sig.ret_class.is_some() {
                        return sig.ret_class.clone();
                    }
                }
                meta.prop(name).and_then(|p| p.class.clone())
            }
            Expr::MethodCall {
                recv, name, args, ..
            } => {
                if let Some((_, cls)) = self.ext_ret(sc, recv, name, args.len()) {
                    return cls;
                }
                // A member the receiver's own class declares wins over the
                // stdlib extension of the same name, exactly as at the call:
                // `Box(3).map { … }` on a class declaring `map` answers that
                // method's class, not a `List`.
                let recv_cls = self.infer_class(sc, recv);
                let declares = recv_cls.as_ref().is_some_and(|c| {
                    self.classes
                        .get(c)
                        .and_then(|m| m.methods.get(name))
                        .is_some_and(|s| s.accepts(args.len()))
                });
                match name.as_str() {
                    _ if declares => {}
                    // A `Sequence` receiver keeps a `Sequence`: its intermediate
                    // members are lazy, and calling the result a `List` made a
                    // `for` over it pull the whole pipeline at the head.
                    _ if recv_cls.as_deref() == Some("Sequence") && sequence_keeps_kind(name) => {
                        return Some("Sequence".to_string())
                    }
                    "asSequence" | "constrainOnce" if args.is_empty() => {
                        return Some("Sequence".to_string())
                    }
                    "map" | "mapIndexed" | "flatMap" | "filter" | "filterNot" | "sortedBy"
                    | "sortedByDescending" | "toList" | "distinct" | "sorted"
                    | "sortedDescending" | "take" | "drop" => return Some("List".to_string()),
                    "toSet" | "toMutableSet" | "union" | "intersect" | "subtract" => {
                        return Some("Set".to_string())
                    }
                    "associate" | "associateBy" | "associateWith" | "groupBy" => {
                        return Some("Map".to_string())
                    }
                    // The scope functions that hand back the RECEIVER keep its
                    // class, which is what makes `Box(1, 2).apply { … }.area()`
                    // dispatch as a `Box` rather than fall through to the host.
                    "apply" | "also" | "takeIf" | "takeUnless" => {
                        return self.infer_class(sc, recv)
                    }
                    "runCatching" => return Some("Result".to_string()),
                    _ => {}
                }
                let cls = recv_cls?;
                let sig = self.classes.get(&cls).and_then(|m| m.methods.get(name))?;
                // Same rule as the property read above, for a method whose
                // declared result is one of the class's type variables.
                if let Some(k) = sig
                    .ret_class_type_param_of
                    .filter(|_| sig.ret == Type::Unknown)
                {
                    let t = self.type_arg_at(sc, recv, k);
                    if t.class.is_some() {
                        return t.class;
                    }
                }
                sig.ret_class.clone()
            }
            Expr::NotNull(inner) => self.infer_class(sc, inner),
            Expr::Elvis { left, .. } => self.infer_class(sc, left),
            // `x as Person` — naming a static type the expression did not
            // already have is the whole point of the cast, so the class it names
            // is the class of the result. [`Compiler::infer`] already answers
            // `Obj` here through `cast_type`; without this the CLASS half stayed
            // unknown, so a member read through a cast dispatched dynamically
            // and no type argument could be read off it.
            //
            // Only the non-`?` form: `x as? Person` may yield null, whose class
            // is nothing, and every read through it is a safe call whose result
            // this would over-narrow.
            Expr::As {
                ty, safe: false, ..
            } if Type::from_name(ty) == Type::Unknown => Some(ty.clone()),
            Expr::Pair { .. } => Some("Pair".to_string()),
            // `a..b` over a class declaring `operator fun rangeTo` IS that call,
            // so its class is the operator's result class — the same rule
            // the lowering follows.
            Expr::Range { start, end, kind }
                if *kind == RangeKind::Inclusive
                    && self.declares_operator(sc, start, "rangeTo") =>
            {
                self.infer_class(
                    sc,
                    &Expr::MethodCall {
                        recv: start.clone(),
                        name: "rangeTo".to_string(),
                        args: vec![(**end).clone()],
                        safe: false,
                        line: 0,
                    },
                )
            }
            // Container names for dispatch. None of these is a user class, so
            // member access on them falls through to the host method table.
            Expr::Range { .. } | Expr::Step { .. } => Some(
                match self.infer_elem(sc, e) {
                    Type::Long => "LongRange",
                    _ => "IntRange",
                }
                .to_string(),
            ),
            _ => None,
        }
    }
}

/// The math functions kotlinrs resolves. `abs`/`max`/`min`/`sqrt`/`floor`/
/// `ceil`/`round` are `kotlin.math` members (import-gated); `maxOf`/`minOf` are
/// `kotlin` package members and always in scope.
fn is_math_fn(name: &str) -> bool {
    matches!(
        name,
        "abs"
            | "max"
            | "min"
            | "sqrt"
            | "floor"
            | "ceil"
            | "truncate"
            | "round"
            | "maxOf"
            | "minOf"
            | "sign"
            | "ln"
            | "log"
            | "log10"
            | "log2"
            | "ln1p"
            | "exp"
            | "expm1"
            | "tan"
            | "asin"
            | "acos"
            | "atan"
            | "atan2"
            | "sinh"
            | "cosh"
            | "tanh"
            | "cbrt"
            | "hypot"
    )
}

/// The `java.lang.Math` statics with no `kotlin.math` counterpart, reachable
/// only through the `Math.` qualifier. `signum` is `kotlin.math.sign` under the
/// Java name; `floorDiv`/`floorMod` have no `kotlin.math` spelling at all —
/// Kotlin exposes the remainder as the `Int.mod` member instead.
fn java_math_only_fn(name: &str) -> Option<&'static str> {
    match name {
        "signum" => Some("sign"),
        "floorDiv" => Some("floorDiv"),
        "floorMod" => Some("floorMod"),
        "log1p" => Some("ln1p"),
        "pow" => Some("pow"),
        _ => None,
    }
}

/// The `kotlin.math` constants.
fn is_math_const(name: &str) -> bool {
    matches!(name, "PI" | "E")
}

/// The `kotlin.math` EXTENSION members on the numeric types. These are not
/// members of `Int`/`Long`/`Double`/`Float` — they are extensions declared in
/// `kotlin.math`, so Kotlin rejects a call to one without the import exactly as
/// it rejects a bare `abs`. Measured against the reference toolchain, which
/// answers `unresolved reference 'roundToInt'` for `3.7.roundToInt()` in a file
/// with no import line, on every one of these names and every numeric receiver.
/// `Int.mod` is deliberately absent: it is a `kotlin` package member and needs
/// no import.
fn is_math_ext(name: &str) -> bool {
    matches!(
        name,
        "roundToInt" | "roundToLong" | "pow" | "absoluteValue" | "sign"
    ) || is_ieee_neighbour(name)
}

/// The `kotlin.math` extensions defined on `Double` and `Float` only, whose
/// result has the receiver's width: `withSign`, `nextUp`, `nextDown`,
/// `nextTowards` and the `ulp` property.
fn is_ieee_neighbour(name: &str) -> bool {
    matches!(
        name,
        "withSign" | "nextUp" | "nextDown" | "nextTowards" | "ulp"
    )
}

/// The math functions Kotlin auto-imports (the `kotlin` package), usable with no
/// `import` line. `maxOf`/`minOf` are the `kotlin` package spellings of the same
/// operation `kotlin.math.max`/`min` performs, so they share one implementation.
fn auto_math_fn(name: &str) -> Option<&'static str> {
    match name {
        "maxOf" => Some("max"),
        "minOf" => Some("min"),
        _ => None,
    }
}

/// Static result type of a math call, given its argument types. `sqrt` and the
/// rounding family are `Double`-only; `abs`/`max`/`min` are overloaded and keep
/// an `Int` result for integral arguments — which matters because it decides
/// whether a following `/` lowers to truncating integer or IEEE division.
/// The `kotlin.math` functions whose result is a floating value whatever the
/// argument's type — a `Double`, or a `Float` for the `Float` overload. `pow`
/// is `Math.pow`, which only exists for `Double`.
fn is_transcendental(name: &str) -> bool {
    matches!(
        name,
        "sqrt"
            | "floor"
            | "ceil"
            | "truncate"
            | "ln"
            | "log"
            | "log10"
            | "log2"
            | "ln1p"
            | "exp"
            | "expm1"
            | "tan"
            | "asin"
            | "acos"
            | "atan"
            | "atan2"
            | "sinh"
            | "cosh"
            | "tanh"
            | "cbrt"
            | "hypot"
            | "pow"
    )
}

fn math_ret_type(name: &str, args: &[Type]) -> Type {
    match name {
        // The `Float` overloads answer a `Float`, so a `Float` argument selects
        // one and the result must not widen — `sqrt(2.0f)` is `1.4142135`, not
        // the `Double` root's `1.4142135623730951`.
        _ if is_transcendental(name) && args.contains(&Type::Float) => Type::Float,
        "round" => Type::Double,
        _ if is_transcendental(name) => Type::Double,
        // `java.lang.Math.round` is the odd one out: `Long`, not `Double`.
        "jround" => Type::Long,
        // `maxOf`/`minOf` over `Comparable` answer one of their arguments, so a
        // call whose arguments share a non-numeric type has that type — a
        // `Char` result renders as the character, a `String` one as text — and
        // one whose arguments are anything else is not statically known.
        "max" | "min"
            if args
                .first()
                .is_some_and(|t| matches!(t, Type::Char | Type::String | Type::Obj))
                && args.iter().all(|t| *t == args[0]) =>
        {
            args[0]
        }
        "max" | "min" if args.iter().any(|t| !t.is_num()) => Type::Unknown,
        _ if args.contains(&Type::Double) => Type::Double,
        _ if args.contains(&Type::Float) => Type::Float,
        // `abs`/`max`/`min` keep their argument's width, so a `Long` argument
        // selects the `Long` overload and the result must not narrow.
        _ if args.contains(&Type::Long) => Type::Long,
        _ if args.iter().all(|t| t.is_int()) => Type::Int,
        _ => Type::Unknown,
    }
}

/// Whether a static type picks a native ordering compare — the numeric ops or
/// the string ones. Everything else (`Obj`, `Unknown`, `Unit`) is decided at run
/// time by `compareTo`.
fn native_compare(t: Type) -> bool {
    matches!(
        t,
        Type::Int
            | Type::Byte
            | Type::Short
            | Type::Long
            | Type::Float
            | Type::Double
            | Type::Char
            | Type::Boolean
            | Type::String
            | Type::NullableString
    )
}

/// The [`crate::host::RangeForm`] discriminant the `KT_RANGE` op carries.
fn range_form(kind: RangeKind) -> u8 {
    match kind {
        RangeKind::Inclusive => 0,
        RangeKind::Until => 1,
        RangeKind::DownTo => 2,
    }
}

/// The element type of an `Iterable`-shaped literal's arguments: the common
/// type when they agree, `Unknown` when they do not (a heterogeneous
/// `listOf(1, "a")` types as neither).
/// The element type an ANNOTATION spells for a sequence-valued binding: the type
/// argument of `List<Int>`, `Set<Long>`, `Array<Double>` and the like. A `Map`'s
/// elements are entries, so it answers `Unknown`, as does every other class.
fn annotated_elem(class: Option<&str>, type_args: &[TypeArg]) -> Type {
    match class {
        Some(c) if is_element_collection(c) => type_args.first().map_or(Type::Unknown, |a| a.ty),
        _ => Type::Unknown,
    }
}

/// The classes whose one type argument is an element type, and whose `in` is
/// an `equals` search over those elements.
fn is_element_collection(class: &str) -> bool {
    matches!(
        class,
        "List"
            | "MutableList"
            | "ArrayList"
            | "Set"
            | "MutableSet"
            | "HashSet"
            | "LinkedHashSet"
            | "Collection"
            | "MutableCollection"
            | "Iterable"
            | "MutableIterable"
            | "Sequence"
            | "Array"
            | "ArrayDeque"
    )
}

fn elem_of_args(types: &[Type]) -> Type {
    let mut acc: Option<Type> = None;
    for t in types {
        acc = Some(join_ty(acc, *t));
    }
    acc.unwrap_or(Type::Unknown)
}

/// Join two coarse branch types: identical types collapse to that type, an
/// absent prior type adopts the new one, and any mismatch widens to `Unknown`.
fn join_ty(prev: Option<Type>, next: Type) -> Type {
    match prev {
        None => next,
        Some(t) if t == next => t,
        Some(_) => Type::Unknown,
    }
}

/// Static return type of a Kotlin stdlib member/method, mirroring the runtime
/// dispatch in [`crate::host::kt_method`]. Members not modeled here fall back to
/// `Unknown` (they still dispatch; only static typing of the result is coarse).
/// Bind a call's arguments to `params` by position and by name, yielding one
/// slot per parameter: `Some(expr)` where an argument supplied it, `None` where
/// none did. Whether a `None` is legal is the caller's call — `copy` keeps the
/// receiver's value there, a constructor or `fun` requires every slot filled.
///
/// Kotlin's rule is that positional arguments come first and every named one
/// binds a distinct parameter, both of which are enforced here: a mixed-up order
/// or a duplicate/unknown name is a compile error, never a silent misbinding.
/// The static type a cast target name gives its result. A user class or an
/// unmodelled type is a heap object; the named primitives keep their width,
/// which is the whole point of writing the cast.
///
/// A failing `as?` yields null, so a safe cast to `String` is a *nullable*
/// String — the distinction the display path needs to render the four
/// characters `null` rather than the empty string.
fn cast_type(ty: &str, safe: bool, nullable: bool) -> Type {
    match Type::from_name(ty) {
        // Both spellings can produce null — `as? String` on a mismatch and
        // `as String?` on a null operand — and the static type has to say so,
        // or `println` renders that null as the empty string a `String` prints.
        Type::String if safe || nullable => Type::NullableString,
        Type::Unknown => Type::Obj,
        t => t,
    }
}

/// True when any STATEMENT reachable from `body` satisfies `f` — the statement
/// twin of [`body_any`], with the same reach: nested loop bodies, branch arms,
/// `try` sections, and the bodies of lambdas written in expression position.
/// The expression-borne blocks are found through [`body_any`] itself, so the two
/// visitors stay in step as the AST grows.
fn stmt_any(body: &[Stmt], f: &dyn Fn(&StmtKind) -> bool) -> bool {
    body.iter().any(|s| {
        f(&s.kind)
            || match &s.kind {
                StmtKind::While { body, .. }
                | StmtKind::DoWhile { body, .. }
                | StmtKind::For { body, .. }
                | StmtKind::ForIn { body, .. } => stmt_any(body, f),
                StmtKind::If(ie) => {
                    stmt_any(&ie.then, f) || ie.els.as_deref().is_some_and(|e| stmt_any(e, f))
                }
                StmtKind::When(w) => w.arms.iter().any(|a| stmt_any(&a.body, f)),
                StmtKind::LocalFun(lf) => stmt_any(&lf.body, f),
                _ => false,
            }
            || body_any(std::slice::from_ref(s), &|e| match e {
                Expr::Lambda { body, .. } => stmt_any(body, f),
                Expr::If(ie) => {
                    stmt_any(&ie.then, f) || ie.els.as_deref().is_some_and(|b| stmt_any(b, f))
                }
                Expr::When(w) => w.arms.iter().any(|a| stmt_any(&a.body, f)),
                Expr::Try(t) => {
                    stmt_any(&t.body, f)
                        || t.catches.iter().any(|c| stmt_any(&c.body, f))
                        || stmt_any(&t.finally_body, f)
                }
                _ => false,
            })
    })
}

/// Every identifier-shaped name `body` MENTIONS, in any role — a variable read,
/// a call, a member, an assignment target, a loop variable, a label. It is the
/// candidate set for a lambda's captures, and it is deliberately an
/// OVER-APPROXIMATION of what the body can read: a name the body never spells
/// cannot be read from it, but the reverse does not hold, because several
/// lowerings reach a slot through a name that is not a `Var` node — an `object`
/// initializer's `Obj.prop` reads the slot named by the MEMBER, and a local
/// lambda is invoked through `Call { name }` rather than through its binding.
/// Collecting every spelling covers all of them, and a name that turns out not
/// to be a binding at all costs one failed hash lookup.
///
/// The walk reaches nested lambda bodies (through [`expr_any`]), so an inner
/// lambda's free names are part of the outer lambda's set — which they must be,
/// since the inner one can only capture from the scope the outer one built.
fn mentioned_names(body: &[Stmt]) -> HashSet<String> {
    // The IMPLICIT receivers, which a body reaches without ever spelling them:
    // a bare field read inside a method (`n = n + it`) is lowered to
    // `this.n`, and an enclosing receiver block binds `it`. Both are ordinary
    // slot bindings by then, so both have to be candidates or the lowered read
    // finds nothing.
    let out = RefCell::new(HashSet::from(["this".to_string(), "it".to_string()]));
    body_any(body, &|e| {
        let mut o = out.borrow_mut();
        match e {
            Expr::Var(n) | Expr::Call { name: n, .. } => {
                o.insert(n.clone());
            }
            Expr::Member { name: n, .. }
            | Expr::MethodCall { name: n, .. }
            | Expr::FunRef { name: n, .. }
            | Expr::Named { name: n, .. } => {
                o.insert(n.clone());
            }
            _ => {}
        }
        false
    });
    stmt_any(body, &|k| {
        let mut o = out.borrow_mut();
        match k {
            StmtKind::Assign { name, .. }
            | StmtKind::Let { name, .. }
            | StmtKind::LocalFun(FunDecl { name, .. }) => {
                o.insert(name.clone());
            }
            StmtKind::SetMember { name, .. } => {
                o.insert(name.clone());
            }
            StmtKind::Destructure { names, .. } => o.extend(names.iter().cloned()),
            StmtKind::For { var, .. } => {
                o.insert(var.clone());
            }
            StmtKind::ForIn { var, parts, .. } => {
                o.insert(var.clone());
                o.extend(parts.iter().cloned());
            }
            _ => {}
        }
        false
    });
    out.into_inner()
}

/// Every `var` of `body`'s frame that a lambda or a local `fun` inside it
/// shares with the frame: one it ASSIGNS, or one it READS that is assigned
/// anywhere in the frame (Kotlin's `Ref` wrapping applies to a captured `var`
/// that is modified at all, so `var x = 1; val f = { x }; x = 2; f()` is 2).
///
/// A `var` of the enclosing frame named here has to be boxed: both constructs
/// receive their captures BY VALUE — a lambda as closure upvalues, a local
/// `fun` as synthesized trailing parameters (see [`LocalCap`]) — so a plain
/// slot write inside one would update the copy and leave the original
/// untouched, a wrong answer rather than a loud one. Boxing makes the two share
/// one heap cell, which is what `var c = 0; fun bump() { c += 1 }` needs to
/// count. Over-approximating (a name that turns out to be the callee's own
/// local, or a `val`) costs one heap cell and nothing else.
fn shared_captures(body: &[Stmt]) -> HashSet<String> {
    let out = RefCell::new(HashSet::new());
    let note = |e: &Expr| {
        if let Expr::IncDec { target, .. } = e {
            if let Expr::Var(n) = &**target {
                out.borrow_mut().insert(n.clone());
            }
        }
        false
    };
    let collect = |body: &[Stmt]| {
        stmt_any(body, &|k| {
            if let StmtKind::Assign { name, .. } = k {
                out.borrow_mut().insert(name.clone());
            }
            false
        });
        // `x++` / `--x` are writes too, and reach their target through an
        // expression rather than an `Assign`.
        body_any(body, &note);
    };
    // Every write in the frame, the ones inside its lambdas and local `fun`s
    // included (both walks descend into them).
    collect(body);
    let written = out.into_inner();
    let captured = RefCell::new(HashSet::new());
    body_any(body, &|e| {
        if let Expr::Lambda { body, .. } = e {
            captured.borrow_mut().extend(mentioned_names(body));
        }
        false
    });
    stmt_any(body, &|k| {
        if let StmtKind::LocalFun(lf) = k {
            captured.borrow_mut().extend(mentioned_names(&lf.body));
        }
        false
    });
    let mut shared: HashSet<String> = captured
        .into_inner()
        .intersection(&written)
        .cloned()
        .collect();
    // An object expression passes a shared capture as its cell (see
    // [`ObjCapture`]). The write may sit inside the object, out of this walk's
    // sight, so the cell itself is what decides.
    let cells = RefCell::new(Vec::new());
    body_any(body, &|e| {
        if let Expr::Call { name, args, .. } = e {
            if let (CAPTURE_CELL, [Expr::Var(v)]) = (name.as_str(), args.as_slice()) {
                cells.borrow_mut().push(v.clone());
            }
        }
        false
    });
    shared.extend(cells.into_inner());
    shared
}

/// Whether a parameter list can accept arguments of these coarse types.
///
/// Only a CONFLICT rejects: both the parameter and the argument must have a
/// known primitive type and they must disagree. `Unknown` on either side is
/// silent, and `Int`/`Long` are interchangeable because an integer literal
/// takes whichever width the parameter declares. Anything the coarse type
/// system cannot tell apart is therefore accepted, which keeps this a
/// tie-breaker rather than a type checker.
fn params_accept(params: &[Param], args: &[Type]) -> bool {
    fn primitive(t: Type) -> bool {
        matches!(
            t,
            Type::Int
                | Type::Long
                | Type::Float
                | Type::Double
                | Type::Boolean
                | Type::Char
                | Type::String
        )
    }
    // The supertypes a primitive value has. Any other named class — a
    // collection, a user class — can never hold one, so `P(7)` does not select
    // `class P(val xs: List<Int>)` but a `constructor(vararg v: Int)`.
    fn admits_primitive(class: &str) -> bool {
        matches!(
            class,
            "Any"
                | "Comparable"
                | "Number"
                | "CharSequence"
                | "Serializable"
                | "java.io.Serializable"
        )
    }
    !params.iter().zip(args).any(|(p, a)| {
        let (want, got) = (p.ty, *a);
        let named_class = want == Type::Obj
            && p.vararg.is_none()
            && p.class.as_deref().is_some_and(|c| !admits_primitive(c));
        if named_class && primitive(got) {
            return true;
        }
        primitive(want)
            && primitive(got)
            && want != got
            && !matches!(
                (want, got),
                (Type::Int, Type::Long) | (Type::Long, Type::Int)
            )
    })
}

/// Bind a call that writes named arguments to `params` the way Kotlin does:
/// the positional arguments in order (a `vararg` absorbing the rest of them),
/// then each named one to the parameter of that name. Answers the parameters
/// paired with the types of the arguments they receive, for [`params_accept`],
/// or `None` when the call cannot bind — a name that is not a parameter or is
/// bound twice, a positional argument past the last parameter, or a parameter
/// left unbound that has no default and is not a `vararg`.
fn bind_named_args(
    params: &[Param],
    args: &[Expr],
    arg_types: &[Type],
) -> Option<(Vec<Param>, Vec<Type>)> {
    let mut bound = vec![false; params.len()];
    let (mut ps, mut ts) = (Vec::new(), Vec::new());
    let mut next = 0;
    for (a, t) in args.iter().zip(arg_types) {
        let i = match a {
            Expr::Named { name, .. } => params.iter().position(|p| &p.name == name)?,
            _ if next < params.len() => {
                let i = next;
                if params[i].vararg.is_none() {
                    next += 1;
                }
                i
            }
            _ => return None,
        };
        if bound[i] && params[i].vararg.is_none() {
            return None;
        }
        bound[i] = true;
        ps.push(params[i].clone());
        ts.push(*t);
    }
    params
        .iter()
        .zip(&bound)
        .all(|(p, b)| *b || p.default.is_some() || p.vararg.is_some())
        .then_some((ps, ts))
}

/// The parameter types a written function type names — `(String, Int) -> P`
/// answers `[String, Int]` — or `None` for any other annotation. A parameter
/// that is not one of the primitive names is `Unknown`.
fn written_fn_params(w: &TypeExpr) -> Option<Vec<Type>> {
    match w {
        TypeExpr::Func {
            params, recv: None, ..
        } => Some(
            params
                .iter()
                .map(|p| match p {
                    TypeExpr::Named {
                        name,
                        args,
                        nullable: false,
                    } if args.is_empty() => Type::from_name(name),
                    _ => Type::Unknown,
                })
                .collect(),
        ),
        _ => None,
    }
}

/// Whether the standard library's own MEMBER operator `fname` takes these
/// operand types: numeric arithmetic, `Char` plus or minus an integer, `Char`
/// minus `Char`, and a `String`'s `plus`.
fn builtin_operator_applies(fname: &str, l: Type, r: Type) -> bool {
    let number = |t: Type| {
        matches!(
            t,
            Type::Int | Type::Byte | Type::Short | Type::Long | Type::Float | Type::Double
        )
    };
    let arith = matches!(fname, "plus" | "minus" | "times" | "div" | "rem");
    match (l, r) {
        (Type::Char, Type::Char) => fname == "minus",
        (Type::Char, r) => matches!(fname, "plus" | "minus") && r.is_int(),
        (l, _) if l.is_str() => fname == "plus",
        (l, r) => arith && number(l) && number(r),
    }
}

/// Whether `name` is one of the receiver-taking scope functions.
fn is_scope_fn(name: &str) -> bool {
    matches!(
        name,
        "let" | "also" | "takeIf" | "takeUnless" | "run" | "apply"
    )
}

/// Whether the scope function binds the receiver as the block's `this` (rather
/// than as the parameter `it`). `with` is the free-function spelling of `run`.
fn is_recv_scope_fn(name: &str) -> bool {
    matches!(name, "run" | "apply" | "with")
}

/// The JVM type descriptor an array-literal builder produces.
///
/// A primitive builder's descriptor is fixed by its name; `arrayOf` answers the
/// empty string, which the host reads as "infer from the elements".
fn array_literal_desc(name: &str) -> &'static str {
    match name {
        "intArrayOf" => "[I",
        "longArrayOf" => "[J",
        "doubleArrayOf" => "[D",
        "floatArrayOf" => "[F",
        "booleanArrayOf" => "[Z",
        "charArrayOf" => "[C",
        "shortArrayOf" => "[S",
        "byteArrayOf" => "[B",
        _ => "",
    }
}

/// The array literal a `vararg` parameter's collected arguments pack into. The
/// builder is chosen from the declared ELEMENT type so a `vararg xs: Int` binds
/// an `IntArray`, as Kotlin's does.
/// Pack a `vararg` argument list into its array, expanding every spread
/// (`*arr`) in place: `f(1, *xs, 9)` passes `[1] + xs + [9]`. The runs of plain
/// arguments become array literals of the element type and the pieces are
/// joined with the array `plus` operator, starting from an EMPTY array — which
/// is also what makes `f(*xs)` pass a COPY of `xs`, as Kotlin does, so the
/// callee writing its `vararg` array cannot reach the caller's.
fn spread_concat(elem: Type, items: &[Expr]) -> Expr {
    if !items.iter().any(|a| matches!(a, Expr::Spread(_))) {
        return vararg_array(elem, items);
    }
    let mut acc = vararg_array(elem, &[]);
    let mut run: Vec<Expr> = Vec::new();
    let join = |acc: Expr, part: Expr| Expr::Binary {
        op: BinOp::Add,
        l: Box::new(acc),
        r: Box::new(part),
    };
    for it in items {
        match it {
            Expr::Spread(e) => {
                if !run.is_empty() {
                    acc = join(acc, vararg_array(elem, &std::mem::take(&mut run)));
                }
                acc = join(acc, (**e).clone());
            }
            other => run.push(other.clone()),
        }
    }
    if !run.is_empty() {
        acc = join(acc, vararg_array(elem, &run));
    }
    acc
}

/// The element type a stdlib vararg factory packs, and the conversion that
/// turns the packed array into what the factory returns — `None` for a factory
/// that IS the array. Only these reach [`spread_concat`] from a plain call.
fn spread_factory(name: &str) -> Option<(Type, Option<&'static str>)> {
    Some(match name {
        "listOf" => (Type::Unknown, Some("toList")),
        "mutableListOf" | "arrayListOf" => (Type::Unknown, Some("toMutableList")),
        "setOf" | "linkedSetOf" => (Type::Unknown, Some("toSet")),
        "mutableSetOf" => (Type::Unknown, Some("toMutableSet")),
        "arrayOf" => (Type::Unknown, None),
        "intArrayOf" => (Type::Int, None),
        "doubleArrayOf" => (Type::Double, None),
        "booleanArrayOf" => (Type::Boolean, None),
        "charArrayOf" => (Type::Char, None),
        _ => return None,
    })
}

fn vararg_array(elem: Type, items: &[Expr]) -> Expr {
    let name = match elem {
        Type::Int | Type::Long => "intArrayOf",
        Type::Byte => "byteArrayOf",
        Type::Short => "shortArrayOf",
        Type::Double => "doubleArrayOf",
        Type::Float => "floatArrayOf",
        Type::Boolean => "booleanArrayOf",
        Type::Char => "charArrayOf",
        _ => "arrayOf",
    };
    Expr::Call {
        name: name.to_string(),
        args: items.to_vec(),
        line: 0,
    }
}

fn bind_args<'a>(
    callee: &str,
    params: &[String],
    args: &'a [Expr],
) -> Result<Vec<Option<&'a Expr>>, String> {
    let mut slots: Vec<Option<&Expr>> = vec![None; params.len()];
    let mut seen_named = false;
    // Since Kotlin 1.4 a positional argument may follow named ones as long as
    // every named argument before it sits in its own position — `f(a = 1, 2)`
    // against `fun f(a: Int, b: Int)`. Once one does not, positions are lost.
    let mut in_place = true;
    for (i, a) in args.iter().enumerate() {
        let Expr::Named { name, value } = a else {
            // A TRAILING lambda — written after the parentheses — binds the LAST
            // parameter whatever came before it, named arguments included:
            // `f(n = 2) { … }`. It is the only positional argument allowed there.
            if seen_named && i + 1 == args.len() && matches!(a, Expr::Lambda { .. }) {
                match slots.last_mut() {
                    Some(slot @ None) => *slot = Some(a),
                    _ => {
                        return Err(format!(
                            "{callee}: the trailing lambda has no parameter left to bind"
                        ))
                    }
                }
                continue;
            }
            if seen_named && !in_place {
                return Err(format!(
                    "{callee}: a positional argument cannot follow a named one"
                ));
            }
            match slots.get_mut(i) {
                Some(slot) => *slot = Some(a),
                None => {
                    return Err(format!(
                        "{callee} takes at most {} argument(s), got {}",
                        params.len(),
                        args.len()
                    ))
                }
            }
            continue;
        };
        seen_named = true;
        let at = params
            .iter()
            .position(|p| p == name)
            .ok_or_else(|| format!("{callee} has no parameter named `{name}`"))?;
        if slots[at].is_some() {
            return Err(format!("{callee}: argument for `{name}` given twice"));
        }
        if at != i {
            in_place = false;
        }
        slots[at] = Some(value);
    }
    Ok(slots)
}

/// The companion constant `ty.name` (`Int.MAX_VALUE`, `Double.NaN`), or `None`
/// when the pair is not one of them.
///
/// The `MIN_VALUE` subnormals used to be absent here, because Rust's
/// shortest-repr renders them `5e-324` / `1e-45` where Kotlin prints
/// `4.9E-324` / `1.4E-45`, and leaving them unresolved kept the divergence out
/// of running programs. `format_double`/`format_float` now implement the JVM's
/// own rule — a scientific mantissa carries at least one fractional digit, so
/// the decimal chosen is the closest TWO-digit one — and both render exactly as
/// Kotlin does, so both are resolved.
/// The constant's static type rides along with its value: `Long.MAX_VALUE` is a
/// `Long`, and the difference decides whether the arithmetic around it narrows
/// to 32 bits (`Int.MAX_VALUE + 1` is `-2147483648`, `Long.MAX_VALUE + 1L` is
/// `-9223372036854775808`).
/// `Integer.MAX_VALUE`, `java.lang.Long.MIN_VALUE`, … — a JDK box class's
/// constant, which is the Kotlin primitive's own. `path` is the receiver as
/// written, with or without the auto-imported `java.lang.` prefix.
fn jdk_box_const(path: &str, name: &str) -> Option<(Value, Type)> {
    let prim = match path.strip_prefix("java.lang.").unwrap_or(path) {
        "Integer" => "Int",
        "Character" => "Char",
        p @ ("Long" | "Short" | "Byte" | "Double" | "Float") => p,
        _ => return None,
    };
    primitive_const(prim, name)
}

/// The `kotlin` bit-manipulation members whose answer depends on the
/// receiver's WIDTH, which the compiler pushes as a trailing argument as it
/// does for the shifts: `(-1).countOneBits()` is 32 and `(-1L).countOneBits()`
/// is 64 from one runtime value.
fn is_width_bit_member(name: &str) -> bool {
    matches!(
        name,
        "countOneBits"
            | "countLeadingZeroBits"
            | "countTrailingZeroBits"
            | "takeHighestOneBit"
            | "takeLowestOneBit"
            | "rotateLeft"
            | "rotateRight"
    )
}

/// `recv.this$0` — one step out from an `inner class` instance to the
/// instance enclosing it.
fn outer_hop(recv: Expr) -> Expr {
    Expr::Member {
        recv: Box::new(recv),
        name: INNER_OUTER_FIELD.to_string(),
        safe: false,
        line: 0,
    }
}

/// The smart casts `cond` establishes where it evaluated to `holds`: each
/// local that an `is T` test (through `&&`, `||` and `!`) proves is a `T`.
/// Only casts to a type the frontend tracks statically are reported — a
/// primitive or `String` — since a user class is already dispatched on its
/// runtime tag.
fn smart_casts(sc: &Scope, cond: &Expr, holds: bool) -> Vec<(String, Type)> {
    match cond {
        Expr::Is {
            value,
            ty,
            negated,
            nullable: false,
        } if *negated != holds => match &**value {
            Expr::Var(n) => smart_cast_of(sc, n, ty).into_iter().collect(),
            _ => Vec::new(),
        },
        Expr::Binary {
            op: BinOp::And,
            l,
            r,
        } if holds => {
            let mut v = smart_casts(sc, l, true);
            v.extend(smart_casts(sc, r, true));
            v
        }
        Expr::Binary {
            op: BinOp::Or,
            l,
            r,
        } if !holds => {
            let mut v = smart_casts(sc, l, false);
            v.extend(smart_casts(sc, r, false));
            v
        }
        Expr::Unary {
            op: UnOp::Not,
            expr,
        } => smart_casts(sc, expr, !holds),
        _ => Vec::new(),
    }
}

/// The user-class half of [`smart_casts`]: each local `x` that `cond`
/// proves to be an instance of a declared class `C` (`x is C`, through `&&`,
/// `||` and `!` as there), paired with `C`. The names are checked against
/// the scope only; whether `C` is a user class is the caller's question,
/// answered by the overload scorer that reads it.
fn class_casts(sc: &Scope, cond: &Expr, holds: bool) -> Vec<(String, String)> {
    match cond {
        Expr::Is {
            value,
            ty,
            negated,
            nullable: false,
        } if *negated != holds => match &**value {
            Expr::Var(n) if sc.slot(n).is_some() && Type::from_name(ty) == Type::Unknown => {
                vec![(n.clone(), ty.clone())]
            }
            _ => Vec::new(),
        },
        Expr::Binary {
            op: BinOp::And,
            l,
            r,
        } if holds => {
            let mut v = class_casts(sc, l, true);
            v.extend(class_casts(sc, r, true));
            v
        }
        Expr::Binary {
            op: BinOp::Or,
            l,
            r,
        } if !holds => {
            let mut v = class_casts(sc, l, false);
            v.extend(class_casts(sc, r, false));
            v
        }
        Expr::Unary {
            op: UnOp::Not,
            expr,
        } => class_casts(sc, expr, !holds),
        _ => Vec::new(),
    }
}

/// `name is ty` as a smart cast of the local `name`, when `ty` is a type the
/// frontend tracks and the binding is not already known to be one.
fn smart_cast_of(sc: &Scope, name: &str, ty: &str) -> Option<(String, Type)> {
    let t = Type::from_name(ty);
    let tracked = matches!(
        t,
        Type::Int
            | Type::Byte
            | Type::Short
            | Type::Long
            | Type::Double
            | Type::Float
            | Type::Boolean
            | Type::Char
            | Type::String
    );
    (tracked && sc.slot(name).is_some() && sc.ty(name) != t).then(|| (name.to_string(), t))
}

/// The `kotlin` member a `java.lang.Integer`/`Long` bit static names.
fn jdk_bit_static(name: &str) -> Option<&'static str> {
    Some(match name {
        "bitCount" => "countOneBits",
        "numberOfLeadingZeros" => "countLeadingZeroBits",
        "numberOfTrailingZeros" => "countTrailingZeroBits",
        "highestOneBit" => "takeHighestOneBit",
        "lowestOneBit" => "takeLowestOneBit",
        "rotateLeft" => "rotateLeft",
        "rotateRight" => "rotateRight",
        _ => return None,
    })
}

/// The free functions whose trailing function parameter takes NO arguments,
/// so a lambda passed to one has no implicit `it`.
fn zero_arity_free_fun(name: &str) -> bool {
    matches!(
        name,
        "runCatching" | "run" | "lazy" | "require" | "check" | "requireNotNull" | "checkNotNull"
    )
}

/// The members whose trailing function parameter takes NO arguments.
fn zero_arity_member(name: &str) -> bool {
    matches!(name, "getOrPut" | "ifEmpty" | "ifBlank")
}

fn primitive_const(ty: &str, name: &str) -> Option<(Value, Type)> {
    let v = match (ty, name) {
        ("Byte", "MAX_VALUE") => (Value::Int(i8::MAX as i64), Type::Byte),
        ("Byte", "MIN_VALUE") => (Value::Int(i8::MIN as i64), Type::Byte),
        ("Short", "MAX_VALUE") => (Value::Int(i16::MAX as i64), Type::Short),
        ("Short", "MIN_VALUE") => (Value::Int(i16::MIN as i64), Type::Short),
        ("Int", "MAX_VALUE") => (Value::Int(i32::MAX as i64), Type::Int),
        ("Int", "MIN_VALUE") => (Value::Int(i32::MIN as i64), Type::Int),
        ("Long", "MAX_VALUE") => (Value::Int(i64::MAX), Type::Long),
        ("Long", "MIN_VALUE") => (Value::Int(i64::MIN), Type::Long),
        ("Double", "MAX_VALUE") => (Value::Float(f64::MAX), Type::Double),
        // The smallest POSITIVE `Double`, which is the subnormal `4.9E-324`
        // rather than `f64::MIN` — Kotlin's constant is Java's.
        ("Double", "MIN_VALUE") => (Value::Float(f64::from_bits(1)), Type::Double),
        ("Float", "MAX_VALUE") => (Value::Float(f32::MAX as f64), Type::Float),
        // The smallest POSITIVE value, which is the subnormal `1.4E-45` and not
        // `f32::MIN`. Kotlin's `Float.MIN_VALUE` is Java's, and Java's is the
        // subnormal.
        ("Float", "MIN_VALUE") => (Value::Float(f32::from_bits(1) as f64), Type::Float),
        ("Double", "POSITIVE_INFINITY") => (Value::Float(f64::INFINITY), Type::Double),
        ("Double", "NEGATIVE_INFINITY") => (Value::Float(f64::NEG_INFINITY), Type::Double),
        ("Double", "NaN") => (Value::Float(f64::NAN), Type::Double),
        ("Float", "POSITIVE_INFINITY") => (Value::Float(f64::INFINITY), Type::Float),
        ("Float", "NEGATIVE_INFINITY") => (Value::Float(f64::NEG_INFINITY), Type::Float),
        ("Float", "NaN") => (Value::Float(f64::NAN), Type::Float),
        // `Char.MIN_VALUE`/`MAX_VALUE` bound the UTF-16 CODE UNIT, so the top is
        // `￿` and not the highest code point — both halves of a surrogate
        // pair are ordinary `Char`s below it.
        ("Char", "MIN_VALUE") => (crate::host::char_of(0), Type::Char),
        ("Char", "MAX_VALUE") => (crate::host::char_of(0xFFFF), Type::Char),
        // `SIZE_BITS`/`SIZE_BYTES` — an `Int` on every primitive that has them.
        (_, "SIZE_BITS" | "SIZE_BYTES") => {
            let bits = match ty {
                "Byte" => 8,
                "Short" | "Char" => 16,
                "Int" | "Float" => 32,
                "Long" | "Double" => 64,
                _ => return None,
            };
            let n = if name == "SIZE_BITS" { bits } else { bits / 8 };
            (Value::Int(n), Type::Int)
        }
        _ => return None,
    };
    Some(v)
}

// ── Integer width ──────────────────────────────────────────────────────────
//
// Every Kotlin integer runs as one fusevm `i64`, so a 32-bit `Int` result has
// to be narrowed back after each arithmetic op or `Int.MAX_VALUE + 1` would
// print 2147483648 where Kotlin prints -2147483648. The narrowing is emitted
// PER SITE from the operands' static types, which is what lets `Int` and `Long`
// arithmetic coexist in one chunk: a `Long` operand simply skips it and keeps
// the full 64-bit i64 result.

/// The Kotlin function a binary operator is a CONVENTION for.
///
/// Kotlin's operators are not instructions bound to primitive types: `a + b`
/// *means* `a.plus(b)`, resolved as an ordinary member/extension against the
/// LEFT operand. The compiler emits the arithmetic op when it can prove both
/// sides are primitive numbers, and must resolve the convention otherwise —
/// emitting `Op::Sub` for `listOf(1, 2, 3) - 2` coerced the list HANDLE to a
/// number and answered `-2.0`.
///
/// Only the five arithmetic operators are named here. The comparison operators
/// are the separate `compareTo` convention (they answer a `Boolean` about its
/// sign, not the method's own value), and `==` is `equals`, already routed
/// through [`KT_OBJEQ_VM`].
fn operator_fn(op: BinOp) -> Option<&'static str> {
    Some(match op {
        BinOp::Add => "plus",
        BinOp::Sub => "minus",
        BinOp::Mul => "times",
        BinOp::Div => "div",
        BinOp::Mod => "rem",
        BinOp::Eq | BinOp::Ne | BinOp::RefEq | BinOp::RefNe => return None,
        BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => return None,
        BinOp::And | BinOp::Or => return None,
    })
}

/// The in-place `op=` convention paired with an arithmetic operator.
///
/// Kotlin resolves `a += b` two ways, and the choice is observable through an
/// alias. Against a `var` it is `a = a.plus(b)`, which REBINDS the name to a
/// fresh object; against a `val` holding a mutable collection it is
/// `a.plusAssign(b)`, which mutates the one object every alias shares. Only the
/// second is legal on a `val`, which is why `val m = mutableListOf(1, 2); m +=
/// 3` compiles at all.
fn operator_assign_fn(op: BinOp) -> Option<&'static str> {
    Some(match op {
        BinOp::Add => "plusAssign",
        BinOp::Sub => "minusAssign",
        _ => return None,
    })
}

/// Kotlin's binary numeric promotion for `+ - * / %`: a `Double` operand makes
/// the result `Double`, otherwise a `Long` operand makes it a 64-bit `Long`,
/// and everything else is a 32-bit `Int`.
///
/// An operand the frontend could not type leaves the RESULT untyped rather than
/// defaulting it to `Int`. The default is a claim about DISPLAY — an `Int` result
/// renders through the integer coercion — and a type variable instantiated at
/// `Double` then printed `4` where the reference toolchain prints `4.0`.
/// `Unknown` routes the display through the runtime-tagged stringifier, which
/// reads the width off the value instead of guessing it.
/// The [`KT_F32_ARITH`] payload for an arithmetic operator, or `None` for an
/// operator that is not one — the comparisons and the short-circuits, which a
/// `Float` operand does not divert from their native ops.
fn f32_op_code(op: BinOp) -> Option<u8> {
    Some(match op {
        BinOp::Add => crate::host::f32_op::ADD,
        BinOp::Sub => crate::host::f32_op::SUB,
        BinOp::Mul => crate::host::f32_op::MUL,
        BinOp::Div => crate::host::f32_op::DIV,
        BinOp::Mod => crate::host::f32_op::REM,
        _ => return None,
    })
}

fn promote(lt: Type, rt: Type) -> Type {
    if lt == Type::Unknown || rt == Type::Unknown {
        Type::Unknown
    } else if lt == Type::Double || rt == Type::Double {
        Type::Double
    } else if lt == Type::Float || rt == Type::Float {
        // `Float` outranks both integral widths and is outranked by `Double`,
        // so `1.0f + 1L` is a `Float` and `1.0f + 1.0` a `Double` — the same
        // order Kotlin's binary numeric promotion uses.
        Type::Float
    } else if lt == Type::Long || rt == Type::Long {
        Type::Long
    } else {
        Type::Int
    }
}

/// True when a receiver of type `t` cannot be an instance of a user class, so a
/// member call on it needs no runtime class-tag dispatch.
///
/// [`Type::Obj`], [`Type::Unit`] and [`Type::Unknown`] are excluded, and that is
/// the whole point: those are exactly the types a user instance wears, so a
/// receiver carrying one still has to be decided at run time.
fn is_primitive_recv(t: Type) -> bool {
    matches!(
        t,
        Type::Int
            | Type::Byte
            | Type::Short
            | Type::Long
            | Type::Float
            | Type::Double
            | Type::Boolean
            | Type::Char
            | Type::String
            | Type::NullableString
    )
}

/// True when `t` is a statically known operand of `Int` width. `Char` counts —
/// it is a 16-bit code unit, so `Char - Char` is inside `Int` either way.
///
/// [`Type::Unknown`] is deliberately excluded: a value whose type the frontend
/// could not resolve may well be a `Long`, and truncating one to 32 bits would
/// be a far worse error than leaving a rare `Int` overflow unwrapped.
/// `Some(v)` when the list has entries, `None` when it is empty — the shape a
/// resolver that must fall through to its next source needs.
fn nonempty(v: Vec<TypeArg>) -> Option<Vec<TypeArg>> {
    (!v.is_empty()).then_some(v)
}

/// Collect into `out` the address of every `when` in the tail of `body` (see
/// `Compiler::tail_whens`): its last statement, and recursively the tails of
/// that statement's `if` branches, `try` body and handlers, and `when` arms.
fn tail_whens(body: &[Stmt], out: &mut Vec<usize>) {
    let Some(last) = body.last() else {
        return;
    };
    let (w, ie, t) = match &last.kind {
        StmtKind::When(w) | StmtKind::Expr(Expr::When(w)) => (Some(w), None, None),
        StmtKind::If(ie) | StmtKind::Expr(Expr::If(ie)) => (None, Some(ie), None),
        StmtKind::Expr(Expr::Try(t)) => (None, None, Some(t)),
        _ => return,
    };
    if let Some(w) = w {
        out.push(w as *const WhenExpr as usize);
        for arm in &w.arms {
            tail_whens(&arm.body, out);
        }
    }
    if let Some(ie) = ie {
        tail_whens(&ie.then, out);
        if let Some(els) = &ie.els {
            tail_whens(els, out);
        }
    }
    if let Some(t) = t {
        tail_whens(&t.body, out);
        for c in &t.catches {
            tail_whens(&c.body, out);
        }
    }
}

/// The stdlib members declared on `List` (or arrays) and not on `Iterable`, so
/// a range — an `Iterable` — has none of them. Measured on kotlinc 2.4.21.
fn list_only_member(name: &str) -> bool {
    matches!(
        name,
        "reduceRight"
            | "reduceRightIndexed"
            | "reduceRightOrNull"
            | "reduceRightIndexedOrNull"
            | "foldRight"
            | "foldRightIndexed"
            | "asReversed"
            | "slice"
            | "binarySearch"
            | "dropLast"
            | "takeLast"
            | "dropLastWhile"
            | "takeLastWhile"
            | "getOrElse"
            | "getOrNull"
            | "subList"
            | "lastIndex"
            | "indices"
    )
}

/// The six numeric types — what a numeric declaration check applies to.
fn is_num_type(t: Type) -> bool {
    matches!(
        t,
        Type::Byte | Type::Short | Type::Int | Type::Long | Type::Float | Type::Double
    )
}

/// The arithmetic operators, whose result is the operands' promoted type.
fn arith_op(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
    )
}

/// The type an arithmetic operator on two numeric operands answers: the wider,
/// with `Byte`/`Short` promoted to `Int` first.
fn promote_num(a: Type, b: Type) -> Type {
    let (a, b) = (a.promoted(), b.promoted());
    [Type::Double, Type::Float, Type::Long]
        .into_iter()
        .find(|t| a == *t || b == *t)
        .unwrap_or(Type::Int)
}

/// A numeric type's Kotlin name, for a diagnostic.
fn num_label(t: Type) -> &'static str {
    match t {
        Type::Byte => "Byte",
        Type::Short => "Short",
        Type::Int => "Int",
        Type::Long => "Long",
        Type::Float => "Float",
        _ => "Double",
    }
}

/// The value of `e` when it is an integer literal, negated or not.
fn int_literal_of(e: &Expr) -> Option<i64> {
    match e {
        Expr::Int(n) => Some(*n),
        Expr::Unary {
            op: UnOp::Neg,
            expr,
        } => match **expr {
            Expr::Int(n) => Some(-n),
            _ => None,
        },
        _ => None,
    }
}

/// The conversion an `Int`-typed integer literal takes in a position typed
/// `want`, when `want` is one of the other integral widths a literal adopts.
fn int_literal_conv(want: Type) -> Option<&'static str> {
    match want {
        Type::Long => Some("toLong"),
        Type::Short => Some("toShort"),
        Type::Byte => Some("toByte"),
        _ => None,
    }
}

/// Whether a value of static type `t` needs a box in an erased position: the
/// types that share a runtime form with another one — `Float` with `Double`,
/// and `Long`, `Short` and `Byte` with `Int` — so only a box can say which.
fn boxes_width(t: Type) -> bool {
    matches!(t, Type::Float | Type::Long | Type::Byte | Type::Short)
}

/// `e` converted to `ty` when `ty` is a width `Int` arithmetic is narrowed
/// back into (`Byte`/`Short`), or `Int` itself, which `toInt()` reads a boxed
/// narrow value out of; any other `ty` leaves `e` as it is.
fn narrow_to(e: Expr, ty: Type) -> Expr {
    let name = match ty {
        Type::Byte => "toByte",
        Type::Short => "toShort",
        Type::Int => "toInt",
        _ => return e,
    };
    Expr::MethodCall {
        recv: Box::new(e),
        name: name.to_string(),
        args: Vec::new(),
        safe: false,
        line: 0,
    }
}

fn is_int_width(t: Type) -> bool {
    matches!(t, Type::Int | Type::Byte | Type::Short | Type::Char)
}

/// True when an operation on operands of these types produces a value that must
/// be narrowed to 32 bits: both operands are `Int`-width, so Kotlin computed the
/// result at `Int` precision.
fn narrows_to_int(lt: Type, rt: Type) -> bool {
    is_int_width(lt) && is_int_width(rt)
}

/// Widen a member's result type for a safe call `recv?.m()`, which yields null
/// whenever the receiver is null.
///
/// It matters for exactly the two types whose display skips the Kotlin
/// stringifier: a `String` renders through fusevm's native concat, which writes
/// an absent value as the EMPTY string rather than `null`, and a `Char` renders
/// through the code-unit op. Both widen to a type that stringifies through the
/// host, where `null` is spelled out. Every other type already routes there, so
/// they are returned unchanged and keep their sharper op selection.
///
/// Both the lowering ([`Compiler::compile_safe_member`]) and the coarse
/// inference ([`Compiler::infer`]) go through this, because a `+` picks its
/// display coercion from the INFERRED type of each side — so widening in only
/// one of the two would still print `"v=" + s?.uppercase()` without the `null`.
fn nullable_if_safe(t: Type, safe: bool) -> Type {
    if !safe {
        return t;
    }
    match t {
        Type::String => Type::NullableString,
        Type::Char => Type::Unknown,
        other => other,
    }
}

/// The `kotlin.text` members whose result on a `String` receiver is a `String`
/// whatever their arguments.
fn is_string_to_string(name: &str) -> bool {
    matches!(
        name,
        "repeat"
            | "padStart"
            | "padEnd"
            | "substring"
            | "substringBefore"
            | "substringAfter"
            | "substringBeforeLast"
            | "substringAfterLast"
            | "replace"
            | "replaceFirst"
            | "removePrefix"
            | "removeSuffix"
            | "removeSurrounding"
            | "trimStart"
            | "trimEnd"
            | "trimIndent"
            | "trimMargin"
            | "prependIndent"
            | "replaceIndent"
            | "take"
            | "takeLast"
            | "drop"
            | "dropLast"
            | "reversed"
            | "replaceFirstChar"
            | "capitalize"
            | "decapitalize"
    )
}

fn method_ret_type(name: &str) -> Type {
    match name {
        "length" | "code" | "lastIndex" => Type::Int,
        // The width conversions. A `Byte`/`Short` result is promoted back to
        // `Int` by any operator it meets (see `Type::promoted`).
        "toInt" => Type::Int,
        "toByte" => Type::Byte,
        "toShort" => Type::Short,
        "toLong" => Type::Long,
        "toDouble" => Type::Double,
        "toFloat" => Type::Float,
        "isEmpty" | "isNotEmpty" => Type::Boolean,
        "toChar" | "digitToChar" => Type::Char,
        // The in-place mutators answer `Unit`, which prints as `kotlin.Unit`.
        // (`reverse` is not among them: `StringBuilder.reverse()` answers the
        // builder.)
        "sort" | "sortDescending" | "shuffle" | "fill" | "addFirst" | "addLast" | "setLength"
        | "setCharAt" | "putAll" => Type::Unit,
        "uppercase" | "toUpperCase" | "lowercase" | "toLowerCase" | "trim" | "toString" => {
            Type::String
        }
        _ => Type::Unknown,
    }
}

/// The higher-order collection methods that take a first-class lambda value and
/// route to the `KT_COLL_HOF` builtin (see [`crate::host::coll_hof`]).
fn is_coll_hof(name: &str) -> bool {
    matches!(
        name,
        "map"
            // The `…To(destination)` forms; see [`into_base`].
            | "filterTo"
            | "filterNotTo"
            | "filterIndexedTo"
            | "mapTo"
            | "mapIndexedTo"
            | "mapNotNullTo"
            | "mapIndexedNotNullTo"
            | "flatMapTo"
            | "associateTo"
            | "associateByTo"
            | "associateWithTo"
            | "groupByTo"
            | "mapKeysTo"
            | "mapValuesTo"
            | "mapIndexed"
            | "flatMap"
            | "filter"
            | "filterNot"
            | "partition"
            | "takeWhile"
            | "dropWhile"
            | "takeLastWhile"
            | "dropLastWhile"
            | "firstOrNull"
            | "lastOrNull"
            | "forEach"
            | "onEach"
            | "mapNotNull"
            | "flatMapIndexed"
            | "mapIndexedNotNull"
            | "runningFold"
            | "scan"
            | "runningReduce"
            | "scanReduce"
            | "fold"
            | "foldRight"
            | "reduce"
            | "reduceOrNull"
            | "reduceRight"
            | "reduceRightOrNull"
            | "foldIndexed"
            | "foldRightIndexed"
            | "runningFoldIndexed"
            | "scanIndexed"
            | "reduceIndexed"
            | "reduceIndexedOrNull"
            | "runningReduceIndexed"
            | "reduceRightIndexed"
            | "reduceRightIndexedOrNull"
            | "any"
            | "all"
            | "none"
            | "count"
            | "sumOf"
            | "maxByOrNull"
            | "maxBy"
            | "minByOrNull"
            | "minBy"
            | "sortedBy"
            | "sortedByDescending"
            | "sortBy"
            | "sortByDescending"
            | "associate"
            | "associateBy"
            | "associateWith"
            | "groupBy"
            | "groupingBy"
            | "aggregate"
            // The searching predicates. Each also has a no-argument member
            // spelling (`list.first()`), which the `!args.is_empty()` guard at
            // the call site keeps on the plain path.
            | "first"
            | "last"
            | "find"
            | "findLast"
            | "single"
            | "singleOrNull"
            | "indexOfFirst"
            | "indexOfLast"
            | "filterIndexed"
            | "forEachIndexed"
            | "maxOf"
            | "minOf"
            | "maxOfOrNull"
            | "minOfOrNull"
            | "mapValues"
            | "mapKeys"
            | "filterKeys"
            | "filterValues"
            | "sortedWith"
            | "sortWith"
            | "maxWithOrNull"
            | "minWithOrNull"
            | "distinctBy"
            | "firstNotNullOf"
            | "firstNotNullOfOrNull"
            // `ifEmpty`/`ifBlank`/`replaceFirstChar`/`getOrPut` take a lambda in
            // their ONLY overload, so they belong here rather than among the
            // optional forms — but none is element-wise, and each answers before
            // the shared per-element walk (see [`crate::host::coll_hof`]).
            | "ifEmpty"
            | "ifBlank"
            | "replaceFirstChar"
            | "getOrPut"
            | "removeIf"
            | "replaceAll"
            | "merge"
            | "compute"
            | "computeIfAbsent"
            | "computeIfPresent"
            | "maxWith"
            | "minWith"
    )
}

/// The collection methods that take a lambda in ONE of their overloads and a
/// plain value in the others — `chunked(n)` vs `chunked(n) { … }`. They route to
/// [`crate::host::coll_hof`] only when a lambda is actually written, so the
/// no-lambda spelling keeps reaching the member dispatch.
fn is_optional_hof(name: &str) -> bool {
    matches!(
        name,
        // `trim`/`trimStart`/`trimEnd` belong here rather than in
        // [`is_coll_hof`] because their no-lambda spelling is the whitespace
        // trim, a plain `String` member — only the predicate form iterates.
        "chunked"
            | "windowed"
            | "zip"
            | "joinToString"
            | "getOrElse"
            | "elementAtOrElse"
            | "removeAll"
            | "retainAll"
            | "trim"
            | "trimStart"
            | "trimEnd"
            | "zipWithNext"
    )
}

/// What a stdlib member's parameter falls back to when the call omits it.
enum Dflt {
    /// No default — omitting it is an error, as it is on Kotlin.
    Required,
    /// Compile a literal `null`. Every host member whose parameter takes this
    /// reads an absent value as its own default (`padStart`'s `padChar` is a
    /// space, `indexOf`'s `startIndex` is 0).
    Absent,
    Str(&'static str),
    Int(i64),
    Bool(bool),
}

/// The parameter list of a stdlib member that is worth naming arguments on —
/// the ones with several optional parameters, where positional order is the
/// part a reader cannot see.
///
/// Every optional parameter carries its DEFAULT rather than a hole, so a call
/// that names a later parameter and skips an earlier one still compiles to the
/// value Kotlin would have passed. Filling a skipped parameter with `null` and
/// hoping the host reads it as absent is right for some members and silently
/// wrong for others (`windowed`'s `step` would become 0, not 1).
fn builtin_params(name: &str) -> Option<&'static [(&'static str, Dflt)]> {
    Some(match name {
        "joinToString" => &[
            ("separator", Dflt::Str(", ")),
            ("prefix", Dflt::Str("")),
            ("postfix", Dflt::Str("")),
            ("limit", Dflt::Int(-1)),
            ("truncated", Dflt::Str("...")),
        ],
        "toCharArray" => &[("startIndex", Dflt::Int(0)), ("endIndex", Dflt::Absent)],
        "binarySearch" => &[
            ("element", Dflt::Required),
            ("fromIndex", Dflt::Int(0)),
            ("toIndex", Dflt::Absent),
        ],
        "copyInto" => &[
            ("destination", Dflt::Required),
            ("destinationOffset", Dflt::Int(0)),
            ("startIndex", Dflt::Int(0)),
            ("endIndex", Dflt::Absent),
        ],
        "windowed" => &[
            ("size", Dflt::Required),
            ("step", Dflt::Int(1)),
            ("partialWindows", Dflt::Bool(false)),
        ],
        "padStart" | "padEnd" => &[("length", Dflt::Required), ("padChar", Dflt::Absent)],
        // The `ignoreCase` family. Every one of these has an overload whose
        // last parameter is the flag, and the host tells the flag apart from a
        // `startIndex` by TYPE, so naming either one binds the right slot.
        "indexOf" | "lastIndexOf" => &[
            ("string", Dflt::Required),
            ("startIndex", Dflt::Absent),
            ("ignoreCase", Dflt::Bool(false)),
        ],
        "startsWith" => &[
            ("prefix", Dflt::Required),
            ("startIndex", Dflt::Int(0)),
            ("ignoreCase", Dflt::Bool(false)),
        ],
        "endsWith" => &[
            ("suffix", Dflt::Required),
            ("ignoreCase", Dflt::Bool(false)),
        ],
        "contains" => &[("other", Dflt::Required), ("ignoreCase", Dflt::Bool(false))],
        "equals" | "compareTo" | "contentEquals" => {
            &[("other", Dflt::Required), ("ignoreCase", Dflt::Bool(false))]
        }
        "commonPrefixWith" | "commonSuffixWith" => {
            &[("other", Dflt::Required), ("ignoreCase", Dflt::Bool(false))]
        }
        "indexOfAny" | "lastIndexOfAny" | "findAnyOf" | "findLastAnyOf" => &[
            ("strings", Dflt::Required),
            ("startIndex", Dflt::Absent),
            ("ignoreCase", Dflt::Bool(false)),
        ],
        "regionMatches" => &[
            ("thisOffset", Dflt::Required),
            ("other", Dflt::Required),
            ("otherOffset", Dflt::Required),
            ("length", Dflt::Required),
            ("ignoreCase", Dflt::Bool(false)),
        ],
        "substring" => &[("startIndex", Dflt::Required), ("endIndex", Dflt::Absent)],
        "replace" | "replaceFirst" => &[
            ("oldValue", Dflt::Required),
            ("newValue", Dflt::Required),
            ("ignoreCase", Dflt::Bool(false)),
        ],
        "chunked" => &[("size", Dflt::Required)],
        "take" | "drop" | "takeLast" | "dropLast" => &[("n", Dflt::Required)],
        "repeat" => &[("n", Dflt::Required)],
        "coerceIn" => &[
            ("minimumValue", Dflt::Required),
            ("maximumValue", Dflt::Required),
        ],
        _ => return None,
    })
}

/// Rewrite a stdlib member's arguments into positional order, filling every
/// parameter the call did not supply with its default.
///
/// Kotlin's own rules are enforced: positional arguments come first, each name
/// binds a parameter that exists, and no parameter is bound twice.
fn bind_named_builtin(name: &str, args: &[Expr]) -> Result<Vec<Expr>, String> {
    // A trailing lambda after named arguments (`joinToString(separator = "") {
    // … }`) is the member's last, function-typed parameter. The slot tables
    // below list only the value parameters, and the host finds a lambda by its
    // kind, so it is set aside, the rest bound, and it goes back on the end.
    if let [head @ .., lambda @ Expr::Lambda { .. }] = args {
        if head.iter().any(|a| matches!(a, Expr::Named { .. })) {
            let mut out = bind_named_builtin(name, head)?;
            out.push(lambda.clone());
            return Ok(out);
        }
    }
    // `split(vararg delimiters: String, ignoreCase: Boolean = false,
    // limit: Int = 0)` cannot be a [`builtin_params`] row: its first parameter
    // is a VARARG, so a positional slot table would bind the second delimiter
    // of `split("a", "b")` to `ignoreCase`. The two optional parameters are
    // therefore lifted out by name and appended after the delimiters, where the
    // host tells them apart by TYPE — a delimiter is a `String` or a `Char`,
    // never an `Int` or a `Boolean`.
    if matches!(name, "split" | "splitToSequence") {
        let mut out: Vec<Expr> = Vec::with_capacity(args.len());
        let mut tail: Vec<Expr> = Vec::new();
        for a in args {
            match a {
                Expr::Named { name: arg, value } if arg == "limit" || arg == "ignoreCase" => {
                    tail.push((**value).clone())
                }
                Expr::Named { name: arg, .. } => {
                    return Err(format!("{name} has no parameter `{arg}`"))
                }
                other => out.push(other.clone()),
            }
        }
        out.extend(tail);
        return Ok(out);
    }
    let Some(params) = builtin_params(name) else {
        let named = args
            .iter()
            .find_map(|a| match a {
                Expr::Named { name, .. } => Some(name.clone()),
                _ => None,
            })
            .unwrap_or_default();
        return Err(format!(
            "named argument `{named}` is not supported for this callee"
        ));
    };

    let mut slots: Vec<Option<&Expr>> = vec![None; params.len()];
    let mut seen_named = false;
    for (i, a) in args.iter().enumerate() {
        let Expr::Named { name: arg, value } = a else {
            if seen_named {
                return Err(format!(
                    "{name}: a positional argument cannot follow a named one"
                ));
            }
            if i >= slots.len() {
                return Err(format!("{name}: too many arguments"));
            }
            slots[i] = Some(a);
            continue;
        };
        seen_named = true;
        let Some(at) = params.iter().position(|(p, _)| p == arg) else {
            return Err(format!("{name} has no parameter `{arg}`"));
        };
        if slots[at].is_some() {
            return Err(format!("{name}: parameter `{arg}` is bound twice"));
        }
        slots[at] = Some(value);
    }

    // Written order, as for a user call: `joinToString(postfix = p(),
    // separator = s())` runs `p` first. See [`hoist_written_order`].
    let hoisted = hoist_written_order(&slots, args, false);

    // Trailing defaults are dropped rather than passed: several host members
    // distinguish "absent" from "the default value" (`substring`'s `endIndex`
    // is the receiver's length, which no literal here knows).
    let last = slots.iter().rposition(|s| s.is_some());
    let mut out = Vec::new();
    for (i, (pname, dflt)) in params.iter().enumerate() {
        // Spelled out rather than `Option::is_none_or`, which is stable only
        // since 1.82 — this crate declares 1.80.
        match last {
            None => break,
            Some(l) if i > l => break,
            Some(_) => {}
        }
        let read = hoisted.as_ref().and_then(|h| h.1[i].as_ref());
        out.push(match read.or(slots[i]) {
            Some(e) => e.clone(),
            None => match dflt {
                Dflt::Required => {
                    return Err(format!("{name}: no value passed for parameter `{pname}`"))
                }
                Dflt::Absent => Expr::Null,
                Dflt::Str(s) => Expr::Str(vec![StrExpr::Text(s.to_string())]),
                Dflt::Int(n) => Expr::Int(*n),
                Dflt::Bool(b) => Expr::Bool(*b),
            },
        });
    }
    if let (Some((binds, _)), Some(first)) = (hoisted, out.first_mut()) {
        let value = std::mem::replace(first, Expr::Null);
        *first = Expr::Seq {
            binds,
            value: Box::new(value),
        };
    }
    Ok(out)
}

/// Whether `e` is a lambda literal — what decides an [`is_optional_hof`] call.
fn is_lambda(e: &Expr) -> bool {
    matches!(e, Expr::Lambda { .. })
}

/// A function literal written in place: a lambda or a callable reference
/// (`String::length`, `::key`), each of which compiles to a closure.
fn is_selector(e: &Expr) -> bool {
    matches!(e, Expr::Lambda { .. } | Expr::FunRef { .. })
}

/// Static result type of a higher-order collection method, for display/`==` op
/// selection. Collection-returning methods yield a heap `Obj`; the rest are
/// coarse (`Unknown` display routes through the generic Kotlin stringifier).
/// The `…To(destination)` forms of the higher-order members, as the member
/// whose result they add (or put) into the destination: `filterTo` is
/// `filter`, `groupByTo` is `groupBy`. `None` for every other name.
fn into_base(name: &str) -> Option<&'static str> {
    Some(match name {
        "filterTo" => "filter",
        "filterNotTo" => "filterNot",
        "filterIndexedTo" => "filterIndexed",
        "mapTo" => "map",
        "mapIndexedTo" => "mapIndexed",
        "mapNotNullTo" => "mapNotNull",
        "mapIndexedNotNullTo" => "mapIndexedNotNull",
        "flatMapTo" => "flatMap",
        "associateTo" => "associate",
        "associateByTo" => "associateBy",
        "associateWithTo" => "associateWith",
        "groupByTo" => "groupBy",
        "mapKeysTo" => "mapKeys",
        "mapValuesTo" => "mapValues",
        _ => return None,
    })
}

fn hof_ret_type(name: &str) -> Type {
    match name {
        _ if into_base(name).is_some() => Type::Obj,
        "map" | "mapIndexed" | "flatMap" | "filter" | "filterNot" | "partition" | "takeWhile"
        | "dropWhile" | "takeLastWhile" | "dropLastWhile" | "sortedBy" | "sortedByDescending"
        | "associate" | "associateBy" | "associateWith" | "groupBy" | "groupingBy" => Type::Obj,
        "filterIndexed" | "mapValues" | "mapKeys" | "sortedWith" | "chunked" | "windowed"
        | "zip" | "filterKeys" | "filterValues" | "zipWithNext" => Type::Obj,
        "forEach" | "forEachIndexed" | "sortBy" | "sortByDescending" | "sortWith"
        | "replaceAll" => Type::Unit,
        "any" | "all" | "none" => Type::Boolean,
        "count" | "indexOfFirst" | "indexOfLast" => Type::Int,
        "joinToString" => Type::String,
        _ => Type::Unknown,
    }
}

// ── Whole-body predicates (FFI detection, exception detection) ─────────────
//
// Both questions the compiler asks up front — “does this program contain a
// `rust { … }` block?” and “does it contain a `try`/`throw`?” — are the same
// recursive walk over every expression a body can reach, so they share one
// visitor. Adding an AST node therefore only has to teach [`expr_any`] about it.

/// True when any expression reachable from `body` satisfies `f`.
fn body_any(body: &[Stmt], f: &dyn Fn(&Expr) -> bool) -> bool {
    body.iter().any(|s| match &s.kind {
        StmtKind::Empty => false,
        StmtKind::Let { init, .. } => expr_any(init, f),
        StmtKind::Assign { value, .. } => expr_any(value, f),
        StmtKind::SetMember { recv, value, .. } => expr_any(recv, f) || expr_any(value, f),
        StmtKind::SetIndex {
            recv, index, value, ..
        } => expr_any(recv, f) || expr_any(index, f) || expr_any(value, f),
        StmtKind::Destructure { init, .. } => expr_any(init, f),
        StmtKind::LocalFun(lf) => body_any(&lf.body, f),
        StmtKind::Return(Some(e)) => expr_any(e, f),
        StmtKind::Return(None) => false,
        StmtKind::While { cond, body, .. } | StmtKind::DoWhile { cond, body, .. } => {
            expr_any(cond, f) || body_any(body, f)
        }
        StmtKind::For {
            start,
            end,
            step,
            body,
            ..
        } => {
            expr_any(start, f)
                || expr_any(end, f)
                || step.as_ref().is_some_and(|e| expr_any(e, f))
                || body_any(body, f)
        }
        StmtKind::ForIn { iter, body, .. } => expr_any(iter, f) || body_any(body, f),
        StmtKind::Break(_) | StmtKind::Continue(_) => false,
        StmtKind::If(ie) => if_any(ie, f),
        StmtKind::When(w) => when_any(w, f),
        StmtKind::Expr(e) => expr_any(e, f),
    })
}

fn if_any(ie: &IfExpr, f: &dyn Fn(&Expr) -> bool) -> bool {
    expr_any(&ie.cond, f)
        || body_any(&ie.then, f)
        || ie.els.as_deref().is_some_and(|b| body_any(b, f))
}

fn when_any(w: &WhenExpr, f: &dyn Fn(&Expr) -> bool) -> bool {
    w.subject.as_deref().is_some_and(|e| expr_any(e, f))
        || w.arms.iter().any(|arm| {
            body_any(&arm.body, f)
                || match &arm.guard {
                    WhenGuard::Else => false,
                    WhenGuard::Conds(conds) => conds.iter().any(|c| match c {
                        WhenCond::Expr(e) => expr_any(e, f),
                        WhenCond::InRange { start, end, .. } => {
                            expr_any(start, f) || expr_any(end, f)
                        }
                        WhenCond::In { container, .. } => expr_any(container, f),
                        WhenCond::Is { .. } => false,
                    }),
                }
        })
}

fn expr_any(e: &Expr, f: &dyn Fn(&Expr) -> bool) -> bool {
    if f(e) {
        return true;
    }
    match e {
        Expr::Call { args, .. } => args.iter().any(|a| expr_any(a, f)),
        Expr::Invoke { target, args, .. } => {
            expr_any(target, f) || args.iter().any(|a| expr_any(a, f))
        }
        Expr::Member { recv, .. } => expr_any(recv, f),
        Expr::MethodCall { recv, args, .. } => {
            expr_any(recv, f) || args.iter().any(|a| expr_any(a, f))
        }
        Expr::Named { value, .. } => expr_any(value, f),
        Expr::Spread(inner) => expr_any(inner, f),
        Expr::As { value, .. } => expr_any(value, f),
        Expr::Unary { expr, .. } => expr_any(expr, f),
        Expr::Binary { l, r, .. } => expr_any(l, f) || expr_any(r, f),
        Expr::Elvis { left, right } => expr_any(left, f) || expr_any(right, f),
        Expr::NotNull(inner) => expr_any(inner, f),
        Expr::Index { recv, index, .. } => expr_any(recv, f) || expr_any(index, f),
        Expr::Pair { first, second } => expr_any(first, f) || expr_any(second, f),
        Expr::Range { start, end, .. } => expr_any(start, f) || expr_any(end, f),
        Expr::Step { recv, by } => expr_any(recv, f) || expr_any(by, f),
        Expr::In {
            value, container, ..
        } => expr_any(value, f) || expr_any(container, f),
        Expr::Is { value, .. } => expr_any(value, f),
        Expr::IncDec { target, .. } => expr_any(target, f),
        Expr::Seq { binds, value } => {
            binds.iter().any(|(_, b)| expr_any(b, f)) || expr_any(value, f)
        }
        Expr::Lambda { body, .. } => body_any(body, f),
        // A callable reference names a function; nothing inside it is an
        // expression of the enclosing body except an explicit bound receiver.
        Expr::FunRef { recv, .. } => recv.as_deref().is_some_and(|r| expr_any(r, f)),
        Expr::If(ie) => if_any(ie, f),
        Expr::When(w) => when_any(w, f),
        Expr::Try(t) => {
            body_any(&t.body, f)
                || t.catches.iter().any(|c| body_any(&c.body, f))
                || body_any(&t.finally_body, f)
        }
        Expr::Jump(s) => body_any(std::slice::from_ref(s.as_ref()), f),
        Expr::Throw(inner) => expr_any(inner, f),
        Expr::Str(parts) => parts.iter().any(|p| match p {
            StrExpr::Expr(e) => expr_any(e, f),
            StrExpr::Text(_) => false,
        }),
        Expr::Int(_)
        | Expr::Long(_)
        | Expr::Float(_)
        | Expr::Float32(_)
        | Expr::Bool(_)
        | Expr::Char(_)
        | Expr::Null
        | Expr::LateinitUnset
        | Expr::Super { .. }
        | Expr::Var(_) => false,
    }
}

/// True if any statement in `body` (recursively) evaluates a `__rust_compile`
/// call — the desugar target of a `rust { ... }` block.
fn body_has_ffi(body: &[Stmt]) -> bool {
    body_any(
        body,
        &|e| matches!(e, Expr::Call { name, .. } if name == RUST_COMPILE),
    )
}

/// True when the program contains a `try` or a `throw` anywhere — in `main`, a
/// free `fun`, a method, or a lambda body. Only such a program pays for the
/// per-statement unwind checks and the suppressible print builtins.
/// Whether a non-local `return` sits anywhere in `body` — in a lambda written
/// in it, at any depth.
fn has_nonlocal_return(body: &[Stmt]) -> bool {
    body_any(
        body,
        &|e| matches!(e, Expr::Call { name, .. } if name == NONLOCAL_RETURN),
    )
}

pub fn uses_exceptions(program: &Program) -> bool {
    // `runCatching` catches, so a program containing one needs the pending-slot
    // machinery even with no `try` written anywhere. So do `Result.success` and
    // `Result.failure`, which `compile_member` lowers ONTO `runCatching` — and
    // `failure` onto a `throw` inside it, which without the machinery would
    // abort the program instead of being captured. This runs before any scope
    // exists, so the receiver is matched by spelling; a program that shadows
    // `Result` only pays for machinery it does not use.
    let has = |body: &[Stmt]| {
        body_any(body, &|e| match e {
            Expr::Try(_) | Expr::Throw(_) => true,
            // A non-local `return` travels on the same unwind checks.
            Expr::Call { name, .. } => {
                name == "runCatching" || name == NONLOCAL_RETURN || name == LABELED_RETURN
            }
            Expr::MethodCall { recv, name, .. } => {
                name == "runCatching"
                    || (matches!(name.as_str(), "success" | "failure")
                        && matches!(&**recv, Expr::Var(v) if v == "Result"))
            }
            _ => false,
        })
    };
    program.funs.iter().any(|f| has(&f.body))
        || program
            .classes
            .iter()
            .any(|c| c.methods.iter().any(|m| has(&m.body)))
        || program.props.iter().any(|p| {
            body_any(
                std::slice::from_ref(&Stmt::new(0, StmtKind::Expr(p.init.clone()))),
                &|e| matches!(e, Expr::Try(_) | Expr::Throw(_)),
            )
        })
}

/// The built-in members an unbound reference names as a TWO-parameter function
/// — the receiver and one argument — keyed by the receiver type. Kotlin reads
/// the arity off the member's declaration; the frontend has no declaration for
/// a stdlib member, so the members whose only overloads take exactly one
/// argument are listed here.
fn builtin_binary_member(ty: &str, name: &str) -> bool {
    match ty {
        "Int" | "Long" | "Short" | "Byte" => matches!(
            name,
            "plus"
                | "minus"
                | "times"
                | "div"
                | "rem"
                | "floorDiv"
                | "compareTo"
                | "coerceAtLeast"
                | "coerceAtMost"
                | "and"
                | "or"
                | "xor"
                | "shl"
                | "shr"
                | "ushr"
                | "rangeTo"
                | "until"
        ),
        "Double" | "Float" => matches!(
            name,
            "plus"
                | "minus"
                | "times"
                | "div"
                | "rem"
                | "mod"
                | "compareTo"
                | "coerceAtLeast"
                | "coerceAtMost"
        ),
        "String" => matches!(name, "plus" | "compareTo" | "repeat"),
        "Boolean" => matches!(name, "and" | "or" | "xor" | "compareTo"),
        "Char" => matches!(name, "compareTo" | "rangeTo"),
        _ => false,
    }
}

/// The `java.util` collection classes whose constructors the frontend lowers
/// under their bare names, and so also under the fully qualified spelling.
fn is_jdk_collection_ctor(name: &str) -> bool {
    matches!(
        name,
        "TreeMap"
            | "LinkedList"
            | "TreeSet"
            | "HashMap"
            | "HashSet"
            | "LinkedHashMap"
            | "LinkedHashSet"
            | "ArrayList"
    )
}

/// Every name `e` spells — variable reads, calls, members — with none of the
/// implicit receivers [`mentioned_names`] adds. Used to decide what a parameter
/// default depends on.
fn expr_names(e: &Expr) -> HashSet<String> {
    let out = RefCell::new(HashSet::new());
    expr_any(e, &|x| {
        if let Expr::Var(n)
        | Expr::Call { name: n, .. }
        | Expr::Member { name: n, .. }
        | Expr::MethodCall { name: n, .. } = x
        {
            out.borrow_mut().insert(n.clone());
        }
        false
    });
    out.into_inner()
}

/// Whether evaluating `e` can neither have an effect nor observe one — a
/// literal, a lambda, or a name. Everything else (a call, an operator the
/// program may have overloaded, an index) is treated as effectful.
fn is_inert(e: &Expr) -> bool {
    match e {
        Expr::Int(_)
        | Expr::Long(_)
        | Expr::Float(_)
        | Expr::Float32(_)
        | Expr::Bool(_)
        | Expr::Char(_)
        | Expr::Null
        | Expr::Var(_)
        | Expr::Lambda { .. }
        | Expr::FunRef { recv: None, .. } => true,
        Expr::Str(parts) => parts.iter().all(|p| matches!(p, StrExpr::Text(_))),
        _ => false,
    }
}

/// Distinct names for the hidden locals [`hoist_written_order`] binds.
static HOIST_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Evaluate a call's arguments in the order they were WRITTEN.
///
/// [`Compiler::expand_args`] hands the emit sites one expression per
/// parameter, in declaration order, so `f(b = g(), a = h())` against
/// `fun f(a, b)` would run `h` before `g`; Kotlin runs `g` first. When the
/// written order differs from the declaration order and some argument is not
/// inert, every argument that is not a literal or lambda is bound to a hidden
/// local in written order and read back from it in its own position.
///
/// Returns the `(name, expression)` bindings and, per parameter, the
/// replacement read — or `None` when the order is already right.
#[allow(clippy::type_complexity)]
fn hoist_written_order(
    slots: &[Option<&Expr>],
    head: &[Expr],
    has_vararg: bool,
) -> Option<(Vec<(String, Expr)>, Vec<Option<Expr>>)> {
    if has_vararg {
        return None;
    }
    let written_at = |a: &Expr| {
        head.iter().position(|h| {
            std::ptr::eq(h, a)
                || matches!(h, Expr::Named { value, .. } if std::ptr::eq(&**value, a))
        })
    };
    let order: Vec<Option<usize>> = slots.iter().map(|s| s.and_then(written_at)).collect();
    let given: Vec<usize> = (0..slots.len()).filter(|i| order[*i].is_some()).collect();
    let in_order = given.windows(2).all(|w| order[w[0]] < order[w[1]]);
    let all_inert = given
        .iter()
        .all(|i| slots[*i].is_some_and(|a| is_inert(a) && !matches!(a, Expr::Var(_))));
    let any_effect = given
        .iter()
        .any(|i| slots[*i].is_some_and(|a| !is_inert(a)));
    if in_order || !any_effect || all_inert {
        return None;
    }
    let mut by_written: Vec<usize> = given
        .into_iter()
        .filter(|i| slots[*i].is_some_and(|a| !matches!(a, Expr::Lambda { .. }) && !is_literal(a)))
        .collect();
    by_written.sort_by_key(|i| order[*i]);
    let id = HOIST_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut binds = Vec::new();
    let mut reads: Vec<Option<Expr>> = vec![None; slots.len()];
    for i in by_written {
        let name = format!("$arg{id}${i}");
        binds.push((name.clone(), slots[i]?.clone()));
        reads[i] = Some(Expr::Var(name));
    }
    Some((binds, reads))
}

/// A literal constant — evaluated the same wherever it sits in an argument list.
fn is_literal(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Int(_)
            | Expr::Long(_)
            | Expr::Float(_)
            | Expr::Float32(_)
            | Expr::Bool(_)
            | Expr::Char(_)
            | Expr::Null
    ) || matches!(e, Expr::Str(parts) if parts.iter().all(|p| matches!(p, StrExpr::Text(_))))
}

/// The value the JVM zero-fills a field of declared type `ty` with: `0`, `0.0`,
/// `false` or `\u0000` for a primitive, `null` for everything else.
fn jvm_default(ty: Type) -> Expr {
    match ty {
        Type::Int => Expr::Int(0),
        Type::Long => Expr::Long(0),
        Type::Float => Expr::Float32(0.0),
        Type::Double => Expr::Float(0.0),
        Type::Boolean => Expr::Bool(false),
        Type::Char => Expr::Char(0),
        _ => Expr::Null,
    }
}

/// The type a bare literal initializer gives an unannotated declaration, or
/// `Unknown` when the initializer is anything else.
fn literal_type(e: &Expr) -> Type {
    match e {
        Expr::Int(_) => Type::Int,
        Expr::Long(_) => Type::Long,
        Expr::Float(_) => Type::Double,
        Expr::Float32(_) => Type::Float,
        Expr::Bool(_) => Type::Boolean,
        Expr::Char(_) => Type::Char,
        _ => Type::Unknown,
    }
}

/// A [`Type`] as the integer a synthesized call argument can carry.
fn type_code(t: Type) -> i64 {
    match t {
        Type::Int => 0,
        Type::Long => 1,
        Type::Double => 2,
        Type::Float => 3,
        Type::Boolean => 4,
        Type::Char => 5,
        Type::String => 6,
        Type::Obj => 7,
        _ => 8,
    }
}

/// The inverse of [`type_code`].
fn type_from_code(c: i64) -> Type {
    match c {
        0 => Type::Int,
        1 => Type::Long,
        2 => Type::Double,
        3 => Type::Float,
        4 => Type::Boolean,
        5 => Type::Char,
        6 => Type::String,
        7 => Type::Obj,
        _ => Type::Unknown,
    }
}

/// `a` wrapped in the [`RECV_LAMBDA`] intrinsic, when it is a lambda literal
/// bound to a parameter whose function type has a receiver; `None` otherwise.
fn recv_lambda(p: &Param, a: &Expr) -> Option<Expr> {
    let (Some(r), Expr::Lambda { .. }) = (&p.fn_recv, a) else {
        return None;
    };
    Some(Expr::Call {
        name: RECV_LAMBDA.to_string(),
        args: vec![
            a.clone(),
            Expr::Int(r.extra as i64),
            Expr::Int(type_code(r.ty)),
            Expr::Str(vec![StrExpr::Text(r.class.clone().unwrap_or_default())]),
        ],
        line: 0,
    })
}

/// Whether `name` with `argc` arguments is a `java.lang.System` static or a
/// `kotlin.system` function [`Compiler::compile_system`] lowers.
fn is_system_member(name: &str, argc: usize) -> bool {
    matches!(
        (name, argc),
        (
            "exit" | "exitProcess" | "getenv" | "measureTimeMillis" | "measureNanoTime",
            1
        ) | ("currentTimeMillis" | "nanoTime" | "lineSeparator", 0)
    )
}

impl Compiler {
    /// The `System` statics, `exitProcess` and the `measure…` timers — all one
    /// host builtin ([`KT_SYSTEM`]) keyed by member name. The `measure…` forms
    /// read the clock, run the block, and ask the host for the elapsed time.
    fn compile_system(
        &mut self,
        sc: &mut Scope,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<Type, String> {
        let (member, ty) = match name {
            "exit" | "exitProcess" => ("exit", Type::Unit),
            "currentTimeMillis" | "nanoTime" => (name, Type::Long),
            "lineSeparator" => (name, Type::String),
            "sleep" => (name, Type::Unit),
            "getenv" => (name, Type::Unknown),
            "err.println" | "err.print" => (name, Type::Unit),
            "readLine" => (name, Type::Unknown),
            "readln" => (name, Type::String),
            "measureTimeMillis" | "measureNanoTime" => {
                let elapsed = if name == "measureTimeMillis" {
                    "elapsedMillis"
                } else {
                    "elapsedNanos"
                };
                let start = sc.temp();
                let nidx = self.b.add_constant(Value::str("nanoTime"));
                self.b.emit(Op::LoadConst(nidx), line);
                self.b.emit(Op::CallBuiltin(KT_SYSTEM, 0), line);
                self.b.emit(Op::SetSlot(start), line);
                self.compile_expr(sc, &args[0])?;
                self.b.emit(Op::CallBuiltin(KT_CLOSURE_CALL, 0), line);
                self.b.emit(Op::Pop, line);
                self.b.emit(Op::GetSlot(start), line);
                let eidx = self.b.add_constant(Value::str(elapsed));
                self.b.emit(Op::LoadConst(eidx), line);
                self.b.emit(Op::CallBuiltin(KT_SYSTEM, 1), line);
                return Ok(Type::Long);
            }
            _ => return Err(format!("unresolved reference: System.{name}")),
        };
        for a in args {
            let t = self.compile_expr(sc, a)?;
            if member.starts_with("err.") {
                self.emit_display(t);
            }
        }
        let nidx = self.b.add_constant(Value::str(member));
        self.b.emit(Op::LoadConst(nidx), line);
        self.b
            .emit(Op::CallBuiltin(KT_SYSTEM, args.len() as u8), line);
        Ok(ty)
    }
}

impl Compiler {
    /// The static result type of `recv.name(..)` when the table in
    /// [`method_ret_type`] has none: a `String` receiver's [`is_string_to_string`]
    /// members answer a `String`, and a `Long` receiver's arithmetic, bitwise
    /// and clamping members answer a `Long` too, and naming it lets the value be
    /// boxed (`xs.map { it.toLong().coerceAtMost(3) }`) where a result of
    /// unknown width reads back as an `Int`.
    fn long_member_ret(&self, sc: &Scope, recv: &Expr, name: &str, args: &[Expr]) -> Type {
        // `mod` answers the DIVISOR's width: `Int.mod(Long)` is a `Long`,
        // `Long.mod(Int)` an `Int` — unlike `rem`, which widens.
        if name == "mod" && args.len() == 1 {
            match (self.infer(sc, recv), self.infer(sc, &args[0])) {
                (Type::Int | Type::Long, Type::Long) => return Type::Long,
                (Type::Long, Type::Int) => return Type::Int,
                _ => {}
            }
        }
        let ty = method_ret_type(name);
        let preserves_long = matches!(
            name,
            "plus"
                | "minus"
                | "times"
                | "div"
                | "rem"
                | "mod"
                | "floorDiv"
                | "inc"
                | "dec"
                | "unaryMinus"
                | "unaryPlus"
                | "and"
                | "or"
                | "xor"
                | "inv"
                | "shl"
                | "shr"
                | "ushr"
                | "coerceAtLeast"
                | "coerceAtMost"
                | "coerceIn"
        );
        if ty != Type::Unknown {
            return ty;
        }
        match self.infer(sc, recv) {
            Type::Long if preserves_long => Type::Long,
            // Without this, `C("x".repeat(2))` could not tell a
            // `constructor(s: String)` from a primary taking an `Int`.
            Type::String if is_string_to_string(name) => Type::String,
            _ => ty,
        }
    }
}

/// The `(?flags)` prefix and the literal-quoting bit for a statically known
/// `RegexOption` or collection of them (`setOf`/`listOf`/`mutableSetOf`/
/// `hashSetOf`/`emptySet`). `None` when any element is not a `RegexOption.X`.
fn regex_option_flags(opts: &Expr) -> Option<(String, bool)> {
    let mut flags = String::new();
    let mut literal = false;
    let mut one = |e: &Expr| -> Option<()> {
        let Expr::Member { recv, name, .. } = e else {
            return None;
        };
        if !matches!(&**recv, Expr::Var(v) if v == "RegexOption") {
            return None;
        }
        let f = match name.as_str() {
            "IGNORE_CASE" => "i",
            "MULTILINE" => "m",
            "DOT_MATCHES_ALL" => "s",
            "COMMENTS" => "x",
            "UNIX_LINES" => "d",
            "LITERAL" => {
                literal = true;
                ""
            }
            "CANON_EQ" => "",
            _ => return None,
        };
        if !flags.contains(f) {
            flags.push_str(f);
        }
        Some(())
    };
    match opts {
        Expr::Call { name, args, .. }
            if matches!(
                name.as_str(),
                "setOf" | "listOf" | "mutableSetOf" | "hashSetOf" | "emptySet" | "emptyList"
            ) =>
        {
            for a in args {
                one(a)?;
            }
        }
        e => one(e)?,
    }
    Some((flags, literal))
}

/// `pattern` with the options of `opts` applied: quoted first for `LITERAL`
/// (as `Pattern.LITERAL` does), then prefixed with the inline flags.
fn regex_with_options(pattern: &Expr, opts: &Expr, line: u32) -> Option<Expr> {
    let (flags, literal) = regex_option_flags(opts)?;
    let body = if literal {
        Expr::MethodCall {
            recv: Box::new(Expr::Var("Regex".to_string())),
            name: "escape".to_string(),
            args: vec![pattern.clone()],
            safe: false,
            line,
        }
    } else {
        pattern.clone()
    };
    if flags.is_empty() {
        return Some(body);
    }
    Some(Expr::Str(vec![
        StrExpr::Text(format!("(?{flags})")),
        StrExpr::Expr(Box::new(body)),
    ]))
}

/// Whether a call with `args` can bind `sig`'s parameters by count — and, for
/// named arguments, by name: every name it writes must be a parameter.
fn call_fits(sig: &FnSig, args: &[Expr]) -> bool {
    if args.iter().any(|a| matches!(a, Expr::Named { .. })) {
        return args.iter().all(|a| match a {
            Expr::Named { name, .. } => sig.params.iter().any(|p| &p.name == name),
            _ => true,
        });
    }
    let required = sig
        .params
        .iter()
        .filter(|p| p.default.is_none() && p.vararg.is_none())
        .count();
    let variadic = sig.params.iter().any(|p| p.vararg.is_some());
    let n = args.len();
    n >= required && (variadic || n <= sig.params.len())
}

/// How a built-in container class `arg` fits a parameter of built-in class
/// `param` — the [`Compiler::arg_fit`] score. The frontend's class names do
/// not say MUTABILITY (`mutableListOf` and `listOf` are both a `List` here),
/// so within one family the answer is "cannot tell" rather than a mismatch;
/// across families (`Set` for `List`) it is a mismatch, and a collection for
/// `Collection`/`Iterable` is a subtype.
fn builtin_fit(arg: &str, param: &str) -> Option<u32> {
    let family = |c: &str| match c {
        "List" | "MutableList" | "ArrayList" => Some("list"),
        "Set" | "MutableSet" | "HashSet" | "LinkedHashSet" | "TreeSet" => Some("set"),
        "Map" | "MutableMap" | "HashMap" | "LinkedHashMap" | "TreeMap" => Some("map"),
        "Collection" | "MutableCollection" | "Iterable" => Some("collection"),
        "Sequence" => Some("sequence"),
        "Pair" => Some("pair"),
        "Triple" => Some("triple"),
        _ => None,
    };
    match (family(arg), family(param)) {
        (Some(a), Some(p)) if a == p => Some(1),
        (Some("list" | "set"), Some("collection")) => Some(2),
        (Some(_), Some(_)) => None,
        _ => Some(1),
    }
}

/// The `Sequence` members that answer another `Sequence` — the lazy
/// intermediates. Everything else on a sequence is a terminal (`toList`,
/// `first`, `sum`, …) and answers what its own signature says.
fn sequence_keeps_kind(name: &str) -> bool {
    matches!(
        name,
        "map"
            | "mapIndexed"
            | "mapNotNull"
            | "filter"
            | "filterNot"
            | "filterIndexed"
            | "filterNotNull"
            | "filterIsInstance"
            | "take"
            | "drop"
            | "takeWhile"
            | "dropWhile"
            | "onEach"
            | "onEachIndexed"
            | "flatMap"
            | "flatten"
            | "distinct"
            | "distinctBy"
            | "sorted"
            | "sortedBy"
            | "sortedByDescending"
            | "sortedDescending"
            | "sortedWith"
            | "withIndex"
            | "zip"
            | "zipWithNext"
            | "chunked"
            | "windowed"
            | "plus"
            | "minus"
            | "shuffled"
            | "constrainOnce"
            | "runningFold"
            | "runningReduce"
            | "scan"
            | "requireNoNulls"
            | "ifEmpty"
    )
}

/// The stdlib extensions on `Iterable<T>` a class implementing it may call on
/// itself without a qualifier — the higher-order members and the no-lambda
/// ones. An unqualified name outside this list stays unresolved.
fn is_iterable_extension(name: &str) -> bool {
    is_coll_hof(name)
        || is_optional_hof(name)
        || matches!(
            name,
            "sum"
                | "count"
                | "toList"
                | "toSet"
                | "toMutableList"
                | "toMutableSet"
                | "first"
                | "last"
                | "firstOrNull"
                | "lastOrNull"
                | "single"
                | "singleOrNull"
                | "sorted"
                | "sortedDescending"
                | "reversed"
                | "distinct"
                | "max"
                | "min"
                | "maxOrNull"
                | "minOrNull"
                | "average"
                | "contains"
                | "indexOf"
                | "elementAt"
                | "take"
                | "drop"
                | "withIndex"
                | "asSequence"
                | "shuffled"
                | "plus"
                | "minus"
                | "none"
                | "any"
        )
}

/// The names of the functions — top-level, extension, member and local — that
/// can reach themselves through calls BY NAME. Names stand for every function
/// spelled so (overloads, the same method on several classes), which errs
/// toward guarding more; a recursion through a lambda is bounded separately
/// by the nested-run limit.
fn recursive_names(program: &Program) -> HashSet<String> {
    fn collect<'a>(body: &'a [Stmt], out: &mut Vec<&'a FunDecl>) {
        for s in body {
            if let StmtKind::LocalFun(lf) = &s.kind {
                out.push(lf);
                collect(&lf.body, out);
            }
        }
    }
    let mut decls: Vec<&FunDecl> = Vec::new();
    for f in &program.funs {
        decls.push(f);
        collect(&f.body, &mut decls);
    }
    for c in &program.classes {
        for m in &c.methods {
            decls.push(m);
            collect(&m.body, &mut decls);
        }
    }
    let mut calls: HashMap<String, HashSet<String>> = HashMap::new();
    for f in &decls {
        let names = RefCell::new(HashSet::new());
        body_any(&f.body, &|e| {
            if let Expr::Call { name, .. } | Expr::MethodCall { name, .. } = e {
                names.borrow_mut().insert(name.clone());
            }
            false
        });
        calls
            .entry(unmangled(&f.name).to_string())
            .or_default()
            .extend(names.into_inner());
    }
    let mut out = HashSet::new();
    for start in calls.keys() {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut todo: Vec<&str> = calls[start].iter().map(|s| s.as_str()).collect();
        while let Some(n) = todo.pop() {
            if n == start {
                out.insert(start.clone());
                break;
            }
            if seen.insert(n) {
                if let Some(next) = calls.get(n) {
                    todo.extend(next.iter().map(|s| s.as_str()));
                }
            }
        }
    }
    out
}

/// The type name of a literal whose type is certain from its spelling alone.
fn literal_type_name(e: &Expr) -> Option<&'static str> {
    Some(match e {
        Expr::Int(_) => "Int",
        Expr::Long(_) => "Long",
        Expr::Float(_) => "Double",
        Expr::Float32(_) => "Float",
        Expr::Bool(_) => "Boolean",
        Expr::Char(_) => "Char",
        Expr::Str(_) => "String",
        _ => return None,
    })
}

impl Compiler {
    /// The written static type of a local read by name.
    fn written_recv(sc: &Scope, recv: &Expr) -> Option<TypeExpr> {
        match recv {
            Expr::Var(n) => sc.written_of(n),
            _ => None,
        }
    }

    /// Refuse a call through an `out`- or star-projected receiver to a member
    /// that takes the projected type parameter, as `kotlinc` does.
    fn check_projected_call(
        &self,
        sc: &Scope,
        recv: &Expr,
        name: &str,
        argc: usize,
        indexed: bool,
    ) -> Result<(), String> {
        match Self::written_recv(sc, recv)
            .and_then(|w| self.variance.projected_call(&w, name, argc, indexed))
        {
            Some(msg) => Err(msg),
            None => Ok(()),
        }
    }

    /// The captured type a read through an `in`- or star-projected receiver
    /// produces — `CapturedType(in Int)` — when `e` is such a read.
    fn projected_read_of(&self, sc: &Scope, e: &Expr) -> Option<String> {
        match e {
            Expr::Member {
                recv,
                name,
                safe: false,
                ..
            } => self
                .variance
                .projected_read(&Self::written_recv(sc, recv)?, name, false, false),
            Expr::MethodCall {
                recv,
                name,
                args,
                safe: false,
                ..
            } if args.is_empty() || name == "get" => {
                self.variance
                    .projected_read(&Self::written_recv(sc, recv)?, name, true, false)
            }
            Expr::Index { recv, .. } => {
                self.variance
                    .projected_read(&Self::written_recv(sc, recv)?, "get", false, true)
            }
            _ => None,
        }
    }

    /// `val x: <written> = <init>` — refuse an initializer whose generic type
    /// is certainly not a subtype of the declaration, and a read through an
    /// `in`/star projection into anything but `Any?`. Answers the static type
    /// the binding takes, as written, for later checks through it.
    fn check_written_initializer(
        &self,
        sc: &Scope,
        written: Option<&TypeExpr>,
        init_written: Option<&TypeExpr>,
        init: &Expr,
    ) -> Result<Option<TypeExpr>, String> {
        let built = init_written.and_then(|t| self.variance.construction_type(t));
        let Some(declared) = written else {
            return Ok(built);
        };
        let called = match init {
            Expr::Call { name, .. }
                if sc.slot(name).is_none() && !self.local_funs.contains_key(name) =>
            {
                self.variance.fun_ret(name).cloned()
            }
            // `also`/`apply` answer their receiver, whose written type it keeps.
            Expr::MethodCall {
                recv,
                name,
                safe: false,
                ..
            } if matches!(name.as_str(), "also" | "apply") => Self::written_recv(sc, recv),
            _ => None,
        };
        let actual = built.or_else(|| Self::written_recv(sc, init)).or(called);
        if let Some(msg) = actual
            .as_ref()
            .and_then(|a| self.variance.initializer_mismatch(declared, a))
        {
            return Err(msg);
        }
        let any_q = matches!(declared, TypeExpr::Named { name, args, nullable: true } if name == "Any" && args.is_empty());
        if !any_q {
            if let Some(cap) = self.projected_read_of(sc, init) {
                return Err(format!(
                    "initializer type mismatch: expected '{}', actual '{cap}'.",
                    declared.render()
                ));
            }
        }
        Ok(Some(declared.clone()))
    }

    /// `b.v = <literal>` through an `out`- or star-projected receiver, where
    /// `v` is a `var` of the projected type parameter: its setter takes
    /// `Nothing`.
    fn check_projected_assign(
        &self,
        sc: &Scope,
        recv: &Expr,
        name: &str,
        value: &Expr,
    ) -> Result<(), String> {
        let (Some(w), Some(lit)) = (Self::written_recv(sc, recv), literal_type_name(value)) else {
            return Ok(());
        };
        if self.variance.projected_write(&w, name) {
            return Err(format!(
                "assignment type mismatch: actual type is '{lit}', but 'Nothing' was expected."
            ));
        }
        Ok(())
    }
}

impl Compiler {
    /// Record that the op about to be emitted starts a statement (or a
    /// property initializer) on `line` — see `stmt_lines`.
    fn mark_stmt_line(&mut self, line: u32) {
        if line != 0 {
            self.stmt_lines.push((self.b.current_pos(), line));
        }
    }
}
