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
| D4 | Superseded Beta 1.1 tests | Low | Transitional | No |
| D5 | Coverage/process gaps | Low | Open | No, but noted in the release checklist |

D3 from the 1.1731 inventory (six incomplete `Main` demonstrations) is
**closed**: Draft 1.1732 adds the missing `return 0;` statements, and all 30
whole programs now pass semantic analysis and code generation.

D6 and D7 were additional compiler gaps found by spot-checking normative
fragment examples; they were not covered by the whole-program example audits.
Both are now closed.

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

## D6 — Closed: array extension target bindings keep their declared type

Fixed in `cd478ba`/this change set:

- Array-extension instantiation now stores the declared binding `TypeId`
  alongside the length (`src/sema/check.rs` template/instantiation path).
- `FunctionInfo.constant_types` and `constant_type_env` preserve the type for
  name resolution; bound names resolve to the declared cardinal type instead
  of the platform `cardinal(8)`.
- Regression is now a normal e2e test:
  `tests/e2e_exec.rs` / `draft_1173_array_extension_binding_keeps_declared_type`
  (`extension for [length: cardinal(4)] T` returns 4).
- The existing non-cardinal binding negative test remains in the CLI suite.

No language-standard change is required.

---

## D7 — Closed: extension function constants accept lambda initializers

Fixed in this change set:

- `create_method` now accepts `Initializer::Expression(FunctionLiteral)`,
  uses the literal body (block or expression) and inherits its parameter
  names/contracts, matching the top-level function-constant path.
- Regression is now a normal e2e test:
  `tests/e2e_exec.rs` /
  `draft_1173_extension_function_constant_lambda_initializer` (the §2.6.12
  `Calculator.CreateGetter` pattern; returns 5).
- Block-initialized extension function constants keep working.

No language-standard change is required.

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
3. **No example whitelist remains.** All 103 blocks parse, so any future
   example regression is visible in the normal parse audit.

---

## Fix plan

### Phase 1 — D6: array-target binding type (closed)

Completed: the template/instantiation preserves the declared type, the
constant environment is typed, and the positive `cardinal(4)` regression plus
the non-cardinal negative test pass.

### Phase 2 — D7: extension lambda initializers (closed)

Completed: the extension function-constant path accepts lambda initializers
and reuses the literal body/parameter contracts. The positive `this`-access
regression and the Block-form tests pass.

### Phase 3 — D1: correctly rounded float→decimal (large)

1. Choose an implementation path and document it:
   - exact binary mantissa decomposition + big-integer decimal rounding, or
   - a correctly rounded string-based conversion.
2. Implement for decimal32/64/128, including subnormals, signed zero, NaN and
   infinity, with round-to-nearest-even.
3. Keep decimal literals on the direct BID-constant path.
4. Un-ignore `float_to_decimal128_is_correctly_rounded`; add cases for 0.1,
   1/3, values near the decimal128 precision boundary, and special values.
5. No change to the language standard.

### Phase 4 — Verification closure (D5)

1. Run semantic/codegen checks over all 103 example blocks and classify every
   failure as valid/invalid/fragment; do not rely only on the 30 whole
   programs.
2. Add a per-clause positive/negative matrix for the normative rules touched by
   this work (fixed fields, extensions, decimal, accessors).
3. Re-run gates and the three audits; update this file and
   `docs/1173-CONFORMANCE.md`.

## Merge gate

Do not merge `support/local-temp-version` into `main` until:

1. D1 is fixed in the compiler or an explicit exception is approved
   (decimal128 correctness). The language standard is not modified for D1.
2. All gates plus the three `tests/spec_1173.rs` audits pass on the released
   text (no example whitelist remains).
