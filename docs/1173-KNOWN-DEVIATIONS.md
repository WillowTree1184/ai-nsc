# Draft 1.1731 known deviations — inventory and locations

Branch: `support/local-temp-version`  
Authoritative draft: `local-spec/Draft 1.1731.md` (git-ignored)  
Inventory date: 2026-12-05  
Status: **open**; the branch is not merged to `main`.

This file is the authoritative deviation register for the Draft 1.1731
temporary branch. `docs/COVERAGE.md`, `docs/CONFORMANCE.md`, `docs/AUDIT.md`
and `docs/FINAL-AUDIT.md` describe the earlier `main`/Beta 1.1 baseline; they
are not the source of truth for this branch.

Summary:

| ID | Kind | Severity | Status | Blocks merge |
| --- | --- | --- | --- | --- |
| D1 | Compiler implementation: float→decimal precision | High | Open | Yes, unless an exception is approved |
| D2 | Draft defects: 4 non-program examples | — | External | Yes, pending draft clarification |
| D3 | Draft ambiguity: 6 incomplete `Main` demos | — | External | Yes, pending draft clarification |
| D4 | Superseded Beta 1.1 tests | Low | Transitional | No |
| D5 | Coverage/process gaps | Low | Open | No, but noted in the release checklist |

---

## D1 — float→decimal conversion is not correctly rounded

**Rule.** `local-spec/Draft 1.1731.md:1525` requires conversions between
decimal floating types and other basic types to round per IEEE 754-2008.
`local-spec/Draft 1.1731.md:10809` requires decimal(4/8/16) to use BID.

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
Remove the `#[ignore]` and make the regression above pass.

**Tracking.** `docs/1173-CONFORMANCE.md:80`; migration checklist
`docs/1173-MIGRATION.md:81`.

---

## D2 — Four draft example blocks are not valid programs

These are defects/fragments **in the draft**, not compiler acceptance. They
are the only examples skipped by `every_1173_example_parses`
(`tests/spec_1173.rs:45`), and they are also excluded from the semantic and
codegen audits (`tests/spec_1173.rs:93`, `tests/spec_1173.rs:148`).

| Draft line | Fence lines | Problem | Parser evidence |
| --- | --- | --- | --- |
| `1253` | `1252–1269` | Class/counter example has an extra `}`: the extension block closes `}` after `public fixed Value...; }`, then another `}`; brace balance is wrong. | `expected a name, found '}'` at extracted line 12 |
| `5345` | `5344–5392` | Example mixes invalid declaration forms, including `fixed read = ...` (missing `:` before the function type) and `fixed ReadOrPass: () Result<...>: Result<...>` (two return-type colons). | multiple parse errors at extracted lines 28–31 |
| `8787` | `8786–8812` | `Container` example has an extra `}` after `private fixed hidden: () integer(4); }` and then another `}`; brace balance is wrong. | `expected a name, found '}'` at extracted line 12 |
| `9957` | `9956–9958` | Standalone parameter-type fragment `(#left: integer(4), #right: integer(4))`, not a complete program. | `expected '(' after '#'`, `expected ')'` |

Action: re-extract these blocks from the officially released draft and
re-check whether they were fixed. Do not remove the whitelist until then.

---

## D3 — Six demonstration programs intentionally omit `return`

`local-spec/Draft 1.1731.md:7682` requires a non-void function to terminate
all control-flow paths with `return`. Six examples declare
`fixed Main: () integer(4)` but have no `return`; they illustrate other
statements (factorial/operators, `if`, `while`, `do while`, `for`, arrays).
The compiler rejects them correctly with `not all code paths of this
function return a value`.

| Draft line | Fence lines | Demonstrated construct |
| --- | --- | --- |
| `4614` | `4613–4653` | `Vector2`/operators demonstration; `Main` has no return |
| `4682` | `4681–4699` | unary negation; `Main` has no return |
| `6861` | `6860–6896` | `if`/`else if`; `Main` has no return |
| `6930` | `6929–6959` | `while`; `Main` has no return |
| `6993` | `6992–7011` | `do while`; `Main` has no return |
| `7171` | `7170–7253` | `for`/arrays; `Main` has no return |

Whitelisted for the semantic/codegen audits at
`tests/spec_1173.rs:93–95` and `tests/spec_1173.rs:148–149`. If the released
draft adds returns, these lines must be removed from the whitelist and the
audits re-run; if the draft considers them partial demonstrations, the
exemption becomes permanent and must be documented next to the examples.

---

## D4 — Three Beta 1.1 spec tests are ignored

On this branch the old `tests/spec_examples.rs` baseline is superseded by
`tests/spec_1173.rs`. These tests remain in the suite but are ignored:

- `tests/spec_examples.rs:46` — `every_spec_example_parses`
- `tests/spec_examples.rs:101` — `sema_clean_spec_programs_compile`
- `tests/spec_examples.rs:173` — `only_documented_spec_programs_fail_semantics`

They are **not** 1.1731 conformance evidence. The 1.1731 parse/semantic/
codegen audits replace them. Remove or re-point them when the branch merges
and the old baseline is retired.

---

## D5 — Coverage/process gaps (not semantic deviations)

Not correctness bugs, but they limit what the current evidence proves:

1. **No per-clause adversarial matrix.** Broad positive/negative/adversarial
   coverage exists (CLI, e2e, `tests/adversarial_1173.rs`), but not one test
   per normative bullet. Tracked at `docs/1173-MIGRATION.md:80`.
2. **Parsed fragments are not all executed.** The 103 blocks yield 99 parsed
   programs; only 24 whole programs with a single `Main` complete
   semantic/codegen audits. The remaining blocks are fragments or
   demonstration snippets, so “99 parse” does not mean “99 executable”.
3. **Draft-driven whitelists.** D2/D3 are line-number-based; any draft edit
   shifts them. The whitelist must be re-derived from the released text.

---

## Merge gate

Do not merge `support/local-temp-version` into `main` until:

1. D1 is fixed or an explicit exception is approved (decimal128 correctness).
2. D2 lines are re-checked against the released draft.
3. D3 is resolved (add `return` or mark the examples as partial).
4. All gates plus the three `tests/spec_1173.rs` audits pass on the released
   text, with D2/D3 whitelists updated and documented in
   `docs/1173-CONFORMANCE.md`.
