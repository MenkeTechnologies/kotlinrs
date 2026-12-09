//! Recursive-descent parser for the Kotlin subset.
//!
//! Grammar (informal):
//! ```text
//! program  := funDecl*
//! funDecl  := 'fun' IDENT '(' params? ')' (':' TYPE)? (block | '=' expr)
//! block    := '{' stmt* '}'
//! stmt     := letDecl | 'return' expr? | 'while' '(' expr ')' block
//!           | 'for' '(' IDENT 'in' range ')' block | ifStmt | assign | exprStmt
//! expr     := or
//! or       := and ('||' and)*
//! and      := eq  ('&&' eq)*
//! eq       := cmp (('=='|'!=') cmp)*
//! cmp      := inOp (('<'|'>'|'<='|'>=') inOp)*
//! inOp     := elvis (('in'|'!in') elvis)*
//! elvis    := infix ('?:' elvis)?
//! infix    := range (('to'|'until'|'downTo'|'step') range)*
//! range    := add ('..' add)*
//! add      := mul (('+'|'-') mul)*
//! mul      := unary (('*'|'/'|'%') unary)*
//! unary    := ('-'|'!'|'++'|'--') unary | postfix
//! postfix  := primary ('.' IDENT ('(' args? ')')?)* ('++'|'--')?
//! primary  := INT | FLOAT | STRING | BOOL | ifExpr | call | IDENT | '(' expr ')'
//! ```
//!
//! The `inOp`/`elvis`/`infix`/`range` levels mirror Kotlin's own precedence
//! table: `..` binds tighter than the named infix functions (`1..10 step 2` is
//! `(1..10) step 2`), which bind tighter than `?:`, which binds tighter than
//! `in`, which binds tighter than the comparisons.

use crate::ast::*;
use crate::lexer::Lexer;
use crate::token::{Spanned, StrPart, Tok};
use std::collections::{HashMap, HashSet};

pub struct Parser {
    toks: Vec<Spanned>,
    pos: usize,
    /// Parameter types collected while scanning function-type annotations, in
    /// source order. [`Parser::type_ref`] appends; the `val`/`var` rule takes
    /// the slice its own annotation contributed. A side channel rather than a
    /// return value because a function type may nest inside a generic argument
    /// several `type_ref` frames down, where the caller has nowhere to put it.
    fn_param_types: Vec<Type>,
    /// The RESULT types of the function types seen since the last checkpoint,
    /// appended by the same [`Parser::type_ref`] frames that fill
    /// `fn_param_types`. A nested function type (`(Int) -> (Int) -> Int`)
    /// finishes parsing before its enclosing one, so the OUTERMOST annotation is
    /// the last entry — which is the one a call through the binding yields.
    fn_ret_types: Vec<Type>,
    /// The type-variable name the most recent [`Parser::type_ref`] resolved, or
    /// `None` if that annotation named a real type. Every exit path of
    /// `type_ref` sets it, so a caller reads it immediately after the call to
    /// learn WHICH variable an annotation used — which is what pairs a return
    /// type with the parameter that supplies it.
    last_type_param: Option<String>,
    /// The receiver of the function type the most recent [`Parser::type_ref`]
    /// read (`Html.() -> Unit`), or `None`. A caller that cares takes it
    /// straight after the call.
    last_fn_recv: Option<FnRecv>,
    /// The type-parameter names of the `fun` whose body is being parsed
    /// (`fun <T> f(…)`). A runtime test against one of them — `x is T`, `x as T`
    /// — needs a `reified` type argument the coarse type system cannot carry, so
    /// it is rejected here rather than silently answering for a class named `T`
    /// that does not exist.
    type_params: Vec<String>,
    /// The type-parameter names of the enclosing CLASS only, without the ones a
    /// method adds — the list [`crate::ast::ClassDecl::type_params`] keeps.
    ///
    /// `type_params` above is the union (a method body sees both its class's and
    /// its own), and the union cannot be indexed: a receiver's type argument is
    /// positional against the CLASS's list, so `class Box<T> { fun <U> f(): T }`
    /// has to record `0` for `T` whichever position the union put it in.
    class_type_params: Vec<String>,
    /// The written signature of the `fun` parsed last, set when its whole
    /// declaration (body included) has been read, so a local `fun` in the body
    /// cannot leave its own behind. A class body turns it into a
    /// [`MemberType`] for the variance checks.
    last_fun_sig: Option<MemberKind>,
    /// The `reified` type-parameter names of the `fun` whose body is being
    /// parsed. A runtime test against one of these is legal — that is what
    /// `reified` means — where a test against a plain type parameter is not.
    reified_params: Vec<String>,
    /// Set while parsing a supertype's `by` delegate expression, where the `{`
    /// that follows opens the CLASS BODY rather than a trailing lambda —
    /// `class C(g: G) : G by g { override fun … }`. Kotlin resolves the same
    /// ambiguity the same way: a trailing lambda is not allowed there.
    no_trailing_lambda: bool,
    /// Classes synthesized while parsing another declaration, which
    /// [`parse_program`] drains to the top level. An `enum` entry with a body
    /// (`PLUS { override fun apply(…) = … }`) is an anonymous subclass of the
    /// enum, and a subclass is a top-level `class` here; the entry is parsed
    /// deep inside [`Parser::class_decl_mods`], which can only return one
    /// declaration, so the extra ones queue here.
    /// A LOCAL class — one declared inside a function body — queues here too,
    /// for the same reason and through the same drain.
    pending_classes: Vec<ClassDecl>,
    /// The setter of a top-level `var Recv.name` extension property, parsed
    /// alongside its getter by [`Parser::accessor_prop_body`] (which returns
    /// the getter alone) and drained by [`Parser::extension_prop`].
    ext_setters: Vec<FunDecl>,
    /// The hoisted name an `object : T { … }` EXPRESSION is about to be
    /// declared under — set by [`Parser::primary`] and consumed by
    /// [`Parser::class_decl_mods`] in place of a written name.
    anon_object: Option<String>,
    /// The hoisted names of the nested classes seen so far, in declaration
    /// order — published as [`Program::nested`], which is what reconstructs the
    /// qualified and bare spellings that reach them.
    nested_names: Vec<String>,
    /// Set while a SUBJECTLESS `when` arm's condition is parsed. There an
    /// `x is T ->` is the condition itself, not the next subject-form arm's
    /// `is T ->` header that [`Parser::at_when_is_arm`] looks for. Each `when`
    /// clears it for its own arms and restores it after.
    in_subjectless_cond: bool,
    /// The function-like bodies the parser is inside, innermost last. A bare
    /// `return` belongs to the nearest one that is not a lambda: directly in a
    /// `fun` (or an anonymous `fun(…)`) it is an ordinary return; inside a
    /// lambda it is Kotlin's non-local return out of the enclosing `fun`.
    bodies: Vec<BodyKind>,
    /// The lambda literals being parsed, innermost last — a parallel record to
    /// the `Lambda` entries of [`Parser::bodies`], carrying what a `return@label`
    /// needs to resolve its label.
    lambdas: Vec<LambdaScope>,
    /// The names of every `infix fun` the program declares, collected by
    /// [`infix_fun_names`] before parsing starts so a call may precede the
    /// declaration. `a name b` is an infix call only for one of these (or a
    /// stdlib infix function) and only when `name` sits on `a`'s line —
    /// Kotlin's `infixFunctionCall` admits no newline before the identifier.
    infix_names: std::rc::Rc<std::collections::HashSet<String>>,
}

/// A lambda literal being parsed (see [`Parser::lambdas`]).
struct LambdaScope {
    /// The name a `return@name` uses for it: an explicit `name@` label, else
    /// the name of the function the lambda trails (`forEach { … }` is
    /// `forEach`), as Kotlin labels a lambda implicitly.
    label: Option<String>,
    /// `bodies.len()` once this lambda's own entry is pushed.
    depth: usize,
    /// Set when a `return@label` in a NESTED lambda leaves this one — the
    /// unique tag that return raises and this lambda's frame claims.
    catch_tag: Option<String>,
}

/// Source of [`LambdaScope::catch_tag`]s: unique across every parser,
/// including the sub-parsers string templates spawn.
static LAMBDA_TAGS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// One entry of [`Parser::bodies`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum BodyKind {
    Lambda,
    Fun,
    AnonFun,
}

/// Whether a postfix `(` may apply to this expression as an invocation.
///
/// Only chains that already produced a value *through* a call, index, lambda
/// literal or `!!` qualify. A bare literal or name never does, so `val a = 1`
/// followed by a statement-leading `(1..3)` cannot be misread as `1(1..3)`.
/// A name followed by `(` is a [`Expr::Call`] the primary rule already
/// consumed, so nothing is lost by excluding it here.
fn invocable(e: &Expr) -> bool {
    match e {
        Expr::Call { .. }
        | Expr::Invoke { .. }
        | Expr::Index { .. }
        | Expr::MethodCall { .. }
        | Expr::Lambda { .. } => true,
        Expr::NotNull(inner) => invocable(inner),
        _ => false,
    }
}

/// The coarse type of one function-type parameter: a lone identifier reads as
/// its named type, anything more (generic, nullable, nested function) is
/// `Unknown`.
/// The next number in the sequence hoisted object expressions and local
/// classes share. An object expression is named `<anonymous>$N` from it; a
/// local class records it as [`ClassDecl::local_seq`]. A class nested in
/// another one's body always draws after it.
fn next_hoist_seq() -> usize {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// What the JVM zero-fills a slot of type `ty` with: `null` for a nullable or
/// reference type, `0`, `0.0`, `false` or `\u0000` for a primitive one.
fn zero_fill(ty: Type, nullable: bool) -> Expr {
    match ty {
        _ if nullable => Expr::Null,
        Type::Int => Expr::Int(0),
        Type::Long => Expr::Long(0),
        Type::Float => Expr::Float32(0.0),
        Type::Double => Expr::Float(0.0),
        Type::Boolean => Expr::Bool(false),
        Type::Char => Expr::Char(0),
        _ => Expr::Null,
    }
}

/// A class-body `val b: T` with no initializer, stored and assigned later by an
/// `init` block. It starts out holding what the JVM zero-fills a field with:
/// `null` for a nullable or reference type, `0`, `0.0`, `false` or `\u0000` for
/// a primitive one.
fn deferred_prop(p: CtorProp, nullable: bool) -> BodyProp {
    let init = zero_fill(p.ty, nullable);
    BodyProp {
        name: p.name,
        ty: p.ty,
        class: p.class,
        init,
        mutable: matches!(p.kind, PropKind::Var),
        lazy: false,
        delegate: false,
        type_args: p.type_args,
        type_param_of: p.type_param_of,
        deferred: true,
        lateinit_getter: None,
        line: 0,
    }
}

fn fn_param_ty(words: &[String], plain: bool) -> Type {
    match (plain, words) {
        (true, [one]) => Type::from_name(one),
        _ => Type::Unknown,
    }
}

/// The declaration modifiers kotlinrs recognizes. All of them are Kotlin *soft*
/// keywords, so they lex as plain identifiers and are only meaningful in front
/// of a `fun`/`class`.
#[derive(Debug, Clone, Copy, Default)]
struct Mods {
    open: bool,
    abstract_: bool,
    override_: bool,
    sealed: bool,
    /// `inner class` — a nested class carrying a reference to the enclosing
    /// INSTANCE. Accepted and discarded everywhere it cannot change a result;
    /// a nested declaration rejects it, because there the outer reference is
    /// exactly what the hoist cannot reproduce.
    inner: bool,
    /// `final` — see [`FunDecl::is_final`].
    final_: bool,
    /// `lateinit var` — a class property with no initializer, whose read
    /// before its first write is `UninitializedPropertyAccessException`.
    lateinit: bool,
    /// `inline fun` — see [`FunDecl::is_inline`].
    inline: bool,
    /// `private` — exempts a member from declaration-site variance.
    private_: bool,
}

/// A `typealias` declaration: its type-parameter names and the tokens of the
/// type it abbreviates.
struct TypeAlias {
    params: Vec<String>,
    target: Vec<Tok>,
}

/// Expand every `typealias` in the token stream and drop the declarations.
///
/// A type alias introduces no new type — `typealias IntOp = (Int, Int) -> Int`
/// makes `IntOp` another spelling of the function type, and a class alias
/// another spelling of the class, constructor calls included. So the alias
/// name is replaced by the tokens it stands for wherever it is written, before
/// the parser sees it, and every later stage reads the type as if it had been
/// written out. A generic alias (`typealias Pred<T> = (T) -> Boolean`)
/// substitutes the written type arguments for its parameters at each use.
///
/// The target runs to the end of the declaration's line (or a `;`), which is
/// where Kotlin's grammar ends it too.
fn expand_typealiases(toks: Vec<Spanned>) -> Result<Vec<Spanned>, String> {
    let is_alias_kw = |t: &Tok| matches!(t, Tok::Ident(w) if w == "typealias");
    if !toks.iter().any(|s| is_alias_kw(&s.tok)) {
        return Ok(toks);
    }
    let mut aliases: HashMap<String, TypeAlias> = HashMap::new();
    let mut out: Vec<Spanned> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        if is_alias_kw(&t.tok) && matches!(toks.get(i + 1).map(|s| &s.tok), Some(Tok::Ident(_))) {
            // Modifiers in front of the declaration (`private typealias`) were
            // already emitted; they belong to it, so take them back.
            while out
                .last()
                .is_some_and(|s| matches!(&s.tok, Tok::Ident(w) if matches!(w.as_str(), "private" | "internal" | "public")))
            {
                out.pop();
            }
            let Tok::Ident(name) = toks[i + 1].tok.clone() else {
                unreachable!()
            };
            i += 2;
            let mut params = Vec::new();
            if matches!(toks[i].tok, Tok::Lt) {
                i += 1;
                while !matches!(toks[i].tok, Tok::Gt | Tok::Eof) {
                    match &toks[i].tok {
                        Tok::Ident(p) if !matches!(p.as_str(), "in" | "out") => {
                            params.push(p.clone())
                        }
                        _ => {}
                    }
                    i += 1;
                }
                i += 1;
            }
            if !matches!(toks[i].tok, Tok::Assign) {
                return Err(format!(
                    "typealias {name}: expected `=` (line {})",
                    toks[i].line
                ));
            }
            let line = toks[i].line;
            i += 1;
            let start = i;
            while toks[i].line == line && !matches!(toks[i].tok, Tok::Semi | Tok::Eof) {
                i += 1;
            }
            // An alias may name an earlier one; expand it now so a use site
            // never needs more than one round.
            let target = substitute_aliases(&toks[start..i], &aliases)?
                .into_iter()
                .map(|s| s.tok)
                .collect();
            aliases.insert(name, TypeAlias { params, target });
            continue;
        }
        out.push(t.clone());
        i += 1;
    }
    substitute_aliases(&out, &aliases)
}

/// Replace every alias name in `toks` by its target, binding a generic alias's
/// parameters to the `<…>` arguments that follow the name.
fn substitute_aliases(
    toks: &[Spanned],
    aliases: &HashMap<String, TypeAlias>,
) -> Result<Vec<Spanned>, String> {
    let mut out = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let Tok::Ident(name) = &toks[i].tok else {
            out.push(toks[i].clone());
            i += 1;
            continue;
        };
        // A member named like the alias (`x.Name`) is not a type use.
        let after_dot = i > 0 && matches!(toks[i - 1].tok, Tok::Dot);
        let Some(alias) = aliases.get(name).filter(|_| !after_dot) else {
            out.push(toks[i].clone());
            i += 1;
            continue;
        };
        let line = toks[i].line;
        i += 1;
        // The written type arguments, split at top-level commas.
        let mut args: Vec<Vec<Tok>> = Vec::new();
        if !alias.params.is_empty() && matches!(toks.get(i).map(|s| &s.tok), Some(Tok::Lt)) {
            let mut depth = 0;
            let mut cur = Vec::new();
            i += 1;
            while i < toks.len() {
                match &toks[i].tok {
                    Tok::Lt | Tok::LParen => depth += 1,
                    Tok::Gt | Tok::RParen if depth > 0 => depth -= 1,
                    Tok::Gt => break,
                    Tok::Comma if depth == 0 => {
                        args.push(std::mem::take(&mut cur));
                        i += 1;
                        continue;
                    }
                    _ => {}
                }
                cur.push(toks[i].tok.clone());
                i += 1;
            }
            args.push(cur);
            i += 1; // closing `>`
            if args.len() != alias.params.len() {
                return Err(format!(
                    "typealias {name}: expects {} type argument(s), {} given (line {line})",
                    alias.params.len(),
                    args.len()
                ));
            }
        }
        for t in &alias.target {
            match t {
                Tok::Ident(p) => match alias
                    .params
                    .iter()
                    .position(|q| q == p)
                    .and_then(|k| args.get(k))
                {
                    Some(arg) => out.extend(arg.iter().map(|a| Spanned {
                        tok: a.clone(),
                        line,
                    })),
                    None => out.push(Spanned {
                        tok: t.clone(),
                        line,
                    }),
                },
                _ => out.push(Spanned {
                    tok: t.clone(),
                    line,
                }),
            }
        }
    }
    Ok(out)
}

/// Parse one expression of synthesized source, for a lowering in the compiler
/// that is clearer written out as Kotlin than assembled node by node.
pub(crate) fn parse_synthetic_expr(src: &str) -> Result<Expr, String> {
    let mut p = Parser::synthetic(src)?;
    let e = p.expr()?;
    if !p.at(&Tok::Eof) {
        return Err(format!("synthetic expression: trailing input in `{src}`"));
    }
    Ok(e)
}

/// Parse a full program: top-level `fun`, `class`/`data class`, `interface`, and
/// `object` declarations, each optionally preceded by modifiers.
pub fn parse_program(src: &str) -> Result<Program, String> {
    let toks = expand_typealiases(Lexer::new(src).tokenize()?)?;
    let mut p = Parser {
        toks,
        pos: 0,
        fn_param_types: Vec::new(),
        fn_ret_types: Vec::new(),
        last_type_param: None,
        last_fn_recv: None,
        type_params: Vec::new(),
        class_type_params: Vec::new(),
        last_fun_sig: None,
        reified_params: Vec::new(),
        no_trailing_lambda: false,
        pending_classes: Vec::new(),
        ext_setters: Vec::new(),
        anon_object: None,
        nested_names: Vec::new(),
        in_subjectless_cond: false,
        bodies: Vec::new(),
        lambdas: Vec::new(),
        infix_names: std::rc::Rc::new(HashSet::new()),
    };
    p.infix_names = std::rc::Rc::new(infix_fun_names(&p.toks));
    let mut prog = Program::default();
    while !p.at(&Tok::Eof) {
        // A modifier run only starts a declaration; anything else keeps its
        // `@JvmInline`, `@JvmStatic`, `@Suppress("…")` and the rest — a JVM
        // instruction about how to COMPILE the declaration below, which this
        // frontend does not compile that way. Consumed with its argument list
        // where it has one; the declaration itself parses as if it were absent.
        p.skip_annotations();
        if p.at(&Tok::Eof) {
            break;
        }
        // ordinary identifier meaning (an `import`/`package` line, say).
        if !p.at_decl_kw() && matches!(p.peek(), Tok::Ident(w) if is_modifier_word(w)) {
            let mods = p.modifiers();
            if matches!(p.peek(), Tok::Val | Tok::Var) {
                if mods.lateinit {
                    prog.props.push(p.lateinit_prop(mods.private_)?);
                    continue;
                }
                prog.props.push(p.body_prop()?);
                continue;
            }
            if p.at(&Tok::Fun) {
                let f = p.fun_decl_mods(mods)?;
                if f.is_abstract {
                    return Err(format!("top-level fun {} needs a body", f.name));
                }
                prog.funs.push(f);
            } else {
                prog.classes.push(p.class_decl_mods(mods, None, None)?);
            }
            continue;
        }
        match p.peek() {
            // `fun interface P { fun test(n: Int): Boolean }` — an interface
            // with one abstract member, which a lambda converts to.
            Tok::Fun if matches!(p.peek_at(1), Tok::Ident(w) if w == "interface") => {
                p.advance();
                let decl = p.class_decl()?;
                let sam = p.sam_class(&decl)?;
                prog.classes.push(decl);
                prog.classes.push(sam);
            }
            Tok::Fun => {
                let f = p.fun_decl()?;
                if f.is_abstract {
                    return Err(format!("top-level fun {} needs a body", f.name));
                }
                prog.funs.push(f);
            }
            Tok::Val | Tok::Var => match p.extension_prop()? {
                Some(fs) => prog.funs.extend(fs),
                None => prog.props.push(p.body_prop()?),
            },
            Tok::Class | Tok::Data | Tok::Object => prog.classes.push(p.class_decl()?),
            Tok::Ident(w) if w == "interface" => prog.classes.push(p.class_decl()?),
            // `enum class E { … }`. `enum` is a soft keyword, so it is matched
            // positionally — only one directly followed by `class` starts a
            // declaration, leaving a variable or function named `enum` alone.
            // `value class Uid(…)` — a soft keyword, matched positionally the
            // way `enum` is, so a variable or function named `value` is left
            // alone.
            Tok::Ident(w) if w == "value" && matches!(p.peek_at(1), Tok::Class) => {
                prog.classes.push(p.class_decl()?)
            }
            Tok::Ident(w) if w == "enum" && matches!(p.peek_at(1), Tok::Class) => {
                prog.classes.push(p.class_decl()?)
            }
            // `package a.b` / `import a.b.*` — a dotted path, optionally ending
            // in `.*`. The package declaration is accepted and discarded (a
            // single-file program has no package-level name resolution here);
            // imports are recorded because Kotlin gates `kotlin.math` names on
            // them (see [`Program::imports`]).
            Tok::Ident(kw) if kw == "import" || kw == "package" => {
                let is_import = kw == "import";
                p.bump();
                let decl = p.dotted_path()?;
                if is_import {
                    prog.imports.push(decl);
                }
            }
            other => {
                return Err(format!(
                    "expected a top-level `fun`, `class`, or `object`, found {other:?} (line {})",
                    p.line()
                ))
            }
        }
    }
    // The subclasses the `enum` entry lowering synthesized are ordinary
    // top-level classes; they are appended before the companion hoist so that
    // an entry-body subclass carrying its own companion is hoisted too.
    prog.classes.append(&mut p.pending_classes);
    prog.nested = std::mem::take(&mut p.nested_names);
    // Hoist each `companion object` to the top level. From here on it is an
    // ordinary singleton, and only the owner→companion NAME relation (which
    // `companion_name` reconstructs) is needed to resolve `Owner.member`.
    let hoisted: Vec<ClassDecl> = prog
        .classes
        .iter_mut()
        .filter_map(|cd| cd.companion.take().map(|c| *c))
        .collect();
    prog.classes.extend(hoisted);
    // A supertype may name a NESTED class — `class Sub : Sd.Circ()`, or a
    // sibling written bare inside the owner. Rewriting the list here, rather
    // than in the compiler, keeps `build_class_meta`'s supertype resolution
    // (and everything it feeds: the MRO, inherited members, the runtime
    // supertype registry) reading one canonical spelling.
    if !prog.nested.is_empty() {
        let declared: Vec<String> = prog.classes.iter().map(|cd| cd.name.clone()).collect();
        let alias = class_aliases(&declared, &prog.nested);
        let known: std::collections::HashSet<&str> = declared.iter().map(|s| s.as_str()).collect();
        // A supertype written bare inside the owner names the SIBLING of that
        // name before it names anything else — the same enclosing-first rule
        // `crate::compiler`'s `class_meta` applies to a reference, and the only
        // one that separates two owners nesting the same simple name.
        let resolve = |scope: &str, name: &str| -> Option<String> {
            if known.contains(name) {
                return None;
            }
            let mut owner = scope;
            loop {
                let qualified = nested_class_name(owner, name);
                if known.contains(qualified.as_str()) {
                    return Some(qualified);
                }
                match owner.rfind('$') {
                    Some(cut) => owner = &owner[..cut],
                    None => break,
                }
            }
            alias.get(name).cloned()
        };
        for cd in &mut prog.classes {
            let scope = cd.name.clone();
            for p in &mut cd.parents {
                if let Some(canon) = resolve(&scope, p) {
                    *p = canon;
                }
            }
            for (iface, _) in &mut cd.delegates {
                if let Some(canon) = resolve(&scope, iface) {
                    *iface = canon;
                }
            }
        }
    }
    expand_interface_delegation(&mut prog)?;
    Ok(prog)
}

/// One constant of an `enum class`, as written.
struct EnumEntry {
    name: String,
    /// The arguments to the enum's primary constructor, `RED(0xFF0000)`.
    args: Vec<Expr>,
    /// `RED { override fun f() = … }` — the constant's own overrides, which
    /// make it an anonymous subclass of the enum.
    body: Option<Vec<FunDecl>>,
    line: u32,
}

/// The synthetic subclass an `enum` constant with a body becomes. `$` cannot
/// appear in a Kotlin identifier, so the name can never collide with a declared
/// one.
fn entry_class_name(cls: &str, entry: &str) -> String {
    format!("{cls}${entry}")
}

/// The named call argument `name = value`.
fn named_arg(name: &str, value: Expr) -> Expr {
    Expr::Named {
        name: name.to_string(),
        value: Box::new(value),
    }
}

