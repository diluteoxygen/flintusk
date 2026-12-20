# Flintusk — independent Linux safety audit and fixture suite

## Assignment

Use the dedicated review branch. Keep all work in this checkout. Never merge this branch into main.

```sh
git clone --single-branch --branch review/linux-safety https://github.com/diluteoxygen/flintusk.git
cd flintusk
git rev-parse HEAD
git rev-parse HEAD^
```

The initial branch tip adds only this assignment to `698f490e724ec49851491227c6df0d27695c297e`. Confirm the parent matches that revision and that `git diff --name-only HEAD^ HEAD` lists only `docs/content.md`. Record both revisions. Work from the branch tip, keep this file unchanged and exclude it from all patches. Return one ZIP.

Flintusk is an early-stage Rust bootable USB writer. The current CLI lists removable candidates and their refusal reasons. Its Linux eligibility decision reconciles UDisks2 objects with sysfs and procfs metadata. A future writer must be able to trust this decision's stated limits.

Produce a reproducible, skeptical audit of the existing Linux enumeration safety boundary, together with a synthetic regression fixture suite and a written reference for future safe device access. Concentrate on `platform/src/linux.rs`, `platform/src/linux/sysfs.rs`, `platform/src/linux/tests.rs`, and `core/src/lib.rs`. Do not modify production Rust, public APIs, the writer or image packages, dependencies, release/configuration files, or existing user-facing documentation. Add test coverage and a focused audit reference only.

## Safety boundary

Use only source inspection, in-memory objects and metadata files created inside an isolated temporary directory. Device paths, partition names, object paths and major/minor numbers may occur as inert synthetic data in fixtures. Never enumerate or access actual devices, real UDisks2/D-Bus, live sysfs/procfs metadata, mount tables, physical drives, or block special files. Never invoke mounting, partitioning, formatting, imaging or device commands, even on an emulated or disposable target. No privileged commands, real partition operations, network research, telemetry, or credentials. Repository cloning is the sole network operation authorized. Do not push or publish anything.

## Work and acceptance

1. Establish an explicit eligibility truth table from the code and distinguish current behavior, intended fail-closed behavior, and cases requiring additional trusted evidence. Trace how errors, unavailable flags, system/mounted flags and drive removability reach the refusal decision.
2. Implement deterministic, ordinary-file and in-memory fixtures with small reusable builders. Include a positive control that permits a healthy synthetic removable drive. Independently challenge system/mount/swap/holder state on both disk and child, conflicting UDisks2/sysfs partition membership and parent identity, missing blocks and drives, malformed or duplicated data, contradictory removability, zero capacity, unsafe or ambiguous names, missing/malformed mountinfo and swaps fields, and inconsistent or reordered multi-object snapshots. Cover multiple refusal reasons, and distinguish security properties from message-priority details.
3. Evaluate aliasing, mounted-device identification by number and path, anonymous device numbers, device-mapper/multipath relationships, incomplete observations, namespace limitations, and enumeration-to-open identity/race hazards. Separate demonstrated outcomes from hypotheses that cannot be settled by fixtures. Prioritize any reproducible case where unsafe or unknown metadata yields eligibility.
4. Tests must demonstrate the decision boundary directly through existing pure fixture seams; never turn a real system into a fixture. Prefer a compact adversarial table with explicit expected outcomes over bloated examples. A case expecting refusal must count an enumeration error as fail-closed where appropriate, while still identifying the affected reason or error when the contract requires it. Tests must not depend on ordering of hash maps, timing, environment, host device inventory, or stale paths.
5. Keep the main patch passing on the pinned base. For any confirmed vulnerability or currently failing invariant, include the minimal deterministic reproducer in a separate non-shipping patch, document its expected versus actual result and the exact replay command. Do not weaken an assertion to make the base pass. Provide a concrete, scoped corrective design and acceptance criteria for each verified problem. The design reference must cover which facts must be revalidated before opening a target and before destructive I/O, identity preservation, and where enumeration alone cannot guarantee safety.

## Verification and return

Run only safe offline checks on the checkout, after inspecting their scope. Use the available equivalents of `cargo fmt --check`, `cargo test --offline -p flintusk-core -p flintusk-platform`, and `cargo clippy --offline -p flintusk-core -p flintusk-platform --all-targets -- -D warnings`. Never run the CLI list command. If Rust or cached dependencies are absent, return useful patches and mark verification explicitly as skipped with the observed reason. Do not claim that a test ran or passed unless observed.

Include the following in the ZIP.

- `README.md` — base SHA, summary of findings by severity, scope, exact application/replay commands, and limitations.
- `contribution.patch` — clean git-diff-applicable fixture tests and standalone reference at `docs/linux-safety-audit.md` (including new files).
- `reproducers/` — optional independent minimal patches for confirmed failing cases only.
- `verification.txt` — exact commands, exit codes, concise diagnostics and explicit skipped-check reasons.

Check the patch against a clean copy of the parent revision with git apply --check. Include new files with git add -N before exporting the diff. Do not include this assignment or merge the review branch. Keep all repository-facing artifacts self-contained, technically direct and consistent with the existing Rust style. Omit private information, local paths, credentials and attribution trailers. Do not include a repository clone, build artifacts, caches or dependencies in the ZIP.
