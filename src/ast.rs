//! Abstract syntax tree for the supported Kotlin subset.
//!
//! A program is a list of top-level `fun` declarations; execution enters
//! `fun main`. Types are tracked coarsely (see [`Type`]) so the compiler can
//! pick `+` vs string concat and integer vs float division at lowering time.

/// Coarse static type. `Unknown` is the join for anything the frontend can't
/// resolve without a full type checker; it lowers conservatively (numeric ops
/// default to `Int` behavior, `+` to arithmetic unless a `String` is present).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Type {
    Int,
    /// `Byte` and `Short` — narrower STORAGE widths. Kotlin promotes both to
    /// `Int` before every operator (`b + b` on two `Byte`s is an `Int`), so
    /// [`Type::promoted`] maps them to `Int` wherever an operator is selected.
    /// The types themselves are what overload resolution, `is`/`as`, the
    /// erased-position box (`KT_BOX_NARROW`) and `javaClass` read: on the JVM a
    /// `Byte` boxes to `java.lang.Byte`, which equals no `Integer`.
    Byte,
    Short,
    Long,
    /// `Float` — 32-bit. fusevm has one floating representation, so a `Float`
    /// is carried in the same `Value::Float` an `f64` uses, holding a value
    /// that is EXACTLY representable in 32 bits. This type is what says so, and
    /// it is load-bearing in two places: arithmetic on it rounds ONCE at 32
    /// bits (see `KT_F32_ARITH`) rather than computing in `f64` and narrowing
    /// afterwards, and display renders it through `Float.toString`'s
    /// shortest-`f32` repr rather than the `f64` one.
    Float,
    Double,
    Boolean,
    Char,
    String,
    /// `String?` — a String that may hold Kotlin `null`. Distinguished from
    /// [`Type::String`] purely for *display*: a non-null String needs no
    /// coercion before `+`/interpolation, but a null one has to render as the
    /// four characters `null` (fusevm's native `Concat` renders an absent value
    /// as the empty string), so this type routes through the Kotlin stringifier.
    NullableString,
    Unit,
    /// A heap object — a class instance, `List`, `Map`, or `Pair`. Carries no
    /// class identity in the coarse type (that rides in the compiler's binding
    /// table, [`crate::compiler`]); it exists so `==` routes to structural
    /// equality and display routes through the object stringifier.
    Obj,
    Unknown,
}

impl Type {
    /// Integral kinds for op selection. `Char` is included because it is backed
    /// by an integer code unit at runtime, so `==`/comparisons on it use the
    /// numeric ops; only its *display* and add/sub result type differ.
    pub fn is_int(self) -> bool {
        matches!(
            self,
            Type::Int | Type::Byte | Type::Short | Type::Long | Type::Char
        )
    }
    /// The type an operand of this type takes part in arithmetic at: `Byte`
    /// and `Short` are promoted to `Int`, every other type is itself.
    pub fn promoted(self) -> Type {
        match self {
            Type::Byte | Type::Short => Type::Int,
            other => other,
        }
    }
    /// The `String` kinds — both drive `+`-as-concatenation and the string
    /// comparison ops; only their display coercion differs.
    pub fn is_str(self) -> bool {
        matches!(self, Type::String | Type::NullableString)
    }
    pub fn is_num(self) -> bool {
        matches!(
            self,
            Type::Int
                | Type::Byte
                | Type::Short
                | Type::Long
                | Type::Float
                | Type::Double
                | Type::Char
                | Type::Unknown
        )
    }
    /// The floating kinds. Both are `Value::Float` at run time; they differ in
    /// the WIDTH their arithmetic rounds to and in how they render.
    pub fn is_float(self) -> bool {
        matches!(self, Type::Float | Type::Double)
    }
    /// Parse a type annotation name (`Int`, `Double`, `String`, …).
    pub fn from_name(s: &str) -> Type {
        match s {
            "Int" => Type::Int,
            "Byte" => Type::Byte,
            "Short" => Type::Short,
            "Long" => Type::Long,
            "Double" => Type::Double,
            "Float" => Type::Float,
            "Boolean" => Type::Boolean,
            "Char" => Type::Char,
            "String" => Type::String,
            "Unit" => Type::Unit,
            _ => Type::Unknown,
        }
    }
}

/// A type together with the type ARGUMENTS it was instantiated with — the
/// resolved form of `Box<Int>`, whether that came from a construction site
/// (`Box(65536)`) or from a written-down annotation (`fun mk(): Box<Int>`).
///
/// Kotlin's integer width is a property of the static type, and for a generic
/// class the static type is fixed by whichever of those two sources named it:
/// `Box<Int>.v * 2000000000` is `Int` arithmetic that wraps at 32 bits. Without
/// the argument the read of a `T`-typed member is untyped and the product widens
/// past 32 bits.
///
/// It is recursive because a type argument can itself be a generic instance —
/// `Box<Box<Int>>` — and the inner read has to reach the inner `Int`.
///
/// One type serves both sources deliberately: a written annotation and an
/// inferred instantiation produce the same value, so the resolver has a single
/// shape to read rather than two that must be kept in agreement.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeArg {
    pub ty: Type,
    /// The class name when `ty == Type::Obj`, as the compiler's `infer_class`
    /// would answer for a value of this type.
    pub class: Option<String>,
    /// That class's own type arguments, one per declared type parameter.
    pub args: Vec<TypeArg>,
}

impl TypeArg {
    /// A non-generic type: no arguments of its own.
    pub fn plain(ty: Type, class: Option<String>) -> TypeArg {
        TypeArg {
            ty,
            class,
            args: Vec::new(),
        }
    }
    /// The join for a position no type argument was resolved for.
    pub fn unknown() -> TypeArg {
        TypeArg::plain(Type::Unknown, None)
    }
    /// Whether this carries no information at all — the state every position
    /// was in before type arguments were resolved, and the one that narrows
    /// nothing.
    pub fn is_unknown(&self) -> bool {
        self.ty == Type::Unknown && self.class.is_none() && self.args.is_empty()
    }
}

/// A variance: a type parameter's declared one (`class Box<out T>`), a type
/// argument's use-site projection (`MutableList<out Number>`), and the
/// position a type occurrence sits in. All three are the same lattice, which
/// is why one enum serves them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variance {
    Invariant,
    Out,
    In,
}

impl Variance {
    /// The word `kotlinc` uses for it in a diagnostic.
    pub fn word(self) -> &'static str {
        match self {
            Variance::Invariant => "invariant",
            Variance::Out => "out",
            Variance::In => "in",
        }
    }
    /// The position an occurrence takes when it sits under a type argument of
    /// variance `arg` in a type that is itself in position `self`: `out`
    /// keeps the position, `in` flips it, and invariance pins it.
    pub fn compose(self, arg: Variance) -> Variance {
        match (self, arg) {
            (_, Variance::Out) => self,
            (Variance::Out, Variance::In) => Variance::In,
            (Variance::In, Variance::In) => Variance::Out,
            _ => Variance::Invariant,
        }
    }
}

