# Handoff for the next session

## Draft 1.1732 temporary branch (latest)

- Branch `support/local-temp-version`; see `git log -1` for the latest commit.
- Authoritative draft: `local-spec/Draft 1.1732.md` (git-ignored).
- **Do not merge to `main` until Draft 1.1732 is officially released.**
- Gates: fmt, clippy, `cargo test` — **491 tests green**, 6 ignored
  (3 Beta 1.1 spec tests + D1/D6/D7 known-deviation regressions).
- `tests/spec_1173.rs`: 103 example blocks; 102 accepted (1 draft defect:
  1253 has an extra `}`); 30/30 whole programs pass semantics; 30/30 build.
- 1.1732 changes implemented: fixed fields (`fixed` in class/structure
  bodies, declaration initializers, constructor-only assignment, static
  rejected), `readonly` removed, three malformed examples fixed, six
  incomplete `Main` demos given `return 0;`.
- Conformance report: `docs/1173-CONFORMANCE.md`; deviations:
  `docs/1173-KNOWN-DEVIATIONS.md`.

### Remaining work

1. **D1 float → decimal precision (compiler implementation deviation;
   language standard unchanged).** Current conversion scales through an i64
   coefficient, giving at most decimal32 7 / decimal64 16 / decimal128 18
   significant digits. Correct binary64→decimal128 conversion needs up to 34
   digits and likely a big-integer or string-based implementation. The fix
   must stay in the compiler; do not modify the draft for it.
   Decimal literals already encode directly as BID constants up to 34 digits.
   Ignored regression: `tests/known_deviations_1173.rs`.
2. **D6 array extension target bindings.** Preserve the declared binding
   type (e.g. `length: cardinal(4)`) instead of the platform `cardinal(8)`
   width. Ignored regression in `tests/known_deviations_1173.rs`.
3. **D7 extension lambda initializers.** Accept `= (params) Ret => Block` for
   function constants declared in extensions.
4. **D2 draft defect at 1253.** Re-check the `class counter` example when the
   draft is released; the line may move.
3. Optional: per-clause adversarial matrix; current adversarial tests live in
   `tests/adversarial_1173.rs` and the CLI/e2e suites.

## State

- Branch `main`; last feature commit `4e44237`.
- **Active goal: 100% Beta 1.1 conformance.** Authoritative specification:
  `docs/LanguageSpecification/docs/specification/zh-cn.md` (1.153 and earlier are historical only).
- Gates: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test` — **454 tests green** (41 lib unit, 150 CLI, 2 codegen/LLVM,
  1 MCJIT probe, 2 JIT compile-time evaluation, 245 end-to-end execution,
  10 parser, 3 spec-example conformance).
- Spec tests read Beta 1.1 directly: 102 `novasharp` fences; all parse except
  five documented syntax fragments; every complete `Main` example compiles; the
  demonstration-only semantic-failure set is pinned
  (`3858, 4834, 4902, 6692, 6761, 6824, 7003, 8983, 10620`).

## Beta 1.1 migration so far

- Sections/anchors/examples moved from 1.153 to Beta 1.1.
- Removed old `illegal` / `infinite` keywords and literals; added
  `float(4/8).NotANumber`, `float(4/8).Infinite`, negative infinity and the
  `is float(N).NotANumber` `FloatSpecialTarget` (codegen `fcmp uno`).
- Interfaces declare contract members directly (no extension blocks); class
  body extensions implement them.
- Bare instance field names inside methods/extensions resolve through implicit
  `this` (reads, writes, lvalue, accessor backing).
- Type-name elision (§3.8.5) for enumeration members, union members and variant
  states in typed contexts.
- Global `fixed` constants infer types and drive top-level `#if`.
- Function-typed fields accept `Block` initializers; `linkable` variables emit
  external globals.
- Compile-time thrown objects, catch bindings and class-hierarchy matching are
  interpreted; scalar-field compile-time objects support fields/dispose/`is`.
- Existing 1.153 features retained: inline assembly full register barriers,
  Environment API/facts specialization, `#`/`&` type contracts/mangling,
  `scoped` duplicates, monomorphization base restriction, runtime default
  expressions, NOLAA conservative analysis.

## Remaining deviations (also listed in COVERAGE.md)

1. **Compile-time non-scalar execution (§11.4)**: constructor `this.Method()`
   calls and copy-to-runtime for scalar structures/arrays/strings/enums/unions/
   variants are implemented; compile-time constructor/destructor exceptions are
   diagnosed; pointer fields/traversal/cycles, nested value structures and
   class-reference fields are supported. Remaining: constructor/destructor bodies
   assigning outer compile-time variables (codegen has no runtime storage for
   them); other side effects on object state are covered.
2. **Interface constant contracts (§3.8.3)**: function/accessor/operator contracts
   work; non-function constants without initializers are not modelled as
   class-side constant contracts.
- The full non-`Main` example scan additionally shows function-valued extension
  constants and some accessor/`this`-scope examples still diagnosing; these are
  recorded honestly in `docs/CONFORMANCE.md` and need resolution for literal
  100%.

## Next steps

1. Compile-time object constructor/destructor body interpretation, lifecycle
   ordering, copy-to-runtime restrictions and nested non-scalar fields.
2. NOLAA/automatic-dispose compile-time exclusion checks.
3. Remaining Beta 1.1/1.16 example gaps from the full `check` scan (accessor/`this`
   scope, function-valued extension constants are now restricted per spec).
4. Final audit: COVERAGE/AUDIT/README/spec-notes consistency and full gates.

## Where things live

- `src/lexer.rs`, `src/literal.rs` — tokens/literal decoding.
- `src/ast.rs`, `src/ast_clone.rs` — arena AST and subtree cloning.
- `src/parser/{mod,expr}.rs` — recursive descent.
- `src/sema/{mod,types,check,generics}.rs` — declarations, layouts, mangling,
  bodies, generics and EnvironmentFacts specialization.
- `src/codegen.rs` — inkwell lowering (metadata/vtables/interfaces, heap,
  dispose, operators, accessors, traps, inline asm, UEFI helpers).
- `docs/COVERAGE.md` — Beta 1.1 section matrix and deviations.
- `docs/AUDIT.md` — reproduced conformance defects/fixes (197 entries).
- `docs/CONFORMANCE.md` — concise final evidence report.
- `docs/spec-notes/` — spec extracts and known inconsistencies.

## Conventions

- Never silently miscompile: unsupported constructs produce an explicit
  "not implemented yet" diagnostic.
- Keep every round green (fmt, clippy `-D warnings`, full test suite) and update
  COVERAGE/AUDIT/NEXT-SESSION in the same round.
- When the spec changes, re-run `tests/spec_examples.rs` and update the closed
  documented-failure set, never hide a new failure.

## Testing policy

Every feature must ship paired positive and negative adversarial tests against the draft; see [ADVERSARIAL-TESTING.md](ADVERSARIAL-TESTING.md).
