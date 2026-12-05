# Draft 1.1732 conformance report (temporary support branch)

Status: **not merged to `main`**. This report describes the state of the
`support/local-temp-version` branch and every known deviation from
`local-spec/Draft 1.1732.md`.

## Baseline

| Item | Value |
| --- | --- |
| Draft | `local-spec/Draft 1.1732.md` |
| Branch | `support/local-temp-version` |
| Merge policy | do not merge to `main` before the draft is officially released |
| Test count | 494 |
| `cargo fmt --check` | pass |
| `cargo clippy --all-targets -- -D warnings` | 0 warnings |
| `cargo test` | 494 passed, 0 failed, 3 ignored |

The only ignored tests are the three superseded Beta 1.1 spec tests.

## Spec example audits

`tests/spec_1173.rs` reads the local draft and runs three audits.

| Audit | Result |
| --- | --- |
| `every_1173_example_parses` | 103 novasharp blocks; 103 accepted |
| `sema_1173_audit` | 30 whole programs; 30 pass semantics |
| `codegen_1173_audit` | 30 whole programs with a single `Main`; 30 build |

## Implemented 1.1732 surface

- Function definitions: `fixed Name: (params) Ret`; methods with `&this`.
- Function types, `&T` pointers, `[N] T` arrays, array parameter expansion
  `[name: T] E`.
- `operate`, `operate construct`, `operate destruct`, indexer operators.
- Attributes `[Attribute(...)]`, `[Clobber(...)] assembly`.
- `#if [ ... ]` / `else if` / `else`.
- **Fixed fields** (`fixed Name: Type`) in class/structure bodies:
  declaration initializers, constructor assignment, writable only through a
  constructor, rejected with `static`.
- **`readonly` removed**; it is no longer a keyword or modifier.
- NOLAA: manual heap checking, Abandon/Bind/NoDemand, parameter modes,
  never-disposed and abandoned warnings.
- `Terminate` (including terminating control flow and bypassing
  catch/finally); allocator failure via `IAllocator`/`DefaultAllocator`.
- Removal of static fields/value constants, interface value constants, and
  modules inside type/extension/interface bodies.
- Address-taken literals have unique writable storage.
- Type spelling and name mangling use 1.1732 syntax (`[N]T`, `&T`,
  `(params)ret`).
- decimal(4/8/16) BID: layout, special values, `is`, arithmetic, comparison,
  negation, integer/width/float casts, float-to-decimal casts, and decimal
  literals encoded as BID constants up to 34 significant digits.
- Legacy syntax is rejected: `pointer`, `array(...)`, `function(...)`,
  `operator`, `readonly`, old `fixed Name(...)`, old parameter/field array
  shorthand, `#if { }`, `assembly with clobber`, and post-colon `this`
  references.

## Known deviations

There are no open compiler implementation deviations.

The only ignored tests are the three superseded Beta 1.1 spec tests (D4).
Verification remains broad but not a per-clause matrix (D5); see
`docs/1173-KNOWN-DEVIATIONS.md`.

Recent closures:

- D1 float→decimal now correctly rounded (decimal32/64/128, NaN/Infinity);
  normal e2e regression added.
- D6 array extension target bindings keep their declared cardinal type.
- D7 extension function constants accept lambda initializers.
- D2 was a draft example issue, fixed in 1.1732; all 103 blocks parse.

## Merge gate

Before merging into `main`:

1. Confirm the draft's official release text.
2. Re-run all gates and the three spec audits on the released draft
   (no example whitelist remains).