/// A type annotation AS WRITTEN — names, arguments with their projections,
/// nullability and function types — kept beside the coarse [`TypeArg`] for the
/// checks that read the source's own spelling: declaration-site variance and
/// use-site projections. Anything this grammar does not model (an annotated
/// type, an intersection, `suspend`, `dynamic`) is not represented at all, and
/// the checks treat its absence as "nothing known".
#[derive(Debug, Clone, PartialEq)]
pub enum TypeExpr {
    Named {
        /// The name as written, qualified (`Map.Entry`) when it was.
        name: String,
        args: Vec<TypeProj>,
        nullable: bool,
    },
    Func {
        recv: Option<Box<TypeExpr>>,
        params: Vec<TypeExpr>,
        ret: Box<TypeExpr>,
        nullable: bool,
    },
}

/// One type argument: a star projection, or a type with its use-site variance.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeProj {
    Star,
    Arg(Variance, TypeExpr),
}

impl TypeExpr {
    /// The name's last segment for a named type (`Entry` for `Map.Entry`).
    pub fn head(&self) -> Option<&str> {
        match self {
            TypeExpr::Named { name, .. } => Some(name.rsplit('.').next().unwrap_or(name)),
            TypeExpr::Func { .. } => None,
        }
    }
    /// Render as `kotlinc` prints a type in a diagnostic, with `label`
    /// supplying the text that replaces a type-parameter name (it answers
    /// `None` for a name it does not own).
    pub fn render_with(&self, label: &dyn Fn(&str) -> Option<String>) -> String {
        match self {
            TypeExpr::Named {
                name,
                args,
                nullable,
            } => {
                let q = if *nullable { "?" } else { "" };
                if args.is_empty() {
                    if let Some(l) = label(name) {
                        // `T? (of class Sink<in T>)` — the mark sits on the name.
                        return match l.split_once(' ') {
                            Some((n, rest)) => format!("{n}{q} {rest}"),
                            None => format!("{l}{q}"),
                        };
                    }
                    return format!("{name}{q}");
                }
                let inner: Vec<String> = args
                    .iter()
                    .map(|a| match a {
                        TypeProj::Star => "*".to_string(),
                        TypeProj::Arg(Variance::Invariant, t) => t.render_with(label),
                        TypeProj::Arg(v, t) => format!("{} {}", v.word(), t.render_with(label)),
                    })
                    .collect();
                format!("{name}<{}>{q}", inner.join(", "))
            }
            TypeExpr::Func {
                recv,
                params,
                ret,
                nullable,
            } => {
                let ps: Vec<String> = params.iter().map(|p| p.render_with(label)).collect();
                let r = match recv {
                    Some(r) => format!("{}.", r.render_with(label)),
                    None => String::new(),
                };
                let body = format!("{r}({}) -> {}", ps.join(", "), ret.render_with(label));
                if *nullable {
                    format!("({body})?")
                } else {
                    body
                }
            }
        }
    }
    /// Render with no type parameters labelled.
    pub fn render(&self) -> String {
        self.render_with(&|_| None)
    }
}

/// A class member's written signature, for the variance checks: a property's
/// type and mutability, or a function's parameter and result types.
#[derive(Debug, Clone)]
pub struct MemberType {
    pub name: String,
    /// `private` members are exempt from declaration-site variance.
    pub private: bool,
    pub kind: MemberKind,
}

#[derive(Debug, Clone)]
pub enum MemberKind {
    Prop {
        mutable: bool,
        ty: Option<TypeExpr>,
    },
    Fun {
        /// The function's OWN type parameters, which shadow the class's.
        own_tps: Vec<String>,
        recv: Option<TypeExpr>,
        /// Each parameter's name, written type (`None` where the type is not
        /// modelled or the parameter is a `vararg`) and whether it has a default.
        params: Vec<(String, Option<TypeExpr>, bool)>,
        /// The result type: written, `Unit` for a block body without one, and
        /// `None` for an `= expr` body whose type is inferred.
        ret: Option<TypeExpr>,
    },
    /// A supertype as written, which is an `out` position.
    Super(TypeExpr),
}

/// A whole compilation unit: the top-level `class`/`object` declarations and
/// free `fun`s. Execution still enters `fun main`.
#[derive(Debug, Clone, Default)]
pub struct Program {
    pub classes: Vec<ClassDecl>,
    pub funs: Vec<FunDecl>,
    /// Top-level `val`/`var` properties, in declaration order. They initialize
    /// before `main` runs and live in chunk globals rather than frame slots,
    /// which is what lets every function see them.
    pub props: Vec<BodyProp>,
    /// `import` declarations in source order. Kotlin resolves `abs`/`sqrt`/`PI`
    /// ONLY when `kotlin.math` is imported — without the import the reference is
    /// a compile error — so the compiler gates those names on this list rather
    /// than treating them as always-available builtins.
    pub imports: Vec<ImportDecl>,
    /// The hoisted names of the classes declared inside another class's BODY —
    /// `sealed class Sd { data class Circ… }` records `"Sd$Circ"`. A nested
    /// class is an ordinary top-level entry of `classes` by the time the
    /// compiler sees it; what this list adds is the two ALTERNATE SPELLINGS
    /// that reach it, which nothing else can reconstruct: the qualified
    /// `Sd.Circ` a program writes outside the owner, and the bare `Circ` it
    /// writes inside. See `crate::compiler`'s `class_alias`.
    pub nested: Vec<String>,
}

/// One `import` line: the dotted path (a star import keeps its trailing `.*`)
/// and the `as` alias, if any. The alias matters for name resolution because it
/// *replaces* the original spelling — after `import kotlin.math.abs as absolute`
/// the name `abs` is no longer in scope.
#[derive(Debug, Clone)]
pub struct ImportDecl {
    pub path: String,
    pub alias: Option<String>,
}

impl ImportDecl {
    /// The last path segment — the imported name itself (`abs` for
    /// `kotlin.math.abs`, `*` for a star import).
    pub fn tail(&self) -> &str {
        self.path.rsplit('.').next().unwrap_or(&self.path)
    }
    /// The package the import reaches into (`kotlin.math`).
    pub fn package(&self) -> &str {
        match self.path.rfind('.') {
            Some(i) => &self.path[..i],
            None => "",
        }
    }
}

