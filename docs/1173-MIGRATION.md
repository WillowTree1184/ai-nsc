# Draft 1.173 migration (temporary branch)

Branch: `support/local-temp-version`
Local draft: `local-spec/Draft 1.1732.md` (patch version; originally 1.173)
Merge gate: do not merge into `main` until the draft is officially released.

## Scope

Draft 1.173 is a breaking revision, not only a memory-model update:

- function definitions use `fixed Name [Generics] ":" FunctionTypeConstructor Block`;
- function types use `(parameters) ReturnType` (the `function` keyword is gone);
- pointer types use `&Type` (the `pointer` keyword is gone);
- array types use `[N] Type`;
- reference parameters are `&name: Type`;
- `operator` becomes `operate`, including `operate construct` / `operate destruct`;
- attributes use `[Attribute(...)]` and replace `assembly with clobber(...)` and the
  old `NOLAA.*` API;
- `#if` branches use `[ ... ]` and support `else if`;
- static fields and interface value constants are removed;
- literal pooling is reversed (one instance per literal; address-taken literals
  are writable);
- memory model: NOLAA moves to §12.1, manual heap is checked but not auto-freed,
  NOLAA attributes (`Abandon`/`Bind`/`NoDemand`/`Borrow`/`Retain`) replace the API,
  allocation failure is handled by `IAllocator`/`Terminate`, and
  `AllocateFailedException`/`DeallocateFailedException` are removed.

## Status

### Phase 1: grammar front end

- [x] new function definition form: `fixed Name: (params) Return { ... }`
- [x] new function type constructor: `(params) Return`
- [x] new pointer type constructor: `&T` / `&`
- [x] new array type constructor: `[N] T`
- [x] new reference-this parameter: `&this: Type`
- [x] `operate construct` / `operate destruct` (lowered to constructors/destructors)
- [x] `operate` symbolic operators (replacing `operator`)
- [x] attributes `[Attribute(...)]` parsing (stored on Modifiers)
- [x] `[Clobber(...)] assembly` parsing/lowering
- [x] remove legacy `assembly with clobber(...)`
- [x] `#if [ ... ]` and `else if`
- [x] remove legacy spellings: `function`, `pointer`, `array(...)`, old fixed form,
      `operator`, `assembly with clobber`, old `NOLAA.*` API

### Phase 2: memory model

- [x] NOLAA checks manual heap, never inserts dispose for it
- [x] NOLAA-Abandoned warning
- [x] heap `[NOLAA(Abandon)]` / `[NOLAA(Bind, target)]` attributes
- [x] parameter NOLAA modes parsed/validated; NoDemand/Borrow no longer abandon
- [x] statement `[NOLAA(NoDemand)]`
- [x] Bind target resolution and NOLAA group edges (SCC grouping)
- [x] NoDemand/Borrow/Retain linkable parameters and statement NoDemand
- [x] `Terminate` semantics (no dtors/finally/trap, exit code)
- [x] allocator failure via `IAllocator` + `Terminate`; remove allocation exceptions

### Phase 3: built-ins/ABI/program

- [x] `NOLAAMode`, `NOLAA`, `Clobber`, `AttributeTarget` built-ins
- [x] `IAllocator` new signatures, `DefaultAllocator`, `Terminate`
- [x] decimal types parse (decimal semantics/BID pending)
- [x] decimal type layout + special NotANumber/Infinite + `is decimal.NotANumber`
- [x] decimal BID add/sub/mul/div, comparisons and negation via libgcc
- [x] decimal fractional literals (direct BID constants when the coefficient fits; runtime scale fallback)
- [x] decimal128 literals with up to 34 significant digits
- [x] decimal casts: integer↔decimal, decimal width conversions, decimal→float
- [x] float→decimal casts (binary float scaled to decimal coefficient; NaN/Infinity handled) ABI
- [x] address-taken literals get unique mutable whole-program storage
- [x] static fields and static value constants removed (diagnosed)
- [x] interface value constants removed (diagnosed)
- [x] modules in type/extension/interface bodies rejected

### Phase 4: conformance

- [x] Draft 1.1732 parse audit: 103 examples, 102 programs parse; 1 known draft defect (1253) whitelisted
- [x] switch the main spec tests to `local-spec/Draft 1.1732.md`
- [x] semantic/codegen conformance: 30/30 whole programs pass; fragments/draft defect excluded
- [x] migrate existing test sources to the new syntax
- [~] positive/negative/adversarial tests for every clause (broad coverage; no per-clause matrix yet)
- [~] remove all legacy grammar; full gates pass; float→decimal precision deviation documented

## Known draft defects to record

- §12.1 says NOLAA must analyze manual heap, §12.2 still says manual heap is not
  governed by NOLAA.
- §5.4 introduces global storage period but §12.2's storage table omits it.
- §15.1 drops `DisposeStatement` and `ManualModifier` rows.
- §9.2 example has a stray `}` and an invalid bodyless `fixed`.
- `DefaultAllocator` is defined in §15.2 while §5.6 still says it may be absent.

## 1.1731 patch notes

