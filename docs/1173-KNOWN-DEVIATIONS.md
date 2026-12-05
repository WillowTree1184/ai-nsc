# Draft 1.1732 known deviations — inventory and locations

Branch: `support/local-temp-version`  
Authoritative draft: `local-spec/Draft 1.1732.md` (git-ignored)  
Inventory date: 2026-12-05  
Status: **open**; the branch is not merged to `main`.

This file is the authoritative deviation register for the Draft 1.1732
temporary branch. `docs/COVERAGE.md`, `docs/CONFORMANCE.md`, `docs/AUDIT.md`
and `docs/FINAL-AUDIT.md` describe the earlier `main`/Beta 1.1 baseline; they
are not the source of truth for this branch.

Summary:

| ID | Kind | Severity | Status | Blocks merge |
| --- | --- | --- | --- | --- |
| D1 | Compiler implementation: float→decimal precision | High | Open | Yes, unless an exception is approved |
| D2 | Draft defect: 1 non-program example | — | External | Yes, pending draft clarification |
| D6 | Compiler implementation: array-target binding width | Medium | Open | Yes |
| D7 | Compiler implementation: extension lambda-initialized function constants | Medium | Open | Yes |
| D4 | Superseded Beta 1.1 tests | Low | Transitional | No |
| D5 | Coverage/process gaps | Low | Open | No, but noted in the release checklist |

D3 from the 1.1731 inventory (six incomplete `Main` demonstrations) is
**closed**: Draft 1.1732 adds the missing `return 0;` statements, and all 30
whole programs now pass semantic analysis and code generation.

D6 and D7 are additional compiler gaps found by spot-checking normative
fragment examples; they were not covered by the whole-program example audits.

---

## D1 — float→decimal conversion is not correctly rounded

**Classification.** This is a **compiler implementation deviation**, not a
language-standard defect. The language standard needs no change: it already
requires correctly rounded conversion (see below). The fix belongs in the
compiler.

**Rule.** `local-spec/Draft 1.1732.md:1521` requires conversions between
decimal floating types and other basic types to round per IEEE 754-2008.
`local-spec/Draft 1.1732.md:10810` requires decimal(4/8/16) to use BID.

**Behavior.** The implementation converts a binary float to decimal by
scaling it to an integer coefficient, converting that coefficient through
`__bid*_from_int64`, and dividing by `10^N`:

- `src/codegen.rs:8057` — `convert_float_to_decimal`
- `src/codegen.rs:8112` — digit cap: decimal32 `7`, decimal64 `16`,
  decimal128 `18`
- `src/codegen.rs:8117` — `10f64.powi(digits)` scaling
- `src/codegen.rs:8418` — cast dispatch for `float → decimal`

The `i64` intermediate coefficient is the limiting factor. A correctly
rounded binary64 → decimal128 conversion requires up to **34 significant
digits**, not 18. Decimal **literals** are not affected: they are encoded
directly as BID constants by `src/codegen.rs:8958`
(`decimal_literal_constant`), up to 34 digits.

**Reproduction.** Binary64 `0.1` has the exact value
`0.1000000000000000055511151231257827021181583404541015625`; rounded to
decimal128 it is `0.1000000000000000055511151231257827`. The current
conversion produces `0.100000000000000006`, so this correctly rounded
comparison currently returns 0 instead of 1:

```novasharp
fixed Main: () integer(4)
{
    local f: float(8) = 0.1;
    local converted: decimal(16) = f as decimal(16);
    local exact: decimal(16) = 0.1000000000000000055511151231257827;
    if (converted == exact) { return 1; }
    return 0;
}
```

The reproduction is kept as an explicitly ignored regression:
`tests/known_deviations_1173.rs` (test
`float_to_decimal128_is_correctly_rounded`, run with
`cargo test --test known_deviations_1173 -- --ignored` to observe the
deviation). Existing positive coverage:
`tests/e2e_exec.rs:6331` (`draft_1173_float_to_decimal_conversions`) checks
1.5 / -2.5 / NaN only.

**Impact.** Decimal arithmetic, comparisons, literals, decimal→float and
integer→decimal are unaffected. The deviation is limited to runtime or
non-constant `float → decimal` casts, where results can differ from the
correctly rounded decimal by one or more units in the last place.

**Fix direction.** Implement binary→BID correctly rounded conversion without
an `i64` coefficient bound, e.g. exact decomposition of the binary mantissa
plus big-integer decimal rounding, or a correctly rounded string path.
Remove the `#[ignore]` and make the regression above pass. Do **not** change
the language standard to accommodate the current implementation.

**Tracking.** `docs/1173-CONFORMANCE.md`; migration checklist
`docs/1173-MIGRATION.md`.

---

## D6 — Array extension target bindings lose their declared cardinal width

**Classification.** Compiler implementation deviation; the language standard
needs no change.

**Rule.** `local-spec/Draft 1.1732.md:3494-3503` defines `ArrayTarget` and
requires target-binding names to be compile-time cardinal constants; the
example at §3.9.3 (`extension for [length: cardinal(4)] T`, a `get` returning
`length` as `cardinal(4)`) demonstrates that the declared binding type is the
type of the bound name.