/// A function parameter, or a primary-constructor property parameter. `class`
/// carries the referenced class name when the annotation names a user class
/// (the coarse [`Type`] can't hold it), so the compiler can dispatch methods on
/// a parameter of class type.
#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    /// The annotation AS WRITTEN (see [`TypeExpr`]); `None` for a `vararg`.
    pub written: Option<TypeExpr>,
    pub ty: Type,
    /// The class name when `ty == Type::Obj` and the annotation named a user
    /// class (e.g. `p: Person`).
    pub class: Option<String>,
    /// The default value of `fun f(b: Int = 10)`. A call that omits the argument
    /// evaluates this expression instead.
    pub default: Option<Expr>,
    /// `vararg xs: Int` — the ELEMENT type. The parameter itself binds an array
    /// of them, which the call site packs from its trailing arguments.
    pub vararg: Option<Type>,
    /// The type arguments the annotation WROTE — `fun f(b: Box<Int>)` records
    /// `[Int]`, so a read of `b.v` inside the body has the width the caller's
    /// construction site never had to reveal. Empty when the annotation named
    /// no generic type. See [`TypeArg`].
    pub type_args: Vec<TypeArg>,
    /// The index into the enclosing CLASS's type-parameter list this parameter
    /// was declared with, for a SECONDARY constructor's parameter — the same
    /// role [`CtorProp::type_param_of`] plays for the primary's. `C(a, b)` that
    /// selects a secondary reads its type argument off the secondary's
    /// parameters, which need not agree with the primary's.
    pub type_param_of: Option<usize>,
    /// `f: Html.(Int) -> Unit` — the receiver of a function type that has one.
    /// A lambda literal passed for this parameter binds the receiver as its
    /// `this`, and the callee may call `f` with the receiver in front or (inside
    /// a member of the receiver's class) with it implicit. `None` for every
    /// other parameter.
    pub fn_recv: Option<FnRecv>,
}

/// The receiver of a function type `R.(A, B) -> T`.
#[derive(Debug, Clone)]
pub struct FnRecv {
    /// The receiver's coarse type.
    pub ty: Type,
    /// The receiver's class name when it names a user class or container.
    pub class: Option<String>,
    /// How many parameters follow the receiver.
    pub extra: usize,
}

#[derive(Debug, Clone)]
pub struct FunDecl {
    /// The written result type, for a function with no type parameters of
    /// its own or of its class — a concrete type a call certainly has.
    pub ret_written: Option<TypeExpr>,
    pub name: String,
    /// The `reified` type-parameter names this function declares. A call to it
    /// binds the type argument at run time and the body reads it back — see
    /// `crate::host::KT_REIFY`. Empty for every ordinary function, which is
    /// what keeps the call path unchanged for one.
    pub reified: Vec<String>,
    /// `fun Int.dbl(): Int` — the extension receiver as `(spelled type name,
    /// coarse type, user class)`. The spelled name is kept because that is what
    /// a call site matches against: `Int` and `Long` share a runtime
    /// representation and a coarse `is_int`, so only the written name says which
    /// of two same-named extensions applies. Inside the body the receiver is
    /// bound as `this`.
    pub recv: Option<(String, Type, Option<String>)>,
    pub params: Vec<Param>,
    pub ret: Type,
    /// The return class name when `ret == Type::Obj` and it named a user class.
    pub ret_class: Option<String>,
    /// The index of the parameter that a type-variable return type is shared
    /// with — `fun <T> id(x: T): T` records `Some(0)`.
    ///
    /// A type variable has no width of its own, but a call SITE supplies one:
    /// the type argument is whatever the matching argument's type is, so
    /// `id(2_000_000_000) + id(2_000_000_000)` is `Int` arithmetic and wraps.
    /// Without this the result stayed untyped and the sum widened past 32 bits.
    /// `None` when the return type is not a type variable, or names one that no
    /// parameter carries (there is nothing at the call site to read it from).
    pub ret_type_param_of: Option<usize>,
    /// The index into the ENCLOSING CLASS's type-parameter list that a
    /// type-variable return type names — `class Box<T>(…) { fun get(): T }`
    /// records `Some(0)`.
    ///
    /// This is the member counterpart of [`FunDecl::ret_type_param_of`]: there
    /// the width comes from an argument at the call site, here it comes from the
    /// RECEIVER's type argument, which the instantiation `Box(65536)` fixed.
    /// `None` for a free function, and for a method whose result is not one of
    /// its class's type variables.
    pub ret_class_type_param_of: Option<usize>,
    /// The type arguments the RETURN annotation wrote — `fun mk(): Box<Int>`
    /// records `[Int]`. This is the one source of a generic result's width when
    /// the call site has no argument to read it from and the body is opaque:
    /// `mk().v * 2000000000` wraps because the signature says `Int`, not
    /// because anything at the call site does. See [`TypeArg`].
    pub ret_type_args: Vec<TypeArg>,
    pub body: Vec<Stmt>,
    pub line: u32,
    /// `abstract fun m(): T` (or an `interface` member with no body) — the
    /// declaration reserves the name for dispatch but owns no subroutine.
    pub is_abstract: bool,
    /// `open fun` / `override fun`. Both are enforced — see
    /// `crate::compiler::check_modifiers`, which rejects an `override` of a
    /// member the base left final, and a redeclaration that omits `override`.
    pub is_open: bool,
    pub is_override: bool,
    /// `final override fun` — closes an override to further overriding. Read
    /// where finality changes a result: a `data class` keeps a supertype's
    /// `final` `toString`/`equals`/`hashCode` instead of generating its own.
    pub is_final: bool,
    /// `inline fun` — the JVM back end copies its body, and the bodies of the
    /// lambda literals passed to it, into each caller, so none of them owns a
    /// stack-trace frame. Read only for the trace.
    pub is_inline: bool,
}

/// Whether a primary-constructor parameter also declares a stored property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropKind {
    /// `val x` — a read-only stored property.
    Val,
    /// `var x` — a mutable stored property.
    Var,
    /// A plain constructor parameter (`x`) — not stored as a property.
    None,
}

