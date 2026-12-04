# Draft 1.1731 conformance report (temporary support branch)

Status: **not merged to `main`**. This report describes the state of the
`support/local-temp-version` branch and every known deviation from
`local-spec/Draft 1.1731.md`.

## Baseline

| Item | Value |
| --- | --- |
| Draft | `local-spec/Draft 1.1731.md` |
| Branch | `support/local-temp-version` |
| Merge policy | do not merge to `main` before the draft is officially released |
| Test count | 487 |
| `cargo fmt --check` | pass |
| `cargo clippy --all-targets -- -D warnings` | 0 warnings |
| `cargo test` | 487 passed, 0 failed, 3 ignored (Beta 1.1 spec baseline superseded) |

## Spec example audits

`tests/spec_1173.rs` reads the local draft and runs three audits.

| Audit | Result |
| --- | --- |
| `every_1173_example_parses` | 103 novasharp blocks; 99 parse |
| `sema_1173_audit` | 30 whole programs; 24 pass semantics |
| `codegen_1173_audit` | 24 whole programs with a single `Main`; 24 build |

The audits intentionally skip the following draft lines:

### Draft defects / fragments (4)

These blocks are not valid programs in the draft itself and are documented
rather than silently accepted:

- `1253` — example block starts inside a code fragment/comment context.
- `5345` — example block contains an unterminated comment or malformed
  fragment.
- `8787` — example contains an inline quotation/markup fragment inside a
  novasharp block.
- `9957` — example is a partial fragment, not a complete program.

Exact line numbers are checked into `tests/spec_1173.rs`; they must be
re-reviewed when the draft is released.

### Incomplete demonstration programs (6)

These blocks define a non-void `fixed Main` but intentionally omit the
required `return`, demonstrating other rules. They are not complete
programs:

- `4614`, `4682`, `6861`, `6930`, `6993`, `7171`.

## Implemented 1.1731 surface

- Function definitions: `fixed Name: (params) Ret`; methods with `&this`.
- Function types, `&T` pointers, `[N] T` arrays, array parameter expansion
  `[name: T] E`.
- `operate`, `operate construct`, `operate destruct`, indexer operators.
- Attributes `[Attribute(...)]`, `[Clobber(...)] assembly`.
- `#if [ ... ]` / `else if` / `else`.
- NOLAA: manual heap checking, Abandon/Bind/NoDemand, parameter modes,
  never-disposed and abandoned warnings.
- `Terminate` (including control-flow termination without a `return`);
  allocator failure via `IAllocator`/`DefaultAllocator`.
- Removal of static fields/value constants, interface value constants, and
  modules inside type/extension/interface bodies.
- Address-taken literals have unique writable storage.
- Type spelling and name mangling use 1.1731 syntax (`[N]T`, `&T`,
  `(params)ret`).
- decimal(4/8/16) BID: layout, special values, `is`, arithmetic, comparison,
  negation, integer/width/float casts, float-to-decimal casts, and decimal
  literals encoded as BID constants up to 34 significant digits.
- Legacy syntax is rejected: `pointer`, `array(...)`, `function(...)`,
  `operator`, old `fixed Name(...)`, old parameter/field array shorthand,
  `#if { }`, `assembly with clobber`, and post-colon `this` references.

## Known deviations

1. **float → decimal precision.**
   The conversion scales a binary float through an `i64` coefficient, so it
   currently produces at most decimal32 7 / decimal64 16 / decimal128 18
   significant digits. IEEE 754 correct conversion of a binary64 value to
   decimal128 requires up to 34 significant digits. Decimal **literals**
   are unaffected (direct BID constants up to 34 digits).
2. **Draft defects and incomplete examples.** The four malformed blocks and
   six incomplete `Main` examples above are skipped by the audits; they do
   not indicate compiler acceptance.
3. **Beta 1.1 tests.** Three spec tests are ignored because the old spec
   baseline is superseded on this branch; the 1.1731 audits replace them.

## Merge gate

Before merging into `main`:

1. Confirm the draft's official release text and re-check the four defect
   lines.
2. Decide whether the draft text intentionally omits `return` in the six
   demonstration programs.
3. Close the float→decimal precision deviation or record an approved
   exception.
4. Re-run all gates and the three spec audits on the released draft.
