# Draft 1.1732 known deviations — inventory and locations

Branch: `support/local-temp-version`  
Authoritative draft: `local-spec/Draft 1.1732.md` (git-ignored)  
Inventory date: 2026-12-05  
Status: **no open compiler implementation deviations**; branch not merged to `main`.

This file is the authoritative deviation register for the Draft 1.1732
temporary branch. As of this revision there are **no open compiler
implementation deviations**; the remaining entries are verification/bookkeeping
items. `docs/COVERAGE.md`, `docs/CONFORMANCE.md`, `docs/AUDIT.md`
and `docs/FINAL-AUDIT.md` describe the earlier `main`/Beta 1.1 baseline; they
are not the source of truth for this branch.

Summary:

| ID | Kind | Severity | Status | Blocks merge |
| --- | --- | --- | --- | --- |
| D4 | Superseded Beta 1.1 tests | Low | Transitional | No |
| D5 | Coverage/process gaps | Low | Open | No, but noted in the release checklist |

D3 from the 1.1731 inventory (six incomplete `Main` demonstrations) is
**closed**: Draft 1.1732 adds the missing `return 0;` statements, and all 30
whole programs now pass semantic analysis and code generation.

D6 and D7 were additional compiler gaps found by spot-checking normative
fragment examples; they were not covered by the whole-program example audits.
Both are now closed.

---

## D1 — Closed: float→decimal conversion is correctly rounded

Fixed in this change set.

**Rule.** `local-spec/Draft 1.1732.md:1521` requires conversions between
decimal floating types and other basic types to round per IEEE 754-2008;
`:10810` requires decimal(4/8/16) to use BID.

**Implementation.** `src/codegen.rs` (`convert_float_to_decimal`) now obtains
the correctly rounded decimal string from libc at the target precision
(`%.33e`, `%.15e`, `%.6e`), accumulates its digits with BID arithmetic
(exact up to the target precision, including coefficients beyond i64/i128
field limits), applies the parsed decimal exponent with BID multiply/divide
loops, and preserves sign/NaN/Infinity. The intermediate `i64` coefficient
limit is gone.

**Verification.**

- Normal e2e `tests/e2e_exec.rs` /
  `draft_1173_float_to_decimal_is_correctly_rounded` covers:
  - binary64 `1/3` → decimal128 exact 34-digit value;
  - binary64 `1e300` / `1e-300` → decimal128;
  - binary64 `0.1` → decimal64;
  - binary32 `0.1` → decimal32;
  - NaN and Infinity conversions.
- The former D1 regression is now a normal e2e test.
- Decimal **literals** remain on the direct BID-constant path.

**Classification.** This was a compiler implementation deviation; the
language standard requires correctly rounded conversion and needs no change.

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
2. **Parsed fragments are not all executed.** All 103 blocks parse; only 30
   whole programs with a single `Main` complete semantic/codegen audits. The
   remaining blocks are fragments or demonstration snippets, so “103 parse”
   does not mean “103 executable”.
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

### Phase 3 — D1: correctly rounded float→decimal (closed)

Completed with the formatted-string/BID-digit accumulation path described
above. All D1 regressions are normal tests; no D1 ignore remains.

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

1. No open compiler implementation deviations remain. The language standard
   is not modified for any fix.
2. All gates plus the three `tests/spec_1173.rs` audits pass on the released
   text (no example whitelist remains).