/// A `class` / `data class` / `object` / `interface` declaration.
///
/// A regular class's primary constructor lists [`Param`]s; those marked
/// `val`/`var` ([`PropKind`]) become stored properties. `data` classes
/// additionally get synthesized `equals`/`hashCode`/`toString`/`copy`/
/// `componentN`. An `object` has no constructor — its `props` carry
/// initializer expressions and are built once into a singleton.
#[derive(Debug, Clone)]
pub struct ClassDecl {
    pub name: String,
    /// The declared type-parameter NAMES, in order — `class Box<T>` records
    /// `["T"]`. Coarse typing carries no type variables in [`Type`], so the list
    /// exists to give each variable an INDEX: a constructor parameter and a
    /// method result record the index they name (see
    /// [`CtorProp::type_param_of`] and [`FunDecl::ret_class_type_param_of`]),
    /// and a construction site resolves that index to the concrete type its
    /// argument supplied.
    pub type_params: Vec<String>,
    /// The declared variance of each of `type_params`, parallel to it.
    pub variance: Vec<Variance>,
    /// The header `kotlinc` names the class by in a variance diagnostic —
    /// `class B<out T : Number, in U>` — or `None` where it cannot be
    /// rendered exactly (a `where` clause), which turns the check off.
    pub variance_header: Option<String>,
    /// The members' written signatures, in source order, for the variance
    /// checks. See [`MemberType`].
    pub member_types: Vec<MemberType>,
    /// Primary-constructor parameters (empty for an `object`).
    pub params: Vec<CtorProp>,
    /// Properties declared in the class BODY rather than the primary
    /// constructor — an `object`'s singleton properties, and a class's
    /// `class C { var c = 0 }` form. Both are stored fields with an initializer
    /// that runs at construction time; they differ only in when that is (once,
    /// for an `object`; per instance, for a class).
    pub obj_props: Vec<BodyProp>,
    pub methods: Vec<FunDecl>,
    pub is_data: bool,
    pub is_object: bool,
    /// `interface I { … }` — no constructor, no stored properties; its members
    /// with bodies are inherited by every implementor.
    pub is_interface: bool,
    /// `abstract class` — has a constructor (subclasses call it) but cannot be
    /// instantiated directly.
    pub is_abstract: bool,
    /// `open class` — a class without it (and without `abstract`/`sealed`) is
    /// final, and extending it is a compile error.
    pub is_open: bool,
    /// `sealed class` — implicitly abstract, so it cannot be instantiated.
    pub is_sealed: bool,
    /// `: Super(args), Iface1, Iface2` — the direct supertypes in source order.
    /// A superclass (the one carrying constructor arguments) may only be first,
    /// which is Kotlin's own rule.
    pub parents: Vec<String>,
    /// The type arguments each entry of `parents` was written with, parallel to
    /// it — `class Sub : Box<Int>()` records `[[Int]]`. A subclass declares no
    /// type parameters of its own, so this annotation is the ONLY thing that
    /// fixes the inherited `T`-typed members' width. See [`TypeArg`].
    pub parent_args: Vec<Vec<TypeArg>>,
    /// The name a `companion object Factory` was declared with, so `Owner.Factory`
    /// reaches the same singleton `Owner` does. `None` for an anonymous one and
    /// for every other class.
    pub companion_alias: Option<String>,
    /// The superclass constructor arguments of `: Super(a, b)`. Empty when the
    /// supertype list holds only interfaces or a parameterless superclass.
    pub super_args: Vec<Expr>,
    /// `companion object { … }`, parsed as an ordinary `object` named
    /// `Owner$Companion`. [`crate::parser::parse_program`] hoists it to the top level, where it
    /// becomes a singleton like any other; `Owner.member` then resolves through
    /// it. `$` cannot appear in a Kotlin identifier, so the synthetic name can
    /// never collide with a declared one.
    /// `: I by expr` — the interfaces this class delegates to, paired with the
    /// expression producing the delegate. Every member of `I` the class does
    /// not declare itself is forwarded to that value, INCLUDING `I`'s methods
    /// with default bodies — which is why a default method of a delegated
    /// interface calls the delegate's implementation of an abstract member
    /// rather than the class's own override.
    pub delegates: Vec<(String, Expr)>,
    pub companion: Option<Box<ClassDecl>>,
    /// Whether a primary constructor was WRITTEN — `class C(…)` rather than
    /// `class C`. A class without one has an implicit no-argument constructor,
    /// but a `C()` call still selects a no-argument SECONDARY over it, because
    /// Kotlin only synthesizes the implicit primary when no constructor is
    /// declared at all.
    pub has_primary: bool,
    /// `init { … }` blocks in source order. Kotlin runs them INTERLEAVED with
    /// the property initializers, in declaration order, so each records how
    /// many `obj_props` were declared before it rather than being run as one
    /// group — `val a = 1; init { … }; val b = 2` sees `a` but not `b`.
    pub inits: Vec<InitBlock>,
    /// `constructor(…) : this(…) { … }` declarations in source order.
    pub secondaries: Vec<SecondaryCtor>,
    /// Properties DECLARED without storage: `val name: String` in an
    /// `interface`, and `abstract val name: String` in a class.
    ///
    /// They reserve the name and type so a receiver of the declaring type
    /// resolves `x.name` (and so an inherited default method's body can read
    /// it), but contribute no field — the implementor's own `override val`
    /// does, and that is the field the read lands on at run time.
    pub abstract_props: Vec<CtorProp>,
    /// `enum class E { A, B }` — the declaration is desugared by the parser into
    /// an ordinary class plus a companion object holding one singleton per
    /// entry (see `crate::parser`'s enum lowering), so by the time the compiler
    /// sees it only the *observable* differences from a plain class remain, and
    /// this flag carries them: `toString()` is the entry's `name` rather than
    /// `Class@hash`, and `compareTo`/`<` order by `ordinal`.
    pub is_enum: bool,
    /// `inner class` — the (hoisted) name of the enclosing class whose
    /// instance this one carries. The parser prepends that instance as the
    /// hidden first constructor property [`INNER_OUTER_FIELD`]; the compiler
    /// passes it at every construction and reads the enclosing class's
    /// members through it.
    pub inner_of: Option<String>,
    /// The enclosing function's locals an OBJECT EXPRESSION closes over
    /// (`val r = 2.0; object : Shape { override fun area() = r * r }`). The
    /// expression is hoisted to a top-level class, so each capture becomes a
    /// hidden trailing constructor property of the same name that the
    /// construction site passes; see `crate::compiler`'s
    /// `capture_object_locals`. Empty for every declared class.
    pub captures: Vec<ObjCapture>,
    /// A LOCAL class (declared inside a function body): its position in the
    /// sequence object expressions are numbered from, so the capture pass
    /// orders both kinds of hoisted class outermost first. A local class
    /// closes over the enclosing function's locals exactly as an object
    /// expression does. `None` for every top-level and member class.
    pub local_seq: Option<usize>,
    pub line: u32,
}

/// One local an object expression captures. `shared` is set when the `var` is
/// written anywhere — in the enclosing function or in the object — so both
/// sides must hold the same one-element heap cell rather than copies (the JVM
/// backend's `Ref.IntRef`), exactly as a lambda that writes a captured `var`.
#[derive(Debug, Clone)]
pub struct ObjCapture {
    pub name: String,
    pub shared: bool,
    /// The name is a local `fun` of the construction site rather than a
    /// value, so the site passes a reference to it (`::name`) and the class
    /// calls it through the hidden property.
    pub is_fun: bool,
}

/// The field an `inner class` instance keeps its enclosing instance in. `$`
/// cannot appear in a Kotlin identifier, so no program can name or shadow it.
pub const INNER_OUTER_FIELD: &str = "this$0";

/// An `init { … }` block and its position among the body properties.
#[derive(Debug, Clone)]
pub struct InitBlock {
    /// How many of [`ClassDecl::obj_props`] are declared ABOVE this block, and
    /// so have already been initialized when it runs.
    pub after_props: usize,
    pub body: Vec<Stmt>,
}

/// A secondary constructor `constructor(p: T) : this(a) { … }`.
///
/// Its body runs AFTER the constructor it delegates to has fully run — every
/// property initializer and every `init` block included. That ordering is
/// observable (`Pt(5)` prints both `init` blocks before the secondary's own
/// body), so it is what the lowering reproduces: the delegated constructor is
/// called first and yields the instance the body then operates on.
#[derive(Debug, Clone)]
pub struct SecondaryCtor {
    pub params: Vec<Param>,
    /// The `: this(…)` / `: super(…)` arguments. `None` is an implicit
    /// delegation to the primary constructor, which is what a class with no
    /// primary constructor gets too — its property initializers and `init`
    /// blocks still have to run exactly once, before the body.
    pub deleg: Option<CtorDelegation>,
    pub body: Vec<Stmt>,
    pub line: u32,
}