- Terminology: 运算符 → 操作; §4.10/4.10.1 operator definitions renamed.
- §12.2 renamed 内存分配 → 内存管理.
- Example syntax fixes (`local callback: ()`, `local DoNothing: ()`).
- No semantic change to the memory model; this branch now targets Draft 1.1731.

## 1.1731 parse baseline (round 14)

`tests/spec_1173.rs` reads `local-spec/Draft 1.1732.md` and parses every
`novasharp` example. 103 blocks found; 99 parse. Four blocks are draft defects
or fragments:

- 1253: stray `}` / bodyless fixed in a class example;
- 5345: duplicate function return type in an example;
- 8787: stray `}` after a bodyless fixed;
- 9957: parameter-list fragment, not a program.

The parser now handles decimal type spelling, optional basic-type widths,
address-taken literal parameters (`&this`), targetless pointer parameters and a
wider operator symbol set.

## 1.1731 semantic audit (round 15)

`sema_1173_audit` (ignored by default) checks every parseable whole-program
example with `ai-nsc check`:

- 30 whole-program examples with exactly one `fixed Main`;
- 7 failures:
  - `4379`: decimal BID types are not implemented yet (pending ABI work);
  - `4614`, `4682`, `6861`, `6930`, `6993`, `7171`: draft demonstration bodies
    that fall off a non-void `Main` without a return (not complete programs).
- Width-elided float `is` targets (`float.NotANumber`) are now parsed.

Next: implement decimal BID, then remove static fields, then re-run the audit.

## Static fields removal (round 16)

Draft 1.173 removes static fields and static value constants. The compiler now
rejects both with diagnostics. Existing tests that exercised static storage were
migrated to global `local`/`fixed` storage; the Beta 1.1 spec-example tests are
ignored on this branch because 1.1731 supersedes that baseline.

## Decimal baseline (round 17)

- `decimal(4/8/16)` has BID layout sizes 4/8/16 and integer backing storage.
- `decimal(N).NotANumber`/`Infinite` literals are encoded as BID constants.
- `is decimal.NotANumber` checks the BID combination field.
- 4379 now passes semantic analysis. Decimal arithmetic/conversion/literal
  inference is still pending.

## Codegen baseline (round 21)

`codegen_1173_audit` builds every parseable whole-program example with a single
`fixed Main` and no elided bodies: **24 examples, 0 failures**. The 1.1731
syntax examples compile end to end (though not all are executed by tests).

## Test-source syntax migration (round 24)

- All test source function definitions now use
  `fixed Name: (params) Ret` / `operate construct/destruct: (params)`.
- Legacy type spellings were migrated in round 23.
- Remaining legacy spellings in tests: `operator`, `this: &T` parameters,
  `#if { }` brace branches, `assembly with clobber`, local array shorthand.

## Test-source syntax migration complete (round 25)

- Function definitions, function types, pointer/array types, `operate`, `&this`,
  local array shorthand, `#if [ ]` branches and `[Clobber] assembly` are now
  used by the test sources.
- Type spelling in diagnostics/mangling follows 1.1731:
  `[N]T`, `&T`, `(params)ret`.
- Remaining legacy spelling only in an intentional invalid-accessor negative
  test; parser compatibility syntax still accepted until the final cleanup.

## Legacy syntax removed (round 26)

- Parser/lexer no longer accepts `pointer`, `array(...)`, `function(...)`,
  the `operator` keyword, `fixed Name(...)` shorthand, local/field array
  shorthand, `#if { }` brace branches, `assembly with clobber`, or
  `this: &T` in accessor members.
- Tests are fully migrated to 1.1731 syntax; negative tests assert the old
  forms are rejected.
- Spellings/mangling: `[N]T`, `&T`, `(params)ret`.
- 483 tests green; 1.1731 parse/sema/codegen audits still pass.

See `docs/1173-CONFORMANCE.md` for the current conformance report and known deviations.


## Draft 1.1732 migration (latest)

`local-spec/Draft 1.1732.md` changed:

- `readonly` removed as a keyword/modifier and §9.7 removed; later sections
  renumbered.
- `fixed` fields added to class/structure bodies:
  `FieldDefinition = { Attribute } { Modifier } [ "fixed" ] Name ...`.
  They enter instance layout, may be initialized at the declaration, may be
  assigned only in `construct`, and must not be `static`.
- Three malformed examples fixed: 5345 (declaration/double return),
  8787 (extra brace), 9957 (now a valid `fixed Add:` declaration).
- Six incomplete `Main` examples now end with `return 0;` (4614, 4682, 6861,
  6930, 6993, 7171).
- The `class counter` example at 1253 still has an extra `}`.

Implementation:

- Parser tracks class/structure bodies so `fixed Name: Type` is a fixed field;
  extension/module bodies reset the context back to function constants.
- `Modifiers.fixed_field` and `FieldInfo.fixed_field` replace the old
  readonly flag; static fixed fields are diagnosed.
- `readonly` is no longer a keyword; old readonly sources are rejected.
- Tests migrated: `readonly` fields -> `fixed` fields; added declaration
  initializer and negative static/readonly tests.

Baseline: **491 tests**, 4 ignored; 102/103 examples accepted; 30/30 semantic
and codegen audits pass.
