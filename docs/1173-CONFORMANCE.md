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
| Test count | 491 |
| `cargo fmt --check` | pass |
| `cargo clippy --all-targets -- -D warnings` | 0 warnings |
| `cargo test` | 491 passed, 0 failed, 6 ignored |

The six ignored tests are the three superseded Beta 1.1 spec tests plus
explicit regressions for D1 (float→decimal precision), D6 (array-target
binding width) and D7 (extension lambda initializers).

## Spec example audits

`tests/spec_1173.rs` reads the local draft and runs three audits.

| Audit | Result |
| --- | --- |
| `every_1173_example_parses` | 103 novasharp blocks; 102 accepted, 1 documented draft defect |
| `sema_1173_audit` | 30 whole programs; 30 pass semantics |
| `codegen_1173_audit` | 30 whole programs with a single `Main`; 30 build |

### Remaining draft defect (1)

- `1253` — the `class counter` example has one extra closing `}` for the
  class/extension braces. Extracted block fails with
  `expected a name, found '}'`.

The line is whitelisted in `tests/spec_1173.rs` and must be re-checked against
the released draft.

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

1. **float → decimal precision.** This is a **compiler implementation
   deviation**; the language standard requires correctly rounded conversion
   and needs no change. The conversion scales a binary float through an
   `i64` coefficient, so it currently produces at most decimal32 7 /
   decimal64 16 / decimal128 18 significant digits. IEEE 754 correct
   conversion of a binary64 value to decimal128 requires up to 34 significant
   digits. Decimal literals are unaffected (direct BID constants up to 34
   digits). See `docs/1173-KNOWN-DEVIATIONS.md` D1.
2. **Array extension target binding width (compiler).** The §3.9.3 example
   `extension for [length: cardinal(4)] T` binds `length` with the platform
   `cardinal` width (`cardinal(8)`) instead of the declared `cardinal(4)`, so
   a method returning it as `cardinal(4)` is rejected. See
   `docs/1173-KNOWN-DEVIATIONS.md` D6.
3. **Extension lambda initializers (compiler).** Function constants declared
   in extension blocks reject `= (params) Ret => Block` initializers with
   `function values in extensions are not implemented yet`. See
   `docs/1173-KNOWN-DEVIATIONS.md` D7.
4. **Draft defect.** The `class counter` example at line 1253 has an extra
   closing brace; it is not accepted by the parser.
5. **Beta 1.1 tests.** Three spec tests are ignored because the old spec
   baseline is superseded on this branch; the 1.1732 audits replace them.

## Merge gate

Before merging into `main`:

1. Confirm the draft's official release text and re-check line 1253.
2. Fix the float→decimal precision deviation in the compiler or record an
   approved exception. The language standard is not changed for this.
3. Fix the array-extension target binding type (D6) or record an exception.
4. Fix extension lambda initializers (D7) or record an exception.
5. Re-run all gates and the three spec audits on the released draft.