/// The `: this(args)` or `: super(args)` clause of a secondary constructor.
#[derive(Debug, Clone)]
pub struct CtorDelegation {
    /// `super(…)` rather than `this(…)`.
    pub is_super: bool,
    pub args: Vec<Expr>,
}

/// The synthetic top-level name a class's `companion object` is hoisted under.
pub fn companion_name(owner: &str) -> String {
    format!("{owner}$Companion")
}

/// The hoisted name of a class declared inside `owner`'s body. This is the
/// JVM's own binary name, which the reference toolchain prints verbatim for
/// the identity and throwable `toString` forms (`Sd$Plain@1b6d`,
/// `Outer$Boom: bad`) — see `crate::parser`'s `class_decl_mods`.
pub fn nested_class_name(owner: &str, nested: &str) -> String {
    format!("{owner}${nested}")
}

/// The alternate spellings that reach a nested class, mapped onto its hoisted
/// name (see [`Program::nested`]). Two exist, and they are needed in different
/// places.
///
/// The QUALIFIED spelling is how a program outside the owner writes it —
/// `Sd.Circ` for the hoisted `Sd$Circ` — and it is unambiguous by
/// construction, because a declared class name can hold neither `.` nor `$`.
///
/// The BARE spelling is how the owner's own body writes it (`Circ`), and it is
/// registered only when nothing else answers to that name: a top-level class of
/// the same name keeps it, and two nested classes sharing a simple name cancel
/// each other, since neither the alias nor the reader could then say which was
/// meant. That is narrower than Kotlin, which resolves a bare name by the
/// enclosing declaration; the qualified spelling always reaches either one.
pub fn class_aliases(
    declared: &[String],
    nested: &[String],
) -> std::collections::HashMap<String, String> {
    use std::collections::HashMap;
    let mut alias: HashMap<String, String> = HashMap::new();
    let mut bare: HashMap<&str, Option<&String>> = HashMap::new();
    for n in nested {
        alias.insert(n.replace('$', "."), n.clone());
        let simple = n.rsplit('$').next().unwrap_or(n);
        bare.entry(simple)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(n));
    }
    for (simple, owner) in bare {
        if let Some(n) = owner {
            if !declared.iter().any(|d| d == simple) {
                alias.insert(simple.to_string(), n.clone());
            }
        }
    }
    alias
}

/// A property declared in a class or `object` body: `var c = 0`, `val n: Int = f()`.
///
/// Unlike a [`CtorProp`] its value comes from an initializer expression rather
/// than a constructor argument, and that expression is evaluated in a scope
/// where the constructor parameters and the *earlier* body properties are
/// already bound — which is Kotlin's own initialization order.
///
/// A `data class`'s derived members deliberately do NOT see these: Kotlin
/// derives `toString`/`equals`/`hashCode`/`componentN` from the primary
/// constructor alone, so `data class D(val a: Int) { val b = 2 }` prints
/// `D(a=1)`. The instance records where the data fields end for exactly that
/// reason (see `HeapObj::Instance::data_len`).
#[derive(Debug, Clone)]
pub struct BodyProp {
    pub name: String,
    pub ty: Type,
    /// The class name when `ty == Type::Obj` and the annotation named a user class.
    pub class: Option<String>,
    pub init: Expr,
    /// `var` (reassignable) rather than `val`.
    pub mutable: bool,
    /// `val x: T by lazy { … }` — `init` then holds the lambda, and the stored
    /// value is a cell that computes and caches on first READ. The distinction
    /// is observable whenever the initializer has an effect or would fail: an
    /// eagerly-evaluated `lazy` would run it at startup instead of at first use.
    pub lazy: bool,
    /// `val x: T by SomeDelegate()` — `init` then holds the DELEGATE, which is
    /// what the field stores. Every read compiles to the delegate's
    /// `getValue(thisRef, property)` and every write to its
    /// `setValue(thisRef, property, value)`, so the property has no storage of
    /// its own. `by lazy` is the one delegate with a dedicated lowering and
    /// sets [`BodyProp::lazy`] instead.
    pub delegate: bool,
    /// The type arguments the annotation wrote — `val b: Box<Int> = mk()`.
    /// See [`TypeArg`].
    pub type_args: Vec<TypeArg>,
    /// The index into the enclosing class's type-parameter list the annotation
    /// named — `class Box<T>(v: T) { val w: T = v }` records `Some(0)` for `w`.
    ///
    /// A body property is not a constructor parameter, so it does not FIX a
    /// type argument; it READS the one the construction site already fixed,
    /// exactly as a `T`-returning method does off its receiver.
    pub type_param_of: Option<usize>,
    /// `val b: Int` with no initializer in a class body, assigned by an
    /// `init` block: `init` holds the JVM default, and the constructor may
    /// write the property even when it is a `val`.
    pub deferred: bool,
    /// For a non-`private` `lateinit` property, the line it is declared on:
    /// a read of it before the first write goes through its getter, whose
    /// frame (`L.getS(main.kt:<line>)`) heads the JVM trace.
    pub lateinit_getter: Option<u32>,
    /// The line the property is declared on (0 for a synthesized one): its
    /// initializer's ops are attributed to it.
    pub line: u32,
}

/// A primary-constructor parameter with its property kind.
#[derive(Debug, Clone)]
pub struct CtorProp {
    pub name: String,
    pub ty: Type,
    pub class: Option<String>,
    pub kind: PropKind,
    /// The default value of `class C(val a: Int = 5)`.
    pub default: Option<Expr>,
    /// The index into the class's [`ClassDecl::type_params`] this parameter was
    /// declared with — `class Box<T>(val v: T)` records `Some(0)` for `v`.
    ///
    /// It is what lets a construction site FIX the type argument: `Box(65536)`
    /// passes an `Int` in the position that declares `T`, so `T` is `Int` for
    /// that instance and `Box(65536).v * Box(2000000000).v` is `Int` arithmetic
    /// that wraps at 32 bits. Without it the property read stayed untyped and
    /// the product widened past 32 bits (`131072000000000` for the reference
    /// toolchain's `-1811939328`).
    pub type_param_of: Option<usize>,
    /// The type arguments the annotation wrote — `class Holder(val b: Box<Int>)`
    /// records `[Int]` for `b`, which is what a read of `h.b.v` resolves
    /// against. Distinct from `type_param_of`: that one is positional against
    /// the OWNING class's variables and only a construction site can resolve
    /// it, while these are concrete already. See [`TypeArg`].
    pub type_args: Vec<TypeArg>,
}

impl CtorProp {
    /// The constructor parameter as an ordinary [`Param`], for the shared
    /// argument-binding path. A constructor takes no `vararg` here.
    pub fn as_param(&self) -> Param {
        Param {
            name: self.name.clone(),
            ty: self.ty,
            class: self.class.clone(),
            default: self.default.clone(),
            vararg: None,
            type_args: self.type_args.clone(),
            type_param_of: self.type_param_of,
            fn_recv: None,
            written: None,
        }
    }
}

/// A statement plus the 1-based source line it started on. The line drives
/// `--dap` breakpoints/stepping (the compiler emits a per-statement debug marker
/// carrying it) and terse diagnostics.
#[derive(Debug, Clone)]
pub struct Stmt {
    pub line: u32,
    pub kind: StmtKind,
}

