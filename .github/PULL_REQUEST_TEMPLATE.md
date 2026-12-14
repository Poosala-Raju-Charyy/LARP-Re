## Summary

<!-- What changed and why? Keep this concise. Link a related issue if one exists. -->

## Benefit and scope

<!-- What user/project problem does this solve? What is deliberately out of scope? -->

## Risk

<!-- LOW / MEDIUM / HIGH. Explain the affected subsystem and plausible failure modes. -->

## Evidence and verification

<!-- List only relevant checks actually run. Delete sections that do not apply. -->
- **Tests / CI:**
- **Runtime or hardware validation:**
- **Performance measurements:** <!-- Required only when claiming an optimization or performance improvement. -->
- **Not verified / reason:**

## Shader / pipeline cache impact

<!-- If applicable: NONE / PARTIAL / FULL, with a short explanation. Otherwise delete. -->

## Compatibility and invariants

<!-- Mention affected platforms, drivers, shared callers, PSO blob scoping, or other relevant invariants. Delete if not applicable. -->
- [ ] Preserves native Windows PSO blob scoping (`crates/larp-gpu/src/pipeline/blobs.rs`, PR #376)

## PR hygiene

- [ ] One focused, reviewable change
- [ ] No binary files (`.exe`, `.dll`, `.pdb`, `.lib`, `.a`, `.o`), archives, or opaque blobs; the changed-blob guard passes or an opaque-data exception is pinned by exact path and SHA-256 in `.github/security/allowed_blobs.txt` (executable, library, and archive extensions cannot be allowlisted)
- [ ] No proprietary assets, game dumps, or unrelated generated files
- [ ] Linux shell/environment files use LF line endings, if changed
