```
██╗  ██╗ ██████╗ ████████╗██╗     ██╗███╗   ██╗██████╗ ███████╗
██║ ██╔╝██╔═══██╗╚══██╔══╝██║     ██║████╗  ██║██╔══██╗██╔════╝
█████╔╝ ██║   ██║   ██║   ██║     ██║██╔██╗ ██║██████╔╝███████╗
██╔═██╗ ██║   ██║   ██║   ██║     ██║██║╚██╗██║██╔══██╗╚════██║
██║  ██╗╚██████╔╝   ██║   ███████╗██║██║ ╚████║██║  ██║███████║
╚═╝  ╚═╝ ╚═════╝    ╚═╝   ╚══════╝╚═╝╚═╝  ╚═══╝╚═╝  ╚═╝╚══════╝
```

[![CI](https://github.com/MenkeTechnologies/kotlinrs/actions/workflows/ci.yml/badge.svg)](https://github.com/MenkeTechnologies/kotlinrs/actions/workflows/ci.yml)
![Rust](https://img.shields.io/badge/Rust-2021-05d9e8?style=flat-square)
[![Docs](https://img.shields.io/badge/docs-online-blue.svg)](https://menketechnologies.github.io/kotlinrs/)
![license](https://img.shields.io/badge/license-MIT-ff2a6d?style=flat-square)
![status](https://img.shields.io/badge/status-active%20%C2%B7%20in%20development-9b5de5?style=flat-square)

### `[KOTLIN, COMPILED TO BYTECODE — JIT-COMPILED, NO JVM]`

> *"The JVM warms up. kotlinrs compiles and runs."*

**Kotlin in Rust** — a compiled Kotlin runtime, hosted on the
[`fusevm`](https://github.com/MenkeTechnologies/fusevm) bytecode VM with a
three-tier Cranelift JIT.
No JVM, no `kotlinc`, no `.class` files.

### [`Read the Docs`](https://menketechnologies.github.io/kotlinrs/) &middot; [`Engineering Report`](https://menketechnologies.github.io/kotlinrs/report.html)

---

## Table of Contents

- [\[0x00\] Overview](#0x00-overview)
- [\[0x01\] Install](#0x01-install)
- [\[0x02\] Usage](#0x02-usage)
- [\[0x03\] Language Features](#0x03-language-features)
- [\[0x04\] Command-Line Flags](#0x04-command-line-flags)
- [\[0x04a\] Embedding](#0x04a-embedding)
- [\[0x05\] Architecture](#0x05-architecture)
- [\[0x06\] Status & Roadmap](#0x06-status--roadmap)
- [\[0xFF\] License](#0xff-license)

---

## [0x00] OVERVIEW

The reference Kotlin toolchain compiles to JVM bytecode and runs on a warm-up
JIT inside the JVM. `kotlinrs` lexes and parses Kotlin to an AST, lowers it to
`fusevm` bytecode, and runs it on a compiled VM with a Cranelift JIT — no JVM in
the loop. kotlinrs carries no VM or JIT of its own. Highlights:

- **Compiled, not tree-walked** — arithmetic, comparison, and control flow lower
  to native fusevm ops so the JIT can block- and trace-compile hot loops.
- **fusevm-hosted** — no local `vm.rs` / `jit.rs`; the shared fusevm engine.
- **Native locals & calls** — `val`/`var` bindings compile to frame slots and
  `fun` calls to fusevm's native `Op::Call` sub-dispatch, with real recursion.
- **Kotlin-faithful boundaries** — a small extension handler supplies the
  behaviors the language-agnostic VM can't: Kotlin `toString()` for
  `Boolean`/`Double`, truncating integer `/` and `%` with an
  `ArithmeticException` on a zero divisor, the object heap behind classes /
  collections / lambdas, and the in-flight exception a VM with no unwind opcode
  cannot carry itself.

`kotlinrs` is an **M0 scaffold**: a genuinely running Kotlin subset (below), not
a stub. See the roadmap for what is next.

## [0x01] INSTALL

```sh
git clone https://github.com/MenkeTechnologies/kotlinrs
cd kotlinrs
cargo build --release
# the binary is target/release/kotlin
```

Requires a stable Rust toolchain. The language itself depends on `fusevm`
(which pulls Cranelift for the JIT) and `fancy-regex` (`kotlin.text.Regex`);
`lsp-server`, `lsp-types`, `serde`, `serde_json` and `libc` back the editor
servers in `src/lsp.rs` and `src/dap.rs`. Everything else is std.

## [0x02] USAGE

```sh
# run a file
kotlin examples/fizzbuzz.kt

# one-liner (wrapped in `fun main` automatically)
kotlin -e 'println("2 + 2 = ${2 + 2}")'

# introspection
kotlin --dump-tokens   examples/hello.kt
kotlin --dump-ast      examples/hello.kt
kotlin --dump-bytecode examples/hello.kt
```

```kotlin
// examples/fib.kt
fun fib(n: Int): Int {
    return if (n < 2) n else fib(n - 1) + fib(n - 2)
}

fun main() {
    for (i in 0..10) {
        println("fib($i) = ${fib(i)}")
    }
}
```

## [0x03] LANGUAGE FEATURES

The M0 subset, all lowered to fusevm bytecode and exercised by the test suite:

- **Types** — `Int`/`Long` (`i64`), `Double` (`f64`), `Float` (32-bit: the
  arithmetic rounds once at single precision and the display is
  `Float.toString`), `Boolean`,
  `Char` (a distinct runtime type — see below), `String`, `Unit`; annotations
  optional (including nullable `T?`), coarsely inferred otherwise.
- **`Byte` / `Short`** — static types of their own that box to their own class
  in an erased position (a collection element, an `Any` binding, a lambda
  result), so `x is Byte` and `x is Int` differ, `1.toByte() as Any` equals no
  `1`, and overloads, extensions and `javaClass` see the type. Every operator
  promotes both to `Int`; `toByte()`/`toShort()`, `inc()`/`dec()` and `b++`
  narrow back, and an integer literal initializes one only when it fits.
- **No implicit number conversion** — a numeric declaration, assignment or
  argument takes only its own type (`val l: Long = x` for an `Int` `x`, `b += 1`
  on a `Byte`, `f(x)` into a `Byte` parameter are refused with `kotlinc`'s
  messages); an integer literal adopts any integral type it fits.
- **Unsigned integers** — `UByte`/`UShort`/`UInt`/`ULong`, each a runtime type
  of its own (a heap box holding the value's bits), so `x is UInt` and `x is
  Int` differ and `1u != 1`. `u`/`U` literals with an optional `L` (`7uL`;
  decimal, hex or binary; a literal too wide for `UInt` is a `ULong`), typed by
  a declared `UByte`/`UShort`/`ULong` binding or parameter; arithmetic that
  wraps at the type's width, unsigned `/`, `%` and ordering, `UByte`/`UShort`
  arithmetic answering `UInt`; `and`/`or`/`xor`/`inv`/`shl`/`shr`, `inc`/`dec`
  (`i++`), `coerceIn`/`AtLeast`/`AtMost`, the bit counts, `toString(radix)`;
  `toInt`/`toLong`/… and `toUInt`/`toULong`/… both ways (a `Double` saturates),
  `String.toUInt()`/`toUIntOrNull()` with a radix; `MIN_VALUE`/`MAX_VALUE`/
  `SIZE_BITS`/`SIZE_BYTES`; `UIntRange`/`ULongRange` (`1u..5u`, `until`,
  `downTo`, `step`, `in`, `for`); `uintArrayOf`/`UIntArray(n)` and siblings;
  `sum()`; and `equals`/`hashCode` as the JVM's value classes define them.
- **Declarations** — top-level `fun` with typed parameters and return type,
  block bodies **and** single-expression bodies (`fun f(...) = expr`);
  `val`/`var` locals (`val` reassignment is a compile error, matching Kotlin);
  `fun main()` entry (with or without `args`).
- **Expressions** — `+ - * / %`, unary `-`/`!`, comparisons `== != < > <= >=`,
  short-circuit `&&`/`||`, parentheses. `Int/Int` truncates toward zero;
  `Double` division is IEEE. The bitwise operations are Kotlin's infix member
  functions — `and`, `or`, `xor`, `shl`, `shr`, `ushr` and `inv()`.
- **Literals** — decimal, hexadecimal (`0xFF`) and binary (`0b1010`) integers,
  each accepting `_` separators and an `L` suffix; floating literals with an
  `f`/`F` suffix, rounded to 32 bits at the literal; and the companion constants
  `Int.MAX_VALUE`/`MIN_VALUE` (likewise `Long`/`Short`/`Byte`),
  `Double`/`Float` `MAX_VALUE`/`MIN_VALUE` and `POSITIVE_INFINITY`/
  `NEGATIVE_INFINITY`/`NaN`, and `SIZE_BITS`/`SIZE_BYTES` on every primitive.
- **Strings** — literals with `\n`/`\t`/`\\`/`\"`/`\$` escapes and `$name` /
  `${expr}` templates; `+` concatenates when either side is a `String`.
  Raw `"""…"""` strings take no escapes, span lines and keep their templates;
  `trimIndent`, `trimMargin`, `replaceIndent`, `replaceIndentByMargin` and
  `prependIndent` are ports of the stdlib's `Indent.kt`, and `lines()` splits at `\r\n`, `\n`
  and a lone `\r`.
- **Call arguments** — positional and named (`f(count = 3)`, `p.copy(y = 2)`)
  for user functions, constructors and the `data class` `copy`, with Kotlin's
  rules enforced: positional arguments come first and each name binds a distinct
  parameter exactly once. `copy` reaches a receiver whose class is only known at
  RUN time as well — `xs.map { it.copy(y = 5) }`, `xs[0].copy(9)` — by switching
  on the runtime class tag over the program's `data class`es, because `copy` is
  generated rather than declared and so belongs to no candidate set. Each arm
  binds the names against its own parameter list and calls that class's PRIMARY
  CONSTRUCTOR, which is what Kotlin's generated `copy` does: an `init` block, a
  body property and a `: Super(…)` header all re-run on the copy.
- **`Char`** — a runtime type of its own, not an `Int` in disguise, so it stays
  a character in *every* position, including the ones where the compiler can see
  no type: `println(listOf('a'))` is `[a]`, a `Map` key prints as `{a=1}`, and
  `x is Char` and `x is Int` answer differently. `'A'` literals (with
  `\n`/`\t`/`\uXXXX`/… escapes); Kotlin's `Char` operators — `'A' + 1` → `Char`,
  `'D' - 'A'` → `Int`, ordering and `==` by code unit — which hold inside a
  lambda (`listOf('a').map { it + 1 }` is `[b]`) as well as in typed code;
  `.code` (→ `Int`) and `Int.toChar()` (→ `Char`); `s[i]` and `for (c in s)`
  (both indexed by UTF-16 code unit, an out-of-range index a
  `StringIndexOutOfBoundsException`); `CharRange` (`'a'..'e'`, `step`, `downTo`,
  `reversed()`, `in`, iteration, and the `a..e` printed form); and the members
  `isDigit`/`isLetter`/`isLetterOrDigit`/`isWhitespace`/`isUpperCase`/
  `isLowerCase`/`uppercaseChar`/`lowercaseChar`/`uppercase`/`lowercase`/
  `titlecaseChar`/`titlecase`/`digitToInt`/`compareTo`/`equals`/`hashCode`/
  `toString`. All six case members are the JVM's SIMPLE mappings, which are not
  Rust's full ones: `'ᾀ'.uppercaseChar()` is `'ᾈ'` (the full uppercase expands
  to `"ἈΙ"`), `'İ'.lowercaseChar()` is `'i'` (the full lowercase expands to `i`
  and a combining dot), and a surrogate half maps to itself. `titlecaseChar` is
  that uppercase except for the two families Unicode gives a titlecase form of
  their own — the four Latin digraphs (`ǳ` titlecases to `ǲ`, where it
  uppercases to `Ǳ`) and Georgian Mkhedruli, which has no titlecase mapping at
  all. `titlecase()` is the STRING mapping, so where the full uppercase expands
  it is that uppercase with everything past its first character lowercased again
  — `'ß'.titlecase()` is `"Ss"`, not `"SS"`. `Char.equals(other, ignoreCase)`
  folds both to `lowercaseChar(uppercaseChar(c))`, which is why `'ϑ'` and `'ϴ'`
  are equal under it. `Char.MIN_VALUE`/`MAX_VALUE`
  bound the UTF-16 code unit, so the top is `￿` and not the highest code
  point.
- **User `infix fun`s** — `a name b` for any `infix fun` the program declares
  (member or extension, declared before or after the use), on the left
  operand's line as Kotlin's grammar requires.
- **Lazy sequences** — `sequence { yield(…) }` is a real coroutine: the block
  SUSPENDS at every `yield`, its frames and operand stack are parked off the VM
  and put back on the next pull, so `sequence { while (true) yield(i++) }
  .take(5)` terminates. `yieldAll`, `generateSequence`, and the `map`/`filter`/
  `take`/`drop`/`takeWhile`/`dropWhile`/`onEach` pipeline over either source,
  each element carried through to the terminal before the next is pulled.
  The seedless `generateSequence { … }` asks its function for every element
  and, like any `constrainOnce()` sequence, refuses a second traversal
  through any pipeline built on it; `emptySequence()` and `s.lineSequence()`
  are the empty and the line-split sequences.
  A `for` loop over a lazy source and `seq.iterator()` pull ONE element per
  pass, so the block's side effects interleave with the loop body's; a header
  the compiler cannot prove indexable takes that pull-based walk.
- **`java.util.stream` pipelines** — `coll.stream()`, `Stream.of(…)` and
  `IntStream.range`/`rangeClosed` lower onto the lazy sequence, which evaluates
  the same way: `filter`, `map`, the `mapTo…`/`boxed` conversions, `flatMap`,
  `sorted`, `distinct`, `limit`, `skip`, `peek`, and the terminals `forEach`,
  `count`, `sum`, `toList`, `anyMatch`/`allMatch`/`noneMatch`,
  `reduce(identity, op)` and `collect(Collectors.toList()/toSet()/joining(…))`.
  `count()` over a pipeline the JDK keeps `SIZED` answers without running its
  stages, as JDK 21 does.
  `DoubleStream.sum()` is the JDK's compensated summation. The terminals that
  answer an `Optional` (`findFirst`, `max`, `min`, `average`, one-argument
  `reduce`) are refused at compile time.
- **Reified generics** — `inline fun <reified T>` with `T::class`, `x is T` and
  `x as T`, including from inside a lambda in the body and with one reified
  parameter passed on to another.
- **Delegated properties** — `by lazy`, a user delegate declaring
  `operator fun getValue`/`setValue` (on a class, top-level or local
  property, handed the property's `KProperty` so `property.name` reads), and
  `Delegates.observable`/`vetoable`/`notNull` (under `import
  kotlin.properties.Delegates`, or spelled `kotlin.properties.Delegates`) on a
  class, top-level or local property, and a `Map`/`MutableMap` as a delegate (`val name: String by m`).
- **Property accessors with a backing field** — `var x = 0 get() = … set(v)
  { field = … }` on a class property, `field` included; a bodyless `private
  set` is accepted. The accessors compile as methods of the owner and the
  property as a delegated one over a holder for the field. A `return` inside a
  custom setter is refused.
- **Object expressions** — `object : T { … }` (and a bare `object { … }`)
  builds a fresh instance of an anonymous class per evaluation. It closes over
  the enclosing function's locals as a lambda does: each captured name is a
  hidden constructor property, and a `var` written on either side is shared
  through one heap cell. A LOCAL class (`open`, `abstract` and `data` ones
  included) captures the same way: its captures travel as named hidden
  constructor arguments, through its secondary constructors and through a
  local subclass's super call, and a local `fun` it calls is passed as a
  callable reference.
- **`typealias`** — plain and generic (`typealias Pred<T> = (T) -> Boolean`),
  expanded where it is written, constructor calls included.
- **`fun interface`** — the SAM constructor `P { … }`, and a lambda or
  function reference passed where a `P` is expected, both convert to an
  instance whose single abstract member calls the lambda.
- **Operator extensions** — `operator fun Node.plus(o: Node)` (and the other
  arithmetic conventions and `compareTo`) on a user class, and on `String` for
  a convention `String` does not declare (`"ab" * 3`).
- **`ArrayDeque`** — `addFirst`/`addLast`/`removeFirst`/`removeLast` and the
  `OrNull` pair over a mutable list, with the deque's own fault wording
  (`ArrayDeque is empty.`, `index: 5, size: 2`).
  Under `import java.util.ArrayDeque` the `Deque` members work too (`offer…`/`push`/
  `poll…`/`pop`/`peek…`/`element`, the throwing ones with the JDK's messageless
  `NoSuchElementException`). `java.util.Objects` supplies `hash`, `equals`,
  `isNull`, `nonNull` and one-argument `requireNonNull`.
- **`java.util.PriorityQueue`** — under `import java.util.PriorityQueue` (or
  `java.util.*`, or written qualified): natural order, a comparator lambda or
  `compareBy` chain, or a source collection; `add`/`offer`/`addAll`,
  `poll`/`remove()`/`peek`/`element`, `remove(x)`. The JDK's sift and heapify
  are ported, so iterating or printing one shows the JVM's heap order.
- **`java.util.LinkedList`** — empty or copied from a collection, imported or
  written qualified: every `MutableList` member, plus the `Deque` members
  (`offer…`/`push`/`poll…`/`pop`/`peek…`/`element`/`remove()`/`getFirst`/
  `getLast`) with the JDK's messageless `NoSuchElementException`, and its own
  index fault `Index: 5, Size: 3`.
- **`java.math.BigInteger`** — under `import java.math.BigInteger` (or
  `java.math.*`, an alias, or written qualified): the string and radix
  constructors with the JDK's grouping and `NumberFormatException` wording,
  `valueOf`, `ZERO`/`ONE`/`TWO`/`TEN`, Kotlin's `toBigInteger`/
  `toBigIntegerOrNull` and operators (`+ - * / %`, unary `-`, `++`, `and`/`or`/
  `xor`/`inv`/`shl`/`shr`, comparisons), the arithmetic, modular, bitwise and
  conversion members (`mod`, `modPow`, `modInverse`, `gcd`, `pow`, `sqrt`,
  `divideAndRemainder`, `testBit`, `bitLength`, `toString(radix)`, `toInt`,
  `toLong`, `intValueExact`, …) with the JDK's `ArithmeticException` messages,
  `hashCode`, and the `BigInteger` overload of `sumOf`. `isProbablePrime` is
  Miller–Rabin over fixed bases, exact below 3.3·10²⁴. `BigDecimal` is not
  implemented.
- **`lateinit var`** — a class property, top-level property, or local with no
  initializer whose read before the first write (through the instance, in a
  member, in an `init` block, or from a lambda or local `fun`) is
  `kotlin.UninitializedPropertyAccessException`, and `this::p.isInitialized` /
  `::top.isInitialized`.
- **`kotlin.text.Regex`** — on the `fancy-regex` engine (look-around,
  back-references, named groups): `find`/`findAll`/`matchEntire`/`matches`/
  `containsMatchIn`, `replace`/`replaceFirst` with `Matcher.appendReplacement`
  group references or a transform lambda, `split`, `MatchResult` (`value`,
  `range`, `groupValues`, `groups`, `destructured`, `next()`), and the `String`
  members that take a `Regex`. `RegexOption` (constant arguments: a single option or a `setOf`/`listOf` of them) folds into inline flags; `Regex.escape` is modelled.
  A pattern `Pattern` refuses raises `PatternSyntaxException` with `Pattern`'s
  description, index and caret for the common syntax errors.
- **Sorted collections with a comparator** — `sortedSetOf(cmp, …)`,
  `sortedMapOf(cmp, …)`, `TreeSet(cmp)`, `TreeMap(cmp)` order by the comparator
  and identify elements by it, as `java.util.TreeMap` does.
  The `NavigableMap`/`NavigableSet` members are ported from `TreeMap`/`TreeSet`:
  `firstKey`/`lastKey`, `first`/`lastEntry`, `pollFirst`/`Last(Entry)`,
  `floor`/`ceiling`/`higher`/`lower` (`Key`/`Entry` forms on a map),
  `head`/`tail`/`subMap` and `…Set` with their inclusive flags,
  `descendingMap`/`Set`/`KeySet` and `navigableKeySet`. A `java.util.` qualified
  constructor spelling reaches the same classes.
- **`kotlin.random`** — `Random(seed)` is the stdlib's `XorWowRandom`, so a
  seeded program draws the reference's exact numbers through every `next…`
  member; `Random.Default` backs the unseeded forms.
- **Class objects** — `x::class` and `Type::class` (a `KClass`, with
  `.simpleName`, `.qualifiedName` and `.java`) and `x.javaClass` (a
  `java.lang.Class`, with `.name` and `.simpleName`). A receiver whose STATIC
  type is a primitive answers the primitive class, which is the one thing the
  runtime value cannot decide: `1.javaClass` is `int` where a `val x: Any = 1`
  answers `java.lang.Integer`. A collection answers the JVM class its builder
  actually produced — `setOf(1)` is a `java.util.Collections$SingletonSet`,
  `setOf(1, 2)` a `LinkedHashSet`, `hashSetOf` a `HashSet` and `sortedSetOf` a
  `TreeSet`.
- **Member access** — chainable postfix `.`: `String.length`,
  `.uppercase()`/`.lowercase()`, `.trim()`/`.trimStart()`/`.trimEnd()` — each in
  all three overloads, the no-argument whitespace one, the vararg `Char` SET
  (`"xxhixx".trimStart('x')` is `hixx`) and the predicate —
  `.isEmpty()`/`.isNotEmpty()`, `.split()` (one delimiter or several, with the
  named `limit` that caps the parts and leaves the last one unsplit),
  `.lines()`, `.reversed()`, `.take()`/`.drop()`, `.first()`/`.last()`,
  `.padStart()`/`.padEnd()`, `.substringBefore()`/`.substringAfter()` and their
  `…Last` pair (all four taking the `missingDelimiterValue` that defaults to the
  whole receiver, and the `…Last` two searching from Kotlin's `lastIndex` rather
  than from the length, which shows for an empty delimiter),
  `.capitalize()`/`.decapitalize()`/`.replaceFirstChar { }`,
  `.ifEmpty { }`/`.ifBlank { }`,
  `.substring(range)`, `.replaceRange()`/`.removeRange()` (index pair or
  `IntRange`, with the stdlib's own faults), `.contentEquals()` against a
  `String` or a `StringBuilder`,
  `.removePrefix()`/`.removeSuffix()`/`.removeSurrounding()`, `.toCharArray()`,
  `.replaceFirst()`, `.regionMatches()`,
  `.commonPrefixWith()`/`.commonSuffixWith()`,
  `.indexOfAny()`/`.lastIndexOfAny()`/`.findAnyOf()`/`.findLastAnyOf()`,
  `.takeLastWhile { }`/`.dropLastWhile { }`,
  the searching members in their overloaded spellings —
  `.indexOf(s, startIndex)`, `.lastIndexOf(s, startIndex)` (whose default
  `startIndex` is Kotlin's `lastIndex`, not Java's `length`, which shows for an
  empty needle), and `.startsWith(prefix, startIndex)` —
  `.compareTo()` (the JVM's code-unit difference, not a clamped sign) and
  the `ignoreCase` overload of every member that has one —
  `indexOf`/`lastIndexOf`/`startsWith`/`endsWith`/`contains`/`replace`/
  `replaceFirst`/`split`/`equals`/`compareTo`/`regionMatches`/
  `commonPrefixWith`/`commonSuffixWith`/`indexOfAny`, positionally or by name.
  The flag is not a comparison of two lowercased strings: it folds each
  CHARACTER to `lowercaseChar(uppercaseChar(c))`, so `"İ"` matches `"i"` and
  `"ϑ"` matches `"ϴ"`, and positions stay UTF-16 offsets throughout.
  `compareTo(other, ignoreCase)` is the JVM's `CASE_INSENSITIVE_ORDER`, which
  compares code points bounded by the shorter receiver's UTF-16 length. The
   parses `.toInt()`/`.toLong()`/`.toByte()`/`.toShort()`/`.toDouble()` and
   their `…OrNull` forms — each bounded by the width it parses into, so
   `"300".toByte()` is a `NumberFormatException` and not `44`, and each taking
   an optional radix whose own `2..36` check is an `IllegalArgumentException`
   that even the `…OrNull` forms raise — and
  `.format(args…)` — the `java.util.Formatter` conversions `%d %s %f %e %g %a %h %x %X
  %o %c %b %%` with the `-`/`0`/`+`/space/`,`/`(`/`#` flags (`%e`/`%g` round HALF_UP over the shortest decimal form like `%f`; `%a` takes no precision), a width and a precision,
  where `%f` rounds HALF_UP over the value's shortest decimal form exactly as
  the JVM does (so `"%.0f".format(2.5)` is `3`, not `2`). The `,` grouping flag
  separates the integer part in threes and reaches `%d` and `%f` only —
  `"%,d".format(1234567)` is `1,234,567` and `"%,015d"` of the same is
  `0000001,234,567`, while `%,e`/`%,x`/`%,o`/`%,s`/`%,b` are each a
  `FormatFlagsConversionMismatchException` as on the JVM rather than a silently
  ignored flag. A specifier may name its argument — `%2$s` by position,
  `%<s` for the one the previous specifier used — without moving the ordinary
  index, so `"%2$s %s"` is the second argument and then the first; `%0$s` and
  an index past `Int.MAX_VALUE` are `IllegalFormatArgumentIndexException`, and
  `<` on `%n`/`%%` is `IllegalFormatFlagsException`. Numerically,
  `.coerceIn()`/`.coerceAtLeast()`/`.coerceAtMost()`, `.pow()`,
  `.absoluteValue`, `.roundToInt()`, `.mod()`/`.floorDiv()` (which round toward negative
  infinity, narrowed to `Int` for an `Int` receiver; `Double.mod` takes the divisor's sign), the IEEE classifiers
  `.isNaN()`/`.isInfinite()`/`.isFinite()`, the `kotlin.math` IEEE neighbours
  `.withSign()`/`.nextUp()`/`.nextDown()`/`.nextTowards()`/`.ulp` (stepping
  through the receiver's own width, so `1f.nextUp()` is `1.0000001`), and the
  unsigned 32-bit renderers
  `Integer.toBinaryString`/`toHexString`/`toOctalString` — which differ from
  `toString(radix)` only for a negative value (`Integer.toHexString(-1)` is
  `ffffffff` where `(-1).toString(2)` is `-1`); plus `Char.code`,
  `Int.toChar()`, and `Any.toString()`.
  `toBits()`/`toRawBits()` and `Double.fromBits`/`Float.fromBits` read the
  IEEE pattern at the static width; the `Integer`/`java.lang.Long` statics
  with no Kotlin member (`reverse`, `reverseBytes`, `signum`, the unsigned
  `toUnsignedString`/`divideUnsigned`/`remainderUnsigned`/`compareUnsigned`)
  and the `java.lang.Double`/`Float` statics (`compare`, `isNaN`, `toString`,
  …) are host members on the argument.
- **Classes** — `class C(val x: Int, var y: Int) { fun m() {…} }`: primary-
  constructor properties (`val`/`var`), plain constructor parameters (a
  parameter with no `val`/`var` is forwarded, not stored), instance methods
  (dispatched as native fusevm `Op::Call`s with an implicit `this`), property
  get/set (`p.x`, `p.y = …`), and implicit-`this` member access inside methods.
  `val`-property reassignment is a compile error.
  Properties may also be declared in the class **body**
  (`class C(val a: Int) { var c = 0; val d = a * 2 }`): each initializer runs per
  instance, after the superclass constructor and in declaration order, and may
  name a constructor parameter or an earlier body property. A `data class`'s
  generated members deliberately do not see them — Kotlin derives
  `toString`/`equals`/`hashCode`/`componentN` from the primary constructor alone,
  so `data class D(val a: Int) { val b = 2 }` prints `D(a=1)` while `D(1).b`
  still reads `2`.
  A body property may also leave its initializer to an `init` block (`val b:
  Int` then `init { b = a * 2 }`); the constructor may write it there even as a
  `val`, and nothing else may.
  Property initializers and `init` blocks run over a REAL instance: the whole
  object — every field of every class up the chain, at its zero value — is
  allocated first and the constructors then run over it, superclass first. So a
  member may be called from an initializer, and a superclass initializer's virtual
  call reaches the subclass's override, which reads the subclass's own fields at
  their zero values, as on the JVM. A class whose chain holds a throwable, an
  enum or an object expression keeps the older build-then-extend lowering.
  An `object` is built on FIRST USE (only one of literal constants is built up
  front, which no program can tell apart), and a companion with the first
  construction of its owner. An initializer that throws an `Exception` surfaces
  as `ExceptionInInitializerError` at that access, and every later access as
  `NoClassDefFoundError: Could not initialize class …`, as on the JVM.
  A **`companion object`** (one per class, named or not) is hoisted to a
  singleton reached through the class name — `C.K`, `C.of(…)` — and, from inside
  the class, with no qualifier at all; a companion `var` is assigned through
  the same spellings (`C.count = 5`, `count++` inside `init`). An extension on a
  companion —
  `fun C.Companion.f()`, `val String.Companion.x`, `fun Int.Companion.g()` — is
  called on the type name (`C.f()`, `String.x`), with a user class's companion as
  `this`.
  A property may be **computed** instead of stored — `val label: String get() =
  "$name($code)"`, with an `= expr` or a block getter. The type may be left to the
  getter (`val size get() = items.size`). It has no backing field,
  so it runs on every read, and it dispatches virtually like any other member,
  which is what lets an implementor satisfy a declared property that way.
  A property may also be **declared without storage**: `val name: String` in an
  `interface`, or `abstract val` in a class. The declaration reserves the name
  and type — so a receiver of that type reads it, and an inherited default
  method's body may name it — while the implementor supplies the storage, with
  either `override val name: String` in its constructor or a getter.
- **`enum class`** — `enum class Color(val rgb: Int) { RED(0xFF0000), GREEN(…);
  fun hex() = … }`. Constants are singletons carrying `name` and `ordinal`, with
  `Color.values()` (a fresh array per call, as on the JVM), `Color.entries`, and
  `Color.valueOf(s)` — which throws `IllegalArgumentException("No enum constant
  Color.X")` for an unknown name, with the JVM's exact message. An enum's
  `toString()` is its constant's name, its equality is identity (so a `when (c)`
  arm and a `Set`/`Map` behave), and it is `Comparable` by *declaration* order,
  so `sorted()` restores the order the constants were written in and
  `compareTo` answers the ordinal difference the JVM's does. A constant may
  carry its own **body** (`PLUS("+") { override fun apply(a, b) = a + b }`),
  which makes it an anonymous subclass — the shape that lets the enum declare an
  `abstract fun` each constant implements. An enum may implement an interface
  and declare a `companion object` of its own.
- **Inheritance** — `open class`/`abstract class`/`sealed class`/`interface`,
  the `: Super(args), Iface1, Iface2` supertype list, `override`, `abstract`
  members with no body, interface members *with* a default body, and
  `super.m()` — plus the qualified `super<T>.m()`, which names *which* supertype
  to run and is what Kotlin requires when two of them implement `m`
  (`super<Left>.pick() + super<Right>.pick()`); a `T` that is not a direct
  supertype, or that does not implement `m`, is a compile error, as in Kotlin.
  Dispatch is **virtual**: a call resolves
  against the receiver's *runtime* class, so `val a: Animal = Dog(…)` runs
  `Dog`'s override, and a base-class method calling an overridden one lands in
  the override too. Fields are flattened base-most first and a subclass's
  constructor chains to its superclass's, so `class Dog(name: String) :
  Animal(name)` forwards. `is` is a full expression (`x is Dog`, `x !is Cat`),
  not only a `when` arm, and it answers for every level of the hierarchy —
  including an `interface`.
  After `if (a is Dog)` or an `is Dog ->` arm, a member only `Dog` declares
  (`a.fetch()` with `a: Animal` or `a: Any`) resolves against the subtypes that
  declare it.
  A user class may extend a **built-in throwable** (`class ParseError(m: String)
  : IllegalArgumentException(m)`): it carries `.message`, is claimed by
  `catch (e: IllegalArgumentException)` / `catch (e: Exception)` on the real
  hierarchy, and prints as `ParseError: m` rather than the identity form.
  A `toString()` override is honoured wherever a value is rendered — `println(x)`,
  a template, `x.toString()`, and *inside* a printed `List`/`Map`/`Pair` or a
  `joinToString`.
  A single-implementation call stays a direct `Op::Call`; only a genuinely
  polymorphic site pays for a runtime class-tag test, and a program with no
  supertype anywhere emits the bytecode it did before.
- **`data class`** — auto-generated `equals`/`hashCode` (structural),
  `toString()` (`C(x=1, y=2)`), `copy(...)` (positional overrides), and
  `componentN`, so `val (a, b) = p` destructures. `==` on a data class /
  collection is structural. A `data class` **may inherit stored properties**
  (`data class Leaf(val v: Int) : Node(1)`): Kotlin derives the members from the
  primary constructor *alone*, so the inherited field is readable (`leaf.depth`)
  but is not part of `toString`/`equals`/`hashCode`/`componentN`, and `copy`
  calls the primary constructor — re-running the `: Super(args)` header, which
  is what makes `data class W(val s: String) : Base(s.length)` recompute its base
  field on a copy rather than carry the old one over.
  An ARRAY-typed property renders and hashes by CONTENT (`Arrays.toString`,
  `Arrays.hashCode`, as the generated members do) and compares by identity,
  so `data class Q(val a: IntArray)` prints `Q(a=[1, 2])`; a property of any
  other declared type holding an array keeps the array's identity form.

  `hashCode()` follows the **JVM contract exactly**, so the number a program
  prints matches the reference toolchain rather than merely being consistent
  within a run: `Int` hashes to itself and `Long` folds its two halves
  (`(-1).hashCode()` is `-1`, `(-1L).hashCode()` is `0` — the width the compiler
  saw travels with the call, and a `data class`'s `Long` field is recorded in its
  class metadata), `Double` folds `doubleToLongBits`, `Boolean` is `1231`/`1237`,
  `String` is the `31`-polynomial over UTF-16 units, a `List` folds `31`, a `Set`
  and a `Map` SUM (so insertion order cannot matter), a `Map.Entry` is
  `key xor value`, an `IntRange` is `31 * first + last` (a `LongRange` folds each
  end through `Long.hashCode` first) and an `IntProgression`
  folds that once more before adding its step, `31 * (31 * first + last) + step`
  (so `(1..5).hashCode()` is `36` and `(1..9 step 2).hashCode()` is `1242`, not
  `42`). The identity-hashed kinds — a non-`data` class instance, an
  array, a lambda — answer their heap handle, which is what the JVM does too
  (and is why no such value is fuzzed or frozen).
- **`Map.Entry`** — a distinct type from `Pair`, because all three observable
  members differ: an entry renders `k=v` where a pair renders `(k, v)`, its hash
  is `key xor value` where a pair folds like the `data class` it is, and
  `mapOf(1 to "a").entries.first() == (1 to "a")` is `false`. `toPair()` converts one. `keys` and
  `entries` are `Set`s, so their hash sums and their equality ignores order;
  `values` is a plain `Collection`, whose `equals`/`hashCode` the JVM leaves as
  identity.
- **Nested declarations** — a `class`, `data class`, `object`, `interface`,
  `enum class` or `value class` written inside another class's body, which is
  how the sealed idiom is spelled:
  `sealed class Sd { data class Circ(val r: Int) : Sd(); object Empty : Sd() }`.
  A nested declaration has no outer-instance reference, so it is hoisted to the
  top level under the JVM's own binary name, `Owner$Nested` — the name the
  reference toolchain prints for the identity and throwable forms
  (`Sd$Empty@1b6d`, `Outer$Boom: bad`), while a `data class`'s generated
  `toString` names it simply (`Circ(r=2)`). Nesting deeper qualifies again
  (`A.B.C`). The name is reached by both spellings Kotlin allows: qualified
  from outside the owner (`Sd.Circ(2)`, `is Sd.Circ`, `catch (e: Outer.Boom)`,
  `val x: A.B.C`) and bare from inside it, where the lookup walks outward from
  the enclosing declaration — so two owners nesting the same simple name each
  see their own, exactly as in Kotlin. An `inner class` is hoisted the same
  way with the enclosing instance as a hidden first constructor property: it
  is constructed on an instance (`outer.In(…)`, or a bare `In(…)` from inside
  the outer class, which passes `this`), reads and writes the outer class's
  members unqualified — from its methods, its lambdas and its property
  initializers alike — and names the outer instance `this@Outer`. Only a plain
  `inner class` with a primary constructor is accepted; an `inner data class`
  or one with only secondary constructors is refused. A bare name written OUTSIDE every owner also
  resolves when exactly one nested class answers to it, which is wider than
  Kotlin — the qualified spelling is the one that always means what it says.
- **`object`** — singleton declarations with `val`/`var` properties and methods,
  built once and reachable by name (`Counter.inc()`). An `object` may
  declare supertypes (`object Registry : Greeter`), which its own methods and
  `is` checks answer for.
- **Collections** — `listOf`/`mutableListOf`, `setOf`/`mutableSetOf`, and
  `mapOf`/`mutableMapOf` (with `k to v` `Pair`s), indexing `xs[i]` / `m[k]` (and
  indexed assignment), `.size`, `.indices`/`.lastIndex` (on a `String` and an
  array too), `.add`/`.remove`/`.get`/`.contains`/`.indexOf`/
  `.sum` on lists, `.containsKey`/`.keys`/`.values`/`.entries`/`.put` on maps.
  `List`s, `Set`s, arrays, and ranges share one sequence-member table:
  `.count()`, `.first()`/`.last()`, `.max()`/`.min()`, `.average()`,
  `.toList()`/`.toSet()`, `.distinct()`, `.sorted()`/`.sortedDescending()`,
  `.take(n)`/`.drop(n)` (both clamp rather than fault), `.flatten()`,
  `.zip(other)`, `.chunked(n)`/`.windowed(n, step, partialWindows)`,
  `.subList(from, to)`, `.slice(indices)`, `.iterator()` (`hasNext`/`next`,
  which walks a `String`'s characters and a `Map`'s entries as well),
  `.union`/`.intersect`/`.subtract` — in the infix spelling (`a union b`) as
  well as the method one, the infix form reading only when it is on the same
  line as its left operand, exactly as Kotlin's grammar admits it —
  as are `zip`, `contentEquals` and `String.matches(Regex)`, the other stdlib
  infix extensions —
  `.joinToString(sep, prefix, postfix, limit, truncated)`, `.reversed()` and
  `.asReversed()`, `.contentToString()` on an array, `.orEmpty()`,
  `.plusElement`/`.minusElement`. Beside the copying members are the IN-PLACE
  ones a `MutableList` and a primitive array declare — `.sort()`,
  `.sortDescending()`, `.reverse()`, `.sortBy { }`, `.sortByDescending { }` —
  which answer `Unit` and reorder the receiver, where `sorted…`/`reversed()`
  answer a new list and leave it alone; the descending forms are stable (equal
  elements keep their order), and a user `Comparable` is ordered by its own
  `compareTo`. `.sortedArray()`/`.sortedArrayDescending()` answer an array,
  `.maxWith`/`.minWith` take a comparator (`String.CASE_INSENSITIVE_ORDER`
  included), and `.shuffled`/`.shuffle`/`.random` take a `kotlin.random.Random`.
  A `Map` adds `.getOrPut(k) { }` (which
  keys on a null VALUE, not on an absent key), the `java.util.Map` remapping
  defaults `.merge`/`.compute`/`.computeIfAbsent`/`.computeIfPresent` (a null
  answer removes the entry), `.getOrDefault(k, v)`,
  `.putAll(from)` (over a `Map` or an `Iterable<Pair>`) and `.clear()`. The
  `…OrNull` members answer `null` where their plain counterparts throw:
  `.maxOrNull()`/`.minOrNull()`, `.firstOrNull()`/`.lastOrNull()`,
  `.getOrNull(i)`/`.elementAtOrNull(i)` beside `.elementAt(i)`.
  An out-of-range `xs[i]` / `.get(i)` / `.elementAt(i)` names the **`List`
  implementation**, because Kotlin's `List` is an interface over four JVM
  classes and each words the fault differently: `listOf()` is an `EmptyList`
  (`Empty list doesn't contain element at index 9.`), `listOf(1)` a
  `Collections$SingletonList` (`Index: 9, Size: 1`), `listOf(1, 2)` an
  array-backed `Arrays$ArrayList` (an `ArrayIndexOutOfBoundsException`), and
  `mutableListOf`/`map`/`filter`/`subList` a plain `ArrayList` (the same message
  under the plain `IndexOutOfBoundsException`). Size decides as much as the
  constructor does: the members that end in Kotlin's `optimizeReadOnlyList` —
  `toList`, `sorted`/`sortedBy`/`sortedWith`/`sortedDescending`/
  `sortedByDescending`, `reversed`, `distinct`, `take`/`drop`,
  `takeLast`/`dropLast`, `slice` — collapse to the empty and singleton classes
  at 0 and 1 elements, so `listOf(1, 2).take(1)` faults as a `SingletonList`
  while `listOf(1, 2).filter { true }` faults as an `ArrayList`.
- **`List.binarySearch(element)`** over a receiver the caller sorted. The MISS
  answer is not `-1`: Kotlin (and `java.util.Collections`) answer
  `-(insertionPoint) - 1`, so a miss is negative AND says where the element
  would go — `listOf(1, 3).binarySearch(2)` is `-2`. Which index a duplicate run
  answers is whatever the halving lands on, unspecified by the contract, so the
  same halving runs here rather than a scan.
- **`Set`** — `setOf`/`mutableSetOf` build a `LinkedHashSet`, so iteration and
  display follow *insertion* order (`setOf(3, 1, 2, 3)` prints `[3, 1, 2]`) while
  equality ignores it (`setOf(1, 2) == setOf(2, 1)`). `MutableSet.add` answers
  whether the element was new, where `MutableList.add` always answers `true`.
  A `Set` iterates, indexes into the sequence members, and feeds the
  higher-order functions like any other `Iterable`.
- **Ranges** — first-class values, not just `for` headers: `1..5`,
  `1 until 5`, `5 downTo 1`, `… step n`, the `.first`/`.last`/`.step`
  properties (a downward progression reporting a NEGATIVE step, which is how it
  knows its direction), bound to names, printed
  (`IntRange` shows `1..5`, `IntProgression` shows `1..9 step 2` — its last
  *reachable* element), aggregated (`(1..3).sum()`), mapped/filtered, and
  iterated. `x in r` / `x !in r` is step-aligned membership; `in` also works over
  a `List`, a `Map`'s keys, and a `String`'s substrings. A `Long` endpoint
  (`1L..10L`, `1..10L`, `LongRange(1, 3)`) makes a `LongRange`/`LongProgression`:
  its elements are `Long`s, and it is its own class with its own `equals` and
  `hashCode`. A typed `Int` or `Long` is a member of either width's range, while
  an untyped subject is compared by `equals`, so `when (x: Any?) { in 1..3 -> }`
  matches only an `Int` (not `2.0`, not `2L`) and `in 1L..3L` only a `Long`.
  `start`/`endInclusive` read a range's ends. `1.0..3.0` and `1.0f..3.0f` are `ClosedDoubleRange` /
  `ClosedFloatRange`, with `start`, `endInclusive`, `isEmpty()` and an IEEE
  `contains`.
  `List(n) { … }` and `MutableList(n) { … }` build the same way an array
  initializer does, into an `ArrayList`; a negative size is
  `IllegalArgumentException: Illegal Capacity: -1`.
- **Arrays** — `arrayOf`/`intArrayOf`/`longArrayOf`/`doubleArrayOf`/
  `floatArrayOf`/`booleanArrayOf`/`charArrayOf`, the
  zero-filled `IntArray(n)`/`DoubleArray(n)`/`BooleanArray(n)`, and the
  index-lambda initializers `IntArray(n) { it * 2 }` / `DoubleArray(n) { … }` /
  `Array(n) { … }`, with `[i]` read
  and write, `.size`, the shared sequence members, and `for (x in a)`. An array
  keeps JVM semantics: `==` is reference identity (`arrayOf(1) == arrayOf(1)` is
  `false`) and `toString()` is `[I@…`-style (the identity-hash digits are ours,
  the shape is Kotlin's).
- **Math** — `kotlin.math` `abs`/`max`/`min`/`sqrt`/`floor`/`ceil`/`round`/`truncate`, the
  logarithms and `exp` (`ln`/`log10`/`log2`/`ln1p`/`log(x, base)`/`exp`), the
  trigonometric and hyperbolic functions other than `sin`/`cos`
  (`tan`/`asin`/`acos`/`atan`/`atan2`/`sinh`/`cosh`/`tanh`), `cbrt`, `hypot`,
  `expm1` and the `pow` extension — all on a port of fdlibm that matches the
  JVM's `StrictMath` bit for bit (`sin`/`cos` are left out because the JVM's
  are a platform intrinsic; see BUGS.md) — and
  `PI`/`E`, gated on `import kotlin.math.*` (or a single-name import, honouring
  `as` renames) exactly as Kotlin gates them; the auto-imported `maxOf`/`minOf`
  — the numeric overloads for numbers and the `Comparable` ones for anything
  else, so `maxOf("q", "r")` is `r` and two user `Comparable`s are compared by
  their `compareTo`, the earlier argument winning a tie;
  and the `java.lang.Math` statics, which need no import. `round` and
  `Math.round` differ as they do in Kotlin — half-to-even returning `Double`
  versus half-up returning `Long`.
- **Process and clock** — `exitProcess(n)` / `System.exit(n)` end the run with
  that status (no `finally` runs, pending output is flushed), `System.currentTimeMillis()`,
  `System.nanoTime()`, `System.lineSeparator()`, `System.getenv(name)`,
  `measureTimeMillis { … }` / `measureNanoTime { … }`, `Thread.sleep(ms)`, and
  `System.out`/`System.err` `print`/`println`, and `readLine()` / `readln()` from
  stdin (`readLine()` is `null` at end of input, `readln()` throws
  `ReadAfterEOFException`). `main(args)` receives an empty
  `Array<String>`. A default-imported package may be spelled out
  (`kotlin.collections.listOf(1)`).
- **First-class lambdas** — `{ it * 2 }`, `{ a, b -> a + b }`, function-type
  values (`val f: (Int) -> Int = …`) and parameters (`fun apply(f: (Int) -> Int, x: Int) = f(x)`);
  store, pass, return, and invoke (`f(3)`); trailing-lambda call syntax; captures
  the enclosing scope by value (a returned lambda keeps its upvalues). Each
  lambda is a heap closure object invoked through a re-entrant VM run — no
  compiler inlining and no fusevm-core change.
- **Higher-order stdlib** — the lambda-taking collection functions operate on
  real lambda values: `.map`/`.mapIndexed`/`.flatMap`, `.filter`/`.filterNot`,
  `.partition`, `.takeWhile`/`.dropWhile`, `.firstOrNull`/`.lastOrNull`,
  `.forEach`, `.fold`/`.reduce`, `.any`/`.all`/`.none`/`.count`, `.sumOf`,
  `.maxBy`/`.minBy` and `.maxByOrNull`/`.minByOrNull`,
   `.maxWithOrNull`/`.minWithOrNull` — their COMPARATOR twins, which keep
   the FIRST of a tied run because Kotlin replaces the incumbent only on a
   strict improvement,
  `.sortedBy`/`.sortedByDescending`,
  `.associate`/`.associateBy`/`.associateWith`, `.groupBy`,
  `.first`/`.last`/`.find`/`.findLast`/`.single` and their `…OrNull` forms,
  `.indexOfFirst`/`.indexOfLast`, `.filterIndexed`/`.forEachIndexed`,
  `.maxOf`/`.minOf`, `.mapValues`/`.mapKeys`, `.getOrElse(i) { }`,
  `.distinctBy`, `.firstNotNullOf`/`.firstNotNullOfOrNull`, `.ifEmpty { }`,
  `.sortBy`/`.sortByDescending` (in place), `.getOrPut(k) { }`,
  `.sortedWith { a, b -> … }`, and the transform-taking overloads of
  `.joinToString`, `.chunked`, `.windowed`, and `.zip`. The `…To(destination)`
  forms (`filterTo`, `mapTo`, `mapNotNullTo`, `flatMapTo`, `associateTo`,
  `associateByTo`, `associateWithTo`, `groupByTo`, `mapKeysTo`, `mapValuesTo`,
  …) and `toCollection(destination)` fill and answer the destination, whose own
  kind decides order and repeats. A user class implementing `Iterable<T>`
  gets these extensions over the elements its `iterator()` yields — called on
  it, or unqualified inside it. `it` is the implicit
  parameter, and `mapIndexed` takes `(index, element)`. A `Map` receiver feeds
  them one `Map.Entry` per element (`m.map { it.key }`), and `filter` re-wraps
  into the receiver's own kind — a filtered `Map` is a `Map`, a filtered `Set` a
  `Set` — as Kotlin's per-receiver overloads do.
- **Scope functions** — both families, on any receiver. The `it`-form
  `.let`/`.also`/`.takeIf`/`.takeUnless` passes the receiver as the lambda's
  parameter; the `this`-form `.run`/`.apply` and the free `with(x) { … }` bind it
  as the block's **`this`**, so the receiver's members are reachable with no
  qualifier (`"abc".run { length }`, `Box(2, 3).apply { w = 5 }`). `run`/`let`
  yield the block, `apply`/`also` the receiver. The receiverless `run { … }` is a
  block evaluated on the spot for its value. The receiver's declared type reaches
  the block, so an `Int` receiver's arithmetic still wraps at 32 bits inside it.
- **Extension functions** — `fun Int.dbl(): Int = this * 2`,
  `fun String.shout() = uppercase() + "!"`, `fun Person.label() = name`, with
  defaults and `vararg` like any other function. An **extension property**
  (`val Int.squared get() = this * this`, `val List<Int>.total: Int get() =
  sum()`) is the zero-parameter extension function its getter is, read without
  parentheses. A receiver may be NULLABLE (`fun String?.orDash()`,
  `val String?.len get() = this?.length ?: 0`), callable on `null`, and an
  extension property may declare its own type variables (`val <T> List<T>.second:
  T get() = this[1]`). A `var` extension property with a setter (`var
  Box.double: Int get() = n * 2; set(v) { n = v / 2 }`) lowers its setter to a
  second extension function that `b.double = 10`, `b.double += 4` and
  `b.double++` call. Dispatch is by the receiver's
  **static** type, which is what keeps an `Int` and a `Long` extension of one
  name apart (they share a runtime representation) and what makes the `Int` one's
  arithmetic wrap at 32 bits. A member function of the same name and arity — or
  a member property of the same name — wins,
  as in Kotlin; inside the body `this` is the receiver, an unqualified name is a
  member of it, and a user-class receiver's properties are in scope. A receiver
  the frontend cannot type falls back to a sole program-wide extension of that
  name, and an ambiguous one is a compile error rather than an arbitrary pick.
- **Default, named and `vararg` parameters** — `fun f(a: Int, b: Int = 10)`,
  `f(b = 3, a = 4)`, `fun total(vararg xs: Int)`, for functions, methods,
  constructors and extensions alike. A default is evaluated in the CALLEE's
  frame, as Kotlin does, so it may name an earlier parameter, `this` or a member
  (`fun f(a: Int, b: Int = a * 2)`, `fun m(p: Int = n + 1)`); an override inherits
  the overridden declaration's defaults. Arguments are evaluated in the order
  they are WRITTEN, so a reordered named argument keeps its effect where it was
  written. A `vararg` binds an array of its declared
  element type and is supported as the last parameter, a secondary
  constructor's included (`constructor(vararg v: Int) : this(v.toList())`). The spread operator
  passes an array's elements as that many arguments — `total(1, *xs, 9)`, and
  into the stdlib factories and `format` (`listOf(*xs, 3)`, `arrayOf(*a)`,
  `fmt.format(*args)`) — always as a COPY, so a callee writing its `vararg`
  array cannot reach the caller's. A positional argument may follow named ones
  that sit in their own positions (`f(a = 1, 2)`), as Kotlin allows since 1.4.
- **Function types with a receiver** — `f: Html.() -> Unit`, `Int.(Int) -> Int`,
  as a parameter, a `val`, or an optional `(R.() -> Unit)?`. A lambda literal
  passed for one binds the receiver as `this` (and a single further parameter as
  `it`); the callee may call it `r.f(…)`, `f(r, …)`, or — inside a member of the
  receiver's class — with the receiver implicit, which is the shape a builder DSL
  takes. An anonymous `fun R.(…)` is not supported.
- **`return`, `break` and `continue` as expressions** — `val n = s ?: return -1`,
  `t += x ?: continue`, `(x ?: break).length`, `?: return@label`. A `return`
  followed by a newline has no operand.
- **Local functions** — a `fun` declared inside another function's body. It
  lowers to a real subroutine rather than a closure value, which is what lets it
  **recurse** (a closure captures by value at creation, so a self-reference would
  read an uninitialized slot). It takes defaults, shadows a top-level function of
  its name for the rest of the enclosing body, and is callable from a lambda
  there. It also **closes over the enclosing frame**: the locals its body names
  ride as synthesized trailing parameters appended to its declared ones, which is
  what keeps recursion working — inside the body a capture is an ordinary
  parameter at a fixed slot, so the self-call passes it straight on. Captures
  compose along the call graph (a local `fun` calling another supplies the
  callee's), a parameter may spell a captured name without colliding with it, a
  captured `var` the body *assigns* to is boxed exactly as a lambda's write is,
  and a local `fun` inside a method reads the enclosing instance's fields.
- **`Pair` / `Triple`** — the constructor spellings beside `a to b`, with the
  `data class` behaviour Kotlin gives them: `(a, b)` / `(a, b, c)` display,
  structural equality, the `31`-fold `hashCode`, `first`/`second`/`third`, and
  `componentN` so `val (a, b, c) = t` destructures. Their generated `copy` takes each component by position or by
  name (`Pair(1, 2).copy(second = 9)`), as a DECLARED `data class`'s `copy`
  does.
- **Captured `var` mutation** — a `var` of the enclosing frame that a lambda
  *assigns* to is stored in a shared cell, so the write is visible to the frame
  (`var n = 0; xs.forEach { n += it }`). This is what the JVM backend does with
  its `Ref.IntRef` wrappers, and the boxed value keeps its declared width, so an
  `Int` accumulation still wraps at 32 bits.
- **Casts** — `x as T` and the safe `x as? T`. The runtime value is unchanged;
  what the cast supplies is the **static** type, which then decides integer width
  and `/` dispatch. A mismatch throws `ClassCastException`, where `as?` is
  `null` — and a null `as? String` prints as the four characters `null`. `Int`
  and `Long` are one runtime representation here, so a cast cannot tell them
  apart (see the limitation note below).
- **Top-level properties and `by lazy`** — `val K = 7` / `var counter = 0` at
  file scope, initialized in declaration order before `main` and visible to every
  function; a local of the same name shadows one. `val z: Int by lazy { … }` —
  on a top-level property, a class property **or a local `val`** — runs its block
  at the **first read** and caches the result, so an initializer with an effect
  fires at use rather than at startup; one that throws caches nothing, and the
  next read runs it again. `lazy { … }` is also a VALUE in its own
  right (`val c = lazy { … }`), building the same cell the delegate stores and
  read through `.value` and `.isInitialized()` — the second of which must not
  force it, since asking the question would otherwise answer it. `lazy` is the
  only supported delegate; any
  other `by` is a compile error, and on a local it is the only one accepted at
  all (a local has no property object to hand a `getValue` delegate).
- **`runCatching` / `Result`** — `runCatching { … }` runs a block and packages
  its outcome as `Success(v)` / `Failure(<throwable>)`, catching the runtime
  faults this frontend raises as well as an explicit `throw`. The readers are
  total: `isSuccess`/`isFailure`, `getOrNull()`/`exceptionOrNull()`,
  `getOrElse { }`, `getOrDefault(v)`, `getOrThrow()` (which RE-RAISES the parked
  failure rather than answering it), `map { }`, `recover { }`, `fold(onSuccess, onFailure)`, `onSuccess { }`/`onFailure { }`.
- **Control flow** — `if`/`else` (statement **and** expression, incl.
  `else if`); `when` (statement **and** expression) in subject and subjectless
  forms, with literal, comma-grouped, `in`/`!in` (a literal range, or any container — a collection, a string, a range value, a type declaring `operator fun contains`), `is`/`!is` type (incl.
  the erased generic form `is List<*>`), and `else` arms; the subject may name
  itself for the arm bodies (`when (val n = f()) { … }`). `while`,
  `do { … } while (cond)` — whose body always runs once and whose `continue`
  targets the condition, not the loop top — and `for`, over a literal range
  (`a..b`, `a until b`, `a downTo b`, with optional `step`), which lowers to a
  counted native-op loop, or over any iterable value (a `List`, a `Map`, an
  array, a range held in a variable, or a `String` — `for (c in "abc")` walks its
  `Char`s), with the destructuring header `for ((k, v) in map)`.
  A loop body may be a block or a single statement;
  `break`/`continue`, including labeled `outer@ for (…)` with
  `break@outer` / `continue@outer`, and the local `return@label` out of a
   lambda — whose DECLARATION side is the label on the lambda itself
   (`list.forEach lit@ { … return@lit … }`, `run r@ { … }`, and the standalone
   `val f = lit@ { … }`). The label needs no lowering of its own: every lambda
   body is its own VM frame, so a local return IS a frame return; what it needed
   was to PARSE, and until it did the parser ended the statement at the label and
   then reported that a label must precede a loop. A `return@label` that names an
   ENCLOSING lambda — explicitly labelled, or implicitly by the function it
   trails (`run { xs.forEach { return@run 1 } }`) — leaves every lambda in
   between: it rides the exception unwind and the named lambda's frame claims it.
   A BARE `return` in a lambda is
   Kotlin's non-local return out of the enclosing `fun`, carried out of the
   lambda by the exception unwind and claimed by that function's own frame; an
   anonymous `fun(x: Int): Int { … }` is a closure whose `return` leaves it. Blocks are lexically scoped: bindings
  declared in a nested block (and the `for` variable) drop at the block's end;
  shadowing is restored. A `when` over a `sealed` hierarchy's `is` arms needs no
  `else` — the arms cover every subtype, so the fallthrough is unreachable.
- **Null safety** — `null` literal and nullable types `T?`; safe call `?.`
  (short-circuits to null, and chains: `a?.b?.c`), Elvis `?:`, and the not-null
  assertion `!!` (throws `NullPointerException` on null). `x == null` / `x != null`
  are null tests, not value comparisons, and a null `String?` renders as the four
  characters `null` in a template or a `+` — so `"v=$n"` reads `v=null`.
- **Exceptions** — `try` / `catch` / `finally` / `throw`, with `try` as an
  **expression** (`val n = try { f() } catch (e: Exception) { -1 }`). `catch`
  arms are tested in source order against the JVM throwable hierarchy, so
  `catch (e: RuntimeException)` claims an `IllegalArgumentException`; `finally`
  runs on both the normal and the exceptional path, and an exception raised *by*
  a finalizer replaces the one it interrupted. The modeled throwables construct
  and print like the JVM's (`RuntimeException("boom")` →
  `java.lang.RuntimeException: boom`, `.message` → `boom` or `null`), and chain
  a cause the way the JVM's do: `Exception(message, cause)` and
  `RuntimeException(cause)` (whose message is the cause's `toString()`) on the
  throwables that declare them, in a direct call or a subclass's supertype call,
  read back through `.cause` (`null` when there is none), and the
  runtime faults kotlinrs already reported are the *same* catchable exceptions:
  `1 / 0` is an `ArithmeticException`, `!!` on null a `NullPointerException`, an
  out-of-range index an `IndexOutOfBoundsException`. An uncaught exception
  reports `Exception in thread "main" <class>: <message>` and its stack trace
  on stderr and exits non-zero. The trace has the frames the JVM back end
  gives: none for a user `inline fun` or a lambda passed to one, a
  `main$lambda$N` frame for a lambda held in a `val`, and the stdlib or
  `java.util` frames in front of a measured set of runtime faults.
- **`when`** — a `when` whose value is used must be exhaustive (`else`, or
  every case of a `Boolean`, enum or sealed subject); in statement position,
  including the tail of a lambda, it need not be, and a lambda ending in one
  answers `Unit`.
- **Functions** — user calls, recursion, `return`, `Unit` functions.
- **Increment / decrement** — `x++`, `x--`, `++x`, `--x` on a variable, a
  property, or an indexed element, in statement **and** expression position
  (`println(i++)` yields the pre-update value, `println(++i)` the post-update
  one).
- **Built-ins** — `println(...)` / `print(...)`.
- **Imports** — `package` and `import` declarations, including `a.b.*` and
  `a.b.c as d`, parsed and used for name resolution.
- **Type arguments** — explicit call type arguments (`listOf<Int>()`,
  `emptyMap<String, Int>()`) are parsed; `a < b` still parses as a comparison (a
  type-argument list may hold only names and must be followed by `(`, which is
  how Kotlin resolves the same ambiguity). A type argument written in a type
  ANNOTATION carries its width — see below.
- **Comments** — `//` and nested `/* … */`.

Generic *declarations* carry no type variable in the coarse type itself, but a
**use site supplies the one it needs**. Kotlin's integer width is a property of
the static type, so a `T` that reads as untyped silently changes the answer:
`gid(2_000_000_000) + gid(2_000_000_000)` has to wrap at 32 bits, and
`gid(2_000_000_000L) + gid(2_000_000_000L)` has to not. Two sources are
resolved:

- **An argument**, for `fun <T> id(x: T): T` — the type argument is whatever the
  matching argument's type is.
- **The receiver's type argument**, for a member of a generic class. A
  construction fixes it (`Box(65536)` makes `T` an `Int`), and a read of a
  `T`-typed stored property, `var` property, body property (`val w: T = v`),
  computed property (`val v: T get() = …`) or method result (`fun get(): T`)
  answers with it. Nested instantiations (`Box(Box(65536)).v.v`) and classes
  with several type parameters (`Pair2<A, B>`) resolve per position, and a call
  that selects a SECONDARY constructor reads the argument off that
  constructor's parameters rather than the primary's.
- **A type argument written down in SOURCE**, which reaches everywhere no
  construction site can: a function result (`fun mk(): Box<Int>`), a parameter
  (`fun f(b: Box<Int>)`), a property of another class (`class Hold(val b:
  Box<Int>)`), a supertype (`class Sub : Box<Int>()`, whose subclass declares no
  type parameters of its own), a top-level or local `val` annotation, and a cast
  (`x as Box<Int>` — the JVM erases the argument, but the static type it
  produces still decides the width). The annotation wins over the initializer,
  because it IS the static type.

Everything the frontend cannot resolve stays untyped, which narrows nothing —
so a `String` or `Double` type argument is never mistaken for an `Int`. A
supertype's argument is substituted for a DIRECT parent only; a grandparent's
type variable is positional against the parent's list, and composing the two
through a class that passes its own variable up (`class B<U> : A<U>()`) is not a
type this coarse system can name.

The `inline` / `noinline` / `crossinline` / `tailrec` / `operator` / `infix` /
`const` modifiers are accepted and discarded — each changes how the JVM compiles
a declaration, not what it computes. A type test against a type parameter that is
NOT `reified` is the one case that cannot be erased quietly: `x is T` / `x as T`
has no answer a coarse type system could give, and answering `false` (the shape
a name-based lookup falls into) would be silently wrong — so it is a compile
error. A `reified` T does have an answer and is compiled: the call site binds
the type argument and the body reads it back.

Variance is checked at the declaration site (`out`/`in` positions in member
types) and at the use site (invariant initializers, `out`/`*` projections that
prohibit a member, `in`/`*` reads), each only where the answer is certain; see
BUGS.md for what it does not reach. Not yet (see roadmap): type-parameter
bounds, and the rest of the standard-library surface.
Each fails loudly rather than answering wrong.

One limitation is a **representation** limit rather than a missing feature, and
so is excluded from the fuzzer and the frozen corpus by design: every integer is
one `i64` at runtime, so a cast that has to tell a boxed `Int` from a boxed
`Long` (`anyHoldingAnInt as Long`, which Kotlin rejects at run time) cannot be
checked. It is the same class of exclusion as `Map.values`, whose `equals` and
`hashCode` the JVM leaves as identity.

The inheritance **modifiers are enforced**, on the same four rules Kotlin
applies: a class may only extend a `class` marked `open`/`abstract`/`sealed`
(an `interface` is always implementable); `override` must have something to
override; a member that redeclares a supertype's must say `override`; and what
it overrides must be overridable — `open`, `abstract`, or itself an `override`,
with every `interface` member implicitly open. A member is matched by name *and*
arity, so a same-named member at another arity stays an overload.

**Instance equality is Kotlin's**, which means three different answers
depending on what a class declares, and every one of them is observable:

- A class that declares neither `data` nor `equals` inherits `Any.equals` —
  **reference identity**. `Plain(1) == Plain(1)` is `false`, `listOf(Plain(1))`
  does not contain `Plain(1)`, and two of them do not collapse in a `Set`.
- A `data class` compares its primary-constructor properties structurally.
- A declared `equals` wins over both, and it is reached from **every** place
  equality is: `==`/`!=`, `in`, `contains`/`containsAll`/`indexOf`/`remove`,
  `distinct`, `Set` membership, `Map` key lookup and `mapOf`'s repeated-key
  collapse, and recursively through a `List`/`Set`/`Map`/`Pair`/`Triple` that
  holds one. A declared `hashCode` likewise drives the container folds.

The two container families do **not** share a rule, and the difference is
visible exactly when a class supplies one half of the contract without the
other. A `List` compares with `equals` alone; a `Set`, a `Map` key and
`distinct` reach `equals` only once the hashes agree — so a class with `equals`
but no `hashCode` is found by `listOf(...).contains(...)` and still keeps its
duplicates in a `Set`. `Set` and `Map` *equality* is hash-gated too, because
`AbstractSet.equals` is `containsAll` and `AbstractMap.equals` is `get`.

`===` / `!==` ask the other question — whether both sides denote the **same
object** — and never reach an `equals` override at all. `listOf(1) == listOf(1)`
is `true` while `listOf(1) === listOf(1)` is `false`; `a === a` is `true` for
every value. Values this runtime does not box (numbers, `Char`, `Boolean`,
`String`, `null`) compare by value, which agrees with the JVM wherever a Kotlin
program can observe the answer without boxing: `1 === 1` and `"x" === "x"` are
`true`, the latter because the JVM interns literals. Two answers that *are*
artifacts of boxing are not modelled — an `Any`-typed integer outside the
`Integer` cache (`val a: Any = 1000; val b: Any = 1000; a === b` is `false` on
the JVM) and a `String` assembled at run time rather than folded at compile
time. Nothing else here models a box, so neither does this. One part of a
floating box IS modelled, because it changes answers rather than artifacts: a
box holds one bit pattern, so where either operand is not statically
`Double`/`Float` the two are compared by bits — `0.0` and `-0.0` are two objects
there, which is what lets `compareValues(0.0, -0.0)` (whose first step is
`a === b`) go on to `compareTo` and answer `1`. Statically `Double` operands
stay primitives: `val z = 0.0; z === -0.0` is the IEEE `==`, `true`.

`==` itself does not short-circuit on identity: it lowers to
`Intrinsics.areEqual(a, b)`, so a declared `equals` runs even for `x == x`. A
hash container does short-circuit (`HashMap.getNode` tests `k == key` first), so
a lookup by the stored object skips the body. This is only observable through an
`equals` with an effect, and it is checked by the frozen corpus.

Top-level functions OVERLOAD: each declaration of a repeated name is kept
under its own mangled sub, and a call picks the one whose parameters its
arguments' static types fit best — an exact type over a subtype or an integer
literal taking a `Long`, over `Any`; a tie goes to the earlier declaration.
The static type is the annotation (`val a: Animal = Dog()` passes an `Animal`)
until an `is` check smart-casts it. MEMBER overloads resolve the same way: each
declaration of a repeated method name is renamed by its parameter types — the
same name in every class of the hierarchy, so an `override` lands on what it
overrides — and a call picks by its arguments, on a receiver of known class or
on implicit `this`. On a receiver of no static class the value decides between
the selected user overload and a stdlib member of the same name. In an
overload set of a member the runtime calls by name (`toString()`, `equals(o)`,
`compareTo(o)`, `next()`, …) the declaration it calls keeps its plain name. A
callable reference to an overloaded member (`C::f`, `x::f`) takes the
declaration its expected function type selects.

One equality corner is **excluded** rather than modelled, and the exclusion is
deliberate: a 1-element `setOf`/`mapOf` is `java.util.Collections.singleton` /
`singletonMap` on the JVM, whose `contains`/`get` consult `equals` **alone** —
no hash gate and no identity check — where every other size uses a
`LinkedHashSet`/`LinkedHashMap` and gates on the hash. So
`mapOf(e1 to 5)[e2]` finds the entry while `mapOf(e1 to 5, e3 to 6)[e2]` does
not, for a class with `equals` and no `hashCode`. Reproducing that needs the
container to remember whether it came from a 1-element immutable literal — a
provenance this runtime's `Set`/`Map` do not carry — and it only shows up for a
class that has already broken the `equals`/`hashCode` contract. The fuzzer keeps
its probes off 1-element immutable containers for this reason.

A `return`, `break` or `continue` out of a `try` that owns a `finally` is
honoured: the finalizer runs first, and every finalizer between the jump and its
target runs innermost-first. That includes a labeled `break@outer` from a loop
nested *inside* the `try`, which crosses the `try` without appearing in its body.
A `try` with neither a `catch` nor a `finally` is refused (Kotlin rejects it as
well).

`Int` and `Long` are both carried as a 64-bit integer at runtime, and the
difference is restored **per site** from the operands' static types: an `Int`
result is narrowed back to 32 bits by a `Shl 32; Shr 32` pair (fusevm's `Shr` is
an arithmetic shift, so that is a two's-complement sign-extend), and a `Long`
result is left alone. So `2147483647 + 1` is `-2147483648` and
`2147483647L + 1L` is `2147483648`, in the same program and the same chunk. The
narrowing is two native ops rather than a host call, which keeps a hot `Int`
loop traceable by the JIT, and it is a no-op for a value already in range.

It covers `+ - * / %`, unary minus, `++`/`--`, compound assignment, and
`abs(Int.MIN_VALUE)`. `Byte` and `Short` follow Kotlin in promoting to `Int`
before every operator, while `toByte()`/`toShort()`/`toInt()` truncate to their
own width (on an `Int` receiver as a `Shl`/`Shr` pair, so `b++` on a `Byte`
stays in the JIT) and `Double.toInt()` saturates. The shifts take the receiver's width
too: `shl`/`shr`/`ushr` mask the count at 31 and truncate to 32 bits on an `Int`
receiver, at 63 and 64 bits on a `Long` one (`1 shl 32` is 1, `1L shl 32` is
4294967296), and `inv()` complements the matching width.

The primitive array factories name their element type, so an `IntArray` element
takes part in all of it — `ia[0] + 1` wraps and `ia[0] / 2` divides as integers,
where a `List` element (which could hold anything) does neither.

An unannotated lambda parameter is typed from its CALL SITE, not left unknown:
`listOf(1, 2).map { it * it }` types `it` from the receiver's elements, so the
product narrows the way Kotlin's does, while `listOf(1L).map { it * 4 }` keeps
64 bits. The element type is read from a collection or array literal, a range, a
`val` initialized from one, the members that re-emit their receiver's elements
(`filter`, `sorted`, `take`, …), and a declared function type
(`val f: (Int) -> Int = { … }`). It reaches `for` variables, the two-parameter
forms (`fold`'s accumulator, `reduce`, `mapIndexed`, `zip`, `sortedWith`), the
group a `chunked`/`windowed` lambda receives, and the members that hand back one
element (`first()`, `last()`, `xs[i]`).

What still is *not* narrowed is an operand whose static type this frontend
genuinely cannot resolve: the result of `map`/`flatMap` (its element type is the
lambda's return type), a sequence reached through a function return, an element
two levels down through a named binding, and a `Map` entry's `value`. Those keep
the 64-bit result, on the reasoning that silently truncating a value that may be
a `Long` is worse than an unwrapped overflow.

## [0x04] COMMAND-LINE FLAGS

| Flag | Effect |
|------|--------|
| `-e`, `--eval <src>` | Run a snippet (repeatable, newline-joined); wrapped in `fun main` if it has none. |
| `--dump-tokens` | Print the lexer token stream and exit. |
| `--dump-ast` | Print the parsed AST and exit. |
| `--dump-bytecode`, `--disasm` | Print the lowered fusevm chunk disassembly and exit. |
| `--tiers FILE` | Run it, then report which fusevm execution tier took each of its chunks. |
| `--lsp` | Speak the Language Server Protocol over stdio (diagnostics, completion, hover). |
| `--dap` | Speak the Debug Adapter Protocol over stdio (breakpoints, stepping, live locals). |
| `-v`, `--version` | Print the version and exit. |
| `-h`, `--help` | Print help and exit. |

An inline `rust { pub extern "C" fn … }` block inside a function body compiles
to a cached cdylib whose exported functions are callable by name from Kotlin
(via `fusevm::ffi`). Editor tooling (`--lsp`, `--dap`) and a generated
[reference page](https://menketechnologies.github.io/kotlinrs/reference.html)
share the language-server corpus, so they never drift.

## [0x04a] EMBEDDING

`kotlinrs::run_program(src: &str, input: &str) -> Result<String, String>` runs a
program from Rust and returns its stdout.

- `src` declares `fun main` or is a bare snippet (wrapped in `main`, as `-e` does).
- `input` is the program's stdin: `readLine()` / `readln()` read it line by line.
- `print` / `println` output is returned, never written to the process stdout;
  `System.err` output still goes to stderr.
- Each call runs on its own interpreter thread with fresh state, so calls from
  several threads at once keep their output separate.
- `Err` on a parse or compile error, an uncaught exception, a nonzero
  `exitProcess` / `System.exit`, or an internal panic. `exitProcess(0)` returns
  `Ok` with the output written so far.

```rust
let src = "fun main() { val name = readln(); println(\"hello, $name\") }";
let out = kotlinrs::run_program(src, "world\n")?;
assert_eq!(out, "hello, world\n");
```

## [0x05] ARCHITECTURE

```text
Kotlin source
   │  lexer.rs      → tokens (string templates pre-split)
   │  parser.rs     → AST (ast.rs)
   │  compiler.rs   → fusevm::Chunk   (native ops + Kotlin extension ops)
   ▼
fusevm::VM  ──►  three-tier Cranelift JIT (linear · block · tracing)
   ▲
   │  host.rs       → value coercions + object heap (classes, List/Map/Pair,
   │                  closures) + lambda builtins (make/call/HOF/scope)
```

- `compiler.rs` keeps one invariant: every expression leaves exactly one value
  on the stack and every statement is stack-neutral, so `if`/`while`/`for`/`when`
  balance without a separate analysis pass.
- The only Kotlin-specific runtime code is a set of extension ops in `host.rs`
  (value coercions, member dispatch, `is` checks, null tests), a few builtins
  (`Op::CallBuiltin`) for the lambda operations (make-closure, closure-call, the
  higher-order collection dispatch, scope functions), plus a **frontend-owned
  object heap**: a `Value::Obj(u32)` handle indexes a host-side table of class
  instances, lists, maps, pairs, and closures. A lambda is a heap closure (body
  chunk index + captured upvalues) invoked through a re-entrant `vm.run()` — the
  builtin dispatch keeps the extension handler live across that nested run, so
  host ops work inside a lambda body. fusevm just carries the handle
  (identity-comparable); the frontend owns the pointed-to object — the same model
  the other mature fusevm frontends use. Everything else is a universal fusevm op.
- **A `Char` that survives an untyped position.** `fusevm::Value` has no `Char`
  variant, and the obvious substitutes both fail: an `Int` code unit cannot be
  told apart from the number `97`, and a one-character `String` would make
  `it + 1` concatenate where Kotlin does `Char` arithmetic. A `Char` is instead
  the top 64 K of the `Value::Obj` handle space (`0xFFFF0000 | code`) — the
  handle *is* the character, so it allocates nothing, interns for free (two
  `'a'`s are the same handle, which keeps `==` a native integer compare and lets
  a char be a `Map`/`Set` key), and is disjoint from every `Int`. Because it is
  not a number, the native `Op::Add`/`Op::NumLt` that `'a' + 1` and `c < 'z'`
  lower to — even inside a lambda, where no static type is available — would
  coerce it. So the VM runs under fusevm's **strict numeric policy**: an operand
  fusevm cannot compute on is handed to a Kotlin `NumericHook` rather than
  guessed at, and the same switch keeps the JIT from compiling a block whose
  slots hold a char (which would reach native code as a `0`). Int/Int arithmetic
  stays on the native fast path throughout.
- **Exceptions without an unwind opcode.** fusevm has none, and kotlinrs lowers
  `fun`s to *native* `Op::Call` frames, so a `throw` cannot longjmp out of a
  frame. It is instead the two-part protocol the sibling frontends (`javars`,
  `scalars`) converged on: the host parks the throwable in a pending slot and
  suppresses every side-effecting builtin while it is in flight (so nothing
  prints between the raise and its handler), while the compiler emits a pending
  check after each statement that jumps to the innermost enclosing handler — out
  of a loop, out of a frame, into a `catch` dispatch, or into the terminal report
  at the end of `main`. Unwinding is therefore statement-granular: the abandoned
  statement finishes evaluating on garbage operands, which the handler discards
  by truncating the value stack to the depth recorded at `try` entry. A program
  with no `try`/`throw` emits **zero** extra ops and keeps the native print op,
  so it pays nothing for the feature.
- **A captured `var` lives in a cell.** A lambda is a heap closure that copies
  its upvalues at creation, so a write inside it could never reach the frame that
  declared the variable. Before lowering a body, the compiler collects every name
  a lambda anywhere inside it assigns to; a `var` declared there under one of
  those names is stored in a one-element heap cell instead, and every read and
  write goes through it. Both sides then hold the same handle, which is exactly
  what the JVM backend does with its `Ref.IntRef` wrappers. The analysis
  over-approximates on purpose — a name that turns out to be the lambda's own
  local costs one cell and nothing else — because under-approximating would mean
  a silently stale number.
- **Two differential harnesses, and neither may see our own output.** The live
  `parity-fuzz` binary generates programs and diffs them against a real
  `kotlinc` + `kotlin` pair; `tests/data/parity_expected.txt` freezes a curated
  corpus of the same programs with the output that toolchain gave, so CI can
  replay them with no JVM installed. `scripts/capture-parity.sh` is the only way
  records enter that file, and it invokes the reference toolchain **exclusively**
  — a corpus recorded from kotlinrs would be a record of our own behaviour rather
  than of Kotlin's, and would pass forever no matter what broke.
- **A frozen pin is only as good as the capture that minted it, and the replay
  never re-checks.** `tests/parity.rs` runs the frontend, not the oracle, so a
  line written from memory rather than measured passes there for good — and the
  only way to make it pass is to break the frontend to match it. The JDK and
  locale gates guard the oracle a capture RAN AGAINST; nothing in them says a
  given line ever came from one. `scripts/reverify-parity.sh` is that check: it
  re-mints every record from a live JDK 21+ toolchain and compares byte for
  byte, naming the JVM it resolved for the compile step and for the run step
  before it compares anything. It batches the compile (one package per record,
  so top-level declarations cannot collide) and then re-captures anything that
  disagreed on its own, in the default package, through `capture-parity.sh` —
  because a package is observable in a user throwable's `toString`, and that
  artifact must not be mistaken for a bad pin. A developer step, not a CI one.
- **The JVM under the oracle is part of the oracle, and the capture pins it.**
  `kotlinc` is a launcher that runs on whatever `$JAVA_HOME` names, and a Kotlin
  program's output is not the compiler's alone: `Double.toString` changed
  algorithm in JDK 19, and `String`/`StringBuilder` index faults changed wording
  in JDK 21 — so an unpinned capture records whichever JDK the capturing shell
  happened to export. Anything the compiler CONSTANT-FOLDS freezes the
  *compiler's* JVM answer, independently of the one the program runs on.
  `capture-parity.sh` therefore takes `CAPTURE_JAVA_HOME`, refuses to run below
  JDK 21, and prints the resolved `kotlinc -version` (which names its JRE) on
  every capture. kotlinrs targets the current wording throughout; it is the only
  self-consistent choice, since no single JDK ever paired JDK 17's index
  messages with JDK 19's `Double.toString`.
- **All three harness entry points pin the same JVM, and none of them inherit
  one.** Refusing an ambient `JAVA_HOME` below the floor is a correct guard and
  a useless default: on a machine with a JVM version manager installed the
  variable names whatever that manager last selected, so `capture-parity.sh` and
  `parity-fuzz` aborted on every run and said only which JRE they had found, not
  which `JAVA_HOME` had chosen it. Both now set the variable themselves — to
  `CAPTURE_JAVA_HOME` / `ORACLE_JAVA_HOME` if given, else to the same JDK 21 home
  `reverify-parity.sh` already pinned — before either Kotlin launcher is asked
  anything, and each prints the home alongside the JRE **and full `-version`
  banner** it measured for the compile step and the run step separately. A
  divergence report and a re-minted corpus record are then about one toolchain,
  and the report names it. `parity-fuzz` also canonicalizes the oracle it found
  on `PATH`, so the banner records an absolute file rather than the `PATH`
  fragment that located it.
- **One JDK-17 contamination has a signature, and CI now greps for it.** JDK 21
  reworded the `String`/`StringBuilder` index faults, so a frozen expectation
  containing `index 9, length 3` cannot have come from any JVM the corpus is
  allowed to be captured on. `tests/parity.rs` fails on that wording with no
  toolchain installed. The `Double.toString` half has no such signature — both
  dialects are ordinary decimal strings — so only `reverify-parity.sh` separates
  them, and it must be run when a pin is in doubt.
- **A reported divergence is reduced twice.** Probe-level delta debugging can
  only delete probes; the one it stops at still carries whichever operands the
  generator drew, which leaves separating the literals that matter from the ones
  that do not to the reader. `parity-fuzz` follows it with a literal-level stage
  that substitutes a simpler value for one span at a time and keeps whatever the
  divergence survives — re-running BOTH sides each time, so a substitution that
  happens to make the frontend agree is rejected rather than quietly narrowing
  the finding into a different one. It leaves identifier digits, string
  contents, `Long` suffixes and scientific exponents alone, each of which
  changes the program's meaning rather than its size. `--shrink-budget N` caps
  its toolchain calls; `--no-shrink` turns it off.
- **A record may not name a class loader.** The oracle's run step is `kotlin
  -classpath out TKt`, and that launcher loads the program through a
  `URLClassLoader` of its own — so a `ClassCastException` over a user class
  reads `unnamed module of loader java.net.URLClassLoader @<identity hash>`
  where `java -cp` and `java -jar`, the way a compiled Kotlin program actually
  runs, both read `loader 'app'`. Such a record would freeze the launcher, not
  the language, and its identity hash is not reproducible; those cases are
  pinned in `tests/lang.rs` against a `java`-run reference instead.
- **A run the oracle could not answer is not a pass.** Two failing sides compare
  equal, so a program `kotlinc` rejects — or a `kotlin` that times out — produces
  no output on either side and scores as agreement. `parity-fuzz` therefore
  requires the reference toolchain to have exited 0 with non-empty stdout before
  a program counts, reports the rest as **barren** with their probe count, and
  exits non-zero on them. Its summary prints probes *generated* and probes
  *compared* separately, so a gap between the two is visible rather than
  flattered. Scratch directories are per-process (pid plus a counter) in both
  harnesses, because several agents share this checkout and a fixed path lets one
  run delete another's case mid-iteration.

## [0x06] STATUS & ROADMAP

M0 (this release): the running language subset above, with a headless test
suite and `--dump-*` introspection.

Landed since M0: a host-side object heap backing classes, `data class`es,
`object` singletons, `List`/`Map`/`Pair` collections and their methods;
first-class lambda values (capture, store/pass/return/invoke, trailing-lambda
syntax) as heap closures; the lambda-taking higher-order collection functions
(`map`/`filter`/`forEach`/`fold`/`reduce`/`any`/`all`/`count`/`sumOf`/
`maxByOrNull`/`sortedBy`/`associateWith`/`groupBy`); the `it`-form scope
functions (`let`/`also`/`takeIf`); ranges as values (`1..5`, `until`, `downTo`,
`step`, `in`/`!in`) with the `IntRange`/`IntProgression` display split; arrays
(`arrayOf`, `IntArray(n)`, indexing, `.size`) with JVM reference equality;
`kotlin.math`/`java.lang.Math` under Kotlin's own import rules; `++`/`--` in
expression position; `try`/`catch`/`finally`/`throw` with `try` as an expression
and host faults raised as catchable JVM exceptions; the array index-lambda
initializers (`IntArray(n) { it * 2 }`, `Array(n) { … }`); `String` iteration
(`for (c in "abc")`); and the null-safety corners — `x == null` as a null test,
`String?` display, and the operator methods (`n?.plus(1)`).

Landed since then: **class inheritance** — `open`/`abstract`/`sealed` classes,
`interface`s with default members, the `: Super(args), Iface` supertype list,
`override`, `super.m()`, virtual dispatch by runtime class tag, `is` as a full
expression over the whole hierarchy, user classes extending the built-in
throwables (so `class ParseError(m: String) : IllegalArgumentException(m)` is
caught and printed like a JVM one), and a `toString()` override honoured through
nested collection rendering.

Also landed: `Set` (`setOf`/`mutableSetOf`, insertion-ordered display,
order-insensitive equality, `union`/`intersect`/`subtract`, `toSet`/`distinct`)
and a wider `Iterable` surface — `sorted`/`sortedDescending`/`take`/`drop` plus
the `associate`/`associateBy`/`minByOrNull`/`none`/`filterNot`/`flatMap`/
`mapIndexed`/`sortedByDescending` higher-order members.

Also landed: **fully-qualified names** written out instead of imported —
`kotlin.math.floor(x)` / `kotlin.math.PI` with no `import` line, plus the two
`java.lang` statics the JVM auto-imports alongside `Math`: `String.format(fmt,
…)` (the static spelling of the `fmt.format(…)` member) and
`Integer.parseInt` / `Integer.valueOf`. A local binding or a user class of the
same name shadows the package, exactly as it does for `Math`. **Named arguments
now reach the stdlib members** with several optional parameters
(`joinToString`, `windowed`, `padStart`/`padEnd`, `indexOf`, `substring`,
`replace`, …): each parameter the call skips is filled with its OWN default
rather than a hole, so `windowed(size = 2)` gets `step = 1` and not the `0` a
null would coerce to. `step`/`until`/`downTo` are soft keywords with their own
tokens and are still accepted as parameter names. And `StringBuilder` gained
`appendRange` / `insertRange`, which slice the ARGUMENT rather than the
receiver.

Also landed: **lazy sequences** — `generateSequence(seed) { next }`, ended by a
step that answers `null`, and the one sequence here that is not materialized up
front because it is the one that can be endless. `map`/`filter`/`filterNot`/
`takeWhile`/`dropWhile`/`take`/`drop` append a pipeline stage instead of
running; `first { }`/`find { }`/`any { }` pull one element at a time and stop at
the first match; every other member materializes first, which on an unbounded
pipeline raises rather than hanging (the reference toolchain hangs). The stage
list is copied into each derived sequence, so a base bound to a name is
re-runnable and `dropWhile`'s progress never leaks between pipelines.
`splitToSequence` is `split` — finite either way, so it materializes, and so
does `sequenceOf(…)`, which is the read-only list of its elements carrying the
`Sequence` tag (so `sequenceOf<Int>().first()` still says `Sequence is empty.`).

Also landed: `Comparator`s — the `Comparator { a, b -> … }` SAM constructor,
`compareBy` / `compareByDescending` over one or
more key selectors (lambdas or callable references such as `P::age`), extended by `thenBy` / `thenByDescending`, and consumed by
`sortedWith` alongside the plain two-argument lambda it already took. The keys
are kept as a chain rather than folded into one closure, because `thenBy`
answers a NEW comparator (Kotlin's are immutable) and each key carries its own
direction, which a single sign cannot express.

Also landed: the from-the-end and pairing members — `takeLast`/`dropLast` on a
sequence and on a `String`, `unzip`, `zipWithNext` in both its pair-yielding and
its lambda form, and `foldRight`/`reduceRight`, whose lambdas take `(element,
acc)` where `fold`/`reduce` take `(acc, element)`. On a `Map`: `toList` (which
yields `Pair`s, printing `(1, a)` rather than an entry's `1=a`),
`filterKeys`/`filterValues` — each handed that half alone, not the entry — and
`toSortedMap`, recorded as a `TreeMap` so it stays in key order across later
writes.

Also landed: a **real runtime `Char`** — its own value representation rather than
an `Int` code unit, so it prints as a character inside a `List`/`Set`/`Map`,
answers `is Char`, and keeps Kotlin's `Char` arithmetic and ordering inside a
lambda; plus `CharRange` (`'a'..'e'`, `step`/`downTo`/`reversed`/`in`) and the
`Char` classification and case members. The strict-numeric switch it needed also
fixed `+` with a `String` operand in an untyped position (`xs.fold("") { a, b ->
a + b }` concatenates instead of summing). A `data class` may now inherit stored
properties, with its derived members taken from the primary constructor alone.
`super<T>.m()` is parsed and resolved, so a class implementing two supertypes
that both supply `m` can say which one it means. And the inheritance modifiers
are now enforced rather than merely recorded.

Also landed, all pinned by the differential harness against the reference
toolchain: `do { … } while (cond)`; the `when (val n = …)` subject binding and
the erased generic `is List<*>`; hexadecimal/binary integer literals and the
primitive companion constants; **named arguments** for functions, constructors
and `copy`; the bitwise infix members (`and`/`shl`/`inv`/…); `String.format`
with the JVM's HALF_UP `%f` rounding; a `Map` as an iterable (its higher-order
functions, `entries`, `for ((k, v) in m)`, and `filter` re-wrapping into a
`Map`); `break`/`continue` out of a `try` that owns a `finally`; and the local
`return@label`. Two correctness fixes came with them: a non-ASCII string literal
was being lexed byte-per-character (`"café".length` read 5), and a safe call
returning a `String` displayed a null result as the empty string rather than
`null`.

Also landed, each closing a construct that previously failed loudly, and each
pinned by a new differential-harness mode and frozen corpus records captured
from the reference toolchain: **class body properties** (with a `data class`'s
derived members still taken from the primary constructor alone), **extension
functions** dispatched by the receiver's static type, **`companion object`**,
the `this`-receiver **scope functions** (`run`/`apply`/`with`) beside the
existing `it`-form, **default / `vararg` parameters** for every callee kind,
**local `fun`s** that can recurse, **`Pair`/`Triple`**, **captured-`var`
mutation** from a lambda, **`as`/`as?` casts**, **top-level properties** and
**`by lazy`**, and **`runCatching`/`Result`**. Generic declarations and the
`inline`-family modifiers are now accepted and erased, with a reified type test
rejected rather than answered.

The harness caught one silent bug in the process: `Pair(a, b) == Pair(c, d)` was
comparing two heap handles numerically — answering `true` for any two pairs —
because the constructor spelling was not inferred as a heap object the way
`a to b` was.

Also landed, each with a new differential-harness mode (`ctor`, `deleg`,
`invoke`, `strcoll`) and frozen corpus records captured from the reference
toolchain: **secondary constructors** — including the ORDER Kotlin specifies,
where the property initializers and the `init` blocks run interleaved in
declaration order and a secondary's body runs only after the constructor it
delegates to has finished; **interface delegation** (`class C(x: I) : I by x`),
which forwards `I`'s defaulted members too, so a default method calls the
DELEGATE's implementation rather than the delegating class's override, as
Kotlin specifies; a stdlib collection interface (`List`, `MutableList`, `Set`,
`Map`, …) implemented `by` a delegate forwards every member the class does not
declare, `[]` and `in` included, with `+=` the virtual `add`; **property delegation** through a custom `operator fun
getValue` / `setValue`, which receive the `thisRef` and a `KProperty` carrying
the property's name; **invoking the result of a call** (`f()()`, `lst[0](7)`,
`{ x: Int -> x }(9)`, `f.invoke(x)`, and a class declaring `operator fun
invoke`); and **the collection functions on a `String` receiver**, where the
result TYPE follows `kotlin.text` rather than `Iterable` — `"abc".map { … }` is
a `List<Char>` but `"abc".filter { … }` is a `String`, and `chunked`/`windowed`
answer a `List<String>`.

Three bugs surfaced along the way. Constructor selection needed the ARGUMENT
TYPES, not just the arity: with `class D(val a: Int, val b: Int = 5)` and
`constructor(s: String)`, `D("xyz")` matches both by arity. A class that writes
no primary constructor must prefer a no-argument SECONDARY over the implicit
primary. And the `ctor` harness mode found on its first run that an `init` body
rejected a `;` separator, because it was parsing statements directly instead of
through the shared block rule.

Also landed, with a new `equality` harness mode: **instance equality**, in all
three of the forms described above. A plain class now compares by reference
identity rather than structurally, and a declared `equals`/`hashCode` is
reached from every equality-based member instead of being ignored. Two
supporting changes made that possible. Container dispatch, `Set`/`Map`
construction, indexing and `in` moved from `Op::Extended` to the builtin table,
because fusevm's extension dispatch *takes* the handler out of the VM for the
duration of a call — so an override body running through a nested `vm.run()`
found no handler and every extension op it executed silently did nothing,
leaving it reading its own fields as `Undef`. And `Collection.containsAll` was
added, being equality-based and previously absent.

The widened generator immediately caught a bug older than the feature:
`mapOf`'s repeated-key collapse compared key HANDLES rather than Kotlin
equality, so `mapOf(D(1) to 1, D(1) to 2)` kept two entries — wrong for a
`data class`, a `List` key, or any declared `equals`, and right only for
primitives and `String`. Two more were self-inflicted and caught the same way:
`==` was short-circuiting on identity (Kotlin's `Intrinsics.areEqual` does not,
so a counting `equals` reported one call fewer than the reference toolchain),
and `Set`/`Map` equality compared elements with a bare `equals` where the JVM
goes through the hash-gated `containsAll`/`get`.

The `parity-fuzz` harness also stopped scoring a **barren** run as a pass: a
program the reference toolchain could not compile or run produces no output,
which compares equal to our own failure and used to count as agreement. Such
programs are now reported and counted separately, and they fail the run — which
is how the two generator name-collisions above were found rather than absorbed.

Also landed, with a new `operator` harness mode, closing a silent wrong answer
of the worst kind: the **operator conventions**. Kotlin's operators are not instructions bound to primitive
types — `a + b` *means* `a.plus(b)`, resolved against the left operand like any
other member — and lowering one to an arithmetic op coerced the receiver's
object handle to a number, so `listOf(1, 2, 3) - 2` evaluated to `-2.0`: a
collection operation answering with arithmetic. The whole family now resolves
(`+ - * / %`, `< > <= >=` through `compareTo`, `+=`/`-=` splitting `plus` from
the in-place `plusAssign`, `in` through `contains`, `..` through `rangeTo`,
`[]`/`[]=` through `get`/`set`, unary `-`/`!`, and `++`/`--` through
`inc`/`dec`), against a user class statically and against a `List`/`Set`/`Map`
at run time. An operator the stdlib does not define on a collection now fails
loudly rather than answering a coerced number. The generator had reached none
of this — it produced the arithmetic operators only between numbers and
strings, and named `hashMapOf`/`hashSetOf`/`sortedSetOf`/`groupingBy` not at
all — so the harness had stayed clean over a surface it never visited. Two inference gaps surfaced with
it, both a node the emitter typed one way and inference another: a bare
property read inside a method, and `super<T>.m()`.

Also landed: the **JVM collection constructors** — `HashMap`, `HashSet`,
`LinkedHashMap`, `LinkedHashSet`, `TreeSet`, `ArrayList` — and, with them, the
iteration order those classes actually have. A `HashMap` walks its bucket
TABLE, not its insertion sequence, so `hashMapOf("banana" to 1, "apple" to 2,
"cherry" to 3, "zebra" to 4)` prints `{banana=1, zebra=4, apple=2, cherry=3}`;
`hashMapOf`, `hashSetOf` and `sortedSetOf` had all been quietly answering in
insertion order. The table is modelled as Java builds it — a power-of-two
capacity sized from the element count or the default 16, the
`h xor (h ushr 16)` spread, and a stable ordering by bucket index that
reproduces the resize history — and validated against the reference toolchain
across every size from 1 to 24 for both `Int` and `String` keys. `groupingBy
{ }.eachCount()` landed alongside, lazy as Kotlin's `Grouping` is.

Also landed, with frozen corpus records captured from the reference toolchain:
**`enum class`** — constants with constructor arguments and members, per-constant
bodies over an `abstract fun`, `values`/`entries`/`valueOf`, the `name`
`toString`, and the `ordinal` ordering, so `sorted()` restores declaration order
and `compareTo` answers the ordinal DIFFERENCE the JVM's does. Constants are
singletons on the enum's companion, which is what makes their identity equality
fall out of the rule above rather than needing one of its own. Alongside them:
**properties declared without storage** in an `interface` or as `abstract val`,
satisfied by an `override val` constructor property or by a getter; and
**computed properties** (`val x: Int get() = …`), which have no backing field,
run per read, and dispatch virtually — which is how an interface's default
method reads a property each implementor computes.

Three more silent bugs surfaced with them. A **`when` subject that is an object**
compared heap HANDLES with the native op, so the first arm won whatever the
subject was — a `data class` subject included; the arm is an `==` against the
subject and now goes through the same object equality. `Owner.a == Owner.b`
**inferred neither side as an object** and took that same native path, as did a
comparison of two unannotated `object` properties holding instances. And an
**`object` property named through its owner while the object initialized**
(`val all = listOf(O.A, O.B)`, the shape the enum lowering emits) read the global
the singleton is not published to until every initializer has run.

`toString(radix)` and `toInt(radix)` were **dropping the radix argument** —
answering the base-10 reading, or throwing on a string valid in the base asked
for.

Also landed, with frozen corpus records captured from the reference toolchain:
**`StringBuilder`** — the first mutable JVM object in the heap, and the first
whose members split into a half that mutates and a half inherited from
`CharSequence`. Every mutator (`append`/`appendLine`/`insert`/`delete`/
`replace`/`deleteCharAt`/`reverse`/`clear`) answers the RECEIVER, so a chain
keeps building one object; `setLength`/`setCharAt` answer `Unit`, and
`setLength` pads with NUL (`\u0000`) when it grows. The content is held as UTF-16 code
units rather than a Rust `String`, because every index a builder takes is a JVM
`char` offset and the two disagree the moment a supplementary character appears
— `StringBuilder("a😀b")` has `length` 4, `[1]` is the high surrogate, and
`deleteCharAt(1)` leaves half a pair, none of which a `String` can represent.
`reverse` keeps each surrogate pair facing forward the way
`AbstractStringBuilder` does. `capacity()` is modelled too, growth policy
included (16 by default, `text.length + 16` from a text,
`max(2 * cap + 2, needed)` on an append that does not fit). The read-only half
is delegated to the `String` members rather than written twice. Alongside it:
**`buildString`/`buildList`**, which desugar to `apply` over a fresh builder so
the block's unqualified `append`/`add` is the receiver-scope machinery that
already existed; **`listOfNotNull`** and the `filterNotNull` member; the bulk
mutators **`addAll`/`removeAll`/`retainAll`**, each answering whether the
receiver CHANGED; and the top-level **`repeat`** and the preconditions
**`require`/`requireNotNull`/`check`/`checkNotNull`/`error`/`TODO`**, whose
message block runs only on the failing path and whose `NotImplementedError`
descends from `Error`, so `catch (e: Exception)` does not catch it.

Two bugs surfaced with them. A generic call whose only argument is a trailing
lambda (`buildList<Int> { }`) was **rolling its type-argument list back** — the
scan required a `(` immediately after the `>` — so the whole call re-parsed as a
chain of comparisons and failed on the name. And `StringBuilder(…)` inferred as
an untyped value made `==` **coerce two heap handles** and answer `true` for any
two builders, the same class of bug the `Pair` constructor had; a
`StringBuilder` overrides neither `equals` nor `hashCode`, so identity is the
whole contract.

The hand-assigned host dispatch ids are now **guarded by a test that reads them
back out of the source**. Nothing had been checking them: `register_builtin`
overwrites by id, so two ops that both reach for the next free number merge
without a conflict and the later handler silently replaces the earlier one. The
guard fails on a duplicate id, on an id with no dispatch home or two of them,
and on an emit site that routes an id through the wrong table.

A **type argument written down in source** now carries its width. The
construction site was the only source the frontend read, so `fun mkInt():
Box<Int>` reached `mkInt().v * 2000000000` untyped and answered
`131072000000000` where the reference toolchain wraps to `-1811939328` — and the
same for a parameter, a property of another class, a generic supertype, a
top-level or local annotation, and a cast. Two holes in the CONSTRUCTION path
closed with it: a call that selects a secondary constructor was matched against
the primary's parameters (it now asks the same selector the emitter uses), and a
body property (`class Box<T>(v: T) { val w: T = v }`) is not a constructor
parameter, so nothing had fixed its argument.

The generator declared no written-down type argument anywhere, so a clean run
said nothing about any of it. Widened, it reports **12 divergences over 1080
probes** against the pre-change binary. The barren bucket is now split by WHY
the reference toolchain gave no answer — a program `kotlinc` REJECTS is a
generator bug, one it compiles and then aborts is not — and the split
immediately paid for itself: the widened generator emitted a probe whose
declaration gate missed a transitive dependency, and the run reported it rather
than scoring it clean.

Also landed, from auditing what the harnesses cannot see rather than what they
report: **the `List` implementation a fault names** and **the `,` grouping
flag**. Kotlin's `List` is an interface over four JVM classes and every one of
them words an out-of-range index differently, but one `HeapObj::List` carried
all four, so five of the six shapes answered an array-backed
`ArrayIndexOutOfBoundsException` — including `mutableListOf(1)[9]`, where the
JVM raises the plain one, and `listOf(1)[9]`, where a `SingletonList` says
`Index: 9, Size: 1`. A provenance tag on the handle now picks among them, and
because the read-only members re-optimize at 0 and 1 elements, the tag records
WHICH member built the list rather than testing its length. `"%,d"` was an
`UnknownFormatConversionException` outright; grouping now reaches `%d` and `%f`
and is refused on the five conversions the JVM refuses it on.

A third came out of auditing the README's own claims rather than the code:
`copy` on a receiver with no written-down type — `xs.map { it.copy(y = 5) }`,
the canonical Kotlin update — was an unresolved reference in every argument
form, because `copy` is GENERATED and so appears in no candidate set for the
runtime-tag dispatch that carries declared methods. It now gets that switch
built over the program's data classes, with each arm binding the names against
its own parameter list and calling that class's primary constructor, so an
`init` block, a body property and a `: Super(…)` header all re-run on the copy
exactly as Kotlin's generated `copy` makes them.

Four harness gaps closed with them, every one of the kind a green run hides. The
differential fuzzer ran its oracle under whatever JVM and locale the shell
exported — so on a JDK 17 machine it compared this frontend against a JDK 17
Kotlin, and on a `de_DE` one it read `3,14` as a frontend bug; it now measures
BOTH launchers' JREs (the compiler's answer is folded into the class file, the
runtime's is not, and the same file across 17/21 gives four distinct answers)
and refuses below 21. `file.encoding=UTF-8` stopped pinning the console in
JDK 19, which moved onto `stdout.encoding` — under `LANG=C` the capture script
would have frozen `caf?` for `café`, so both console streams are pinned now
too. The replay test's `n > 0` floor became a real one, and it now checks the
frontend's exit code and stderr rather than one success bit.

And the capture script itself was minting expectations no JVM ever produced. It
read the oracle's output through a command substitution, which strips every
trailing newline, then put exactly one back on the assumption that a probe ends
in a single `println` — so `print("x")` would have frozen as `x\n` and
`println("a"); println(); println()` as `a\n`, silently dropping two blank
lines. A frozen line like that is indistinguishable from a real one on the
replay side, and the only way to make it pass is to break the frontend to match
it. The bytes are read off disk now, and the three shapes that expose it are in
the corpus. Nothing already frozen was affected: the audit that found it replays
frozen records through a live JDK 21 toolchain while reconstructing the
expectation the OLD way, and every record it has reached agrees byte for byte —
which is the same statement as those records ending in exactly one newline. The
defect was latent, waiting for the first probe that used `print`.

The round after it turned the same question on the frontend's own source: not
"did the capture record the reference faithfully" but **"is the reference
written down here at all"**. A version gate cannot see a string frozen in an
implementation file, and a sweep of every exception message, type name and
`toString` form in `src/` found four families that no JVM produces — measured
against JDK 17, 21 and 26 to rule out "an older dialect" as the explanation.
`NegativeArraySizeException` was raised bare where every JVM names the length it
was asked for; `UnknownFormatConversionException` was raised bare where the JVM
always names a character (and names the one right after the `%` when the spec
runs off the end); `intArrayOf(1, 2)` rendered `[Ljava.lang.Integer;@…`, the
BOXED descriptor, where an `int[]` renders `[I@…`; and a failed cast on a
container answered `class List cannot be cast to class String`, a sentence with
no JVM behind it — the real class depends on how the handle was built, and that
provenance was already recorded for the index diagnostics. The escape table was
the same defect one layer down: written out twice, with only the `Char` copy
carrying `\u`, so `"A"` lexed as the five characters `u0041` while
`'A'` lexed as `A`. There is one table now.

Alongside it, a sweep of the mappings that share a NAME with the reference but
not its behaviour. `partial_cmp(…).unwrap_or(Equal)` is not `Double.compare`: it
scores every NaN comparison as a tie and cannot separate `-0.0` from `0.0`, so
`sorted()` left NaN where it lay and `compareTo` answered 0 where the JVM
answers 1. Rust's `==` on two `f64`s is not `Double.equals` either — the boxed
form compares `doubleToLongBits`, which is the exact reverse on those same two
values, and it is what every membership test uses, so `listOf(NaN).contains(NaN)`
was false and `setOf(0.0, -0.0).size` was 2. `floor(x + 0.5)` is `Math.round`'s
documentation and not its implementation; the addition itself rounds
`0.49999999999999994` up, which is the JDK 8 bug the current algorithm was
written to fix, so the JDK body is ported here now. `f64::max` ignores NaN where
`Math.max` propagates it. `coerceIn` clamped a crossed pair to a bound instead
of refusing it. `char::is_whitespace` is Unicode's `White_Space` property, and
Kotlin's predicate is Java's union, which differs at both ends — it counts
`U+001C`–`U+001F` and does not count NEL. And `f64::from_str` is not
`Double.parseDouble`: Java takes a `d`/`f` suffix and hexadecimal floating
point, Rust takes `inf`, and only one of them has an `empty String` message.

The `sorted…` family turned out to be mis-tabulated in the same way. Its
provenance row claimed an `ArrayList`, on the reading that a sorting member
builds its own; measured, `Iterable.sorted` takes the `Collection` fast path and
comes back wrapping a bare array, so it raises the ARRAY subclass exactly as a
list literal does — and a RANGE receiver, being `Iterable` and not `Collection`,
is the one case where the old row was right.

Two more rows surfaced when the round's three standing items were re-judged
against the same question. `buildList { … }` hands back a
`kotlin.collections.builders.ListBuilder`, which collapses at no size and words
its bounds fault lowercase and comma-separated, `index: 9, size: 2`, where every
other `List` says `Index 9 out of bounds for length 2`. And `listOfNotNull`
declares two overloads that hand back different classes, with ARITY deciding —
the vararg one is `filterNotNull()`, a plain `ArrayList`; the one-argument one
is `if (element != null) listOf(element) else emptyList()` and collapses like a
literal. The provenance table had claimed `listOfNotNull` for the read-only row,
which is neither of those, and nothing implemented even that.

The `step` infix had the same shape as the escape table, one level up. Kotlin
declares a single `IntProgression.step`, and only the infix spelling reached the
parser's node for it — so `(1..5).step(2)` answered `unresolved reference` and
the "Step must be positive" diagnostic behind it was unreachable through half
its call sites. The method form rewrites to the same node rather than growing a
second lowering.

Four assertions that could not fail went with them. `stderr.contains(
"IndexOutOfBoundsException")` cannot tell the plain subclass from the array one
— it is a substring of both — cannot see the detail message, and passes whether
or not the `Exception in thread "main"` report line was written at all. Those
now compare the whole line, across the five list shapes that word the same fault
five different ways.

The round after that asked a third question of the same corpus: not "was the
reference recorded faithfully" and not "is the reference written down here at
all", but **"can the program CATCH what it is told"**. A fault whose value
matches is still a divergence when the shape around it does not, and there are
two ways for that to happen.

The first is a **fault that is not a throwable at all**. A Rust stack overflow
is `SIGABRT` — nothing unwinds, and no `catch` can see it — where Kotlin raises
a perfectly ordinary `StackOverflowError`. Eight programs aborted that way.
Four went through the re-entrant `vm.run()` that a closure body, a `toString`
override or a lambda-taking member each need: one level of Kotlin recursion
costs one Rust frame of the whole dispatch loop, about 100 KB of it, so the
platform's default 8 MiB main-thread stack ran out somewhere between depth 50
and depth 100. The run now happens on a thread whose 512 MiB stack is reserved
up front, and the nesting is capped below what that stack can take, so the
failure is raised rather than hit — usable depth up roughly 30×, and what
remains is catchable. `StackOverflowError` sits under `VirtualMachineError`
where it belongs, so `catch (e: Exception)` correctly does NOT claim it.

The other four were the display walk, and the JVM does not answer them all
alike. `AbstractCollection.toString` compares each element against `this` —
reference identity, the immediate receiver, one level — so a list that holds
ITSELF renders `[(this Collection)]` and a map `{k=(this Map)}`, while `a`
holding `b` holding `a` has no check to save it and raises. Implementing only
the first half is what makes the two differ here the way they differ there.

The second way is a **right message under a class the hierarchy never heard
of**, which is exactly the defect a message audit cannot see. Every
`java.util.Formatter` fault already produced the JVM's wording to the character,
and every one of them was catchable only as `Throwable`: none was declared
under `IllegalFormatException`, so `catch (e: IllegalArgumentException)` — which
the reference answers YES to for all six — saw nothing. Auditing the family for
its class turned up three faults that were not raised at all but answered
instead: `"%d %d".format(1)` read `1 0`, because an exhausted argument list
became a hole that `to_int()` reads as `0`; `"%d".format("x")` read `0`, because
a conversion was untyped and coerced its operand; and a width too big for an
`int` became NO width, so `"%99999999999999999999d"` printed `1` and
`"%4294967296d"` tried to pad to four billion characters and never came back.
`%b` was a truth test where the JVM has a null test, so `"%b".format("x")` read
`false`. A null argument was coerced through the conversion instead of printing
`null`.

The same question over the sequences found a message following the
REPRESENTATION rather than the type: kotlinrs materializes a bounded sequence
into a `List`, and `listOf<Int>().asSequence().first()` said `List is empty.`
where Kotlin says `Sequence is empty.` A sequence view is tagged now — not as a
`List` implementation row, because that table names which JVM `List` class a
handle is and a `Sequence` is not a `List` of any class — and the tag survives
`map`/`filter`/`drop` (which answer a `Sequence`) without surviving `toList`
(which does not). Finding it also turned up why it was missing: the dispatch
site for the shared ordered members re-derived the receiver's kind with a match
of its own rather than asking the one function that knows, and the two answers
had drifted. There is one derivation now.

Alongside them, the census that a green test suite cannot perform on itself:
can any test in `tests/` execute ZERO assertions and still report PASS? The 224
language tests came back clean — the only two whose assertions all sit inside a
loop iterate over inline array literals, which cannot be empty — but the
source-scraping guards did not. `compiler_emits_each_id_through_its_own_table`
matches the literal text `Op::CallBuiltin(KT_` in the compiler; renaming that
needle left the test **green** while the other five still ran, because both of
its loops then iterated over nothing. A guard that goes quiet exactly when the
thing it guards has moved is the worst failure a guard can have, and every other
parser in that file already asserted its own yield. Both halves are floored now,
and the same rename fails loudly.

And the provenance question was re-asked of the whole corpus rather than a
sample: all 635 records re-minted from a live JDK 21.0.12 toolchain and compared
byte for byte, with **no fabricated pin found**. That audit is
`scripts/reverify-parity.sh` now instead of an ad-hoc step — it is the only
check there is, since the replay test never runs the oracle, and it states which
JVM it resolved for the compile step and for the run step before it compares
anything.

The round after that found the same shape one argument in rather than one member
in: **a parameter that was accepted and thrown away.** `ignoreCase` is declared
on a dozen `String` members; eight of them took it positionally, every one of
them refused it by name, and none of them read it — so
`"abcabc".indexOf("B", 1, true)` compiled, ran, and answered `-1`. Twelve
programs answered a plausible wrong value that way, `split`, `replace`,
`startsWith`, `endsWith`, `contains` and `Char.equals` among them.

What the flag MEANS was measured rather than recalled, because two characters
separate the real rule from the one it is easy to write. Folding through the
uppercase — `lowercaseChar(uppercaseChar(c))` — and folding the character
directly disagree on exactly two `Char` pairs in the whole range,
`U+03D1`/`U+03F4` and `U+0130`/`U+0131`, and the reference calls both pairs
equal under every member that takes the flag. `equals` and `compareTo` had been
reading the flag and implementing it as a comparison of two `lowercase()`d
strings, which is that wrong rule; `compareTo(other, ignoreCase)` is in fact the
JVM's `CASE_INSENSITIVE_ORDER`, a code-point walk bounded by the shorter
receiver's UTF-16 length, and three measurements are needed to tell it apart
from the three implementations it resembles.

The case mappings underneath were wrong for 2 076 characters, found by printing
every one of them for all 65 536 `Char`s and diffing: Rust exposes Unicode's
FULL mappings and the JVM's `Character` uses the SIMPLE ones. Every surrogate
half answered `U+FFFD` instead of itself; the 27 Greek letters with a subscript
iota answered themselves instead of their titlecase form; and `U+0130`
lowercased to itself instead of to `i`. `Char.titlecase()` was wrong for 77 more
— when the full uppercase expands, the result is that uppercase with everything
past its first character lowercased again, so `'ß'` titlecases to `"Ss"` and not
`"SS"`. All six case members now agree with the oracle over the entire `Char`
range. `regionMatches`, `removeSurrounding`, `commonPrefixWith`/`SuffixWith`,
the four `…AnyOf` searches, `coerceAtLeast`/`coerceAtMost` on `String` and
`takeLastWhile`/`dropLastWhile` were absent and are measured in; a randomized
differential run over an alphabet of the awkward characters is what caught the
first draft of the `…AnyOf` family reading its `startIndex` as a character index
rather than a UTF-16 offset.

The round after that took the three spellings that did not PARSE, and two loops
that were quadratic.

`::` did not lex, so every callable reference was `unexpected token Colon`.
Kotlin's definition is that a reference denotes a FUNCTION, so it lowers to the
lambda that calls it — arity from the callee's signature, body one call with the
synthesized parameters forwarded — and capture, dispatch and passing it to
`map`/`filter`/`fold`/`sortedBy` are then the closure path that already existed.
All three receivers resolve: `::inc` / `::C` / `::println`, the UNBOUND
`C::twice` / `C::v` / `String::length` whose function takes the receiver as its
first parameter, and the BOUND `c::plusN` / `bump()::length`, whose computed
receiver is pinned to a temporary so it is evaluated once where the reference is
written rather than once per invocation. `Type::class` is not covered.

`{ (k, v) -> … }` — the spelling `Map.map`/`filter`/`forEach`/`sortedBy` are
almost always written with — was a parse error. Kotlin defines the group as ONE
parameter whose components are unpacked in the body, so it lowers to a synthetic
parameter plus the `componentN` destructuring node `val (k, v) = e` already
produced, and needs no new runtime. The type-annotation scan needed a matching
stop, since an annotated last component swallowed the group's closing paren and
rolled the whole parameter list back.

And two resolution rules stopped at FILE scope while working inside a function.
A top-level property copied its class from the type ANNOTATION alone, so
`val p = C()` carried none — and the operator conventions read exactly that
field, so two objects that answered `K3` held in locals failed to compile held
in top-level `val`s. A top-level `val` holding a lambda was not callable at all,
because every remaining resolution arm looks for a callable DECLARATION and a
property is not one; a top-level `fun` of the same name still wins, as it does
on the reference.

The two quadratic loops were both the way a Kotlin program grows a collection.
`MutableList.add` ran a full membership probe — a whole-collection scan that
re-enters the VM for a user `equals` — and discarded the result: only a `Set`
needs it. `StringBuilder` dispatch cloned the builder's entire content before
looking at the member name, so `append` copied the whole string it was appending
to on every call, where only `toString` and the inherited `CharSequence`
delegation need the content at all. 20 000 `xs.add(i)` calls went from 15.13 s
to 0.04 s and 200 000 appends from 8.10 s to 0.61 s, both from four times the
work per doubling to two.

The round after THAT took the loop shape, the `Float` width, and the third
quadratic loop.

Every loop kotlinrs emitted closed with an unconditional `Jump` back to a test
at the top, and fusevm's tracing JIT closes a trace only on a CONDITIONAL
backward branch — so no Kotlin loop had ever run native code however hot it got.
`while`, `do`/`while` and both `for` forms now lower ROTATED: the test emitted
once as an entry guard and once at the bottom as a conditional back-branch, the
same number of evaluations and one jump per iteration fewer. An `if` or `when`
STATEMENT was separately compiled for its value and popped, which puts a
`LoadUndef` the JIT refuses on the else path, so one `if` in a loop body took
the whole loop out of the tracing tier; both statement forms are stack-neutral
now. `kotlin --tiers` reports `traced=true` and `reaches native code true` for
all three loop shapes where it reported `false` for every one of them, and a
30 000 000-iteration `while` went from 147.33 s to 0.02 s.

`Float` was an alias for `Double`. It is a static type of its own now, so the
`f` suffix rounds at the literal, arithmetic on two `Float`s rounds ONCE at 32
bits rather than computing in `f64` and narrowing after, and display goes
through `Float.toString`'s 32-bit shortest-repr: `1.0f / 3.0f` is `0.33333334`,
`(0.1f).toDouble()` is `0.10000000149011612` and `16777217.0f * 0.2f` is
`3355443.2` — which the narrow-after route cannot produce. Rendering needed the
JVM's own decimal selection rather than Rust's shortest-round-trip, in two
places that both show: a scientific mantissa carries at least one fractional
digit (so `Float.MIN_VALUE` is `1.4E-45`, not `1E-45`), and an exact tie breaks
to the even last digit (so `3355443.25f` is `3355443.2`, where Rust rounds away
from zero). Both rules apply to `Double` too, which is what lets
`Double.MIN_VALUE` — `4.9E-324` — be resolved at all.

The round after that carried the width into the positions that erase it. A
`Float` and a `Double` are the same `Value::Float`, so one that outlived its
static type — a `List` element, a `Map` key, an `Any` binding, a `data class`
property, a lambda's result — rendered through `Double`'s rules. It is boxed
now, as a heap object holding the `f32` itself, at the same points the JVM boxes
into `java.lang.Float`; the `Char` tag scheme does not transfer, because a
`Char`'s 16-bit payload fits beside a tag inside the `u32` a handle carries and
an `f32`'s 32-bit payload leaves nothing for one.

`m[k] = v` on a `MutableMap` was the third, and it was the data structure rather
than a redundant call: a `Map` is an association `Vec` because iteration order
is observable three different ways, and key equality routes through a user
`equals`/`hashCode` that re-enters the VM. A key index now sits BESIDE that
`Vec` as an accelerator — every candidate it names is confirmed with the same
equality the scan used, a key it cannot represent takes the whole map back to
the scan, and the ordered `Vec` is untouched, so iteration order is unchanged by
construction. 20 000 puts and reads went from 38.25 s to 0.15 s, and the shape
holds out to 640 000 (0.56 s / 1.18 s / 2.52 s / 4.91 s per doubling from
80 000).

The round after that closed the `Int`/`Long` erasure the way the `Float` one had
been closed, and the reason it had been left open — "boxing every `Long` would
cost the common integer path" — was wrong. Nothing on that path passes through
the boxing hook. Measured with both binaries frozen and the two arms
interleaved, nine repetitions, minimum reported:

| program | before | after |
| --- | --- | --- |
| 160 000 000 iterations of `Int` arithmetic | 0.11 s | 0.11 s |
| 300 000 `Long`s appended to a `MutableList` | 0.39 s | 0.45 s |

The native integer loop is unchanged to the digit; the cost is 15% and it lands
where the box does, on a `Long` entering a position that keeps no type. Three
other programs — a `MutableList<Int>` fill and walk, a map fill, a
`StringBuilder` append loop — moved in BOTH directions between two runs at load
30-60 and are reported as noise rather than as a result.

The two collections that do NOT iterate in insertion order — `hashMapOf`/
`hashSetOf` and `sortedMapOf`/`sortedSetOf` — stayed quadratic after that, and
for a different reason: every mutation re-ranked all `n` keys to keep the stored
sequence in bucket order. That order is a property of what a READER sees, so it
is computed when one looks, which is what `java.util.HashMap` does — a put drops
the entry in a bucket and the table is walked when something iterates it. A
mutation now records one bit; the readers that consume an order restore it.

Measured by running the two binaries INTERLEAVED, three repetitions per cell,
reporting the minimum — the machine is shared, and contention can only add time.
`m[i] = i * 2` for each `i`, then `m[i]` back:

| n | `mutableMapOf` | `hashMapOf` before | `hashMapOf` after | `sortedMapOf` before | `sortedMapOf` after |
| --- | --- | --- | --- | --- | --- |
| 5 000 | 0.04 s | 1.39 s | 0.04 s | 2.97 s | 0.05 s |
| 10 000 | 0.07 s | 6.07 s | 0.08 s | 14.15 s | 0.10 s |
| 20 000 | 0.13 s | 23.18 s | 0.13 s | 20.45 s | 0.13 s |
| 40 000 | 0.36 s | — | 0.28 s | — | 0.29 s |
| 80 000 | 0.56 s | — | 0.81 s | — | 0.53 s |

The before column stops at 20 000 because one run past it is minutes. Its shape
is 4.4x then 3.8x per doubling for `hashMapOf`; the `sortedMapOf` 10 000 cell
caught a load spike and reads high against its own 20 000, which is why the
comparison to make is 5 000 -> 20 000 — 6.9x for four times the data. After,
every column doubles with the input out to 40 000; the 80 000 `hashMapOf` cell
varied from 0.81 s to 1.32 s across repetitions and is reported as the minimum
rather than trusted to three digits.

Also landed: **`: super(args)` from a secondary constructor**, in a class that
declares no primary constructor — `class Kid : Base { constructor(n: Int, t:
String) : super(n) { tag = t } }`, the shape of every `Exception` subclass with
more than one constructor. Each such secondary gets a constructor of the
primary's shape over the same class, taking the secondary's own parameters,
which is what the superclass arguments are written in terms of; the body
properties and `init` blocks run once, between the superclass constructor and
the secondary's body, as Kotlin orders them. With it, a superclass constructor
is now SELECTED rather than assumed: a `: Super(args)` header, or a
`: super(args)` clause, picks the primary or the secondary of `Super` that the
arguments fit — by arity, then by parameter type, with defaults filled — exactly
as a `Super(args)` call site does, so `class NotFound(w: String) :
AppError("$w not found", 404)` reaches `AppError`'s two-argument secondary and
`constructor() : super()` reaches a no-argument one. On the in-place
initialization scheme every secondary also has an `into` form that runs over
the already-allocated instance, which is what lets a grandchild chain through
it. A secondary that says `super(…)` beside a primary constructor is rejected
with Kotlin's own diagnostic (`primary constructor call expected`); the four
corpus records that pin the rest were captured from the reference toolchain.

Next: type-parameter bounds, and a growing standard-library surface —
alongside the sibling parity tooling (LSP/DAP, reference generator, differential
harness). Open divergences are tracked in [BUGS.md](BUGS.md); the round-by-round
record continues in [CHANGELOG.md](CHANGELOG.md).

## [0xFF] LICENSE

MIT. See [LICENSE](LICENSE).