**Behavior.** The array-extension template records the binding's type
(`src/sema/check.rs:918-940`) but instantiation stores only the numeric length
(`src/sema/check.rs:13420-13443`) and declares the name as a constant value
without its type (`src/sema/check.rs:1414-1419`). Name resolution therefore
defaults the value to the platform `cardinal` width (`cardinal(8)`).

**Reproduction.**

```novasharp
extension for [length: cardinal(4)] T
{
    public fixed Length: (&this: [length] T) cardinal(4)
    {
        return length;
    }
}

fixed Main: () integer(4)
{
    local values: [4] integer(4) = { 1, 2, 3, 4 };
    return values.Length() as integer(4);
}
```

Current diagnostic:

```text
error: expected 'cardinal(4)', found 'cardinal(8)'
```

The correctly typed result should return 4. The regression is kept ignored in
`tests/known_deviations_1173.rs`
(`array_extension_binding_keeps_its_declared_cardinal_type`).

**Fix direction.** Preserve the resolved binding type alongside the length in
the array-extension template/instantiation and resolve the binding name with
that type.

---

## D7 — Extension function constants reject lambda initializers

**Classification.** Compiler implementation deviation; the language standard
needs no change.

**Rule.** `local-spec/Draft 1.1732.md:1026-1069` defines function literals and
their captures; the §2.6.12 examples initialize `fixed` function constants
with `= (params) Ret => Block`, including inside extension blocks (e.g. the
`Calculator.CreateGetter` example). `§3.9.3` permits extension function
constants as methods or `static fixed` constants.

**Behavior.** Top-level function constants accept lambda initializers, but the
extension path in `src/sema/check.rs:1180-1190` only accepts a `Block` and
reports `function values in extensions are not implemented yet` for the
expression form.

**Reproduction.**

```novasharp
class C
{
    public X: integer(4);

    extension
    {
        public fixed Get: (&this: C) integer(4) =
            (&this: C) integer(4) => { return this.X; };
    }
}

fixed Main: () integer(4)
{
    local c: C = C();
    c.X = 5;
    return c.Get();
}
```

Current error:

```text
error: function values in extensions are not implemented yet
```

The correct result is 5. Kept ignored in `tests/known_deviations_1173.rs`
(`extension_function_constant_accepts_a_lambda_initializer`).

**Fix direction.** Desugar an extension function constant's lambda initializer
the same way as the top-level function-constant path, or accept the
expression and create a method/constant implementation from its literal.

---

## D2 — One draft example block is not a valid program

This is a defect in the draft, not compiler acceptance. It is the only
example skipped by `every_1173_example_parses`
(`tests/spec_1173.rs:45`), and it is also excluded from the semantic and
codegen audits (`tests/spec_1173.rs:93`, `tests/spec_1173.rs:148`).

| Draft line | Fence lines | Problem | Parser evidence |
| --- | --- | --- | --- |
| `1253` | `1252–1266` | `class counter` example has an extra `}`: the extension member ends with `; }`, the extension closes `}`, and the class closes `}`, leaving one extra `}`. | `expected a name, found '}'` |

Action: re-extract this block from the officially released draft and re-check
whether it was fixed. Do not remove the whitelist until then.

The other three 1.1731 defects were fixed in 1.1732:

- `5345` — `fixed read` declaration and the double return type of
  `ReadOrPass` are corrected.
- `8787` — the extra `}` after `private fixed hidden` is removed.
- `9957` — the standalone type fragment is now
  `fixed Add: (#left: integer(4), #right: integer(4)) integer(4);`.

---

## D4 — Three Beta 1.1 spec tests are ignored

On this branch the old `tests/spec_examples.rs` baseline is superseded by
`tests/spec_1173.rs`. These tests remain in the suite but are ignored:

- `tests/spec_examples.rs:46` — `every_spec_example_parses`
- `tests/spec_examples.rs:101` — `sema_clean_spec_programs_compile`
- `tests/spec_examples.rs:173` — `only_documented_spec_programs_fail_semantics`

They are **not** 1.1732 conformance evidence. The 1.1732 parse/semantic/
codegen audits replace them. Remove or re-point them when the branch merges
and the old baseline is retired.

---

## D5 — Coverage/process gaps (not semantic deviations)

Not correctness bugs, but they limit what the current evidence proves:

1. **No per-clause adversarial matrix.** Broad positive/negative/adversarial
   coverage exists (CLI, e2e, `tests/adversarial_1173.rs`), but not one test
   per normative bullet. Tracked at `docs/1173-MIGRATION.md`.
2. **Parsed fragments are not all executed.** The 103 blocks yield 102 parsed
   programs (one draft defect skipped); only 30 whole programs with a single
   `Main` complete semantic/codegen audits. The remaining blocks are
   fragments or demonstration snippets, so “102 parse” does not mean “102
   executable”.
3. **Draft-driven whitelist.** D2 is line-number-based; any draft edit shifts
   it. The whitelist must be re-derived from the released text.

---

## Merge gate

Do not merge `support/local-temp-version` into `main` until:

1. D1 is fixed in the compiler or an explicit exception is approved
   (decimal128 correctness). The language standard is not modified for D1.
2. D6 is fixed (array-target binding type) or an exception is approved.
3. D7 is fixed (extension lambda initializers) or an exception is approved.
4. D2 is re-checked against the released draft.
5. All gates plus the three `tests/spec_1173.rs` audits pass on the released
   text, with the D2 whitelist updated and documented in
   `docs/1173-CONFORMANCE.md`.