/// Carry the two properties `Enum` declares through an `enum class`'s
/// secondary constructors. The primary takes `name` and `ordinal` as trailing
/// parameters (see the `enum` header lowering), and every secondary reaches the
/// primary by delegation, so each secondary takes the same two and forwards
/// them by name: `constructor(s: String) : this(s.length)` becomes
/// `constructor(s: String, name: String, ordinal: Int) : this(s.length, name =
/// name, ordinal = ordinal)`. One with no clause is left without one; the
/// compiler hands the primary those two. An enum constructor cannot call
/// `super(…)`.
fn thread_enum_props(cls: &str, secondaries: &mut [SecondaryCtor]) -> Result<(), String> {
    for sec in secondaries {
        if let Some(p) = sec
            .params
            .iter()
            .find(|p| p.name == "name" || p.name == "ordinal")
        {
            return Err(format!(
                "enum class {cls}: a constructor parameter named `{}` is not supported (line {})",
                p.name, sec.line
            ));
        }
        if sec.deleg.as_ref().is_some_and(|d| d.is_super) {
            return Err(format!(
                "enum class {cls}: an enum constructor cannot call `super(…)` (line {})",
                sec.line
            ));
        }
        for (pname, ty) in [("name", Type::String), ("ordinal", Type::Int)] {
            sec.params.push(Param {
                name: pname.to_string(),
                written: None,
                ty,
                class: None,
                default: None,
                vararg: None,
                type_args: Vec::new(),
                type_param_of: None,
                fn_recv: None,
            });
            // With no clause the compiler forwards the two itself, to the
            // primary — which, when none was written, no call site selects.
            if let Some(d) = &mut sec.deleg {
                d.args.push(named_arg(pname, Expr::Var(pname.to_string())));
            }
        }
    }
    Ok(())
}

/// A plain (uninterpolated) string literal expression.
fn str_lit(s: &str) -> Expr {
    Expr::Str(vec![StrExpr::Text(s.to_string())])
}

/// The synthetic field a `class C(b: B) : I by b` stores its delegate in.
/// `$` cannot appear in a Kotlin identifier, so it can never collide.
pub fn delegate_field(iface: &str) -> String {
    format!("$delegate${iface}")
}

/// The stdlib collection interfaces a class may implement `by` a delegate.
pub fn is_collection_iface(name: &str) -> bool {
    matches!(
        name,
        "List"
            | "MutableList"
            | "Collection"
            | "MutableCollection"
            | "Set"
            | "MutableSet"
            | "Map"
            | "MutableMap"
            | "Iterable"
            | "MutableIterable"
    )
}

/// Rewrite every `class C : I by expr` into ordinary code: a stored property
/// holding the delegate, plus one forwarding method per member of `I` the class
/// does not declare itself.
///
/// Forwarding covers `I`'s methods WITH default bodies too, not just its
/// abstract ones. That is what reproduces Kotlin's semantics: because the
/// default body runs on the delegate, it calls the DELEGATE's implementation of
/// any abstract member, not the delegating class's override —
/// `class D(g: G) : G by g { override fun greet() = "override" }` has
/// `D(impl).greet()` answer `"override"` but `D(impl).twice()` answer the
/// delegate's greeting twice.
fn expand_interface_delegation(prog: &mut Program) -> Result<(), String> {
    // Every interface's members, including the ones it inherits from the
    // interfaces it extends.
    let ifaces: HashMap<String, ClassDecl> = prog
        .classes
        .iter()
        .filter(|c| c.is_interface)
        .map(|c| (c.name.clone(), c.clone()))
        .collect();
    fn members(
        name: &str,
        ifaces: &HashMap<String, ClassDecl>,
        out: &mut Vec<FunDecl>,
        depth: u32,
    ) {
        if depth > 32 {
            return; // a cyclic `interface A : B`, already rejected downstream
        }
        let Some(cd) = ifaces.get(name) else { return };
        for p in &cd.parents {
            members(p, ifaces, out, depth + 1);
        }
        for m in &cd.methods {
            if !out.iter().any(|e| e.name == m.name) {
                out.push(m.clone());
            }
        }
    }

    for cd in &mut prog.classes {
        if cd.delegates.is_empty() {
            continue;
        }
        for (iface, expr) in std::mem::take(&mut cd.delegates) {
            // A stdlib collection interface has no declaration to forward
            // from: its members reach the delegate through the compiler's
            // forwarding of every member the class does not declare (see
            // `Compiler::collection_delegate`), so only the field is made here.
            let builtin = is_collection_iface(&iface);
            if !ifaces.contains_key(&iface) && !builtin {
                return Err(format!(
                    "class {}: `by` delegation requires an interface supertype; \
                     {iface} is not one",
                    cd.name
                ));
            }
            let field = delegate_field(&iface);
            // The delegate is stored FIRST so a body property initializer can
            // already see it.
            cd.obj_props.insert(
                0,
                BodyProp {
                    name: field.clone(),
                    ty: Type::Obj,
                    class: None,
                    init: expr,
                    mutable: false,
                    lazy: false,
                    delegate: false,
                    // The synthesized delegate field is typed only as a heap
                    // object; the interface it holds was written without the
                    // frontend keeping its arguments.
                    type_args: Vec::new(),
                    type_param_of: None,
                    deferred: false,
                    lateinit_getter: None,
                    line: 0,
                },
            );
            if builtin {
                continue;
            }
            let mut inherited = Vec::new();
            members(&iface, &ifaces, &mut inherited, 0);
            for m in inherited {
                if cd.methods.iter().any(|own| own.name == m.name) {
                    continue; // an explicit override in the body wins
                }
                let recv = Expr::Member {
                    recv: Box::new(Expr::Var("this".into())),
                    name: field.clone(),
                    safe: false,
                    line: m.line,
                };
                let call = Expr::MethodCall {
                    recv: Box::new(recv),
                    name: m.name.clone(),
                    args: m.params.iter().map(|p| Expr::Var(p.name.clone())).collect(),
                    safe: false,
                    line: m.line,
                };
                cd.methods.push(FunDecl {
                    reified: Vec::new(),
                    name: m.name.clone(),
                    recv: None,
                    params: m.params.clone(),
                    ret: m.ret,
                    ret_class: m.ret_class.clone(),
                    // The forwarder takes the delegate's parameters verbatim, so
                    // the argument that supplies a type-variable result is at
                    // the same index.
                    ret_type_param_of: m.ret_type_param_of,
                    // A CLASS type variable is not carried across: the index is
                    // positional against the interface's type-parameter list,
                    // and the delegating class has a list of its own that need
                    // not agree with it in length or in order. Dropping it
                    // leaves such a call untyped, which is the answer the
                    // frontend already gives everywhere it cannot name a width.
                    ret_class_type_param_of: None,
                    // …and the written-down arguments of the result travel
                    // fine, being concrete rather than positional.
                    ret_type_args: m.ret_type_args.clone(),
                    body: vec![Stmt::new(m.line, StmtKind::Return(Some(call)))],
                    line: m.line,
                    is_abstract: false,
                    is_open: true,
                    is_override: true,
                    is_final: false,
                    is_inline: false,
                    ret_written: None,
                });
            }
        }
    }
    Ok(())
}

/// The spelling of a token that is a *soft* keyword in Kotlin — meaningful only
/// in one syntactic position and an ordinary identifier everywhere else. The
/// lexer gives `until`/`downTo`/`step` (infix range functions) and `data` (a
/// class modifier) dedicated tokens because the range and declaration grammars
/// read them positionally, so an identifier position has to accept them back:
/// `fun step(): Int` and `x.data` are both legal Kotlin.
fn soft_keyword(t: &Tok) -> Option<&'static str> {
    match t {
        Tok::Until => Some("until"),
        Tok::DownTo => Some("downTo"),
        Tok::Step => Some("step"),
        Tok::Data => Some("data"),
        _ => None,
    }
}

/// Whether an identifier spells one of the bitwise infix member functions.
fn is_bitwise_infix(w: &str) -> bool {
    matches!(w, "and" | "or" | "xor" | "shl" | "shr" | "ushr")
}

/// Whether an identifier spells one of the stdlib's infix extension functions:
/// the `kotlin.collections` set functions, `zip`, `contentEquals` (arrays and
/// `CharSequence`) and `CharSequence.matches(Regex)`. They are ordinary `infix
/// fun` extensions, so `a union b` and `a.union(b)` are one call written two ways.
///
/// Unlike [`is_bitwise_infix`], a call site is accepted only when the name is
/// GLUED to the left operand's line. These names are plausible ones for a
/// user function, and the lexer drops newlines — without the line test,
///
/// ```text
/// val x = 1
/// union(2)
/// ```
///
/// would parse as `1 union (2)` and the second statement would disappear.
/// Kotlin's own grammar has that rule (`infixFunctionCall` admits no newline
/// before the identifier), so the gate is the spec, not a workaround.
fn is_stdlib_infix(w: &str) -> bool {
    matches!(
        w,
        "union" | "intersect" | "subtract" | "zip" | "contentEquals" | "matches"
    )
}

/// The names declared by an `infix fun` anywhere in the token stream: the
/// identifier just before the parameter list, past any type parameters and
/// receiver type (`infix fun <T> Pair<T, T>.swapWith(…)` names `swapWith`).
/// A scan rather than a parse, so a use may come before the declaration —
/// which Kotlin allows at the top level and between members.
fn infix_fun_names(toks: &[Spanned]) -> HashSet<String> {
    let mut out = HashSet::new();
    for (i, t) in toks.iter().enumerate() {
        if !matches!(&t.tok, Tok::Ident(w) if w == "infix") {
            continue;
        }
        let mut j = i + 1;
        while matches!(toks.get(j).map(|s| &s.tok), Some(Tok::Ident(w)) if is_modifier_word(w)) {
            j += 1;
        }
        if !matches!(toks.get(j).map(|s| &s.tok), Some(Tok::Fun)) {
            continue;
        }
        // The parameter list is the first `(` at depth 0 that follows an
        // identifier; any other `(` opens a parenthesized receiver type —
        // `infix fun ((Int) -> Int).then(…)` — and is skipped with its `<…>`s.
        let mut depth = 0i32;
        let mut prev: Option<&String> = None;
        for s in &toks[j + 1..] {
            match &s.tok {
                Tok::LParen if depth == 0 && prev.is_some() => {
                    out.extend(prev.cloned());
                    break;
                }
                Tok::Lt | Tok::LParen => depth += 1,
                Tok::Gt | Tok::RParen => depth -= 1,
                Tok::LBrace | Tok::Assign | Tok::Eof => break,
                _ => {}
            }
            prev = match &s.tok {
                Tok::Ident(w) => Some(w),
                _ => None,
            };
        }
    }
    out
}

/// Whether an identifier is one of the declaration modifiers (see [`Mods`]).
fn is_modifier_word(w: &str) -> bool {
    matches!(
        w,
        "open"
            | "abstract"
            | "override"
            | "sealed"
            | "final"
            | "public"
            | "private"
            | "internal"
            | "protected"
            | "inner"
            | "lateinit"
            // Accepted and discarded: each affects how a declaration is COMPILED
            // on the JVM (inlining, tail-call rewriting, call syntax,
            // compile-time constants) without changing what it computes, and
            // this frontend's lowering already differs from the JVM's.
            | "inline"
            | "noinline"
            | "crossinline"
            | "tailrec"
            | "operator"
            | "infix"
            | "const"
    )
}

/// Wrap `call` so its explicit type argument is BOUND for the duration, which
/// is what a `reified` callee reads. Every generic call is wrapped, not just a
/// call to a reified function: the parser cannot know which the callee is, and
/// a binding nothing reads costs two ops and is correctly nested either way.
/// The `…Assign` operator a compound assignment `op=` names.
fn assign_operator(op: BinOp) -> Option<&'static str> {
    Some(match op {
        BinOp::Add => "plusAssign",
        BinOp::Sub => "minusAssign",
        BinOp::Mul => "timesAssign",
        BinOp::Div => "divAssign",
        BinOp::Mod => "remAssign",
        _ => return None,
    })
}

