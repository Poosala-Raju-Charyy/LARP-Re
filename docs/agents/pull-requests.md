# Preparing a pull request

Read this guide when opening or substantially updating a PR. Read
`coding.md` and `testing.md` only for the code and tests you are changing.

## Purpose before paperwork

A PR should explain the problem, the benefit, the scope and the risk. A linked
issue is useful, but not mandatory when the change is clear and independently
justified. Do not invent an issue or reproduction merely to satisfy a form.

Before opening a PR, search for genuinely overlapping work in the backlog and
open PRs. Build on an existing implementation where practical. Close exact
duplicates with a pointer to the better PR; do not treat a merely related
change as a duplicate.

Keep one coherent purpose per PR. Necessary tests, documentation and small
supporting changes belong with that purpose. Unrelated cleanup and speculative
refactors belong elsewhere.

## Risk classification

Choose the lowest category that accurately describes what the changed code
can affect. File location alone does not determine risk.

- **LOW:** documentation, localization, isolated UI/text, or a local change
  with no meaningful effect on shared state, resource lifetime, compatibility
  or performance.
- **MEDIUM:** ordinary application logic, shared helpers, configuration,
  input/audio behaviour, or changes that affect multiple callers.
- **HIGH:** unsafe/FFI, GPU resource lifetime, D3D12/Vulkan synchronization,
  shader translation/cache semantics, concurrency/atomics, security boundaries,
  or a claimed optimization on a hot path.

When uncertain between two categories, use the higher one and explain why.

## Evidence proportional to risk

- **LOW:** inspect the diff and run relevant lightweight checks. Add a test
  only when it meaningfully verifies behaviour.
- **MEDIUM:** inspect affected callers and error paths; add a regression test
  for a bug when there is a meaningful test seam; run the targeted tests and
  CI checks relevant to the change.
- **HIGH:** check the relevant hard invariants, specifications, resource and
  synchronization rules, and targeted regression coverage. Use hardware or
  driver validation when source inspection and automated checks cannot settle
  the behaviour.

A bug-fix regression test is expected when the defect can be reproduced in a
test. If no meaningful test can exercise it, explain the limitation and provide
the strongest practical alternative. Do not add a ceremonial test that cannot
fail for the original defect.

Before/after measurements are required when the PR claims or intends to
demonstrate a performance improvement. Use the same input and environment,
report the method and result, and avoid unsupported performance claims.
Touching GPU or shader code alone does not automatically require a benchmark.
For shader translation changes, check wave32/wave64 only when the changed
translation path or generated code makes that distinction relevant. For GPU
API changes, use the applicable D3D12/Vulkan validation where it can exercise
the changed contract.

Do not require a full workspace test run when focused checks cover the change.
Report exactly what ran and what did not. Never claim hardware validation,
benchmarks or CI results that were not observed.

## If evidence or access is missing

Missing evidence is not proof that the implementation is harmful.

- If the author can reasonably provide the missing test or measurement, keep
  the PR open and request that specific work.
- If validation requires hardware, credentials, an upstream decision or
  another external dependency, record the missing gate and park the PR open.
- If the code is useful but has a fixable defect, request changes with a
  concrete repair path. Do not close it merely because it is not ready today.

A PR must still not merge while a required safety or correctness check remains
unresolved. Keeping useful work open is not permission to bypass the gate.

## PR description

Keep the summary short and lead with the benefit. Include:

- What problem is solved and what changed.
- Why the change is useful and its intended scope.
- Risk category and affected subsystems/platforms.
- Relevant tests, CI, measurements or hardware checks actually performed.
- Important checks not performed and why.
- Related issue or overlapping PR, if any.

Mention new environment variables, configuration switches, hot-path work,
cache impact and compatibility effects only when applicable. Do not fill
irrelevant sections with `N/A`.
