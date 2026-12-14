# Reviewing: details for AGENTS.md

This guide applies to every PR review, by a person or an agent. The goal is
to keep harmful changes out of `main` while helping useful changes become
safe and mergeable. Do not treat review as a contest to find the largest
number of objections.

## 1. Decide whether the change is harmful

Start with the actual change and its likely effect, not paperwork.

- Is it demonstrably harmful, unsafe, incompatible with a hard invariant, or
  based on a false premise that makes the change fundamentally wrong?
- Does it introduce a security, data-loss, crash, corruption, compatibility
  or material performance regression on a supported configuration?
- Is it an exact duplicate of a better active PR, or explicitly outside the
  project's scope?
- If none applies, assess whether the change is useful and can be completed.
  Missing issue links, incomplete evidence, imperfect tests, or fixable
  implementation defects do not by themselves make a useful PR harmful.

A PR can be useful without being ready. Keep that distinction explicit.

## 2. Findings and severity

Every finding must identify the changed code, the triggering input/state, the
actual or credible consequence, and a concrete repair where possible.

- **blocker:** a reachable path causes data loss/corruption, a crash, a
  security problem, a broken hard invariant, or another serious regression.
  Must be fixed before merge.
- **should:** a reachable, material correctness, compatibility, reliability
  or performance defect, or a required risk-specific check that the author
  can reasonably complete. Fix before merge.
- **nit:** harmless style, wording or optional improvement. Non-blocking.
- **follow-up:** useful but non-essential improvement, latent issue, or work
  outside this PR. Never hold the PR.

Cosmetic documentation nits (typos, grammar, formatting, style or minor
wording improvements) must not block approval when the implementation is
otherwise safe and ready. Leave them as optional suggestions or follow-ups.
A factual documentation error that materially misleads users about security,
API behaviour, data loss or important system constraints is not cosmetic and
must be assessed by its actual impact. For a documentation-only PR, assess the
documentation's correctness and completeness as part of the change, but do not
block it for unrelated cosmetic nits.

A rule citation without a concrete reason is not enough. Do not speculate
about code you did not inspect. Findings must concern this PR's changes;
pre-existing problems belong in a separate, clearly labelled note.

## 3. Choose the right outcome

- **`APPROVE`:** the change is useful, safe, and ready under the checks
  appropriate to its risk. Nits and follow-ups may remain.
- **`REQUEST-CHANGES`:** the change is useful or potentially useful, but
  contains fixable defects or author-actionable missing evidence. Give a
  short, ordered repair list. Keep the PR open.
- **`COMMENT`:** no code change is currently required from the author, but
  a non-blocking concern or an external validation/maintainer decision
  remains. State exactly what remains unverified. Do not use this to disguise
  a blocking defect.
- **`PARK` (label `parked`):** use only when progress is temporarily blocked
  by an external dependency, unavailable hardware, an upstream decision, or
  a superseding stack. Keep the PR open; record the reason, owner if known,
  and the condition for resuming. Do not close a useful PR just to park it.
- **`DECLINE`:** reserve for a demonstrably harmful or malicious change, or
  a hard-invariant violation that cannot reasonably be repaired in the
  proposed PR. Explain the concrete harm and close it. Do not use for missing
  polish, incomplete but repairable work, absent optional tests, or lack of
  an issue link.
- **Out of scope:** a harmless submission outside project scope may be closed
  as `not planned`, with a brief explanation. Do not describe it as harmful.
- **Duplicate:** close as a duplicate with a link to the better active PR;
  do not label it harmful or use `DECLINE` as a substitute for duplicate
  handling.

GitHub's review API does not provide a `PARK` event. Use a normal
`COMMENT` review plus the `parked` label and keep the PR open.

## 4. Review by risk, not by file extension

Use the risk categories in `docs/agents/pull-requests.md`. A shader file,
GPU file or low-level module does not automatically make every edit high
risk; assess what the changed lines can actually affect.