impl Stmt {
    pub fn new(line: u32, kind: StmtKind) -> Stmt {
        Stmt { line, kind }
    }
}

#[derive(Debug, Clone)]
pub enum StmtKind {
    /// A statement that produces no code — what a LOCAL class declaration
    /// leaves behind once the declaration itself has been hoisted to the top
    /// level. See the `class` arm of `Parser::statement`.
    Empty,
    /// `val`/`var` binding. `mutable` distinguishes `var`.
    Let {
        name: String,
        ty: Option<Type>,
        /// The CLASS the annotation named, when it named one — `List` for
        /// `val l: List<Int>?`. The coarse [`Type`] cannot carry it, and the
        /// initializer need not reveal it: `= null` reveals nothing at all, and
        /// that is exactly the declaration whose members have to resolve from
        /// the annotation or not at all.
        class: Option<String>,
        /// The PARAMETER types when the annotation is a function type
        /// (`val f: (Int) -> Int`), empty otherwise. The coarse [`Type`] cannot
        /// carry a signature, but a lambda initializer takes its parameter types
        /// from exactly this annotation — and an integer's width is part of the
        /// type, so dropping it left the lambda body's arithmetic untyped.
        fn_params: Vec<Type>,
        /// The RESULT type when the annotation is a function type, `None`
        /// otherwise. Recorded for the same reason as `fn_params`: a call
        /// through the binding (`f(7)`) has the width of this type, and without
        /// it `val f: (Int) -> Int` made `f(7) / f(2)` an untyped division —
        /// answering `3.5` where Kotlin truncates to `3`.
        fn_ret: Option<Type>,
        /// The receiver when the annotation is a function type with one
        /// (`val f: Html.() -> Unit`): a lambda initializer binds it as `this`.
        fn_recv: Option<FnRecv>,
        /// The type arguments the annotation wrote — `val b: Box<Int> = mk()`.
        /// The annotation IS the static type, so it takes precedence over
        /// whatever the initializer would have revealed. See [`TypeArg`].
        type_args: Vec<TypeArg>,
        init: Expr,
        mutable: bool,
        /// Declared `val x by lazy { … }`. The slot holds an unforced CELL and
        /// every read forces it, so the thunk runs at the first read rather
        /// than at the declaration — which is the whole observable difference
        /// between `by lazy` and an ordinary initializer.
        lazy: bool,
        /// Declared `var x by <delegate>` with a delegate that is not `lazy`.
        /// The slot holds the DELEGATE and every read is a `getValue` on it,
        /// every write a `setValue` — the general property-delegate protocol,
        /// of which `lazy` is one instance with a lowering of its own.
        delegated: bool,
        /// The annotation AS WRITTEN, projections included (see [`TypeExpr`]).
        written: Option<TypeExpr>,
        /// The initializer's type when it is certain from the source alone:
        /// a construction with explicit type arguments, `Box<String>("s")` or
        /// `mutableListOf<String>()`, written as the type the CALLEE names.
        init_written: Option<TypeExpr>,
    },
    /// `name (op)= value`, where `op` is `None` for a plain `=`.
    Assign {
        name: String,
        op: Option<BinOp>,
        value: Expr,
    },
    /// `receiver.field (op)= value` — a property write on an object.
    SetMember {
        recv: Expr,
        name: String,
        op: Option<BinOp>,
        value: Expr,
    },
    /// `receiver[index] (op)= value` — an indexed write on a list/map.
    SetIndex {
        recv: Expr,
        index: Expr,
        op: Option<BinOp>,
        value: Expr,
    },
    /// `val (a, b, …) = expr` — destructuring via `componentN`.
    Destructure {
        names: Vec<String>,
        init: Expr,
    },
    Return(Option<Expr>),
    While {
        cond: Expr,
        body: Vec<Stmt>,
        /// Optional loop label (`outer@ while (…)`) for `break@outer`.
        label: Option<String>,
    },
    /// `do { … } while (cond)` — the body runs before the first test, so it
    /// always executes at least once. Kept distinct from [`StmtKind::While`]
    /// because `continue` targets the *condition* here, not the loop top.
    DoWhile {
        cond: Expr,
        body: Vec<Stmt>,
        /// Optional loop label (`outer@ do { … } while (…)`).
        label: Option<String>,
    },
    /// `for (v in start..end)` / `until` / `downTo`, optional `step`.
    For {
        var: String,
        start: Expr,
        end: Expr,
        kind: RangeKind,
        step: Option<Expr>,
        body: Vec<Stmt>,
        /// Optional loop label (`outer@ for (…)`) for `break@outer`.
        label: Option<String>,
    },
    /// `for (v in iterable)` over a value that is not a syntactic range — a
    /// `List`, an array, or a range held in a variable. Kept distinct from
    /// [`StmtKind::For`] so the counted-range form keeps its native-op lowering
    /// (a slot counter plus `NumLe`/`Add`, which fusevm's JIT can trace) instead
    /// of paying a host indexing call per iteration.
    ForIn {
        var: String,
        /// The names of the destructuring form `for ((k, v) in map)`, read off
        /// the element via `componentN`. Empty for the plain `for (e in xs)`
        /// form, where `var` alone binds the element.
        parts: Vec<String>,
        iter: Expr,
        body: Vec<Stmt>,
        label: Option<String>,
    },
    /// `break` / `break@label` — jump past the (labeled) enclosing loop.
    Break(Option<String>),
    /// `continue` / `continue@label` — jump to the (labeled) enclosing loop's
    /// next-iteration point.
    Continue(Option<String>),
    /// A bare `if` used as a statement (its value, if any, is discarded).
    If(IfExpr),
    /// A `when` used as a statement (its value, if any, is discarded).
    When(WhenExpr),
    /// A local `fun` declared inside another function's body.
    ///
    /// It is emitted as an ordinary subroutine rather than as a closure value,
    /// which is what lets it call ITSELF: a closure captures by value at
    /// creation time, so a recursive local lambda would capture an
    /// uninitialized slot.
    ///
    /// The enclosing frame's locals it names still reach it, as SYNTHESIZED
    /// TRAILING PARAMETERS appended to its declared ones and pushed by every
    /// call site. That keeps recursion working — inside the body a capture is
    /// an ordinary parameter at a known slot, so the recursive call passes it
    /// on — and it composes transitively, since a local `fun` that calls
    /// another is the one that has to supply the callee's captures. A captured
    /// `var` the body ASSIGNS to is boxed in the enclosing frame first, so the
    /// write lands where the declaring frame can see it.
    LocalFun(FunDecl),
    /// An expression evaluated for effect (e.g. a `println(...)` call).
    Expr(Expr),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeKind {
    /// `a..b` inclusive, ascending.
    Inclusive,
    /// `a until b`, ascending, excludes `b`.
    Until,
    /// `a downTo b`, descending, inclusive.
    DownTo,
}

#[derive(Debug, Clone)]
pub struct IfExpr {
    pub cond: Box<Expr>,
    pub then: Vec<Stmt>,
    pub els: Option<Vec<Stmt>>,
    pub line: u32,
}

/// A `when` — subject form (`when (x) { … }`) or subjectless (`when { … }`).
/// Usable as an expression (its matched arm's value) or a statement (value
/// discarded). Arms are tested top-to-bottom; the first match wins.
#[derive(Debug, Clone)]
pub struct WhenExpr {
    /// The subject in `when (subject) { … }`; `None` for the subjectless form,
    /// where each arm guard is a standalone boolean expression.
    pub subject: Option<Box<Expr>>,
    /// The name bound by the `when (val n = subject) { … }` form, visible to
    /// every arm body. The subject is evaluated once either way; this only
    /// gives the resulting value a name.
    pub binding: Option<String>,
    pub arms: Vec<WhenArm>,
    pub line: u32,
}

#[derive(Debug, Clone)]
pub struct WhenArm {
    pub guard: WhenGuard,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub enum WhenGuard {
    /// `else -> …` — the fallthrough arm.
    Else,
    /// One or more comma-separated conditions; the arm matches if *any* holds.
    Conds(Vec<WhenCond>),
}

#[derive(Debug, Clone)]
pub enum WhenCond {
    /// Subject form: `subject == expr`. Subjectless form: a boolean `expr`.
    Expr(Expr),
    /// `in a..b` (or `!in …`) — subject-form range membership.
    InRange {
        negated: bool,
        start: Expr,
        end: Expr,
        kind: RangeKind,
    },
    /// `in container` (or `!in …`) over anything else — a range value, a
    /// collection, a string, a user type declaring `operator fun contains`:
    /// `container.contains(subject)`.
    In { negated: bool, container: Expr },
    /// `is Type` (or `!is …`) — subject-form runtime type check.
    Is {
        negated: bool,
        ty: String,
        /// The arm wrote `is T?`, which a null subject matches.
        nullable: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    /// `===` — referential identity. Separate from [`BinOp::Eq`] because the
    /// two disagree on the same operands: two independently built lists are
    /// `==` and not `===`, and a class that overrides `equals` changes only the
    /// former.
    RefEq,
    /// `!==`, the negation of [`BinOp::RefEq`].
    RefNe,
    Lt,
    Gt,
    Le,
    Ge,
    And,
    Or,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
}

/// The intrinsic a generic call is wrapped in so its type argument is bound
/// while the callee runs — see `crate::host::KT_REIFY`. Not a name a Kotlin
/// program can spell.
pub const REIFY_CALL: &str = "__reify";

/// The intrinsic a bare `return` inside a lambda parses to: Kotlin's
/// NON-LOCAL return, which leaves the function lexically enclosing the lambda
/// (the lambda having been inlined into it), not the lambda. Its one optional
/// argument is the returned value. `$` cannot appear in a Kotlin identifier.
pub const NONLOCAL_RETURN: &str = "$return";

/// The intrinsic an object expression's construction site passes a SHARED
/// capture through (see [`ObjCapture`]): its one argument is a `Var`, and the
/// call evaluates to that variable's heap cell rather than to its value.
pub const CAPTURE_CELL: &str = "$cell";

/// The intrinsic a `return@label` parses to when the label names an ENCLOSING
/// lambda rather than the innermost one (`run outer@{ xs.forEach { return@outer 1 } }`).
/// Its first argument is the target lambda's [`Expr::Lambda`] `catch_tag`, the
/// optional second the returned value. It travels as a non-local return does,
/// and the tagged lambda's frame claims it.
pub const LABELED_RETURN: &str = "$return@";

/// The reserved member name `x::class` lowers to. `class` is a Kotlin keyword,
/// so no program can spell a member of this name and the two cannot collide.
pub const CLASS_REF: &str = "class";

#[derive(Debug, Clone)]
pub enum Expr {
    Int(i64),
    /// An `L`-suffixed literal (`1L`). Carries the same `i64` as [`Expr::Int`];
    /// the node exists so the value's static width is `Long`, which is what
    /// keeps the surrounding arithmetic 64-bit instead of narrowing to `Int`.
    Long(i64),
    Float(f64),
    /// An `f`/`F`-suffixed literal (`1.0f`). Carries the value already ROUNDED
    /// to 32 bits and widened back — `1.0e-45f` is the subnormal `1.4E-45`,
    /// not the `f64` the digits spell — so the node's value is what a `float`
    /// register would hold. The node exists so the value's static width is
    /// [`Type::Float`], which is what keeps the surrounding arithmetic
    /// single-precision.
    Float32(f64),
    Bool(bool),
    /// A `Char` literal, carrying its UTF-16 code unit.
    Char(i64),
    /// The `null` literal.
    Null,
    /// String literal, split into literal runs and interpolated sub-expressions.
    Str(Vec<StrExpr>),
    Var(String),
    /// The `super` receiver of `super.m(args)` / `super<T>.m(args)`.
    ///
    /// A node of its own rather than a `Var("super")` because the qualified form
    /// carries a supertype name, which is the whole point of writing it: with
    /// two supertypes implementing `m`, `super<T>.m()` says *which* body to run,
    /// where the unqualified form takes the first one in the supertype list.
    /// `super` never stands alone as a value in Kotlin, so this only ever
    /// appears as a member/method-call receiver.
    Super {
        qualifier: Option<String>,
    },
    Unary {
        op: UnOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        l: Box<Expr>,
        r: Box<Expr>,
    },
    /// A call: `println(x)`, `print(x)`, or a user function `f(a, b)`.
    Call {
        name: String,
        args: Vec<Expr>,
        line: u32,
    },
    /// Invocation of an arbitrary expression that evaluates to a function
    /// value: `f()()`, `lst[0](7)`, `{ x: Int -> x }(9)`, `obj.field(1)`.
    ///
    /// [`Expr::Call`] only covers invocation through a *name*; this covers the
    /// general postfix `(` applied to whatever the preceding postfix chain
    /// produced, which is how Kotlin reaches the `invoke` operator. A
    /// user-declared `operator fun invoke` is reached the same way, so
    /// `Box(f)(5)` and `Box(f).invoke(5)` compile to the same thing.
    Invoke {
        target: Box<Expr>,
        args: Vec<Expr>,
        line: u32,
    },
    /// Property access on a receiver: `receiver.property` (e.g. `"s".length`).
    /// `safe` marks a safe access `receiver?.property` (short-circuits to null).
    Member {
        recv: Box<Expr>,
        name: String,
        safe: bool,
        line: u32,
    },
    /// Method call on a receiver: `receiver.method(args)` (e.g.
    /// `"s".uppercase()`, `42.toString()`). Chainable via nested receivers.
    /// `safe` marks a safe call `receiver?.method(args)`.
    MethodCall {
        recv: Box<Expr>,
        name: String,
        args: Vec<Expr>,
        safe: bool,
        line: u32,
    },
    /// A spread call argument, `f(*arr)` — the array's elements passed as
    /// that many arguments to a `vararg` parameter (or to the stdlib
    /// factories and `format`, whose parameter is one). It is meaningful only
    /// in an argument list; anywhere else the compiler rejects it.
    Spread(Box<Expr>),
    /// A named call argument, `f(count = 3)`. Kotlin has no assignment
    /// *expression*, so `name = value` inside an argument list is unambiguously
    /// this; the compiler binds it to the callee's parameter of that name and
    /// rejects it where no parameter names are known.
    Named {
        name: String,
        value: Box<Expr>,
    },
    /// Elvis `left ?: right` — `right` when `left` is null, else `left`.
    Elvis {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// Not-null assertion `expr!!` — throws NPE when `expr` is null.
    NotNull(Box<Expr>),
    /// Indexed access `receiver[index]` — list element or map value.
    Index {
        recv: Box<Expr>,
        index: Box<Expr>,
        line: u32,
    },
    /// `first to second` — a `Pair`.
    Pair {
        first: Box<Expr>,
        second: Box<Expr>,
    },
    /// A range value in expression position — `a..b`, `a until b`, `a downTo b`.
    /// Ranges are ordinary values in Kotlin (`val r = 1..5`, `(1..3).sum()`), so
    /// they lower to a heap object rather than only existing as a `for` header.
    Range {
        start: Box<Expr>,
        end: Box<Expr>,
        kind: RangeKind,
    },
    /// `range step n` — re-steps a range, yielding an `IntProgression`. `step` is
    /// an ordinary infix function in Kotlin, so its left operand is any range
    /// expression (`(1..10) step 2`, `r step 2`), not just a literal range.
    Step {
        recv: Box<Expr>,
        by: Box<Expr>,
    },
    /// `value in container` / `value !in container` — membership in a range, a
    /// `List`, a `Map`'s keys, or a substring of a `String`.
    In {
        value: Box<Expr>,
        container: Box<Expr>,
        negated: bool,
    },
    /// `value is Type` / `value !is Type` — a runtime type check in ordinary
    /// expression position (the `when` arm form is [`WhenCond::Is`]).
    Is {
        value: Box<Expr>,
        ty: String,
        negated: bool,
        /// The tested type was written `T?`, which a null value matches.
        nullable: bool,
    },
    /// `value as Type` / `value as? Type` — a checked cast.
    ///
    /// It is mostly a STATIC construct: the runtime representation does not
    /// change, and what the program gains is that the result has a written type
    /// — which is what decides integer width and `/` dispatch downstream. The
    /// runtime half is the check itself: a failing `as` throws
    /// `ClassCastException`, a failing `as?` evaluates to null.
    As {
        value: Box<Expr>,
        ty: String,
        /// The type arguments the cast wrote — `x as Box<Int>`. The JVM erases
        /// them at run time (which is why `kotlinc` calls the cast unchecked),
        /// but they are part of the STATIC type the cast produces, and that is
        /// what decides the width of `(x as Box<Int>).v * 2000000000`.
        type_args: Vec<TypeArg>,
        /// `as?` — yield null instead of throwing on a mismatch.
        safe: bool,
        /// The target was written `T?`. Nullability is not erased for a cast the
        /// way the type arguments are: `null as T?` is null and `null as T`
        /// throws, and only this tells the two apart.
        nullable: bool,
    },
    /// `x++` / `x--` / `++x` / `--x`. The expression's value is the target's
    /// value *before* the update for the postfix forms and *after* it for the
    /// prefix forms; the target is a variable, a property, or an indexed element.
    IncDec {
        target: Box<Expr>,
        /// `true` for `++`, `false` for `--`.
        inc: bool,
        /// `true` for the prefix forms (`++x`), `false` for postfix (`x++`).
        prefix: bool,
    },
    /// A first-class lambda `{ params -> body }`. Each parameter carries its
    /// (optionally annotated) coarse type — `Unknown` when unannotated, which is
    /// the case for the implicit `it`. The compiler lowers the body to a
    /// subroutine and builds a heap closure value at the literal site.
    Lambda {
        params: Vec<(String, Type)>,
        body: Vec<Stmt>,
        /// Set when a `return@label` in a lambda nested inside this one names
        /// THIS one (see [`LABELED_RETURN`]): the tag its frame claims.
        catch_tag: Option<String>,
    },
    /// Evaluate `binds` in order into hidden locals, then `value`, which reads
    /// them. A call's arguments are bound by DECLARATION order, but Kotlin
    /// evaluates them in WRITTEN order; this is how a reordered named argument
    /// keeps its side effect where it was written (see `Compiler::expand_args`).
    Seq {
        binds: Vec<(String, Expr)>,
        value: Box<Expr>,
    },
    /// The value a `lateinit var` holds before its first write. Every property
    /// read checks for it and raises `UninitializedPropertyAccessException`.
    LateinitUnset,
    /// A callable reference — `::inc`, `String::length`, `obj::method`.
    ///
    /// The three spellings differ only in `recv`: absent for a free function or
    /// a constructor, a TYPE name for an unbound member reference (the resulting
    /// function takes the receiver as its first parameter), and any other
    /// expression for a bound one (the receiver is evaluated once, where the
    /// reference is written, and captured).
    ///
    /// It is not lowered here because its ARITY is not known until the compiler
    /// has the callee's signature; see `Compiler::compile_fun_ref`, which
    /// synthesizes the equivalent [`Expr::Lambda`] and compiles that.
    FunRef {
        recv: Option<Box<Expr>>,
        name: String,
        line: u32,
    },
    /// `if` used as an expression (each branch's last statement is its value).
    If(IfExpr),
    /// `when` used as an expression (the matched arm's value).
    When(WhenExpr),
    /// `try { … } catch (e: T) { … }* [finally { … }]`. Kotlin's `try` is an
    /// expression: its value is the body's (or the matching handler's) last
    /// statement value, so it appears here rather than as a statement kind — a
    /// statement-position `try` is an [`StmtKind::Expr`] whose value is dropped.
    Try(TryExpr),
    /// `return`, `break` or `continue` used as an expression (`s ?: return -1`).
    /// Kotlin types it `Nothing`; it leaves no value, because control does not
    /// reach the next operation.
    Jump(Box<Stmt>),
    /// `throw e`. Kotlin types a `throw` as `Nothing`, so it is an expression
    /// (`val x = y ?: throw IllegalStateException("…")`); the value it leaves is
    /// never observed, because the enclosing statement unwinds.
    Throw(Box<Expr>),
}

/// A `try` expression: the guarded body, the `catch` arms in source order, and
/// the (possibly empty) `finally` body.
#[derive(Debug, Clone)]
pub struct TryExpr {
    pub body: Vec<Stmt>,
    pub catches: Vec<CatchArm>,
    pub finally_body: Vec<Stmt>,
    pub line: u32,
}

/// One `catch (name: Type) { … }` arm. `ty` is the caught throwable's simple
/// name (`Exception`, `ArithmeticException`, …) — the first arm whose type the
/// in-flight exception is an instance of wins.
#[derive(Debug, Clone)]
pub struct CatchArm {
    pub name: String,
    pub ty: String,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub enum StrExpr {
    Text(String),
    Expr(Box<Expr>),
}