fn reify_wrap(targ: Option<String>, call: Expr, line: u32) -> Expr {
    match targ {
        Some(ty) => Expr::Call {
            name: REIFY_CALL.to_string(),
            args: vec![Expr::Str(vec![StrExpr::Text(ty)]), call],
            line,
        },
        None => call,
    }
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos].tok
    }
    /// The token `n` positions ahead (clamped to `Eof` past the end).
    fn peek_at(&self, n: usize) -> &Tok {
        self.toks
            .get(self.pos + n)
            .map(|s| &s.tok)
            .unwrap_or(&Tok::Eof)
    }
    fn line(&self) -> u32 {
        self.toks[self.pos].line
    }
    fn at(&self, t: &Tok) -> bool {
        self.peek() == t
    }
    /// Whether the current token began on the same source line as the token
    /// just consumed. The lexer drops newlines, so this is the only way to
    /// recover Kotlin's newline sensitivity — needed for postfix `(`, where
    /// `f()\n(1..3).forEach { … }` is two statements but `f()(1)` is one
    /// invocation of the returned function.
    fn glued_to_prev(&self) -> bool {
        self.pos > 0 && self.toks[self.pos - 1].line == self.line()
    }
    /// The token following the `)` that closes the `(` at the cursor, without
    /// consuming anything. Used to tell a function type's parameter list
    /// (`(Int) -> R`) from a parenthesized type (`(() -> Int)`), which differ
    /// only in whether an `->` follows the closing paren.
    fn tok_after_parens(&self) -> &Tok {
        let mut depth = 0usize;
        let mut i = self.pos;
        while let Some(s) = self.toks.get(i) {
            match s.tok {
                Tok::LParen => depth += 1,
                Tok::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        return self.toks.get(i + 1).map(|s| &s.tok).unwrap_or(&Tok::Eof);
                    }
                }
                Tok::Eof => break,
                _ => {}
            }
            i += 1;
        }
        &Tok::Eof
    }
    /// Step past the current token, WITHOUT copying it.
    ///
    /// This is what almost every consumption site wants — a keyword, a
    /// delimiter, a punctuation mark, recognised by [`Parser::at`] and then
    /// discarded. [`Parser::bump`] hands back an owned [`Tok`], and for the two
    /// variants that carry a heap payload (`Ident`'s `String`, `Str`'s parts)
    /// that is a clone plus a matching drop per token consumed, for a value
    /// thrown away on the next line.
    ///
    /// The token stream is left INTACT rather than moved out of, because the
    /// parser backtracks: several forms try one reading, restore `self.pos` and
    /// try another, and a consumed token has to still be there the second time.
    fn advance(&mut self) {
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
    }
    /// Step past the current token and hand it back by value. Only for the few
    /// sites that read the payload out of it; use [`Parser::advance`] otherwise.
    fn bump(&mut self) -> Tok {
        let t = self.toks[self.pos].tok.clone();
        self.advance();
        t
    }
    fn eat(&mut self, t: &Tok) -> Result<(), String> {
        if self.at(t) {
            self.advance();
            Ok(())
        } else {
            Err(format!(
                "expected {:?}, found {:?} (line {})",
                t,
                self.peek(),
                self.line()
            ))
        }
    }
    fn ident(&mut self) -> Result<String, String> {
        if let Some(s) = soft_keyword(self.peek()) {
            self.advance();
            return Ok(s.to_string());
        }
        match self.bump() {
            Tok::Ident(s) => Ok(s),
            other => Err(format!("expected identifier, found {:?}", other)),
        }
    }

    /// A dotted name path after `import`/`package`: `a.b.c`, `a.b.*`, or a
    /// renaming `a.b as c`. The lexer discards newlines, so the path ends where
    /// the dots stop.
    fn dotted_path(&mut self) -> Result<ImportDecl, String> {
        let mut path = self.ident()?;
        while self.at(&Tok::Dot) {
            self.advance();
            if self.at(&Tok::Star) {
                self.advance();
                path.push_str(".*");
                return Ok(ImportDecl { path, alias: None });
            }
            path.push('.');
            path.push_str(&self.ident()?);
        }
        let alias = if matches!(self.peek(), Tok::Ident(a) if a == "as") {
            self.advance();
            Some(self.ident()?)
        } else {
            None
        };
        Ok(ImportDecl { path, alias })
    }

    // ── Declarations ───────────────────────────────────────────────

    /// Consume the declaration modifiers that precede a `fun`/`class`. They are
    /// soft keywords in Kotlin — ordinary identifiers everywhere else — so they
    /// arrive as [`Tok::Ident`] and are recognized only in this position. The
    /// visibility modifiers are accepted and discarded: a single-file program has
    /// no visibility boundaries to enforce.
    fn modifiers(&mut self) -> Mods {
        let mut m = Mods::default();
        self.skip_annotations();
        while let Tok::Ident(w) = self.peek() {
            match w.as_str() {
                "open" => m.open = true,
                "abstract" => m.abstract_ = true,
                "override" => m.override_ = true,
                "sealed" => m.sealed = true,
                "inner" => m.inner = true,
                "lateinit" => m.lateinit = true,
                "inline" => m.inline = true,
                "final" => m.final_ = true,
                "private" => m.private_ = true,
                "public" | "internal" | "protected" | "noinline" | "crossinline" | "tailrec"
                | "operator" | "infix" | "const" => {}
                _ => break,
            }
            self.advance();
        }
        m
    }

    /// A type NAME, which may be qualified: `Int`, `Sd.Circ`,
    /// `java.lang.RuntimeException`. The segments are joined with `.` and left
    /// for the compiler to resolve — it is the only side that knows which
    /// classes exist, and a nested class is reached by the same spelling as a
    /// package-qualified one. A `.` not followed by an identifier is left
    /// alone, so nothing that used to parse stops parsing.
    fn qualified_ident(&mut self) -> Result<String, String> {
        let mut name = self.ident()?;
        while self.at(&Tok::Dot) && matches!(self.peek_at(1), Tok::Ident(_)) {
            self.advance();
            name.push('.');
            name.push_str(&self.ident()?);
        }
        Ok(name)
    }

    /// True when the parser is positioned on the head of a CLASS-shaped
    /// declaration — the forms `parse_program` dispatches on at the top level,
    /// which are exactly the forms a class body may nest.
    fn at_class_kw(&self) -> bool {
        match self.peek() {
            Tok::Class | Tok::Object => true,
            // `data` is a soft keyword: only `data class` / `data object` opens
            // a declaration, and a property named `data` is an ordinary name.
            Tok::Data => matches!(self.peek_at(1), Tok::Class | Tok::Object),
            Tok::Ident(w) if w == "interface" => true,
            Tok::Ident(w) if w == "value" || w == "enum" => matches!(self.peek_at(1), Tok::Class),
            _ => false,
        }
    }

    /// True when the parser is positioned on a declaration keyword — `fun`,
    /// `class`, `data`, `object`, or the soft keyword `interface`.
    /// Whether the run of modifier words at the cursor is followed by a class
    /// declaration (`open class`, `abstract data class`, `sealed interface`).
    /// Modifiers are soft keywords, so a run that ends anywhere else leaves the
    /// words as the ordinary identifiers they then are.
    fn modified_local_class(&self) -> bool {
        let mut j = 0;
        while matches!(self.peek_at(j), Tok::Ident(w) if is_modifier_word(w)) {
            j += 1;
        }
        match self.peek_at(j) {
            Tok::Class => true,
            Tok::Data => matches!(self.peek_at(j + 1), Tok::Class),
            Tok::Ident(w) => {
                w == "interface"
                    || ((w == "enum" || w == "value") && matches!(self.peek_at(j + 1), Tok::Class))
            }
            _ => false,
        }
    }

    fn at_decl_kw(&self) -> bool {
        matches!(self.peek(), Tok::Fun | Tok::Class | Tok::Object)
            || (self.at(&Tok::Data) && matches!(self.peek_at(1), Tok::Class | Tok::Object))
            || matches!(self.peek(), Tok::Ident(w) if w == "interface")
    }

    /// Consume a `where` clause — `where T : Bound, U : Other` — if one follows.
    fn skip_where_clause(&mut self) -> Result<(), String> {
        if !matches!(self.peek(), Tok::Ident(w) if w == "where") {
            return Ok(());
        }
        self.advance();
        loop {
            self.ident()?;
            self.eat(&Tok::Colon)?;
            self.type_ref()?;
            if !self.at(&Tok::Comma) {
                return Ok(());
            }
            self.advance();
        }
    }

    /// Consume `Companion.` after a receiver type's `.`, answering whether it
    /// was there — the receiver is then that type's companion object.
    fn companion_qualifier(&mut self) -> bool {
        let named = matches!(self.peek(), Tok::Ident(n) if n == "Companion");
        if named && matches!(self.peek_at(1), Tok::Dot) && matches!(self.peek_at(2), Tok::Ident(_))
        {
            self.advance();
            self.advance();
            return true;
        }
        false
    }

    fn fun_decl(&mut self) -> Result<FunDecl, String> {
        self.fun_decl_mods(Mods::default())
    }

    fn fun_decl_mods(&mut self, mods: Mods) -> Result<FunDecl, String> {
        let line = self.line();
        self.eat(&Tok::Fun)?;
        // An optional generic parameter list, `fun <T> f(x: T)`. Coarse typing
        // keeps no type variables, so the list is consumed and only the NAMES
        // are kept — a `T`-typed parameter reads as `Unknown`, which is how the
        // frontend already handles a value it cannot type.
        // A method's own parameters ADD to the enclosing class's rather than
        // replacing them: inside `class Box<T> { fun <U> f(a: T, b: U) }` both
        // `T` and `U` are type variables.
        let mut tps = self.type_params.clone();
        let (declared, reified) = self.type_params_decl_reified();
        let own_tps = declared.clone();
        let mut sig_recv: Option<TypeExpr> = None;
        let mut sig_params: Vec<(String, Option<TypeExpr>, bool)> = Vec::new();
        tps.extend(declared);
        let outer_tps = std::mem::replace(&mut self.type_params, tps);
        let outer_reified = std::mem::replace(&mut self.reified_params, reified.clone());
        // `fun ((Int) -> Int).name(…)` — an extension on a FUNCTION type, which
        // Kotlin's grammar requires to be parenthesized as a receiver. The
        // receiver names no class; a call resolves it as the sole extension
        // of that name, the path every untyped receiver takes.
        let mut recv = None;
        let name = if self.at(&Tok::LParen) {
            let mut depth = 0i32;
            loop {
                match self.bump() {
                    Tok::LParen => depth += 1,
                    Tok::RParen => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    Tok::Eof => return Err("unterminated receiver type".into()),
                    _ => {}
                }
            }
            if self.at(&Tok::Question) {
                self.advance();
            }
            self.eat(&Tok::Dot)?;
            recv = Some(("Function".to_string(), Type::Obj, None));
            self.ident()?
        } else {
            // `fun Recv.name(…)` — an extension. The first identifier is
            // the receiver type only when a `.` follows it.
            let recv_at = self.pos;
            let first = self.ident()?;
            // A NULLABLE receiver (`fun String?.orBlank()`) is the same
            // extension, callable on `null` as well.
            let nullable_dot = self.at(&Tok::Question) && matches!(self.peek_at(1), Tok::Dot);
            if nullable_dot {
                self.advance();
            }
            if self.at(&Tok::Dot) {
                sig_recv = Some(TypeExpr::Named {
                    name: first.clone(),
                    args: Vec::new(),
                    nullable: nullable_dot,
                });
                self.advance();
                // `fun String.Companion.f()` — an extension on a type's
                // companion object, called as `String.f()`.
                let first = match self.companion_qualifier() {
                    true => format!("{first}$Companion"),
                    false => first,
                };
                let (ty, class) = (Type::from_name(&first), None);
                let class = if ty == Type::Unknown {
                    Some(first.clone())
                } else {
                    class
                };
                recv = Some((
                    first,
                    if ty == Type::Unknown { Type::Obj } else { ty },
                    class,
                ));
                self.ident()?
            } else if self.at(&Tok::Lt) {
                // `fun List<Int>.sum2()` — a generic receiver keeps its head name.
                sig_recv = self.written_type_at(recv_at).map(|(t, _)| t);
                self.skip_type_args();
                if self.at(&Tok::Question) {
                    self.advance();
                }
                self.eat(&Tok::Dot)?;
                recv = Some((first.clone(), Type::Obj, None));
                self.ident()?
            } else {
                first
            }
        };
        self.eat(&Tok::LParen)?;
        let mut params = Vec::new();
        // The type variable each parameter was declared with, positionally.
        let mut param_tps: Vec<Option<String>> = Vec::new();
        while !self.at(&Tok::RParen) {
            // `vararg`, and the two lambda-parameter modifiers. `crossinline`
            // and `noinline` both constrain what an INLINED lambda may do —
            // a non-local return, and being stored rather than called — and
            // neither changes what the call computes, so they are consumed the
            // way the declaration modifiers above are.
            let mut is_vararg = false;
            loop {
                match self.peek() {
                    Tok::Ident(w) if w == "vararg" => {
                        is_vararg = true;
                        self.advance();
                    }
                    Tok::Ident(w) if w == "crossinline" || w == "noinline" => {
                        self.advance();
                    }
                    _ => break,
                }
            }
            let pname = self.ident()?;
            self.last_fn_recv = None;
            let ann = if self.at(&Tok::Colon) {
                self.advance();
                sig_params.push((
                    pname.clone(),
                    self.written_type_at(self.pos)
                        .filter(|_| !is_vararg)
                        .map(|(t, _)| t),
                    false,
                ));
                self.type_ref()?
            } else {
                self.last_type_param = None;
                TypeArg::unknown()
            };
            let fn_recv = self.last_fn_recv.take();
            let TypeArg {
                ty,
                class,
                args: type_args,
            } = ann;
            // A `vararg T` arrives as an array, so the result of a call is not
            // the parameter's own type — it cannot supply a type argument.
            param_tps.push(if is_vararg {
                None
            } else {
                self.last_type_param.take()
            });
            // A default value, `fun f(a: Int, b: Int = 10)`.
            let default = if self.at(&Tok::Assign) {
                self.advance();
                Some(self.expr()?)
            } else {
                None
            };
            if default.is_some() {
                if let Some(last) = sig_params.last_mut() {
                    last.2 = true;
                }
            }
            let p_written = sig_params
                .last()
                .filter(|s| s.0 == pname)
                .and_then(|s| s.1.clone());
            params.push(Param {
                name: pname,
                // A `vararg` parameter arrives as an array of the declared
                // element type, so its own coarse type is a heap object; the
                // element type rides in `vararg` for the body's `for` loop.
                ty: if is_vararg { Type::Obj } else { ty },
                class,
                default,
                vararg: is_vararg.then_some(ty),
                // A `vararg T` binds an ARRAY of the declared type, so the
                // annotation's own arguments do not describe the binding.
                type_args: if is_vararg { Vec::new() } else { type_args },
                // A free function's parameter names no CLASS type variable —
                // only a secondary constructor's does, and that is parsed
                // elsewhere.
                fn_recv,
                type_param_of: None,
                written: p_written,
            });
            if self.at(&Tok::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.eat(&Tok::RParen)?;
        let sig_ret_written = self
            .at(&Tok::Colon)
            .then(|| self.written_type_at(self.pos + 1).map(|(t, _)| t))
            .flatten();
        let (ret_annot, ret_class, ret_type_args, ret_tp) = if self.at(&Tok::Colon) {
            self.advance();
            let t = self.type_ref()?;
            (Some(t.ty), t.class, t.args, self.last_type_param.take())
        } else {
            (None, None, Vec::new(), None)
        };
        // `where T : Comparable<T>, U : Any` — bounds on the type variables,
        // which the coarse typing does not keep.
        self.skip_where_clause()?;
        // Pair the result's type variable with the parameter that carries it.
        let ret_type_param_of = ret_tp.as_ref().and_then(|r| {
            param_tps
                .iter()
                .position(|p| p.as_deref() == Some(r.as_str()))
        });
        // …and, failing that, with the enclosing class's type parameter of that
        // name: `class Box<T>(val v: T) { fun get(): T = v }` reads its width
        // from the RECEIVER's type argument rather than from an argument of its
        // own. Both can hold at once (`fun id(x: T): T` inside `Box<T>`); the
        // argument is checked first at the call site because it is present even
        // where the receiver's instantiation is not known.
        let ret_class_type_param_of = ret_tp.and_then(|r| {
            self.class_type_params
                .iter()
                .position(|p| p.as_str() == r.as_str())
        });
        // Body is either a block `{ … }` or a single-expression body `= expr`
        // (Kotlin `fun f(...) = expr`), which desugars to `{ return expr }`.
        // An `abstract`/`interface` member has NO body: the declaration ends
        // right there, and the next token opens the following member (or closes
        // the class body).
        let bodyless = !self.at(&Tok::Assign) && !self.at(&Tok::LBrace);
        let (body, is_expr_body) = if bodyless {
            (Vec::new(), false)
        } else {
            self.bodies.push(BodyKind::Fun);
            let body = if self.at(&Tok::Assign) {
                self.advance();
                self.expr()
                    .map(|e| (vec![Stmt::new(line, StmtKind::Return(Some(e)))], true))
            } else {
                self.block().map(|b| (b, false))
            };
            self.bodies.pop();
            body?
        };
        // With no explicit return annotation, a block body defaults to `Unit`
        // (its value is discarded); an `= expr` body's type is the expression's,
        // which the frontend doesn't fully infer — leave it `Unknown` so callers
        // lower conservatively rather than being forced to `Unit`.
        let ret = match ret_annot {
            Some(t) => t,
            None if is_expr_body => Type::Unknown,
            None => Type::Unit,
        };
        // `fun <T> id(x: T) = x` — an expression body that IS a parameter
        // declared with a type variable has that variable as its result type,
        // so the call site reads the width off the argument exactly as it does
        // for a written `: T`.
        let ret_type_param_of = ret_type_param_of.or_else(|| {
            let [Stmt {
                kind: StmtKind::Return(Some(Expr::Var(v))),
                ..
            }] = &body[..]
            else {
                return None;
            };
            (ret_annot.is_none() && is_expr_body)
                .then(|| params.iter().position(|p| &p.name == v))
                .flatten()
                .filter(|i| param_tps.get(*i).is_some_and(|t| t.is_some()))
        });
        // The written signature, published only now that the body (and any
        // local `fun` in it) has been read.
        let ret_written = sig_ret_written
            .clone()
            .filter(|_| own_tps.is_empty() && self.class_type_params.is_empty());
        let sig_ret = match ret_annot {
            Some(_) => sig_ret_written,
            None if is_expr_body => None,
            None => Some(TypeExpr::Named {
                name: "Unit".to_string(),
                args: Vec::new(),
                nullable: false,
            }),
        };
        self.last_fun_sig = Some(MemberKind::Fun {
            own_tps,
            recv: sig_recv,
            params: sig_params,
            ret: sig_ret,
        });
        self.type_params = outer_tps;
        self.reified_params = outer_reified;
        Ok(FunDecl {
            name,
            recv,
            reified,
            params,
            ret,
            ret_class,
            ret_type_param_of,
            ret_class_type_param_of,
            ret_type_args,
            body,
            line,
            is_abstract: bodyless,
            is_open: mods.open,
            is_override: mods.override_,
            is_final: mods.final_,
            is_inline: mods.inline,
            ret_written,
        })
    }

    /// A `class C(...)`, `data class C(...)`, `object O { ... }`, or
    /// `interface I { ... }`, with the modifiers already consumed by
    /// [`Parser::modifiers`].
    fn class_decl(&mut self) -> Result<ClassDecl, String> {
        self.class_decl_mods(Mods::default(), None, None)
    }

    /// `companion_of` names the enclosing class when this is a `companion
    /// object`: the declaration is then an `object` whose name is synthesized
    /// from the owner, because the companion may be written without one.
    ///
    /// `nested_in` names the enclosing class when this declaration sits inside
    /// another class's BODY. A nested class has no outer-instance reference, so
    /// it is an ordinary top-level class wearing a qualified name — and the
    /// name it wears is the JVM's own binary one, `Owner$Nested`, which is what
    /// the reference toolchain prints for the identity and throwable
    /// `toString` forms (`Sd$Plain@1b6d`, `Outer$Boom: bad`). `$` cannot appear
    /// in a Kotlin identifier, so the qualified name can never collide with a
    /// declared one, and nesting deeper simply prefixes again (`A$B$C`).
    fn class_decl_mods(
        &mut self,
        mods: Mods,
        companion_of: Option<&str>,
        nested_in: Option<&str>,
    ) -> Result<ClassDecl, String> {
        let line = self.line();
        // `value class Uid(val v: Int)` — a class with one property that the
        // JVM may represent as the property itself. What a program can OBSERVE
        // of one is a `data class`'s surface: a `toString` naming the property,
        // and equality over it. The representation is what `value` changes, and
        // this frontend has no representation to change.
        let is_value = matches!(self.peek(), Tok::Ident(w) if w == "value")
            && matches!(self.peek_at(1), Tok::Class);
        if is_value {
            self.advance();
        }
        let mut is_data = if self.at(&Tok::Data) {
            self.advance();
            true
        } else {
            is_value
        };
        // `data object X` is an `object`, not a `data class`: it has no
        // constructor properties for the generated members to be over. The one
        // thing the `data` adds that a program can observe is a `toString`
        // answering the NAME — a plain `object` renders as `X@<hash>` — and a
        // synthesized override below supplies exactly that. Its equality is
        // identity either way, a singleton having only itself to equal.
        let is_data_object = is_data && self.at(&Tok::Object);
        if is_data_object {
            is_data = false;
        }
        // `enum class E(…) { A, B; … }`. A soft keyword, matched positionally so
        // only an `enum` directly in front of `class` is one.
        let is_enum = matches!(self.peek(), Tok::Ident(w) if w == "enum")
            && matches!(self.peek_at(1), Tok::Class);
        if is_enum {
            self.advance();
        }
        let is_interface = matches!(self.peek(), Tok::Ident(w) if w == "interface");
        let is_object = if is_interface {
            self.advance();
            false
        } else if self.at(&Tok::Object) {
            self.advance();
            // An object EXPRESSION is a class, not a singleton: every
            // evaluation builds a fresh instance.
            self.anon_object.is_none()
        } else {
            self.eat(&Tok::Class)?;
            false
        };
        let mut companion_alias = None;
        let name = match companion_of {
            // `companion object { … }` may be anonymous, and a named one
            // (`companion object Factory`) is still reached through the owner —
            // so either way the declaration is hoisted under the owner's name.
            Some(owner) => {
                if let Tok::Ident(n) = self.peek().clone() {
                    self.advance();
                    companion_alias = Some(n);
                }
                companion_name(owner)
            }
            None if self.anon_object.is_some() => self.anon_object.take().unwrap_or_default(),
            None => {
                let simple = self.ident()?;
                match nested_in {
                    Some(owner) => nested_class_name(owner, &simple),
                    None => simple,
                }
            }
        };
        // A generic class keeps only its head name; the coarse type system
        // carries no type variables. The parameter NAMES are still recorded, so
        // an annotation that mentions one (`val v: T`) resolves to the unknown
        // type rather than to a heap class called `T` — see [`Parser::type_ref`].
        let tp_from = self.pos;
        let tps = self.type_params_decl();
        let (variance, tp_list) = if tps.is_empty() {
            (Vec::new(), None)
        } else {
            self.type_param_header(tp_from, self.pos - 1)
        };
        let mut member_types: Vec<MemberType> = Vec::new();
        let outer_ctps = std::mem::replace(&mut self.class_type_params, tps.clone());
        let outer_tps = std::mem::replace(&mut self.type_params, tps.clone());

        // `class C private constructor(…)` — the primary constructor spelled
        // with its keyword, which a visibility modifier needs. The visibility
        // is not enforced here.
        let ctor_at = match self.peek() {
            Tok::Ident(v)
                if matches!(v.as_str(), "private" | "protected" | "internal" | "public") =>
            {
                1
            }
            _ => 0,
        };
        if matches!(self.peek_at(ctor_at), Tok::Ident(w) if w == "constructor")
            && matches!(self.peek_at(ctor_at + 1), Tok::LParen)
        {
            for _ in 0..=ctor_at {
                self.advance();
            }
        }
        // Primary constructor (classes only). `object`s and `interface`s have
        // none.
        let mut params = Vec::new();
        let has_primary = !is_object && !is_interface && self.at(&Tok::LParen);
        if has_primary {
            self.advance();
            while !self.at(&Tok::RParen) {
                // A constructor property carries modifiers like any other:
                // `class Base(override val name: String)` is how a class
                // satisfies an interface's declared property with storage, and
                // `private val` is just as legal.
                let pmods = self.modifiers();
                let kind = match self.peek() {
                    Tok::Val => {
                        self.advance();
                        PropKind::Val
                    }
                    Tok::Var => {
                        self.advance();
                        PropKind::Var
                    }
                    _ => PropKind::None,
                };
                let pname = self.ident()?;
                self.eat(&Tok::Colon)?;
                if kind != PropKind::None {
                    member_types.push(MemberType {
                        name: pname.clone(),
                        private: pmods.private_,
                        kind: MemberKind::Prop {
                            mutable: kind == PropKind::Var,
                            ty: self.written_type_at(self.pos).map(|(t, _)| t),
                        },
                    });
                }
                let TypeArg {
                    ty,
                    class,
                    args: type_args,
                } = self.type_ref()?;
                // The type variable this parameter was declared with, as an
                // index into the class's list — what a construction site reads
                // the type argument off (see [`CtorProp::type_param_of`]).
                let type_param_of = self.last_type_param.take().and_then(|r| {
                    self.class_type_params
                        .iter()
                        .position(|p| p.as_str() == r.as_str())
                });
                let default = if self.at(&Tok::Assign) {
                    self.advance();
                    Some(self.expr()?)
                } else {
                    None
                };
                params.push(CtorProp {
                    name: pname,
                    ty,
                    class,
                    kind,
                    default,
                    type_param_of,
                    type_args,
                });
                if self.at(&Tok::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.eat(&Tok::RParen)?;
        }
        // Every enum constant carries the two properties `Enum` declares —
        // `name` and `ordinal`. They are appended to the primary constructor so
        // the ordinary class lowering stores them like any other `val`, and the
        // entry lowering below is what supplies their arguments; the constants
        // are the only construction sites, so a user never sees the extra
        // parameters. Appending (rather than prepending) keeps the DECLARED
        // parameters at the positions an entry's argument list writes them.
        // An enum that writes no primary but declares secondary constructors
        // has none, as any other class: its constants select among the
        // secondaries, and the implicit primary (which takes only the two
        // `Enum` properties) is reached by delegation alone.
        let wrote_primary = has_primary;
        let has_primary = has_primary || is_enum;
        if is_enum {
            for (pname, ty) in [("name", Type::String), ("ordinal", Type::Int)] {
                if params.iter().any(|p| p.name == pname) {
                    return Err(format!(
                        "enum class {name}: `{pname}` is already declared by Enum"
                    ));
                }
                params.push(CtorProp {
                    name: pname.to_string(),
                    ty,
                    class: None,
                    kind: PropKind::Val,
                    default: None,
                    // The two properties `Enum` declares are not generic.
                    type_param_of: None,
                    type_args: Vec::new(),
                });
            }
        }
        if is_data && params.iter().all(|p| p.kind == PropKind::None) {
            return Err(format!(
                "data class {name} needs at least one `val`/`var` constructor property"
            ));
        }

        // Supertype list: `: Super(args), Iface1, Iface2`. Only the *first*
        // entry may carry constructor arguments — Kotlin's own rule, since a
        // class has exactly one superclass and interfaces have no constructor.
        let mut parents = Vec::new();
        let mut parent_args: Vec<Vec<TypeArg>> = Vec::new();
        let mut super_args = Vec::new();
        let mut delegates: Vec<(String, Expr)> = Vec::new();
        if self.at(&Tok::Colon) {
            self.advance();
            loop {
                if let Some((t, _)) = self.written_type_at(self.pos) {
                    member_types.push(MemberType {
                        name: String::new(),
                        private: false,
                        kind: MemberKind::Super(t),
                    });
                }
                let pname = self.qualified_ident()?;
                // A generic supertype (`Box<Int>`) keeps its head name AND its
                // written arguments: a subclass declares no type parameters of
                // its own, so this is the only place the inherited `T`-typed
                // members' width is named.
                let pargs = self.type_args_list();
                if self.at(&Tok::LParen) {
                    if !parents.is_empty() {
                        return Err(format!(
                            "class {name}: only the superclass may take constructor arguments \
                             (line {})",
                            self.line()
                        ));
                    }
                    self.advance();
                    while !self.at(&Tok::RParen) {
                        super_args.push(self.expr()?);
                        if self.at(&Tok::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    self.eat(&Tok::RParen)?;
                }
                // `: I by expr` — interface delegation. Every member of `I`
                // the class does not itself declare is forwarded to the value
                // of `expr`.
                if matches!(self.peek(), Tok::Ident(w) if w == "by") {
                    self.advance();
                    self.no_trailing_lambda = true;
                    let d = self.expr();
                    self.no_trailing_lambda = false;
                    delegates.push((pname.clone(), d?));
                }
                parents.push(pname);
                parent_args.push(pargs);
                if self.at(&Tok::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        let has_where = matches!(self.peek(), Tok::Ident(w) if w == "where");
        // `class C<T> where T : Bound { … }` — bounds the typing does not keep.
        self.skip_where_clause()?;
        // Body: methods, plus (for `object`) property initializers.
        let mut methods = Vec::new();
        let mut obj_props = Vec::new();
        let mut companion = None;
        let mut inits: Vec<InitBlock> = Vec::new();
        let mut secondaries: Vec<SecondaryCtor> = Vec::new();
        let mut abstract_props: Vec<CtorProp> = Vec::new();
        let mut entries: Vec<EnumEntry> = Vec::new();
        if self.at(&Tok::LBrace) {
            self.advance();
            // An enum body opens with its constants, comma-separated, and the
            // members (if any) follow a `;`. The constants come first in the
            // grammar, so they are consumed before the member loop rather than
            // being distinguished from a member by lookahead.
            if is_enum {
                entries = self.enum_entries()?;
            }
            while !self.at(&Tok::RBrace) && !self.at(&Tok::Eof) {
                if self.at(&Tok::Semi) {
                    self.advance();
                    continue;
                }
                // Annotations (`@JvmStatic`, `@Suppress(…)`) change nothing the
                // program computes; they are read and dropped.
                if self.at(&Tok::At) {
                    self.skip_annotations();
                    continue;
                }
                // `companion object [Name] { … }` — one per class.
                if matches!(self.peek(), Tok::Ident(w) if w == "companion")
                    && matches!(self.peek_at(1), Tok::Object)
                {
                    self.advance();
                    if companion.is_some() {
                        return Err(format!(
                            "class {name}: only one companion object is allowed"
                        ));
                    }
                    companion = Some(Box::new(self.class_decl_mods(
                        Mods::default(),
                        Some(&name),
                        None,
                    )?));
                    continue;
                }
                // `init { … }` — an initializer block. A soft keyword, so it is
                // matched positionally: only an `init` directly followed by `{`
                // is one, leaving a property or method named `init` alone.
                if matches!(self.peek(), Tok::Ident(w) if w == "init")
                    && matches!(self.peek_at(1), Tok::LBrace)
                {
                    if is_interface {
                        return Err(format!(
                            "interface {name}: an `init` block needs a constructor; \
                             interfaces have none"
                        ));
                    }
                    self.advance(); // `init`
                                    // The shared block rule, so an `init` body accepts `;`
                                    // separators and everything else a `fun` body does.
                    let body = self.block()?;
                    inits.push(InitBlock {
                        after_props: obj_props.len(),
                        body,
                    });
                    continue;
                }
                // `constructor(…) [: this(…) | : super(…)] { … }` — a secondary
                // constructor.
                if matches!(self.peek(), Tok::Ident(w) if w == "constructor") {
                    if is_interface || is_object {
                        return Err(format!(
                            "{name}: a secondary constructor needs a constructor; \
                             an interface and an object have none"
                        ));
                    }
                    secondaries.push(self.secondary_ctor()?);
                    continue;
                }
                let mods = self.modifiers();
                // A NESTED declaration — `sealed class Sd { data class Circ… }`,
                // the canonical sealed idiom. A nested class is not a member: it
                // has no outer-instance reference and its own body is an
                // ordinary class body, so it is hoisted to the top level under
                // the qualified name `Owner$Nested` and resolved from there.
                // The forms accepted are exactly the top-level ones.
                // An `inner class` is hoisted the same way, carrying the
                // enclosing instance as a hidden first constructor property.
                if self.at_class_kw() {
                    let inner = mods.inner;
                    let mut nested = self.class_decl_mods(mods, None, Some(&name))?;
                    if inner {
                        if is_interface || is_object {
                            return Err(format!(
                                "{name}: an `inner` class needs an enclosing instance; \
                                 an interface and an object have none"
                            ));
                        }
                        if nested.is_data
                            || nested.is_object
                            || nested.is_interface
                            || nested.is_enum
                            || (!nested.has_primary && !nested.secondaries.is_empty())
                        {
                            return Err(format!(
                                "class {}: only a plain `inner class` with a primary \
                                 constructor is supported",
                                nested.name
                            ));
                        }
                        nested.params.insert(
                            0,
                            CtorProp {
                                name: INNER_OUTER_FIELD.to_string(),
                                ty: Type::Obj,
                                class: Some(name.clone()),
                                kind: PropKind::Val,
                                default: None,
                                type_param_of: None,
                                type_args: Vec::new(),
                            },
                        );
                        nested.has_primary = true;
                        nested.inner_of = Some(name.clone());
                        // An inner class's members see the outer type parameters, so
                        // the outer class's variance applies to them too.
                        if nested.type_params.is_empty() {
                            member_types.extend(nested.member_types.iter().cloned());
                        }
                    }
                    self.nested_names.push(nested.name.clone());
                    self.pending_classes.push(nested);
                    continue;
                }
                if matches!(self.peek(), Tok::Val | Tok::Var) {
                    let at = self.pos;
                    let typed = matches!(self.toks[at + 1].tok, Tok::Ident(_))
                        && matches!(self.toks[at + 2].tok, Tok::Colon);
                    if let Tok::Ident(n) = &self.toks[at + 1].tok {
                        member_types.push(MemberType {
                            name: n.clone(),
                            private: mods.private_,
                            kind: MemberKind::Prop {
                                mutable: self.at(&Tok::Var),
                                ty: typed
                                    .then(|| self.written_type_at(at + 3).map(|(t, _)| t))
                                    .flatten(),
                            },
                        });
                    }
                }
                if self.at(&Tok::Fun) {
                    let f = self.fun_decl_mods(mods)?;
                    if let Some(kind) = self.last_fun_sig.take() {
                        member_types.push(MemberType {
                            name: f.name.clone(),
                            private: mods.private_,
                            kind,
                        });
                    }
                    methods.push(f);
                    continue;
                }
                match self.peek() {
                    Tok::Fun => methods.push(self.fun_decl_mods(mods)?),
                    // A body property: `val n = expr` / `var c: Int = expr`, in a
                    // class as well as an `object`. An `interface` has no
                    // storage to put one in, so it is rejected there.
                    Tok::Val | Tok::Var => {
                        if mods.lateinit {
                            obj_props.push(self.lateinit_prop(mods.private_)?);
                            continue;
                        }
                        // `val x: T get() = …` is a computed property: a
                        // zero-argument method wearing property syntax, which is
                        // what it lowers to. An interface may carry one too —
                        // it has a body, so it needs no storage.
                        if let Some(f) = self.accessor_prop(mods)? {
                            if !self.ext_setters.is_empty() {
                                return Err(format!(
                                    "member extension property {} with a setter is not supported (line {})",
                                    f.name, f.line
                                ));
                            }
                            methods.push(f);
                            continue;
                        }
                        // `val x: T` with nothing after it declares the property
                        // WITHOUT storage — the only form an `interface` can
                        // carry, and what `abstract val` means in a class. A
                        // form that does need storage still has none to go in
                        // inside an interface, so that stays an error.
                        if let Some(p) = self.abstract_prop()? {
                            // In a concrete class body the same spelling is a
                            // STORED property an `init` block assigns (`val b:
                            // Int` then `init { b = a * 2 }`). Until that
                            // assignment runs it holds the JVM default, which a
                            // member called from an earlier initializer sees.
                            if !is_interface && !mods.abstract_ {
                                let nullable = matches!(self.toks[self.pos - 1].tok, Tok::Question);
                                obj_props.push(deferred_prop(p, nullable));
                            } else {
                                abstract_props.push(p);
                            }
                            continue;
                        }
                        if is_interface {
                            return Err(format!(
                                "interface {name}: a property with an initializer needs storage; \
                                 interfaces have none"
                            ));
                        }
                        let mut prop = self.body_prop()?;
                        methods.extend(self.prop_accessors(&mut prop, &name)?);
                        obj_props.push(prop);
                    }
                    other => {
                        return Err(format!(
                            "class {name}: expected `fun` or a property, found {other:?} (line {})",
                            self.line()
                        ))
                    }
                }
            }
            self.eat(&Tok::RBrace)?;
        }

        // An enum with an abstract member is itself abstract (and Kotlin then
        // requires every constant to carry a body, which the missing
        // constructor reports); an enum any of whose constants carries a body is
        // extended by that constant's synthetic subclass, so it must be open.
        let is_abstract = mods.abstract_ || (is_enum && methods.iter().any(|m| m.is_abstract));
        let is_open = mods.open || (is_enum && entries.iter().any(|e| e.body.is_some()));
        if is_enum {
            thread_enum_props(&name, &mut secondaries)?;
            // The constants, `values()`, `valueOf` and `entries` all live on the
            // enum's companion, which is how `E.RED` already resolves — an enum
            // may also declare a companion of its own, so they are MERGED into
            // it rather than replacing it.
            companion = Some(Box::new(self.lower_enum_entries(
                &name,
                entries,
                &params,
                &secondaries,
                companion,
                line,
            )?));
        }

        self.type_params = outer_tps;
        self.class_type_params = outer_ctps;
        // The `data object`'s one generated member, synthesized rather than
        // special-cased downstream: it is an ordinary `override toString`, so
        // the display path, the `toString` registry and a nested render all
        // reach it the way they reach a hand-written one.
        if is_data_object {
            methods.push(FunDecl {
                reified: Vec::new(),
                name: "toString".to_string(),
                recv: None,
                params: Vec::new(),
                ret: Type::String,
                ret_class: None,
                ret_type_param_of: None,
                ret_class_type_param_of: None,
                ret_type_args: Vec::new(),
                body: vec![Stmt::new(
                    line,
                    StmtKind::Return(Some(Expr::Str(vec![StrExpr::Text(name.clone())]))),
                )],
                line,
                is_abstract: false,
                is_open: false,
                is_override: true,
                is_final: false,
                is_inline: false,
                ret_written: None,
            });
        }
        let simple = name.rsplit('$').next().unwrap_or(&name).to_string();
        let kind_word = if is_interface { "interface" } else { "class" };
        let variance_header = tp_list
            .filter(|_| !has_where)
            .map(|l| format!("{kind_word} {simple}<{l}>"));
        Ok(ClassDecl {
            name,
            companion_alias,
            type_params: tps,
            variance,
            variance_header,
            member_types,
            params,
            obj_props,
            methods,
            is_data,
            inner_of: None,
            captures: Vec::new(),
            local_seq: None,
            is_object,
            is_interface,
            is_abstract,
            is_open,
            is_sealed: mods.sealed,
            parents,
            parent_args,
            super_args,
            delegates,
            companion,
            has_primary: has_primary && (wrote_primary || secondaries.is_empty()),
            inits,
            secondaries,
            abstract_props,
            is_enum,
            line,
        })
    }

    /// The constant list at the head of an `enum class` body:
    /// `RED, GREEN(2), BLUE { override fun f() = … }` with an optional trailing
    /// `,` and a `;` before the members.
    ///
    /// The list may be empty (`enum class E { ; fun f() = 1 }`, and the
    /// degenerate `enum class E {}`), so a body that opens on `;` or `}` is not
    /// an error.
    fn enum_entries(&mut self) -> Result<Vec<EnumEntry>, String> {
        let mut entries = Vec::new();
        while matches!(self.peek(), Tok::Ident(_)) {
            let line = self.line();
            let name = self.ident()?;
            let mut args = Vec::new();
            if self.at(&Tok::LParen) {
                self.advance();
                while !self.at(&Tok::RParen) {
                    args.push(self.call_arg()?);
                    if self.at(&Tok::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.eat(&Tok::RParen)?;
            }
            // `RED { … }` — the constant's own body, an anonymous subclass of
            // the enum. Only its methods are taken: Kotlin allows a property
            // there too, but one would need storage on the subclass, and
            // rejecting is better than dropping it silently.
            let body = if self.at(&Tok::LBrace) {
                self.advance();
                let mut ms = Vec::new();
                while !self.at(&Tok::RBrace) && !self.at(&Tok::Eof) {
                    if self.at(&Tok::Semi) {
                        self.advance();
                        continue;
                    }
                    let mods = self.modifiers();
                    if !self.at(&Tok::Fun) {
                        return Err(format!(
                            "enum constant {name}: only a `fun` may be overridden in a \
                             constant's body (line {})",
                            self.line()
                        ));
                    }
                    ms.push(self.fun_decl_mods(mods)?);
                }
                self.eat(&Tok::RBrace)?;
                Some(ms)
            } else {
                None
            };
            entries.push(EnumEntry {
                name,
                args,
                body,
                line,
            });
            if self.at(&Tok::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        if self.at(&Tok::Semi) {
            self.advance();
        }
        Ok(entries)
    }

    /// Lower an `enum class`'s constants onto its companion object.
    ///
    /// Each constant becomes a `val` on the companion holding one instance, so
    /// `E.RED` resolves through the companion rewrite every `Owner.member`
    /// already uses, and the constant is a SINGLETON — evaluated once when the
    /// companion initializes, which is what makes `E.RED === E.RED` and the
    /// `when (c) { E.RED -> … }` comparison come out right.
    ///
    /// Alongside them go the three members `Enum`'s companion contributes:
    /// `values()` (a fresh array per call, as on the JVM), `entries` (the
    /// standing list), and `valueOf` (which throws `IllegalArgumentException`
    /// for an unknown name, with the JVM's exact message).
    fn lower_enum_entries(
        &mut self,
        cls: &str,
        entries: Vec<EnumEntry>,
        params: &[CtorProp],
        secondaries: &[SecondaryCtor],
        companion: Option<Box<ClassDecl>>,
        line: u32,
    ) -> Result<ClassDecl, String> {
        let mut comp = match companion {
            Some(c) => *c,
            None => ClassDecl {
                name: companion_name(cls),
                variance: Vec::new(),
                variance_header: None,
                member_types: Vec::new(),
                companion_alias: None,
                inner_of: None,
                captures: Vec::new(),
                local_seq: None,
                // An `enum class` cannot declare type parameters.
                type_params: Vec::new(),
                params: Vec::new(),
                obj_props: Vec::new(),
                methods: Vec::new(),
                is_data: false,
                is_object: true,
                is_interface: false,
                is_abstract: false,
                is_open: false,
                is_sealed: false,
                parents: Vec::new(),
                parent_args: Vec::new(),
                super_args: Vec::new(),
                delegates: Vec::new(),
                companion: None,
                has_primary: false,
                inits: Vec::new(),
                secondaries: Vec::new(),
                abstract_props: Vec::new(),
                is_enum: false,
                line,
            },
        };

        // The constants are prepended so they initialize before anything the
        // user's own companion declares — a companion property may read `E.RED`,
        // but a constant can never read a user property.
        let mut props = Vec::with_capacity(entries.len() + 1);
        // The most positional arguments any constructor takes: the declared
        // parameters, minus the two `Enum` ones every constructor carries.
        // Past that a constant names the hidden ones, so it is reported here
        // in the constant's own terms.
        let most = std::iter::once(params.len())
            .chain(secondaries.iter().map(|s| s.params.len()))
            .max()
            .unwrap_or(0)
            .saturating_sub(2);
        let variadic = secondaries
            .iter()
            .any(|s| s.params.iter().any(|p| p.vararg.is_some()));
        // With one constructor and no defaults, a constant passes exactly the
        // declared parameters.
        let exact = secondaries.is_empty() && params.iter().all(|p| p.default.is_none());
        for (ordinal, e) in entries.iter().enumerate() {
            let positional = e
                .args
                .iter()
                .filter(|a| !matches!(a, Expr::Named { .. }))
                .count();
            if exact && e.args.len() != most {
                return Err(format!(
                    "enum constant {cls}.{} takes {most} argument(s), but {} were given (line {})",
                    e.name,
                    e.args.len(),
                    e.line
                ));
            }
            if positional > most && !variadic {
                return Err(format!(
                    "enum constant {cls}.{} takes at most {most} argument(s), but {positional} were given (line {})",
                    e.name, e.line
                ));
            }
            // `E(<written args>, name = "NAME", ordinal = n)` — or, for a
            // constant with a body, `E$NAME()`, whose synthetic subclass
            // forwards the same arguments to `E`'s constructor. The two `Enum`
            // properties go by NAME, so the written arguments select among the
            // primary and the secondary constructors (each of which carries
            // the same two, see [`thread_enum_props`]) and fill defaults
            // exactly as they would at any other construction site.
            let mut args = e.args.clone();
            args.push(named_arg("name", str_lit(&e.name)));
            args.push(named_arg("ordinal", Expr::Int(ordinal as i64)));
            let init = match &e.body {
                None => Expr::Call {
                    name: cls.to_string(),
                    args,
                    line: e.line,
                },
                Some(methods) => {
                    let sub = entry_class_name(cls, &e.name);
                    self.pending_classes.push(ClassDecl {
                        name: sub.clone(),
                        variance: Vec::new(),
                        variance_header: None,
                        member_types: Vec::new(),
                        companion_alias: None,
                        inner_of: None,
                        captures: Vec::new(),
                        local_seq: None,
                        type_params: Vec::new(),
                        params: Vec::new(),
                        obj_props: Vec::new(),
                        methods: methods.clone(),
                        is_data: false,
                        is_object: false,
                        is_interface: false,
                        is_abstract: false,
                        is_open: false,
                        is_sealed: false,
                        parents: vec![cls.to_string()],
                        // An `enum class` cannot declare type parameters, so
                        // its constant subclass writes none either.
                        parent_args: vec![Vec::new()],
                        super_args: args,
                        delegates: Vec::new(),
                        companion: None,
                        has_primary: false,
                        inits: Vec::new(),
                        secondaries: Vec::new(),
                        abstract_props: Vec::new(),
                        // The subclass IS the constant, so it displays and
                        // orders as one.
                        is_enum: true,
                        line: e.line,
                    });
                    Expr::Call {
                        name: sub,
                        args: Vec::new(),
                        line: e.line,
                    }
                }
            };
            props.push(BodyProp {
                name: e.name.clone(),
                ty: Type::Obj,
                class: Some(cls.to_string()),
                init,
                mutable: false,
                lazy: false,
                delegate: false,
                // A constant is an instance of its own enum, which declares no
                // type parameters.
                type_args: Vec::new(),
                type_param_of: None,
                deferred: false,
                lateinit_getter: None,
                line: 0,
            });
        }

        // `E.RED`, referenced the way user code does, so the constants are read
        // back through the same companion rewrite rather than a second path.
        let refs: Vec<Expr> = entries
            .iter()
            .map(|e| Expr::Member {
                recv: Box::new(Expr::Var(cls.to_string())),
                name: e.name.clone(),
                safe: false,
                line,
            })
            .collect();

        props.push(BodyProp {
            name: "entries".to_string(),
            ty: Type::Obj,
            class: None,
            init: Expr::Call {
                name: "listOf".to_string(),
                args: refs.clone(),
                line,
            },
            mutable: false,
            lazy: false,
            delegate: false,
            type_args: Vec::new(),
            type_param_of: None,
            deferred: false,
            lateinit_getter: None,
            line: 0,
        });
        // The companion's own `init` blocks keep their place among ITS
        // properties, so they count the constants prepended ahead of them.
        for b in &mut comp.inits {
            b.after_props += props.len();
        }
        props.append(&mut comp.obj_props);
        comp.obj_props = props;

        // `fun values() = arrayOf(E.RED, …)` — an ARRAY, and a fresh one per
        // call, which is what the JVM's generated `values()` returns.
        comp.methods.push(FunDecl {
            reified: Vec::new(),
            name: "values".to_string(),
            recv: None,
            params: Vec::new(),
            ret: Type::Obj,
            ret_class: None,
            // A synthesized member of a concrete enum: its result is an array of
            // that enum, never a type variable.
            ret_type_param_of: None,
            ret_class_type_param_of: None,
            ret_type_args: Vec::new(),
            body: vec![Stmt::new(
                line,
                StmtKind::Return(Some(Expr::Call {
                    name: "arrayOf".to_string(),
                    args: refs,
                    line,
                })),
            )],
            line,
            is_abstract: false,
            is_open: false,
            is_override: false,
            is_final: false,
            is_inline: false,
            ret_written: None,
        });

        // `fun valueOf(value: String) = when (value) { "RED" -> E.RED; …
        //   else -> throw IllegalArgumentException("No enum constant E.$value") }`
        let subject = "value";
        let mut arms: Vec<WhenArm> = entries
            .iter()
            .map(|e| WhenArm {
                guard: WhenGuard::Conds(vec![WhenCond::Expr(str_lit(&e.name))]),
                body: vec![Stmt::new(
                    line,
                    StmtKind::Expr(Expr::Member {
                        recv: Box::new(Expr::Var(cls.to_string())),
                        name: e.name.clone(),
                        safe: false,
                        line,
                    }),
                )],
            })
            .collect();
        arms.push(WhenArm {
            guard: WhenGuard::Else,
            body: vec![Stmt::new(
                line,
                StmtKind::Expr(Expr::Throw(Box::new(Expr::Call {
                    name: "IllegalArgumentException".to_string(),
                    args: vec![Expr::Str(vec![
                        StrExpr::Text(format!("No enum constant {cls}.")),
                        StrExpr::Expr(Box::new(Expr::Var(subject.to_string()))),
                    ])],
                    line,
                }))),
            )],
        });
        comp.methods.push(FunDecl {
            reified: Vec::new(),
            name: "valueOf".to_string(),
            recv: None,
            params: vec![Param {
                name: subject.to_string(),
                ty: Type::String,
                class: None,
                default: None,
                vararg: None,
                type_args: Vec::new(),
                type_param_of: None,
                written: None,
                fn_recv: None,
            }],
            ret: Type::Obj,
            ret_class: Some(cls.to_string()),
            // Likewise: `valueOf` answers the enum itself.
            ret_type_param_of: None,
            ret_class_type_param_of: None,
            ret_type_args: Vec::new(),
            body: vec![Stmt::new(
                line,
                StmtKind::Return(Some(Expr::When(WhenExpr {
                    subject: Some(Box::new(Expr::Var(subject.to_string()))),
                    binding: None,
                    arms,
                    line,
                }))),
            )],
            line,
            is_abstract: false,
            is_open: false,
            is_override: false,
            is_final: false,
            is_inline: false,
            ret_written: None,
        });

        Ok(comp)
    }

    /// A secondary constructor: `constructor(p: T) : this(a) { … }`.
    ///
    /// The parameter list is a function's minus `vararg` (Kotlin allows it, but
    /// nothing here needs it yet and rejecting is better than mis-binding), and
    /// the body is optional — `constructor(x: Int) : this(x, 0)` is complete.
    fn secondary_ctor(&mut self) -> Result<SecondaryCtor, String> {
        let line = self.line();
        self.advance(); // `constructor`
        self.eat(&Tok::LParen)?;
        let mut params = Vec::new();
        while !self.at(&Tok::RParen) {
            // `constructor(vararg v: Int)` — as for a function, the parameter
            // binds an array of the declared element type.
            let is_vararg = matches!(self.peek(), Tok::Ident(w) if w == "vararg")
                && matches!(self.peek_at(1), Tok::Ident(_));
            if is_vararg {
                self.advance();
            }
            let pname = self.ident()?;
            self.eat(&Tok::Colon)?;
            let TypeArg {
                ty,
                class,
                args: type_args,
            } = self.type_ref()?;
            // The class type variable this parameter was declared with, exactly
            // as a primary-constructor property records it — a construction site
            // that selects THIS constructor fixes the type argument through it.
            let type_param_of = self.last_type_param.take().and_then(|r| {
                self.class_type_params
                    .iter()
                    .position(|p| p.as_str() == r.as_str())
            });
            let default = if self.at(&Tok::Assign) {
                self.advance();
                Some(self.expr()?)
            } else {
                None
            };
            params.push(Param {
                name: pname,
                ty: if is_vararg { Type::Obj } else { ty },
                class,
                default,
                vararg: is_vararg.then_some(ty),
                // An array binding is described by neither the annotation's
                // arguments nor a class type variable.
                type_args: if is_vararg { Vec::new() } else { type_args },
                type_param_of: if is_vararg { None } else { type_param_of },
                written: None,
                fn_recv: None,
            });
            if self.at(&Tok::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.eat(&Tok::RParen)?;
        let deleg = if self.at(&Tok::Colon) {
            self.advance();
            let kw = self.ident()?;
            let is_super = match kw.as_str() {
                "super" => true,
                "this" => false,
                other => {
                    return Err(format!(
                        "secondary constructor: expected `this(…)` or `super(…)` after `:`, \
                         found `{other}` (line {line})"
                    ))
                }
            };
            self.eat(&Tok::LParen)?;
            let mut args = Vec::new();
            while !self.at(&Tok::RParen) {
                args.push(self.call_arg()?);
                if self.at(&Tok::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.eat(&Tok::RParen)?;
            Some(CtorDelegation { is_super, args })
        } else {
            None
        };
        let body = if self.at(&Tok::LBrace) {
            self.block()?
        } else {
            Vec::new()
        };
        Ok(SecondaryCtor {
            params,
            deleg,
            body,
            line,
        })
    }

    /// A stored property with an initializer: `val n: Int = 5`, `var c = 0`, or
    /// the delegated form `val z: Int by lazy { … }`. Used for a class body, an
    /// `object` body, and the top level alike — the three differ in WHERE the
    /// initializer runs, not in how it is written.
    /// `val x: T get() = expr` / `val x: T get() { … }` — a property with a
    /// custom getter and no backing field.
    ///
    /// Kotlin computes such a property on every read, so it is a zero-argument
    /// METHOD wearing property syntax, and that is what it lowers to. Reads
    /// already reach it: `compile_member` resolves a method of the name before a
    /// stored property, so `x.label` runs the getter — and a class implementing
    /// an interface's declared property this way dispatches virtually like any
    /// other override.
    ///
    /// Answers `None` (position untouched) for every other property form.
    /// A top-level `val Recv.name[: T] get() = …` — an extension property,
    /// parsed as the zero-parameter extension function it lowers to. `None`,
    /// with the position untouched, for any other top-level property.
    /// A `var` one comes back as its getter followed by its setter.
    fn extension_prop(&mut self) -> Result<Option<Vec<FunDecl>>, String> {
        let start = self.pos;
        match self.accessor_prop(Mods::default())? {
            Some(f) if f.recv.is_some() => {
                let mut funs = vec![f];
                funs.append(&mut self.ext_setters);
                Ok(Some(funs))
            }
            _ => {
                self.pos = start;
                Ok(None)
            }
        }
    }

    /// `set(v) = …` / `set(v) { … }` after an extension property's getter,
    /// lowered to the extension function `Recv.<set-name>(v)` that a write
    /// `recv.name = v` calls. The cursor is at the accessor (past any `;` or
    /// visibility modifier); `annot` is the property's declared type, which
    /// is the parameter's.
    fn ext_setter(
        &mut self,
        name: &str,
        recv: (String, Type, Option<String>),
        annot: &TypeArg,
        line: u32,
    ) -> Result<FunDecl, String> {
        while self.at(&Tok::Semi) {
            self.advance();
        }
        while matches!(self.peek(), Tok::Ident(w) if matches!(w.as_str(), "private" | "protected" | "internal" | "public"))
        {
            self.advance();
        }
        self.advance(); // `set`
        self.eat(&Tok::LParen)?;
        let value = self.ident()?;
        if self.at(&Tok::Colon) {
            self.advance();
            self.type_ref()?;
        }
        self.eat(&Tok::RParen)?;
        let at = self.line();
        let body = if self.at(&Tok::Assign) {
            self.advance();
            vec![Stmt::new(at, StmtKind::Expr(self.expr()?))]
        } else {
            self.block()?
        };
        Ok(FunDecl {
            reified: Vec::new(),
            name: format!("<set-{name}>"),
            recv: Some(recv),
            params: vec![Param {
                name: value,
                ty: annot.ty,
                class: annot.class.clone(),
                default: None,
                vararg: None,
                type_args: annot.args.clone(),
                type_param_of: None,
                written: None,
                fn_recv: None,
            }],
            ret: Type::Unit,
            ret_class: None,
            ret_type_param_of: None,
            ret_class_type_param_of: None,
            ret_type_args: Vec::new(),
            body,
            line,
            is_abstract: false,
            is_open: false,
            is_override: false,
            is_final: false,
            is_inline: false,
            ret_written: None,
        })
    }

    fn accessor_prop(&mut self, mods: Mods) -> Result<Option<FunDecl>, String> {
        // `val <T> List<T>.second: T get() = …` declares type variables of its
        // own, in scope for the receiver, the annotation and the getter only.
        let outer_tps = self.type_params.clone();
        let prop = self.accessor_prop_body(mods);
        self.type_params = outer_tps;
        prop
    }

    fn accessor_prop_body(&mut self, mods: Mods) -> Result<Option<FunDecl>, String> {
        let start = self.pos;
        let line = self.line();
        self.advance(); // `val` / `var`
        let (declared, _) = self.type_params_decl_reified();
        self.type_params.extend(declared);
        // `val Recv.name get() = …` is an EXTENSION property: a getter with the
        // receiver bound as `this`, which is exactly an extension function of
        // no parameters, and is lowered as one.
        let mut recv: Option<(String, Type, Option<String>)> = None;
        let parsed = (|| -> Result<Option<(String, TypeArg)>, String> {
            let mut name = self.ident()?;
            // `val List<Int>.total` — a generic receiver keeps its head name, as
            // an extension function's does.
            if self.at(&Tok::Lt) {
                let save = self.pos;
                self.skip_type_args();
                // `val List<Int>?.total` — a nullable receiver, likewise.
                if self.at(&Tok::Question) && matches!(self.peek_at(1), Tok::Dot) {
                    self.advance();
                }
                if self.at(&Tok::Dot) && matches!(self.peek_at(1), Tok::Ident(_)) {
                    self.advance();
                    recv = Some((name.clone(), Type::Obj, None));
                    name = self.ident()?;
                } else {
                    self.pos = save;
                }
            } else if self.at(&Tok::Question)
                && matches!(self.peek_at(1), Tok::Dot)
                && matches!(self.peek_at(2), Tok::Ident(_))
            {
                // `val String?.orEmptyLen` — a nullable receiver.
                self.advance();
                self.advance();
                let ty = Type::from_name(&name);
                recv = Some(if ty == Type::Unknown {
                    (name.clone(), Type::Obj, Some(name.clone()))
                } else {
                    (name.clone(), ty, None)
                });
                name = self.ident()?;
            } else if self.at(&Tok::Dot) && matches!(self.peek_at(1), Tok::Ident(_)) {
                self.advance();
                // `val String.Companion.x` — on the companion, as for a `fun`.
                if self.companion_qualifier() {
                    name = format!("{name}$Companion");
                }
                let ty = Type::from_name(&name);
                recv = Some(if ty == Type::Unknown {
                    (name.clone(), Type::Obj, Some(name.clone()))
                } else {
                    (name.clone(), ty, None)
                });
                name = self.ident()?;
            }
            // The annotation may be left off when the getter follows at once —
            // `val size get() = items.size` — and the type is the body's.
            if matches!(self.peek(), Tok::Ident(w) if w == "get")
                && matches!(self.peek_at(1), Tok::LParen)
            {
                self.last_type_param = None;
                return Ok(Some((name, TypeArg::unknown())));
            }
            if !self.at(&Tok::Colon) {
                return Ok(None);
            }
            self.advance();
            Ok(Some((name, self.type_ref()?)))
        })();
        // The type variable the annotation named, read while it is still fresh
        // (only the `Ok(Some(_))` path below ran `type_ref`, and the others
        // return without using this).
        let ret_class_type_param_of = self.last_type_param.take().and_then(|r| {
            self.class_type_params
                .iter()
                .position(|p| p.as_str() == r.as_str())
        });
        let is_get = matches!(self.peek(), Tok::Ident(w) if w == "get")
            && matches!(self.peek_at(1), Tok::LParen);
        let Ok(Some((name, annot))) = parsed else {
            self.pos = start;
            return Ok(None);
        };
        if !is_get {
            self.pos = start;
            return Ok(None);
        }
        self.advance(); // `get`
        self.eat(&Tok::LParen)?;
        self.eat(&Tok::RParen)?;
        let body = if self.at(&Tok::Assign) {
            self.advance();
            let e = self.expr()?;
            vec![Stmt::new(line, StmtKind::Return(Some(e)))]
        } else {
            self.block()?
        };
        // A getter followed by a setter is a settable property: it goes through
        // [`Parser::body_prop`] and [`Parser::prop_accessors`], which give it a
        // holder whether or not the accessors ever touch `field`. An EXTENSION
        // property has no backing field to hold, so its setter is one more
        // extension function — `<set-name>(value)` on the same receiver — and
        // the getter below is returned as before.
        if self.accessor_follows(true) {
            let Some(r) = recv.clone() else {
                self.pos = start;
                return Ok(None);
            };
            let setter = self.ext_setter(&name, r, &annot, line)?;
            self.ext_setters.push(setter);
        }
        Ok(Some(FunDecl {
            reified: Vec::new(),
            name,
            recv,
            params: Vec::new(),
            ret: annot.ty,
            ret_class: annot.class,
            // A computed property's getter takes no arguments, so an ARGUMENT
            // can never supply its type variable — but the receiver can, when
            // the variable is one of the enclosing class's.
            ret_type_param_of: None,
            ret_class_type_param_of,
            // `val b: Box<Int> get() = …` — the getter's result carries the
            // arguments its annotation wrote, like any other declared result.
            ret_type_args: annot.args,
            body,
            line,
            is_abstract: false,
            is_open: mods.open,
            is_override: mods.override_,
            is_final: mods.final_,
            is_inline: false,
            ret_written: None,
        }))
    }

    /// `val x: T` / `var x: T` with no initializer, no delegate and no accessor
    /// — a property DECLARATION with no storage. Answers `None` (leaving the
    /// position untouched) for every other property form, so the caller can fall
    /// through to [`Parser::body_prop`].
    ///
    /// The shape can only be recognized by what FOLLOWS the type, and a type is
    /// an arbitrary number of tokens, so the type is parsed and the position
    /// rewound when it turns out not to be one of these.
    fn abstract_prop(&mut self) -> Result<Option<CtorProp>, String> {
        let start = self.pos;
        let kind = match self.bump() {
            Tok::Var => PropKind::Var,
            _ => PropKind::Val,
        };
        // An untyped declaration cannot be abstract: with no initializer there
        // would be nothing to take the type from.
        let parsed = (|| -> Result<Option<(String, TypeArg)>, String> {
            let name = self.ident()?;
            if !self.at(&Tok::Colon) {
                return Ok(None);
            }
            self.advance();
            Ok(Some((name, self.type_ref()?)))
        })();
        // `=` (an initializer), `by` (a delegate) and `get`/`set` (an accessor)
        // each make the property something other than a bare declaration.
        let bare = matches!(parsed, Ok(Some(_)))
            && !self.at(&Tok::Assign)
            && !matches!(self.peek(), Tok::Ident(w) if w == "by" || w == "get" || w == "set");
        match parsed {
            Ok(Some((name, annot))) if bare => Ok(Some(CtorProp {
                name,
                ty: annot.ty,
                class: annot.class,
                kind,
                default: None,
                // An abstract or interface property declaration owns no
                // storage, so no construction site fixes a type argument
                // through it.
                type_param_of: None,
                // Its written arguments are concrete, though, and an
                // implementor's storage answers with the same static type.
                type_args: annot.args,
            })),
            _ => {
                self.pos = start;
                Ok(None)
            }
        }
    }

    /// `lateinit var name: T` as a class-body or top-level property. It starts
    /// out holding the unset marker ([`Expr::LateinitUnset`]), which every read
    /// checks.
    fn lateinit_prop(&mut self, private: bool) -> Result<BodyProp, String> {
        let line = self.line();
        let (name, annot) = self.lateinit_decl()?;
        Ok(BodyProp {
            name,
            ty: annot.ty,
            class: annot.class,
            init: Expr::LateinitUnset,
            mutable: true,
            lazy: false,
            delegate: false,
            type_args: annot.args,
            type_param_of: None,
            deferred: false,
            lateinit_getter: (!private).then_some(line),
            line,
        })
    }

    /// `lateinit var name: T` inside a function body: a local that starts out
    /// unset exactly as a property does, and raises on a read before its first
    /// write.
    fn lateinit_local(&mut self) -> Result<StmtKind, String> {
        let (name, annot) = self.lateinit_decl()?;
        Ok(StmtKind::Let {
            name,
            ty: Some(annot.ty),
            class: annot.class,
            fn_params: Vec::new(),
            fn_ret: None,
            fn_recv: None,
            type_args: annot.args,
            init: Expr::LateinitUnset,
            mutable: true,
            lazy: false,
            delegated: false,
            written: None,
            init_written: None,
        })
    }

    /// The `var name: T` after a `lateinit` modifier. Kotlin allows it only on
    /// a mutable, non-null, non-primitive declaration with no initializer.
    fn lateinit_decl(&mut self) -> Result<(String, TypeArg), String> {
        let line = self.line();
        if !matches!(self.bump(), Tok::Var) {
            return Err(format!(
                "'lateinit' modifier is allowed only on mutable properties (line {line})"
            ));
        }
        let name = self.ident()?;
        if !self.at(&Tok::Colon) {
            return Err(format!(
                "property {name}: a 'lateinit' property must declare its type (line {line})"
            ));
        }
        self.advance();
        let annot = self.type_ref()?;
        if matches!(self.toks[self.pos - 1].tok, Tok::Question) {
            return Err(format!(
                "property {name}: 'lateinit' modifier is not allowed on properties of nullable types (line {line})"
            ));
        }
        if matches!(
            annot.ty,
            Type::Int | Type::Long | Type::Double | Type::Float | Type::Boolean | Type::Char
        ) {
            return Err(format!(
                "property {name}: 'lateinit' modifier is not allowed on properties of primitive types (line {line})"
            ));
        }
        if self.at(&Tok::Assign) {
            return Err(format!(
                "property {name}: 'lateinit' modifier is not allowed on properties with initializer (line {line})"
            ));
        }
        Ok((name, annot))
    }

    /// The class a SAM conversion to `fun interface` `decl` builds: it holds
    /// the converted lambda and implements the one abstract member by calling
    /// it, so `P { it > 0 }.test(5)` and a lambda passed where a `P` is
    /// expected both reach the lambda through ordinary member dispatch, and
    /// `is P` holds.
    ///
    /// ```text
    /// class P$<sam>(val `<fn>`: (Any?) -> Any?) : P { override fun test(p0: Any?): Any? = this.`<fn>`(p0) }
    /// ```
    fn sam_class(&mut self, decl: &ClassDecl) -> Result<ClassDecl, String> {
        let abs: Vec<&FunDecl> = decl.methods.iter().filter(|m| m.is_abstract).collect();
        let [m] = abs.as_slice() else {
            return Err(format!(
                "fun interface {} must have exactly one abstract member, found {}",
                decl.name,
                abs.len()
            ));
        };
        let ps: Vec<String> = (0..m.params.len()).map(|i| format!("p{i}")).collect();
        let sam = format!("{}$<sam>", decl.name);
        let src = format!(
            "class `{sam}`(val `<fn>`: ({}) -> Any?) : `{}` {{ override fun `{}`({}): Any? = this.`<fn>`({}) }}",
            vec!["Any?"; ps.len()].join(", "),
            decl.name,
            m.name,
            ps.iter().map(|p| format!("{p}: Any?")).collect::<Vec<_>>().join(", "),
            ps.join(", ")
        );
        Parser::synthetic(&src)?.class_decl()
    }

    /// A parser over synthesized source, for the declarations a desugaring
    /// writes out as Kotlin rather than assembling node by node.
    fn synthetic(src: &str) -> Result<Parser, String> {
        Ok(Parser {
            reified_params: Vec::new(),
            type_params: Vec::new(),
            class_type_params: Vec::new(),
            last_fun_sig: None,
            toks: Lexer::new(src).tokenize()?,
            pos: 0,
            fn_param_types: Vec::new(),
            fn_ret_types: Vec::new(),
            last_type_param: None,
            last_fn_recv: None,
            no_trailing_lambda: false,
            pending_classes: Vec::new(),
            ext_setters: Vec::new(),
            anon_object: None,
            nested_names: Vec::new(),
            in_subjectless_cond: false,
            bodies: Vec::new(),
            lambdas: Vec::new(),
            infix_names: Default::default(),
        })
    }

    /// The `get()` / `set(v)` accessors that may follow a body property with a
    /// backing field — `var nick = "" get() = … set(value) { field = … }` —
    /// and the desugaring that gives them one.
    ///
    /// The property becomes a DELEGATED one, reusing the `getValue`/`setValue`
    /// lowering every read, write and compound assignment already goes
    /// through. The delegate is a synthesized class holding the backing field
    /// and nothing else; its two operators call back into the OWNER, where the
    /// accessor bodies are compiled as ordinary methods so that an unqualified
    /// name in them resolves against the owner's members, as Kotlin's does:
    ///
    /// ```text
    /// class Owner$<nick-field>(var field: Any?) {
    ///     operator fun getValue(r: Any?, p: Any?) = (r as Owner).`<get-nick>`(field)
    ///     operator fun setValue(r: Any?, p: Any?, v: Any?) { field = (r as Owner).`<set-nick>`(field, v) }
    /// }
    /// // in Owner:
    /// fun `<get-nick>`(field: T): T = <getter body>
    /// fun `<set-nick>`(`field$in`: T, value: T): T { var field = `field$in`; <setter body>; return field }
    /// ```
    ///
    /// `field` is a parameter of the getter and a local of the setter, which
    /// hands its final value back for the delegate to store. A setter body that
    /// leaves early with `return` therefore stores nothing useful; that form is
    /// rejected rather than lowered wrong.
    ///
    /// Visibility on an accessor (`private set`) changes nothing a running
    /// program observes, so a property whose accessors carry no body stays an
    /// ordinary stored one.
    fn prop_accessors(&mut self, p: &mut BodyProp, owner: &str) -> Result<Vec<FunDecl>, String> {
        let line = self.line();
        let mut getter: Option<Vec<Stmt>> = None;
        let mut setter: Option<(String, Vec<Stmt>)> = None;
        loop {
            let save = self.pos;
            // Kotlin's grammar allows a `;` before each accessor, which is what
            // separates `get() = …; set(v) { … }` written on one line.
            while self.at(&Tok::Semi) {
                self.advance();
            }
            while matches!(self.peek(), Tok::Ident(w) if matches!(w.as_str(), "private" | "protected" | "internal" | "public"))
            {
                self.advance();
            }
            let is_get = matches!(self.peek(), Tok::Ident(w) if w == "get");
            if !is_get && !matches!(self.peek(), Tok::Ident(w) if w == "set") {
                self.pos = save;
                break;
            }
            self.advance();
            if !self.at(&Tok::LParen) {
                continue; // `private set` — visibility only, no body.
            }
            self.advance();
            let param = if is_get { None } else { Some(self.ident()?) };
            if !is_get && self.at(&Tok::Colon) {
                self.advance();
                self.type_ref()?;
            }
            self.eat(&Tok::RParen)?;
            if is_get && self.at(&Tok::Colon) {
                self.advance();
                self.type_ref()?;
            }
            let at = self.line();
            let body = if self.at(&Tok::Assign) {
                self.advance();
                let e = self.expr()?;
                vec![Stmt::new(
                    at,
                    if is_get {
                        StmtKind::Return(Some(e))
                    } else {
                        StmtKind::Expr(e)
                    },
                )]
            } else {
                self.block()?
            };
            match param {
                None => getter = Some(body),
                Some(v) => {
                    if body.iter().any(|s| matches!(s.kind, StmtKind::Return(_))) {
                        return Err(format!(
                            "property {}: a `return` inside a custom setter is not supported (line {at})",
                            p.name
                        ));
                    }
                    setter = Some((v, body));
                }
            }
        }
        if getter.is_none() && setter.is_none() {
            return Ok(Vec::new());
        }
        if p.lazy || p.delegate {
            return Err(format!(
                "property {}: a delegated property cannot declare accessors (line {line})",
                p.name
            ));
        }
        let stmts = |src: &str| -> Result<Vec<Stmt>, String> {
            let mut sub = Parser::synthetic(src)?;
            let mut out = Vec::new();
            while !sub.at(&Tok::Eof) {
                out.push(sub.stmt()?);
                while sub.at(&Tok::Semi) {
                    sub.advance();
                }
            }
            Ok(out)
        };
        let typed = |name: &str| Param {
            name: name.to_string(),
            ty: p.ty,
            class: p.class.clone(),
            default: None,
            vararg: None,
            type_args: p.type_args.clone(),
            type_param_of: None,
            written: None,
            fn_recv: None,
        };
        let method = |name: String, params: Vec<Param>, body: Vec<Stmt>| FunDecl {
            name,
            reified: Vec::new(),
            recv: None,
            params,
            ret: p.ty,
            ret_class: p.class.clone(),
            ret_type_param_of: None,
            ret_class_type_param_of: p.type_param_of,
            ret_type_args: p.type_args.clone(),
            body,
            line,
            is_abstract: false,
            is_open: false,
            is_override: false,
            is_final: false,
            is_inline: false,
            ret_written: None,
        };
        let (get_name, set_name) = (format!("<get-{}>", p.name), format!("<set-{}>", p.name));
        let get_body = match getter {
            Some(b) => b,
            None => stmts("return field")?,
        };
        let (value, set_body) = setter.unwrap_or_else(|| ("value".to_string(), Vec::new()));
        let mut full_set = stmts("var field = `field$in`")?;
        if set_body.is_empty() {
            full_set.extend(stmts(&format!("field = `{value}`"))?);
        } else {
            full_set.extend(set_body);
        }
        full_set.extend(stmts("return field")?);
        let holder = format!("{owner}$<{}-field>", p.name);
        let src = format!(
            "class `{holder}`(var field: Any?) {{\n\
             operator fun getValue(thisRef: Any?, property: Any?): Any? = (thisRef as `{owner}`).`{get_name}`(field)\n\
             operator fun setValue(thisRef: Any?, property: Any?, value: Any?) {{ field = (thisRef as `{owner}`).`{set_name}`(field, value) }}\n\
             }}"
        );
        let decl = Parser::synthetic(&src)?.class_decl()?;
        self.pending_classes.push(decl);
        let init = std::mem::replace(&mut p.init, Expr::Null);
        p.init = Expr::Call {
            name: holder,
            args: vec![init],
            line,
        };
        p.delegate = true;
        Ok(vec![
            method(get_name, vec![typed("field")], get_body),
            method(set_name, vec![typed("field$in"), typed(&value)], full_set),
        ])
    }

    /// Whether a property accessor (`get` / `set`, optionally behind a
    /// visibility modifier) starts at the cursor, past any `;` separators.
    /// `setter_only` asks for a `set` alone. The cursor does not move.
    fn accessor_follows(&self, setter_only: bool) -> bool {
        let mut i = 0;
        while matches!(self.peek_at(i), Tok::Semi) {
            i += 1;
        }
        while matches!(self.peek_at(i), Tok::Ident(w)
            if matches!(w.as_str(), "private" | "protected" | "internal" | "public"))
        {
            i += 1;
        }
        let named = |w: &str| w == "set" || (!setter_only && w == "get");
        matches!(self.peek_at(i), Tok::Ident(w) if named(w))
            && matches!(self.peek_at(i + 1), Tok::LParen)
    }

    fn body_prop(&mut self) -> Result<BodyProp, String> {
        let decl_line = self.line();
        let mutable = matches!(self.bump(), Tok::Var);
        let name = self.ident()?;
        let TypeArg {
            ty,
            class,
            args: type_args,
        } = if self.at(&Tok::Colon) {
            self.advance();
            self.type_ref()?
        } else {
            self.last_type_param = None;
            TypeArg::unknown()
        };
        // The class type variable the annotation named — `class Box<T>(v: T) {
        // val w: T = v }` records `Some(0)` for `w`. A body property is not a
        // constructor parameter, so it fixes nothing; it READS the argument the
        // construction site already fixed, off the receiver.
        //
        // Empty at the top level and in an `object`, where no class type
        // parameters are in scope.
        let type_param_of = self.last_type_param.take().and_then(|r| {
            self.class_type_params
                .iter()
                .position(|p| p.as_str() == r.as_str())
        });
        // `by lazy { … }`. `by` is a soft keyword, so it only means delegation
        // in this position.
        if matches!(self.peek(), Tok::Ident(w) if w == "by") {
            self.advance();
            // `by lazy { … }` has its own lowering (a cell forced on first
            // read); every other delegate goes through the general
            // `getValue`/`setValue` operator protocol.
            if matches!(self.peek(), Tok::Ident(w) if w == "lazy")
                && matches!(self.peek_at(1), Tok::LBrace)
            {
                self.advance();
                if mutable {
                    return Err(format!("property {name}: `by lazy` requires `val`"));
                }
                let init = self.lambda(Some("lazy".to_string()))?;
                return Ok(BodyProp {
                    name,
                    ty,
                    class,
                    init,
                    mutable,
                    lazy: true,
                    delegate: false,
                    type_args,
                    type_param_of,
                    deferred: false,
                    lateinit_getter: None,
                    line: decl_line,
                });
            }
            let init = self.expr()?;
            return Ok(BodyProp {
                name,
                ty,
                class,
                init,
                mutable,
                lazy: false,
                delegate: true,
                type_args,
                type_param_of,
                deferred: false,
                lateinit_getter: None,
                line: decl_line,
            });
        }
        // `var f: Double get() = … set(v) { … }` with no initializer: accessors
        // that compute from other state leave no backing field to initialize.
        // The holder `prop_accessors` builds still needs a value, and nothing
        // reads it unless an accessor names `field`.
        let init = if !self.at(&Tok::Assign) && self.accessor_follows(false) {
            Expr::Null
        } else {
            self.eat(&Tok::Assign)?;
            self.expr()?
        };
        Ok(BodyProp {
            name,
            ty,
            class,
            init,
            mutable,
            lazy: false,
            delegate: false,
            type_args,
            type_param_of,
            deferred: false,
            lateinit_getter: None,
            line: decl_line,
        })
    }

    /// Consume a `<…>` type-PARAMETER list if one is present, returning the
    /// declared names. `<reified T>`/`<in T>`/`<T : Comparable<T>>` all reduce to
    /// their bare names here; the bound and the variance carry no meaning for a
    /// coarse type system.
    fn type_params_decl(&mut self) -> Vec<String> {
        self.type_params_decl_reified().0
    }

    /// [`Parser::type_params_decl`], also answering which of the names carried
    /// the `reified` modifier — the ones a body may test against at run time.
    fn type_params_decl_reified(&mut self) -> (Vec<String>, Vec<String>) {
        let start = self.pos;
        if !self.at(&Tok::Lt) {
            return (Vec::new(), Vec::new());
        }
        self.skip_type_args();
        let mut names = Vec::new();
        let mut reified = Vec::new();
        let mut depth = 0i32;
        let mut want = true;
        let mut saw_reified = false;
        for t in &self.toks[start..self.pos] {
            match &t.tok {
                Tok::Lt => {
                    depth += 1;
                    want = depth == 1;
                }
                Tok::Gt => depth -= 1,
                Tok::Comma if depth == 1 => {
                    want = true;
                    saw_reified = false;
                }
                // `in` lexes as the keyword, and is a modifier here.
                Tok::In if want && depth == 1 => {}
                // A modifier or a bound is not the parameter's own name.
                Tok::Ident(w) if want && depth == 1 => {
                    if w == "reified" {
                        saw_reified = true;
                    } else if !matches!(w.as_str(), "in" | "out") {
                        if saw_reified {
                            reified.push(w.clone());
                        }
                        names.push(w.clone());
                        want = false;
                    }
                }
                _ => want = false,
            }
        }
        (names, reified)
    }

    /// Consume a `<…>` type-argument list if one is present, discarding it.
    /// Coarse typing keeps only the head name of a generic supertype.
    /// Consume any run of `@Annotation` / `@Annotation(args)` prefixes.
    ///
    /// Every one of them is a directive to the JVM back end — how to represent
    /// a `value class`, where to put a static, which warning to suppress — and
    /// none of them changes what the annotated declaration computes.
    fn skip_annotations(&mut self) {
        while self.at(&Tok::At) {
            self.advance();
            if matches!(self.peek(), Tok::Ident(_)) {
                self.advance();
            }
            // A use-site target (`@file:JvmName("…")`) writes the target, a
            // colon, then the annotation itself.
            if self.at(&Tok::Colon) {
                self.advance();
                if matches!(self.peek(), Tok::Ident(_)) {
                    self.advance();
                }
            }
            if self.at(&Tok::LParen) {
                let mut depth = 0i32;
                loop {
                    match self.bump() {
                        Tok::LParen => depth += 1,
                        Tok::RParen => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        Tok::Eof => break,
                        _ => {}
                    }
                }
            }
        }
    }

    fn skip_type_args(&mut self) {
        if !self.at(&Tok::Lt) {
            return;
        }
        let mut depth = 0;
        loop {
            match self.bump() {
                Tok::Lt => depth += 1,
                Tok::Gt => {
                    depth -= 1;
                    if depth == 0 {
                        return;
                    }
                }
                Tok::Eof => return,
                _ => {}
            }
        }
    }

    /// A type reference — `Int`, `String`, `Array<String>`, `Int?`, … A trailing
    /// `?` (nullable) is accepted and discarded — nullability is tracked at the
    /// value/flow level, not in the coarse static type.
    /// The type annotation starting at token `at`, as WRITTEN (see
    /// [`TypeExpr`]), and the index just past it — read without moving the
    /// cursor, so it can run beside [`Parser::type_ref`] without disturbing
    /// that rule's side channels. `None` for anything the grammar below does
    /// not model; an annotation (`@UnsafeVariance T`) is one of those, which is
    /// exactly what makes the variance check skip it.
    fn written_type_at(&self, at: usize) -> Option<(TypeExpr, usize)> {
        let tok = |i: usize| self.toks.get(i).map(|s| &s.tok).unwrap_or(&Tok::Eof);
        // `(A, B) -> R`, or a parenthesized type `(T)` / `((A) -> R)?`.
        let func = |i: usize, recv: Option<TypeExpr>| -> Option<(TypeExpr, usize)> {
            let mut i = i + 1; // `(`
            let mut params = Vec::new();
            while !matches!(tok(i), Tok::RParen) {
                // A named parameter `(x: Int) -> Unit` names it and moves on.
                if matches!(tok(i), Tok::Ident(_)) && matches!(tok(i + 1), Tok::Colon) {
                    i += 2;
                }
                let (t, next) = self.written_type_at(i)?;
                params.push(t);
                i = next;
                match tok(i) {
                    Tok::Comma => i += 1,
                    Tok::RParen => {}
                    _ => return None,
                }
            }
            i += 1; // `)`
            if !matches!(tok(i), Tok::Arrow) {
                // Grouping parentheses: exactly one type inside.
                if recv.is_some() || params.len() != 1 {
                    return None;
                }
                let mut t = params.pop()?;
                if matches!(tok(i), Tok::Question) {
                    i += 1;
                    match &mut t {
                        TypeExpr::Named { nullable, .. } | TypeExpr::Func { nullable, .. } => {
                            *nullable = true
                        }
                    }
                }
                return Some((t, i));
            }
            let (ret, i) = self.written_type_at(i + 1)?;
            Some((
                TypeExpr::Func {
                    recv: recv.map(Box::new),
                    params,
                    ret: Box::new(ret),
                    nullable: false,
                },
                i,
            ))
        };
        if matches!(tok(at), Tok::LParen) {
            return func(at, None);
        }
        let Tok::Ident(first) = tok(at) else {
            return None;
        };
        if matches!(first.as_str(), "suspend" | "dynamic") {
            return None;
        }
        let mut name = first.clone();
        let mut i = at + 1;
        while matches!(tok(i), Tok::Dot) && matches!(tok(i + 1), Tok::Ident(_)) {
            if let Tok::Ident(n) = tok(i + 1) {
                name.push('.');
                name.push_str(n);
            }
            i += 2;
        }
        let mut args = Vec::new();
        if matches!(tok(i), Tok::Lt) {
            i += 1;
            loop {
                if matches!(tok(i), Tok::Star) {
                    args.push(TypeProj::Star);
                    i += 1;
                } else {
                    let v = match tok(i) {
                        Tok::Ident(w) if w == "out" => Variance::Out,
                        Tok::Ident(w) if w == "in" => Variance::In,
                        Tok::In => Variance::In,
                        _ => Variance::Invariant,
                    };
                    if v != Variance::Invariant {
                        i += 1;
                    }
                    let (t, next) = self.written_type_at(i)?;
                    args.push(TypeProj::Arg(v, t));
                    i = next;
                }
                match tok(i) {
                    Tok::Comma => i += 1,
                    Tok::Gt => {
                        i += 1;
                        break;
                    }
                    _ => return None,
                }
            }
        }
        let nullable = matches!(tok(i), Tok::Question);
        if nullable {
            i += 1;
        }
        let named = TypeExpr::Named {
            name,
            args,
            nullable,
        };
        // `Recv.(A) -> R` — a function type with a receiver.
        if matches!(tok(i), Tok::Dot) && matches!(tok(i + 1), Tok::LParen) {
            return func(i + 1, Some(named));
        }
        Some((named, i))
    }

    /// When the expression just parsed from token `at` is EXACTLY a call with
    /// explicit type arguments — `Box<String>("s")`, `mutableListOf<Int>()` —
    /// that callee and its arguments as a written type. Anything after the
    /// closing `)` (a member call, a trailing lambda, an operator) makes the
    /// expression's type something else, and answers `None`.
    fn explicit_construction(&self, at: usize) -> Option<TypeExpr> {
        let (t, end) = self.written_type_at(at)?;
        match &t {
            TypeExpr::Named { args, nullable, .. } if !args.is_empty() && !nullable => {}
            _ => return None,
        }
        if !matches!(self.toks.get(end).map(|s| &s.tok), Some(Tok::LParen)) {
            return None;
        }
        let mut depth = 0i32;
        let mut i = end;
        loop {
            match &self.toks.get(i)?.tok {
                Tok::LParen => depth += 1,
                Tok::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Tok::Eof => return None,
                _ => {}
            }
            i += 1;
        }
        (self.pos == i + 1).then_some(t)
    }

    /// A class's type-parameter list `<out T : Number, in U>` between token
    /// indices `from` and `to`: each parameter's declared variance, and the
    /// list as `kotlinc` renders it in a class header (`None` where a
    /// parameter carries something this rendering does not model).
    fn type_param_header(&self, from: usize, to: usize) -> (Vec<Variance>, Option<String>) {
        let mut vs = Vec::new();
        let mut parts = Vec::new();
        let mut ok = true;
        let mut i = from + 1;
        while i < to {
            let mut v = Variance::Invariant;
            match &self.toks[i].tok {
                Tok::Ident(w) if w == "out" => {
                    v = Variance::Out;
                    i += 1;
                }
                Tok::Ident(w) if w == "in" => {
                    v = Variance::In;
                    i += 1;
                }
                Tok::In => {
                    v = Variance::In;
                    i += 1;
                }
                _ => {}
            }
            let Tok::Ident(n) = &self.toks[i].tok else {
                ok = false;
                break;
            };
            let mut part = match v {
                Variance::Invariant => n.clone(),
                _ => format!("{} {n}", v.word()),
            };
            i += 1;
            if matches!(self.toks[i].tok, Tok::Colon) {
                match self.written_type_at(i + 1) {
                    Some((b, next)) => {
                        part.push_str(" : ");
                        part.push_str(&b.render());
                        i = next;
                    }
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            vs.push(v);
            parts.push(part);
            match &self.toks[i].tok {
                Tok::Comma => i += 1,
                Tok::Gt => break,
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        (vs, ok.then(|| parts.join(", ")))
    }

    fn type_name(&mut self) -> Result<Type, String> {
        Ok(self.type_ref()?.ty)
    }

    /// The `<…>` argument list of a generic type, PARSED rather than skipped —
    /// `Box<Int>` answers `[Int]`, `Box<Box<Int>>` answers `[Box<[Int]>]`.
    ///
    /// Every position that cannot be read as a plain type answers
    /// [`TypeArg::unknown`], which narrows nothing: a star projection (`List<*>`),
    /// and a whole list that fails to parse at all. The failing list is rewound
    /// and skipped by the old token-depth scan, so no annotation that parsed
    /// before this existed can now be rejected — Kotlin's type grammar has
    /// corners (`T & Any`, annotated types) this frontend has never read.
    ///
    /// A function type NESTED in an argument (`List<(Int) -> Int>`) does not
    /// publish its signature on the `fn_param_types` / `fn_ret_types` side
    /// channels: those describe the annotation's OWN shape, and the enclosing
    /// `val f: List<(Int) -> Int>` binds a list, not a callable. The channels are
    /// truncated back to where the list started, which is exactly where skipping
    /// used to leave them.
    fn type_args_list(&mut self) -> Vec<TypeArg> {
        if !self.at(&Tok::Lt) {
            return Vec::new();
        }
        let start = self.pos;
        let params_at = self.fn_param_types.len();
        let rets_at = self.fn_ret_types.len();
        let parsed = (|| -> Result<Vec<TypeArg>, String> {
            self.advance(); // `<`
            let mut out = Vec::new();
            loop {
                // `in`/`out` variance is a use-site modifier on the argument,
                // not part of the type it names.
                while matches!(self.peek(), Tok::Ident(w) if w == "in" || w == "out")
                    || self.at(&Tok::In)
                {
                    self.advance();
                }
                if self.at(&Tok::Star) {
                    self.advance(); // `List<*>` — a star projection names no type
                    out.push(TypeArg::unknown());
                } else {
                    out.push(self.type_ref()?);
                }
                match self.peek() {
                    Tok::Comma => {
                        self.advance();
                    }
                    Tok::Gt => {
                        self.advance();
                        return Ok(out);
                    }
                    other => return Err(format!("unexpected {other:?} in type arguments")),
                }
            }
        })();
        self.fn_param_types.truncate(params_at);
        self.fn_ret_types.truncate(rets_at);
        match parsed {
            Ok(args) => args,
            Err(_) => {
                self.pos = start;
                self.skip_type_args();
                Vec::new()
            }
        }
    }

    /// Like [`Parser::type_name`], but answers the full [`TypeArg`]: the coarse
    /// type, the raw type name when it is not a builtin primitive (a heap-object
    /// type whose class / container name the compiler needs for method dispatch
    /// — `Person`, `List`, `Map`, …), and the type ARGUMENTS the annotation
    /// wrote.
    fn type_ref(&mut self) -> Result<TypeArg, String> {
        // A type annotation (`@UnsafeVariance T`) qualifies the type for the
        // checker and changes nothing it denotes. The written form keeps no
        // record of it, which is what turns the variance check off for it.
        self.skip_annotations();
        // A function type `(T1, …) -> R` (chainable: `(Int) -> (Int) -> Int`).
        // The coarse type can't carry a signature, so the parameter/return types
        // are consumed and discarded; the annotation only needs to mark the
        // binding as a callable value (its lowering is closure-invoke by slot).
        // A parenthesized type `(T)` — which is what the return type of
        // `() -> (() -> Int)` is. Only a `(…)` followed by `->` is a parameter
        // list; without the arrow the parens are grouping, so the inner type is
        // parsed on its own. Distinguished by looking past the matching `)`
        // rather than by backtracking, because the parameter-list scan below
        // has the `fn_param_types` side channel it cannot cleanly undo.
        if self.at(&Tok::LParen) && !matches!(self.tok_after_parens(), Tok::Arrow) {
            self.advance();
            let inner = self.type_ref()?;
            self.eat(&Tok::RParen)?;
            if self.at(&Tok::Question) {
                self.advance(); // nullable parenthesized type `((Int) -> Int)?`
            }
            return Ok(inner);
        }
        if self.at(&Tok::LParen) {
            self.advance();
            // Record the parameter types as the list goes by. A parameter is
            // typed only when it is ONE plain identifier (`Int`, `String`); a
            // generic, nullable, or nested function type widens to `Unknown`,
            // which is the same answer the coarse type would have given.
            let mut depth = 1i32;
            let mut params: Vec<Type> = Vec::new();
            let mut words: Vec<String> = Vec::new();
            let mut plain = true;
            let mut any = false;
            loop {
                let tok = self.peek().clone();
                match tok {
                    Tok::RParen if depth == 1 => {
                        if any || !words.is_empty() {
                            params.push(fn_param_ty(&words, plain));
                        }
                        self.advance();
                        break;
                    }
                    Tok::Comma if depth == 1 => {
                        params.push(fn_param_ty(&words, plain));
                        words.clear();
                        plain = true;
                        any = true;
                        self.advance();
                    }
                    Tok::Eof => return Err("unterminated function type".into()),
                    _ => {
                        match &tok {
                            Tok::LParen | Tok::Lt => {
                                depth += 1;
                                plain = false;
                            }
                            Tok::RParen | Tok::Gt => depth -= 1,
                            Tok::Ident(n) if depth == 1 => words.push(n.clone()),
                            _ if depth == 1 => plain = false,
                            _ => {}
                        }
                        self.advance();
                    }
                }
            }
            self.fn_param_types.extend(params);
            self.eat(&Tok::Arrow)?;
            // The return type (which may itself be a function type). Published
            // on the side channel AFTER the recursive call, so a nested arrow
            // leaves the outermost result last — see `fn_ret_types`.
            let ret = self.type_ref()?;
            self.fn_ret_types.push(ret.ty);
            if self.at(&Tok::Question) {
                self.advance(); // nullable function type `((Int) -> Int)?`
            }
            // The annotation is a function type, NOT the type variable its
            // result may have mentioned — clear what the recursive call left.
            self.last_type_param = None;
            return Ok(TypeArg::plain(Type::Unknown, Some("Function".to_string())));
        }
        let name = self.qualified_ident()?;
        let args = self.type_args_list();
        self.last_fn_recv = None;
        let nullable = if self.at(&Tok::Question) {
            self.advance(); // nullable marker `T?`
            true
        } else {
            false
        };
        // `Recv.(A, B) -> R` — a function type with a receiver. The receiver
        // is read here, where its name has been parsed, and the rest is the
        // ordinary function type that follows the dot.
        if self.at(&Tok::Dot) && matches!(self.peek_at(1), Tok::LParen) {
            self.advance();
            let known = Type::from_name(&name);
            let before = self.fn_param_types.len();
            let func = self.type_ref()?;
            self.last_fn_recv = Some(FnRecv {
                ty: if known == Type::Unknown {
                    Type::Obj
                } else {
                    known
                },
                class: (known == Type::Unknown && !self.type_params.contains(&name))
                    .then_some(name),
                extra: self.fn_param_types.len() - before,
            });
            return Ok(func);
        }
        let ty = Type::from_name(&name);
        // `String?` is tracked apart from `String` so a null one still displays
        // as `null`; every other nullable annotation already displays through the
        // Kotlin stringifier, so the coarse type carries no other nullability.
        let ty = if nullable && ty == Type::String {
            Type::NullableString
        } else {
            ty
        };
        // A TYPE VARIABLE names no class at all. `Obj` would be a claim the
        // value is a heap object, which sends `+` down the operator-convention
        // dispatch (a `List`/`Map`/user-class `plus`) and fails at run time on
        // the `Int` or `String` a type argument actually supplied — so
        // `fun <T> id(x: T): T = x; id(1) + id(2)` reported `plus` unresolved
        // where the reference toolchain answers `3`. `Unknown` is the honest
        // width: it selects the value-directed ops and the runtime-tagged
        // display, and it is excluded from the 32-bit narrowing (see
        // `is_int_width`) precisely because the concrete type is not known.
        if self.type_params.contains(&name) {
            self.last_type_param = Some(name);
            return Ok(TypeArg::unknown());
        }
        self.last_type_param = None;
        // A non-primitive annotation names a heap object (a user class or a
        // container like `List`/`Map`); keep its name for dispatch.
        if ty == Type::Unknown {
            Ok(TypeArg {
                ty: Type::Obj,
                class: Some(name),
                args,
            })
        } else {
            // A primitive carries no type arguments of its own; anything written
            // inside `<…>` after one is not a type this frontend can name.
            Ok(TypeArg::plain(ty, None))
        }
    }

    fn block(&mut self) -> Result<Vec<Stmt>, String> {
        self.eat(&Tok::LBrace)?;
        let mut stmts = Vec::new();
        while !self.at(&Tok::RBrace) && !self.at(&Tok::Eof) {
            if self.at(&Tok::Semi) {
                self.advance();
                continue;
            }
            stmts.push(self.stmt()?);
        }
        self.eat(&Tok::RBrace)?;
        Ok(stmts)
    }

    // ── Statements ─────────────────────────────────────────────────

    fn stmt(&mut self) -> Result<Stmt, String> {
        let line = self.line();
        // A loop label: `outer@ for (…)` / `outer@ while (…)`.
        //
        // A label followed by `{` is NOT one: it is a labelled lambda literal
        // (`lit@ { … }`), an expression, so it falls through to the expression
        // arm below rather than being rejected here for not being a loop.
        if matches!(self.peek(), Tok::Ident(_))
            && matches!(self.peek_at(1), Tok::At)
            && !matches!(self.peek_at(2), Tok::LBrace)
        {
            let label = self.ident()?;
            self.eat(&Tok::At)?;
            let kind = match self.peek() {
                Tok::While => self.while_stmt(Some(label))?,
                Tok::Do => self.do_while_stmt(Some(label))?,
                Tok::For => self.for_stmt(Some(label))?,
                other => {
                    return Err(format!(
                        "a label must precede a loop (`for`/`while`/`do`), found {other:?}"
                    ))
                }
            };
            return Ok(Stmt::new(line, kind));
        }
        let kind = match self.peek() {
            Tok::Val | Tok::Var => self.let_decl()?,
            Tok::Ident(w) if w == "lateinit" && matches!(self.peek_at(1), Tok::Val | Tok::Var) => {
                self.advance();
                self.lateinit_local()?
            }
            // A local `fun`, declared inside another function's body.
            Tok::Fun => StmtKind::LocalFun(self.fun_decl()?),
            // A LOCAL class, declared inside a function body. Kotlin scopes it
            // to that body; here it is hoisted to the top level and queued for
            // the same drain an `enum` entry's subclass uses. The declaration
            // itself produces no code, so the statement is an empty one.
            //
            // Hoisting would lose CAPTURE — Kotlin's local class closes over
            // the enclosing function's locals — so a local CLASS takes a number
            // from the object-expression sequence BEFORE its body is parsed
            // (a class nested in it then numbers after it), and the compiler's
            // `capture_object_locals` threads what it closes over through
            // hidden constructor properties, as it does for an object
            // expression.
            // `object : T { … }` / `object { … }` with no name is an object
            // EXPRESSION in statement position (a lambda's result, typically),
            // so it falls through to the expression statement below.
            // `open class` / `abstract class` / `sealed class` as a LOCAL
            // declaration: the modifiers are consumed here and handed to the
            // declaration, so the class keeps the openness its subclasses need.
            Tok::Ident(w) if is_modifier_word(w) && self.modified_local_class() => {
                let mods = self.modifiers();
                let is_class = matches!(self.peek(), Tok::Class)
                    || (self.at(&Tok::Data) && matches!(self.peek_at(1), Tok::Class));
                let seq = is_class.then(next_hoist_seq);
                let mut decl = self.class_decl_mods(mods, None, None)?;
                decl.local_seq = seq;
                self.pending_classes.push(decl);
                StmtKind::Empty
            }
            Tok::Class | Tok::Object
                if !(matches!(self.peek(), Tok::Object)
                    && matches!(self.peek_at(1), Tok::Colon | Tok::LBrace)) =>
            {
                let seq = matches!(self.peek(), Tok::Class).then(next_hoist_seq);
                let mut decl = self.class_decl()?;
                decl.local_seq = seq;
                self.pending_classes.push(decl);
                StmtKind::Empty
            }
            Tok::Data if matches!(self.peek_at(1), Tok::Class | Tok::Object) => {
                let seq = matches!(self.peek_at(1), Tok::Class).then(next_hoist_seq);
                let mut decl = self.class_decl()?;
                decl.local_seq = seq;
                self.pending_classes.push(decl);
                StmtKind::Empty
            }
            Tok::Ident(w)
                if (w == "enum" || w == "value") && matches!(self.peek_at(1), Tok::Class) =>
            {
                let decl = self.class_decl()?;
                self.pending_classes.push(decl);
                StmtKind::Empty
            }
            Tok::Ident(w) if w == "interface" => {
                let decl = self.class_decl()?;
                self.pending_classes.push(decl);
                StmtKind::Empty
            }
            Tok::Return => self.return_kind(line)?,
            Tok::While => self.while_stmt(None)?,
            Tok::Do => self.do_while_stmt(None)?,
            Tok::For => self.for_stmt(None)?,
            Tok::If => StmtKind::If(self.if_expr()?),
            Tok::When => StmtKind::When(self.when_expr()?),
            Tok::Break => {
                self.advance();
                StmtKind::Break(self.opt_label()?)
            }
            Tok::Continue => {
                self.advance();
                StmtKind::Continue(self.opt_label()?)
            }
            _ => self.assign_or_expr()?,
        };
        Ok(Stmt::new(line, kind))
    }

    /// `return` / `return@label` / `return value`, positioned at the keyword.
    /// Used for the statement form and for the expression form (`x ?: return`).
    fn return_kind(&mut self, line: u32) -> Result<StmtKind, String> {
        self.advance();
        // `return@label` — a return from the lambda (or `fun`) carrying
        // that label. Every lambda body here compiles to its own VM
        // frame, so leaving the INNERMOST lambda is a frame return and
        // the label needs no lowering. Leaving an ENCLOSING lambda is
        // not: it raises that lambda's catch tag, unwinding every frame
        // in between (see [`LABELED_RETURN`]). A BARE `return` in a
        // lambda is Kotlin's non-local return, handled below.
        let labelled = self.at(&Tok::At);
        let outer_tag = if labelled {
            self.advance();
            let label = self.ident()?;
            self.outer_lambda_return(&label)
        } else {
            None
        };
        // A `return` with no expression (Unit) — the next token starts a
        // new statement, closes the block, or sits on a later line (the lexer
        // drops newlines, and Kotlin does not read an operand across one).
        let value = if !self.glued_to_prev()
            || matches!(
                self.peek(),
                Tok::RBrace | Tok::Semi | Tok::Eof | Tok::RParen | Tok::Comma | Tok::RBracket
            ) {
            None
        } else {
            Some(self.expr()?)
        };
        Ok(if let Some(tag) = outer_tag {
            let mut args = vec![Expr::Str(vec![StrExpr::Text(tag)])];
            args.extend(value);
            StmtKind::Expr(Expr::Call {
                name: LABELED_RETURN.to_string(),
                args,
                line,
            })
        } else if !labelled && self.bodies.last() == Some(&BodyKind::Lambda) {
            // A bare `return` inside a lambda is NON-LOCAL: it leaves
            // the nearest enclosing `fun`. One leaving an anonymous
            // function through a lambda is refused rather than sent to
            // the wrong frame.
            match self.bodies.iter().rev().find(|k| **k != BodyKind::Lambda) {
                Some(BodyKind::Fun) => StmtKind::Expr(Expr::Call {
                    name: NONLOCAL_RETURN.to_string(),
                    args: value.into_iter().collect(),
                    line,
                }),
                Some(BodyKind::AnonFun) => {
                    return Err(format!(
                        "a non-local `return` out of an anonymous function is not \
                         supported (line {line})"
                    ))
                }
                _ => StmtKind::Return(value),
            }
        } else {
            StmtKind::Return(value)
        })
    }

    /// `return …`, `break` or `continue` in EXPRESSION position — the right of
    /// `?:` and the like. Kotlin types each `Nothing`.
    fn jump_expr(&mut self) -> Result<Expr, String> {
        let line = self.line();
        let kind = match self.peek() {
            Tok::Return => self.return_kind(line)?,
            Tok::Break => {
                self.advance();
                StmtKind::Break(self.opt_label()?)
            }
            _ => {
                self.advance();
                StmtKind::Continue(self.opt_label()?)
            }
        };
        Ok(Expr::Jump(Box::new(Stmt::new(line, kind))))
    }

    /// An optional `@label` after `break`/`continue`.
    fn opt_label(&mut self) -> Result<Option<String>, String> {
        if self.at(&Tok::At) {
            self.advance();
            Ok(Some(self.ident()?))
        } else {
            Ok(None)
        }
    }

    fn let_decl(&mut self) -> Result<StmtKind, String> {
        let mutable = matches!(self.bump(), Tok::Var);
        // Destructuring: `val (a, b, …) = expr`.
        if self.at(&Tok::LParen) {
            self.advance();
            let mut names = Vec::new();
            while !self.at(&Tok::RParen) {
                names.push(self.ident()?);
                if self.at(&Tok::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.eat(&Tok::RParen)?;
            self.eat(&Tok::Assign)?;
            let init = self.expr()?;
            return Ok(StmtKind::Destructure { names, init });
        }
        let name = self.ident()?;
        let written = self
            .at(&Tok::Colon)
            .then(|| self.written_type_at(self.pos + 1).map(|(t, _)| t))
            .flatten();
        let mut nullable = false;
        let (ty, class, type_args, fn_params, fn_ret, fn_recv) = if self.at(&Tok::Colon) {
            self.advance();
            let before = self.fn_param_types.len();
            let ret_before = self.fn_ret_types.len();
            self.last_fn_recv = None;
            let t = self.type_ref()?;
            nullable = matches!(self.toks[self.pos - 1].tok, Tok::Question);
            (
                Some(t.ty),
                t.class,
                t.args,
                self.fn_param_types.split_off(before),
                self.fn_ret_types.split_off(ret_before).pop(),
                self.last_fn_recv.take(),
            )
        } else {
            (None, None, Vec::new(), Vec::new(), None, None)
        };
        // `val x by lazy { … }` on a LOCAL, the same soft-keyword position a
        // class property uses. Only `lazy` is accepted here: the general
        // `getValue`/`setValue` delegate protocol needs a property to hand the
        // delegate, and a local has none.
        if matches!(self.peek(), Tok::Ident(w) if w == "by") {
            self.advance();
            // The general delegate protocol: anything but `lazy` after `by` is
            // an expression producing a delegate, whose `getValue`/`setValue`
            // every read and write of the binding goes through. `lazy` keeps
            // its own lowering — an unforced cell — because its thunk runs at
            // the first read and a `getValue` call would run it at every one.
            let is_lazy = matches!(self.peek(), Tok::Ident(w) if w == "lazy")
                && matches!(self.peek_at(1), Tok::LBrace);
            if !is_lazy {
                let init = self.expr()?;
                return Ok(StmtKind::Let {
                    name,
                    ty,
                    class: class.clone(),
                    fn_params,
                    fn_ret,
                    fn_recv,
                    type_args,
                    init,
                    mutable,
                    lazy: false,
                    delegated: true,
                    written: None,
                    init_written: None,
                });
            }
            self.advance();
            if mutable {
                return Err(format!("local {name}: `by lazy` requires `val`"));
            }
            let init = self.lambda(Some("lazy".to_string()))?;
            return Ok(StmtKind::Let {
                name,
                ty,
                class,
                fn_params,
                fn_ret,
                fn_recv,
                type_args,
                init,
                mutable,
                lazy: true,
                delegated: false,
                written: None,
                init_written: None,
            });
        }
        // DEFERRED initialization: `val x: Int` with no initializer, assigned
        // later (`if (c) x = 1 else x = 2`). kotlinc proves every read is
        // preceded by an assignment and that a `val` is assigned at most once,
        // so the slot's starting value is never observed by a program it
        // accepts. It starts zero-filled, as a JVM local of the type would be
        // verified, and is mutable so the one assignment the `val` gets is not
        // refused as a reassignment.
        if let (Some(t), false) = (ty, self.at(&Tok::Assign)) {
            return Ok(StmtKind::Let {
                name,
                ty,
                class,
                fn_params,
                fn_ret,
                fn_recv,
                type_args,
                init: zero_fill(t, nullable),
                mutable: true,
                lazy: false,
                delegated: false,
                written,
                init_written: None,
            });
        }
        self.eat(&Tok::Assign)?;
        let init_at = self.pos;
        let init = self.expr()?;
        let init_written = self.explicit_construction(init_at);
        Ok(StmtKind::Let {
            name,
            ty,
            class: class.clone(),
            fn_params,
            fn_ret,
            fn_recv,
            type_args,
            init,
            mutable,
            lazy: false,
            delegated: false,
            written,
            init_written,
        })
    }

    fn while_stmt(&mut self, label: Option<String>) -> Result<StmtKind, String> {
        self.eat(&Tok::While)?;
        self.eat(&Tok::LParen)?;
        let cond = self.expr()?;
        self.eat(&Tok::RParen)?;
        let body = self.loop_body()?;
        Ok(StmtKind::While { cond, body, label })
    }

    /// `do { … } while (cond)`. The body is a block or a single statement, the
    /// same two forms `while` accepts.
    fn do_while_stmt(&mut self, label: Option<String>) -> Result<StmtKind, String> {
        self.eat(&Tok::Do)?;
        let body = self.loop_body()?;
        self.eat(&Tok::While)?;
        self.eat(&Tok::LParen)?;
        let cond = self.expr()?;
        self.eat(&Tok::RParen)?;
        Ok(StmtKind::DoWhile { cond, body, label })
    }

    /// A loop body: a `{ … }` block or, as Kotlin also allows, a single
    /// statement (`for (i in 1..3) println(i)`).
    fn loop_body(&mut self) -> Result<Vec<Stmt>, String> {
        if self.at(&Tok::LBrace) {
            self.block()
        } else {
            Ok(vec![self.stmt()?])
        }
    }

    /// `for (v in iterable) { … }`. The header is parsed as an ordinary
    /// expression, then split two ways: a *syntactic* range (`a..b`, `a until b`,
    /// `a downTo b`, each optionally `step n`) keeps the counted lowering, which
    /// runs on native fusevm ops; anything else (a `List`, an array, a range held
    /// in a variable) becomes a [`StmtKind::ForIn`] driven by host indexing.
    fn for_stmt(&mut self, label: Option<String>) -> Result<StmtKind, String> {
        self.eat(&Tok::For)?;
        self.eat(&Tok::LParen)?;
        // `for ((k, v) in map)` destructures each element; the plain form binds
        // it whole. The synthetic holder name carries a `$` so it can never
        // collide with a name the loop body writes.
        let mut parts = Vec::new();
        let var = if self.at(&Tok::LParen) {
            self.advance();
            while !self.at(&Tok::RParen) {
                parts.push(self.ident()?);
                if self.at(&Tok::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.eat(&Tok::RParen)?;
            "$elem".to_string()
        } else {
            self.ident()?
        };
        self.eat(&Tok::In)?;
        let iter = self.expr()?;
        self.eat(&Tok::RParen)?;
        let body = self.loop_body()?;
        // Peel an optional `step n` off a literal range header.
        let (range, step) = match iter {
            Expr::Step { recv, by } => (*recv, Some(*by)),
            other => (other, None),
        };
        match range {
            // A destructuring header always takes the indexed form: the counted
            // range lowering binds one integer, which has no components.
            Expr::Range { start, end, kind } if parts.is_empty() => Ok(StmtKind::For {
                var,
                start: *start,
                end: *end,
                kind,
                step,
                body,
                label,
            }),
            // `step` on a non-range header has no counted form; rebuild the value
            // expression and iterate it.
            other => {
                let iter = match step {
                    Some(by) => Expr::Step {
                        recv: Box::new(other),
                        by: Box::new(by),
                    },
                    None => other,
                };
                Ok(StmtKind::ForIn {
                    var,
                    parts,
                    iter,
                    body,
                    label,
                })
            }
        }
    }

    /// A range endpoint — additive precedence, so `1..n-1` parses `n-1` as the
    /// end without swallowing the `..`.
    fn range_bound(&mut self) -> Result<Expr, String> {
        self.additive()
    }

    fn assign_or_expr(&mut self) -> Result<StmtKind, String> {
        // Parse a (potential) lvalue expression, then look for an assignment
        // operator. This uniformly covers `x = …`, `obj.field = …`, and
        // `coll[i] = …` (plus their `op=` forms) without special-casing.
        // `x++` / `++x` are consumed by the expression grammar (see
        // [`Parser::postfix`]), so a bare increment arrives here as an `IncDec`
        // expression statement whose value the compiler discards.
        let lhs = self.expr()?;

        let op = match self.peek() {
            Tok::Assign => Some(None),
            Tok::PlusEq => Some(Some(BinOp::Add)),
            Tok::MinusEq => Some(Some(BinOp::Sub)),
            Tok::StarEq => Some(Some(BinOp::Mul)),
            Tok::SlashEq => Some(Some(BinOp::Div)),
            Tok::PercentEq => Some(Some(BinOp::Mod)),
            _ => None,
        };
        let Some(binop) = op else {
            return Ok(StmtKind::Expr(lhs));
        };
        self.advance(); // the assign token
        let value = self.expr()?;
        self.assign_to(lhs, binop, value)
    }

    /// Build the assignment statement for an already-parsed lvalue, shared by
    /// the `=`/`op=` forms and the `++`/`--` desugar.
    fn assign_to(
        &mut self,
        lhs: Expr,
        binop: Option<BinOp>,
        value: Expr,
    ) -> Result<StmtKind, String> {
        match lhs {
            Expr::Var(name) => Ok(StmtKind::Assign {
                name,
                op: binop,
                value,
            }),
            Expr::Member {
                recv,
                name,
                safe: false,
                ..
            } => Ok(StmtKind::SetMember {
                recv: *recv,
                name,
                op: binop,
                value,
            }),
            Expr::Index { recv, index, .. } => Ok(StmtKind::SetIndex {
                recv: *recv,
                index: *index,
                op: binop,
                value,
            }),
            // `m[i, j] (op)= v` — the `set` operator with the indices then the
            // value; a compound form reads through `get` first. (The receiver
            // and indices are evaluated once per operator call.)
            Expr::MethodCall {
                recv,
                name,
                args,
                safe: false,
                line,
            } if name == "get" && args.len() >= 2 => {
                let value = match binop {
                    None => value,
                    Some(op) => Expr::Binary {
                        op,
                        l: Box::new(Expr::MethodCall {
                            recv: recv.clone(),
                            name,
                            args: args.clone(),
                            safe: false,
                            line,
                        }),
                        r: Box::new(value),
                    },
                };
                let mut set_args = args;
                set_args.push(value);
                Ok(StmtKind::Expr(Expr::MethodCall {
                    recv,
                    name: "set".to_string(),
                    args: set_args,
                    safe: false,
                    line,
                }))
            }
            // `m["a"]!! += 2`, `xs.getOrPut(k) { … } += 3` — an operand no
            // assignment can rebind: the compound operator is its `…Assign`
            // convention on the value (`plusAssign`, …).
            other => match binop.and_then(assign_operator) {
                Some(op) => {
                    let line = self.line();
                    Ok(StmtKind::Expr(Expr::MethodCall {
                        recv: Box::new(other),
                        name: op.to_string(),
                        args: vec![value],
                        safe: false,
                        line,
                    }))
                }
                None => Err(format!("invalid assignment target (line {})", self.line())),
            },
        }
    }

    // ── Expressions ────────────────────────────────────────────────

    pub fn expr(&mut self) -> Result<Expr, String> {
        self.or_expr()
    }

    fn or_expr(&mut self) -> Result<Expr, String> {
        let mut l = self.and_expr()?;
        while self.at(&Tok::OrOr) {
            self.advance();
            let r = self.and_expr()?;
            l = Expr::Binary {
                op: BinOp::Or,
                l: Box::new(l),
                r: Box::new(r),
            };
        }
        Ok(l)
    }

    fn and_expr(&mut self) -> Result<Expr, String> {
        let mut l = self.eq_expr()?;
        while self.at(&Tok::AndAnd) {
            self.advance();
            let r = self.eq_expr()?;
            l = Expr::Binary {
                op: BinOp::And,
                l: Box::new(l),
                r: Box::new(r),
            };
        }
        Ok(l)
    }

    fn eq_expr(&mut self) -> Result<Expr, String> {
        let mut l = self.cmp_expr()?;
        loop {
            let op = match self.peek() {
                Tok::EqEq => BinOp::Eq,
                Tok::NotEq => BinOp::Ne,
                Tok::EqEqEq => BinOp::RefEq,
                Tok::NotEqEq => BinOp::RefNe,
                _ => break,
            };
            self.advance();
            let r = self.cmp_expr()?;
            l = Expr::Binary {
                op,
                l: Box::new(l),
                r: Box::new(r),
            };
        }
        Ok(l)
    }

    fn cmp_expr(&mut self) -> Result<Expr, String> {
        let mut l = self.in_expr()?;
        loop {
            let op = match self.peek() {
                Tok::Lt => BinOp::Lt,
                Tok::Gt => BinOp::Gt,
                Tok::Le => BinOp::Le,
                Tok::Ge => BinOp::Ge,
                _ => break,
            };
            self.advance();
            let r = self.in_expr()?;
            l = Expr::Binary {
                op,
                l: Box::new(l),
                r: Box::new(r),
            };
        }
        Ok(l)
    }

    /// Membership `a in b` / `a !in b`. Kotlin puts these at their own precedence
    /// level, looser than `?:` and tighter than the comparisons, so
    /// `x in 1..5` groups as `x in (1..5)` and `a in b == c` as `(a in b) == c`.
    /// A `for` header consumes its own `in` before reaching an expression, so the
    /// two uses never collide.
    /// Whether the parser sits on a `when` arm's `is Type ->` / `!is Type ->`
    /// header rather than on an `is` operator continuing the current expression.
    fn at_when_is_arm(&self) -> bool {
        if self.in_subjectless_cond {
            return false;
        }
        let off = usize::from(self.at(&Tok::Not));
        if !matches!(self.peek_at(off), Tok::Is) || !matches!(self.peek_at(off + 1), Tok::Ident(_))
        {
            return false;
        }
        // Step over the type's own decorations (`is List<*> ->`,
        // `is String? ->`, `is Sd.Circ ->`) so the `->` that marks an arm is
        // still found behind them.
        let mut i = off + 2;
        // A qualified name — a nested class, `is Sd.Circ`. Without this the
        // scan stops at the `.` and misses the `->`, so the arm header is read
        // as an `is` operator continuing the PREVIOUS arm's body and the `->`
        // is then unexpected.
        while matches!(self.peek_at(i), Tok::Dot) && matches!(self.peek_at(i + 1), Tok::Ident(_)) {
            i += 2;
        }
        if matches!(self.peek_at(i), Tok::Lt) {
            let mut depth = 0;
            loop {
                match self.peek_at(i) {
                    Tok::Lt => depth += 1,
                    Tok::Gt => {
                        depth -= 1;
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    Tok::Eof => return false,
                    _ => {}
                }
                i += 1;
            }
        }
        if matches!(self.peek_at(i), Tok::Question) {
            i += 1;
        }
        matches!(self.peek_at(i), Tok::Arrow)
    }

    fn in_expr(&mut self) -> Result<Expr, String> {
        let mut l = self.elvis_expr()?;
        loop {
            // `is Type` / `!is Type` share this precedence level with `in`
            // (Kotlin's "named checks"), so `x is Dog == true` groups as
            // `(x is Dog) == true`.
            //
            // The lexer drops newlines, so a `when` arm body that ends in an
            // expression sits directly against the NEXT arm's `is Type ->`. An
            // `is` whose type is immediately followed by `->` therefore opens an
            // arm and is left for the `when` parser: `x is T ->` is never a
            // valid expression on its own (`->` only closes a lambda's
            // parameter list), so the test cannot misread real code.
            if self.at_when_is_arm() {
                break;
            }
            // Kotlin's `infixOperation` admits a newline AFTER `in`/`is`, never
            // before: an `in`/`is` that opens a line starts a new statement or
            // `when` arm (`in listOf("a") -> …`), not an operator on the
            // previous line's expression.
            if !self.glued_to_prev() {
                break;
            }
            if self.at(&Tok::Is) || (self.at(&Tok::Not) && matches!(self.peek_at(1), Tok::Is)) {
                let negated = self.at(&Tok::Not);
                if negated {
                    self.advance();
                }
                self.advance(); // is
                                // The type arguments are dropped: the check is by erased class.
                let (ty, _, nullable) = self.is_type()?;
                l = Expr::Is {
                    value: Box::new(l),
                    ty,
                    negated,
                    nullable,
                };
                continue;
            }
            let negated = if self.at(&Tok::In) {
                self.advance();
                false
            } else if self.at(&Tok::Not) && matches!(self.peek_at(1), Tok::In) {
                self.advance();
                self.advance();
                true
            } else {
                break;
            };
            let r = self.elvis_expr()?;
            l = Expr::In {
                value: Box::new(l),
                container: Box::new(r),
                negated,
            };
        }
        Ok(l)
    }

    /// Elvis `a ?: b`, right-associative, binding tighter than comparison and
    /// looser than additive (matching Kotlin, which places `?:` above named
    /// checks and comparisons). `?:` is `Question` immediately followed by
    /// `Colon`; a `?` followed by `.` is a safe call and stays in `postfix`.
    fn elvis_expr(&mut self) -> Result<Expr, String> {
        let l = self.infix_expr()?;
        if self.at(&Tok::Question) && matches!(self.peek_at(1), Tok::Colon) {
            self.advance(); // ?
            self.advance(); // :
            let r = self.elvis_expr()?;
            Ok(Expr::Elvis {
                left: Box::new(l),
                right: Box::new(r),
            })
        } else {
            Ok(l)
        }
    }

    /// The named infix functions, left-associative and all at one precedence
    /// level (Kotlin's `infixFunctionCall`): `to` (a `Pair`), `until` / `downTo`
    /// (ranges), and `step` (re-stepping a range). They are ordinary functions in
    /// Kotlin, not operators, which is why `1..10 step 2` parses as
    /// `(1..10) step 2` — `..` is a tighter level.
    fn infix_expr(&mut self) -> Result<Expr, String> {
        let mut l = self.range_expr()?;
        loop {
            let kind = match self.peek() {
                Tok::Ident(n) if n == "to" => None,
                // The bitwise operators are ordinary infix MEMBER functions in
                // Kotlin (`Int.and`, `Int.shl`, …), which is exactly how they
                // lower here — so they need no operator of their own, and they
                // sit at this precedence level with the other named infix
                // functions.
                Tok::Ident(n)
                    if is_bitwise_infix(n)
                        || ((is_stdlib_infix(n) || self.infix_names.contains(n.as_str()))
                            && self.glued_to_prev()) =>
                {
                    let name = self.ident()?;
                    let r = self.range_expr()?;
                    l = Expr::MethodCall {
                        recv: Box::new(l),
                        name,
                        args: vec![r],
                        safe: false,
                        line: self.line(),
                    };
                    continue;
                }
                Tok::Until => Some(RangeKind::Until),
                Tok::DownTo => Some(RangeKind::DownTo),
                Tok::Step => {
                    self.advance();
                    let by = self.range_expr()?;
                    l = Expr::Step {
                        recv: Box::new(l),
                        by: Box::new(by),
                    };
                    continue;
                }
                _ => break,
            };
            self.advance();
            let r = self.range_expr()?;
            l = match kind {
                None => Expr::Pair {
                    first: Box::new(l),
                    second: Box::new(r),
                },
                Some(k) => Expr::Range {
                    start: Box::new(l),
                    end: Box::new(r),
                    kind: k,
                },
            };
        }
        Ok(l)
    }

    /// After a `..`: the `<` of `a..<b` (`rangeUntil`, an `until` range) when
    /// one follows, else the inclusive kind.
    fn range_until_suffix(&mut self) -> RangeKind {
        if self.at(&Tok::Lt) {
            self.advance();
            RangeKind::Until
        } else {
            RangeKind::Inclusive
        }
    }

    /// The range operator `a..b`, binding tighter than the named infix functions
    /// and looser than `+`/`-` — so `1..n-1` is `1..(n-1)`, matching Kotlin.
    fn range_expr(&mut self) -> Result<Expr, String> {
        let mut l = self.additive()?;
        while self.at(&Tok::DotDot) {
            self.advance();
            let kind = self.range_until_suffix();
            let r = self.additive()?;
            l = Expr::Range {
                start: Box::new(l),
                end: Box::new(r),
                kind,
            };
        }
        Ok(l)
    }

    fn additive(&mut self) -> Result<Expr, String> {
        let mut l = self.multiplicative()?;
        loop {
            let op = match self.peek() {
                Tok::Plus => BinOp::Add,
                Tok::Minus => BinOp::Sub,
                _ => break,
            };
            self.advance();
            let r = self.multiplicative()?;
            l = Expr::Binary {
                op,
                l: Box::new(l),
                r: Box::new(r),
            };
        }
        Ok(l)
    }

    fn multiplicative(&mut self) -> Result<Expr, String> {
        let mut l = self.as_expr()?;
        loop {
            let op = match self.peek() {
                Tok::Star => BinOp::Mul,
                Tok::Slash => BinOp::Div,
                Tok::Percent => BinOp::Mod,
                _ => break,
            };
            self.advance();
            let r = self.as_expr()?;
            l = Expr::Binary {
                op,
                l: Box::new(l),
                r: Box::new(r),
            };
        }
        Ok(l)
    }

    /// `value as Type` / `value as? Type`. Kotlin binds the cast tighter than
    /// every binary operator, so `a as Int * 2` is `(a as Int) * 2` — hence its
    /// own level directly above `unary`.
    fn as_expr(&mut self) -> Result<Expr, String> {
        let mut e = self.unary()?;
        while matches!(self.peek(), Tok::Ident(w) if w == "as") {
            self.advance();
            let safe = self.at(&Tok::Question);
            if safe {
                self.advance();
            }
            let (ty, type_args, nullable) = self.is_type()?;
            e = Expr::As {
                value: Box::new(e),
                ty,
                type_args,
                safe,
                nullable,
            };
        }
        Ok(e)
    }

    fn unary(&mut self) -> Result<Expr, String> {
        match self.peek() {
            Tok::Minus if matches!(self.peek_at(1), Tok::Int(n) if *n == i32::MAX as i64 + 1) => {
                self.advance();
                self.advance();
                Ok(Expr::Int(i32::MIN as i64))
            }
            Tok::Minus => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnOp::Neg,
                    expr: Box::new(self.unary()?),
                })
            }
            Tok::Not => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnOp::Not,
                    expr: Box::new(self.unary()?),
                })
            }
            // Prefix `+x` — the `unaryPlus` convention, the identity on a
            // number (and nothing at all on a numeric literal).
            Tok::Plus => {
                let line = self.line();
                self.advance();
                let e = self.unary()?;
                Ok(match e {
                    Expr::Int(_) | Expr::Long(_) | Expr::Float(_) | Expr::Float32(_) => e,
                    other => Expr::MethodCall {
                        recv: Box::new(other),
                        name: "unaryPlus".to_string(),
                        args: Vec::new(),
                        safe: false,
                        line,
                    },
                })
            }
            // Prefix `++x` / `--x` — the value is the target AFTER the update.
            Tok::PlusPlus | Tok::MinusMinus => {
                let inc = matches!(self.peek(), Tok::PlusPlus);
                self.advance();
                Ok(Expr::IncDec {
                    target: Box::new(self.unary()?),
                    inc,
                    prefix: true,
                })
            }
            _ => self.postfix(),
        }
    }

    /// Postfix `.` chains: `recv.property` and `recv.method(args)`, left-
    /// associative and chainable (`a.b.c()`). Binds tighter than the prefix
    /// unary operators, so `-a.b` is `-(a.b)`, matching Kotlin.
    fn postfix(&mut self) -> Result<Expr, String> {
        // A parenthesized primary is invocable too: `(O.a)()` calls the value
        // the parentheses produce. It holds only until a postfix op extends it.
        let mut parenthesized = self.at(&Tok::LParen);
        let mut e = self.primary()?;
        loop {
            let grouped = std::mem::take(&mut parenthesized);
            // Not-null assertion `expr!!` — two consecutive `!` tokens (`!=`
            // lexes as a single `NotEq`, so this only fires on a literal `!!`).
            if self.at(&Tok::Not) && matches!(self.peek_at(1), Tok::Not) {
                self.advance();
                self.advance();
                e = Expr::NotNull(Box::new(e));
                continue;
            }
            // `recv::name` — a member reference. Whether the receiver names a
            // TYPE (`String::length`, whose function takes the receiver as its
            // first parameter) or is a VALUE to capture (`s::length`) is a
            // question about scope, so the compiler decides it; the parser only
            // records which expression was written.
            if self.at(&Tok::ColonColon) {
                let line = self.line();
                self.advance();
                // `x::class` / `Type::class` — a class REFERENCE, not a member
                // one. `class` is a keyword, so it can never be the name of a
                // member and the two spellings cannot collide; it lowers as a
                // member read of that reserved name, which is where the
                // compiler's receiver machinery already lives.
                if self.at(&Tok::Class) {
                    self.advance();
                    e = Expr::Member {
                        recv: Box::new(e),
                        name: CLASS_REF.to_string(),
                        safe: false,
                        line,
                    };
                    continue;
                }
                let name = match self.peek().clone() {
                    Tok::Ident(n) => {
                        self.advance();
                        n
                    }
                    other => return Err(format!("expected a name after `::`, found {other:?}")),
                };
                e = Expr::FunRef {
                    recv: Some(Box::new(e)),
                    name,
                    line,
                };
                continue;
            }
            // Invocation of the value the chain has produced so far — `f()()`,
            // `lst[0](7)`, `{ x: Int -> x }(9)`, `m["k"]!!()`. Restricted to
            // chains that already ended in a call/index/lambda so a bare value
            // is never swallowed, and required to be glued to the previous
            // token so a statement-leading `(1..3).forEach { … }` after
            // `f()` stays a separate statement, exactly as Kotlin parses it.
            if self.at(&Tok::LParen) && self.glued_to_prev() && (grouped || invocable(&e)) {
                let line = self.line();
                self.advance();
                let mut args = Vec::new();
                while !self.at(&Tok::RParen) {
                    args.push(self.call_arg()?);
                    if self.at(&Tok::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.eat(&Tok::RParen)?;
                if self.at_lambda() {
                    args.push(self.labeled_lambda(None)?);
                }
                e = Expr::Invoke {
                    target: Box::new(e),
                    args,
                    line,
                };
                continue;
            }
            // Indexed access `recv[index]` (chainable: `m[k][i]`).
            if self.at(&Tok::LBracket) {
                let line = self.line();
                self.advance();
                let index = self.expr()?;
                // `m[i, j]` — more than one index is the `get` operator with
                // that many arguments, which only a user class declares.
                if self.at(&Tok::Comma) {
                    let mut args = vec![index];
                    while self.at(&Tok::Comma) {
                        self.advance();
                        args.push(self.expr()?);
                    }
                    self.eat(&Tok::RBracket)?;
                    e = Expr::MethodCall {
                        recv: Box::new(e),
                        name: "get".to_string(),
                        args,
                        safe: false,
                        line,
                    };
                    continue;
                }
                self.eat(&Tok::RBracket)?;
                e = Expr::Index {
                    recv: Box::new(e),
                    index: Box::new(index),
                    line,
                };
                continue;
            }
            // Plain member/method `.` or safe-call `?.`.
            let safe = if self.at(&Tok::Dot) {
                false
            } else if self.at(&Tok::Question) && matches!(self.peek_at(1), Tok::Dot) {
                self.advance(); // `?`
                true
            } else {
                break;
            };
            let line = self.line();
            self.advance(); // `.`
            let name = self.ident()?;
            // `x.f<T>()` — the same explicit type argument a free call takes,
            // and the same reason to keep it: a `reified` callee reads it.
            let targ = self.call_type_arg();
            let mut args = Vec::new();
            let mut is_call = false;
            if self.at(&Tok::LParen) {
                is_call = true;
                self.advance();
                while !self.at(&Tok::RParen) {
                    args.push(self.call_arg()?);
                    if self.at(&Tok::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.eat(&Tok::RParen)?;
            }
            // Trailing-lambda syntax: `list.map { … }` / `list.map(sel) { … }`.
            if self.at_lambda() {
                is_call = true;
                args.push(self.labeled_lambda(Some(&name))?);
            }
            if is_call {
                e = reify_wrap(
                    targ,
                    Expr::MethodCall {
                        recv: Box::new(e),
                        name,
                        args,
                        safe,
                        line,
                    },
                    line,
                );
            } else {
                e = Expr::Member {
                    recv: Box::new(e),
                    name,
                    safe,
                    line,
                };
            }
        }
        // Postfix `x++` / `x--` — the value is the target BEFORE the update.
        // Parsed here rather than desugared at statement level so it works in
        // expression position (`println(i++)`) as well as as a statement.
        if matches!(self.peek(), Tok::PlusPlus | Tok::MinusMinus) {
            let inc = matches!(self.peek(), Tok::PlusPlus);
            self.advance();
            e = Expr::IncDec {
                target: Box::new(e),
                inc,
                prefix: false,
            };
        }
        Ok(e)
    }

    /// A lambda literal `{ p1, p2 -> body }` or `{ body }` (implicit `it`).
    /// The body is a statement sequence whose last statement's value is the
    /// lambda's result.
    ///
    /// A parameter slot may also be a DESTRUCTURING group — `{ (k, v) -> … }`,
    /// the spelling `Map.map`/`forEach`/`sortedBy` are almost always written
    /// with. Kotlin defines it as one parameter whose components are unpacked in
    /// the body, and that is exactly how it is lowered here: the group takes a
    /// synthetic single parameter and the body gains a leading
    /// [`StmtKind::Destructure`], the same node `val (k, v) = e` produces. The
    /// synthetic name is unspellable in Kotlin source, so it cannot shadow or be
    /// captured by anything the program wrote.
    /// Does a lambda literal begin here — with or without a LABEL?
    ///
    /// `list.forEach lit@ { … }` names the lambda so a `return@lit` inside it
    /// can say which one it leaves. Every call site that accepts a trailing
    /// lambda accepts the labelled spelling too, so all of them ask this rather
    /// than testing for `{` directly.
    fn at_lambda(&self) -> bool {
        if self.no_trailing_lambda {
            return false;
        }
        self.at(&Tok::LBrace)
            || (matches!(self.peek(), Tok::Ident(_))
                && matches!(self.peek_at(1), Tok::At)
                && matches!(self.peek_at(2), Tok::LBrace))
    }

    /// A lambda literal, consuming an optional `NAME@` label first.
    ///
    /// `callee` is the function the lambda trails, if any — Kotlin's implicit
    /// label for it; an explicit label replaces it. A `return@label` naming THIS
    /// lambda from directly inside it is a frame return (every lambda body
    /// compiles to its own VM frame); one naming it from a lambda nested inside
    /// it leaves both, and [`Parser::outer_lambda_return`] resolves it.
    fn labeled_lambda(&mut self, callee: Option<&str>) -> Result<Expr, String> {
        let mut label = callee.map(str::to_string);
        if matches!(self.peek(), Tok::Ident(_))
            && matches!(self.peek_at(1), Tok::At)
            && matches!(self.peek_at(2), Tok::LBrace)
        {
            label = Some(self.ident()?);
            self.eat(&Tok::At)?;
        }
        self.lambda(label)
    }

    fn lambda(&mut self, label: Option<String>) -> Result<Expr, String> {
        self.bodies.push(BodyKind::Lambda);
        self.lambdas.push(LambdaScope {
            label,
            depth: self.bodies.len(),
            catch_tag: None,
        });
        let lam = self.lambda_inner();
        let scope = self.lambdas.pop().expect("pushed above");
        self.bodies.pop();
        let mut lam = lam?;
        if let Expr::Lambda { catch_tag, .. } = &mut lam {
            *catch_tag = scope.catch_tag;
        }
        Ok(lam)
    }

    /// Resolve `return@label` to the lambda it leaves when that is NOT the
    /// innermost one, answering the enclosing lambda's catch tag (allocated on
    /// first use). `None` is a frame return: the label names the innermost
    /// lambda, or no lambda reachable without crossing a `fun` boundary.
    fn outer_lambda_return(&mut self, label: &str) -> Option<String> {
        // The innermost body that is not a lambda bounds the search: a
        // `return@label` cannot leave a `fun` it is nested in.
        let fun_depth = self
            .bodies
            .iter()
            .rposition(|k| *k != BodyKind::Lambda)
            .map_or(0, |i| i + 1);
        let innermost = self.lambdas.last()?.depth;
        let scope = self
            .lambdas
            .iter_mut()
            .rev()
            .take_while(|s| s.depth > fun_depth)
            .find(|s| s.label.as_deref() == Some(label))?;
        if scope.depth == innermost {
            return None;
        }
        let tag = scope.catch_tag.get_or_insert_with(|| {
            let n = LAMBDA_TAGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            format!("$lambda@{n}")
        });
        Some(tag.clone())
    }

    /// `fun(params)[: T] { … }` / `fun(params) = expr` — an anonymous
    /// function. Unlike a lambda, a bare `return` in it leaves IT, and a block
    /// body answers `Unit` unless it returns: it is a [`Expr::Lambda`] whose
    /// block ends in a `return`.
    fn anonymous_fun(&mut self) -> Result<Expr, String> {
        let line = self.line();
        self.eat(&Tok::Fun)?;
        self.eat(&Tok::LParen)?;
        let mut params = Vec::new();
        while !self.at(&Tok::RParen) {
            let name = self.ident()?;
            let ty = if self.at(&Tok::Colon) {
                self.advance();
                self.type_ref()?.ty
            } else {
                Type::Unknown
            };
            params.push((name, ty));
            if self.at(&Tok::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.eat(&Tok::RParen)?;
        if self.at(&Tok::Colon) {
            self.advance();
            self.type_ref()?;
        }
        self.bodies.push(BodyKind::AnonFun);
        let body = if self.at(&Tok::Assign) {
            self.advance();
            self.expr()
                .map(|e| vec![Stmt::new(line, StmtKind::Return(Some(e)))])
        } else {
            self.block().map(|mut b| {
                b.push(Stmt::new(line, StmtKind::Return(None)));
                b
            })
        };
        self.bodies.pop();
        Ok(Expr::Lambda {
            params,
            body: body?,
            catch_tag: None,
        })
    }

    fn lambda_inner(&mut self) -> Result<Expr, String> {
        let lam_line = self.line();
        self.eat(&Tok::LBrace)?;
        // Optional parameter list ending in `->`. Speculatively scan a run of
        // `SLOT (',' SLOT)* '->'`, where a SLOT is `IDENT [: Type]` or a
        // parenthesized destructuring group; roll back if the `->` isn't there.
        let mut params: Vec<(String, Type)> = Vec::new();
        let mut destructures: Vec<(String, Vec<String>)> = Vec::new();
        let save = self.pos;
        if matches!(self.peek(), Tok::Ident(_) | Tok::LParen) {
            let mut tmp: Vec<(String, Type)> = Vec::new();
            let mut dtmp: Vec<(String, Vec<String>)> = Vec::new();
            let mut ok = true;
            loop {
                // `( a, b )` — a destructuring group. Speculative like the rest
                // of this scan: a body that merely OPENS with a parenthesis,
                // `{ (a + b).toString() }`, fails one of the checks below or the
                // `->` test after the loop, and rolls back.
                if self.at(&Tok::LParen) {
                    self.advance();
                    let mut names: Vec<String> = Vec::new();
                    loop {
                        match self.peek() {
                            Tok::Ident(n) => {
                                let n = n.clone();
                                self.advance();
                                names.push(n);
                            }
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                        // A component may be annotated: `{ (k: String, v) -> … }`.
                        // The annotation only has to be CONSUMED — the component
                        // is bound through `componentN`, whose result type the
                        // compiler infers from the receiver.
                        if self.at(&Tok::Colon) {
                            self.advance();
                            if self.skip_lambda_param_type().is_none() {
                                ok = false;
                                break;
                            }
                        }
                        if self.at(&Tok::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    if !ok || names.is_empty() || !self.at(&Tok::RParen) {
                        ok = false;
                        break;
                    }
                    self.advance(); // `)`
                    let synth = format!("<destructured{}>", tmp.len());
                    dtmp.push((synth.clone(), names));
                    tmp.push((synth, Type::Unknown));
                    if self.at(&Tok::Comma) {
                        self.advance();
                        continue;
                    }
                    break;
                }
                let pname = match self.peek() {
                    Tok::Ident(n) => {
                        let n = n.clone();
                        self.advance();
                        n
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                };
                // Optional per-parameter type annotation `p: Type`. A simple named
                // type is captured (so `Int`/`Long` params drive integer op
                // selection in the body); a complex/function type is consumed and
                // left `Unknown`. On a run-in to a block terminator, roll back —
                // the `{ … }` was a body, not a parameter list.
                let mut pty = Type::Unknown;
                if self.at(&Tok::Colon) {
                    self.advance();
                    match self.skip_lambda_param_type() {
                        Some(t) => pty = t,
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                tmp.push((pname, pty));
                if self.at(&Tok::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            if ok && self.at(&Tok::Arrow) {
                self.advance();
                params = tmp;
                destructures = dtmp;
            } else {
                self.pos = save;
            }
        } else if self.at(&Tok::Arrow) {
            self.advance(); // `{ -> … }` — explicitly no parameters
        }
        let mut body = Vec::new();
        while !self.at(&Tok::RBrace) && !self.at(&Tok::Eof) {
            if self.at(&Tok::Semi) {
                self.advance();
                continue;
            }
            body.push(self.stmt()?);
        }
        self.eat(&Tok::RBrace)?;
        // Unpack each destructuring group at the head of the body, in
        // declaration order, so `{ (k, v), (a, b) -> … }` binds `k`/`v` before
        // `a`/`b`. Inserting in reverse at index 0 keeps that order.
        for (synth, names) in destructures.into_iter().rev() {
            body.insert(
                0,
                Stmt::new(
                    lam_line,
                    StmtKind::Destructure {
                        names,
                        init: Expr::Var(synth),
                    },
                ),
            );
        }
        Ok(Expr::Lambda {
            params,
            body,
            catch_tag: None,
        })
    }

    /// Consume the tokens of a lambda parameter's type annotation, stopping
    /// before the next top-level `,` or `->`. The coarse type of a simple named
    /// annotation (`Int`, `String`, …) is returned so the body can pick integer
    /// vs float ops; a complex/function/generic type yields `Unknown`. Nested
    /// `<…>`/`(…)`/`[…]` are balanced so a generic type is skipped whole.
    /// Returns `None` on a run-in to a block terminator — the speculative param
    /// scan then rolls back (the `{ … }` was a body, not a parameter list).
    fn skip_lambda_param_type(&mut self) -> Option<Type> {
        // A lone leading identifier at depth 0 is the coarse type name; anything
        // more (generics, nullable, function type) widens it to `Unknown`.
        let mut ty = match self.peek() {
            Tok::Ident(n) => Type::from_name(n),
            _ => Type::Unknown,
        };
        let mut consumed_simple = false;
        let mut depth = 0i32;
        loop {
            match self.peek() {
                Tok::Comma | Tok::Arrow if depth == 0 => return Some(ty),
                // An UNBALANCED `)` closes something this type did not open, so
                // it ends the annotation rather than belonging to it — the last
                // component of a destructuring group, `{ (x: Int, y: Int) -> … }`.
                // A function type's own parens are entered through the `LParen`
                // arm below and are balanced, so they never reach depth 0 here.
                // Without this stop the scan swallowed the `)`, drove depth
                // negative, missed the `->` and rolled the whole parameter list
                // back — leaving `expected RParen, found Colon`.
                Tok::RParen if depth == 0 => return Some(ty),
                Tok::Lt | Tok::LParen | Tok::LBracket => {
                    depth += 1;
                    ty = Type::Unknown;
                    self.advance();
                }
                Tok::Gt | Tok::RParen | Tok::RBracket => {
                    let closes_paren = matches!(self.peek(), Tok::RParen);
                    depth -= 1;
                    self.advance();
                    // `(Int) -> Int` — a `->` right after a top-level `(…)` is
                    // the FUNCTION TYPE's arrow, taken greedily as kotlinc's
                    // grammar does, so `{ f: (Int) -> Int, x: Int -> … }` keeps
                    // scanning the result type instead of ending the list.
                    if closes_paren && depth == 0 && self.at(&Tok::Arrow) {
                        self.advance();
                        consumed_simple = false;
                    }
                }
                Tok::RBrace | Tok::Eof => return None,
                Tok::Ident(_) if depth == 0 && !consumed_simple => {
                    consumed_simple = true;
                    self.advance();
                }
                _ => {
                    // A second token at depth 0 (`Int?`, `a.B`, …) is not a plain
                    // simple type — fall back to `Unknown`.
                    ty = Type::Unknown;
                    self.advance();
                }
            }
        }
    }

    /// Consume `<T, U>` after a call name when what follows really is a type
    /// argument list — a balanced run of names (with `.`/`?`/nested `<…>`) ending
    /// in `>` immediately followed by `(`. Anything else rolls back, so
    /// `a < b` stays a comparison. Kotlin resolves the same ambiguity the same
    /// way: `a<b>(c)` is a generic call.
    /// [`Parser::skip_call_type_args`], answering the FIRST type argument's
    /// name when the list held exactly one plain one. That is all the two
    /// `reified` enum intrinsics need, and it is the only place a call's type
    /// argument means anything to this frontend.
    fn call_type_arg(&mut self) -> Option<String> {
        let start = self.pos;
        self.skip_call_type_args();
        // One `<`, one name, one `>` — or one name carrying type arguments of
        // its own (`<Comparable<*>>`), which the JVM erases to the bare name.
        // Anything else is not a single type name.
        let len = self.pos - start;
        if len < 3 {
            return None;
        }
        let generic = len > 3 && matches!(self.toks[start + 2].tok, Tok::Lt);
        match &self.toks[start + 1].tok {
            Tok::Ident(n) if len == 3 || generic => Some(n.clone()),
            _ => self.type_arg_names(start + 1, self.pos - 1),
        }
    }

    /// The names of a type-argument list of SEVERAL arguments, comma-joined —
    /// `<Long, String>` is `Long,String` — when every argument starts with a
    /// name (`Map<K, V>`, `Long?` count; a function type does not). It is the
    /// static type `mutableMapOf<Long, Long>()` gives its keys and values.
    fn type_arg_names(&self, from: usize, to: usize) -> Option<String> {
        let mut names = Vec::new();
        let mut depth = 0;
        let mut at_start = true;
        for t in &self.toks[from..to] {
            match &t.tok {
                Tok::Ident(n) if at_start => names.push(n.clone()),
                Tok::Lt => depth += 1,
                Tok::Gt => depth -= 1,
                Tok::Comma if depth == 0 => {
                    at_start = true;
                    continue;
                }
                _ if at_start => return None,
                _ => {}
            }
            at_start = false;
        }
        (names.len() > 1).then(|| names.join(","))
    }

    fn skip_call_type_args(&mut self) {
        if !self.at(&Tok::Lt) {
            return;
        }
        let save = self.pos;
        self.advance(); // `<`
        let mut depth = 1i32;
        // A function type argument (`listOf<(Int) -> Int>()`) puts parens and an
        // `->` inside the list. They are tracked separately so the `>` that ends
        // a nested `Map<K, V>` is not confused with one inside `(…)`.
        let mut paren = 0i32;
        loop {
            match self.peek() {
                Tok::LParen => {
                    paren += 1;
                    self.advance();
                }
                Tok::RParen => {
                    paren -= 1;
                    if paren < 0 {
                        self.pos = save;
                        return;
                    }
                    self.advance();
                }
                Tok::Arrow => {
                    self.advance();
                }
                Tok::Lt => {
                    depth += 1;
                    self.advance();
                }
                Tok::Gt if paren == 0 => {
                    depth -= 1;
                    self.advance();
                    if depth == 0 {
                        break;
                    }
                }
                // `*` is a star projection (`filterIsInstance<Comparable<*>>()`).
                Tok::Ident(_) | Tok::Comma | Tok::Dot | Tok::Question | Tok::Star => {
                    self.advance();
                }
                // Not a type-argument list after all.
                _ => {
                    self.pos = save;
                    return;
                }
            }
        }
        // A trailing lambda counts as the argument list: `buildList<Int> { … }`
        // has no parentheses at all, and Kotlin still reads it as a generic
        // call. Nothing else follows a real type-argument list, so requiring
        // one of the two is what keeps `a < b` a comparison.
        if !self.at(&Tok::LParen) && !self.at(&Tok::LBrace) {
            self.pos = save;
        }
    }

    fn primary(&mut self) -> Result<Expr, String> {
        let line = self.line();
        match self.peek().clone() {
            // `::name` — a reference to a top-level function or a constructor,
            // written with no receiver. The receiver-ful spellings
            // (`Type::name`, `expr::name`) are postfix and are handled in
            // `postfix`.
            Tok::ColonColon => {
                self.advance();
                match self.peek().clone() {
                    Tok::Ident(n) => {
                        self.advance();
                        Ok(Expr::FunRef {
                            recv: None,
                            name: n,
                            line,
                        })
                    }
                    other => Err(format!("expected a name after `::`, found {other:?}")),
                }
            }
            Tok::Int(n) => {
                self.advance();
                // Only `-2147483648` (see `unary`) is an `Int` this large.
                Ok(if n > i32::MAX as i64 {
                    Expr::Long(n)
                } else {
                    Expr::Int(n)
                })
            }
            Tok::Long(n) => {
                self.advance();
                Ok(Expr::Long(n))
            }
            // `5u` / `7uL` — an unsigned literal, carried as the call the
            // compiler lowers to a boxed `UInt`/`ULong` (its bits in a `Long`).
            Tok::Unsigned(n, long) => {
                self.advance();
                let kind = if long { "ULong" } else { "UInt" };
                Ok(Expr::Call {
                    name: "__unsigned".to_string(),
                    args: vec![
                        Expr::Long(n as i64),
                        Expr::Str(vec![StrExpr::Text(kind.to_string())]),
                    ],
                    line,
                })
            }
            Tok::Float(f) => {
                self.advance();
                Ok(Expr::Float(f))
            }
            Tok::Float32(f) => {
                self.advance();
                Ok(Expr::Float32(f))
            }
            Tok::Bool(b) => {
                self.advance();
                Ok(Expr::Bool(b))
            }
            Tok::Char(c) => {
                self.advance();
                Ok(Expr::Char(c))
            }
            Tok::Null => {
                self.advance();
                Ok(Expr::Null)
            }
            // `object : T { … }` — an object EXPRESSION. It is hoisted as an
            // anonymous top-level class (the way a local class is), and the
            // expression constructs a fresh instance of it. The enclosing
            // function's locals it closes over are threaded through hidden
            // constructor properties by the compiler's `capture_object_locals`.
            Tok::Object => {
                let n = next_hoist_seq();
                let name = format!("<anonymous>${n}");
                self.anon_object = Some(name.clone());
                let decl = self.class_decl()?;
                self.pending_classes.push(decl);
                Ok(Expr::Call {
                    name,
                    args: Vec::new(),
                    line,
                })
            }
            Tok::Str(parts) => {
                self.advance();
                Ok(Expr::Str(self.str_parts(&parts)?))
            }
            Tok::If => Ok(Expr::If(self.if_expr()?)),
            Tok::When => Ok(Expr::When(self.when_expr()?)),
            Tok::Try => Ok(Expr::Try(self.try_expr()?)),
            Tok::Return | Tok::Break | Tok::Continue => self.jump_expr(),
            // `throw e` — an expression (Kotlin types it `Nothing`), so it is
            // usable as a statement and on the right of `?:`.
            Tok::Throw => {
                self.advance();
                Ok(Expr::Throw(Box::new(self.expr()?)))
            }
            // A brace in expression position is a lambda literal (`val f = { … }`,
            // `f({ … })`). Trailing-lambda braces are consumed by `postfix` /
            // `primary`'s call arms before reaching here.
            Tok::LBrace => self.lambda(None),
            // `fun(x: Int): Int { … }` — an anonymous function.
            Tok::Fun if matches!(self.peek_at(1), Tok::LParen) => self.anonymous_fun(),
            // A LABELLED lambda literal in expression position: `lit@ { … }`,
            // where the label names this lambda for a `return@lit` inside it.
            // The trailing-lambda arms in `postfix`/`primary` consume the
            // labelled spelling too, so what reaches here is the standalone one
            // (`val f = lit@ { … }`, `g(lit@ { … })`).
            Tok::Ident(_)
                if matches!(self.peek_at(1), Tok::At) && matches!(self.peek_at(2), Tok::LBrace) =>
            {
                self.labeled_lambda(None)
            }
            Tok::LParen => {
                self.advance();
                let e = self.expr()?;
                self.eat(&Tok::RParen)?;
                Ok(e)
            }
            // A soft keyword in leading expression position is a plain name: the
            // infix forms (`a until b`, `r step 2`) consume theirs from the
            // operator loop, which has a left operand and never reaches here,
            // and a `data class` declaration is taken by the top-level parser.
            ref t if soft_keyword(t).is_some() => {
                let name = soft_keyword(t).unwrap().to_string();
                self.advance();
                if self.at(&Tok::LParen) {
                    self.primary_call(name, line)
                } else {
                    Ok(Expr::Var(name))
                }
            }
            Tok::Ident(name) if name == "super" => {
                self.advance();
                // `super<Base>.m()` — the supertype qualifier that disambiguates
                // when more than one supertype implements `m`. Not consumed by
                // `skip_call_type_args`, which only takes a type-argument list
                // followed by `(`; this one is followed by `.`.
                let qualifier = if self.at(&Tok::Lt) {
                    self.advance();
                    let n = self.ident()?;
                    self.eat(&Tok::Gt)?;
                    Some(n)
                } else {
                    None
                };
                Ok(Expr::Super { qualifier })
            }
            // `this@Outer` — a qualified `this`. Carried as one name, which the
            // compiler resolves against the enclosing classes.
            Tok::Ident(name)
                if name == "this"
                    && matches!(self.peek_at(1), Tok::At)
                    && matches!(self.peek_at(2), Tok::Ident(_)) =>
            {
                self.advance();
                self.advance();
                let label = self.ident()?;
                Ok(Expr::Var(format!("this@{label}")))
            }
            Tok::Ident(name) => {
                self.advance();
                // Explicit type arguments on a call — `listOf<Int>()`,
                // `emptyMap<String, Int>()`. Consumed and ignored (typing here is
                // coarse); the speculative scan below is what keeps `a < b` a
                // comparison, since a type-argument list may only hold names and
                // must be followed by `(`.
                let targ = self.call_type_arg();
                let targ_call = targ.clone();
                if self.at(&Tok::LParen) {
                    self.advance();
                    let mut args = Vec::new();
                    while !self.at(&Tok::RParen) {
                        args.push(self.call_arg()?);
                        if self.at(&Tok::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    self.eat(&Tok::RParen)?;
                    // Trailing-lambda syntax on a free call: `apply(x) { … }`.
                    if self.at_lambda() {
                        args.push(self.labeled_lambda(Some(&name))?);
                    }
                    // `enumValues<E>()` / `enumValueOf<E>(s)` are the two calls
                    // whose TYPE ARGUMENT is the whole meaning — they are
                    // `reified` in the stdlib, which is Kotlin's way of saying
                    // the compiler substitutes it. Here that substitution is the
                    // rewrite: they are exactly `E.values()` and `E.valueOf(s)`,
                    // which the enum companion already answers.
                    if let Some(e) =
                        targ.filter(|_| matches!(name.as_str(), "enumValues" | "enumValueOf"))
                    {
                        return Ok(Expr::MethodCall {
                            recv: Box::new(Expr::Var(e)),
                            name: if name == "enumValues" {
                                "values".to_string()
                            } else {
                                "valueOf".to_string()
                            },
                            args,
                            safe: false,
                            line,
                        });
                    }
                    Ok(reify_wrap(targ_call, Expr::Call { name, args, line }, line))
                } else if self.at_lambda() {
                    // Bare trailing-lambda call `run { … }` (no parenthesized
                    // args). `Ident {` is unambiguously a call in Kotlin's
                    // expression grammar — there are no anonymous block statements.
                    let lam = self.labeled_lambda(Some(&name))?;
                    Ok(Expr::Call {
                        name,
                        args: vec![lam],
                        line,
                    })
                } else {
                    Ok(Expr::Var(name))
                }
            }
            other => Err(format!("unexpected token {:?} (line {})", other, line)),
        }
    }

    /// One call argument: `name = value` (a named argument) or a plain
    /// expression. Kotlin has no assignment *expression*, so an identifier
    /// followed by `=` inside an argument list can only be the named form.
    fn call_arg(&mut self) -> Result<Expr, String> {
        // `*arr` — the spread operator, legal only here.
        if self.at(&Tok::Star) {
            self.advance();
            return Ok(Expr::Spread(Box::new(self.expr()?)));
        }
        // `step`, `until` and `downTo` are Kotlin SOFT keywords: they are infix
        // functions, not reserved words, so each is also a legal parameter name
        // — and `windowed(size = 2, step = 2)` spells one. The lexer gives them
        // their own tokens for the range forms, so the name is recovered here.
        let soft = match self.peek() {
            Tok::Step => Some("step"),
            Tok::Until => Some("until"),
            Tok::DownTo => Some("downTo"),
            _ => None,
        };
        if let Some(soft) = soft {
            if matches!(self.peek_at(1), Tok::Assign) {
                self.advance(); // the soft keyword
                self.advance(); // `=`
                return Ok(Expr::Named {
                    name: soft.to_string(),
                    value: Box::new(self.expr()?),
                });
            }
        }
        if matches!(self.peek(), Tok::Ident(_)) && matches!(self.peek_at(1), Tok::Assign) {
            let name = self.ident()?;
            self.advance(); // `=`
            return Ok(Expr::Named {
                name,
                value: Box::new(self.expr()?),
            });
        }
        self.expr()
    }

    /// The argument list of a parenthesized call whose callee name is already
    /// consumed, plus an optional trailing lambda.
    fn primary_call(&mut self, name: String, line: u32) -> Result<Expr, String> {
        self.eat(&Tok::LParen)?;
        let mut args = Vec::new();
        while !self.at(&Tok::RParen) {
            args.push(self.call_arg()?);
            if self.at(&Tok::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.eat(&Tok::RParen)?;
        if self.at(&Tok::LBrace) {
            args.push(self.lambda(Some(name.clone()))?);
        }
        Ok(Expr::Call { name, args, line })
    }

    fn if_expr(&mut self) -> Result<IfExpr, String> {
        let line = self.line();
        self.eat(&Tok::If)?;
        self.eat(&Tok::LParen)?;
        let cond = self.expr()?;
        self.eat(&Tok::RParen)?;
        let then = self.branch_body()?;
        let els = if self.at(&Tok::Else) {
            self.advance();
            if self.at(&Tok::If) {
                // `else if` chains as an else-branch holding a single if-stmt.
                let l = self.line();
                Some(vec![Stmt::new(l, StmtKind::If(self.if_expr()?))])
            } else {
                Some(self.branch_body()?)
            }
        } else {
            None
        };
        Ok(IfExpr {
            cond: Box::new(cond),
            then,
            els,
            line,
        })
    }

    /// `try { … } catch (e: T) { … }* [finally { … }]`. Kotlin requires braces on
    /// every part and at least one `catch` or a `finally`.
    fn try_expr(&mut self) -> Result<TryExpr, String> {
        let line = self.line();
        self.eat(&Tok::Try)?;
        let body = self.block()?;
        let mut catches = Vec::new();
        while self.at(&Tok::Catch) {
            self.advance();
            self.eat(&Tok::LParen)?;
            let name = self.ident()?;
            self.eat(&Tok::Colon)?;
            // The caught type is a bare name, possibly qualified
            // (`catch (e: Outer.Boom)`, `catch (e: java.io.IOException)`); a
            // nullable or generic spelling is not valid on a `catch` parameter
            // in Kotlin, so no `type_ref` here.
            let ty = self.qualified_ident()?;
            self.eat(&Tok::RParen)?;
            let cbody = self.block()?;
            catches.push(CatchArm {
                name,
                ty,
                body: cbody,
            });
        }
        // An empty `finally { }` is still a `finally` for the purposes of the
        // “a try needs one or the other” rule, even though it lowers to nothing.
        let mut saw_finally = false;
        let finally_body = if self.at(&Tok::Finally) {
            self.advance();
            saw_finally = true;
            self.block()?
        } else {
            Vec::new()
        };
        if catches.is_empty() && !saw_finally {
            return Err(format!(
                "a `try` needs at least one `catch` or a `finally` (line {line})"
            ));
        }
        Ok(TryExpr {
            body,
            catches,
            finally_body,
            line,
        })
    }

    /// A `when` — subject form `when (x) { … }` or subjectless `when { … }`.
    /// Arms are `guard -> body`, with `guard` either `else`, or one or more
    /// comma-separated conditions.
    fn when_expr(&mut self) -> Result<WhenExpr, String> {
        let outer_cond = std::mem::replace(&mut self.in_subjectless_cond, false);
        let w = self.when_expr_inner();
        self.in_subjectless_cond = outer_cond;
        w
    }

    fn when_expr_inner(&mut self) -> Result<WhenExpr, String> {
        let line = self.line();
        self.eat(&Tok::When)?;
        // `when (val n = subject)` names the subject for the arm bodies; the
        // plain form is the same thing without the name.
        let mut binding = None;
        let subject = if self.at(&Tok::LParen) {
            self.advance();
            if self.at(&Tok::Val) {
                self.advance();
                binding = Some(self.ident()?);
                if self.at(&Tok::Colon) {
                    self.advance();
                    self.type_name()?;
                }
                self.eat(&Tok::Assign)?;
            }
            let e = self.expr()?;
            self.eat(&Tok::RParen)?;
            Some(Box::new(e))
        } else {
            None
        };
        let has_subject = subject.is_some();
        self.eat(&Tok::LBrace)?;
        let mut arms = Vec::new();
        while !self.at(&Tok::RBrace) && !self.at(&Tok::Eof) {
            if self.at(&Tok::Semi) {
                self.advance();
                continue;
            }
            let guard = if self.at(&Tok::Else) {
                self.advance();
                WhenGuard::Else
            } else {
                let mut conds = vec![self.when_cond(has_subject)?];
                while self.at(&Tok::Comma) {
                    self.advance();
                    conds.push(self.when_cond(has_subject)?);
                }
                WhenGuard::Conds(conds)
            };
            self.eat(&Tok::Arrow)?;
            let body = self.branch_body()?;
            arms.push(WhenArm { guard, body });
        }
        self.eat(&Tok::RBrace)?;
        Ok(WhenExpr {
            subject,
            binding,
            arms,
            line,
        })
    }

    /// A single `when` arm condition. In subject form it may be `in range`,
    /// `!in range`, `is Type`, `!is Type`, or an expression (equality against
    /// the subject). In subjectless form it is a boolean expression.
    fn when_cond(&mut self, has_subject: bool) -> Result<WhenCond, String> {
        if has_subject {
            match self.peek() {
                Tok::In => {
                    self.advance();
                    return self.when_range(false);
                }
                Tok::Is => {
                    self.advance();
                    let (ty, _, nullable) = self.is_type()?;
                    return Ok(WhenCond::Is {
                        negated: false,
                        ty,
                        nullable,
                    });
                }
                // `!in` / `!is` — a `!` immediately followed by `in`/`is`.
                Tok::Not if matches!(self.peek_at(1), Tok::In) => {
                    self.advance();
                    self.advance();
                    return self.when_range(true);
                }
                Tok::Not if matches!(self.peek_at(1), Tok::Is) => {
                    self.advance();
                    self.advance();
                    let (ty, _, nullable) = self.is_type()?;
                    return Ok(WhenCond::Is {
                        negated: true,
                        ty,
                        nullable,
                    });
                }
                _ => {}
            }
            return Ok(WhenCond::Expr(self.expr()?));
        }
        self.in_subjectless_cond = true;
        let e = self.expr();
        self.in_subjectless_cond = false;
        Ok(WhenCond::Expr(e?))
    }

    /// The type after `is`/`!is`/`as`: a name, optionally with type arguments
    /// (`List<*>`) and a nullable marker (`String?`).
    ///
    /// The RUNTIME check is by erased class, so an `is` discards the arguments —
    /// matching the JVM, where `is List<String>` can only test that the value is
    /// a `List`. An `as` keeps them: erased or not, they are part of the static
    /// type the cast produces, and that is what decides the width of
    /// `(x as Box<Int>).v * 2000000000`. They are answered alongside the name so
    /// each caller states which it is.
    fn is_type(&mut self) -> Result<(String, Vec<TypeArg>, bool), String> {
        let ty = self.qualified_ident()?;
        let args = self.type_args_list();
        // The `?` is part of the test, not decoration: `null is String?` is
        // true where `null is String` is false, and `null as String?` is null
        // where `null as String` throws. Reported rather than discarded.
        let mut nullable = false;
        if self.at(&Tok::Question) {
            self.advance();
            nullable = true;
        }
        // A `reified` parameter IS testable at run time — that is what the
        // modifier means — so only a plain one is rejected here.
        if self.type_params.contains(&ty) && !self.reified_params.contains(&ty) {
            return Err(format!(
                "a runtime test against the type parameter `{ty}` needs a reified \
                 type argument, which is not supported (line {})",
                self.line()
            ));
        }
        Ok((ty, args, nullable))
    }

    /// The range after `in`/`!in` in a `when` arm — `a..b`, `a until b`, or
    /// `a downTo b`.
    fn when_range(&mut self, negated: bool) -> Result<WhenCond, String> {
        // A literal `a..b` / `until` / `downTo` that ends the condition is the
        // inline range test; anything else — `in xs`, `in 1..9 step 2`,
        // `in "abc"` — is the general `contains` form.
        let at = self.pos;
        if let Ok(Some(c)) = self.when_literal_range(negated) {
            if matches!(self.peek(), Tok::Arrow | Tok::Comma) {
                return Ok(c);
            }
        }
        self.pos = at;
        Ok(WhenCond::In {
            negated,
            container: self.expr()?,
        })
    }

    /// The `a..b` / `a until b` / `a downTo b` form of a `when` `in` arm, or
    /// `None` when the bound is not followed by one of the three.
    fn when_literal_range(&mut self, negated: bool) -> Result<Option<WhenCond>, String> {
        let start = self.range_bound()?;
        let (kind, end) = match self.peek() {
            Tok::DotDot => {
                self.advance();
                (self.range_until_suffix(), self.range_bound()?)
            }
            Tok::Until => {
                self.advance();
                (RangeKind::Until, self.range_bound()?)
            }
            Tok::DownTo => {
                self.advance();
                (RangeKind::DownTo, self.range_bound()?)
            }
            _ => return Ok(None),
        };
        Ok(Some(WhenCond::InRange {
            negated,
            start,
            end,
            kind,
        }))
    }

    /// An `if`/`else`/`when` branch body: either a `{ … }` block or a single
    /// statement. The single form covers a value expression (`if (c) e1 else e2`)
    /// as well as the control-flow forms Kotlin permits there — `break`,
    /// `continue`, `return`, and a nested `when` — which are statements, not
    /// expressions.
    fn branch_body(&mut self) -> Result<Vec<Stmt>, String> {
        if self.at(&Tok::LBrace) {
            self.block()
        } else {
            Ok(vec![self.stmt()?])
        }
    }

    /// Turn lexed [`StrPart`]s into [`StrExpr`]s, sub-parsing each interpolation
    /// fragment as its own expression.
    fn str_parts(&self, parts: &[StrPart]) -> Result<Vec<StrExpr>, String> {
        let mut out = Vec::with_capacity(parts.len());
        for p in parts {
            match p {
                StrPart::Text(t) => out.push(StrExpr::Text(t.clone())),
                StrPart::Expr(src) => {
                    let toks = Lexer::new(src).tokenize()?;
                    let mut sub = Parser {
                        reified_params: Vec::new(),
                        type_params: Vec::new(),
                        class_type_params: Vec::new(),
                        last_fun_sig: None,
                        toks,
                        pos: 0,
                        fn_param_types: Vec::new(),
                        fn_ret_types: Vec::new(),
                        last_type_param: None,
                        last_fn_recv: None,
                        no_trailing_lambda: false,
                        // A string template holds an expression, which can
                        // never declare a class.
                        pending_classes: Vec::new(),
                        ext_setters: Vec::new(),
                        anon_object: None,
                        nested_names: Vec::new(),
                        in_subjectless_cond: false,
                        bodies: Vec::new(),
                        lambdas: Vec::new(),
                        infix_names: self.infix_names.clone(),
                    };
                    let e = sub.expr()?;
                    out.push(StrExpr::Expr(Box::new(e)));
                }
            }
        }
        Ok(out)
    }
}
