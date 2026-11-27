# Adversarial feature testing policy

This policy applies to **every new or changed language feature**. A feature is
not complete until both its positive and negative behaviour has been measured
against the draft, not merely implemented.

## 1. Extract the normative contract

For each feature, list:

- the grammar productions and the exact normative sentences (`必须`, `不得`,
  `允许`) that constrain it;
- the spec section number;
- every implementation-visible dimension: compile time vs run time, source
  target architecture, host vs target, diagnostics, and artifact/IR effects.

Do not start from the current implementation's assumptions. The draft is the
source of truth; an implementation restriction that has no corresponding
normative sentence is a bug candidate (see the float inline-assembly operand
case in `docs/AUDIT.md` #215).

## 2. Positive cases (must accept)

For each clause, add at least one test that would fail if the clause were not
implemented:

- **Canonical**: the exact draft example, or a minimal legal program.
- **Boundary**: empty/single/maximum forms, first/last element, default values,
  zero-length/one-element constructs.
- **Interaction**: the feature next to the nearest other feature (overloads,
  inheritance, generics, closures, compile-time blocks, `scoped`, target
  selection, NOLAA).
- **Both places**: compile-time and run-time where the feature can appear.
- **Observable result**: assert the program's value/exit code, emitted IR
  shape, symbol/ABI property or diagnostic-free `check`, not just "build
  succeeded". Use `tests/e2e_exec.rs` for execution, `tests/cli.rs` for
  diagnostics/IR and existing helpers otherwise.

## 3. Negative cases (must reject or must not miscompile)

Create one negative test for every `必须`/`不得` rule that can be violated.
Each negative test must assert:

- failure of the exact stage required by the draft (`check`, `emit-ir`,
  `emit-obj`/build, link or run-time trap where the draft says so);
- an exact, stable diagnostic substring or exit code — not merely
  `!status.success()`;
- that no executable/object artifact was silently produced when the draft
  requires a static error.

Cover the near-miss pairs:

- legal vs illegal direction (`:in` / `:out` / omitted / explicit `inout`);
- legal vs illegal lvalue, `fixed`/`readonly`, shadowed name;
- legal vs illegal placement (function body vs module/type/compile-time);
- legal vs illegal target (supported architecture vs unsupported);
- one token/one clause away from the positive example.

## 4. Adversarial patterns

Use at least the following attacks where applicable:

1. **Minimal pair** — same source, one normative token changed.
2. **Spec-permitted but implementation-inconvenient** — a type/form the draft
   does not forbid but the implementation might reject by accident. This is how
   the float inline-assembly restriction was found.
3. **Boundary arithmetic** — zero, one, maximum, overflow/underflow, sign.
4. **Name/shadowing/keyword** — `@` forced keywords, escaped identifiers,
   keyword used as a name, namespace collisions.
5. **Compile-time boundary** — side effects, mutable compile-time variables,
   objects crossing into runtime, copy restrictions.
6. **Lifetime/aliasing** — pointers, cycles, `dispose`, NOLAA-safe-point
   interference.
7. **Target/ABI** — same source on each supported target, calling convention,
   symbol mangling, struct layout, inline-assembly register class.
8. **Combination** — feature used inside `scoped`, generic specialization,
   overload set, closure, `match`, exception path.

## 5. Traceability and deliverables

For each feature change:

- test names or comments cite the draft section/clause;
- record any spec contradiction in `docs/spec-notes/_inconsistencies.md`;
- update `docs/COVERAGE.md` and `docs/AUDIT.md` in the same round;
- run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test` and the spec-example tests;
- commit and push promptly.

A feature checklist is not complete with only positive tests, and it is not
complete with only "rejects something" negative tests. Both directions, plus
target/compile-time dimensions, must be present.

## 6. Worked example: floating-point inline assembly

Draft §5.2 defines `AssemblyPlaceholder` as an `Expression` with a direction and
imposes no scalar type restriction.

- Positive:
  - `movss` round-trip with an unannotated block (pins FP registers and declares
    the remaining GPR/FP registers clobbered);
  - `movsd` round-trip with explicit `clobber(...)`;
  - runtime result `1.5f`/`2.5d` asserted in `tests/e2e_exec.rs`.
- Negative:
  - non-lvalue `:out` (`@[1:out]`);
  - explicit `inout`;
  - placement outside a function body and inside `#{}`;
  - duplicate clobber;
  - malformed/unknown assembly text rejected during `check`.
- Regression caught: the earlier implementation rejected all non-integer,
  non-boolean, non-pointer operands, which had no normative basis.