- Check hard invariants and affected callers where relevant.
- Require regression tests when the defect has a meaningful test seam.
  If a test is impractical, ask for a reasoned alternative, not a ceremonial
  test that proves nothing.
- Require before/after measurements for an actual performance claim or
  optimization. Do not demand a benchmark merely because a PR touches GPU,
  shader or hot-path code when it makes no performance claim.
- Require hardware/driver validation only when the changed behaviour cannot
  be established by source inspection, tests, or available validation tools.
  If required hardware is unavailable, keep the PR open and record the
  external gate; do not turn missing access into a harmful-code verdict.
- Do not require a full workspace test suite when targeted checks adequately
  cover the change. Never claim a check ran when it did not.

## 5. Review mechanics

- Read all existing reviews and comments before starting; do not repeat
  resolved findings.
- Verify the exact current PR head SHA and cite real `file:line` locations.
- Read the changed code, relevant callers, surrounding logic and tests.
- Review only the PR's own new changes on subsequent rounds, plus earlier
  code touched by those changes. State which commits were reviewed.
- Separate required fixes from optional suggestions. Group related findings
  into one concise review and order them by severity.
- When requesting changes, say what to change and how to verify the fix.
- Do not reopen already settled arguments without new evidence.
- Pre-existing defects alone do not block this PR.


## Parallel agent sessions and community reviews

Use the universal agents and sessions already available. Do not create extra
agents, mandatory specialist roles, or a fixed review team just to satisfy a
review count.

- The same universal agent may perform independent review passes in separate
  parallel sessions. A pass is independent when it has an isolated context,
  inspects the current diff itself, reviews the same exact head SHA, and does
  not read another session's findings before reaching its own conclusion.
  Different models, GitHub accounts, or human operators are not required.
- The PR author's own sessions may perform self-review and catch defects, but
  do not count as independent approval. A second session using the same
  GitHub identity cannot bypass GitHub's restriction on approving one's own
  PR. Never use alternate accounts to simulate independent GitHub approvals.
- Keep the distinction between a technical review pass and a GitHub review
  event. Multiple sessions using one account can provide independent
  technical analysis, but GitHub still records that account as one reviewer.
  Summarize useful session findings together rather than posting duplicate
  reviews or comments.

### Reviews from people outside the project

Public-repository reviews from non-members are useful and must not be ignored.
Treat a reviewer as external when they are neither an organization member nor
a designated project maintainer. A repository collaborator who is not an
organization member remains external for this policy.

- Read and assess every substantive external review, regardless of the
  reviewer's membership or repository permissions. Address concrete findings
  on their merits; do not dismiss them merely because the author is not a
  member.
- Four or more substantive reviews from **distinct external GitHub accounts**
  on the same current head SHA form one **community review quorum**, equivalent
  to one independent technical review pass for the project's internal review
  accounting. This is a threshold for review coverage, not four approvals and
  not an automatic merge authorization.
- Count at most one review per GitHub account. This distinguishes accounts,
  not verified real-world people, so obvious coordinated or sockpuppet
  activity must not be treated as independent evidence. Exclude the PR author, bots,
  duplicate or copied reviews, reactions, and comments that contain no actual
  review of the changes. A qualifying review must show that the reviewer
  examined the proposed changes and provide a reasoned verdict or concrete
  findings.
- Reviews on an older head do not count toward the current-head quorum until
  the reviewer confirms that their conclusions still apply after the update.
- Do not use a vote or majority to dismiss a verified blocker. Resolve
  substantive findings individually; repeated unsupported claims do not
  become valid through repetition. The quorum never replaces required CI,
  risk-specific validation, or a formal maintainer approval where repository
  rules require one.

GitHub's platform rules remain separate: in a public repository, users can
normally submit reviews unless code review limits are enabled; branch
protection can require approvals from reviewers with write permission.
Therefore, external reviews may count under this project's internal policy
without satisfying GitHub's required-approval rule. Do not claim that they
satisfy a protected-branch requirement unless GitHub shows that they do.

