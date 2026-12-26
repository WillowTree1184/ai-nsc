# Official LanguageSpecification update — 43e58c1 review

Pulled `docs/LanguageSpecification` from
`NovaSharpCommunity/LanguageSpecification` (`developing`):

```text
175f034 -> 43e58c1
docs/specification/zh-cn.md: +2599 / -2037
```

## Version header

The first submission (`8269d7e`) was force-updated to `43e58c1`; the only
change between them is the file title, corrected from **Beta 1.0** to
**Beta 1.1**. This now matches the commit message and settles the version
label: the new baseline is **NovaSharp Beta 1.1**.

## Example count

The official file contains **106** `novasharp` blocks (local Draft 1.1732
had 103). A `check` smoke test of all 106 finds 20 failures; several are
fragments/top-level-only examples, but the following are real compatibility
gaps with the current compiler:

| Official line | Current error | Cause |
| --- | --- | --- |
| 985, 1209, 1731, 10490 | statements outside function bodies | top-level/example fragments |
| 1078 | `'this' is only available in methods` | instance function-constant rules changed |
| 2043 | `cannot convert '(,wildcard)' to '(boolean)'` | function/overload example uses new rules |
| 3412 | unknown static backing field | field/backing changes |
| 4680, 5657, 9165 | binary operators take exactly two parameters | operator notation changes / static defaults |
| 5403 | unknown name `Error` | `Exception` renamed to `Error` |
| 5968 | unknown name `Attribute` | custom Attribute base rules |
| 6332, 9018, 9078 | extension function constant must be method/static fixed | instance function constants / extensions |
| 7851, 7954 | unknown name `OutOfRangeError` | exception renaming |
| 10663 | `'use' requires a module name` | example fragment |
| 11658 | `Object` already declared | duplicate example definition |

## High-impact semantic changes vs Draft 1.1732

1. **Arrays become reference types** (§3.7.1). Array type constructors and
   array parameter expansions now use `ConstructTargetType`.
2. **`~` replaces unary `^`**; `^` is binary XOR only. `&`, `|`, `^`, `~` are
   now overloadable, increasing overloadable operators to 16; the operation
   shorthand `operate +(params): Type` is removed in favor of
   `operate +: (params) Type`.
3. **Exception/error renames** (§5.12.1, §15.2):
   `Exception` -> `Error`, `NotImplementedException` -> `NotImplementedError`,
   `DivideByZeroException` -> `DivideByZeroError`,
   `OutOfRangeException` -> `OutOfRangeError`.
4. **NOLAA naming** (§5.2, §12.1, §15.2):
   Attribute/type `NOLAA` -> `Nolaa`; `NOLAAMode` -> `NolaaMode`.
5. **Instance function constants** (§13.1, §3.9.3): stored in instance layout
   and called through member access; no instance-level function constant
   symbols. Interfaces use method contracts.
6. **Fixed fields** (§3.9.1, §5.5): only direct class/structure members;
   multiple assignment allowed inside `construct`; no assignment after
   construction; value-type fields cannot self-reference, reference-type
   fields may.
7. **`uninitialized`** is now allowed as the initializer of a non-fixed-field
   constant (§2.6.13/§5.5).
8. **Trap/throw** (§5.12.1/5.12.4): throw value is bound into trap storage;
   throw in a `catch` runs the current `finally` and then goes to the outer
   trap; throw in `finally` goes outward. Names `Error` used throughout.
9. **Main** (§14.1/14.2): return type must be empty or `integer(4)`; empty
   return means exit code 0.
10. **Attributes** (§5.2/§15.2): custom Attribute classes, positional
    constructor mapping, array parameter expansion for string arguments,
    `Clobber.Resource`, `AttributeTargetKind.Assembly`.
11. **Name mangling** (§13.2): `this` is included in contract list at its
    declared position, not necessarily first.
12. **Memory/storage** (§12): global storage period, implicit heap allocation
    units for unbound construction arguments, revised NOLAA allocation-unit
    definition.
13. Many examples/examples were repaired (missing `return`, operator
    notation, `CreateGetter` return type, custom Attribute/class declarations).

## Recommendation

Do not silently switch the compiler baseline. First confirm the authoritative
version label (Beta 1.0 vs Beta 1.1), then start a fresh migration task against
this official text. The current branch still targets
`local-spec/Draft 1.1732.md`; its 494-test baseline and D1/D6/D7 fixes are
independent of this pull.