## Approving fork CI runs

A fork PR's `pull_request` CI run gets a read-only `GITHUB_TOKEN` and no
repository secrets. The realistic harm of approving one is wasted runner time,
unless a privileged job consumes what it produces.

### Before approving

- Only approve runs for a PR's current head: runs queued for commits a later
  push replaced test code nobody will merge.
- Inspect changes to anything that changes what CI executes:
  `.github/workflows/`, `**/build.rs`, `**/Cargo.toml`, `Cargo.lock` (new
  crates and their build scripts), `.cargo/config.toml`, `rust-toolchain.toml`.
- Scan the PR's added Rust lines for things a larp change has no reason to do
  in CI: network access, spawning processes, reading tokens or the
  environment wholesale, encoded blobs.

### Invariant for privileged workflows

Jobs triggered by `workflow_run` or `pull_request_target` run with the base
repository's permissions. They must never check out PR code or read artifacts
from a PR's run; reading the PR's metadata through the API (files, labels,
line counts) is safe.

## Re-reviewing resolved change requests

A new `COMMENT` review does **not** clear an earlier `CHANGES_REQUESTED` review from the same reviewer. This procedure supplements [AGENTS.md §4](../../AGENTS.md#4-reviewing-pull-requests-humans--review-agents); it does not waive required runtime evidence or grant anyone repository permissions.

### Who can do what

- **Any reviewer:** re-review the exact head, account for their previous findings, and post the remaining gate. Outside contributors should supply the review ID, fixed head and resolution summary when requesting maintainer action; they need not have triage access to do useful review work.
- **A reviewer with dismissal permission, or an authorized maintainer:** dismiss a resolved review, subject to the repository's review-dismissal restrictions. Do not assume that posting a review grants permission to dismiss it.
- **Someone with triage access or higher:** synchronize labels. Other contributors should request the label transition rather than attempt it or claim it occurred.

### Distinguish the remaining gate

Use `REQUEST-CHANGES` (`CHANGES_REQUESTED` on GitHub) for unresolved author-actionable findings, including evidence the author must supply. Use `COMMENT`, not `APPROVE`, for maintainer-policy or external hardware/soak holds with no outstanding author action. Name that remaining gate explicitly.

### Retire only a verified, resolved review

1. Read all reviews and comments and re-review the **exact current head SHA**. Map every blocking finding from your earlier review to a verified fix or an outstanding item. If any remains unresolved, keep that change request active and state what remains.
2. If all your blocking findings are fixed, identify your earlier review by reviewer, review ID and reviewed commit. Immediately before dismissal, re-fetch the head and reviews; if the head changed, re-review it first. A newer `COMMENT` alone is never evidence that the earlier findings are resolved.
3. With the necessary permission, dismiss **only your own resolved** `CHANGES_REQUESTED` review, recording the fixed head and resolved findings in the reason. Otherwise, ask a maintainer to dismiss that exact review with that reason; do not silently treat it as cleared. A maintainer acting on that request must verify the resolution first, not dismiss unrelated reviewers' decisions to make the aggregate state green.
4. Submit a fresh `COMMENT` review on the verified head naming the remaining external gate, not `APPROVE` while required evidence is missing. Re-fetch the reviews to verify the dismissal and the new review. If dismissal is still awaiting a maintainer, say so; the new comment does not supersede it. Another active change request still blocks the PR.

### Synchronize labels without clearing other gates

After verifying an updated head **and** an author re-request for review, a triager may move `pr:author-action` to `pr:review` only if no other author action remains. Keep outstanding hardware/evidence or maintainer holds visible (`needs-evidence`, `pr:maintainer` as applicable). If you cannot change labels, request the transition from a maintainer. A label change is not an approval and must not hide another reviewer's unresolved gate.
